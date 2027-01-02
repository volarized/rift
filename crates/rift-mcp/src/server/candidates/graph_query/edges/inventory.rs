//! Engine inventory acquisition retained with its published source.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use futures_util::{StreamExt, stream};
use rift_error::RiftError;
use rift_protocol::edge_read::QueryOccurrence;
use rift_protocol::identity::SymbolAddress;
use rift_protocol::read::{EdgeKind, ReadWarning, TraversalDirection};

use super::{AcquiredAdjacency, RequestDeadline, ResolvedWorkspace, RiftMcp, coverage_failure};

mod begun;
mod cache;
mod installation;
use begun::Answers;
pub(crate) use cache::EngineInventoryCache;
use cache::{InventoryAsked, InventoryKey};
pub(crate) use installation::Installation;

#[cfg(test)]
tokio::task_local! {
    /// Counts the reads that prepare questions for language servers.
    static ENGINE_PREPARATIONS: Arc<std::sync::atomic::AtomicUsize>;
    /// Counts the files those reads ask language servers about.
    pub(in crate::server::candidates::graph_query) static FILES_ASKED:
        Arc<std::sync::atomic::AtomicUsize>;
    /// Runs on the worker at the start of such a preparation, with the token that ends it.
    static PREPARATION_STARTED: PreparationStarted;
}

#[cfg(test)]
type PreparationStarted = Arc<dyn Fn(&tokio_util::sync::CancellationToken) + Send + Sync>;

/// The declarations an inventory read asks language servers about.
#[derive(Clone, Copy)]
enum InventorySeeds<'seeds> {
    /// A walk from these declarations.
    Declarations(&'seeds [SymbolAddress]),
    /// A whole-project query that also reads the captured occurrence records.
    Captured(&'seeds [SymbolAddress]),
    /// Both ends of every call are selected by name.
    Named(&'seeds [SymbolAddress]),
    /// These declarations, for the edges that end at one of `project`.
    Inferring {
        seeds: &'seeds [SymbolAddress],
        project: &'seeds BTreeSet<SymbolAddress>,
    },
    /// Each Rust and Java declaration that can have an edge of a type kind to this type of
    /// the project.
    Incoming(&'seeds SymbolAddress),
}

impl InventorySeeds<'_> {
    /// The addresses, and whether the read asks for the edges that reach them.
    fn held(self) -> (Vec<SymbolAddress>, bool) {
        match self {
            Self::Declarations(seeds)
            | Self::Captured(seeds)
            | Self::Named(seeds)
            | Self::Inferring { seeds, .. } => (seeds.to_vec(), false),
            Self::Incoming(address) => (vec![address.clone()], true),
        }
    }

    fn asked(self) -> InventoryAsked {
        match self {
            Self::Declarations(_) | Self::Captured(_) => InventoryAsked::Project,
            Self::Named(seeds) => InventoryAsked::Named(seeds.to_vec()),
            Self::Inferring { .. } => InventoryAsked::Inferring,
            Self::Incoming(address) => InventoryAsked::Incoming(address.clone()),
        }
    }
}

/// The answers held for some files, and the files that are left.
type KnownAnswers = (
    Vec<Arc<begun::AnsweredFile>>,
    Vec<rift_server::EngineInventoryFile>,
);

/// The questions about `seeds`, or with `incoming` those for the edges that reach the one seed.
fn inventory_files(
    reads: &rift_server::ReadService,
    (seeds, incoming): (&[SymbolAddress], bool),
    engines: &rift_server::EnginePool,
    selection: rift_server::EngineInventorySelection,
    awaited: &tokio_util::sync::CancellationToken,
) -> Result<Vec<rift_server::EngineInventoryFile>, RiftError> {
    let stopped = || awaited.is_cancelled();
    match seeds {
        [target] if incoming => reads.engine_incoming_files(target, engines, selection, &stopped),
        _ => reads.engine_inventory_files(seeds, engines, selection, &stopped),
    }
}

/// The declarations an inventory read walks and the facts it reads for each.
#[derive(Clone, Copy)]
struct InventorySelection<'seeds> {
    seeds: InventorySeeds<'seeds>,
    facts: rift_server::EngineInventorySelection,
}

/// Calls and references one whole-inventory read collected, and whether part of the
/// inventory is missing from them.
#[derive(Debug, Default)]
pub(super) struct InventoryRead {
    pub(super) local: Vec<QueryOccurrence>,
    pub(super) outgoing_references: BTreeMap<SymbolAddress, Vec<usize>>,
    pub(super) calls: BTreeMap<SymbolAddress, rift_server::GraphCalls>,
    packages: Vec<rift_server::PackageEdge>,
    pub(super) installed: BTreeMap<SymbolAddress, Arc<super::InstalledTarget>>,
    /// The other installed declarations of an address `installed` holds: in another file, in
    /// another release, or at another place of the same file.
    pub(super) installed_witnesses: BTreeMap<SymbolAddress, Vec<Arc<super::InstalledTarget>>>,
    /// The declarations the global index named.
    pub(super) published: BTreeMap<SymbolAddress, Vec<Arc<super::retained::Record>>>,
    pub(super) named_package_symbols: BTreeMap<
        SymbolAddress,
        (
            rift_protocol::read::Symbol,
            rift_search::sparql::RevisionIri,
        ),
    >,
    pub(super) edge_facts: Vec<rift_protocol::index::StoredEdge>,
    outgoing_edges: BTreeMap<SymbolAddress, Vec<usize>>,
    incoming_edges: BTreeMap<SymbolAddress, Vec<usize>>,
    pub(super) warnings: Vec<ReadWarning>,
    pub(super) partial: bool,
    pub(super) records: usize,
    missing: MissingKinds,
    reference_pairs: BTreeSet<(SymbolAddress, SymbolAddress)>,
    /// Whether a declaration read for it leads to an installed file, also when that edge is
    /// left out here. The edges then hold only as long as the installed files do.
    leaves_project: bool,
    /// Whether an edge led to an installed file when it was read.
    leads_out: bool,
}

/// The kinds some selected declaration's captured or engine answer left incomplete.
#[derive(Debug, Default)]
struct MissingKinds {
    calls: BTreeSet<SymbolAddress>,
    references: BTreeSet<SymbolAddress>,
}

impl InventoryRead {
    /// Marks the read partial and names the kinds whose answer is incomplete for some
    /// selected declaration.
    fn report_missing(&mut self) {
        let kinds: Vec<EdgeKind> = [
            (!self.missing.calls.is_empty(), EdgeKind::Calls),
            (!self.missing.references.is_empty(), EdgeKind::References),
        ]
        .into_iter()
        .filter_map(|(missing, kind)| missing.then_some(kind))
        .collect();
        if kinds.is_empty() {
            return;
        }
        self.partial = true;
        let named: Vec<&str> = kinds.iter().map(AsRef::as_ref).collect();
        self.extend_warnings([ReadWarning::EdgeCoverageMissing {
            detail: format!(
                "the captured facts do not cover every declaration the inventory selects \
                 for {}, so edges outside that coverage are missing from this answer",
                named.join(", ")
            ),
            kinds,
        }]);
    }

    fn charge(&mut self, records: usize) {
        self.records = self.records.saturating_add(records);
    }

    /// The edges of this read whose target `accepts`, with what the read says about itself. An
    /// installed file stays only where such an edge needs it.
    fn into_edges_to(self, accepts: impl Fn(&SymbolAddress) -> bool) -> Self {
        let mut kept = Self {
            leaves_project: self.leaves_project || self.leads_out,
            warnings: self.warnings,
            partial: self.partial,
            ..Self::default()
        };
        for edge in self.edge_facts {
            if accepts(&edge.to) {
                kept.charge(1);
                kept.admit_edge(edge);
            }
        }
        let mut ends = BTreeSet::new();
        for edge in &kept.edge_facts {
            ends.extend([edge.from.clone(), edge.to.clone()]);
        }
        kept.installed_witnesses = self.installed_witnesses;
        kept.installed_witnesses
            .retain(|address, _| ends.contains(address));
        kept.published = self.published;
        kept.published.retain(|address, _| ends.contains(address));
        kept.installed = self.installed;
        kept.installed.retain(|address, _| ends.contains(address));
        kept.named_package_symbols = self.named_package_symbols;
        kept.named_package_symbols
            .retain(|address, _| ends.contains(address));
        kept
    }

    /// Adds the edges of `read` that reach `address`, with what `read` says about itself.
    fn admit_edges_to(&mut self, address: &SymbolAddress, read: &Self) {
        let positions = read.incoming_edges.get(address).into_iter().flatten();
        for edge in positions.filter_map(|position| read.edge_facts.get(*position)) {
            for end in [&edge.from, &edge.to] {
                for target in read.installed_witnesses.get(end).into_iter().flatten() {
                    let held = self.installed_witnesses.entry(end.clone()).or_default();
                    if !held.iter().any(|held| Arc::ptr_eq(held, target)) {
                        held.push(Arc::clone(target));
                    }
                }
                for record in read.published.get(end).into_iter().flatten() {
                    let held = self.published.entry(end.clone()).or_default();
                    if !held.iter().any(|held| Arc::ptr_eq(held, record)) {
                        held.push(Arc::clone(record));
                    }
                }
                if let Some(target) = read.installed.get(end) {
                    self.installed.insert(end.clone(), Arc::clone(target));
                }
                if let Some(named) = read.named_package_symbols.get(end) {
                    self.named_package_symbols
                        .insert(end.clone(), named.clone());
                }
            }
            self.charge(1);
            self.admit_edge(edge.clone());
        }
        self.partial |= read.partial;
        self.leaves_project |= read.leaves_project;
        self.extend_warnings(read.warnings.iter().cloned());
    }

    fn extend_warnings(&mut self, warnings: impl IntoIterator<Item = ReadWarning>) {
        for warning in warnings {
            if !self.warnings.contains(&warning) {
                self.warnings.push(warning);
            }
        }
    }

    fn admit_edge(&mut self, edge: rift_protocol::index::StoredEdge) {
        let position = self.edge_facts.len();
        self.outgoing_edges
            .entry(edge.from.clone())
            .or_default()
            .push(position);
        self.incoming_edges
            .entry(edge.to.clone())
            .or_default()
            .push(position);
        self.edge_facts.push(edge);
    }

    pub(super) fn edges(
        &self,
        seed: &SymbolAddress,
        kind: EdgeKind,
        direction: TraversalDirection,
    ) -> impl Iterator<Item = &rift_protocol::index::StoredEdge> {
        let positions = match direction {
            TraversalDirection::Out => self.outgoing_edges.get(seed),
            TraversalDirection::In => self.incoming_edges.get(seed),
        };
        positions
            .into_iter()
            .flatten()
            .filter_map(|position| self.edge_facts.get(*position))
            .filter(move |edge| edge.kinds.contains(&kind))
    }

    fn admit_references(&mut self, seed: &SymbolAddress, occurrences: Vec<QueryOccurrence>) {
        self.admit_reference_read(seed, occurrences, false);
    }

    fn admit_occurrences(&mut self, seed: &SymbolAddress, occurrences: Vec<QueryOccurrence>) {
        self.admit_reference_read(seed, occurrences, true);
    }

    fn admit_reference_read(
        &mut self,
        seed: &SymbolAddress,
        occurrences: Vec<QueryOccurrence>,
        physical: bool,
    ) {
        for occurrence in occurrences {
            let pair = occurrence
                .enclosing
                .as_ref()
                .map(|caller| (caller.clone(), seed.clone()));
            if !physical
                && pair
                    .as_ref()
                    .is_none_or(|pair| self.reference_pairs.contains(pair))
            {
                continue;
            }
            self.charge(1);
            if let Some((caller, target)) = pair {
                self.reference_pairs.insert((caller.clone(), target));
                self.outgoing_references
                    .entry(caller)
                    .or_default()
                    .push(self.local.len());
            }
            self.local.push(occurrence);
        }
    }

    fn admit_calls(&mut self, seed: &SymbolAddress, calls: rift_server::GraphCalls, replace: bool) {
        self.charge(calls.record_count());
        if replace || !self.calls.contains_key(seed) {
            self.calls.insert(seed.clone(), calls);
        } else if let Some(held) = self.calls.get_mut(seed) {
            held.merge(calls);
        }
    }
}

impl RiftMcp {
    /// Acquires the calls, references and usages a whole-inventory query reads.
    ///
    /// Published occurrence records supply static facts. When both ends of each call
    /// have fixed names, engines need only the declarations with those names. Other
    /// engine queries read every declaration in file groups under the shared deadline.
    pub(in crate::server::candidates::graph_query) async fn acquire_semantic_inventory(
        &self,
        resolved: &ResolvedWorkspace,
        required: rift_search::sparql::SemanticInventory,
        query: &rift_search::sparql::GraphQuery,
        deadline: RequestDeadline,
    ) -> Result<AcquiredAdjacency, RiftError> {
        let names = query.constant_names();
        let reads = &resolved.published.reads;
        let mut acquired = AcquiredAdjacency::default();
        acquired.capture_edge_inventory(reads, required)?;
        let engines = self.engine_pool_for(&resolved.published).await;
        let (full_adjacency, resolved_adjacency) = Self::required_adjacency(required);
        if (!reads.uses_edge_engines(&engines) && !full_adjacency) || !resolved_adjacency {
            if let Some(names) = names {
                self.acquire_named_facts(reads, names, &mut acquired, true)
                    .await?;
            }
            return Ok(acquired);
        }
        self.python_files(resolved).await?;
        let references = required.adjacency.references || required.occurrences.is_some();
        let enclosing = required.adjacency.references
            || required.occurrences.is_some_and(|usage| usage.enclosing);
        // An incoming edge alone cannot be narrowed this way. A different caller
        // might have no captured edge and be known only to a language server.
        if required.adjacency.calls
            && query.names_both_ends_of_calls()
            && let Some(names) = names
        {
            self.acquire_named_facts(reads, names, &mut acquired, false)
                .await?;
        }
        let seeds = if let Some(symbols) = &acquired.named_symbols {
            acquired.partial |= !reads.workspace_index().symbol_view()?.objects_complete();
            symbols.iter().cloned().collect()
        } else {
            let capture = Arc::clone(reads);
            let (seeds, coverage) = self
                .lanes
                .read
                .run("semantic inventory seeds", move || {
                    capture.local_search_view_input()?.inventory_seeds()
                })
                .await?;
            acquired.partial |= coverage == rift_server::InventoryCoverage::Partial;
            seeds
        };
        let workers = self.lanes.read.rayon_pool.current_num_threads();
        let inventory = InventorySelection {
            seeds: if acquired.named_symbols.is_some() {
                InventorySeeds::Named(&seeds)
            } else {
                InventorySeeds::Captured(&seeds)
            },
            facts: rift_server::EngineInventorySelection {
                calls: required.adjacency.calls,
                references,
                reference_sites: rift_server::ReferenceSites::Uses,
                enclosing,
                occurrences: required.occurrences,
                types: rift_search::sparql::TypeSelection {
                    definitions: required.adjacency.type_uses,
                    extends: required.adjacency.heritage.extends,
                    implements: required.adjacency.heritage.implements,
                },
                batch_inputs: workers,
            },
        };
        if seeds.is_empty() {
            return Ok(acquired);
        }
        // Physical usages come from the reference inventory. Stream captured facts as
        // well only when the query also selects their relations or original records.
        acquired.captured_inventory = (required.edges.relations
            || required.edges.metadata
            || required.occurrences.is_some()
            || required.adjacency.calls
            || required.adjacency.references)
            .then_some(required);
        let owners = if acquired.captured_inventory.is_some() {
            Some(
                self.acquire_captured_records(resolved, required, deadline, &mut acquired)
                    .await?,
            )
        } else {
            None
        };
        self.inventory_within_budget(resolved, &engines, &inventory, deadline, &mut acquired)
            .await?;
        if let (Some(owners), Some(records)) = (owners, acquired.captured_records.as_ref()) {
            acquired.standard_targets = acquired.standard_targets.joined_with(
                &super::joined::EngineTargets::of_edges(&acquired.edge_facts, &acquired.installed),
                records.iter(),
                &owners,
                reads.dependency_context(),
            );
        }
        Ok(acquired)
    }

    fn required_adjacency(required: rift_search::sparql::SemanticInventory) -> (bool, bool) {
        let full_adjacency = required.complete_adjacency
            && (required.adjacency.calls
                || required.adjacency.references
                || required.occurrences.is_some());
        let resolved_adjacency = required.adjacency.calls
            || required.adjacency.references
            || required.adjacency.type_uses
            || required.adjacency.heritage.extends
            || required.adjacency.heritage.implements
            || required.occurrences.is_some();
        (full_adjacency, resolved_adjacency)
    }

    /// Reads the captured facts `required` names into `acquired`, with the declarations of the
    /// library targets among them.
    async fn acquire_captured_records(
        &self,
        resolved: &ResolvedWorkspace,
        required: rift_search::sparql::SemanticInventory,
        deadline: RequestDeadline,
        acquired: &mut AcquiredAdjacency,
    ) -> Result<super::targets::TargetOwners, RiftError> {
        let reads = &resolved.published.reads;
        let capture = Arc::clone(reads);
        let selected = acquired.captured_records.take();
        let (records, owners) = self
            .lanes
            .run_graph_query("captured occurrence inventory", move |cancellation| {
                let records = match selected {
                    Some(records) => records,
                    None => Arc::new(super::captured_records(&capture, required, &|| {
                        cancellation.is_cancelled()
                    })?),
                };
                let owners = capture.external_target_owners_of(records.iter());
                Ok((records, owners))
            })
            .await?;
        acquired.captured_records = Some(Arc::clone(&records));
        acquired.standard_targets = self
            .name_standard_targets(
                resolved,
                records.iter(),
                &owners,
                &mut acquired.publication,
                deadline.graph_walk_end(resolved.capture_elapsed),
            )
            .await;
        acquired.warn_of_standard_deadline();
        Ok(owners)
    }

    /// Reads the captured facts at the symbols that carry one of `names`, when they decide
    /// alone what the query answers. `acquired` otherwise projects the whole inventory.
    async fn acquire_named_facts(
        &self,
        reads: &Arc<rift_server::ReadService>,
        names: &BTreeSet<String>,
        acquired: &mut AcquiredAdjacency,
        include_other_ends: bool,
    ) -> Result<(), RiftError> {
        let capture = Arc::clone(reads);
        let names = names.clone();
        let facts = self
            .lanes
            .read
            .run("named graph facts", move || capture.named_facts(&names))
            .await?;
        if let Some(facts) = facts {
            let mut symbols = facts.symbols;
            if include_other_ends {
                symbols.extend(facts.ends);
            }
            acquired.named_symbols = Some(symbols);
            acquired.captured_records = Some(Arc::new(facts.records));
        }
        Ok(())
    }

    /// Acquires and validates inventory before the request's readiness deadline.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future abandons acquisition and retains no inventory.
    async fn inventory_within_budget(
        &self,
        resolved: &ResolvedWorkspace,
        engines: &Arc<rift_server::EnginePool>,
        inventory: &InventorySelection<'_>,
        deadline: RequestDeadline,
        acquired: &mut AcquiredAdjacency,
    ) -> Result<(), RiftError> {
        let end = deadline.graph_walk_end(resolved.capture_elapsed);
        let mut checking = false;
        let answer = crate::blocking::answered_by(
            deadline.graph_check_end(),
            Box::pin(self.engine_inventory(resolved, engines, inventory, end, Some(&mut checking))),
        )
        .await;
        match answer {
            Ok(Err(error)) if error.slug() == rift_error::errors::lsp::engine_analyzing::SLUG => {
                Err(self.edges_failure(deadline, None).await)
            }
            Ok(result) => {
                let read = result?;
                super::retained::EngineTargetReads::offer(resolved, &read);
                acquired.admit_inventory(&read)
            }
            // The check itself may still be waiting for a worker.
            Err(_) if checking => {
                acquired.check_expired = true;
                acquired.partial = true;
                acquired.warnings.push(ReadWarning::EngineAnalysisUnavailable {
                    language: None,
                    detail: "The language server read or its checks took too long. The answer includes only captured edges.".to_owned(),
                });
                Ok(())
            }
            Err(late) => Err(self.edges_failure(deadline, Some(late)).await),
        }
    }

    /// The packages that were installed when the question behind `resolved` first asked for
    /// them, for which what it reads is kept.
    async fn installation(&self, resolved: &ResolvedWorkspace) -> Result<Installation, RiftError> {
        let read = || async {
            let python_files = self.python_files(resolved).await?;
            let reads = Arc::clone(&resolved.published.reads);
            let read = move || Ok(Installation::read(&reads, python_files));
            let installation = self.lanes.read.run("installed packages", read).await?;
            let cache = &resolved.published.engine_inventory;
            if let Some((bound, places)) = installation.exceeded()
                && !cache.has_logged_bound.swap(true, Ordering::Relaxed)
            {
                rift_tracing::warn!(
                    component = "edges",
                    project = %resolved.published.reads.workspace_index().root().display(),
                    bound,
                    places,
                    "the project has too many places to compare for installed packages, so each \
                     question asks the language server about every file again"
                );
            }
            Ok::<_, RiftError>(installation)
        };
        let installation = resolved.installation.get_or_try_init(read).await?;
        Ok(installation.clone())
    }

    /// Reads file groups through engine batches and maps their locations on the worker pool.
    async fn engine_inventory(
        &self,
        resolved: &ResolvedWorkspace,
        engines: &Arc<rift_server::EnginePool>,
        inventory: &InventorySelection<'_>,
        end: tokio::time::Instant,
        checking: Option<&mut bool>,
    ) -> Result<Arc<InventoryRead>, RiftError> {
        let mut cache = resolved.published.engine_inventory.entries.lock().await;
        let key = InventoryKey {
            selection: inventory.facts,
            asked: inventory.seeds.asked(),
            installation: self.installation(resolved).await?,
        };
        if let Some(read) = cache.get(key.clone(), tokio::time::Instant::now()) {
            return Ok(read);
        }
        let begun = &resolved.published.engine_inventory.begun;
        let answers = begun.answers(&key);
        // No language server could answer a question about any file.
        let read = if resolved.published.reads.uses_edge_engines(engines) {
            let from = (&key, answers.as_ref());
            self.continued_inventory(resolved, engines, inventory, from, end)
                .await?
        } else {
            InventoryRead::default()
        };
        // An unfinished exchange still needs a retry. Only a late check of an
        // answer can leave the captured evidence as a partial result.
        if let Some(checking) = checking {
            *checking = true;
        }
        self.accept_unmoved_tree(resolved).await?;
        let read = Arc::new(match inventory.seeds {
            InventorySeeds::Inferring { project, .. } => {
                read.into_edges_to(|target| project.contains(target))
            }
            _ => read,
        });
        if cache.remember(key.clone(), Arc::clone(&read), end) {
            begun.release(&key);
        } else if let Some(answers) = &answers {
            // The next question reads the answers again, and need not ask for them.
            begun.keep(&key, answers.take());
        }
        Ok(read)
    }

    /// Reads the edges of the type kinds in `facts` that reach `address`, a type of the
    /// project, and remembers them. `inferring` also asks about each declaration in a language
    /// that infers types, once for all types.
    async fn incoming_types(
        &self,
        resolved: &ResolvedWorkspace,
        engines: &Arc<rift_server::EnginePool>,
        (address, inferring): (&SymbolAddress, bool),
        facts: rift_server::EngineInventorySelection,
        end: tokio::time::Instant,
    ) -> Result<Arc<InventoryRead>, RiftError> {
        let seeds = InventorySeeds::Incoming(address);
        let key = InventoryKey {
            selection: facts,
            asked: seeds.asked(),
            installation: self.installation(resolved).await?,
        };
        let held = &resolved.published.engine_inventory.incoming;
        let known = held
            .lock()
            .await
            .get(key.clone(), tokio::time::Instant::now());
        if let Some(read) = known {
            return Ok(read);
        }
        let inventory = InventorySelection { seeds, facts };
        let begun = &resolved.published.engine_inventory.begun;
        let answers = begun.answers(&key);
        let from = (&key, answers.as_ref());
        let read = self
            .continued_inventory(resolved, engines, &inventory, from, end)
            .await?;
        self.accept_unmoved_tree(resolved).await?;
        if let Some(answers) = &answers {
            begun.keep(&key, answers.take());
        }
        let mut read = read.into_edges_to(|target| target == address);
        if inferring {
            let capture = Arc::clone(&resolved.published.reads);
            let (seeds, project) = self
                .lanes
                .read
                .run("engine inventory seeds", move || {
                    let (project, _) = capture.local_search_view_input()?.inventory_seeds()?;
                    let infers =
                        |seed: &&SymbolAddress| rift_server::infers_types(&seed.language());
                    let seeds: Vec<_> = project.iter().filter(infers).cloned().collect();
                    Ok((seeds, project.into_iter().collect::<BTreeSet<_>>()))
                })
                .await?;
            let seeds = InventorySeeds::Inferring {
                seeds: &seeds,
                project: &project,
            };
            let inventory = InventorySelection { seeds, facts };
            let shared =
                Box::pin(self.engine_inventory(resolved, engines, &inventory, end, None)).await?;
            read.admit_edges_to(address, &shared);
        }
        let read = Arc::new(read);
        let is_kept = held
            .lock()
            .await
            .remember(key.clone(), Arc::clone(&read), end);
        if is_kept {
            begun.release(&key);
        }
        Ok(read)
    }

    /// [`Self::read_engine_inventory`] that goes on from the answers earlier questions about
    /// `key` got.
    ///
    /// Once this one runs past `end` or fails, it keeps what it has learned, so that the next
    /// question goes on from there. A caller that gets the read decides itself.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after `end` loses the answers only while the files of the project
    /// are still being compared.
    async fn continued_inventory(
        &self,
        resolved: &ResolvedWorkspace,
        engines: &Arc<rift_server::EnginePool>,
        inventory: &InventorySelection<'_>,
        (key, answers): (&InventoryKey, Option<&Answers>),
        end: tokio::time::Instant,
    ) -> Result<InventoryRead, RiftError> {
        let mut reading =
            Box::pin(self.read_engine_inventory(resolved, engines, inventory, answers, end));
        let Some(answers) = answers else {
            return reading.await;
        };
        let keeping = async {
            let learned = answers.take();
            if self.accept_unmoved_tree(resolved).await.is_ok() {
                let begun = &resolved.published.engine_inventory.begun;
                begun.keep(key, learned);
            }
        };
        tokio::select! {
            biased;
            read = &mut reading => {
                if read.is_err() {
                    keeping.await;
                }
                read
            }
            () = tokio::time::sleep_until(end) => tokio::join!(reading, keeping).0,
        }
    }

    /// Assembles the captured edges of the whole project, once for each state of the index.
    ///
    /// A question that comes while they are being assembled waits for them without a place of
    /// the read lane. The assembly of a question that ended meanwhile goes on and keeps its
    /// turn, because the next one uses the result.
    pub(super) async fn assembled_edges(
        &self,
        reads: &Arc<rift_server::ReadService>,
    ) -> Result<(), RiftError> {
        if reads.holds_edges() {
            return Ok(());
        }
        let turn = tokio::select! {
            turn = reads.edge_assembly().lock_owned() => turn,
            () = crate::blocking::request_ended() => {
                return rift_error::errors::server::read_cancelled().fail();
            }
        };
        if reads.holds_edges() {
            return Ok(());
        }
        let (assembling, capture) = (Arc::clone(reads), Arc::clone(reads));
        let prepare = move |token: &tokio_util::sync::CancellationToken| {
            if token.is_cancelled() {
                return rift_error::errors::server::read_cancelled().fail();
            }
            // A failure is not held, and the read below reports it.
            let _ = assembling.edges();
            Ok(())
        };
        self.lanes
            .read
            .run_prepared_while_awaited("edge assembly", prepare, move |_| {
                let assembled = capture.edges().map(|_| ());
                drop(turn);
                assembled
            })
            .await
    }

    async fn read_engine_inventory(
        &self,
        resolved: &ResolvedWorkspace,
        engines: &Arc<rift_server::EnginePool>,
        inventory: &InventorySelection<'_>,
        answers: Option<&Answers>,
        end: tokio::time::Instant,
    ) -> Result<InventoryRead, RiftError> {
        #[cfg(test)]
        let _ = ENGINE_PREPARATIONS
            .try_with(|reads| reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        #[cfg(test)]
        let started = PREPARATION_STARTED.try_with(Arc::clone).ok();
        let reads = Arc::clone(&resolved.published.reads);
        let (seeds, incoming) = inventory.seeds.held();
        let capture = Arc::clone(&reads);
        let asked = Arc::clone(engines);
        let selection = inventory.facts;
        if seeds.len() > 1
            && !matches!(inventory.seeds, InventorySeeds::Named(_))
            && reads.uses_edge_engines(engines)
        {
            // Each engine answer below is compared with the captured edges of its seeds.
            self.assembled_edges(&reads).await?;
        }
        let (files, sources) = self
            .lanes
            .read
            .run_while_awaited("engine inventory files", move |awaited| {
                #[cfg(test)]
                if let Some(started) = started {
                    started(awaited);
                }
                if awaited.is_cancelled() {
                    return rift_error::errors::server::read_cancelled().fail();
                }
                let sources = if selection.reads_uses() {
                    rift_server::DocumentSources::of(&capture)
                } else {
                    rift_server::DocumentSources::default()
                };
                let files =
                    inventory_files(&capture, (&seeds, incoming), &asked, selection, awaited)?;
                Ok((files, sources))
            })
            .await?;
        let roots = self.engine_package_roots(&reads, engines).await?;
        let asked = (inventory, &sources, &roots);
        let mut read = self
            .ask_files((&reads, engines), files, asked, answers, end)
            .await?;
        self.name_inventory_targets(
            resolved,
            engines,
            roots.clone(),
            &mut read,
            end,
            selection.occurrences.is_some(),
        )
        .await?;
        read.report_missing();
        Ok(read)
    }

    /// Splits `files` into the answers that `answers` holds for some of them, and the files to
    /// ask about. An answer that leads to an installed file changed since is not used.
    async fn known_answers(
        &self,
        reads: &Arc<rift_server::ReadService>,
        roots: &rift_server::CalleeRoots,
        answers: Option<&Answers>,
        files: Vec<rift_server::EngineInventoryFile>,
    ) -> Result<KnownAnswers, RiftError> {
        let Some(answers) = answers.filter(|answers| !answers.known.is_empty()) else {
            return Ok((Vec::new(), files));
        };
        let (mut known, stats) = (answers.known.clone(), Arc::clone(&answers.stats));
        let (reads, roots) = (Arc::clone(reads), roots.clone());
        self.lanes
            .read
            .run("engine inventory known answers", move || {
                let at = (&roots, reads.workspace_index().root());
                known.retain(|_, answer| answer.is_current(&stats, at));
                let (mut answered, mut left) = (Vec::new(), Vec::new());
                for file in files {
                    match known.remove(file.path()) {
                        Some(answer) => answered.push(answer),
                        None => left.push(file),
                    }
                }
                Ok((answered, left))
            })
            .await
    }

    /// Asks the language servers about the `files` that `answers` does not hold yet, and notes
    /// there what they answer.
    async fn ask_files(
        &self,
        (reads, engines): (
            &Arc<rift_server::ReadService>,
            &Arc<rift_server::EnginePool>,
        ),
        files: Vec<rift_server::EngineInventoryFile>,
        (inventory, sources, roots): (
            &InventorySelection<'_>,
            &rift_server::DocumentSources,
            &rift_server::CalleeRoots,
        ),
        answers: Option<&Answers>,
        end: tokio::time::Instant,
    ) -> Result<InventoryRead, RiftError> {
        let selection = inventory.facts;
        let mut read = InventoryRead::default();
        let mut coverage = EngineCoverage {
            occurrences: selection.occurrences.is_some(),
            captured: matches!(inventory.seeds, InventorySeeds::Captured(_)),
            ..EngineCoverage::default()
        };
        let (known, files) = self.known_answers(reads, roots, answers, files).await?;
        for answer in known {
            coverage.admit(&mut read, Ok(Some(answer.inventory.clone())))?;
        }
        #[cfg(test)]
        let _ = FILES_ASKED
            .try_with(|asked| asked.fetch_add(files.len(), std::sync::atomic::Ordering::Relaxed));
        let workers = selection.batch_inputs.max(1);
        let requests = stream::iter(files.into_iter().map(|file| {
            let capture = Arc::clone(reads);
            let confirmations = Arc::clone(reads);
            let roots = roots.clone();
            let sources = sources.clone();
            let stats = answers.map(|answers| Arc::clone(&answers.stats));
            async move {
                let cutoff = rift_server::EngineWalkDeadline::AdmitBefore(end);
                let answer = file.read(engines, (selection, &sources), cutoff).await?;
                let Some(answer) = answer else {
                    return Ok(None);
                };
                let (inventory, answered) = self
                    .lanes
                    .read
                    .run("engine inventory locations", move || {
                        let inventory = answer.resolve(&capture, &roots)?;
                        let at = (&roots, capture.workspace_index().root());
                        let answered = stats.and_then(|stats| stats.answered(&inventory, at));
                        Ok((inventory, answered))
                    })
                    .await?;
                if let (Some(answers), Some(answered)) = (answers, answered) {
                    answers.push(file.path().clone(), answered);
                }
                Ok(Some(
                    inventory.confirm_calls(&confirmations, engines, end).await,
                ))
            }
        }))
        .buffer_unordered(workers);
        tokio::pin!(requests);
        while let Some(answer) = requests.next().await {
            coverage.admit(&mut read, answer)?;
        }
        coverage.finish(&mut read);
        Ok(read)
    }

    /// The folders of the packages the engines find declarations in.
    async fn engine_package_roots(
        &self,
        reads: &Arc<rift_server::ReadService>,
        engines: &Arc<rift_server::EnginePool>,
    ) -> Result<rift_server::CalleeRoots, RiftError> {
        let capture = Arc::clone(reads);
        let engine_capture = Arc::clone(engines);
        self.lanes
            .read
            .run("engine inventory package roots", move || {
                Ok(rift_server::CalleeRoots::read(&capture, &engine_capture))
            })
            .await
    }

    async fn name_inventory_targets(
        &self,
        resolved: &ResolvedWorkspace,
        engines: &Arc<rift_server::EnginePool>,
        roots: rift_server::CalleeRoots,
        read: &mut InventoryRead,
        end: tokio::time::Instant,
        physical: bool,
    ) -> Result<(), RiftError> {
        let mut walk = super::AdjacencyWalk::new(
            self,
            resolved,
            None,
            rift_search::sparql::AdjacencyStep {
                kind: EdgeKind::Calls,
                direction: TraversalDirection::Out,
            },
            RequestDeadline {
                at: end,
                budget: end.saturating_duration_since(tokio::time::Instant::now()),
            },
        );
        walk.local = Some((Arc::clone(engines), roots));
        let mut added = 0usize;
        for (seed, calls) in &mut read.calls {
            let before = calls.record_count();
            walk.name_package_calls(calls, true).await?;
            let after = calls.record_count();
            added = added
                .checked_add(after.saturating_sub(before))
                .ok_or_else(coverage_failure)?;
            if !calls.complete {
                read.missing.calls.insert(seed.clone());
            }
        }
        read.charge(added);
        let packages = std::mem::take(&mut read.packages);
        read.leads_out |= !packages.is_empty();
        let mut grouped = BTreeMap::<EdgeKind, Vec<rift_server::PackageEdge>>::new();
        for package in packages {
            grouped.entry(package.kind).or_default().push(package);
        }
        for (kind, targets) in grouped {
            let callees = targets
                .iter()
                .map(|target| target.target.clone())
                .collect::<Vec<_>>();
            let named = walk
                .name_package_targets_unreported(&callees, kind, true)
                .await?;
            let mut dropped = 0usize;
            for (target, identity) in targets.into_iter().zip(named) {
                // An engine target the static pass named at the same site keeps that name.
                let (identity, contribution, revision) = if let Some(named) = identity {
                    (named.id, named.contribution, Some(named.revision))
                } else {
                    let Some(id) = target.static_target.clone() else {
                        dropped = dropped.saturating_add(1);
                        continue;
                    };
                    (id, None, None)
                };
                let mut edge = target.named(identity);
                if target.direction == TraversalDirection::Out {
                    edge.target_source = contribution;
                    edge.target_revision = revision;
                }
                if kind == EdgeKind::References
                    && let Some(source) = edge.occurrence.clone()
                {
                    let occurrence = QueryOccurrence {
                        target_source: edge.target_source.clone(),
                        target_revision: edge.target_revision.clone(),
                        target: edge.to.clone(),
                        enclosing: Some(edge.from.clone()),
                        source,
                        kind,
                    };
                    if physical {
                        read.admit_occurrences(&edge.to, vec![occurrence]);
                    } else {
                        read.admit_references(&edge.to, vec![occurrence]);
                    }
                }
                read.admit_edge(edge);
            }
            walk.report_missing_targets(kind, dropped);
        }
        walk.verify_installed().await?;
        read.published = walk.published_records().await;
        read.partial |= walk.acquired.partial;
        read.extend_warnings(walk.acquired.warnings);
        read.installed = walk.acquired.installed;
        read.installed_witnesses = walk.acquired.installed_witnesses;
        read.named_package_symbols = walk.acquired.named_package_symbols;
        Ok(())
    }

    /// Reads the edges of `kind` that leave `address` (`Out`), or that reach it (`In`). The
    /// answer can hold edges of other addresses too.
    pub(super) async fn inventory_for_kind(
        &self,
        resolved: &ResolvedWorkspace,
        kind: EdgeKind,
        at: (&SymbolAddress, TraversalDirection),
        occurrences: Option<rift_search::sparql::OccurrenceSelection>,
        end: tokio::time::Instant,
    ) -> Result<Arc<InventoryRead>, RiftError> {
        let types = rift_search::sparql::TypeSelection {
            definitions: kind == EdgeKind::HasType,
            extends: kind == EdgeKind::Extends,
            implements: kind == EdgeKind::Implements,
        };
        let read = self
            .inventory_at(resolved, (kind, types), at, occurrences, end)
            .await?;
        super::retained::EngineTargetReads::offer(resolved, &read);
        Ok(read)
    }

    /// [`Self::inventory_for_kind`] for `extends`, `implements` and `has_type` at once, so
    /// that each file is opened for one read and not for three.
    pub(super) async fn inventory_of_types(
        &self,
        resolved: &ResolvedWorkspace,
        at: (&SymbolAddress, TraversalDirection),
        end: tokio::time::Instant,
    ) -> Result<Arc<InventoryRead>, RiftError> {
        let types = rift_search::sparql::TypeSelection {
            definitions: true,
            extends: true,
            implements: true,
        };
        // Each of the three kinds asks about the same declarations.
        let read = self
            .inventory_at(resolved, (EdgeKind::HasType, types), at, None, end)
            .await?;
        super::retained::EngineTargetReads::offer(resolved, &read);
        Ok(read)
    }

    async fn inventory_at(
        &self,
        resolved: &ResolvedWorkspace,
        (kind, types): (EdgeKind, rift_search::sparql::TypeSelection),
        (address, direction): (&SymbolAddress, TraversalDirection),
        occurrences: Option<rift_search::sparql::OccurrenceSelection>,
        end: tokio::time::Instant,
    ) -> Result<Arc<InventoryRead>, RiftError> {
        let workers = self.lanes.read.rayon_pool.current_num_threads();
        let facts = rift_server::EngineInventorySelection {
            calls: kind == EdgeKind::Calls,
            references: kind == EdgeKind::References,
            reference_sites: rift_server::ReferenceSites::Uses,
            enclosing: kind == EdgeKind::References,
            occurrences,
            types,
            batch_inputs: workers,
        };
        let entries = &resolved.published.engine_inventory.entries;
        let is_held = entries.lock().await.holds(facts);
        if is_held {
            let key = InventoryKey {
                selection: facts,
                asked: InventoryAsked::Project,
                installation: self.installation(resolved).await?,
            };
            let known = entries.lock().await.get(key, tokio::time::Instant::now());
            if let Some(read) = known {
                return Ok(read);
            }
        }
        let engines = self.engine_pool_for(&resolved.published).await;
        if !engines.serves_a_language() {
            return Ok(Arc::new(InventoryRead::default()));
        }
        if engines.embedded_root(&address.language()).is_some() {
            self.python_files(resolved).await?;
        }
        let (capture, asked) = (Arc::clone(&resolved.published.reads), Arc::clone(&engines));
        let seed = address.clone();
        let scope = self
            .lanes
            .read
            .run("engine inventory scope", move || {
                capture.engine_inventory_scope(&seed, (kind, direction), &asked)
            })
            .await?;
        let served = resolved.published.reads.uses_edge_engines(&engines);
        match scope {
            rift_server::EngineInventoryScope::Address => {
                let inventory = InventorySelection {
                    seeds: InventorySeeds::Declarations(std::slice::from_ref(address)),
                    facts: rift_server::EngineInventorySelection {
                        reference_sites: rift_server::ReferenceSites::Names,
                        ..facts
                    },
                };
                return self
                    .read_engine_inventory(resolved, &engines, &inventory, None, end)
                    .await
                    .map(Arc::new);
            }
            rift_server::EngineInventoryScope::Naming { inferring } if served => {
                let asked = (address, inferring);
                return Box::pin(self.incoming_types(resolved, &engines, asked, facts, end)).await;
            }
            rift_server::EngineInventoryScope::Project if served => {}
            _ => return Ok(Arc::new(InventoryRead::default())),
        }
        let capture = Arc::clone(&resolved.published.reads);
        let seeds = self
            .lanes
            .read
            .run("engine inventory seeds", move || {
                Ok(capture.local_search_view_input()?.inventory_seeds()?.0)
            })
            .await?;
        self.engine_inventory(
            resolved,
            &engines,
            &InventorySelection {
                seeds: InventorySeeds::Declarations(&seeds),
                facts,
            },
            end,
            None,
        )
        .await
    }
}

#[derive(Default)]
struct EngineCoverage {
    occurrences: bool,
    /// Whole-project queries can report incomplete coverage with their captured edges.
    captured: bool,
    seen_calls: BTreeSet<SymbolAddress>,
    calls: BTreeMap<SymbolAddress, bool>,
    references: BTreeMap<SymbolAddress, bool>,
}

impl EngineCoverage {
    fn admit(
        &mut self,
        read: &mut InventoryRead,
        answer: Result<Option<rift_server::EngineInventory>, RiftError>,
    ) -> Result<(), RiftError> {
        use rift_error::errors::lsp;

        match answer {
            Ok(Some(answer)) => {
                read.partial |= answer.warnings.iter().any(|warning| {
                    matches!(
                        warning,
                        ReadWarning::EdgeCoverageMissing { .. }
                            | ReadWarning::EngineAnalysisUnavailable { .. }
                    )
                });
                read.charge(answer.packages.len());
                read.packages.extend(answer.packages);
                read.extend_warnings(answer.warnings);
                for (seed, calls) in answer.calls {
                    self.calls
                        .entry(seed.clone())
                        .and_modify(|complete| *complete &= calls.complete)
                        .or_insert(calls.complete);
                    read.extend_warnings(calls.edge_warnings.iter().cloned());
                    let replace = self.seen_calls.insert(seed.clone());
                    read.admit_calls(&seed, calls, replace);
                }
                for (seed, references) in answer.references {
                    self.references
                        .entry(seed.clone())
                        .and_modify(|complete| *complete &= references.complete)
                        .or_insert(references.complete);
                    read.charge(references.edges.len());
                    for edge in references.edges {
                        read.admit_edge(edge);
                    }
                    read.extend_warnings(references.edge_warnings);
                    if self.occurrences {
                        read.admit_occurrences(&seed, references.occurrences);
                    } else {
                        read.admit_references(&seed, references.occurrences);
                    }
                }
                for edge in answer.types.into_iter().chain(answer.heritage) {
                    read.charge(1);
                    read.admit_edge(edge);
                }
            }
            Ok(None) => {}
            Err(error)
                if error.slug() == rift_error::errors::server::read_unavailable::SLUG
                    || error.slug() == lsp::engine_analyzing::SLUG
                    || (!self.captured
                        && matches!(
                            error.slug(),
                            lsp::engine_launch_failed::SLUG
                                | lsp::engine_program_absolute::SLUG
                                | lsp::engine_program_empty::SLUG
                        )) =>
            {
                return Err(error);
            }
            Err(error) if error.slug() == lsp::engine_refused_terminal::SLUG => {
                read.partial = true;
                read.extend_warnings([ReadWarning::CapabilityUnavailable {
                    detail: error.to_string(),
                }]);
            }
            Err(error) => {
                read.partial = true;
                read.extend_warnings([ReadWarning::EngineAnalysisUnavailable {
                    language: None,
                    detail: error.detail(),
                }]);
            }
        }
        Ok(())
    }

    /// Records which declarations supplied their selected facts.
    fn finish(self, read: &mut InventoryRead) {
        for (seed, complete) in self.calls {
            if !complete {
                read.missing.calls.insert(seed);
            }
        }
        for (seed, complete) in self.references {
            if !complete {
                read.missing.references.insert(seed);
            }
        }
    }
}

#[cfg(test)]
mod tests;
