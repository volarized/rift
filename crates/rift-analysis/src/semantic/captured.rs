use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::{Arc, Weak};

use rift_error::{RiftError, errors};
use rift_provider::NormalizedGraph;
use rift_syntax::DocumentPlacement;

use crate::analyzer::module::{
    CapturedModules, CargoManifests, HeldModules, PythonModuleCache, RustModuleCache, SelectedFile,
    TypeScriptModuleCache, placed_aliases, prepare_captured_context,
};
use crate::static_resolution::{
    CapturedRows, ProjectSymbolOrdinals, StaticReplaySource, StaticSource,
};
use crate::{IndexedFile, ModulePlacementInput};

use super::{BuiltSemantics, PlacedFacts, PreparedSemantics, WorkspaceSemantics};

/// Input witness and provider ordinals for one completely admitted file.
#[derive(Debug)]
struct AdmittedSource {
    facts: Weak<rift_syntax::SyntaxFacts>,
    placement: Arc<DocumentPlacement>,
    rows: Range<usize>,
    primary: Option<ProjectSymbolOrdinals>,
    carried: bool,
}

#[derive(Debug, Default)]
pub(super) struct AdmittedSources {
    owner: Option<rift_protocol::identity::SymbolNamespace>,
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
                (
                    primary.saturating_add(placement).saturating_add(released),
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
    ) -> Option<Arc<BTreeMap<String, rift_protocol::identity::SymbolAddress>>> {
        // An errorful document may need validation under the current syntax limits.
        if file.syntax.has_errors() || self.owner.as_ref() != Some(owner) {
            return None;
        }
        let held = self.files.get(file.path)?;
        if !std::ptr::eq(held.facts.as_ptr(), file.syntax) {
            return None;
        }
        held.placement.shared_identity_anchors().cloned()
    }
}

type HeldAdmission<'a> = (
    &'a BTreeMap<rift_core::ProjectPath, AdmittedSource>,
    &'a rift_provider::ProviderPublication,
    (rift_core::SourceRevision, rift_core::TreeRevision),
);

fn reuse_captured_source<'a>(
    (sources, publication, revision): HeldAdmission<'a>,
    document: &IndexedFile,
    placed: &PlacedFacts<'_>,
    builder: &mut rift_syntax::SyntaxPublicationBuilder,
) -> Option<&'a AdmittedSource> {
    let source = sources.get(placed.path)?;
    if !std::ptr::eq(placed.facts, document.syntax())
        || !std::ptr::eq(source.facts.as_ptr(), document.syntax_facts().as_ref())
        || *source.placement != placed.placement
        || !builder.add_unchanged_source(
            publication,
            source.rows.clone(),
            placed.placement.unit(),
            revision,
        )
    {
        return None;
    }
    Some(source)
}

#[derive(Debug)]
struct SourceAdmission {
    rows: Range<usize>,
    held: Option<Arc<DocumentPlacement>>,
    primary: Option<ProjectSymbolOrdinals>,
}

impl SourceAdmission {
    fn prepare(
        placed: &PlacedFacts<'_>,
        document: &IndexedFile,
        held: Option<HeldAdmission<'_>>,
        builder: &mut rift_syntax::SyntaxPublicationBuilder,
    ) -> Result<Self, RiftError> {
        let start = builder.admitted_len();
        if let Some(source) =
            held.and_then(|prior| reuse_captured_source(prior, document, placed, builder))
        {
            return Ok(Self {
                rows: start..builder.admitted_len(),
                held: Some(Arc::clone(&source.placement)),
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
    binding_dependents: Arc<BTreeMap<String, BTreeSet<String>>>,
    cargo_manifests: Arc<CargoManifests>,
    rust_module_cache: Option<Arc<RustModuleCache>>,
    typescript_module_cache: Option<Arc<TypeScriptModuleCache>>,
    python_module_cache: Option<Arc<PythonModuleCache>>,
    held_definitions: Option<(
        Weak<rift_provider::PublicationSet>,
        Arc<super::owners::UnitDefinitions>,
    )>,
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
        self.build_with(previous, true, None)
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
        self.build_with(previous, true, Some(artifacts))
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
        self.build_with(previous, false, None)
    }

    fn build_with(
        self,
        previous: Option<&NormalizedGraph>,
        resolve_static: bool,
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
        let cargo_manifests = self.cargo_manifests;
        let input = self.input.with_cargo_manifests(&cargo_manifests);
        let static_inputs =
            resolve_static.then_some((sources.as_slice(), shared.as_slice(), &input));
        let source_publication = self
            .held_definitions
            .as_ref()
            .map(|(held, _)| Weak::clone(held));
        let mut prepared = self.prepared;
        if resolve_static && admitted_all {
            let known = self
                .held_definitions
                .and_then(|(publication, definitions)| {
                    let previous = previous?;
                    std::ptr::eq(publication.as_ptr(), previous.publications().as_ref())
                        .then_some(definitions)
                });
            prepared.definition_reuse = Some(super::owners::DefinitionReuse {
                previous: known,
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
        let mut built = prepared.build_with_external(previous, None, static_inputs, artifacts)?;
        built.semantics.outside_modules = self.outside_modules;
        built.semantics.rust_crates = self.rust_crates;
        built.semantics.binding_dependents = self.binding_dependents;
        built.semantics.cargo_manifests = Arc::clone(&cargo_manifests);
        built.semantics.rust_module_cache = self.rust_module_cache;
        built.semantics.typescript_module_cache = self.typescript_module_cache;
        built.semantics.python_module_cache = self.python_module_cache;
        if !resolve_static && admitted_all {
            built.semantics.defer_static_resolution(&sources);
        }
        let graph = &built.semantics.graph;
        let moved = source_publication
            .as_ref()
            .and_then(|held| graph.carried_units_from(held));
        trace_admission(graph, &self.admitted, moved.map_or(0, BTreeSet::len));
        if resolve_static && admitted_all {
            built.semantics.captured_sources.owner = Some(self.input.namespace().clone());
            built.semantics.captured_sources.resolved_modules =
                resolved_modules(&placements, &self.shared);
            for ((document, placement), admission) in
                self.documents.iter().zip(placements).zip(self.admitted)
            {
                built.semantics.captured_sources.files.insert(
                    document.path().clone(),
                    AdmittedSource {
                        facts: Arc::downgrade(document.syntax_facts()),
                        carried: admission.held.is_some()
                            && moved.is_some_and(|units| !units.contains(placement.unit())),
                        placement,
                        primary: admission.primary,
                        rows: admission.rows,
                    },
                );
            }
        }
        Ok(built)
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

    /// Prepares the module namespaces of one captured workspace, from the Rust preparation
    /// the input names, or else `previous` holds, and the TypeScript and Python ones
    /// `previous` holds.
    fn prepared_namespaces(
        input: &ModulePlacementInput<'_>,
        selected: &[SelectedFile<'_>],
        documents: &[&IndexedFile],
        previous: Option<&Self>,
    ) -> CapturedModules {
        rift_tracing::traced!(component = "analysis", operation = "analysis.namespace", {
            prepare_captured_context(
                input,
                selected,
                documents,
                &HeldModules {
                    rust: input
                        .module_preparation()
                        .or(previous)
                        .and_then(|prior| prior.rust_module_cache.as_ref()),
                    typescript: previous.and_then(|prior| prior.typescript_module_cache.as_deref()),
                    python: previous.and_then(|prior| prior.python_module_cache.as_deref()),
                    documents: &|file| {
                        previous?
                            .captured_sources
                            .document_anchors(input.namespace(), file)
                    },
                },
            )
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
        if !input.namespace().is_local() {
            return errors::analysis::package_input_identity_invalid().fail();
        }
        let selected = selected_sources(&input, documents)?;
        let cargo_manifests = CargoManifests::updated(
            input
                .module_preparation()
                .or(previous)
                .map(|prior| &prior.cargo_manifests),
            &input,
        );
        let placed_by = input.with_cargo_manifests(&cargo_manifests);
        let CapturedModules {
            prepared: mut namespace,
            rust: rust_module_cache,
            typescript: typescript_module_cache,
            python: python_module_cache,
        } = Self::prepared_namespaces(&placed_by, &selected, documents, previous);
        let prior_sources = previous
            .map(|previous| &previous.captured_sources)
            .filter(|sources| sources.owner.as_ref() == Some(input.namespace()));
        let (placements, shared, generated, outside_modules, rust_crates) = rift_tracing::traced!(
            component = "analysis",
            operation = "analysis.project_placements",
            {
                project_placements(
                    &placed_by,
                    documents,
                    &selected,
                    &mut namespace,
                    crate::static_resolution::ReexportCapture {
                        documents,
                        previous: previous
                            .and_then(|prior| prior.static_resolution.replay.as_deref()),
                        namespace: typescript_module_cache.as_deref(),
                    },
                    prior_sources,
                )
            }
        )?;
        let placed = placed_facts(documents, &generated, placements, &shared);
        let held = previous.and_then(Self::held_admission);
        let mut admitted = Vec::with_capacity(documents.len());
        let mut shared_rows = Vec::with_capacity(shared.len());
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
                        // The placements past the documents are the other module paths
                        // of shared Rust sources: declarations without an admission.
                        let Some(document) = documents.get(index) else {
                            let start = builder.admitted_len();
                            builder.add_facts_placed(placed.facts, &placed.placement)?;
                            shared_rows.push(start..builder.admitted_len());
                            return Ok(());
                        };
                        admitted.push(SourceAdmission::prepare(placed, document, held, builder)?);
                        Ok(())
                    },
                )
            }
        )?;
        prepared.previous_usages = previous.map(|index| Arc::clone(&index.static_occurrence_order));
        prepared.previous_static =
            previous.and_then(|index| index.static_resolution.replay.clone());
        let placements = placed
            .into_iter()
            .take(documents.len())
            .map(|placed| placed.placement)
            .collect();
        Ok(PreparedProjectSemantics {
            prepared,
            input,
            documents: documents.to_vec(),
            placements,
            generated,
            shared,
            shared_rows,
            admitted,
            outside_modules,
            rust_crates,
            binding_dependents: namespace.binding_dependents,
            cargo_manifests,
            rust_module_cache,
            typescript_module_cache,
            python_module_cache,
            held_definitions: previous.map(|prior| {
                (
                    Arc::downgrade(prior.graph.publications()),
                    Arc::clone(&prior.definitions),
                )
            }),
        })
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

fn project_placements(
    input: &ModulePlacementInput<'_>,
    documents: &[&IndexedFile],
    selected: &[SelectedFile<'_>],
    namespace: &mut crate::analyzer::module::PreparedModule,
    capture: crate::static_resolution::ReexportCapture<'_>,
    previous: Option<&AdmittedSources>,
) -> Result<ProjectPlacements, RiftError> {
    let placed = documents
        .iter()
        .map(|document| {
            Ok(PlacedFacts {
                facts: document.syntax(),
                path: document.path(),
                placement: match previous.and_then(|prior| prior.files.get(document.path())) {
                    Some(prior) => prior.placement.physical_source(),
                    None => DocumentPlacement::project_path(document.path())?,
                },
            })
        })
        .collect::<Result<Vec<_>, RiftError>>()?;
    let placements = placed
        .iter()
        .map(|document| &document.placement)
        .collect::<Vec<_>>();
    let mut aliases = placed_aliases(
        input,
        namespace,
        selected,
        &placements,
        Some(capture),
        || errors::analysis::package_input_identity_invalid().error(),
    )?;
    let mut outside_modules = BTreeSet::new();
    let mut rust_crates = BTreeMap::new();
    let mut shared = Vec::new();
    let mut generated = Vec::with_capacity(documents.len());
    let placed = placed
        .into_iter()
        .enumerate()
        .map(|(index, document)| {
            let path = document.path.as_str();
            generated.push(
                namespace
                    .rust_macro_items
                    .remove(path)
                    .map(|items| Arc::new(document.facts.clone().with_rust_macro_items(items))),
            );
            shared.extend(
                namespace
                    .shared_rust_modules
                    .remove(path)
                    .into_iter()
                    .flatten()
                    .map(|module| (index, module.placement(&document.placement))),
            );
            if namespace.outside_modules.contains(path) {
                outside_modules.insert(document.placement.unit().clone());
            }
            if let Some(name) = namespace.rust_crates.remove(path) {
                rust_crates.insert(document.placement.unit().clone(), name);
            }
            document
                .placement
                .with_shared_identity_anchors(
                    namespace.anchors.remove(path),
                    namespace.scoped_anchors.remove(path),
                )
                .with_module(namespace.rust_modules.remove(path))
                .with_logical_declarations(namespace.mappings.remove(path).unwrap_or_default())
                .with_aliases(aliases.remove(path).unwrap_or_default())
        })
        .collect();
    Ok((placed, shared, generated, outside_modules, rust_crates))
}

/// The placement of each document, the other placements of shared Rust sources with the
/// index of their document, the facts of each document with the declarations macros
/// generate in it, the units no namespace reaches, and the crate of each Rust unit.
type ProjectPlacements = (
    Vec<DocumentPlacement>,
    Vec<(usize, DocumentPlacement)>,
    Vec<Option<Arc<rift_syntax::SyntaxFacts>>>,
    BTreeSet<rift_core::SourceUnitId>,
    BTreeMap<rift_core::SourceUnitId, String>,
);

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
