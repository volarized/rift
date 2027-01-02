//! Acquisition of complete adjacency from the selected providers.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::sync::Arc;

use rift_error::{RiftError, errors};
use rift_protocol::edge_read::QueryOccurrence;

use rift_protocol::identity::{Registry, SymbolAddress, SymbolAddressNamespace, SymbolNamespace};
use rift_protocol::occurrence::StoredOccurrence;
use rift_protocol::read::{
    EdgeKind, PackageIdentity, ReadWarning, RuntimeIdentity, SourceUnitSpan, Symbol,
    TraversalDirection,
};
use rift_protocol::revision::RevisionPoint;
use rift_protocol::symbol_read::CapturedView;
use rift_search::sparql::{
    AdjacencySelection, AdjacencyStep, EdgeReification, GraphDatasetBuilder, GraphFact,
    OccurrenceSelection, ReachedContributions, RevisionIri, SymbolNode, SymbolRelation,
    SyntaxLocation,
};

use crate::blocking::Late;

use super::super::super::{
    RequestDeadline, ResolvedWorkspace, RiftMcp, first_moved_dependency, refuse_moved_dependency,
    refuse_moved_tree,
};
use super::exact::{candidate_pages, candidate_request, candidate_symbol};
use super::installed::{InstalledAnalyses, InstalledTarget};

mod remote;
use remote::RemotePage;
pub(in crate::server::candidates) mod claims;
pub(in crate::server) mod retained;
pub(crate) use retained::EngineTargetReads;
mod flows;
mod inventory;
pub(in crate::server::candidates) mod joined;
pub(in crate::server::candidates) mod targets;
pub(super) use flows::{AcquiredFlows, FlowAcquisition};
#[cfg(test)]
pub(super) use inventory::FILES_ASKED;
use inventory::InventoryRead;
pub(crate) use inventory::{EngineInventoryCache, Installation};
use rift_protocol::symbol_read::SymbolUnavailableReason;

struct RemoteRevision {
    registry: Option<Registry>,
    iri: RevisionIri,
}

type RemoteRevisions = BTreeMap<SymbolAddressNamespace, Option<RemoteRevision>>;

#[derive(Default)]
pub(super) struct AcquiredAdjacency {
    pages: Vec<(RemotePage, SymbolRelation)>,
    local: Vec<QueryOccurrence>,
    edge_facts: Vec<rift_protocol::index::StoredEdge>,
    /// Captured occurrence records a walk reached, with the relation each step read.
    records: Vec<(StoredOccurrence, SymbolRelation)>,
    captured_inventory: Option<rift_search::sparql::SemanticInventory>,
    /// A check that lost its caller may still occupy the workers needed for evaluation.
    pub(super) check_expired: bool,
    /// The captured occurrence records an inventory projects, once its acquisition read them:
    /// every one, or those at the symbols with the constant names of the query.
    captured_records: Option<Arc<Vec<StoredOccurrence>>>,
    /// The only symbols whose facts a query reads that selects them by constant names: those
    /// that carry the names and the other ends of their edges.
    named_symbols: Option<BTreeSet<SymbolAddress>>,
    named_package_symbols: BTreeMap<SymbolAddress, (Symbol, RevisionIri)>,
    standard_targets: targets::StandardTargets,
    installed: BTreeMap<SymbolAddress, Arc<InstalledTarget>>,
    installed_witnesses: BTreeMap<SymbolAddress, Vec<Arc<InstalledTarget>>>,
    /// What the global index named, by address and source, with the first position the engine
    /// found it at.
    published: BTreeMap<
        (SymbolAddress, SourceUnitSpan),
        (rift_server::PackageCallee, targets::NamedTarget),
    >,
    revisions: RemoteRevisions,
    owners: BTreeMap<SymbolAddress, SymbolAddressNamespace>,
    view: Option<CapturedView>,
    pub(super) publication: rift_protocol::context::PublicationAgreement,
    warnings: Vec<ReadWarning>,
    /// The dependency symbols of each step a walk left out, because the global index does not
    /// offer the edges of that direction and kind.
    unoffered: BTreeMap<AdjacencyStep, BTreeSet<SymbolAddress>>,
    incomplete: bool,
    partial: bool,
}

impl AcquiredAdjacency {
    /// Says so when the read deadline left standard library rows without a source.
    pub(super) fn warn_of_standard_deadline(&mut self) {
        if let Some(warning) = self.standard_targets.warning() {
            self.warnings.push(warning);
            self.partial = true;
        }
    }

    fn admit_inventory(&mut self, read: &InventoryRead) -> Result<(), RiftError> {
        self.admit_package_details(read)?;
        self.partial |= read.partial;
        self.edge_facts.extend(read.edge_facts.iter().cloned());
        self.local.extend(read.local.iter().cloned());
        for calls in read.calls.values() {
            self.edge_facts.extend(calls.edges.iter().cloned());
            self.local.extend(call_occurrences(calls));
        }
        for warning in &read.warnings {
            if !self.warnings.contains(warning) {
                self.warnings.push(warning.clone());
            }
        }
        Ok(())
    }

    /// Takes in the package symbols `read` named. One this walk already holds stays as it is:
    /// the project can use two releases or two copies of a package, and each edge names the
    /// release its own position lies in.
    ///
    /// # Errors
    ///
    /// Ends the attempt of a query when a file both reads captured changed between them.
    fn admit_package_details(&mut self, read: &InventoryRead) -> Result<(), RiftError> {
        for (identity, target) in &read.installed {
            match self.installed.entry(identity.clone()) {
                Entry::Vacant(vacant) => {
                    vacant.insert(Arc::clone(target));
                }
                Entry::Occupied(held) if held.get().changed_before(target) => {
                    accept_changed_dependency(target, 1, &"two reads of it differ")?;
                }
                Entry::Occupied(_) => {}
            }
        }
        self.named_package_symbols.extend(
            read.named_package_symbols
                .iter()
                .map(|(id, symbol)| (id.clone(), symbol.clone())),
        );
        Ok(())
    }

    fn capture_edge_inventory(
        &mut self,
        reads: &rift_server::ReadService,
        required: rift_search::sparql::SemanticInventory,
    ) -> Result<(), RiftError> {
        self.incomplete |= !reads.static_edges_complete()?;
        let omitted = reads.static_targets_omitted();
        self.incomplete |= !omitted.is_empty();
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
        let records = match &self.captured_records {
            Some(records) => Arc::clone(records),
            None => Arc::new(captured_records(reads, required, &|| {
                cancellation.is_cancelled()
            })?),
        };
        for record in records.iter() {
            if cancellation.is_cancelled() {
                return errors::search::query_cancelled().fail();
            }
            if std::time::Instant::now() >= deadline.at().into_std() {
                return Err(super::deadline_failure(deadline.budget()));
            }
            let record = self.standard_targets.apply(record);
            if required.edges.metadata {
                dataset.insert_occurrence_row(&record)?;
            }
            let relations = required.edges.relations
                || required.adjacency.calls
                || required.adjacency.references;
            let mut usage = false;
            for &kind in &record.kinds {
                if relations {
                    dataset.insert_occurrence(
                        &record,
                        relation(kind)?,
                        required.edges.reification,
                    )?;
                }
                usage |= matches!(
                    kind,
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
            }
            if !usage {
                continue;
            }
            if required.adjacency.references {
                dataset.insert_occurrence(
                    &record,
                    SymbolRelation::References,
                    EdgeReification::default(),
                )?;
            }
            if let (Some(selection), Some(occurrence)) =
                (required.occurrences, captured_occurrence(&record))
            {
                let candidates = rift_search::sparql::occurrence_candidates(&record);
                dataset.insert_under(candidates, |dataset| {
                    self.project_occurrence(dataset, input, &occurrence, selection)
                })?;
            }
        }
        Ok(())
    }

    pub(super) const fn named_symbols(&self) -> Option<&BTreeSet<SymbolAddress>> {
        self.named_symbols.as_ref()
    }

    /// Whether a walk left out a step whose edges the global index does not offer.
    pub(super) fn left_out_steps(&self) -> bool {
        !self.unoffered.is_empty()
    }

    fn log_steps_left_out(&self) {
        for (step, symbols) in &self.unoffered {
            let Some(first) = symbols.first() else {
                continue;
            };
            rift_tracing::warn!(
                component = "edges",
                direction = ?step.direction,
                kind = step.kind.as_ref(),
                symbols = symbols.len(),
                first = %first,
                "the global index does not offer these edges of the dependency symbols a walk \
                 reached, so the walk goes on without them"
            );
        }
    }

    pub(super) const fn is_incomplete(&self) -> bool {
        self.incomplete
    }

    pub(super) const fn remote_view(&self) -> Option<&CapturedView> {
        self.view.as_ref()
    }

    pub(super) fn take_warnings(&mut self) -> Vec<ReadWarning> {
        std::mem::take(&mut self.warnings)
    }

    /// Moves the engine and server claims at local occurrences into the occurrence records,
    /// where each competes with the other claims of its use.
    pub(super) fn settle_claims(
        mut self,
        reads: &rift_server::ReadService,
    ) -> Result<Self, RiftError> {
        let context = reads.local_context()?;
        for occurrence in &mut self.local {
            occurrence.source.unit = context
                .qualify_source(&occurrence.source.unit)
                .map_err(|_| coverage_failure())?;
        }
        if self.edge_facts.is_empty() {
            return Ok(self);
        }
        let claims = std::mem::take(&mut self.edge_facts)
            .into_iter()
            .filter(|claim| claim.provider != rift_protocol::read::EdgeProvider::Static)
            .collect::<Vec<_>>();
        let settled = reads.claim_records(&claims)?.map_err(records_unavailable)?;
        for (claim, records) in claims.into_iter().zip(settled) {
            if records.is_empty() {
                self.edge_facts.push(claim);
            }
            for record in records {
                for kind in record.kinds.clone() {
                    self.records.push((record.clone(), relation(kind)?));
                }
            }
        }
        Ok(self)
    }

    /// Projects library names without inventing a declaration kind or revision.
    /// Use the same target as the relation, including any resolved re-export.
    pub(super) fn project_endpoint_names(
        &mut self,
        reads: &rift_server::ReadService,
        dataset: &mut GraphDatasetBuilder,
        cancellation: &rift_search::sparql::QueryCancellation,
    ) -> Result<BTreeSet<EdgeKind>, RiftError> {
        if let Some(required) = self.captured_inventory
            && self.captured_records.is_none()
        {
            self.captured_records = Some(Arc::new(captured_records(reads, required, &|| {
                cancellation.is_cancelled()
            })?));
        }
        let mut missing = BTreeSet::new();
        let mut named = BTreeSet::new();
        let mut project =
            |symbol: &SymbolAddress, kinds: &[EdgeKind], external: bool| -> Result<(), RiftError> {
                if cancellation.is_cancelled() {
                    return errors::search::query_cancelled().fail();
                }
                if named.contains(symbol)
                    || !external
                        && self
                            .owner(symbol)
                            .or_else(|| reads.external_target_owner(symbol))
                            .is_none_or(|owner| owner.is_local())
                {
                    return Ok(());
                }
                let path = symbol.path();
                let name = self
                    .named_package_symbols
                    .get(symbol)
                    .map(|(symbol, _)| &symbol.name)
                    .or_else(|| path.declarations().last())
                    .or_else(|| path.module().last());
                if let Some(name) = name.filter(|name| rift_core::is_portable_name(name)) {
                    dataset.insert(GraphFact::SymbolName { symbol, name })?;
                    named.insert(symbol.clone());
                } else {
                    missing.extend(kinds.iter().copied());
                }
                Ok(())
            };
        let records = self.records.iter().map(|(record, _)| record).chain(
            self.captured_records
                .iter()
                .flat_map(|records| records.iter()),
        );
        for record in records {
            let shown = self.standard_targets.apply(record);
            let target = &shown.target;
            project(
                &target.candidate.owner,
                &shown.kinds,
                target
                    .revision
                    .as_ref()
                    .is_some_and(|revision| revision.release_version().is_some()),
            )?;
            if let Some(owner) = &shown.owner {
                project(&owner.candidate.owner, &shown.kinds, false)?;
            }
        }
        for edge in &self.edge_facts {
            project(&edge.from, &edge.kinds, false)?;
            project(
                &edge.to,
                &edge.kinds,
                edge.target_revision
                    .as_ref()
                    .is_some_and(|revision| revision.release_version().is_some()),
            )?;
        }
        Ok(missing)
    }

    pub(super) fn local_endpoints(&self) -> BTreeSet<&SymbolAddress> {
        let records = self.records.iter().flat_map(|(record, _)| {
            let owner = record.owner.iter().map(|owner| &owner.candidate.owner);
            owner.chain([&record.target.candidate.owner])
        });
        self.edge_facts
            .iter()
            .flat_map(|edge| [&edge.from, &edge.to])
            .chain(records)
            .collect()
    }

    /// Leaves out the edges that start at a dependency symbol and have an end in `changed`,
    /// the symbols whose installed files changed under the walk, and logs how many.
    ///
    /// The engine places the target of such an edge by a position in the text the walk gave
    /// it. In a file read later, another declaration can stand there.
    fn leave_out_edges_of(&mut self, changed: &BTreeSet<SymbolAddress>) {
        let installed = &self.installed;
        let stands = |from: &SymbolAddress, to: &SymbolAddress| {
            !installed.contains_key(from) || !(changed.contains(from) || changed.contains(to))
        };
        let before = self.edge_facts.len();
        self.edge_facts.retain(|edge| stands(&edge.from, &edge.to));
        self.local.retain(|occurrence| {
            let from = occurrence.enclosing.as_ref();
            from.is_none_or(|from| stands(from, &occurrence.target))
        });
        let left_out = before.saturating_sub(self.edge_facts.len());
        if left_out > 0 {
            rift_tracing::warn!(
                component = "edges",
                edges = left_out,
                "edges between symbols of a changed dependency are left out of a query"
            );
        }
    }

    /// Adds what the walk reached to `dataset`. A dependency symbol whose source `selected`
    /// asks for and nothing here holds is logged; its other facts stand.
    pub(super) fn project(
        &self,
        dataset: &mut GraphDatasetBuilder,
        selected: &AdjacencySelection,
        input: &rift_server::LocalSymbolViewInput,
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
        let mut unsourced = BTreeSet::new();
        if let Some(syntax_elements) = selected.syntax_elements {
            (captured, unsourced) = self.project_captured_declarations(dataset, syntax_elements)?;
            unsourced.extend(self.local_endpoints().into_iter().filter(|endpoint| {
                self.owner(endpoint).is_some_and(|owner| !owner.is_local())
                    && !captured.contains(endpoint)
                    && !self.installed.contains_key(*endpoint)
            }));
        }
        if let Some(first) = unsourced.first() {
            rift_tracing::warn!(
                component = "edges",
                symbols = unsourced.len(),
                first = %first,
                "dependency symbols of a query have no source at hand, so it answers without \
                 their syntax elements"
            );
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
        self.project_remote(dataset, selected, reification)
    }

    pub(super) fn project_local(
        &self,
        dataset: &mut GraphDatasetBuilder,
        input: &rift_server::LocalSymbolViewInput,
        edges: rift_search::sparql::SemanticEdges,
        occurrences: Option<OccurrenceSelection>,
    ) -> Result<(), RiftError> {
        if !edges.reification.is_empty() {
            for edge in &self.edge_facts {
                let public = edge.clone().into();
                for &kind in &edge.kinds {
                    dataset.insert_reified_edge(
                        &public,
                        relation(kind)?,
                        edges.reification,
                        (edge.target_source.as_ref(), edge.target_revision.as_ref()),
                    )?;
                }
            }
        }
        if edges.metadata {
            for edge in &self.edge_facts {
                dataset.insert_edge(&edge.clone().into())?;
            }
            for (record, _) in &self.records {
                dataset.insert_occurrence_row(&self.standard_targets.apply(record))?;
            }
        }
        if edges.relations {
            for (record, relation) in &self.records {
                let record = self.standard_targets.apply(record);
                dataset.insert_occurrence(&record, *relation, edges.reification)?;
            }
            for edge in &self.edge_facts {
                for &kind in &edge.kinds {
                    dataset.insert(GraphFact::Relation {
                        source: &edge.from,
                        relation: relation(kind)?,
                        target: &edge.to,
                    })?;
                }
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
                source_slice(
                    installed.unit_text(unit)?,
                    &installed.decoded_range(unit, range)?,
                )?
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

    /// Adds the declarations of the released symbols the walk read. Answers the symbols they
    /// belong to, and those with a declaration whose source the release did not give. A
    /// symbol whose installed source stands in for the released one is in neither.
    fn project_captured_declarations(
        &self,
        dataset: &mut GraphDatasetBuilder,
        syntax_elements: ReachedContributions,
    ) -> Result<(BTreeSet<&SymbolAddress>, BTreeSet<&SymbolAddress>), RiftError> {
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
        let texts = sources
            .iter()
            .filter_map(|(&unit, item)| Some((unit, item.text.as_deref()?)))
            .collect::<BTreeMap<_, _>>();
        let mut captured = BTreeSet::new();
        let mut unsourced = BTreeSet::new();
        for (&id, item) in &symbols {
            let released = (0_u64..)
                .zip(&item.declarations)
                .filter_map(|(index, declaration)| {
                    let unit = declaration.unit.as_ref()?;
                    let text = texts.get(unit).copied()?;
                    let excerpt = source_slice(text, &declaration.range).ok()?;
                    Some((index, unit, &declaration.range, excerpt))
                })
                .collect::<Vec<_>>();
            let synthetic =
                item.symbol.origin.source_kind == rift_protocol::read::SourceKind::Synthetic;
            let whole =
                released.len() == item.declarations.len() && (synthetic || !released.is_empty());
            // The released source differs from the installed one: the project patched the
            // package, or uses another release of it. The installed source stands in.
            if let Some(installed) = self.installed.get(id)
                && !(whole
                    && texts.get(&installed.unit).copied() == Some(installed.source.as_str()))
            {
                continue;
            }
            if !whole {
                unsourced.insert(id);
            }
            let revision = &self.remote_revision(id)?.iri;
            for (index, unit, range, excerpt) in released {
                dataset.insert_contribution_excerpt(
                    id,
                    revision,
                    SyntaxLocation { unit, range },
                    index,
                    syntax_elements.source.then_some(excerpt),
                )?;
            }
            captured.insert(id);
        }
        Ok((captured, unsourced))
    }

    fn project_remote(
        &self,
        dataset: &mut GraphDatasetBuilder,
        selected: &AdjacencySelection,
        reification: EdgeReification,
    ) -> Result<(), RiftError> {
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
                    if !reification.is_empty() {
                        dataset.insert_reified_edge(
                            &record.edge,
                            *relation,
                            reification,
                            (
                                record.edge.target_source.as_ref(),
                                record.edge.target_revision.as_ref(),
                            ),
                        )?;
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

    /// Gives each of `addresses` without an owner the package or runtime the project names it
    /// from, when it lies outside the project.
    fn name_owners(
        &mut self,
        reads: &rift_server::ReadService,
        addresses: impl IntoIterator<Item = SymbolAddress>,
    ) -> Result<(), RiftError> {
        for address in addresses {
            if self.owner(&address).is_none()
                && let Some(owner) = reads.external_target_owner(&address)
            {
                self.name_owner(reads, &address, owner)?;
            }
        }
        Ok(())
    }

    /// Records `owner` for `address` unless a step recorded one before. A dependency can have
    /// the address of a symbol the project declares: the project owns it then, so a walk reads
    /// its captured edges whichever use it met first.
    fn name_owner(
        &mut self,
        reads: &rift_server::ReadService,
        address: &SymbolAddress,
        owner: SymbolAddressNamespace,
    ) -> Result<(), RiftError> {
        if self.owners.contains_key(address) {
            return Ok(());
        }
        let owner = if !owner.is_local() && reads.declares(address)? {
            SymbolAddressNamespace::Local
        } else {
            owner
        };
        self.owners.insert(address.clone(), owner);
        Ok(())
    }

    fn remote_revision(&self, identity: &SymbolAddress) -> Result<&RemoteRevision, RiftError> {
        self.revisions
            .get(&self.owner(identity).ok_or_else(coverage_failure)?)
            .and_then(Option::as_ref)
            .ok_or_else(coverage_failure)
    }
    fn admit_remote(
        &mut self,
        mut page: RemotePage,
        step: AdjacencyStep,
        frontier: &mut BTreeSet<SymbolAddress>,
    ) -> Result<(), RiftError> {
        for item in &page.symbols {
            let id = item.symbol.fqdn.as_ref().ok_or_else(coverage_failure)?;
            let owner = item
                .symbol
                .origin
                .package
                .as_ref()
                .map(rift_protocol::read::PackageIdentity::namespace)
                .or_else(|| {
                    item.symbol
                        .origin
                        .runtime
                        .as_ref()
                        .map(RuntimeIdentity::namespace)
                })
                .transpose()?
                .ok_or_else(coverage_failure)?
                .address_namespace();
            if self
                .owners
                .insert(id.clone(), owner.clone())
                .is_some_and(|previous| previous != owner)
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
            frontier.extend(group.edges.iter().map(|record| {
                endpoint((&record.edge.from, &record.edge.to), step.direction).clone()
            }));
        }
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
    /// The failure of a read of edges that `deadline` ended: the work of the index while there
    /// is any, else what it was doing. `late` is `None` where it asked a language server.
    pub(super) async fn edges_failure(
        &self,
        deadline: RequestDeadline,
        late: Option<Late>,
    ) -> RiftError {
        tokio::time::sleep_until(deadline.at()).await;
        if self.index_status().await.indexing {
            return self.readiness_error(deadline).await;
        }
        let published = Arc::clone(&self.published.read().await.current);
        let start = deadline.at().checked_sub(deadline.budget());
        let kept = if start.is_some_and(|start| published.engine_inventory.goes_on_since(start)) {
            "; what the language server has answered is kept, so the same request goes on from there"
        } else {
            ""
        };
        let unfinished = |operation: &str, step: &str| {
            crate::server::unfinished_read(operation, step, kept, deadline)
        };
        let error = match late {
            Some(late @ Late::Queued) => super::late_failure(late, deadline.budget()),
            Some(Late::Working) => unfinished("edges of the query", "reading the edges"),
            None => unfinished(
                "language engine read",
                "reading the edges from the language server",
            ),
        };
        rift_tracing::warn!(
            component = "read",
            operation = "read.edges",
            %error,
            "a read of edges spent its whole time"
        );
        rift_tracing::publish_in_flight("edges_timeout");
        error
    }

    /// Refuses what was read beside the files of the tree unless they are still those of the
    /// publication `resolved` serves. A read of files Git keeps takes nothing from the tree.
    ///
    /// # Errors
    ///
    /// Returns the failure of the comparison, or why the read does not stand.
    pub(super) async fn accept_unmoved_tree(
        &self,
        resolved: &ResolvedWorkspace,
    ) -> Result<(), RiftError> {
        if resolved.published.serves_git_files() || self.tree_matches(resolved).await? {
            return Ok(());
        }
        Err(refuse_moved_tree("engine references"))
    }

    /// Walks `selected` over captured and released facts. The inner error refuses a step no
    /// index answers and names the reason; the client reads it as it is.
    ///
    /// With `rows_stand`, each row is true without the others: a walk that starts in the
    /// project then leaves out the outgoing steps the global index does not offer.
    pub(super) async fn acquire_adjacency(
        &self,
        resolved: &ResolvedWorkspace,
        selected: &AdjacencySelection,
        rows_stand: bool,
        deadline: RequestDeadline,
        context: &rift_protocol::identity::SymbolNamespace,
    ) -> Result<Result<AcquiredAdjacency, RiftError>, RiftError> {
        let mut walk =
            AdjacencyWalk::new(self, resolved, Some(selected), selected.step(0), deadline);
        walk.acquired
            .owners
            .insert(selected.seed.clone(), context.address_namespace());
        walk.leaves_out_unoffered = rows_stand && context.is_local();
        let mut frontier = BTreeSet::from([selected.seed.clone()]);
        let mut visited = BTreeSet::new();
        let mut depth = 0u32;
        while !frontier.is_empty() && selected.depth.is_none_or(|maximum| depth < maximum) {
            walk.step = selected.step(depth);
            walk.capture_step(&frontier).await?;
            let mut remote_seeds = Vec::new();
            for seed in std::mem::take(&mut frontier) {
                let key = (seed.clone(), walk.step);
                if let Some(cached) = walk.neighbors.get(&key) {
                    frontier.extend(cached.iter().cloned());
                    continue;
                }
                if walk.steps_locally(&seed) {
                    let mut reached = BTreeSet::new();
                    walk.local_step(&seed, &mut reached).await?;
                    if selected.has_distinct_steps() {
                        walk.neighbors
                            .insert(key, reached.iter().cloned().collect());
                    }
                    frontier.extend(reached);
                    visited.insert(seed);
                } else if let Some(detail) = walk.calls_left_out(depth).await {
                    walk.acquired.partial = true;
                    let warning = ReadWarning::EdgeCoverageMissing {
                        kinds: vec![EdgeKind::Calls],
                        detail: detail.to_owned(),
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
                if resolved.published.serves_git_files() {
                    return Ok(Err(super::not_served(
                        "edges of dependencies and standard libraries at a commit or in \
                         staged files",
                    )));
                }
                if let Err(refusal) = accept_remote_step(&walk.configuration, walk.step, selected) {
                    return Ok(Err(refusal));
                }
                walk.remote_steps(&remote_seeds, &mut frontier).await?;
            }
            if !selected.has_distinct_steps() {
                frontier.retain(|seed| !visited.contains(seed));
            }
            depth = depth.checked_add(1).ok_or_else(coverage_failure)?;
        }
        self.verify_walk(resolved, &mut walk).await?;
        let reads = &resolved.published.reads;
        let endpoints = walk.acquired.local_endpoints();
        let endpoints = endpoints.into_iter().cloned().collect::<Vec<_>>();
        walk.acquired.name_owners(reads, endpoints)?;
        if let Err(refusal) = walk.accept_commit_sources() {
            return Ok(Err(refusal));
        }
        let owners =
            reads.external_target_owners_of(walk.acquired.records.iter().map(|(record, _)| record));
        walk.acquired.standard_targets = self
            .name_standard_targets(
                resolved,
                walk.acquired.records.iter().map(|(record, _)| record),
                &owners,
                &mut walk.acquired.publication,
                walk.deadline.graph_walk_end(resolved.capture_elapsed),
            )
            .await
            .joined_with(
                &joined::EngineTargets::of_edges(
                    &walk.acquired.edge_facts,
                    &walk.acquired.installed,
                ),
                walk.acquired.records.iter().map(|(record, _)| record),
                &owners,
                reads.dependency_context(),
            );
        walk.acquired.warn_of_standard_deadline();
        Ok(Ok(walk.acquired))
    }

    async fn verify_walk(
        &self,
        resolved: &ResolvedWorkspace,
        walk: &mut AdjacencyWalk<'_>,
    ) -> Result<(), RiftError> {
        walk.acquired.log_steps_left_out();
        if walk.local.is_some() {
            self.accept_unmoved_tree(resolved).await?;
        }
        if (walk.local.is_some() || walk.local_reverse.is_some())
            && let Some(warning) = resolved.published.reads.edge_identity_warning()
        {
            walk.acquired.warnings.push(warning);
            walk.acquired.partial = true;
        }
        walk.verify_installed().await
    }
}

struct AdjacencyWalk<'request> {
    server: &'request RiftMcp,
    resolved: &'request ResolvedWorkspace,
    selected: Option<&'request AdjacencySelection>,
    step: AdjacencyStep,
    deadline: RequestDeadline,
    configuration: rift_protocol::configuration::GlobalConfiguration,
    acquired: AcquiredAdjacency,
    remote: Option<RemoteSelection>,
    local: Option<(
        std::sync::Arc<rift_server::EnginePool>,
        rift_server::CalleeRoots,
    )>,
    neighbors: BTreeMap<(SymbolAddress, AdjacencyStep), Vec<SymbolAddress>>,
    /// The captured uses of the seeds of this step, in its direction.
    captured: BTreeMap<SymbolAddress, Arc<rift_server::AddressUses>>,
    local_reverse: Option<BTreeMap<SymbolAddress, BTreeSet<SymbolAddress>>>,
    /// Each local step has proved it used only its accepted capture after a readiness refusal.
    use_installed: Option<bool>,
    /// A request of this walk to the global index failed, so the walk asks it nothing more.
    index_failed: bool,
    /// How long this walk waits for the global index.
    index_wait: targets::IndexWait,
    /// Whether an outgoing step the global index does not offer is left out of the answer.
    leaves_out_unoffered: bool,
    /// Package analyses this walk's installed targets were placed in, one per source set.
    installed_analyses: InstalledAnalyses,
}

impl<'request> AdjacencyWalk<'request> {
    fn new(
        server: &'request RiftMcp,
        resolved: &'request ResolvedWorkspace,
        selected: Option<&'request AdjacencySelection>,
        step: AdjacencyStep,
        deadline: RequestDeadline,
    ) -> Self {
        Self {
            server,
            resolved,
            selected,
            step,
            deadline,
            configuration: resolved.published.configuration.global_configuration(),
            acquired: AcquiredAdjacency::default(),
            remote: None,
            local: None,
            neighbors: BTreeMap::new(),
            captured: BTreeMap::new(),
            local_reverse: None,
            use_installed: None,
            index_failed: false,
            index_wait: targets::IndexWait::of_running_answer(),
            leaves_out_unoffered: false,
            installed_analyses: InstalledAnalyses::default(),
        }
    }

    async fn ensure_local(&mut self) -> Result<(), RiftError> {
        if self.local.is_some() {
            return Ok(());
        }
        let engines = self.server.engine_pool_for(&self.resolved.published).await;
        self.server.python_files(self.resolved).await?;
        let reads = Arc::clone(&self.resolved.published.reads);
        let capture = Arc::clone(&engines);
        let roots = self
            .server
            .lanes
            .read
            .run("graph package roots", move || {
                Ok(rift_server::CalleeRoots::read(&reads, &capture))
            })
            .await?;
        self.local = Some((engines, roots));
        Ok(())
    }

    /// Whether the project answers this step of `seed`: it is no symbol of a dependency, or
    /// an outgoing step reads it from its installed source.
    fn steps_locally(&self, seed: &SymbolAddress) -> bool {
        self.acquired
            .owner(seed)
            .is_none_or(|owner| owner.is_local())
            || (self.step.direction == TraversalDirection::Out
                && self.acquired.installed.contains_key(seed))
    }

    /// Why this step leaves out the calls of a dependency target without an installed source,
    /// or `None` when the global index answers them. Every fact acquired so far stands.
    async fn calls_left_out(&mut self, depth: u32) -> Option<&'static str> {
        if self.step.direction != TraversalDirection::Out || self.step.kind != EdgeKind::Calls {
            return None;
        }
        if depth > 0 && self.resolved.published.serves_git_files() {
            return Some(
                "a read at a commit or of staged files holds the edges of the project alone, so \
                 the calls of the dependencies this walk reached are missing from this answer",
            );
        }
        (!self.configuration.enabled || depth > 0 && self.index_capabilities().await.is_none())
            .then_some(
                "the global index is off or does not answer, and some dependency targets of this \
                 walk have no installed source, so their calls are missing from this answer",
            )
    }

    /// Accepts the symbols this walk reached when the query reads their source: a commit and
    /// the staged files hold the source of the project alone.
    ///
    /// # Errors
    ///
    /// Refuses a symbol of a dependency at a commit or in staged files.
    fn accept_commit_sources(&self) -> Result<(), RiftError> {
        let sources = self
            .selected
            .is_some_and(|selected| selected.syntax_elements.is_some());
        if !sources || !self.resolved.published.serves_git_files() {
            return Ok(());
        }
        let acquired = &self.acquired;
        let outside = |endpoint| {
            acquired
                .owner(endpoint)
                .is_some_and(|owner| !owner.is_local())
        };
        if acquired.local_endpoints().into_iter().any(outside) {
            return Err(super::not_served(
                "syntax elements of dependencies and standard libraries at a commit or in \
                 staged files",
            ));
        }
        Ok(())
    }

    /// Reads the captured uses this step needs, for all seeds of `frontier` together.
    async fn capture_step(&mut self, frontier: &BTreeSet<SymbolAddress>) -> Result<(), RiftError> {
        self.captured.clear();
        self.acquired
            .name_owners(&self.resolved.published.reads, frontier.iter().cloned())?;
        let seeds = frontier
            .iter()
            .filter(|seed| {
                !self
                    .neighbors
                    .contains_key(&(SymbolAddress::clone(seed), self.step))
                    && self.steps_locally(seed)
            })
            .cloned()
            .collect();
        self.capture_uses(seeds).await
    }

    /// Reads the captured uses of `seeds` in the direction of this step, on the read lane:
    /// the files that state them are read and bound, which no async worker waits for.
    async fn capture_uses(&mut self, seeds: BTreeSet<SymbolAddress>) -> Result<(), RiftError> {
        if seeds.is_empty() {
            return Ok(());
        }
        let direction = self.step.direction;
        let reads = Arc::clone(&self.resolved.published.reads);
        let uses = self
            .server
            .lanes
            .read
            .run("graph captured uses", move || {
                reads.adjacent_uses(&seeds, direction)
            })
            .await?;
        self.captured.extend(uses);
        Ok(())
    }

    async fn local_step(
        &mut self,
        seed: &SymbolAddress,
        frontier: &mut BTreeSet<SymbolAddress>,
    ) -> Result<(), RiftError> {
        self.ensure_local().await?;
        let direction = self.step.direction;
        let first_record = self.acquired.records.len();
        let first_edge = self.acquired.edge_facts.len();
        self.edge_static_step(seed, self.step.kind, frontier)
            .await?;
        match (direction, self.step.kind) {
            (TraversalDirection::In, EdgeKind::References) => {
                self.incoming_references(seed, frontier).await?;
            }
            (TraversalDirection::Out, EdgeKind::References) => {
                self.outgoing_references(seed, frontier).await?;
            }
            (_, EdgeKind::HasType) => self.type_step(seed, frontier).await?,
            (_, EdgeKind::Calls) => {
                self.edge_call_step(seed, frontier).await?;
                if direction == TraversalDirection::Out {
                    self.follow_definitions(first_record, first_edge, frontier);
                }
            }
            (_, kind @ (EdgeKind::Extends | EdgeKind::Implements)) => {
                self.heritage_step(seed, kind, frontier).await?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Join before choosing the next seeds. Waiting until RDF projection would
    /// ask for another step from a re-export that has no body of its own.
    fn follow_definitions(
        &self,
        first_record: usize,
        first_edge: usize,
        frontier: &mut BTreeSet<SymbolAddress>,
    ) {
        let edges = &self.acquired.edge_facts[first_edge..];
        let records = &self.acquired.records[first_record..];
        if records.is_empty() || edges.is_empty() {
            return;
        }
        let reads = &self.resolved.published.reads;
        let uses = || records.iter().map(|(record, _)| record);
        let owners = reads.external_target_owners_of(uses());
        let joined = joined::JoinedUses::of(
            uses(),
            &joined::EngineTargets::of_edges(edges, &self.acquired.installed),
            &owners,
            reads.dependency_context(),
        );
        if joined.is_empty() {
            return;
        }
        let mut keep = BTreeSet::new();
        for record in uses() {
            if !targets::is_name_only(record) || joined.conflicts_with(record) {
                keep.insert(&record.target.candidate.owner);
            }
        }
        frontier.retain(|name| {
            keep.contains(name)
                || joined
                    .declaration_of(name)
                    .is_none_or(|target| target.symbol == *name)
        });
        // The engine declaration is itself a neighbor, including when a second
        // authored name points to it.
        frontier.extend(
            edges
                .iter()
                .filter(|edge| {
                    edge.provider != rift_protocol::read::EdgeProvider::Static
                        && edge.kinds.contains(&EdgeKind::Calls)
                })
                .map(|edge| edge.to.clone()),
        );
    }

    async fn heritage_step(
        &mut self,
        seed: &SymbolAddress,
        kind: EdgeKind,
        frontier: &mut BTreeSet<SymbolAddress>,
    ) -> Result<(), RiftError> {
        let direction = self.step.direction;
        let inventory = Box::pin(self.server.inventory_for_kind(
            self.resolved,
            kind,
            (seed, direction),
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
        for edge in inventory.edges(seed, kind, direction) {
            frontier.insert(match direction {
                TraversalDirection::Out => edge.to.clone(),
                TraversalDirection::In => edge.from.clone(),
            });
        }
        Ok(())
    }

    async fn type_step(
        &mut self,
        seed: &SymbolAddress,
        frontier: &mut BTreeSet<SymbolAddress>,
    ) -> Result<(), RiftError> {
        let direction = self.step.direction;
        let deadline = self.deadline.graph_walk_end(self.resolved.capture_elapsed);
        let inventory = Box::pin(self.server.inventory_for_kind(
            self.resolved,
            EdgeKind::HasType,
            (seed, direction),
            None,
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
        for edge in inventory.edges(seed, EdgeKind::HasType, direction) {
            frontier.insert(match direction {
                TraversalDirection::Out => edge.to.clone(),
                TraversalDirection::In => edge.from.clone(),
            });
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

        frontier.extend(occurrences.iter().filter_map(|item| item.enclosing.clone()));
        self.acquired.local.extend(occurrences);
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
            (seed, TraversalDirection::Out),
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
            for index in indices {
                let occurrence = inventory.local[*index].clone();
                frontier.insert(occurrence.target.clone());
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
                (seed, direction),
                None,
                deadline,
            ))
            .await?;
            self.acquired.admit_package_details(&inventory)?;
            self.acquired
                .warnings
                .extend(inventory.warnings.iter().cloned());
            Ok(inventory.calls.get(seed).cloned().unwrap_or_default())
        } else {
            Box::pin(rift_server::graph_calls(
                reads, engines, roots, seed, direction, deadline,
            ))
            .await
        };
        let details = self
            .selected
            .is_some_and(|selection| selection.symbol_details);
        if let Some(calls) = self.known_calls(answer, details).await? {
            self.admit_local_calls(seed, calls, frontier);
        }
        Ok(())
    }

    /// The calls one read of a symbol established, with their package callees named, or
    /// `None` when it established none. A read or a name that falls short marks the walk
    /// incomplete and takes no other call away.
    async fn known_calls(
        &mut self,
        answer: Result<rift_server::GraphCalls, RiftError>,
        details: bool,
    ) -> Result<Option<rift_server::GraphCalls>, RiftError> {
        let mut calls = match answer {
            Ok(calls) => calls,
            Err(error) if error.slug() == errors::server::search_coverage_unavailable::SLUG => {
                self.acquired.incomplete = true;
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        self.acquired.incomplete |= !calls.complete;
        self.acquired.warnings.append(&mut calls.edge_warnings);
        if let Err(error) = self.name_package_calls(&mut calls, details).await {
            if !super::lacks_coverage(&error) {
                return Err(error);
            }
            // The unnamed dependency does not erase independently established
            // local calls. Only a positive ASK witness can use incomplete adjacency.
            self.acquired.incomplete = true;
            calls.packages.clear();
        }
        Ok(Some(calls))
    }

    /// Reads one step of `kind` from the captured uses of `seed`.
    async fn edge_static_step(
        &mut self,
        seed: &SymbolAddress,
        kind: EdgeKind,
        frontier: &mut BTreeSet<SymbolAddress>,
    ) -> Result<(), RiftError> {
        let relation = relation(kind)?;
        let incoming = self.step.direction == TraversalDirection::In;
        if !self.captured.contains_key(seed) {
            self.capture_uses(BTreeSet::from([seed.clone()])).await?;
        }
        let Some(uses) = self.captured.get(seed) else {
            return Ok(());
        };
        for edge in uses.edges() {
            if let Some(owner) = edge.target_owner() {
                self.acquired
                    .name_owner(&self.resolved.published.reads, edge.to(), owner)?;
            }
            // The owner of a captured use is a symbol or a file module of the project.
            self.acquired
                .owners
                .entry(edge.from().clone())
                .or_insert(SymbolAddressNamespace::Local);
        }
        for record in uses.records() {
            let Some(owner) = &record.owner else {
                continue;
            };
            let (from, to) = (&owner.candidate.owner, &record.target.candidate.owner);
            let far = if incoming { from } else { to };
            let selected = record.kinds.contains(&kind)
                || kind == EdgeKind::References
                    && record.kinds.iter().any(|kind| {
                        matches!(
                            kind,
                            EdgeKind::Calls
                                | EdgeKind::Imports
                                | EdgeKind::Aliases
                                | EdgeKind::Extends
                                | EdgeKind::Implements
                                | EdgeKind::Reads
                                | EdgeKind::Writes
                                | EdgeKind::HasType
                        )
                    });
            if selected {
                frontier.insert(far.clone());
                self.acquired.records.push((record.clone(), relation));
            }
        }
        Ok(())
    }

    fn admit_local_calls(
        &mut self,
        seed: &SymbolAddress,
        calls: rift_server::GraphCalls,
        frontier: &mut BTreeSet<SymbolAddress>,
    ) {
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
            self.acquired.local.extend(call_occurrences(&calls));
        }
        self.acquired.edge_facts.extend(calls.edges);

        frontier.extend(calls.local.into_iter().map(|(neighbor, _)| neighbor));
    }

    /// Compares the installed dependency files this walk captured with those on disk.
    ///
    /// # Errors
    ///
    /// Ends the attempt of a query when one changed, once. A later attempt keeps what it
    /// captured, except the edges [`AcquiredAdjacency::leave_out_edges_of`] names.
    async fn verify_installed(&mut self) -> Result<(), RiftError> {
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
            .chain(self.acquired.installed_witnesses.values().flatten())
            .cloned()
            .collect();
        let changed = self
            .server
            .lanes
            .read
            .run("verify installed dependency sources", move || {
                let changed = targets.into_iter().filter_map(|target| {
                    let error = target.verify(&roots, &tree).err()?;
                    Some((target, error))
                });
                Ok(changed.collect::<Vec<_>>())
            })
            .await?;
        let Some((target, error)) = changed.first() else {
            return Ok(());
        };
        let targets = changed.iter().map(|(target, _)| target.as_ref());
        self.server.installed_analyses.release(targets);
        accept_changed_dependency(target, changed.len(), error)?;
        let changed = changed
            .iter()
            .map(|(target, _)| target.id().clone())
            .collect();
        self.acquired.leave_out_edges_of(&changed);
        Ok(())
    }

    /// Reads the calls out of every symbol of the project once, to find the callers of the
    /// package symbols this walk asks for.
    async fn acquire_local_reverse(&mut self) -> Result<(), RiftError> {
        if self.local_reverse.is_some() {
            return Ok(());
        }
        self.ensure_local().await?;
        let reads = &self.resolved.published.reads;
        // The calls of every seed follow, so their captured edges are read together.
        self.server.assembled_edges(reads).await?;
        let capture = Arc::clone(reads);
        let (seeds, coverage) = self
            .server
            .lanes
            .read
            .run("local reverse caller seeds", move || {
                capture.local_search_view_input()?.semantic_seeds()
            })
            .await?;
        self.acquired.incomplete |= coverage == rift_server::InventoryCoverage::Partial;
        let deadline = self.deadline.graph_walk_end(self.resolved.capture_elapsed);
        let mut callers = BTreeMap::<SymbolAddress, BTreeSet<SymbolAddress>>::new();
        for seed in seeds {
            let (engines, roots) = self.local.as_ref().ok_or_else(coverage_failure)?;
            let answer = Box::pin(rift_server::graph_calls(
                reads,
                engines,
                roots,
                &seed,
                TraversalDirection::Out,
                deadline,
            ))
            .await;
            let known = self.known_calls(answer, false).await?;
            // The callers found until then would read as all of them.
            if tokio::time::Instant::now() >= deadline {
                return Err(super::deadline_failure(self.deadline.budget()));
            }
            let Some(calls) = known else {
                continue;
            };
            self.acquired.edge_facts.extend(calls.edges);
            let targets = calls.local.iter().map(|(target, _)| target.clone());
            self.acquired.name_owners(reads, targets)?;
            for (target, _) in calls.local {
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
                    frontier.insert(caller.clone());
                }
            }
        }
        Ok(())
    }

    async fn ensure_remote(&mut self) -> Result<(), RiftError> {
        if self.remote.is_none() {
            let reads = &self.resolved.published.reads;
            let mut domain =
                exact_domain(reads.dependency_context(), &self.configuration.registries)?;
            if domain.packages.is_empty() && domain.runtimes.is_empty() {
                return Err(coverage_failure());
            }
            let slot = self.server.global.client(&self.configuration).await?;
            let client = crate::global::served_client(
                &slot,
                self.resolved.published.reads.dependency_context(),
                &self.configuration.registries,
            )?;
            let capabilities = client
                .answer_by(self.deadline.at(), "getStats", client.capabilities())
                .await?;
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
    ) -> Result<(), RiftError> {
        let selected = self.selected.ok_or_else(coverage_failure)?;
        let step = self.step;
        let incoming = step.direction == TraversalDirection::In;
        self.ensure_remote().await?;
        let remote = self.remote.as_ref().ok_or_else(coverage_failure)?;
        if incoming && !remote.domain.complete {
            return Err(coverage_failure());
        }
        let bounds = remote
            .client
            .edge_bounds(&remote.capabilities, step.direction, &[step.kind]);
        let bounds = match bounds {
            // What the index advertises states this; no request of the walk failed.
            Err(error)
                if self.leaves_out_unoffered
                    && !incoming
                    && error.slug() == errors::server::read_unsupported::SLUG =>
            {
                let left_out = self.acquired.unoffered.entry(step).or_default();
                left_out.extend(remote_seeds.iter().cloned());
                return Ok(());
            }
            bounds => bounds?,
        };
        let needs_source = selected.syntax_elements.is_some()
            || selected.occurrences.is_some_and(|usage| usage.source);
        let ids_max = usize::try_from(bounds.max_ids)
            .unwrap_or(usize::MAX)
            .min(rift_protocol::symbol_read::SYMBOL_FQDNS_MAX);
        let mut releases = BTreeMap::<_, Vec<_>>::new();
        for seed in distinct_seeds(remote_seeds) {
            releases
                .entry(
                    self.acquired
                        .owner(&seed)
                        .ok_or_else(coverage_failure)?
                        .clone(),
                )
                .or_default()
                .push(seed);
        }
        for seeds in releases.values().flat_map(|seeds| seeds.chunks(ids_max)) {
            let remote = self.remote.as_ref().ok_or_else(coverage_failure)?;
            for seed in seeds {
                self.acquired
                    .remote_revision(&SymbolAddress::parse(seed.as_str())?)?;
            }
            let revision = self.acquired.remote_revision(&seeds[0])?.iri.revision()?;
            let read = remote::acquire(
                &remote.client,
                seeds,
                step,
                &revision,
                needs_source,
                &mut self.acquired.publication,
            );
            let page = remote
                .client
                .answer_by(self.deadline.at(), "edges", read)
                .await?;
            self.acquired.admit_remote(page, step, frontier)?;
            if incoming {
                Box::pin(self.acquire_local_reverse()).await?;
                self.admit_local_reverse(seeds, frontier)?;
            }
            if selected.has_distinct_steps() {
                self.remember_remote_neighbors(step)?;
            }
        }
        Ok(())
    }
}

/// Accepts a step from symbols of packages or runtimes, whose edges the global index holds.
///
/// # Errors
///
/// Refuses, by its reason, a step that no index answers.
fn accept_remote_step(
    configuration: &rift_protocol::configuration::GlobalConfiguration,
    step: AdjacencyStep,
    selected: &AdjacencySelection,
) -> Result<(), RiftError> {
    if !configuration.enabled {
        return Err(super::not_served(
            "edges of released packages and runtimes ([global] enabled is false)",
        ));
    }
    if step.direction == TraversalDirection::In && step.kind != EdgeKind::Calls {
        return Err(super::not_served(format!(
            "incoming {} edges of released packages and runtimes",
            step.kind.as_ref()
        )));
    }
    if selected
        .syntax_elements
        .is_some_and(|syntax_elements| syntax_elements.syntax_metadata)
    {
        return Err(super::not_served(
            "the kind or language of the syntax elements a walk over released facts reaches",
        ));
    }
    Ok(())
}

fn call_occurrences(calls: &rift_server::GraphCalls) -> Vec<QueryOccurrence> {
    let mut authored = BTreeMap::<_, Vec<_>>::new();
    for (target, ranges) in &calls.local {
        for source in ranges {
            authored.entry((target, &source.unit)).or_default().push((
                source.range.start,
                source.range.end,
                source,
            ));
        }
    }
    let authored = authored
        .into_iter()
        .map(|(key, ranges)| (key, rift_analysis::EnclosingDefinitions::new(ranges)))
        .collect::<BTreeMap<_, _>>();
    let calls = calls
        .edges
        .iter()
        .filter(|edge| edge.kinds.contains(&EdgeKind::Calls));
    let mut occurrences = BTreeMap::new();
    for edge in calls {
        let Some(source) = &edge.occurrence else {
            continue;
        };
        let source = [&edge.to, &edge.from]
            .into_iter()
            .find_map(|target| {
                authored
                    .get(&(target, &source.unit))
                    .and_then(|ranges| ranges.resolve(source.range.start, source.range.end))
                    .copied()
            })
            .unwrap_or(source);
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

/// The captured uses of the snapshot that a query with `required` reads, as candidate-bound
/// records. The read stops soon after `cancelled` holds.
fn captured_records(
    reads: &rift_server::ReadService,
    required: rift_search::sparql::SemanticInventory,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Vec<StoredOccurrence>, RiftError> {
    reads
        .occurrence_records_cancellable(required.edge_kinds(), cancelled)?
        .map_err(records_unavailable)
}

fn records_unavailable(reason: SymbolUnavailableReason) -> RiftError {
    reason.read_error(
        "search",
        &rift_protocol::symbol_read::SymbolReadErrorContext::new("captured occurrence records"),
    )
}

/// The physical use of `record` by its owner; `None` without an owner or a project location.
fn captured_occurrence(record: &StoredOccurrence) -> Option<QueryOccurrence> {
    let edge = rift_search::sparql::occurrence_edge(record)?;
    Some(QueryOccurrence {
        target_source: None,
        target_revision: None,
        target: edge.to,
        enclosing: Some(edge.from),
        source: edge.occurrence?,
        kind: *record.kinds.first()?,
    })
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

struct RemoteSelection {
    client: rift_cloud_client::GlobalClient,
    domain: ExactDomain,
    capabilities: rift_cloud_client::Capabilities,
}

#[derive(Default)]
struct ExactDomain {
    packages: Vec<PackageIdentity>,
    runtimes: Vec<RuntimeIdentity>,
    revisions: RemoteRevisions,
    complete: bool,
}

/// The exact releases of `context` the global index can answer about. A package of a registry
/// the configuration does not serve is incomplete and has no usable revision, so no request
/// names it.
fn exact_domain(
    context: &rift_dependency::DependencyContext,
    registries: &rift_protocol::configuration::RegistryConfiguration,
) -> Result<ExactDomain, RiftError> {
    let mut entries = BTreeMap::<SymbolAddressNamespace, Option<PackageIdentity>>::new();
    let mut complete = !context.is_degraded();
    let mut unserved = BTreeSet::<SymbolAddressNamespace>::new();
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
            let served = Registry::parse(registry)
                .is_ok_and(|registry| registries.for_manager(&entry.manager) == Some(registry));
            if !served {
                complete = false;
                unserved.insert(
                    SymbolNamespace::Package {
                        manager: entry.manager.clone(),
                        registry: (),
                        name: entry.name.clone(),
                    }
                    .address_namespace(),
                );
                continue;
            }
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
    for address in unserved {
        entries.remove(&address);
        domain.revisions.insert(address, None);
    }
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
                iri: RevisionIri::of(&revision)?,
            }),
        );
    }
    domain.complete = complete;
    Ok(domain)
}

fn source_slice<'source>(
    text: &'source str,
    range: &rift_protocol::read::TextRange,
) -> Result<&'source str, RiftError> {
    let start = usize::try_from(range.start).map_err(|_| coverage_failure())?;
    let end = usize::try_from(range.end).map_err(|_| coverage_failure())?;
    text.get(start..end).ok_or_else(coverage_failure)
}

/// Accepts that the installed files of `target`, the first of `targets`, changed while a query
/// read them, for `reason`: the query keeps what it captured, and logs the first change.
///
/// # Errors
///
/// Ends the attempt instead while the query can start over for the change.
fn accept_changed_dependency(
    target: &InstalledTarget,
    targets: usize,
    reason: &dyn std::fmt::Display,
) -> Result<(), RiftError> {
    if let Some(refusal) = refuse_moved_dependency("installed dependency sources") {
        return Err(refusal);
    }
    if first_moved_dependency() {
        target.log_changed(targets, reason);
    }
    Ok(())
}

pub(in crate::server::candidates) fn coverage_failure() -> RiftError {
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
mod domain_tests {
    use super::{AcquiredAdjacency, SymbolAddress, exact_domain};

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
        let unique = exact_domain(
            &workspace.with_requested(std::slice::from_ref(&public), 2),
            &rift_protocol::configuration::RegistryConfiguration::default(),
        )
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
            "pkg:npm/@scope/parser@1.0.0"
        );

        let ambiguous = exact_domain(
            &workspace.with_requested(&[public, other], 2),
            &rift_protocol::configuration::RegistryConfiguration::default(),
        )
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

    #[tokio::test]
    async fn the_callers_of_a_package_symbol_are_refused_when_time_ends_before_all_are_read()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        use std::time::Duration;

        use rift_error::errors::search::query_deadline_exceeded;
        use rift_protocol::read::{EdgeKind, TraversalDirection};

        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        crate::server::hermetic_workspace(&root, "[global]\nenabled=false\n")?;
        std::fs::write(root.join("main.mjs"), "export function caller() {}\n")?;
        let limits = rift_index::WorkspaceIndexLimits::default();
        let server = super::RiftMcp::build_settled(&root, limits).await?;
        let published = std::sync::Arc::clone(&server.published.read().await.current);
        let resolved = super::ResolvedWorkspace::current(published, Duration::ZERO);
        let step = super::AdjacencyStep {
            kind: EdgeKind::Calls,
            direction: TraversalDirection::In,
        };
        for (budget, refused) in [
            (Duration::from_secs(30), None),
            (Duration::ZERO, Some(query_deadline_exceeded::SLUG)),
        ] {
            let deadline = super::RequestDeadline::starting(budget);
            let mut walk = super::AdjacencyWalk::new(&server, &resolved, None, step, deadline);
            let read = Box::pin(walk.acquire_local_reverse()).await;
            assert_eq!(read.err().map(|error| error.slug()), refused, "{budget:?}");
        }
        Ok(())
    }
}
