//! File groups for bounded engine edge inventory reads.

mod calls;
mod incoming;
mod names;
mod scope;
mod targets;
mod types;
pub use incoming::infers_types;
pub use scope::EngineInventoryScope;
pub use targets::PackageEdge;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use lsp_types::{CallHierarchyOutgoingCall, Location, Position};
use rift_core::ProjectPath;
use rift_error::RiftError;
use rift_lsp::{BatchAnswer, EngineSession, LineIndex, PositionEncoding};
use rift_protocol::read::{
    EdgeKind, EdgeProvider, ReadWarning, SymbolAddress, SymbolKind, TraversalDirection,
};
use tokio::time::Instant;

use super::{
    CallGraphSource, CalleeReport, CapturedCalls, EngineFile, GraphCalls, GraphReferences,
    ReferenceReport, ReferenceTarget, graph_call_coverage, map_graph_calls,
};
use crate::engine::{EngineWalkDeadline, OutgoingAnswer};
use crate::traversal::graph_bindings;
use crate::{CalleeRoots, EnginePool, ReadService};

/// Where an engine inventory reads references from.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReferenceSites {
    /// Every use of each declaration, wherever in the project it stands.
    Uses,
    /// The names written in each declaration, whatever they refer to.
    Names,
}

/// The edge kinds an engine inventory reads from each declaration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EngineInventorySelection {
    /// Read outgoing calls.
    pub calls: bool,
    /// Read references.
    pub references: bool,
    /// Where `references` are read from.
    pub reference_sites: ReferenceSites,
    /// Resolve inferred type definitions and inheritance.
    pub types: rift_search::sparql::TypeSelection,
    /// Keep only references held by a canonical declaration.
    pub enclosing: bool,
    /// Physical reference occurrences requested by this inventory.
    pub occurrences: Option<rift_search::sparql::OccurrenceSelection>,
    /// Most requests sent before the session reads their answers.
    pub batch_inputs: usize,
}

impl EngineInventorySelection {
    /// Whether the uses of each declaration are read.
    #[must_use]
    pub fn reads_uses(&self) -> bool {
        self.references && self.reference_sites == ReferenceSites::Uses
    }
}

/// One indexed file and the declaration positions its engine reads.
#[derive(Debug)]
pub struct EngineInventoryFile {
    language: rift_protocol::read::Language,
    target: ReferenceTarget,
    positions: Vec<InventoryPosition>,
    seeds: BTreeSet<SymbolAddress>,
    call_sites: Vec<InventoryCallSite>,
    target_sites: Vec<targets::Site>,
    names: Vec<names::Name>,
    has_static_calls: bool,
}

#[derive(Clone, Debug)]
struct InventoryPosition {
    symbol: SymbolAddress,
    utf8: Position,
    utf16: Position,
    declared_type: Option<Vec<(Position, Position)>>,
    type_declaration: bool,
    implementation_kind: Option<EdgeKind>,
}

impl ReadService {
    /// Groups canonical declarations by file without copying each declaration's source. A
    /// file in a language no engine of `engines` serves is left out.
    ///
    /// `stopped` is asked before each declaration and each file.
    ///
    /// # Errors
    /// Returns an identity, source position, or declaration coverage failure, and
    /// `read_cancelled` once `stopped` answers true.
    pub fn engine_inventory_files(
        &self,
        seeds: &[SymbolAddress],
        engines: &EnginePool,
        selection: EngineInventorySelection,
        stopped: &dyn Fn() -> bool,
    ) -> Result<Vec<EngineInventoryFile>, RiftError> {
        let types = &selection.types;
        let sites = selection.references || types.definitions || types.extends || types.implements;
        if seeds.len() > 1 && sites {
            // The sites of an inventory read the captured edges of every seed, so they are
            // read in one pass instead of from the files of each seed.
            self.edges()?;
        }
        let mut grouped = BTreeMap::<ProjectPath, EngineInventoryFile>::new();
        let mut lines = BTreeMap::new();
        let mut declared_types = BTreeMap::new();
        for seed in seeds {
            if stopped() {
                return rift_error::errors::server::read_cancelled().fail();
            }
            let identity = SymbolAddress::parse(seed.as_str())?;
            for declaration in graph_bindings(self.index(), &identity)? {
                let file = declaration.file;
                if engines.engine_for(file.syntax().language()).is_none() {
                    continue;
                }
                let symbol = declaration.symbol;
                let group = inventory_file(&mut grouped, file, self.index().root())?;
                group.seeds.insert(seed.clone());
                let Some(range) = symbol.name_range else {
                    continue;
                };
                let index = lines
                    .entry(file.path().clone())
                    .or_insert_with(|| LineIndex::new(file.source()));
                if selection.types.definitions && !declared_types.contains_key(file.path()) {
                    declared_types.insert(file.path().clone(), types::declared_types(file)?);
                }
                let declared_type = declared_types
                    .get(file.path())
                    .and_then(|types| types.get(&range.start))
                    .map(Vec::as_slice);
                group.positions.push(InventoryPosition::new(
                    seed.clone(),
                    (symbol, range),
                    declared_type,
                    index,
                )?);
            }
        }
        let names = selection.references && !selection.reads_uses();
        let owners = if names {
            for file in self.declaring_files(seeds)? {
                if engines.engine_for(file.syntax().language()).is_some() {
                    inventory_file(&mut grouped, file, self.index().root())?;
                }
            }
            seeds.iter().cloned().collect()
        } else {
            BTreeSet::new()
        };
        let mut files = Vec::with_capacity(grouped.len());
        for mut group in grouped.into_values() {
            if stopped() {
                return rift_error::errors::server::read_cancelled().fail();
            }
            if selection.calls {
                let file = self
                    .index()
                    .file(&group.target.file.path)
                    .ok_or_else(graph_call_coverage)?;
                group.call_sites = inventory_call_sites(self, file, &group.seeds)?;
            }
            let file = self
                .index()
                .file(&group.target.file.path)
                .ok_or_else(graph_call_coverage)?;
            group.target_sites = targets::sites(self, file, &group.seeds, selection, &|_| true)?;
            if names {
                group.names = names::written(self, file, &owners)?;
            }
            files.push(group);
        }
        Ok(files)
    }
}

pub(super) async fn outgoing_calls(
    reads: &ReadService,
    engines: &EnginePool,
    roots: &CalleeRoots,
    seed: &SymbolAddress,
    deadline: Instant,
) -> Result<GraphCalls, RiftError> {
    let selection = EngineInventorySelection {
        calls: true,
        references: false,
        reference_sites: ReferenceSites::Uses,
        types: rift_search::sparql::TypeSelection::default(),
        enclosing: true,
        occurrences: None,
        batch_inputs: rift_lsp::correlation::PENDING_REQUESTS_MAX,
    };
    let mut answer: Option<GraphCalls> = None;
    let sources = super::DocumentSources::default();
    let seeds = std::slice::from_ref(seed);
    let files = reads.engine_inventory_files(seeds, engines, selection, &|| false)?;
    for file in files {
        let raw = file.read(engines, (selection, &sources), deadline).await?;
        let Some(raw) = raw else { continue };
        let inventory = raw
            .resolve(reads, roots)?
            .confirm_calls(reads, engines, deadline)
            .await;
        for (caller, mut calls) in inventory.calls {
            if &caller != seed {
                continue;
            }
            calls
                .edge_warnings
                .extend(inventory.warnings.iter().cloned());
            match &mut answer {
                Some(answer) => answer.merge(calls),
                None => answer = Some(calls),
            }
        }
    }
    match answer {
        Some(answer) => Ok(answer),
        None => super::captured_graph_calls(reads, seed, TraversalDirection::Out),
    }
}

fn inventory_file<'group>(
    grouped: &'group mut BTreeMap<ProjectPath, EngineInventoryFile>,
    file: &rift_index::IndexedFile,
    root: &std::path::Path,
) -> Result<&'group mut EngineInventoryFile, RiftError> {
    match grouped.entry(file.path().clone()) {
        std::collections::btree_map::Entry::Occupied(entry) => Ok(entry.into_mut()),
        std::collections::btree_map::Entry::Vacant(entry) => {
            Ok(entry.insert(EngineInventoryFile::new(file, root)?))
        }
    }
}

/// An engine's file answer, waiting for source location conversion on the worker pool.
#[derive(Debug)]
pub struct EngineInventoryAnswer {
    provider: EdgeProvider,
    path: ProjectPath,
    workspace_root: PathBuf,
    selection: EngineInventorySelection,
    encoding: PositionEncoding,
    calls: Vec<InventoryCalls>,
    references: Vec<(SymbolAddress, Vec<Location>)>,
    names: names::Answer,
    reference_definitions: super::ReferenceDefinitions,
    types: Vec<(SymbolAddress, Vec<Location>)>,
    heritage: Vec<InventoryHeritage>,
    definitions: Vec<InventoryDefinition>,
    targets: Vec<targets::Answer>,
    definition_callers: BTreeSet<SymbolAddress>,
    warnings: Vec<ReadWarning>,
}

/// Calls and references mapped to canonical local declarations.
#[derive(Clone, Debug)]
pub struct EngineInventory {
    /// Outgoing calls for each declaration the engine prepared.
    pub calls: Vec<(SymbolAddress, GraphCalls)>,
    /// Incoming references for each declaration the engine read.
    pub references: Vec<(SymbolAddress, GraphReferences)>,
    /// Inferred type edges between canonical declarations.
    pub types: Vec<rift_protocol::index::StoredEdge>,
    /// Inheritance and implementation edges between canonical declarations.
    pub heritage: Vec<rift_protocol::index::StoredEdge>,
    /// Readiness warnings carried by this file's engine answer.
    pub warnings: Vec<ReadWarning>,
    /// External reference, type and inheritance targets awaiting package placement.
    pub packages: Vec<PackageEdge>,
}

impl EngineInventory {
    /// Restores authored calls independently confirmed by engine references.
    /// Original disagreements and incomplete coverage remain in each answer.
    ///
    /// # Cancel safety
    /// Dropping the future cancels the current exchange and retains no inventory.
    pub async fn confirm_calls(
        mut self,
        reads: &ReadService,
        engines: &EnginePool,
        deadline: Instant,
    ) -> Self {
        let mut targets = super::call_evidence::TargetReferences::default();
        for (seed, calls) in &mut self.calls {
            *calls = super::call_evidence::confirm_reference_sites(
                reads,
                engines,
                seed,
                std::mem::take(calls),
                &mut targets,
                deadline,
            )
            .await;
            calls.original_ranges(reads);
        }
        for (_, references) in &mut self.references {
            references.original_ranges(reads);
        }
        super::original_edges(reads, &mut self.types);
        super::original_edges(reads, &mut self.heritage);
        for package in &mut self.packages {
            if let Some(span) = &mut package.source {
                super::original_span(reads, span);
            }
        }
        self
    }
}

impl EngineInventoryFile {
    /// `file` of the project at `root`, with nothing to ask about it yet.
    fn new(file: &rift_index::IndexedFile, root: &std::path::Path) -> Result<Self, RiftError> {
        Ok(Self {
            language: file.syntax().language().clone(),
            target: ReferenceTarget::file(root, root, file)?,
            positions: Vec::new(),
            seeds: BTreeSet::new(),
            call_sites: Vec::new(),
            target_sites: Vec::new(),
            names: Vec::new(),
            has_static_calls: file.syntax().static_facts().is_some(),
        })
    }

    /// Where the file stands in the project.
    #[must_use]
    pub const fn path(&self) -> &ProjectPath {
        &self.target.file.path
    }

    /// Reads this file in one exchange, with bounded groups of requests in flight.
    ///
    /// # Errors
    /// Returns an engine exchange, admission, or response bound failure.
    ///
    /// # Cancel safety
    /// Dropping the future leaves the session's pending answers for its next exchange.
    pub async fn read(
        &self,
        engines: &EnginePool,
        (selection, sources): (EngineInventorySelection, &super::DocumentSources),
        deadline: impl Into<EngineWalkDeadline>,
    ) -> Result<Option<EngineInventoryAnswer>, RiftError> {
        let sources = sources.clone();
        let Some(slot) = engines.engine_for(&self.language) else {
            return Ok(None);
        };
        let positions = self.positions.clone();
        let file = self.target.file.clone();
        let sites = self.call_sites.clone();
        let target_sites = self.target_sites.clone();
        let names = self.names.clone();
        let callers = self.seeds.clone();
        let has_static_calls = self.has_static_calls;
        let answered = slot
            .request_outgoing(
                self.target.opening(),
                move |session| {
                    let positions = positions.clone();
                    let mut file = file.clone();
                    let sites = sites.clone();
                    let target_sites = target_sites.clone();
                    let names = names.clone();
                    let callers = callers.clone();
                    let sources = sources.clone();
                    Box::pin(async move {
                        file.roots[0] = session.root().clone();
                        let path = file.path.clone();
                        let mut report =
                            read_positions(session, &file, &positions, (selection, &sources))
                                .await?;
                        if selection.calls
                            && has_static_calls
                            && session.capabilities().definitions.definition
                        {
                            read_definitions(
                                session,
                                &path,
                                &sites,
                                callers,
                                selection,
                                &mut report,
                            )
                            .await?;
                        }
                        targets::read(
                            session,
                            &path,
                            &target_sites,
                            selection.batch_inputs,
                            &mut report,
                        )
                        .await?;
                        names::read(session, &path, &names, selection.batch_inputs, &mut report)
                            .await?;
                        Ok(Some(report))
                    })
                },
                self.target.closing(),
                deadline,
            )
            .await
            .map_err(|error| slot.request_failure(&self.language, error))?;
        let (report, warnings) = match answered {
            OutgoingAnswer::Ready(report) => (report, Vec::new()),
            OutgoingAnswer::Unconfirmed(report) => (
                report,
                vec![super::readiness_unconfirmed_warning(&BTreeSet::from([
                    slot.name().to_owned(),
                ]))],
            ),
            OutgoingAnswer::Unprepared => return Ok(None),
        };
        Ok(Some(EngineInventoryAnswer {
            provider: slot.edge_provider(),
            path: self.target.file.path.clone(),
            workspace_root: slot.workspace_root().to_path_buf(),
            selection,
            encoding: report.encoding,
            calls: report.calls,
            references: report.references,
            names: report.names,
            reference_definitions: report.reference_definitions,
            types: report.types,
            heritage: report.heritage,
            definitions: report.definitions,
            targets: report.targets,
            definition_callers: report.definition_callers,
            warnings,
        }))
    }
}

#[derive(Debug)]
struct InventoryCalls {
    symbol: SymbolAddress,
    calls: Option<Vec<CallHierarchyOutgoingCall>>,
}

struct InventoryReport {
    encoding: PositionEncoding,
    calls: Vec<InventoryCalls>,
    references: Vec<(SymbolAddress, Vec<Location>)>,
    names: names::Answer,
    reference_definitions: super::ReferenceDefinitions,
    types: Vec<(SymbolAddress, Vec<Location>)>,
    heritage: Vec<InventoryHeritage>,
    definitions: Vec<InventoryDefinition>,
    targets: Vec<targets::Answer>,
    definition_callers: BTreeSet<SymbolAddress>,
    /// The declarations the engine prepared at addresses outside the project alone, for each
    /// hierarchy asked, with one of those addresses.
    unplaced: BTreeMap<&'static str, (usize, lsp_types::Uri)>,
}

impl InventoryReport {
    /// Counts one declaration of `file` when the engine prepared items for it and every one
    /// of their addresses, `uris`, lies outside the project.
    fn note_unplaced<'item>(
        &mut self,
        hierarchy: &'static str,
        file: &EngineFile,
        uris: impl IntoIterator<Item = &'item lsp_types::Uri>,
    ) {
        let mut uris = uris.into_iter().peekable();
        let Some(first) = uris.peek().copied() else {
            return;
        };
        if uris.all(|uri| file.is_outside(uri)) {
            self.unplaced
                .entry(hierarchy)
                .or_insert_with(|| (0, first.clone()))
                .0 += 1;
        }
    }

    fn supertypes(
        &mut self,
        seed: &SymbolAddress,
        selected: lsp_types::SymbolKind,
        neighbors: Vec<lsp_types::TypeHierarchyItem>,
        selection: EngineInventorySelection,
    ) {
        for neighbor in neighbors {
            let kind = if selected != lsp_types::SymbolKind::INTERFACE
                && neighbor.kind == lsp_types::SymbolKind::INTERFACE
            {
                EdgeKind::Implements
            } else {
                EdgeKind::Extends
            };
            if selected_heritage(selection, kind) {
                self.heritage.push(InventoryHeritage {
                    seed: seed.clone(),
                    kind,
                    direction: TraversalDirection::Out,
                    location: Location {
                        uri: neighbor.uri,
                        range: neighbor.selection_range,
                    },
                });
            }
        }
    }
}

#[derive(Debug)]
struct InventoryHeritage {
    seed: SymbolAddress,
    kind: EdgeKind,
    direction: TraversalDirection,
    location: Location,
}

async fn read_positions(
    session: &mut EngineSession,
    file: &EngineFile,
    positions: &[InventoryPosition],
    (selection, sources): (EngineInventorySelection, &super::DocumentSources),
) -> Result<InventoryReport, RiftError> {
    let path = &file.path;
    let encoding = session.capabilities().position_encoding;
    let mut report = InventoryReport {
        encoding,
        calls: Vec::new(),
        references: Vec::new(),
        names: names::Answer::default(),
        reference_definitions: BTreeMap::new(),
        types: Vec::new(),
        heritage: Vec::new(),
        definitions: Vec::new(),
        targets: Vec::new(),
        definition_callers: BTreeSet::new(),
        unplaced: BTreeMap::new(),
    };
    let maximum = selection
        .batch_inputs
        .clamp(1, rift_lsp::correlation::PENDING_REQUESTS_MAX);
    for chunk in positions.chunks(maximum) {
        let requests: Vec<_> = chunk
            .iter()
            .map(|position| {
                (
                    path.clone(),
                    match encoding {
                        PositionEncoding::Utf8 => position.utf8,
                        PositionEncoding::Utf16 => position.utf16,
                    },
                )
            })
            .collect();
        if selection.reads_uses() && session.capabilities().references {
            let answers = session.references_batch(&requests).await?;
            report.references.extend(
                chunk
                    .iter()
                    .zip(answers)
                    .map(|(position, answer)| (position.symbol.clone(), answer)),
            );
        }
        if selection.types.definitions {
            types::read(session, path, chunk, &requests, maximum, &mut report).await?;
        }
        if selection.types.extends || selection.types.implements {
            read_heritage(session, file, chunk, &requests, selection, &mut report).await?;
        }
        if selection.calls && session.capabilities().call_hierarchy {
            read_calls(session, file, chunk, &requests, maximum, &mut report).await?;
        }
    }
    for (hierarchy, (declarations, uri)) in &report.unplaced {
        file.warn_of_unplaced_items(hierarchy, *declarations, uri);
    }
    let locations: Vec<_> = report
        .references
        .iter()
        .flat_map(|(_, locations)| locations.iter().cloned())
        .collect();
    report.reference_definitions =
        super::reference_definitions(session, &locations, maximum, sources).await?;

    Ok(report)
}

async fn read_calls(
    session: &mut EngineSession,
    file: &EngineFile,
    positions: &[InventoryPosition],
    requests: &[(ProjectPath, Position)],
    maximum: usize,
    report: &mut InventoryReport,
) -> Result<(), RiftError> {
    let prepared = session.prepare_call_hierarchy_batch(requests).await?;
    let mut items = Vec::new();
    for ((position, (_, at)), prepared) in positions.iter().zip(requests).zip(prepared) {
        report.note_unplaced("callHierarchy", file, prepared.iter().map(|item| &item.uri));
        report.calls.push(InventoryCalls {
            symbol: position.symbol.clone(),
            calls: (!prepared.is_empty()).then(Vec::new),
        });
        let accepted: Vec<_> = prepared
            .into_iter()
            .filter(|item| {
                file.is_named_by(&item.uri)
                    && item.selection_range.start <= *at
                    && *at < item.selection_range.end
            })
            .collect();
        items.extend(
            accepted
                .into_iter()
                .map(|item| (report.calls.len() - 1, item)),
        );
    }
    for chunk in items.chunks(maximum) {
        let answers = session
            .outgoing_calls_batch(chunk.iter().map(|(_, item)| item.clone()).collect())
            .await?;
        for ((position, _), calls) in chunk.iter().zip(answers) {
            // `calls: None` reads as a declaration with no call hierarchy; an expired
            // request is an unknown answer, so the read stays incomplete as a whole.
            let BatchAnswer::Answered(calls) = calls else {
                return rift_error::errors::lsp::engine_analyzing()
                    .attempts(1_u64)
                    .fail();
            };

            let stored = report.calls[*position]
                .calls
                .as_mut()
                .ok_or_else(graph_call_coverage)?;
            stored.extend(calls);
        }
    }
    Ok(())
}

impl EngineInventoryAnswer {
    /// Places reference, type and inheritance targets the engine answered outside the
    /// workspace in their package or runtime sources, and groups the names written in a
    /// declaration by what they refer to; the warnings of both join the answer's.
    fn place_targets(
        &mut self,
        reads: &ReadService,
        roots: &CalleeRoots,
    ) -> Result<targets::Resolved, RiftError> {
        let mut targets = targets::Mapping {
            reads,
            roots,
            workspace: &self.workspace_root,
            encoding: self.encoding,
            provider: self.provider,
        }
        .resolve(
            std::mem::take(&mut self.types),
            std::mem::take(&mut self.heritage),
            std::mem::take(&mut self.targets),
        )?;
        self.warnings.append(&mut targets.warnings);
        let names = std::mem::take(&mut self.names);
        self.warnings.extend(names.warning());
        self.references.extend(names.by_target(
            reads,
            &self.workspace_root,
            (self.encoding, self.provider),
            &self.reference_definitions,
        )?);
        Ok(targets)
    }

    /// Maps returned locations against the captured index on the bounded worker pool.
    ///
    /// # Errors
    /// Returns invalid engine positions or exceeded occurrence bounds.
    pub fn resolve(
        mut self,
        reads: &ReadService,
        roots: &CalleeRoots,
    ) -> Result<EngineInventory, RiftError> {
        let targets = self.place_targets(reads, roots)?;
        let file = reads
            .index()
            .file(&self.path)
            .ok_or_else(graph_call_coverage)?;
        let held = CallGraphSource {
            seed_contribution: None,
            provider: self.provider,
            trees: [&self.workspace_root, reads.index().root()],
            source: file.source(),
            unit: crate::read::file_id(&self.path),
            direction: TraversalDirection::Out,
        };
        let mut calls = Vec::new();
        for reported in self.calls {
            let seed = reported.symbol;
            if reported.calls.is_none() && self.definition_callers.contains(&seed) {
                continue;
            }
            let identity = SymbolAddress::parse(seed.as_str())?;
            let captured = CapturedCalls::read(reads, &identity, TraversalDirection::Out)?;
            let answer = match reported.calls {
                Some(calls) => {
                    let engine = map_graph_calls(
                        reads,
                        roots,
                        &identity,
                        CalleeReport {
                            calls,
                            encoding: self.encoding,
                        },
                        &held,
                    )?;
                    captured.combine(engine)
                }
                None => captured.answer().unwrap_or_default(),
            };
            calls.push((seed, answer));
        }
        let sites = self
            .definitions
            .iter()
            .map(|definition| {
                (
                    definition.site.caller.clone(),
                    definition.site.source.clone(),
                    definition.site.at,
                )
            })
            .collect();
        let definitions = resolve_definitions(
            reads,
            (roots, &self.workspace_root),
            self.encoding,
            self.definition_callers,
            self.definitions,
            self.provider,
            !file.syntax().has_errors()
                && file
                    .syntax()
                    .static_facts()
                    .is_some_and(|facts| facts.unsupported_bindings().is_empty()),
        )?;
        let mut calls = calls::merge_calls(calls, definitions, sites);
        for (_, answer) in &mut calls {
            answer
                .edges
                .retain(|edge| edge.provider != EdgeProvider::Static);
        }
        let references = resolve_references(
            reads,
            &self.workspace_root,
            (self.encoding, self.provider),
            self.selection,
            self.references,
            self.reference_definitions,
        )?;
        let types = reads.inventory_type_edges(
            &self.workspace_root,
            self.encoding,
            targets.types,
            self.provider,
        )?;
        let heritage = resolve_heritage(
            reads,
            &self.workspace_root,
            self.encoding,
            targets.heritage,
            self.provider,
        )?;
        Ok(EngineInventory {
            packages: targets.packages,
            heritage,
            types,
            calls,
            references,
            warnings: self.warnings,
        })
    }
}

fn resolve_references(
    reads: &ReadService,
    root: &std::path::Path,
    (encoding, provider): (PositionEncoding, EdgeProvider),
    selection: EngineInventorySelection,
    reports: Vec<(SymbolAddress, Vec<Location>)>,
    definitions: super::ReferenceDefinitions,
) -> Result<Vec<(SymbolAddress, GraphReferences)>, RiftError> {
    let reference_definitions = std::sync::Arc::new(definitions);
    let mut mapping = super::ReferenceMapping::new(reads, root, encoding, provider)?;
    let mut references = Vec::new();
    for (seed, locations) in reports {
        let mut engine = super::map_inventory_references_with_mapping(
            &seed,
            ReferenceReport {
                locations,
                definitions: std::sync::Arc::clone(&reference_definitions),
                encoding,
                full: true,
            },
            selection.enclosing,
            &mut mapping,
        )?;
        if selection.occurrences.is_none() {
            let mut callers = BTreeSet::new();
            engine
                .occurrences
                .retain(|occurrence| callers.insert(occurrence.enclosing.clone()));
        }
        references.push((seed, engine));
    }
    Ok(references)
}

impl ReadService {
    fn inventory_type_edges(
        &self,
        root: &std::path::Path,
        encoding: PositionEncoding,
        reported: Vec<(SymbolAddress, Vec<Location>)>,
        provider: EdgeProvider,
    ) -> Result<Vec<rift_protocol::index::StoredEdge>, RiftError> {
        let roots = [
            rift_lsp::TreeRoot::new(root)?,
            rift_lsp::TreeRoot::new(self.index().root())?,
        ];
        let mut edges = BTreeSet::new();
        for (seed, locations) in reported {
            let targets = self.inventory_type_targets(&roots, encoding, locations)?;
            edges.extend(
                targets
                    .into_iter()
                    .filter(|target| target != &seed)
                    .map(|target| (seed.clone(), target)),
            );
        }
        Ok(edges
            .into_iter()
            .map(|(from, to)| {
                super::heritage_edges::edge_protocol(from, to, EdgeKind::HasType, provider)
            })
            .collect())
    }

    fn inventory_type_targets(
        &self,
        roots: &[rift_lsp::TreeRoot; 2],
        encoding: PositionEncoding,
        locations: Vec<Location>,
    ) -> Result<BTreeSet<SymbolAddress>, RiftError> {
        let mut targets = BTreeSet::new();
        for location in locations {
            let path = roots[0]
                .project_path(&location.uri)
                .or_else(|_| roots[1].project_path(&location.uri));
            let Ok(path) = path else { continue };
            if let Some(target) =
                super::project_definition(self, &path, (location.range, encoding), true)?
            {
                targets.insert(target);
            }
        }
        Ok(targets)
    }
}

async fn read_heritage(
    session: &mut EngineSession,
    file: &EngineFile,
    positions: &[InventoryPosition],
    requests: &[(ProjectPath, Position)],
    selection: EngineInventorySelection,
    report: &mut InventoryReport,
) -> Result<(), RiftError> {
    let selected: Vec<_> = positions
        .iter()
        .zip(requests)
        .filter(|(position, _)| position.type_declaration)
        .collect();
    if selected.is_empty() {
        return Ok(());
    }
    let requests: Vec<_> = selected
        .iter()
        .map(|(_, request)| (*request).clone())
        .collect();
    if session.capabilities().edges.type_hierarchy {
        let prepared = session.prepare_type_hierarchy_batch(&requests).await?;
        let mut items = Vec::new();
        for ((position, (_, at)), prepared) in selected.iter().zip(prepared) {
            report.note_unplaced("typeHierarchy", file, prepared.iter().map(|item| &item.uri));
            position.append_type_items(file, *at, prepared, &mut items);
        }
        read_supertypes(session, items, selection, report).await?;
    }
    if session.capabilities().edges.implementation && selection.types.implements {
        read_implementations(session, &selected, report).await?;
    }
    Ok(())
}

impl InventoryPosition {
    /// The declaration `symbol` of `address`, whose name stands at `name`. `declared_type`
    /// holds the offset of each name in its written type, and is `None` where it writes none.
    fn new(
        address: SymbolAddress,
        (symbol, name): (&rift_syntax::SyntaxSymbol, rift_syntax::ByteRange),
        declared_type: Option<&[usize]>,
        lines: &LineIndex,
    ) -> Result<Self, RiftError> {
        let offset = usize::try_from(name.start).map_err(|_| graph_call_coverage())?;
        let declared_type = declared_type
            .map(|offsets| {
                offsets
                    .iter()
                    .map(|offset| {
                        Ok((
                            lines.position(PositionEncoding::Utf8, *offset)?,
                            lines.position(PositionEncoding::Utf16, *offset)?,
                        ))
                    })
                    .collect::<Result<Vec<_>, RiftError>>()
            })
            .transpose()?;
        Ok(Self {
            symbol: address,
            utf8: lines.position(PositionEncoding::Utf8, offset)?,
            utf16: lines.position(PositionEncoding::Utf16, offset)?,
            declared_type,
            type_declaration: symbol.kinds.contains(&SymbolKind::Type),
            implementation_kind: super::heritage_edges::implementation_kind(symbol),
        })
    }

    fn append_type_items(
        &self,
        file: &EngineFile,
        at: Position,
        prepared: Vec<lsp_types::TypeHierarchyItem>,
        items: &mut Vec<(SymbolAddress, lsp_types::TypeHierarchyItem)>,
    ) {
        for item in prepared {
            if file.is_named_by(&item.uri)
                && item.selection_range.start <= at
                && at < item.selection_range.end
            {
                items.push((self.symbol.clone(), item));
            }
        }
    }
}

async fn read_implementations(
    session: &mut EngineSession,
    selected: &[(&InventoryPosition, &(ProjectPath, Position))],
    report: &mut InventoryReport,
) -> Result<(), RiftError> {
    // Class implementation results include indirect subclasses. Direct inheritance
    // comes from type hierarchy; implementation requests select interfaces and traits.
    let implementations: Vec<_> = selected
        .iter()
        .filter(|(position, _)| position.implementation_kind == Some(EdgeKind::Implements))
        .collect();
    let requests: Vec<_> = implementations
        .iter()
        .map(|(_, request)| (*request).clone())
        .collect();
    if requests.is_empty() {
        return Ok(());
    }
    let answers = session.implementation_batch(&requests).await?;
    for ((position, _), locations) in implementations.into_iter().zip(answers) {
        report
            .heritage
            .extend(locations.into_iter().map(|location| InventoryHeritage {
                seed: position.symbol.clone(),
                kind: EdgeKind::Implements,
                direction: TraversalDirection::In,
                location,
            }));
    }
    Ok(())
}

fn selected_heritage(selection: EngineInventorySelection, kind: EdgeKind) -> bool {
    match kind {
        EdgeKind::Extends => selection.types.extends,
        EdgeKind::Implements => selection.types.implements,
        _ => false,
    }
}

async fn read_supertypes(
    session: &mut EngineSession,
    items: Vec<(SymbolAddress, lsp_types::TypeHierarchyItem)>,
    selection: EngineInventorySelection,
    report: &mut InventoryReport,
) -> Result<(), RiftError> {
    let maximum = selection
        .batch_inputs
        .clamp(1, rift_lsp::correlation::PENDING_REQUESTS_MAX);
    for chunk in items.chunks(maximum) {
        let answers = session
            .supertype_edges_batch(chunk.iter().map(|(_, item)| item.clone()).collect())
            .await?;
        for ((seed, item), neighbors) in chunk.iter().zip(answers) {
            report.supertypes(seed, item.kind, neighbors, selection);
        }
    }
    Ok(())
}

fn resolve_heritage(
    reads: &ReadService,
    workspace_root: &std::path::Path,
    encoding: PositionEncoding,
    heritage: Vec<InventoryHeritage>,
    provider: EdgeProvider,
) -> Result<Vec<rift_protocol::index::StoredEdge>, RiftError> {
    let roots = [
        rift_lsp::TreeRoot::new(workspace_root)?,
        rift_lsp::TreeRoot::new(reads.index().root())?,
    ];
    let mut edges = Vec::new();
    for item in heritage {
        let path = roots[0]
            .project_path(&item.location.uri)
            .or_else(|_| roots[1].project_path(&item.location.uri));
        let Ok(path) = path else { continue };
        let neighbor =
            super::project_definition(reads, &path, (item.location.range, encoding), true)?;
        if item.kind == EdgeKind::Implements && item.direction == TraversalDirection::In {
            super::heritage_edges::edge_implementation(
                reads,
                &SymbolAddress::parse(item.seed.as_str())?,
                &path,
                (item.location.range, encoding),
                neighbor,
                provider,
                &mut edges,
            )?;
            continue;
        }
        if let Some(neighbor) = neighbor {
            if neighbor == item.seed {
                continue;
            }
            let (from, to) = match item.direction {
                TraversalDirection::Out => (item.seed, neighbor),
                TraversalDirection::In => (neighbor, item.seed),
            };
            edges.push(super::heritage_edges::edge_protocol(
                from, to, item.kind, provider,
            ));
        } else if item.direction == TraversalDirection::In {
            super::heritage_edges::edge_impl_header(
                reads,
                &SymbolAddress::parse(item.seed.as_str())?,
                &path,
                (item.location.range, encoding),
                item.kind,
                provider,
                &mut edges,
            )?;
        }
    }
    Ok(edges)
}

#[derive(Clone, Debug)]
struct InventoryCallSite {
    name: String,
    caller: SymbolAddress,
    source: rift_protocol::read::SourceUnitSpan,
    callee: rift_protocol::read::TextRange,
    utf8: Position,
    utf16: Position,
    at: u64,
}

#[derive(Debug)]
struct InventoryDefinition {
    site: InventoryCallSite,
    locations: Vec<Location>,
}

fn inventory_call_sites(
    reads: &ReadService,
    file: &rift_index::IndexedFile,
    seeds: &BTreeSet<SymbolAddress>,
) -> Result<Vec<InventoryCallSite>, RiftError> {
    let Some(facts) = file.syntax().static_facts() else {
        return Ok(Vec::new());
    };
    let lines = LineIndex::new(file.source());
    let mut sites = Vec::new();
    for call in facts.calls() {
        let Some(caller) =
            super::edge_enclosing_symbol(reads, file, call.range.start, call.range.end)?
        else {
            continue;
        };
        if !seeds.contains(&caller) {
            continue;
        }
        let start = usize::try_from(call.callee_range.start).map_err(|_| graph_call_coverage())?;
        let end = usize::try_from(call.callee_range.end).map_err(|_| graph_call_coverage())?;
        let text = file
            .source()
            .get(start..end)
            .ok_or_else(graph_call_coverage)?;
        let offset = text
            .char_indices()
            .next_back()
            .map(|(offset, _)| start + offset)
            .ok_or_else(graph_call_coverage)?;
        let name = match call.callee {
            rift_syntax::StaticCallee::Member { member, .. } => file
                .source()
                .get(
                    usize::try_from(member.start).map_err(|_| graph_call_coverage())?
                        ..usize::try_from(member.end).map_err(|_| graph_call_coverage())?,
                )
                .ok_or_else(graph_call_coverage)?,
            _ => text.rsplit("::").next().unwrap_or(text),
        };
        sites.push(InventoryCallSite {
            name: name.to_owned(),
            callee: rift_protocol::read::TextRange {
                start: call.callee_range.start,
                end: call.callee_range.end,
            },
            at: offset as u64,
            caller,
            source: rift_protocol::read::SourceUnitSpan {
                unit: crate::read::file_id(file.path()),
                range: rift_protocol::read::TextRange {
                    start: call.range.start,
                    end: call.range.end,
                },
            },
            utf8: lines.position(PositionEncoding::Utf8, offset)?,
            utf16: lines.position(PositionEncoding::Utf16, offset)?,
        });
    }
    Ok(sites)
}

async fn read_definitions(
    session: &mut EngineSession,
    path: &ProjectPath,
    sites: &[InventoryCallSite],
    callers: BTreeSet<SymbolAddress>,
    selection: EngineInventorySelection,
    report: &mut InventoryReport,
) -> Result<(), RiftError> {
    report.definition_callers = callers;
    let encoding = session.capabilities().position_encoding;
    let maximum = selection
        .batch_inputs
        .clamp(1, rift_lsp::correlation::PENDING_REQUESTS_MAX);
    for chunk in sites.chunks(maximum) {
        let positions: Vec<_> = chunk
            .iter()
            .map(|site| {
                (
                    path.clone(),
                    match encoding {
                        PositionEncoding::Utf8 => site.utf8,
                        PositionEncoding::Utf16 => site.utf16,
                    },
                )
            })
            .collect();
        let answers = session.definition_batch(&positions).await?;
        for (site, locations) in chunk.iter().zip(answers) {
            report.definitions.push(InventoryDefinition {
                site: site.clone(),
                locations,
            });
        }
    }
    Ok(())
}

fn resolve_definitions(
    reads: &ReadService,
    (packages, workspace_root): (&CalleeRoots, &std::path::Path),
    encoding: PositionEncoding,
    callers: BTreeSet<SymbolAddress>,
    definitions: Vec<InventoryDefinition>,
    provider: EdgeProvider,
    source_complete: bool,
) -> Result<Vec<(SymbolAddress, GraphCalls)>, RiftError> {
    let mut calls: BTreeMap<_, _> = callers
        .into_iter()
        .map(|caller| {
            (
                caller,
                GraphCalls {
                    complete: source_complete,
                    ..GraphCalls::default()
                },
            )
        })
        .collect();
    for definition in definitions {
        let answer = calls.entry(definition.site.caller.clone()).or_default();
        if definition.locations.is_empty() {
            answer.complete = false;
        }
        let caller = SymbolAddress::parse(definition.site.caller.as_str())?;
        for location in definition.locations {
            let file = super::callee_file(
                packages,
                &[workspace_root, reads.index().root()],
                &caller,
                super::NamedCallee {
                    provider,
                    uri: &location.uri,
                    name: &definition.site.name,
                    position: location.range.start,
                    encoding,
                },
            )?;
            let target = match file {
                super::CalleeFile::Project(path) => super::project_definition_target(
                    reads,
                    &path,
                    (location.range, encoding),
                    false,
                )?,
                super::CalleeFile::Package(target) => {
                    answer
                        .packages
                        .push((target, vec![definition.site.source.clone()]));
                    continue;
                }
                super::CalleeFile::Unaddressed => None,
            };
            let Some((target, contribution)) = target else {
                rift_tracing::warn!(
                    component = "engine",
                    caller = definition.site.caller.as_str(),
                    uri = location.uri.as_str(),
                    "engine definition names no established declaration"
                );
                continue;
            };
            let before = answer.edges.len();
            answer.push_local(
                &definition.site.caller,
                target,
                vec![definition.site.source.clone()],
                TraversalDirection::Out,
                provider,
            );
            for edge in &mut answer.edges[before..] {
                edge.target_source = Some(contribution.clone());
                edge.occurrence = Some(rift_protocol::read::SourceUnitSpan {
                    unit: definition.site.source.unit.clone(),
                    range: definition.site.callee.clone(),
                });
            }
        }
    }
    calls
        .into_iter()
        .map(|(seed, answer)| {
            let identity = SymbolAddress::parse(seed.as_str())?;
            let captured = CapturedCalls::read(reads, &identity, TraversalDirection::Out)?;
            Ok((seed, captured.combine_external(answer)))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rift_core::{SourceVisibility, TextFileInclusion};
    use rift_index::WorkspaceIndexLimits;
    use rift_protocol::configuration::HistoryConfiguration;

    fn assert_definition_claims(
        reads: &ReadService,
        path: &ProjectPath,
        address: &str,
        site: &InventoryCallSite,
        answer: &GraphCalls,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use rift_protocol::{
            context::{LocalContext, ResolverInputs},
            identity::SourceAddress,
            symbol_read::SymbolCandidatesParams,
        };
        let context = LocalContext::capture(
            SourceAddress::parse(&format!(
                "rift://source?namespace=local&project=app&worktree=main&path={path}"
            ))?,
            ResolverInputs::default(),
        )
        .map_err(|reason| format!("{reason:?}"))?;
        let request: SymbolCandidatesParams =
            serde_json::from_value(serde_json::json!({"fqdn":address}))?;
        let claims = rift_index::ProviderClaims {
            refusals: BTreeSet::new(),
            rows: answer.edges.clone(),
            coverage: BTreeMap::from([(EdgeProvider::Lsp, true)]),
            declared: Vec::new(),
        };
        let publication = reads
            .index()
            .occurrence_publication(
                &context,
                &request,
                &[TraversalDirection::Out, TraversalDirection::In],
                &claims,
            )
            .map_err(|reason| format!("{reason:?}"))?;
        let selection = rift_provider::OccurrenceSelection {
            symbol: request,
            direction: TraversalDirection::Out,
            providers: BTreeSet::from([EdgeProvider::Lsp]),
            kinds: BTreeSet::from([EdgeKind::Calls]),
        };
        let read = reads
            .occurrence_read(&publication, &context, &selection)?
            .map_err(|reason| format!("{reason:?}"))?;
        assert_eq!(read.candidates.len(), 1);
        assert_eq!(read.candidates[0].records.len(), 1);
        let records = publication
            .records()
            .iter()
            .filter(|row| row.provider == EdgeProvider::Lsp)
            .collect::<Vec<_>>();
        assert_eq!(records.len(), 1, "{:?}", publication.records());
        let claim = records[0];
        assert_eq!(claim.target.candidate.owner, answer.edges[0].to);
        assert_eq!(
            claim
                .target
                .source
                .as_ref()
                .and_then(|source| source.range()),
            answer.edges[0]
                .target_source
                .as_ref()
                .map(|source| &source.range)
        );
        assert_eq!(claim.source.range(), Some(&site.callee));
        assert_eq!(
            claim.key,
            format!("{}-{}", site.callee.start, site.callee.end)
        );
        assert_eq!(
            claim.derivation,
            rift_protocol::read::EdgeDerivation::Resolution
        );
        assert_eq!(claim.kinds, [EdgeKind::Calls]);
        let incoming = rift_provider::OccurrenceSelection {
            symbol: SymbolCandidatesParams {
                fqdn: claim.target.symbol.clone(),
                source: claim.target.source.clone(),
                binding: Some(claim.target.candidate.binding.clone()),
                ..selection.symbol.clone()
            },
            direction: TraversalDirection::In,
            ..selection
        };
        let publication = reads
            .index()
            .occurrence_publication(
                &context,
                &incoming.symbol,
                &[TraversalDirection::In],
                &claims,
            )
            .map_err(|reason| format!("{reason:?}"))?;
        let read = reads
            .occurrence_read(&publication, &context, &incoming)?
            .map_err(|reason| format!("{reason:?}"))?;
        assert_eq!(read.candidates.len(), 1);
        assert_eq!(read.candidates[0].records.len(), 1);
        assert_eq!(read.candidates[0].identity.owner(), &answer.edges[0].to);
        Ok(())
    }

    #[test]
    fn captured_calls_still_read_the_engine_definition() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        std::fs::write(
            directory.path().join("graph.ts"),
            "function helper() {}\nexport function caller() { helper(); }\n",
        )?;
        let reads = ReadService::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;
        let file = reads
            .index()
            .file(&ProjectPath::new("graph.ts")?)
            .ok_or("file")?;
        let (seeds, _) = reads.local_search_view_input()?.inventory_seeds()?;
        let caller = seeds
            .into_iter()
            .find(|seed| seed.as_str().ends_with("#caller"))
            .ok_or("caller")?;
        assert_eq!(
            inventory_call_sites(&reads, file, &BTreeSet::from([caller]))?.len(),
            1
        );
        Ok(())
    }

    /// The reads of a project in TypeScript and Python, and a pool that serves Python alone.
    fn python_served(
        root: &std::path::Path,
    ) -> Result<(ReadService, EnginePool), Box<dyn std::error::Error>> {
        std::fs::write(root.join("one.ts"), "export function one() {}\n")?;
        std::fs::write(root.join("two.py"), "def two():\n    pass\n")?;
        let reads = ReadService::build(
            root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;
        let key = crate::LspProcessKey::named("python");
        let configuration = serde_json::from_value(serde_json::json!({ "command": ["unused"] }))?;
        let engines = EnginePool::new(
            root,
            BTreeMap::from([(key.clone(), configuration)]),
            BTreeMap::from([("python".to_owned(), key)]),
        );
        Ok((reads, engines))
    }

    fn references() -> EngineInventorySelection {
        EngineInventorySelection {
            calls: true,
            references: true,
            reference_sites: ReferenceSites::Uses,
            types: rift_search::sparql::TypeSelection::default(),
            enclosing: true,
            occurrences: None,
            batch_inputs: 1,
        }
    }

    /// A project of two languages asks its one engine about the files that engine serves.
    #[test]
    fn a_file_in_a_language_no_engine_serves_is_left_out() -> Result<(), Box<dyn std::error::Error>>
    {
        let directory = tempfile::tempdir()?;
        let (reads, engines) = python_served(directory.path())?;
        let (seeds, _) = reads.local_search_view_input()?.inventory_seeds()?;
        assert!(
            seeds.iter().any(|seed| seed.as_str().ends_with("#one")),
            "{seeds:?}"
        );
        let files = reads.engine_inventory_files(&seeds, &engines, references(), &|| false)?;
        let paths: Vec<_> = files.iter().map(|file| &file.target.file.path).collect();
        assert_eq!(paths, [&ProjectPath::new("two.py")?]);
        Ok(())
    }

    /// An engine is asked about the project only for edges that the declarations of the address
    /// do not name.
    #[test]
    fn the_edges_of_an_address_decide_what_an_engine_is_asked()
    -> Result<(), Box<dyn std::error::Error>> {
        use EngineInventoryScope::{Address, Naming, Nothing, Project};
        use TraversalDirection::{In, Out};

        let directory = tempfile::tempdir()?;
        let root = directory.path();
        std::fs::write(root.join("base.py"), "class Base:\n    pass\n")?;
        let (reads, engines) = python_served(root)?;
        let (mut addresses, _) = reads.local_search_view_input()?.inventory_seeds()?;
        addresses.push(SymbolAddress::parse(
            "rift://symbol/python/requests#Session",
        )?);
        for (name, kind, direction, expected) in [
            ("#two", EdgeKind::References, Out, Address),
            ("#two", EdgeKind::Extends, Out, Address),
            ("#two", EdgeKind::HasType, In, Nothing),
            ("#Base", EdgeKind::Extends, In, Naming { inferring: true }),
            ("#Base", EdgeKind::HasType, In, Naming { inferring: true }),
            ("#one", EdgeKind::References, In, Project),
            // A type of a dependency, which declares nothing in the project.
            ("#Session", EdgeKind::Extends, In, Project),
            ("#Session", EdgeKind::References, Out, Nothing),
            // No engine serves the file of this one.
            ("#one", EdgeKind::References, Out, Project),
        ] {
            let address = addresses
                .iter()
                .find(|address| address.as_str().ends_with(name))
                .ok_or(name)?;
            let scope = reads.engine_inventory_scope(address, (kind, direction), &engines)?;
            assert_eq!(scope, expected, "{name} {kind:?} {direction:?}");
        }
        Ok(())
    }

    /// `a + b` calls `plus` and writes no name, so the names in a Kotlin declaration are not all
    /// it refers to.
    #[test]
    fn kotlin_alone_refers_to_what_it_does_not_name() {
        use rift_protocol::language::ShippedLanguage;

        for (language, expected) in [
            (ShippedLanguage::Kotlin, false),
            (ShippedLanguage::KotlinScript, false),
            (ShippedLanguage::Java, true),
            (ShippedLanguage::Python, true),
            (ShippedLanguage::Rust, true),
            (ShippedLanguage::TypeScript, true),
        ] {
            let names = super::scope::names_every_use(&language.language());
            assert_eq!(names, expected, "{language:?}");
        }
    }

    /// The language server of a Kotlin declaration is asked about the project, that of a Java one
    /// about the declaration alone.
    #[test]
    fn the_references_of_a_kotlin_declaration_are_read_from_the_project()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        std::fs::write(root.join("three.kt"), "fun three(a: Int, b: Int) = a + b\n")?;
        std::fs::write(root.join("Four.java"), "class Four { void four() {} }\n")?;
        let (reads, _) = python_served(root)?;
        let key = crate::LspProcessKey::named("jvm");
        let configuration = serde_json::from_value(serde_json::json!({ "command": ["unused"] }))?;
        let engines = EnginePool::new(
            root,
            BTreeMap::from([(key.clone(), configuration)]),
            BTreeMap::from([("kotlin".to_owned(), key.clone()), ("java".to_owned(), key)]),
        );
        let (addresses, _) = reads.local_search_view_input()?.inventory_seeds()?;
        for (name, expected) in [
            ("#ThreeKt/three", EngineInventoryScope::Project),
            ("#Four/four", EngineInventoryScope::Address),
        ] {
            let address = addresses
                .iter()
                .find(|address| address.as_str().ends_with(name))
                .ok_or(name)?;
            let edges = (EdgeKind::References, TraversalDirection::Out);
            let scope = reads.engine_inventory_scope(address, edges, &engines)?;
            assert_eq!(scope, expected, "{name}");
        }
        Ok(())
    }

    /// Nobody waits for the read any more at its first look, or once its declarations are
    /// grouped and its files begin.
    #[test]
    fn a_stopped_inventory_ends_at_its_next_look() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let (reads, engines) = python_served(directory.path())?;
        let (seeds, _) = reads.local_search_view_input()?.inventory_seeds()?;
        for awaited in [0, seeds.len()] {
            let looks = std::cell::Cell::new(0_usize);
            let stopped = || looks.replace(looks.get() + 1) >= awaited;
            let error = reads
                .engine_inventory_files(&seeds, &engines, references(), &stopped)
                .expect_err("nobody waits for the read");
            assert_eq!(
                error.slug(),
                rift_error::errors::server::read_cancelled::SLUG
            );
        }
        Ok(())
    }

    #[test]
    fn call_definitions_select_the_local_binding_instead_of_its_helper()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let source =
            "function helper() {}\nconst local = helper;\nexport function caller() { local(); }\n";
        std::fs::write(directory.path().join("graph.ts"), source)?;
        let reads = ReadService::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;
        let path = ProjectPath::new("graph.ts")?;
        let file = reads.index().file(&path).ok_or("file")?;
        let (seeds, _) = reads.local_search_view_input()?.inventory_seeds()?;
        let caller = seeds
            .iter()
            .find(|seed| seed.as_str().ends_with("#caller"))
            .ok_or("caller")?;
        let local = seeds
            .iter()
            .find(|seed| seed.as_str().ends_with("#local"))
            .ok_or("local")?;
        let sites = inventory_call_sites(&reads, file, &BTreeSet::from([caller.clone()]))?;
        assert_eq!(
            sites.len(),
            1,
            "a captured call still requires engine definition resolution"
        );
        let uri = rift_lsp::TreeRoot::new(directory.path())?.document_uri(&path)?;
        let calls = resolve_definitions(
            &reads,
            (&CalleeRoots::default(), directory.path()),
            PositionEncoding::Utf8,
            BTreeSet::from([caller.clone()]),
            vec![InventoryDefinition {
                site: sites[0].clone(),
                locations: vec![Location {
                    uri,
                    range: lsp_types::Range::new(Position::new(1, 6), Position::new(1, 11)),
                }],
            }],
            EdgeProvider::Lsp,
            true,
        )?;
        let [(_, answer)] = calls.as_slice() else {
            panic!("one caller")
        };
        assert_eq!(
            answer.local,
            vec![(local.clone(), vec![sites[0].source.clone()])]
        );
        assert_definition_claims(
            &reads,
            &path,
            "rift://symbol/typescript/graph#caller",
            &sites[0],
            answer,
        )?;
        Ok(())
    }

    #[test]
    fn call_definitions_keep_admitted_package_targets_complete()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let installed = tempfile::tempdir()?;
        std::fs::write(
            directory.path().join("Cargo.toml"),
            "[package]\nname = 'fixture'\nversion = '0.1.0'\n[lib]\npath = 'lib.rs'\n[dependencies]\ndependency = '1'\n",
        )?;
        std::fs::write(
            directory.path().join("lib.rs"),
            "use dependency::alias;\npub fn caller() { alias(); }\n",
        )?;
        let reads = ReadService::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;
        let path = ProjectPath::new("lib.rs")?;
        let file = reads.index().file(&path).ok_or("file")?;
        let (seeds, _) = reads.local_search_view_input()?.inventory_seeds()?;
        let caller = seeds
            .into_iter()
            .find(|seed| seed.as_str().ends_with("#caller"))
            .ok_or("caller")?;
        let sites = inventory_call_sites(&reads, file, &BTreeSet::from([caller.clone()]))?;
        let package = rift_core::PackageIdentity {
            manager: "cargo".to_owned(),
            registry: "crates.io".to_owned(),
            name: "dependency".to_owned(),
            version: "1.0.0".to_owned(),
        };
        let root = rift_lsp::TreeRoot::new(installed.path())?;
        let roots = CalleeRoots::from_packages(vec![rift_lsp::uri::PackageRoot::new(
            root.clone(),
            package,
        )]);
        let location = Location {
            uri: root.document_uri(&ProjectPath::new("src/lib.rs")?)?,
            range: lsp_types::Range::new(Position::new(2, 7), Position::new(2, 13)),
        };
        let calls = resolve_definitions(
            &reads,
            (&roots, directory.path()),
            PositionEncoding::Utf8,
            BTreeSet::from([caller.clone()]),
            vec![InventoryDefinition {
                site: sites[0].clone(),
                locations: vec![location.clone()],
            }],
            EdgeProvider::Lsp,
            true,
        )?;
        let [(_, answer)] = calls.as_slice() else {
            panic!("one caller")
        };
        assert!(answer.complete);
        let spelled = SymbolAddress::parse("rift://symbol/rust/dependency#alias")
            .expect("canonical symbol FQDN");
        assert_eq!(
            answer.local,
            vec![(spelled.clone(), vec![sites[0].source.clone()])]
        );
        assert!(answer.corroboration.is_empty());
        assert!(
            answer
                .edges
                .iter()
                .any(|edge| edge.to == spelled && edge.provider == EdgeProvider::Static)
        );
        let [(target, ranges)] = answer.packages.as_slice() else {
            panic!("one admitted target")
        };
        assert_eq!(target.position(), location.range.start);
        assert_eq!(target.path().as_str(), "src/lib.rs");
        assert_eq!(ranges, &[sites[0].source.clone()]);
        assert_package_call_replaces_local(calls, &sites[0], &spelled);
        Ok(())
    }

    fn assert_package_call_replaces_local(
        calls: Vec<(SymbolAddress, GraphCalls)>,
        site: &InventoryCallSite,
        spelled: &SymbolAddress,
    ) {
        let seed = calls[0].0.clone();
        let merged = calls::merge_calls(
            vec![(
                seed.clone(),
                GraphCalls {
                    local: vec![(seed.clone(), vec![site.source.clone()])],
                    complete: true,
                    ..GraphCalls::default()
                },
            )],
            calls,
            vec![(seed, site.source.clone(), site.at)],
        );
        assert!(
            merged[0]
                .1
                .local
                .iter()
                .all(|(target, _)| target == spelled),
            "the dependency keeps its static spelling and replaces a conflicting local target"
        );
        assert_eq!(merged[0].1.packages.len(), 1);
        assert!(merged[0].1.complete);
    }

    #[test]
    fn implementation_answers_keep_only_direct_implements() -> Result<(), Box<dyn std::error::Error>>
    {
        let directory = tempfile::tempdir()?;
        let source = "interface Parent {}\ninterface Child extends Parent {}\ninterface Grandchild extends Child {}\nclass Direct implements Parent {}\nclass Inherited extends Direct {}\n";
        std::fs::write(directory.path().join("graph.ts"), source)?;
        let reads = ReadService::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;
        let (seeds, _) = reads.local_search_view_input()?.inventory_seeds()?;
        let parent = seeds
            .iter()
            .find(|seed| seed.as_str().ends_with("#Parent"))
            .ok_or("Parent")?;
        let direct = seeds
            .iter()
            .find(|seed| seed.as_str().ends_with("#Direct"))
            .ok_or("Direct")?;
        let path = ProjectPath::new("graph.ts")?;
        let uri = rift_lsp::TreeRoot::new(directory.path())?.document_uri(&path)?;
        let heritage = [(1, 15), (2, 20), (3, 12), (4, 15)]
            .into_iter()
            .map(|(line, end)| InventoryHeritage {
                seed: parent.clone(),
                kind: EdgeKind::Implements,
                direction: TraversalDirection::In,
                location: Location {
                    uri: uri.clone(),
                    range: lsp_types::Range {
                        start: Position::new(line, if line < 3 { 10 } else { 6 }),
                        end: Position::new(line, end),
                    },
                },
            })
            .collect();
        let edges = resolve_heritage(
            &reads,
            directory.path(),
            PositionEncoding::Utf8,
            heritage,
            EdgeProvider::Lsp,
        )?;
        assert_eq!(
            edges.len(),
            1,
            "interfaces extend; a subclass does not add an indirect implements edge: {edges:?}"
        );
        assert_eq!(&edges[0].from, direct);
        assert_eq!(&edges[0].to, parent);
        Ok(())
    }

    /// rust-analyzer answers `textDocument/implementation` on a trait with the implementing
    /// type of each `impl` header, not with the trait the stored edge occurs at.
    #[test]
    fn implementation_answers_naming_the_implementing_type_confirm_the_stored_edge()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        std::fs::write(
            directory.path().join("Cargo.toml"),
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[lib]\npath = \"lib.rs\"\n",
        )?;
        let source = "pub trait Shape {\n    fn area(&self) -> f64;\n}\npub struct Square;\npub struct Circle;\nimpl Shape for Square {\n    fn area(&self) -> f64 {\n        1.0\n    }\n}\nimpl Shape for Circle {\n    fn area(&self) -> f64 {\n        3.0\n    }\n}\n";
        std::fs::write(directory.path().join("lib.rs"), source)?;
        let reads = ReadService::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;
        let (seeds, _) = reads.local_search_view_input()?.inventory_seeds()?;
        let seed = |name: &str| {
            seeds
                .iter()
                .find(|seed| seed.as_str().ends_with(name))
                .cloned()
                .ok_or_else(|| format!("seed {name}"))
        };
        let shape = seed("#Shape")?;
        let path = ProjectPath::new("lib.rs")?;
        let uri = rift_lsp::TreeRoot::new(directory.path())?.document_uri(&path)?;
        // `impl Shape for Square {`: the implementing type starts at column 15.
        let heritage = [5, 10]
            .into_iter()
            .map(|line| InventoryHeritage {
                seed: shape.clone(),
                kind: EdgeKind::Implements,
                direction: TraversalDirection::In,
                location: Location {
                    uri: uri.clone(),
                    range: lsp_types::Range {
                        start: Position::new(line, 15),
                        end: Position::new(line, 21),
                    },
                },
            })
            .collect();
        let edges = resolve_heritage(
            &reads,
            directory.path(),
            PositionEncoding::Utf8,
            heritage,
            EdgeProvider::Lsp,
        )?;
        let pairs: Vec<_> = edges
            .iter()
            .map(|edge| (edge.from.clone(), edge.to.clone(), edge.provider))
            .collect();
        assert_eq!(
            pairs,
            [
                (seed("#Square")?, shape.clone(), EdgeProvider::Lsp),
                (seed("#Circle")?, shape, EdgeProvider::Lsp),
            ],
            "each impl header confirms its own stored edge: {edges:?}"
        );
        Ok(())
    }
}
