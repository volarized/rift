//! Acquisition of complete adjacency from the selected providers.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rift_cloud_client::edges::EdgeReadLimits;
use rift_error::{RiftError, errors};
use rift_protocol::edge_read::{
    EdgeInclude, EdgeSearchPage, EdgeSearchRequest, EdgeSearchResult, EdgeSelection,
    QueryOccurrence,
};
use rift_protocol::identity::{Registry, SymbolAddress, SymbolAddressNamespace, SymbolNamespace};
use rift_protocol::read::{
    EdgeKind, PackageIdentity, ReadWarning, RuntimeIdentity, Symbol, TraversalDirection,
};
use rift_protocol::revision::RevisionPoint;
use rift_protocol::search_read::SearchUnavailable;
use rift_protocol::symbol_read::{CapturedView, SymbolUnavailableReason};
use rift_search::sparql::{
    AdjacencySelection, AdjacencyStep, EdgeReification, GraphDatasetBuilder, GraphFact,
    GraphLimits, OccurrenceSelection, ReachedContributions, RevisionIri, SymbolNode,
    SymbolRelation, SyntaxLocation,
};

use super::super::super::{RequestDeadline, ResolvedWorkspace, RiftMcp};
use super::exact::exact_request;
use super::installed::{InstalledAnalyses, InstalledTarget};

mod flows;
mod inventory;
mod precision;
mod targets;
pub(super) use flows::{AcquiredFlows, FlowAcquisition, stored_flows};
pub(crate) use inventory::EngineInventoryCache;
use inventory::InventoryRead;
use precision::TargetAmbiguity;

const REQUESTS_MAX: u64 = 64;
const RECORDS_MAX: u64 = 10_000;

struct RemoteRevision {
    registry: Option<Registry>,
    iri: RevisionIri,
}

type RemoteRevisions = BTreeMap<SymbolAddressNamespace, Option<RemoteRevision>>;

#[derive(Default)]
pub(super) struct AcquiredAdjacency {
    pages: Vec<(EdgeSearchPage, SymbolRelation)>,
    local: Vec<QueryOccurrence>,
    local_edges: Vec<(SymbolAddress, SymbolRelation, SymbolAddress)>,
    edge_facts: Vec<rift_protocol::index::StoredEdge>,
    captured_inventory: Option<rift_search::sparql::SemanticInventory>,
    named_package_symbols: BTreeMap<SymbolAddress, (Symbol, RevisionIri)>,
    installed: BTreeMap<SymbolAddress, Arc<InstalledTarget>>,
    installed_witnesses: Vec<Arc<InstalledTarget>>,
    revisions: RemoteRevisions,
    owners: BTreeMap<SymbolAddress, SymbolAddressNamespace>,
    view: Option<CapturedView>,
    pub(super) publication: rift_protocol::context::PublicationAgreement,
    warnings: Vec<ReadWarning>,
    incomplete: bool,
    partial: bool,
}

impl AcquiredAdjacency {
    fn admit_inventory(&mut self, read: &InventoryRead) -> Result<(), RiftError> {
        let maximum = GraphLimits::default().triples_max();
        if self.local_edges.len().saturating_add(read.records) > maximum {
            return Err(coverage_failure());
        }
        self.admit_package_details(read)?;
        self.partial |= read.partial;
        self.edge_facts.extend(read.edge_facts.iter().cloned());
        self.local.extend(read.local.iter().cloned());
        self.local_edges.extend(read.local_edges.iter().cloned());
        for (seed, calls) in &read.calls {
            self.edge_facts.extend(calls.edges.iter().cloned());
            self.local.extend(call_occurrences(&calls.edges));
            self.local_edges.extend(
                calls
                    .local
                    .iter()
                    .map(|(target, _)| (seed.clone(), SymbolRelation::Calls, target.clone())),
            );
        }
        for warning in &read.warnings {
            if !self.warnings.contains(warning) {
                self.warnings.push(warning.clone());
            }
        }
        Ok(())
    }

    fn admit_package_details(&mut self, read: &InventoryRead) -> Result<(), RiftError> {
        for (identity, target) in &read.installed {
            if let Some(held) = self.installed.get(identity)
                && !held.same_capture(target)
            {
                return Err(coverage_failure());
            }
            self.installed.insert(identity.clone(), Arc::clone(target));
        }
        self.named_package_symbols.extend(
            read.named_package_symbols
                .iter()
                .map(|(id, symbol)| (id.clone(), symbol.clone())),
        );
        Ok(())
    }

    /// Whether part of a whole inventory is missing while every acquired fact stands.
    pub(super) const fn is_partial(&self) -> bool {
        self.partial
    }

    fn capture_edge_inventory(
        &mut self,
        reads: &rift_server::ReadService,
        required: rift_search::sparql::SemanticInventory,
    ) -> Result<(), RiftError> {
        self.incomplete |= !reads.static_edges_complete()?;
        let omitted = reads.static_targets_omitted();
        if !omitted.is_empty() {
            let sites = omitted.values().copied().fold(0, u64::saturating_add);
            let warning = ReadWarning::EdgeCoverageMissing {
                kinds: omitted.keys().copied().collect(),
                detail: format!(
                    "static analysis left {sites} sites without a target, so edges of these \
                     kinds may be missing from this answer"
                ),
            };
            if !self.warnings.contains(&warning) {
                self.warnings.push(warning);
            }
        }
        // Captures without identities are left out of the inventory: its rows stand, but an
        // absence or an aggregate over it is no claim the inventory can make.
        self.partial |= !reads.edge_identities_complete();
        self.captured_inventory = Some(required);
        Ok(())
    }

    pub(super) fn project_captured_inventory(
        &self,
        dataset: &mut GraphDatasetBuilder,
        input: &rift_server::LocalSymbolViewInput,
        reads: &rift_server::ReadService,
        cancellation: &rift_search::sparql::QueryCancellation,
        deadline: RequestDeadline,
    ) -> Result<(), RiftError> {
        let Some(required) = self.captured_inventory else {
            return Ok(());
        };
        let precision = (!required.edges.reification.is_empty())
            .then(|| TargetAmbiguity::from_context(reads.dependency_context()));
        // Captured edges already belong to the bounded publication. Project them
        // directly so the dataset charges distinct triples and literal bytes.
        for edge in reads.edges().edges() {
            if cancellation.is_cancelled() {
                return errors::search::query_cancelled().fail();
            }
            if std::time::Instant::now() >= deadline.at().into_std() {
                return Err(super::deadline_failure(deadline.budget()));
            }
            if let Some(precision) = &precision
                && (edge.target_source().is_some() || edge.target_revision().is_some())
            {
                precision.project(
                    &edge.to_protocol().into(),
                    relation(edge.kind())?,
                    required.edges.reification,
                    input,
                    dataset,
                )?;
            }
            if required.edges.metadata {
                dataset.insert_edge(&edge.to_protocol().into())?;
            }
            let source = SymbolAddress::parse(edge.from().as_str())?;
            let target = SymbolAddress::parse(edge.to().as_str())?;
            if required.edges.relations || required.adjacency.calls || required.adjacency.references
            {
                dataset.insert(GraphFact::Relation {
                    source: &source,
                    relation: relation(edge.kind())?,
                    target: &target,
                })?;
            }
            let usage = (required.adjacency.references || required.occurrences.is_some())
                && matches!(
                    edge.kind(),
                    EdgeKind::Calls
                        | EdgeKind::References
                        | EdgeKind::Imports
                        | EdgeKind::Aliases
                        | EdgeKind::Extends
                        | EdgeKind::Implements
                        | EdgeKind::Reads
                        | EdgeKind::Writes
                        | EdgeKind::HasType
                );
            if !usage {
                continue;
            }
            if required.adjacency.references {
                dataset.insert(GraphFact::Relation {
                    source: &source,
                    relation: SymbolRelation::References,
                    target: &target,
                })?;
            }
            if let Some(selection) = required.occurrences {
                self.project_occurrence(dataset, input, &captured_occurrence(edge), selection)?;
            }
        }
        Ok(())
    }

    pub(super) const fn is_incomplete(&self) -> bool {
        self.incomplete
    }

    /// Whether the read is incomplete or left part of an inventory out: either way an
    /// absence or an aggregate over it is no claim the acquired facts make.
    pub(super) const fn leaves_facts_out(&self) -> bool {
        self.incomplete || self.partial
    }

    pub(super) const fn remote_view(&self) -> Option<&CapturedView> {
        self.view.as_ref()
    }

    pub(super) fn take_warnings(&mut self) -> Vec<ReadWarning> {
        std::mem::take(&mut self.warnings)
    }

    pub(super) fn local_endpoints(&self) -> BTreeSet<&SymbolAddress> {
        self.local_edges
            .iter()
            .flat_map(|(from, _, to)| [from, to])
            .collect()
    }

    pub(super) fn project(
        &self,
        dataset: &mut GraphDatasetBuilder,
        selected: &AdjacencySelection,
        input: &rift_server::LocalSymbolViewInput,
        context: &rift_dependency::DependencyContext,
        reification: EdgeReification,
    ) -> Result<(), RiftError> {
        self.project_local(
            dataset,
            input,
            rift_search::sparql::SemanticEdges {
                relations: true,
                metadata: true,
                reification,
            },
            selected.occurrences,
            context,
        )?;
        for (id, (symbol, revision)) in &self.named_package_symbols {
            dataset.insert(GraphFact::SymbolDetails {
                address: SymbolNode::Established(id),
                name: &symbol.name,
                kind: &symbol.kind.0,
                language: &symbol.language,
                revision,
            })?;
        }
        let mut captured = BTreeSet::new();
        if let Some(syntax_elements) = selected.syntax_elements {
            captured = self.project_captured_declarations(dataset, syntax_elements)?;
            for endpoint in self.local_endpoints() {
                if self.owner(endpoint).is_some_and(|owner| !owner.is_local())
                    && !captured.contains(endpoint)
                    && !self.installed.contains_key(endpoint)
                {
                    return Err(coverage_failure());
                }
            }
        }
        for (id, target) in &self.installed {
            if !captured.contains(id) {
                target.project(
                    dataset,
                    selected
                        .syntax_elements
                        .map(|syntax_elements| syntax_elements.source),
                )?;
            }
        }
        self.project_remote(dataset, selected, input, context, reification)
    }

    pub(super) fn project_local(
        &self,
        dataset: &mut GraphDatasetBuilder,
        input: &rift_server::LocalSymbolViewInput,
        edges: rift_search::sparql::SemanticEdges,
        occurrences: Option<OccurrenceSelection>,
        context: &rift_dependency::DependencyContext,
    ) -> Result<(), RiftError> {
        if !edges.reification.is_empty() {
            let precision = TargetAmbiguity::from_acquisition(context, self);
            for edge in &self.edge_facts {
                if edge.target_source.is_none() && edge.target_revision.is_none() {
                    continue;
                }
                let public = edge.clone().into();
                for &kind in &edge.kinds {
                    precision.project(
                        &public,
                        relation(kind)?,
                        edges.reification,
                        input,
                        dataset,
                    )?;
                }
            }
        }
        if edges.metadata {
            for edge in &self.edge_facts {
                dataset.insert_edge(&edge.clone().into())?;
            }
        }
        if edges.relations {
            for (source, relation, target) in &self.local_edges {
                dataset.insert(GraphFact::Relation {
                    source,
                    relation: *relation,
                    target,
                })?;
            }
        }
        if let Some(required) = occurrences {
            for occurrence in &self.local {
                self.project_occurrence(dataset, input, occurrence, required)?;
            }
        }
        Ok(())
    }

    fn project_occurrence(
        &self,
        dataset: &mut GraphDatasetBuilder,
        input: &rift_server::LocalSymbolViewInput,
        occurrence: &QueryOccurrence,
        required: OccurrenceSelection,
    ) -> Result<(), RiftError> {
        let range = &occurrence.source.range;
        let unit = &occurrence.source.unit;
        let key = occurrence_key(occurrence);
        let source = if required.source {
            let text = if let Some(installed) = occurrence
                .enclosing
                .as_ref()
                .and_then(|id| self.installed.get(id))
            {
                if installed.unit != *unit {
                    return Err(coverage_failure());
                }
                source_slice(&installed.source, range)?
            } else {
                input
                    .occurrence_source(&occurrence.source)
                    .ok_or_else(coverage_failure)?
            };
            Some(text)
        } else {
            None
        };
        dataset.insert(GraphFact::Occurrence {
            key: &key,
            occurrence,
            source,
        })?;
        Ok(())
    }

    fn project_captured_declarations(
        &self,
        dataset: &mut GraphDatasetBuilder,
        syntax_elements: ReachedContributions,
    ) -> Result<BTreeSet<&SymbolAddress>, RiftError> {
        if syntax_elements.syntax_metadata && !self.pages.is_empty() {
            return Err(coverage_failure());
        }
        let mut symbols = BTreeMap::new();
        let mut sources = BTreeMap::new();
        for (page, _) in &self.pages {
            for item in &page.symbols {
                let id = item.symbol.fqdn.as_ref().ok_or_else(coverage_failure)?;
                if symbols
                    .insert(id, item)
                    .is_some_and(|previous| previous != item)
                {
                    return Err(coverage_failure());
                }
            }
            for item in &page.sources {
                if sources
                    .insert(&item.unit, item)
                    .is_some_and(|previous| previous != item)
                {
                    return Err(coverage_failure());
                }
            }
        }
        for (id, item) in &symbols {
            if let Some(installed) = self.installed.get(*id) {
                let source = sources
                    .get(&installed.unit)
                    .and_then(|source| source.text.as_deref())
                    .ok_or_else(coverage_failure)?;
                if source != installed.source.as_ref() {
                    return Err(coverage_failure());
                }
            }
            if item.declarations.is_empty()
                && item.symbol.origin.source_kind != rift_protocol::read::SourceKind::Synthetic
            {
                return Err(coverage_failure());
            }
            let revision = &self.remote_revision(id)?.iri;
            for declaration in &item.declarations {
                let unit = declaration.unit.as_ref().ok_or_else(coverage_failure)?;
                let text = sources
                    .get(unit)
                    .and_then(|source| source.text.as_deref())
                    .ok_or_else(coverage_failure)?;
                let excerpt = source_slice(text, &declaration.range)?;
                dataset.insert_contribution_excerpt(
                    id,
                    revision,
                    SyntaxLocation {
                        unit,
                        range: &declaration.range,
                    },
                    syntax_elements.source.then_some(excerpt),
                )?;
            }
        }
        Ok(symbols.into_keys().collect())
    }

    fn project_remote(
        &self,
        dataset: &mut GraphDatasetBuilder,
        selected: &AdjacencySelection,
        input: &rift_server::LocalSymbolViewInput,
        context: &rift_dependency::DependencyContext,
        reification: EdgeReification,
    ) -> Result<(), RiftError> {
        let precision = (!reification.is_empty() && !self.pages.is_empty())
            .then(|| TargetAmbiguity::from_acquisition(context, self));
        for (page, relation) in &self.pages {
            for item in &page.symbols {
                if let Some(symbol) = &item.symbol.fqdn {
                    let revision = self.remote_revision(symbol)?;
                    if item
                        .symbol
                        .registry
                        .as_ref()
                        .is_some_and(|registry| Some(registry) != revision.registry.as_ref())
                    {
                        return Err(coverage_failure());
                    }
                    dataset.insert(GraphFact::SymbolDetails {
                        address: SymbolNode::Established(symbol),
                        name: &item.symbol.name,
                        kind: &item.symbol.kind.0,
                        language: &item.symbol.language,
                        revision: &revision.iri,
                    })?;
                }
            }
            for group in &page.groups {
                for record in &group.edges {
                    if let Some(precision) = &precision {
                        precision.project(&record.edge, *relation, reification, input, dataset)?;
                    }
                    dataset.insert_edge(&record.edge)?;
                    dataset.insert(GraphFact::Relation {
                        source: &record.edge.from,
                        relation: *relation,
                        target: &record.edge.to,
                    })?;
                }
                if let Some(usage) = selected.occurrences {
                    let sources: std::collections::BTreeMap<_, _> = page
                        .sources
                        .iter()
                        .map(|source| (&source.unit, source.text.as_deref()))
                        .collect();
                    for record in &group.occurrences {
                        let occurrence = &record.occurrence;
                        let source = if usage.source {
                            let text = sources
                                .get(&occurrence.source.unit)
                                .copied()
                                .flatten()
                                .ok_or_else(coverage_failure)?;
                            Some(source_slice(text, &occurrence.source.range)?)
                        } else {
                            None
                        };
                        dataset.insert(GraphFact::Occurrence {
                            key: &occurrence_key(occurrence),
                            occurrence,
                            source,
                        })?;
                    }
                }
            }
        }
        Ok(())
    }

    fn owner(&self, id: &SymbolAddress) -> Option<SymbolAddressNamespace> {
        if let Some(owner) = self.owners.get(id) {
            return Some(owner.clone());
        }
        if let Some(target) = self.installed.get(id) {
            return target
                .callee
                .package()
                .namespace()
                .map(|owner| owner.address_namespace());
        }
        let symbol = &self.named_package_symbols.get(id)?.0;
        symbol
            .origin
            .package
            .as_ref()
            .and_then(|package| package.namespace().ok())
            .or_else(|| {
                symbol
                    .origin
                    .runtime
                    .as_ref()
                    .and_then(|runtime| runtime.namespace().ok())
            })
            .map(|owner| owner.address_namespace())
    }

    fn remote_revision(&self, identity: &SymbolAddress) -> Result<&RemoteRevision, RiftError> {
        self.revisions
            .get(&self.owner(identity).ok_or_else(coverage_failure)?)
            .and_then(Option::as_ref)
            .ok_or_else(coverage_failure)
    }

    fn admit_references(&mut self, seed: &SymbolAddress, occurrences: Vec<QueryOccurrence>) {
        for occurrence in occurrences {
            if let Some(caller) = &occurrence.enclosing {
                self.local_edges
                    .push((caller.clone(), SymbolRelation::References, seed.clone()));
            }
            self.local.push(occurrence);
        }
    }

    fn admit_remote(
        &mut self,
        mut page: EdgeSearchPage,
        step: AdjacencyStep,
        remaining: &mut EdgeReadLimits,
        reached: &mut Option<AcquisitionBudget>,
        frontier: &mut BTreeSet<SymbolAddress>,
    ) -> Result<(), RiftError> {
        let maximum = usize::try_from(remaining.bytes_max).unwrap_or(usize::MAX);
        let charged = crate::proxy::encode_bounded(&page, maximum)
            .map_err(super::encoding_failure)?
            .len();
        remaining.bytes_max = remaining
            .bytes_max
            .checked_sub(u64::try_from(charged).map_err(|_| coverage_failure())?)
            .ok_or_else(coverage_failure)?;
        let selected_owners = page
            .groups
            .iter()
            .map(|group| self.owner(&group.seed).ok_or_else(coverage_failure))
            .collect::<Result<BTreeSet<_>, _>>()?;
        for item in &page.symbols {
            let id = item.symbol.fqdn.as_ref().ok_or_else(coverage_failure)?;
            let owner = item
                .symbol
                .origin
                .package
                .as_ref()
                .map(PackageIdentity::namespace)
                .or_else(|| {
                    item.symbol
                        .origin
                        .runtime
                        .as_ref()
                        .map(rift_protocol::read::RuntimeIdentity::namespace)
                })
                .transpose()?
                .map(|owner| owner.address_namespace())
                .or_else(|| {
                    (item.symbol.origin.source_kind == rift_protocol::read::SourceKind::Synthetic
                        && selected_owners.len() == 1)
                        .then(|| selected_owners.first().cloned())
                        .flatten()
                })
                .ok_or_else(coverage_failure)?;
            if self
                .owners
                .insert(id.clone(), owner.clone())
                .is_some_and(|held| held != owner)
            {
                return Err(coverage_failure());
            }
        }
        for group in &page.groups {
            let endpoints = group
                .edges
                .iter()
                .flat_map(|record| [&record.edge.from, &record.edge.to])
                .chain(group.occurrences.iter().flat_map(|record| {
                    std::iter::once(&record.occurrence.target).chain(&record.occurrence.enclosing)
                }));
            for endpoint in endpoints {
                if self
                    .revisions
                    .get(&self.owner(endpoint).ok_or_else(coverage_failure)?)
                    .is_some_and(Option::is_none)
                {
                    return Err(coverage_failure());
                }
            }
            // Short record identities can collide; count by content instead. Merged edges
            // are content-unique within a group, and a usage's projections share its content.
            let usages: BTreeSet<_> = group
                .occurrences
                .iter()
                .map(|record| occurrence_key(&record.occurrence))
                .collect();
            charge_records(remaining, reached, group.edges.len() + usages.len())?;
            frontier.extend(group.edges.iter().map(|record| {
                endpoint((&record.edge.from, &record.edge.to), step.direction).clone()
            }));
        }
        self.view.get_or_insert_with(|| page.view.clone());
        for warning in page.warnings.drain(..) {
            if !self.warnings.contains(&warning) {
                self.warnings.push(warning);
            }
        }
        self.pages.push((page, relation(step.kind)?));
        Ok(())
    }
}

impl RiftMcp {
    pub(super) async fn acquire_adjacency(
        &self,
        resolved: &ResolvedWorkspace,
        selected: &AdjacencySelection,
        limits: GraphLimits,
        deadline: RequestDeadline,
        context: &rift_protocol::identity::SymbolNamespace,
    ) -> Result<Result<AcquiredAdjacency, SearchUnavailable>, RiftError> {
        let mut walk = AdjacencyWalk::new(
            self,
            resolved,
            Some(selected),
            selected.step(0),
            limits,
            deadline,
        );
        walk.acquired
            .owners
            .insert(selected.seed.clone(), context.address_namespace());
        let mut frontier = BTreeSet::from([selected.seed.clone()]);
        let mut visited = BTreeSet::new();
        let mut depth = 0u32;
        'walk: while !frontier.is_empty() && selected.depth.is_none_or(|maximum| depth < maximum) {
            walk.step = selected.step(depth);
            let mut remote_seeds = Vec::new();
            for seed in std::mem::take(&mut frontier) {
                let key = (seed.clone(), walk.step);
                if let Some(cached) = walk.neighbors.get(&key) {
                    frontier.extend(cached.iter().cloned());
                    continue;
                }
                if walk
                    .acquired
                    .owner(&seed)
                    .is_none_or(|owner| owner.is_local())
                    || (walk.step.direction == TraversalDirection::Out
                        && walk.acquired.installed.contains_key(&seed))
                {
                    let mut reached = BTreeSet::new();
                    let step = walk.local_step(&seed, &mut reached).await;
                    if walk.spent(step)? {
                        break 'walk;
                    }
                    if selected.has_distinct_steps() {
                        walk.neighbors
                            .insert(key, reached.iter().cloned().collect());
                    }
                    frontier.extend(reached);
                    visited.insert(seed);
                } else if walk.step.direction == TraversalDirection::Out
                    && walk.step.kind == EdgeKind::Calls
                    && !walk.configuration.enabled
                {
                    // With global access off, an outgoing call step reads a dependency
                    // target only from its installed source. A target without one leaves
                    // its calls out of the walk, and every fact acquired so far stands.
                    walk.acquired.partial = true;
                    let warning = ReadWarning::EdgeCoverageMissing {
                        kinds: vec![EdgeKind::Calls],
                        detail:
                            "global access is off and some dependency targets of this walk have \
                                 no installed source, so their calls are missing from this answer"
                                .to_owned(),
                    };
                    if !walk.acquired.warnings.contains(&warning) {
                        walk.acquired.warnings.push(warning);
                    }
                    visited.insert(seed);
                } else {
                    visited.insert(seed.clone());
                    remote_seeds.push(seed);
                }
            }
            if !remote_seeds.is_empty() {
                let remote = walk.remote_steps(&remote_seeds, &mut frontier).await;
                if walk.reached.is_some() {
                    break 'walk;
                }
                if let Some(unavailable) = remote? {
                    return Ok(Err(unavailable));
                }
            }
            if !selected.has_distinct_steps() {
                frontier.retain(|seed| !visited.contains(seed));
            }
            depth = depth.checked_add(1).ok_or_else(coverage_failure)?;
        }
        if let Some(budget) = walk.reached {
            budget.record();
        }
        if walk.local.is_some()
            && (!walk.captured_readiness_only || walk.reached.is_some())
            && !self
                .engine_tree_matches(&resolved.published)
                .await
                .map_err(|_| coverage_failure())?
        {
            return Err(coverage_failure());
        }
        if (walk.local.is_some() || walk.local_reverse.is_some())
            && let Some(warning) = resolved.published.reads.edge_identity_warning()
        {
            walk.acquired.warnings.push(warning);
            walk.acquired.partial = true;
        }
        walk.verify_installed().await?;
        Ok(Ok(walk.acquired))
    }
}

struct AdjacencyWalk<'request> {
    server: &'request RiftMcp,
    resolved: &'request ResolvedWorkspace,
    selected: Option<&'request AdjacencySelection>,
    step: AdjacencyStep,
    deadline: RequestDeadline,
    configuration: rift_protocol::configuration::GlobalConfiguration,
    remaining: EdgeReadLimits,
    /// The acquisition budget the walk spent, once one is: the walk then stops and the
    /// acquired facts stand.
    reached: Option<AcquisitionBudget>,
    acquired: AcquiredAdjacency,
    remote: Option<RemoteSelection>,
    local: Option<(
        std::sync::Arc<rift_server::EnginePool>,
        rift_server::CalleeRoots,
    )>,
    neighbors: BTreeMap<(SymbolAddress, AdjacencyStep), Vec<SymbolAddress>>,
    local_reverse: Option<BTreeMap<SymbolAddress, BTreeSet<SymbolAddress>>>,
    /// Each local step has proved it used only its accepted capture after a readiness refusal.
    captured_readiness_only: bool,
    use_installed: Option<bool>,
    /// Package analyses this walk's installed targets were placed in, one per source set.
    installed_analyses: InstalledAnalyses,
}

impl<'request> AdjacencyWalk<'request> {
    /// Whether `step` ended because the walk spent an acquisition budget, which stops the
    /// walk with the facts it acquired; any other failure of the step is returned.
    fn spent(&self, step: Result<(), RiftError>) -> Result<bool, RiftError> {
        match step {
            Ok(()) => Ok(false),
            Err(_) if self.reached.is_some() => Ok(true),
            Err(error) => Err(error),
        }
    }

    fn new(
        server: &'request RiftMcp,
        resolved: &'request ResolvedWorkspace,
        selected: Option<&'request AdjacencySelection>,
        step: AdjacencyStep,
        limits: GraphLimits,
        deadline: RequestDeadline,
    ) -> Self {
        Self {
            server,
            resolved,
            selected,
            step,
            deadline,
            configuration: resolved.published.configuration.global_configuration(),
            remaining: EdgeReadLimits {
                requests_max: REQUESTS_MAX,
                records_max: RECORDS_MAX,
                bytes_max: u64::try_from(limits.literal_bytes_max()).unwrap_or(u64::MAX),
            },
            reached: None,
            acquired: AcquiredAdjacency::default(),
            remote: None,
            local: None,
            neighbors: BTreeMap::new(),
            local_reverse: None,
            captured_readiness_only: true,
            use_installed: None,
            installed_analyses: InstalledAnalyses::default(),
        }
    }

    async fn ensure_local(&mut self) -> Result<(), RiftError> {
        if self.resolved.stale.is_some() {
            return Err(coverage_failure());
        }
        if self.local.is_some() {
            return Ok(());
        }
        let engines = self.server.engine_pool_for(&self.resolved.published).await;
        let reads = Arc::clone(&self.resolved.published.reads);
        let capture = Arc::clone(&engines);
        let roots = self
            .server
            .blocking
            .run("graph package roots", move || {
                Ok(rift_server::CalleeRoots::read(&reads, &capture))
            })
            .await?;
        self.local = Some((engines, roots));
        Ok(())
    }

    async fn local_step(
        &mut self,
        seed: &SymbolAddress,
        frontier: &mut BTreeSet<SymbolAddress>,
    ) -> Result<(), RiftError> {
        self.ensure_local().await?;
        claim_request(&mut self.remaining, &mut self.reached)?;
        self.captured_readiness_only &= self.step.kind == EdgeKind::Calls;
        let direction = self.step.direction;
        match (direction, self.step.kind) {
            (TraversalDirection::In, EdgeKind::References) => {
                self.incoming_references(seed, frontier).await?;
            }
            (TraversalDirection::Out, EdgeKind::References) => {
                self.outgoing_references(seed, frontier).await?;
            }
            (_, EdgeKind::HasType) => self.type_step(seed, frontier).await?,
            (_, EdgeKind::Calls) => self.edge_call_step(seed, frontier).await?,
            (_, kind @ (EdgeKind::Extends | EdgeKind::Implements)) => {
                self.heritage_step(seed, kind, frontier).await?;
            }
            (_, kind) => self.edge_static_step(seed, kind, frontier)?,
        }
        Ok(())
    }

    async fn heritage_step(
        &mut self,
        seed: &SymbolAddress,
        kind: EdgeKind,
        frontier: &mut BTreeSet<SymbolAddress>,
    ) -> Result<(), RiftError> {
        let direction = self.step.direction;
        let selected = (direction == TraversalDirection::Out).then_some(seed);
        let inventory = Box::pin(self.server.inventory_for_kind(
            self.resolved,
            kind,
            selected,
            None,
            self.deadline.graph_walk_end(self.resolved.capture_elapsed),
        ))
        .await?;
        self.acquired.admit_package_details(&inventory)?;
        self.acquired.incomplete |= inventory.partial;
        self.acquired
            .warnings
            .extend(inventory.warnings.iter().cloned());
        self.acquired.edge_facts.extend(
            inventory
                .edge_facts
                .iter()
                .filter(|edge| {
                    edge.kinds.contains(&kind)
                        && match direction {
                            TraversalDirection::Out => &edge.from == seed,
                            TraversalDirection::In => &edge.to == seed,
                        }
                })
                .cloned(),
        );
        self.edge_static_step(seed, kind, frontier)?;
        for (from, relation, to) in inventory.edges(seed, relation(kind)?, direction) {
            charge_records(&mut self.remaining, &mut self.reached, 1)?;
            frontier.insert(match direction {
                TraversalDirection::Out => to.clone(),
                TraversalDirection::In => from.clone(),
            });
            self.acquired
                .local_edges
                .push((from.clone(), *relation, to.clone()));
        }
        Ok(())
    }

    async fn type_step(
        &mut self,
        seed: &SymbolAddress,
        frontier: &mut BTreeSet<SymbolAddress>,
    ) -> Result<(), RiftError> {
        let direction = self.step.direction;
        let selected = (direction == TraversalDirection::Out).then_some(seed);
        let deadline = self.deadline.graph_walk_end(self.resolved.capture_elapsed);
        let inventory = Box::pin(self.server.inventory_for_kind(
            self.resolved,
            EdgeKind::HasType,
            selected,
            None,
            deadline,
        ))
        .await?;
        self.acquired.admit_package_details(&inventory)?;
        self.acquired.incomplete |= inventory.partial;
        self.acquired
            .warnings
            .extend(inventory.warnings.iter().cloned());
        self.edge_static_step(seed, EdgeKind::HasType, frontier)?;
        self.acquired.edge_facts.extend(
            inventory
                .edge_facts
                .iter()
                .filter(|edge| {
                    edge.kinds.contains(&EdgeKind::HasType)
                        && endpoint((&edge.from, &edge.to), direction) != seed
                        && match direction {
                            TraversalDirection::Out => &edge.from == seed,
                            TraversalDirection::In => &edge.to == seed,
                        }
                })
                .cloned(),
        );
        for (from, kind, to) in inventory.edges(seed, SymbolRelation::HasType, direction) {
            charge_records(&mut self.remaining, &mut self.reached, 1)?;
            frontier.insert(match direction {
                TraversalDirection::Out => to.clone(),
                TraversalDirection::In => from.clone(),
            });
            self.acquired
                .local_edges
                .push((from.clone(), *kind, to.clone()));
        }
        Ok(())
    }

    async fn incoming_references(
        &mut self,
        seed: &SymbolAddress,
        frontier: &mut BTreeSet<SymbolAddress>,
    ) -> Result<(), RiftError> {
        let reads = &self.resolved.published.reads;
        let (engines, _) = self.local.as_ref().ok_or_else(coverage_failure)?;
        let deadline = self.deadline.graph_walk_end(self.resolved.capture_elapsed);
        let references = Box::pin(rift_server::graph_references(
            reads,
            engines,
            seed,
            self.selected
                .is_some_and(AdjacencySelection::requires_enclosing),
            rift_server::EngineWalkDeadline::AdmitBefore(deadline),
        ))
        .await;
        let references = match references {
            Ok(references) => references,
            Err(error) if error.slug() == errors::server::search_coverage_unavailable::SLUG => {
                self.acquired.incomplete = true;
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        self.acquired.incomplete |= !references.complete;
        self.acquired.edge_facts.extend(references.edges);
        self.acquired.warnings.extend(references.edge_warnings);
        let occurrences = references.occurrences;
        charge_records(&mut self.remaining, &mut self.reached, occurrences.len())?;
        frontier.extend(occurrences.iter().filter_map(|item| item.enclosing.clone()));
        self.acquired.admit_references(seed, occurrences);
        Ok(())
    }

    async fn outgoing_references(
        &mut self,
        seed: &SymbolAddress,
        frontier: &mut BTreeSet<SymbolAddress>,
    ) -> Result<(), RiftError> {
        let deadline = self.deadline.graph_walk_end(self.resolved.capture_elapsed);
        let inventory = Box::pin(self.server.inventory_for_kind(
            self.resolved,
            EdgeKind::References,
            None,
            self.selected.map_or(
                Some(rift_search::sparql::OccurrenceSelection {
                    source: false,
                    enclosing: true,
                }),
                |selected| selected.occurrences,
            ),
            deadline,
        ))
        .await?;
        self.acquired.admit_package_details(&inventory)?;
        self.acquired.incomplete |= inventory.partial;
        self.acquired
            .warnings
            .extend(inventory.warnings.iter().cloned());
        self.acquired.edge_facts.extend(
            inventory
                .edge_facts
                .iter()
                .filter(|edge| edge.from == *seed && edge.kinds.contains(&EdgeKind::References))
                .cloned(),
        );
        if let Some(indices) = inventory.outgoing_references.get(seed) {
            charge_records(&mut self.remaining, &mut self.reached, indices.len())?;
            for index in indices {
                let occurrence = inventory.local[*index].clone();
                frontier.insert(occurrence.target.clone());
                self.acquired.local_edges.push((
                    seed.clone(),
                    SymbolRelation::References,
                    occurrence.target.clone(),
                ));
                self.acquired.local.push(occurrence);
            }
        }
        Ok(())
    }

    async fn edge_call_step(
        &mut self,
        seed: &SymbolAddress,
        frontier: &mut BTreeSet<SymbolAddress>,
    ) -> Result<(), RiftError> {
        let reads = &self.resolved.published.reads;
        let (engines, roots) = self.local.as_ref().ok_or_else(coverage_failure)?;
        let direction = self.step.direction;
        let deadline = self.deadline.graph_walk_end(self.resolved.capture_elapsed);
        let answer = if let Some(target) = self.acquired.installed.get(seed) {
            self.captured_readiness_only = false;
            if direction != TraversalDirection::Out {
                return Err(coverage_failure());
            }
            Box::pin(rift_server::installed_graph_calls(
                reads,
                engines,
                roots,
                seed,
                (
                    &target.callee,
                    &target.symbol.language,
                    &target.unit,
                    &target.source,
                ),
                deadline,
            ))
            .await
        } else if direction == TraversalDirection::Out
            && !self.configuration.enabled
            && self.selected.is_some()
        {
            let inventory = Box::pin(self.server.inventory_for_kind(
                self.resolved,
                EdgeKind::Calls,
                Some(seed),
                None,
                deadline,
            ))
            .await?;
            self.acquired.admit_package_details(&inventory)?;
            self.captured_readiness_only &= inventory.captured_readiness_only;
            self.acquired
                .warnings
                .extend(inventory.warnings.iter().cloned());
            Ok(inventory.calls.get(seed).cloned().unwrap_or_default())
        } else {
            self.captured_readiness_only = false;
            Box::pin(rift_server::graph_calls(
                reads, engines, roots, seed, direction, deadline,
            ))
            .await
        };
        let mut calls = match answer {
            Ok(calls) => calls,
            Err(error) if error.slug() == errors::server::search_coverage_unavailable::SLUG => {
                self.acquired.incomplete = true;
                return Ok(());
            }
            Err(error) => return Err(error),
        };

        self.acquired.incomplete |= !calls.complete;
        self.acquired.warnings.append(&mut calls.edge_warnings);
        let details = self
            .selected
            .is_some_and(|selection| selection.symbol_details);
        if let Err(error) = self.name_package_calls(&mut calls, details).await {
            if !super::lacks_coverage(&error) {
                return Err(error);
            }
            // The unnamed dependency does not erase independently established
            // local calls. Only a positive ASK witness can use incomplete adjacency.
            self.acquired.incomplete = true;
            calls.packages.clear();
        }
        self.admit_local_calls(seed, calls, frontier)?;
        Ok(())
    }

    fn edge_static_step(
        &mut self,
        seed: &SymbolAddress,
        kind: EdgeKind,
        frontier: &mut BTreeSet<SymbolAddress>,
    ) -> Result<(), RiftError> {
        let store = self.resolved.published.reads.edges();
        self.acquired.incomplete |= !store.is_complete();
        let adjacent = match self.step.direction {
            TraversalDirection::In => store.incoming(seed),
            TraversalDirection::Out => store.outgoing(seed),
        };
        let relation = relation(kind)?;
        for edge in adjacent.iter().filter(|edge| edge.kind() == kind) {
            charge_records(&mut self.remaining, &mut self.reached, 1)?;
            let from = edge.from().clone();
            let to = edge.to().clone();
            frontier.insert(match self.step.direction {
                TraversalDirection::In => from.clone(),
                TraversalDirection::Out => to.clone(),
            });
            self.acquired.local_edges.push((from, relation, to));
            self.acquired.edge_facts.push(edge.to_protocol());
        }
        Ok(())
    }

    fn admit_local_calls(
        &mut self,
        seed: &SymbolAddress,
        calls: rift_server::GraphCalls,
        frontier: &mut BTreeSet<SymbolAddress>,
    ) -> Result<(), RiftError> {
        charge_records(
            &mut self.remaining,
            &mut self.reached,
            calls.corroboration.len(),
        )?;
        for conflict in calls.corroboration.iter().filter(|record| !record.agrees) {
            let engine_target = match &conflict.engine_target {
                rift_server::CallDestination::Local(target) => target.as_str(),
                rift_server::CallDestination::Dependency(target) => target.path().as_str(),
            };
            rift_tracing::warn!(
                component = "edges",
                authored = ?conflict.authored,
                observed = ?conflict.observed,
                static_target = %conflict.static_target.as_str(),
                engine_target,
                provider = ?conflict.provider,
                "providers resolved the same call to different targets"
            );
        }
        if self.selected.is_none() {
            self.acquired.local.extend(
                calls
                    .corroboration
                    .iter()
                    .filter(|record| record.agrees)
                    .map(|record| {
                        let (caller, target) = match self.step.direction {
                            TraversalDirection::Out => (seed, &record.static_target),
                            TraversalDirection::In => (&record.static_target, seed),
                        };
                        QueryOccurrence {
                            target_source: None,
                            target_revision: None,
                            target: target.clone(),
                            enclosing: Some(caller.clone()),
                            source: record.observed.clone(),
                            kind: EdgeKind::Calls,
                        }
                    }),
            );
        }
        if self
            .selected
            .is_none_or(|selection| selection.occurrences.is_some())
        {
            self.acquired.local.extend(call_occurrences(&calls.edges));
        }
        self.acquired.edge_facts.extend(calls.edges);
        charge_records(&mut self.remaining, &mut self.reached, calls.local.len())?;
        for (neighbor, ranges) in calls.local {
            charge_records(&mut self.remaining, &mut self.reached, ranges.len())?;
            let (caller, target) = match self.step.direction {
                TraversalDirection::Out => (seed, &neighbor),
                TraversalDirection::In => (&neighbor, seed),
            };
            self.acquired
                .local_edges
                .push((caller.clone(), SymbolRelation::Calls, target.clone()));
            frontier.insert(neighbor.clone());
        }
        Ok(())
    }

    async fn verify_installed(&self) -> Result<(), RiftError> {
        if self.acquired.installed.is_empty() {
            return Ok(());
        }
        let (_, roots) = self.local.as_ref().ok_or_else(coverage_failure)?;
        let roots = roots.clone();
        let tree = self.server.root.clone();
        let targets: Vec<_> = self
            .acquired
            .installed
            .values()
            .chain(&self.acquired.installed_witnesses)
            .cloned()
            .collect();
        self.server
            .blocking
            .run("verify installed dependency sources", move || {
                for target in targets {
                    target.verify(&roots, &tree)?;
                }
                Ok(())
            })
            .await
    }

    async fn acquire_local_reverse(&mut self) -> Result<(), RiftError> {
        if self.local_reverse.is_some() {
            return Ok(());
        }
        self.ensure_local().await?;
        self.captured_readiness_only = false;
        let reads = &self.resolved.published.reads;
        let capture = Arc::clone(reads);
        let maximum = usize::try_from(self.remaining.requests_max).unwrap_or(usize::MAX);
        let seeds = self
            .server
            .blocking
            .run("local reverse caller seeds", move || {
                capture.local_search_view_input()?.semantic_seeds(maximum)
            })
            .await?;
        let deadline = self.deadline.graph_walk_end(self.resolved.capture_elapsed);
        let mut callers = BTreeMap::<SymbolAddress, BTreeSet<SymbolAddress>>::new();
        for seed in seeds {
            claim_request(&mut self.remaining, &mut self.reached)?;
            let (engines, roots) = self.local.as_ref().ok_or_else(coverage_failure)?;
            let mut calls = Box::pin(rift_server::graph_calls(
                reads,
                engines,
                roots,
                &seed,
                TraversalDirection::Out,
                deadline,
            ))
            .await?;
            if !calls.complete {
                return Err(coverage_failure());
            }
            if !calls.packages.is_empty() {
                self.name_package_calls(&mut calls, false).await?;
            }
            charge_records(&mut self.remaining, &mut self.reached, calls.local.len())?;
            self.acquired.edge_facts.extend(calls.edges);
            for (target, occurrences) in calls.local {
                charge_records(&mut self.remaining, &mut self.reached, occurrences.len())?;
                if self
                    .acquired
                    .owner(&target)
                    .is_some_and(|owner| !owner.is_local())
                {
                    callers.entry(target).or_default().insert(seed.clone());
                }
            }
        }
        self.local_reverse = Some(callers);
        Ok(())
    }

    fn admit_local_reverse(
        &mut self,
        seeds: &[SymbolAddress],
        frontier: &mut BTreeSet<SymbolAddress>,
    ) -> Result<(), RiftError> {
        let captured = self.local_reverse.as_ref().ok_or_else(coverage_failure)?;
        for seed in seeds {
            if let Some(callers) = captured.get(seed) {
                for caller in callers {
                    self.acquired.local_edges.push((
                        caller.clone(),
                        SymbolRelation::Calls,
                        seed.clone(),
                    ));
                    frontier.insert(caller.clone());
                }
            }
        }
        Ok(())
    }

    async fn ensure_remote(&mut self) -> Result<(), RiftError> {
        if self.remote.is_none() {
            let reads = &self.resolved.published.reads;
            let mut domain = exact_domain(reads.dependency_context())?;
            if domain.packages.is_empty() && domain.runtimes.is_empty() {
                return Err(coverage_failure());
            }
            let client = self.server.global.client(&self.configuration).await?;
            let capabilities = client.capabilities().await?;
            self.acquired.revisions = std::mem::take(&mut domain.revisions);
            self.remote = Some(RemoteSelection {
                client,
                domain,
                capabilities,
            });
        }
        Ok(())
    }

    fn remember_remote_neighbors(&mut self, step: AdjacencyStep) -> Result<(), RiftError> {
        let incoming = step.direction == TraversalDirection::In;
        let (page, _) = self.acquired.pages.last().ok_or_else(coverage_failure)?;
        for group in &page.groups {
            let local = self
                .local_reverse
                .as_ref()
                .and_then(|callers| callers.get(&group.seed))
                .into_iter()
                .flatten()
                .filter(|_| incoming);
            let reached = group
                .edges
                .iter()
                .map(|record| endpoint((&record.edge.from, &record.edge.to), step.direction))
                .chain(local)
                .cloned()
                .collect();
            self.neighbors.insert((group.seed.clone(), step), reached);
        }
        Ok(())
    }

    async fn remote_steps(
        &mut self,
        remote_seeds: &[SymbolAddress],
        frontier: &mut BTreeSet<SymbolAddress>,
    ) -> Result<Option<SearchUnavailable>, RiftError> {
        let selected = self.selected.ok_or_else(coverage_failure)?;
        let step = self.step;
        let incoming = step.direction == TraversalDirection::In;
        if !self.configuration.enabled
            || (incoming && step.kind != EdgeKind::Calls)
            || selected
                .syntax_elements
                .is_some_and(|syntax_elements| syntax_elements.syntax_metadata)
        {
            return Err(coverage_failure());
        }
        self.ensure_remote().await?;
        let remote = self.remote.as_ref().ok_or_else(coverage_failure)?;
        if incoming && !remote.domain.complete {
            return Err(coverage_failure());
        }
        let bounds =
            remote
                .client
                .edge_bounds(&remote.capabilities, step.direction, &[step.kind])?;
        let needs_source = selected.syntax_elements.is_some()
            || selected.occurrences.is_some_and(|usage| usage.source);
        let include = EdgeInclude {
            source: needs_source,
            providers: true,
        };
        let ids_max = usize::try_from(bounds.max_ids)
            .unwrap_or(usize::MAX)
            .min(rift_protocol::symbol_read::SYMBOL_FQDNS_MAX);
        for seeds in distinct_seeds(remote_seeds).chunks(ids_max) {
            let remote = self.remote.as_ref().ok_or_else(coverage_failure)?;
            for seed in seeds {
                self.acquired
                    .remote_revision(&SymbolAddress::parse(seed.as_str())?)?;
            }
            let request = EdgeSearchRequest {
                edges: EdgeSelection {
                    fqdn: seed_ids(seeds)?,
                    direction: step.direction,
                    kinds: vec![step.kind],
                },
                packages: remote.domain.packages.clone(),
                runtimes: remote.domain.runtimes.clone(),
                include,
                view: self.acquired.view.as_ref().map(|view| view.id.clone()),
            };
            let page = remote
                .client
                .edge_pages_with_admission(&request, self.remaining, || {
                    claim_request(&mut self.remaining, &mut self.reached)
                })
                .await?;
            let page = match page {
                EdgeSearchResult::Page(page) => page,
                EdgeSearchResult::Unavailable(reason) => return Ok(Some(reason)),
            };
            let evidence = rift_protocol::context::PublicationEvidence::new(
                &page.analyzer_revision,
                &page.corpus_revision,
            )
            .map_err(crate::global::publication_failure)?;
            if let Err(reason) = self.acquired.publication.observe(&evidence) {
                return Ok(Some(super::unavailable(reason.reason())));
            }
            if self
                .acquired
                .view
                .as_ref()
                .is_some_and(|view| view != &page.view)
            {
                return Ok(Some(super::unavailable(
                    SymbolUnavailableReason::ViewContext,
                )));
            }
            self.acquired.admit_remote(
                page,
                step,
                &mut self.remaining,
                &mut self.reached,
                frontier,
            )?;
            if incoming {
                Box::pin(self.acquire_local_reverse()).await?;
                self.admit_local_reverse(seeds, frontier)?;
            }
            if selected.has_distinct_steps() {
                self.remember_remote_neighbors(step)?;
            }
        }
        Ok(None)
    }
}

fn call_occurrences(edges: &[rift_protocol::index::StoredEdge]) -> Vec<QueryOccurrence> {
    let calls = edges
        .iter()
        .filter(|edge| edge.kinds.contains(&EdgeKind::Calls));
    let mut occurrences = BTreeMap::new();
    for edge in calls {
        let Some(source) = &edge.occurrence else {
            continue;
        };
        let key = (&edge.from, &edge.to, source, &edge.target_revision);
        let held = occurrences.entry(key).or_insert_with(|| QueryOccurrence {
            target: edge.to.clone(),
            enclosing: Some(edge.from.clone()),
            source: source.clone(),
            target_source: edge.target_source.clone(),
            target_revision: edge.target_revision.clone(),
            kind: EdgeKind::Calls,
        });
        if held.target_source.is_none() {
            held.target_source.clone_from(&edge.target_source);
        }
    }
    occurrences.into_values().collect()
}

fn captured_occurrence(edge: &rift_index::Edge) -> QueryOccurrence {
    let binding = edge.occurrence();
    QueryOccurrence {
        target_source: edge.target_source().map(Into::into),
        target_revision: edge.target_revision().cloned(),
        target: SymbolAddress::parse(edge.to().as_str()).expect("canonical symbol FQDN"),
        enclosing: Some(SymbolAddress::parse(edge.from().as_str()).expect("canonical symbol FQDN")),
        source: rift_protocol::read::SourceUnitSpan {
            unit: binding.unit().address(),
            range: rift_protocol::read::TextRange {
                start: binding.range().start(),
                end: binding.range().end(),
            },
        },
        kind: edge.kind(),
    }
}

fn relation(kind: EdgeKind) -> Result<SymbolRelation, RiftError> {
    match kind {
        EdgeKind::Calls => Ok(SymbolRelation::Calls),
        EdgeKind::References => Ok(SymbolRelation::References),
        EdgeKind::Imports => Ok(SymbolRelation::Imports),
        EdgeKind::Aliases => Ok(SymbolRelation::Aliases),
        EdgeKind::Extends => Ok(SymbolRelation::Extends),
        EdgeKind::Implements => Ok(SymbolRelation::Implements),
        EdgeKind::Contains => Ok(SymbolRelation::Contains),
        EdgeKind::Overrides => Ok(SymbolRelation::Overrides),
        EdgeKind::Declares => Ok(SymbolRelation::Declares),
        EdgeKind::Reads => Ok(SymbolRelation::Reads),
        EdgeKind::Writes => Ok(SymbolRelation::Writes),
        EdgeKind::HasType => Ok(SymbolRelation::HasType),
        _ => Err(coverage_failure()),
    }
}

fn endpoint<'edge>(
    (from, to): (&'edge SymbolAddress, &'edge SymbolAddress),
    direction: TraversalDirection,
) -> &'edge SymbolAddress {
    match direction {
        TraversalDirection::Out => to,
        TraversalDirection::In => from,
    }
}

/// An acquisition budget one graph walk spent before it reached every edge it selects.
///
/// Reaching one is a steady state of the walk, not a missing fact: the walk stops, the facts
/// it acquired stand, the answer is evaluated and paged over them, and the walk writes the
/// budget to the log once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AcquisitionBudget {
    /// The walk claimed [`REQUESTS_MAX`] edge reads.
    Requests,
    /// The walk admitted [`RECORDS_MAX`] edge records.
    Records,
}

impl AcquisitionBudget {
    /// The name and value of the budget, as the log record carries them.
    const fn bound(self) -> (&'static str, u64) {
        match self {
            Self::Requests => ("requests_max", REQUESTS_MAX),
            Self::Records => ("records_max", RECORDS_MAX),
        }
    }

    /// Writes the one record naming the budget the walk spent.
    fn record(self) {
        let (bound, value) = self.bound();
        rift_tracing::warn!(
            component = "search",
            operation = "search.graph.acquire",
            bound = bound,
            value = value,
            "a graph walk reached its acquisition budget; the answer holds the acquired facts"
        );
    }
}

/// Claims one edge read, or records that the walk spent its request budget.
///
/// The error only unwinds the step that asked; the walk reads `reached` to tell a spent
/// budget, which stops it with every fact it acquired, from a missing fact, which refuses.
fn claim_request(
    limits: &mut EdgeReadLimits,
    reached: &mut Option<AcquisitionBudget>,
) -> Result<(), RiftError> {
    let Some(left) = limits.requests_max.checked_sub(1) else {
        *reached = Some(AcquisitionBudget::Requests);
        return Err(coverage_failure());
    };
    limits.requests_max = left;
    Ok(())
}

struct RemoteSelection {
    client: rift_cloud_client::GlobalClient,
    domain: ExactDomain,
    capabilities: rift_cloud_client::ContextBounds,
}

#[derive(Default)]
struct ExactDomain {
    packages: Vec<PackageIdentity>,
    runtimes: Vec<RuntimeIdentity>,
    revisions: RemoteRevisions,
    complete: bool,
}

fn exact_domain(context: &rift_dependency::DependencyContext) -> Result<ExactDomain, RiftError> {
    let mut entries = BTreeMap::<SymbolAddressNamespace, Option<PackageIdentity>>::new();
    let mut complete = !context.is_degraded();
    for entry in context.entries() {
        if entry.availability != rift_protocol::dependencies::PackageAvailability::Canonical {
            complete = false;
            continue;
        }
        let Some(version) = &entry.version else {
            complete = false;
            continue;
        };
        let (owner, package) = if entry.manager == rift_dependency::STANDARD_LIBRARY_MANAGER {
            let Some(library) = rift_dependency::StandardLibrary::from_name(&entry.name) else {
                complete = false;
                continue;
            };
            let owner = SymbolNamespace::Runtime {
                runtime: if library == rift_dependency::StandardLibrary::Rust {
                    "rust"
                } else {
                    library.runtime()
                }
                .to_owned(),
            };
            (owner, None)
        } else {
            let Some(registry) = &entry.registry else {
                complete = false;
                continue;
            };
            let package = PackageIdentity {
                manager: entry.manager.clone(),
                registry: registry.clone(),
                name: entry.name.clone(),
                version: version.clone(),
            };
            (package.namespace()?, Some(package))
        };
        entries.entry(owner.address_namespace()).or_insert(package);
    }
    let mut domain = ExactDomain::default();
    for (address, package) in entries {
        let Some(revision) = context.select_release(&address, None).ok().flatten() else {
            complete = false;
            domain.revisions.insert(address, None);
            continue;
        };
        let RevisionPoint::Release(owner, version) = revision.point() else {
            return Err(coverage_failure());
        };
        let registry = package
            .as_ref()
            .map(|package| Registry::parse(&package.registry))
            .transpose()?;
        if let Some(package) = package {
            domain.packages.push(package);
        } else if let SymbolNamespace::Runtime { runtime } = owner {
            domain.runtimes.push(RuntimeIdentity {
                runtime: runtime.clone(),
                version: version.to_owned(),
            });
        }
        domain.revisions.insert(
            address,
            Some(RemoteRevision {
                registry,
                iri: RevisionIri::parse(&revision.to_string())?,
            }),
        );
    }
    domain.complete = complete;
    Ok(domain)
}

/// Charges `count` edge records, or records that the walk spent its record budget, as
/// [`claim_request`] does for reads.
fn charge_records(
    limits: &mut EdgeReadLimits,
    reached: &mut Option<AcquisitionBudget>,
    count: usize,
) -> Result<(), RiftError> {
    let left = u64::try_from(count)
        .ok()
        .and_then(|count| limits.records_max.checked_sub(count));
    let Some(left) = left else {
        *reached = Some(AcquisitionBudget::Records);
        return Err(coverage_failure());
    };
    limits.records_max = left;
    Ok(())
}

fn source_slice<'source>(
    text: &'source str,
    range: &rift_protocol::read::TextRange,
) -> Result<&'source str, RiftError> {
    let start = usize::try_from(range.start).map_err(|_| coverage_failure())?;
    let end = usize::try_from(range.end).map_err(|_| coverage_failure())?;
    text.get(start..end).ok_or_else(coverage_failure)
}

pub(super) fn coverage_failure() -> RiftError {
    errors::server::search_coverage_unavailable()
        .operation("graph query adjacency")
        .error()
}

/// The distinct subjects of `seeds`, in first-seen order.
fn distinct_seeds(seeds: &[SymbolAddress]) -> Vec<SymbolAddress> {
    let mut distinct = BTreeSet::new();
    seeds
        .iter()
        .filter(|seed| distinct.insert(*seed))
        .cloned()
        .collect()
}

/// `seeds` as one edge request's subject list.
fn seed_ids(seeds: &[SymbolAddress]) -> Result<rift_protocol::symbol_read::SymbolFqdns, RiftError> {
    rift_protocol::symbol_read::SymbolFqdns::new(seeds.to_vec()).map_err(|violation| {
        errors::server::read_invalid()
            .field("edges.id")
            .violation(violation.to_string())
            .error()
    })
}

/// Usage content that tells one usage apart from every other of an answer. Equal locations
/// can carry records with different kinds or enclosing symbols.
fn occurrence_key(occurrence: &QueryOccurrence) -> String {
    let range = &occurrence.source.range;
    format!(
        "{} {} {} {} {} {} {}",
        occurrence.target.as_str(),
        occurrence.source.unit.as_str(),
        range.start,
        range.end,
        occurrence.kind.as_ref(),
        occurrence
            .enclosing
            .as_ref()
            .map_or("", SymbolAddress::as_str),
        occurrence
            .target_revision
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default(),
    )
}

#[cfg(test)]
mod budget_tests {
    use super::{
        AcquiredAdjacency, AcquisitionBudget, EdgeReadLimits, RECORDS_MAX, REQUESTS_MAX,
        SymbolAddress, charge_records, claim_request, exact_domain,
    };

    #[test]
    fn remote_adjacency_refuses_a_symbol_address_shared_by_two_registries() {
        use rift_dependency::DependencyContext;
        use rift_protocol::dependencies::RequestedPackage;

        let requested = |registry: &str| RequestedPackage {
            manager: "npm".to_owned(),
            registry: Some(registry.to_owned()),
            name: "@scope/parser".to_owned(),
            version: Some("1.0.0".to_owned()),
        };
        let public = requested("npmjs.org");
        let other = requested("registry.example/npm");
        let symbol = SymbolAddress::parse("rift://symbol/typescript/@scope/parser/sub#default")
            .expect("canonical package symbol");
        let workspace = DependencyContext::default();
        let unique = exact_domain(&workspace.with_requested(std::slice::from_ref(&public), 2))
            .expect("exact package domain");
        assert!(unique.complete);
        let owner = rift_protocol::identity::SymbolNamespace::Package {
            manager: "npm".to_owned(),
            registry: (),
            name: "@scope/parser".to_owned(),
        };
        let acquired = AcquiredAdjacency {
            owners: std::collections::BTreeMap::from([(symbol.clone(), owner.clone())]),
            revisions: unique.revisions,
            ..AcquiredAdjacency::default()
        };
        assert_eq!(
            acquired
                .remote_revision(&symbol)
                .expect("exact release")
                .iri
                .as_str(),
            "rift://revision/npm/@scope/parser@1.0.0"
        );

        let ambiguous = exact_domain(&workspace.with_requested(&[public, other], 2))
            .expect("ambiguous package domain");
        assert!(!ambiguous.complete);
        assert!(ambiguous.packages.is_empty());
        let acquired = AcquiredAdjacency {
            owners: std::collections::BTreeMap::from([(symbol.clone(), owner)]),
            revisions: ambiguous.revisions,
            ..AcquiredAdjacency::default()
        };
        assert!(acquired.remote_revision(&symbol).is_err());
    }

    fn budget() -> EdgeReadLimits {
        EdgeReadLimits {
            requests_max: REQUESTS_MAX,
            records_max: RECORDS_MAX,
            bytes_max: u64::MAX,
        }
    }

    /// D37 (#715): the request budget at its edges. Every claim up to `REQUESTS_MAX` is
    /// admitted; the one past it records the spent budget for the walk to stop on, rather
    /// than leaving a refusal the walk cannot tell from a missing fact.
    #[test]
    fn reaching_request_budget_keeps_acquisition_available() {
        let mut limits = budget();
        let mut reached = None;
        for claimed in 1..=REQUESTS_MAX {
            assert!(
                claim_request(&mut limits, &mut reached).is_ok(),
                "claim {claimed} of {REQUESTS_MAX}"
            );
            assert_eq!(reached, None, "claim {claimed}");
        }
        assert_eq!(limits.requests_max, 0);
        assert!(claim_request(&mut limits, &mut reached).is_err());
        assert_eq!(reached, Some(AcquisitionBudget::Requests));
        assert_eq!(limits.requests_max, 0, "a refused claim spends nothing");
    }

    /// D37 (#715): the record budget at its edges: below and at `RECORDS_MAX` the records are
    /// admitted, one past it records the spent budget.
    #[test]
    fn reaching_record_budget_records_the_spent_budget() {
        let records = usize::try_from(RECORDS_MAX).expect("fits");
        for (charged, admitted) in [(records - 1, true), (records, true), (records + 1, false)] {
            let mut limits = budget();
            let mut reached = None;
            assert_eq!(
                charge_records(&mut limits, &mut reached, charged).is_ok(),
                admitted,
                "charged={charged}"
            );
            assert_eq!(
                reached,
                (!admitted).then_some(AcquisitionBudget::Records),
                "charged={charged}"
            );
        }
    }

    /// The walk writes one warning record naming the budget it spent and its value.
    #[test]
    fn a_spent_budget_writes_one_record_with_its_value() {
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("warn")
            .install()
            .expect("recorder");
        AcquisitionBudget::Requests.record();
        AcquisitionBudget::Records.record();
        let records: Vec<(String, u64)> = drain
            .queued_records()
            .into_iter()
            .filter(|record| {
                record
                    .message()
                    .starts_with("a graph walk reached its acquisition budget")
            })
            .map(|record| {
                assert_eq!(record.level(), "warn", "{record:?}");
                let fields: serde_json::Value =
                    serde_json::from_str(record.fields()).expect("fields");
                (
                    fields["bound"].as_str().expect("bound").to_owned(),
                    fields["value"]
                        .as_u64()
                        .or_else(|| fields["value"].as_str().and_then(|text| text.parse().ok()))
                        .expect("value"),
                )
            })
            .collect();
        assert_eq!(
            records,
            [
                ("requests_max".to_owned(), REQUESTS_MAX),
                ("records_max".to_owned(), RECORDS_MAX)
            ]
        );
    }
}
