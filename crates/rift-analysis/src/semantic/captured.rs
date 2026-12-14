use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::{Arc, Weak};

use rift_error::{RiftError, errors};
use rift_provider::NormalizedGraph;
use rift_syntax::DocumentPlacement;

use crate::analyzer::module::{
    CapturedModules, RustModuleCache, SelectedFile, TypeScriptModuleCache, placed_aliases,
    prepare_captured_context,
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
        (owner.saturating_add(files), tracker)
    }

    fn document_anchors(
        &self,
        owner: &rift_protocol::identity::SymbolNamespace,
        file: &SelectedFile<'_>,
    ) -> Option<Arc<BTreeMap<String, rift_protocol::identity::SymbolFqdn>>> {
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
            identity: document.digest(),
        }
    }
}

/// Source and namespace evidence waiting beside an admitted project publication.
#[derive(Debug)]
pub struct PreparedProjectSemantics<'source> {
    prepared: PreparedSemantics,
    input: ModulePlacementInput<'source>,
    documents: Vec<&'source IndexedFile>,
    placements: Vec<PlacedFacts<'source>>,
    admitted: Vec<SourceAdmission>,
    outside_modules: BTreeSet<rift_core::SourceUnitId>,
    rust_crates: BTreeMap<rift_core::SourceUnitId, String>,
    binding_dependents: Arc<BTreeMap<String, BTreeSet<String>>>,
    rust_module_cache: Option<Arc<RustModuleCache>>,
    typescript_module_cache: Option<Arc<TypeScriptModuleCache>>,
    held_definitions: Option<(
        Weak<rift_provider::PublicationSet>,
        Arc<crate::edge::UnitDefinitions>,
    )>,
}

impl PreparedProjectSemantics<'_> {
    /// Documents outside the accepted declaration capacity.
    #[must_use]
    pub fn beyond_declaration_bound(&self) -> &[rift_core::ProjectPath] {
        &self.prepared.beyond_declaration_bound
    }

    /// Removes contribution refusals before the caller retries admission.
    pub fn take_refused_contributions(&mut self) -> Vec<(rift_core::ProjectPath, RiftError)> {
        std::mem::take(&mut self.prepared.refused_contributions)
    }

    /// Builds semantic adjacency for the admitted source inventory.
    ///
    /// # Errors
    ///
    /// Returns a typed error when graph validation fails.
    pub fn build(
        self,
        edges_max: usize,
        previous: Option<&NormalizedGraph>,
    ) -> Result<BuiltSemantics, RiftError> {
        self.build_with(edges_max, previous, true, None)
    }

    /// Builds with reusable per-file facts from a durable repository generation.
    /// Each artifact must pass the same dependency and work checks as an in-memory result.
    ///
    /// # Errors
    /// Returns the same graph validation errors as [`Self::build`].
    pub fn build_with_replay(
        self,
        edges_max: usize,
        previous: Option<&NormalizedGraph>,
        artifacts: &(dyn Fn(&rift_core::ProjectPath) -> Option<Arc<[u8]>> + Sync),
    ) -> Result<BuiltSemantics, RiftError> {
        self.build_with(edges_max, previous, true, Some(artifacts))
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
        edges_max: usize,
        previous: Option<&NormalizedGraph>,
    ) -> Result<BuiltSemantics, RiftError> {
        self.build_with(edges_max, previous, false, None)
    }

    fn build_with(
        self,
        edges_max: usize,
        previous: Option<&NormalizedGraph>,
        resolve_static: bool,
        artifacts: Option<&StaticReplaySource<'_>>,
    ) -> Result<BuiltSemantics, RiftError> {
        let admitted_all = self.admitted_all();
        let placements = self
            .placements
            .into_iter()
            .zip(&self.admitted)
            .map(|(placed, admission)| {
                admission
                    .held
                    .as_ref()
                    .map_or_else(|| Arc::new(placed.placement), Arc::clone)
            })
            .collect::<Vec<_>>();
        let publications = Arc::clone(&self.prepared.publications);
        let sources = if admitted_all {
            self.documents
                .iter()
                .zip(&placements)
                .zip(&self.admitted)
                .map(|((document, placement), admission)| {
                    admission.static_source(document, placement, &publications)
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let static_inputs = resolve_static.then_some((sources.as_slice(), &[][..], &self.input));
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
            prepared.definition_reuse = Some(crate::edge::DefinitionReuse {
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
            });
        }
        let mut built =
            prepared.build_with_external(edges_max, previous, None, static_inputs, artifacts)?;
        built.semantics.outside_modules = self.outside_modules;
        built.semantics.rust_crates = self.rust_crates;
        built.semantics.binding_dependents = self.binding_dependents;
        built.semantics.rust_module_cache = self.rust_module_cache;
        built.semantics.typescript_module_cache = self.typescript_module_cache;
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
            && self.prepared.beyond_declaration_bound.is_empty()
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
        declarations_max: usize,
        edges_max: usize,
        revision: u64,
        previous: Option<&NormalizedGraph>,
    ) -> Result<BuiltSemantics, RiftError> {
        Self::prepare_captured_project_facts(input, documents, declarations_max, revision)?
            .build(edges_max, previous)
    }

    /// Admits captured project declarations, including namespace aliases, before graph construction.
    ///
    /// # Errors
    /// Returns the existing input refusal for a namespace or source outside the captured context.
    pub fn prepare_captured_project_facts<'source>(
        input: ModulePlacementInput<'source>,
        documents: &[&'source IndexedFile],
        declarations_max: usize,
        revision: u64,
    ) -> Result<PreparedProjectSemantics<'source>, RiftError> {
        Self::prepare_captured_project_facts_after(
            input,
            documents,
            declarations_max,
            revision,
            None,
        )
    }

    /// Admits current project declarations using unchanged syntax and placement from a
    /// previous captured workspace when available.
    ///
    /// # Errors
    /// Returns the same context, placement and publication errors as fresh admission.
    pub fn prepare_captured_project_facts_after<'source>(
        input: ModulePlacementInput<'source>,
        documents: &[&'source IndexedFile],
        declarations_max: usize,
        revision: u64,
        previous: Option<&Self>,
    ) -> Result<PreparedProjectSemantics<'source>, RiftError> {
        if !input.namespace().is_local() {
            return errors::analysis::package_input_identity_invalid().fail();
        }
        let selected = selected_sources(&input, documents)?;
        let CapturedModules {
            prepared: mut namespace,
            rust: rust_module_cache,
            typescript: typescript_module_cache,
        } = rift_tracing::traced!(component = "analysis", operation = "analysis.namespace", {
            prepare_captured_context(
                &input,
                &selected,
                documents,
                previous.and_then(|prior| prior.rust_module_cache.as_ref()),
                previous.and_then(|prior| prior.typescript_module_cache.as_deref()),
                &|file| {
                    previous?
                        .captured_sources
                        .document_anchors(input.namespace(), file)
                },
            )
        });
        let prior_sources = previous
            .map(|previous| &previous.captured_sources)
            .filter(|sources| sources.owner.as_ref() == Some(input.namespace()));
        let (placed, outside_modules, rust_crates) = rift_tracing::traced!(
            component = "analysis",
            operation = "analysis.project_placements",
            {
                project_placements(
                    &input,
                    documents,
                    &selected,
                    &mut namespace,
                    declarations_max,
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
        let held = previous.and_then(|prior| {
            let publication = prior
                .graph
                .publications()
                .provider(&prior.syntax_provider)?;
            Some((
                &prior.captured_sources.files,
                publication,
                (prior.graph.source_revision(), prior.graph.tree_revision()),
            ))
        });
        let mut admitted = Vec::with_capacity(documents.len());
        let mut prepared = rift_tracing::traced!(
            component = "analysis",
            operation = "analysis.prepare_captured_publication",
            {
                Self::prepare_facts_with(
                    &placed,
                    declarations_max,
                    revision,
                    true,
                    held.map(|(_, publication, _)| publication),
                    |index, placed, builder| {
                        admitted.push(SourceAdmission::prepare(
                            placed,
                            documents[index],
                            held,
                            builder,
                        )?);
                        Ok(())
                    },
                )
            }
        )?;
        prepared.previous_usages = previous.map(|index| Arc::clone(&index.static_occurrence_order));
        prepared.previous_static =
            previous.and_then(|index| index.static_resolution.replay.clone());
        Ok(PreparedProjectSemantics {
            prepared,
            input,
            documents: documents.to_vec(),
            placements: placed,
            admitted,
            outside_modules,
            rust_crates,
            binding_dependents: namespace.binding_dependents,
            rust_module_cache,
            typescript_module_cache,
            held_definitions: previous.and_then(|prior| {
                Some((
                    Arc::downgrade(prior.graph.publications()),
                    Arc::clone(prior.definitions.as_ref()?),
                ))
            }),
        })
    }
}

fn project_placements<'source>(
    input: &ModulePlacementInput<'_>,
    documents: &[&'source IndexedFile],
    selected: &[SelectedFile<'_>],
    namespace: &mut crate::analyzer::module::PreparedModule,
    declarations_max: usize,
    capture: crate::static_resolution::ReexportCapture<'_>,
    previous: Option<&AdmittedSources>,
) -> Result<ProjectPlacements<'source>, RiftError> {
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
        declarations_max,
        Some(capture),
        || errors::analysis::package_input_identity_invalid().error(),
    )?;
    let mut outside_modules = BTreeSet::new();
    let mut rust_crates = BTreeMap::new();
    let placed = placed
        .into_iter()
        .map(|document| {
            let path = document.path.as_str();
            if namespace.outside_modules.contains(path) {
                outside_modules.insert(document.placement.unit().clone());
            }
            if let Some(name) = namespace.rust_crates.remove(path) {
                rust_crates.insert(document.placement.unit().clone(), name);
            }
            let placement = document
                .placement
                .with_shared_identity_anchors(
                    namespace.anchors.remove(path),
                    namespace.scoped_anchors.remove(path),
                )
                .with_module(namespace.rust_modules.remove(path))
                .with_logical_declarations(namespace.mappings.remove(path).unwrap_or_default())
                .with_aliases(aliases.remove(path).unwrap_or_default());
            PlacedFacts {
                placement,
                ..document
            }
        })
        .collect();
    Ok((placed, outside_modules, rust_crates))
}

/// The placed documents, the units no namespace reaches, and the crate of each Rust unit.
type ProjectPlacements<'source> = (
    Vec<PlacedFacts<'source>>,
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
        identity: document.digest(),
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
