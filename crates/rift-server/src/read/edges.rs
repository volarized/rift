//! Candidate edges projected from the occurrence publication of one read.

use std::collections::{BTreeMap, btree_map::Entry};
use std::sync::Arc;

use rift_error::RiftError;
use rift_index::PublicationEnd;
use rift_protocol::{
    context::{LocalContext, PublicationEvidence},
    identity::SourceAddress,
    mcp_edges::{
        CandidateEdge, CandidateEdges, EdgeEntry, EdgeTargetBinding, EdgesInclude,
        SymbolEdgesResult,
    },
    occurrence::{OccurrenceCandidate, StoredOccurrence},
    read::{Pagination, TextRange, TraversalDirection},
    symbol_read::{SymbolBinding, SymbolCandidatesParams, SymbolUnavailableReason},
};
use rift_provider::{CandidateOccurrences, OccurrenceSelection, SymbolCandidateIdentity};

use super::ReadService;

#[cfg(test)]
thread_local! {
    pub(super) static ENCODINGS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Grouping of occurrences into one edge: owning contribution and candidate, target candidate,
/// exact kind, portable kind and compatible target evidence.
type EdgeKey = (String, Arc<[u8]>, OccurrenceCandidate, String, Arc<[u8]>);
/// One physical occurrence with its target evidence.
type EntryKey = (String, String, Vec<u8>);

/// Edges of one candidate, merged across the requested directions.
pub struct CandidateEdgeProjection {
    sources: Vec<SourceAddress>,
    edges: BTreeMap<EdgeKey, (CandidateEdge, BTreeMap<EntryKey, EdgeEntry>)>,
}

impl CandidateEdgeProjection {
    /// Starts an adjacency for the selected contributions of one candidate.
    #[must_use]
    pub fn new(sources: Vec<SourceAddress>) -> Self {
        Self {
            sources,
            edges: BTreeMap::new(),
        }
    }

    /// Adds original occurrences in one selected direction.
    ///
    /// # Errors
    /// Refuses inconsistent provider evidence.
    pub fn add(
        &mut self,
        candidate: &CandidateOccurrences,
        direction: TraversalDirection,
        include: EdgesInclude,
    ) -> Result<(), SymbolUnavailableReason> {
        project(candidate, direction, include, self)
    }

    /// Adds original records admitted for one selected candidate and direction.
    ///
    /// # Errors
    /// Refuses inconsistent candidate or target evidence.
    pub fn add_records(
        &mut self,
        identity: &OccurrenceCandidate,
        records: Vec<StoredOccurrence>,
        context: &LocalContext,
        direction: TraversalDirection,
        include: EdgesInclude,
    ) -> Result<(), SymbolUnavailableReason> {
        let candidate =
            CandidateOccurrences::from_records(identity, self.sources.clone(), records, context)?;
        self.add(&candidate, direction, include)
    }

    /// The uses `publication` holds of an address the project does not declare, as the edges of
    /// one candidate without a source. None of them leaves the address.
    fn undeclared(
        publication: &rift_provider::OccurrencePublication,
        directions: &[TraversalDirection],
        include: EdgesInclude,
        context: &LocalContext,
    ) -> Result<CandidateEdges, SymbolUnavailableReason> {
        let mut adjacency = Self::new(Vec::new());
        let mut targets = BTreeMap::<OccurrenceCandidate, Vec<StoredOccurrence>>::new();
        if directions.contains(&TraversalDirection::In) {
            for record in publication.records() {
                let target = record.target.candidate.clone();
                targets.entry(target).or_default().push(record.clone());
            }
        }
        for (target, records) in targets {
            adjacency.add_records(&target, records, context, TraversalDirection::In, include)?;
        }
        Ok(adjacency.finish(&SymbolBinding::default()))
    }

    /// Finishes the candidate with entries in physical source order.
    #[must_use]
    pub fn finish(self, selected: &SymbolBinding) -> CandidateEdges {
        CandidateEdges {
            binding: binding(selected),
            sources: self.sources,
            edges: self
                .edges
                .into_values()
                .map(|(mut edge, entries)| {
                    edge.entries = entries.into_values().collect();
                    edge.entries.sort_by_key(|entry| {
                        entry.range.as_ref().map(|range| (range.start, range.end))
                    });
                    edge
                })
                .collect(),
        }
    }
}

impl ReadService {
    /// Reads the edges of each selected candidate of `request` from the captured occurrences
    /// of every kind in this snapshot and the language engine `claims`, in `directions`, after context, candidate and source
    /// selection. A coverage gap is logged as an operator warning.
    ///
    /// # Errors
    /// Returns revision and index failures. Selection, coverage and bounds are typed outcomes.
    pub fn symbol_edges_in_context(
        &self,
        request: &SymbolCandidatesParams,
        directions: &[TraversalDirection],
        include: EdgesInclude,
        edge_cursor: Option<&str>,
        context: &LocalContext,
        claims: &rift_index::ProviderClaims,
    ) -> Result<SymbolEdgesResult, RiftError> {
        self.symbol_edges_retargeted(
            request,
            directions,
            include,
            edge_cursor,
            context,
            claims,
            |record| record,
        )
    }

    /// Reads edges like [`Self::symbol_edges_in_context`], with every original record passed
    /// through `retarget` before candidate selection, grouping and paging.
    ///
    /// # Errors
    /// Returns revision and index failures. Selection, coverage and bounds are typed outcomes.
    #[allow(clippy::too_many_arguments)]
    pub fn symbol_edges_retargeted(
        &self,
        request: &SymbolCandidatesParams,
        directions: &[TraversalDirection],
        include: EdgesInclude,
        edge_cursor: Option<&str>,
        context: &LocalContext,
        claims: &rift_index::ProviderClaims,
        retarget: impl FnMut(StoredOccurrence) -> StoredOccurrence,
    ) -> Result<SymbolEdgesResult, RiftError> {
        request.check_page()?;
        let publication = self
            .edge_publication(request, directions, context, claims, &|| false)?
            .map_records(retarget)
            .map_err(|reason| edge_error(reason, request))?;
        self.published_edges(
            &publication,
            request,
            directions,
            include,
            edge_cursor,
            context,
        )
    }

    /// The occurrences adjacent to the candidates `request` selects, in `directions`, that
    /// every page of an edges read serves. The read stops soon after `cancelled` holds.
    ///
    /// # Errors
    /// Returns the failure of a read whose candidates or context cannot be selected, and a
    /// cancelled read.
    pub fn edge_publication(
        &self,
        request: &SymbolCandidatesParams,
        directions: &[TraversalDirection],
        context: &LocalContext,
        claims: &rift_index::ProviderClaims,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<rift_provider::OccurrencePublication, RiftError> {
        self.index
            .occurrence_publication_cancellable(context, request, directions, claims, cancelled)
            .map_err(|end| publication_error(&end, request))
    }

    /// The uses the project has of the address `request` names, or of one of the `written`
    /// names that stand for it, when the project does not declare it: a symbol of a library.
    /// An installed source selects only its own callers. Local selections return `None`.
    ///
    /// # Errors
    /// Returns the failure of a read whose context cannot be selected, and a cancelled read.
    pub fn undeclared_publication(
        &self,
        request: &SymbolCandidatesParams,
        written: &[rift_protocol::identity::SymbolAddress],
        context: &LocalContext,
        claims: &rift_index::ProviderClaims,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Option<rift_provider::OccurrencePublication>, RiftError> {
        self.index
            .undeclared_publication(context, request, written, claims, cancelled)
            .map_err(|end| publication_error(&end, request))
    }

    /// Reads every edge `publication` holds at once, without the line of an occurrence. The
    /// publication is the one [`Self::edge_publication`] gave for the same `request` and
    /// `directions`, or [`Self::undeclared_publication`] for the same `request`. The uses of an
    /// address the project does not declare stand in one candidate without a source. An address
    /// without a candidate stays unexplained until [`Self::explain_missing_edges`].
    ///
    /// # Errors
    /// Returns revision and index failures. Selection, coverage and bounds are typed outcomes.
    pub fn every_published_edge(
        &self,
        publication: &rift_provider::OccurrencePublication,
        request: &SymbolCandidatesParams,
        directions: &[TraversalDirection],
        include: EdgesInclude,
        context: &LocalContext,
    ) -> Result<SymbolEdgesResult, RiftError> {
        request.check_page()?;
        let unavailable = |reason: SymbolUnavailableReason| Err(edge_error(reason, request));
        let mut pagination: Option<Pagination> = None;
        let mut candidates = BTreeMap::<SymbolCandidateIdentity, CandidateEdgeProjection>::new();
        let mut uncovered = Vec::new();
        for direction in directions {
            let selection = OccurrenceSelection {
                symbol: request.clone(),
                direction: *direction,
                providers: std::collections::BTreeSet::new(),
                kinds: std::collections::BTreeSet::new(),
            };
            let read = match self.occurrence_read(publication, context, &selection)? {
                Ok(read) => read,
                Err(reason) => return unavailable(reason),
            };
            if !read.complete {
                uncovered.push(*direction);
            }
            pagination.get_or_insert(read.pagination);
            for candidate in read.candidates {
                let adjacency = candidates
                    .entry(candidate.identity.clone())
                    .or_insert_with(|| CandidateEdgeProjection::new(candidate.sources.clone()));
                if let Err(reason) = adjacency.add(&candidate, *direction, include) {
                    return unavailable(reason);
                }
            }
        }
        if !uncovered.is_empty() {
            rift_tracing::warn!(
                component = "server",
                operation = "read.edges",
                symbol = %request.fqdn,
                directions = ?uncovered,
                "analysis did not cover every edge kind of the read"
            );
        }
        let Some(mut pagination) = pagination else {
            return unavailable(SymbolUnavailableReason::Selection);
        };
        let mut candidates = candidates
            .into_iter()
            .map(|(identity, adjacency)| adjacency.finish(identity.binding()))
            .collect::<Vec<_>>();
        if pagination.total == 0 && !publication.records().is_empty() {
            pagination = Pagination::new(request.page, request.max_results, 1);
            if request.page == 1 {
                let uses =
                    CandidateEdgeProjection::undeclared(publication, directions, include, context);
                match uses {
                    Ok(uses) => candidates.push(uses),
                    Err(reason) => return unavailable(reason),
                }
            }
        }
        Ok(SymbolEdgesResult {
            fqdn: request.fqdn.clone(),
            candidates,
            pagination,
            next_cursor: None,
            closest: Vec::new(),
            library: None,
            unreadable: None,
        })
    }

    /// Reads what [`Self::every_published_edge`] reads, each occurrence with its line.
    ///
    /// # Errors
    /// Returns revision and index failures. Selection, coverage and bounds are typed outcomes.
    pub fn every_placed_edge(
        &self,
        publication: &rift_provider::OccurrencePublication,
        request: &SymbolCandidatesParams,
        directions: &[TraversalDirection],
        include: EdgesInclude,
        context: &LocalContext,
    ) -> Result<SymbolEdgesResult, RiftError> {
        let mut read =
            self.every_published_edge(publication, request, directions, include, context)?;
        self.place_entries(&mut read.candidates);
        Ok(read)
    }

    /// Reads one page of the edges [`Self::every_placed_edge`] reads. Each page projects the
    /// whole publication again.
    ///
    /// # Errors
    /// Returns revision and index failures. Selection, coverage and bounds are typed outcomes.
    pub fn published_edges(
        &self,
        publication: &rift_provider::OccurrencePublication,
        request: &SymbolCandidatesParams,
        directions: &[TraversalDirection],
        include: EdgesInclude,
        edge_cursor: Option<&str>,
        context: &LocalContext,
    ) -> Result<SymbolEdgesResult, RiftError> {
        let mut read =
            self.every_placed_edge(publication, request, directions, include, context)?;
        self.explain_missing_edges(std::slice::from_mut(&mut read), &|| false)?;
        let mut selection = request.clone();
        selection.revision = Some(self.served_revision()?);
        let evidence = match self.index.occurrence_evidence() {
            Ok(evidence) => evidence,
            Err(reason) => return Err(edge_error(reason, request)),
        };
        read.next_cursor = match page_candidate_edges(
            &mut read.candidates,
            &selection,
            directions,
            edge_cursor,
            &evidence,
        ) {
            Ok(cursor) => cursor,
            Err(SymbolUnavailableReason::Selection) => {
                return Err(rift_error::errors::server::read_invalid()
                    .field("edge_cursor")
                    .violation(format!(
                        "cursor {} does not match the selected symbol {} and publication",
                        rift_core::excerpt(edge_cursor.unwrap_or("(missing)")),
                        rift_core::excerpt(request.fqdn.as_str())
                    ))
                    .error());
            }
            Err(reason) => return Err(edge_error(reason, request)),
        };
        Ok(read)
    }
}

fn publication_error(end: &PublicationEnd, request: &SymbolCandidatesParams) -> RiftError {
    match end {
        PublicationEnd::Unavailable(reason) => edge_error(*reason, request),
        PublicationEnd::Cancelled => rift_error::errors::server::read_cancelled().error(),
    }
}

fn edge_error(reason: SymbolUnavailableReason, request: &SymbolCandidatesParams) -> RiftError {
    reason.read_error(
        "edges",
        &rift_protocol::symbol_read::SymbolReadErrorContext::symbol(request),
    )
}

impl ReadService {
    /// The owner outside the project, a runtime or a package, of each target of `records`
    /// without a source, looked up by address.
    #[must_use]
    pub fn external_target_owners_of<'record>(
        &self,
        records: impl IntoIterator<Item = &'record StoredOccurrence>,
    ) -> BTreeMap<
        rift_protocol::identity::SymbolAddress,
        rift_protocol::identity::SymbolAddressNamespace,
    > {
        records
            .into_iter()
            .filter(|record| record.target.source.is_none())
            .map(|record| &record.target.candidate.owner)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .filter_map(|target| {
                let owner = self.index.external_target_owner(target)?;
                Some((target.clone(), owner.address_namespace()))
            })
            .collect()
    }

    /// The runtime or package that owns `address`, when a use of the project names it there,
    /// looked up by address.
    #[must_use]
    pub fn external_target_owner(
        &self,
        address: &rift_protocol::identity::SymbolAddress,
    ) -> Option<rift_protocol::identity::SymbolAddressNamespace> {
        self.index
            .external_target_owner(address)
            .map(rift_protocol::identity::SymbolNamespace::address_namespace)
    }

    /// Sets the line of each occurrence, read from the served file that holds it: the line of
    /// its byte range, or of the start of its owner when it has none. An occurrence whose
    /// file the index does not hold keeps no line.
    fn place_entries(&self, candidates: &mut [CandidateEdges]) {
        let mut files = BTreeMap::<&str, Option<Vec<usize>>>::new();
        for edge in candidates
            .iter_mut()
            .flat_map(|candidate| candidate.edges.iter_mut())
        {
            for entry in &mut edge.entries {
                let (file, start) = match (&entry.source, &entry.range) {
                    (Some(occurrence), _) => {
                        (occurrence, occurrence.range().map(|range| range.start))
                    }
                    (None, Some(range)) => (&edge.from, Some(range.start)),
                    (None, None) => (&edge.from, edge.from.range().map(|range| range.start)),
                };
                let starts = files.entry(file.unit_str()).or_insert_with(|| {
                    let path = super::source_bytes::publication_path(file).ok()?;
                    let served = self.index.file(&path)?;
                    rift_core::line::line_starts(served.source())
                        .into_iter()
                        .map(|start| {
                            usize::try_from(
                                served
                                    .original_range(rift_protocol::read::TextRange {
                                        start: start as u64,
                                        end: start as u64,
                                    })
                                    .start,
                            )
                            .ok()
                        })
                        .collect::<Option<Vec<_>>>()
                });
                entry.line = starts
                    .as_ref()
                    .zip(start)
                    .map(|(starts, start)| rift_core::line::line_of(starts, start));
            }
        }
    }
}

/// Pages entries in candidate, edge and range order, keeping every claim at one physical
/// occurrence together, including claims grouped under a different target or provider.
///
/// # Errors
/// Refuses a cursor for another selection or an invalid page offset.
pub fn page_candidate_edges(
    candidates: &mut [CandidateEdges],
    request: &SymbolCandidatesParams,
    directions: &[TraversalDirection],
    cursor: Option<&str>,
    evidence: &PublicationEvidence,
) -> Result<Option<String>, SymbolUnavailableReason> {
    let invalid = || SymbolUnavailableReason::Selection;
    let start = match cursor {
        None => 0,
        Some(cursor) => {
            let bytes = data_encoding::BASE64URL_NOPAD
                .decode(cursor.as_bytes())
                .map_err(|_| invalid())?;
            let (selection, selected_directions, publication, offset): (
                SymbolCandidatesParams,
                Vec<TraversalDirection>,
                PublicationEvidence,
                u64,
            ) = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
            if &selection != request
                || selected_directions != directions
                || &publication != evidence
            {
                return Err(invalid());
            }
            usize::try_from(offset).map_err(|_| invalid())?
        }
    };
    let mut occurrences = BTreeMap::new();
    let mut counts = Vec::<u64>::new();
    let occurrence = |candidate, from: &SourceAddress, entry: &EdgeEntry| {
        (
            candidate,
            from.without_range().to_string(),
            entry.range.as_ref().map(|range| (range.start, range.end)),
            entry.source.as_ref().map(ToString::to_string),
        )
    };
    for (candidate, adjacency) in candidates.iter().enumerate() {
        for edge in &adjacency.edges {
            for entry in &edge.entries {
                let next = counts.len();
                let position = *occurrences
                    .entry(occurrence(candidate, &edge.from, entry))
                    .or_insert_with(|| {
                        counts.push(0);
                        next
                    });
                counts[position] = counts[position].saturating_add(1);
            }
        }
    }
    if start > counts.len() || (cursor.is_some() && start == counts.len()) {
        return Err(invalid());
    }
    let mut end = start;
    let mut entries = 0_u64;
    for count in &counts[start..] {
        if end > start && entries.saturating_add(*count) > request.max_results {
            break;
        }
        entries = entries.saturating_add(*count);
        end += 1;
    }
    for (candidate, adjacency) in candidates.iter_mut().enumerate() {
        for edge in &mut adjacency.edges {
            edge.entries.retain(|entry| {
                let key = occurrence(candidate, &edge.from, entry);
                occurrences
                    .get(&key)
                    .is_some_and(|position| (start..end).contains(position))
            });
        }
        adjacency.edges.retain(|edge| !edge.entries.is_empty());
    }
    if end == counts.len() {
        Ok(None)
    } else {
        let offset = u64::try_from(end).map_err(|_| invalid())?;
        let bytes = encoded(&(request, directions, evidence, offset))?;
        Ok(Some(data_encoding::BASE64URL_NOPAD.encode(&bytes)))
    }
}

fn binding(binding: &SymbolBinding) -> Option<SymbolBinding> {
    (!binding.is_empty()).then(|| binding.clone())
}

fn encoded(value: &impl serde::Serialize) -> Result<Vec<u8>, SymbolUnavailableReason> {
    #[cfg(test)]
    ENCODINGS.set(ENCODINGS.get() + 1);
    serde_json::to_vec(value).map_err(|_| SymbolUnavailableReason::CorruptPublication)
}

/// Encodes each distinct key once for this projection.
fn order_key<K: Ord + serde::Serialize>(
    keys: &mut BTreeMap<K, Arc<[u8]>>,
    key: K,
) -> Result<Arc<[u8]>, SymbolUnavailableReason> {
    match keys.entry(key) {
        Entry::Occupied(held) => Ok(Arc::clone(held.get())),
        Entry::Vacant(slot) => {
            let bytes = encoded(slot.key())?.into();
            Ok(Arc::clone(slot.insert(bytes)))
        }
    }
}

/// Adds the owned records of `candidate` as grouped edges: its selected records and the
/// competing claims at their uses, each grouped by its own target. Ownerless uses establish no
/// source contribution and stay out of edge reads. Every record at one physical occurrence
/// gives its entry at the widest range any record links to that occurrence, so the claims of
/// several providers at one use name one range.
fn project(
    candidate: &CandidateOccurrences,
    direction: TraversalDirection,
    include: EdgesInclude,
    adjacency: &mut CandidateEdgeProjection,
) -> Result<(), SymbolUnavailableReason> {
    fn occurrence(record: &StoredOccurrence) -> (&str, &str) {
        (record.source.unit_str(), &record.key)
    }
    let mut widest = BTreeMap::<_, (&TextRange, &SourceAddress)>::new();
    for record in &candidate.records {
        if let Some(range) = record.source.range() {
            widest
                .entry(occurrence(record))
                .and_modify(|kept| {
                    if width(range) > width(kept.0) {
                        *kept = (range, &record.source);
                    }
                })
                .or_insert((range, &record.source));
        }
    }
    // A caller can have several ranges and kinds. All callers of the same
    // target share its order key for each kind.
    let mut targets = BTreeMap::new();
    let mut owners = BTreeMap::new();
    for portable in &candidate.portable {
        let target = order_key(&mut targets, (portable.kind, &portable.target))?;
        for index in &portable.records {
            let record = &candidate.records[*index];
            let Some(owner) = &record.owner else {
                continue;
            };
            let incoming = direction == TraversalDirection::In;
            let key = (
                owner.source.to_string(),
                order_key(&mut owners, &owner.candidate)?,
                record.target.candidate.clone(),
                record.kind.0.clone(),
                Arc::clone(&target),
            );
            let (edge, entries) = adjacency.edges.entry(key).or_insert_with(|| {
                (
                    CandidateEdge {
                        from: owner.source.clone(),
                        from_symbol: incoming.then(|| owner.symbol.clone()),
                        from_binding: incoming
                            .then(|| binding(&owner.candidate.binding))
                            .flatten(),
                        to: record.target.symbol.clone(),
                        providers: std::collections::BTreeSet::new(),
                        kind: record.kind.clone(),
                        kinds: portable.kind.into_iter().collect(),
                        entries: Vec::new(),
                    },
                    BTreeMap::new(),
                )
            });
            if include.providers {
                edge.providers.insert(record.provider);
            }
            let (unit, occurrence) = occurrence(record);
            let source = widest
                .get(&(unit, occurrence))
                .map_or(&record.source, |(_, source)| *source);
            let entry = entry(record, source, &owner.source);
            let key = (
                unit.to_owned(),
                occurrence.to_owned(),
                encoded(&(
                    &entry.target_source,
                    &entry.target_binding,
                    entry.derivation,
                    entry.confidence,
                    &entry.producer,
                ))?,
            );
            entries.entry(key).or_insert(entry);
        }
    }
    Ok(())
}

const fn width(range: &TextRange) -> u64 {
    range.end.saturating_sub(range.start)
}

/// The entry of `record` at `occurrence`, relative to the owner at `from`.
pub(super) fn entry(
    record: &StoredOccurrence,
    occurrence: &SourceAddress,
    from: &SourceAddress,
) -> EdgeEntry {
    let local = occurrence.unit_str() == from.unit_str();
    let target = &record.target;
    let (range, source) = match &target.scope {
        Some(scope)
            if target
                .source
                .as_ref()
                .is_some_and(|source| source.unit_str() == scope.unit_str()) =>
        {
            (scope.range().cloned(), None)
        }
        scope => (None, scope.clone()),
    };
    let facts = binding(&target.candidate.binding);
    EdgeEntry {
        range: local.then(|| occurrence.range().cloned()).flatten(),
        line: None,
        source: (!local).then(|| occurrence.clone()),
        derivation: record.derivation,
        confidence: record.confidence,
        target_source: target.source.clone(),
        target_binding: (facts.is_some() || range.is_some() || source.is_some()).then_some(
            EdgeTargetBinding {
                facts,
                range,
                source,
            },
        ),
        producer: record.producer.clone(),
    }
}

#[cfg(test)]
mod worktree_tests;
