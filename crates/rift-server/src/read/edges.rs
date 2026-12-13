//! Candidate edges projected from the occurrence publication of one read.

use std::collections::BTreeMap;

use rift_error::RiftError;
use rift_protocol::{
    context::LocalContext,
    identity::SourceAddress,
    mcp_edges::{
        CANDIDATE_EDGES_MAX, CandidateEdge, CandidateEdges, EdgeEntry, EdgeTargetBinding,
        EdgesInclude, SymbolEdgesResult,
    },
    occurrence::{OccurrenceCandidate, StoredOccurrence},
    read::{EdgeKind, EdgeProvider, Pagination, TraversalDirection},
    symbol_read::{SymbolBinding, SymbolCandidatesParams, SymbolUnavailableReason},
};
use rift_provider::{CandidateOccurrences, OccurrenceSelection, SymbolCandidateIdentity};

use super::ReadService;

/// Grouping of occurrences into one edge: owning contribution and candidate, target candidate,
/// provider, exact kind and portable kinds.
type EdgeKey = (
    String,
    Vec<u8>,
    OccurrenceCandidate,
    EdgeProvider,
    String,
    Vec<u8>,
);
/// One physical occurrence with its target evidence.
type EntryKey = (String, String, Vec<u8>);

/// Edges of one candidate, merged across the requested directions.
struct Adjacency {
    sources: Vec<SourceAddress>,
    edges: BTreeMap<EdgeKey, (CandidateEdge, BTreeMap<EntryKey, EdgeEntry>)>,
}

impl ReadService {
    /// The revision this snapshot serves and the local source context of its candidate reads,
    /// with the resolver observations of its dependency context.
    ///
    /// # Errors
    /// Returns revision failures and a context its resolver observations cannot capture.
    pub fn local_scope(
        &self,
    ) -> Result<(rift_protocol::revision::Revision, LocalContext), RiftError> {
        use rift_protocol::{
            identity::{SourceNamespace, SourceTarget},
            revision::RevisionPoint,
        };
        let served = self.served_revision()?;
        let mut address = SourceAddress::builder(
            SourceNamespace::Local,
            SourceTarget::Key("workspace".into()),
        )
        .selector("project", "local")
        .selector("worktree", "local");
        if let RevisionPoint::Commit(commit) = served.point() {
            address = address.selector("revision", commit);
        }
        let inputs = self
            .dependency_context()
            .resolver_inputs()
            .cloned()
            .unwrap_or_default();
        let context = LocalContext::capture(address.build()?, inputs).map_err(|reason| {
            rift_error::errors::server::read_unavailable()
                .operation("publication agreement")
                .detail(format!(
                    "selected publication unavailable: {:?}",
                    reason.reason()
                ))
                .error()
        })?;
        Ok((served, context))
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
        ready: bool,
        context: &LocalContext,
        claims: &rift_index::ProviderClaims,
    ) -> Result<SymbolEdgesResult, RiftError> {
        let unavailable = |reason| Ok(SymbolEdgesResult::unavailable(request, reason));
        let publication = match self
            .index
            .occurrence_publication(context, request, directions, claims)
        {
            Ok(publication) => publication,
            Err(reason) => return unavailable(reason),
        };
        let mut pagination: Option<Pagination> = None;
        let uncovered = EdgeKind::all()
            .iter()
            .filter(|kind| !publication.kinds().is_empty() && !publication.kinds().contains(kind))
            .map(AsRef::as_ref)
            .collect::<Vec<&str>>();
        if !uncovered.is_empty() {
            rift_tracing::warn!(
                component = "server",
                operation = "read.edges",
                symbol = %request.fqdn,
                kinds = ?uncovered,
                "no occurrence provider covers these edge kinds"
            );
        }
        let mut candidates = BTreeMap::<SymbolCandidateIdentity, Adjacency>::new();
        for direction in directions {
            let selection = OccurrenceSelection {
                symbol: request.clone(),
                direction: *direction,
                providers: std::collections::BTreeSet::new(),
                kinds: publication.kinds().clone(),
            };
            let read = match self.occurrence_read(&publication, context, &selection, ready)? {
                Ok(read) => read,
                Err(reason) => return unavailable(reason),
            };
            if !read.complete {
                rift_tracing::warn!(
                    component = "server",
                    operation = "read.edges",
                    symbol = %request.fqdn,
                    direction = ?direction,
                    "analysis did not cover every edge kind of the read"
                );
            }
            pagination.get_or_insert(read.pagination);
            for candidate in read.candidates {
                let adjacency = candidates
                    .entry(candidate.identity.clone())
                    .or_insert_with(|| Adjacency {
                        sources: candidate.sources.clone(),
                        edges: BTreeMap::new(),
                    });
                if let Err(reason) = project(&candidate, *direction, include, adjacency) {
                    return unavailable(reason);
                }
            }
        }
        let Some(pagination) = pagination else {
            return unavailable(SymbolUnavailableReason::Selection);
        };
        let candidates = candidates
            .into_iter()
            .map(|(identity, adjacency)| CandidateEdges {
                binding: binding(identity.binding()),
                sources: adjacency.sources,
                edges: adjacency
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
            })
            .collect();
        Ok(SymbolEdgesResult::Candidates {
            fqdn: request.fqdn.clone(),
            candidates,
            pagination,
        })
    }
}

fn binding(binding: &SymbolBinding) -> Option<SymbolBinding> {
    (!binding.is_empty()).then(|| binding.clone())
}

fn encoded(value: &impl serde::Serialize) -> Result<Vec<u8>, SymbolUnavailableReason> {
    rift_protocol::message::encode_bounded(value, rift_provider::OCCURRENCE_PUBLICATION_BYTES_MAX)
        .map_err(|_| SymbolUnavailableReason::ResultBound)
}

/// Adds the selected owned records of `candidate` as grouped edges. Ownerless uses establish no
/// source contribution and stay out of edge reads. Records that link several ranges of one
/// occurrence give one entry at the widest range.
fn project(
    candidate: &CandidateOccurrences,
    direction: TraversalDirection,
    include: EdgesInclude,
    adjacency: &mut Adjacency,
) -> Result<(), SymbolUnavailableReason> {
    for record in candidate
        .selected
        .iter()
        .filter_map(|index| candidate.records.get(*index))
    {
        let Some(owner) = &record.owner else {
            continue;
        };
        let incoming = direction == TraversalDirection::In;
        let key = (
            owner.source.to_string(),
            encoded(&owner.candidate)?,
            record.target.candidate.clone(),
            record.provider,
            record.kind.0.clone(),
            encoded(&record.kinds)?,
        );
        if !adjacency.edges.contains_key(&key) && adjacency.edges.len() >= CANDIDATE_EDGES_MAX {
            return Err(SymbolUnavailableReason::ResultBound);
        }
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
                    kinds: record.kinds.clone(),
                    entries: Vec::new(),
                },
                BTreeMap::new(),
            )
        });
        if include.providers {
            edge.providers.insert(record.provider);
        }
        let entry = entry(record, &owner.source);
        let key = (
            record.source.without_range().to_string(),
            record.key.clone(),
            encoded(&(
                &entry.target_source,
                &entry.target_binding,
                entry.derivation,
                entry.confidence,
                &entry.producer,
            ))?,
        );
        let wider = |kept: &EdgeEntry| width(&entry) > width(kept);
        match entries.get(&key) {
            Some(kept) if !wider(kept) => {}
            _ => {
                entries.insert(key, entry);
            }
        }
    }
    Ok(())
}

fn width(entry: &EdgeEntry) -> u64 {
    entry
        .range
        .as_ref()
        .map_or(0, |range| range.end.saturating_sub(range.start))
}

/// The wire entry of one physical occurrence whose edge starts at `from`.
pub(super) fn entry(record: &StoredOccurrence, from: &SourceAddress) -> EdgeEntry {
    let local = record.source.without_range() == from.without_range();
    let target = &record.target;
    let (range, source) = match &target.scope {
        Some(scope)
            if target
                .source
                .as_ref()
                .is_some_and(|source| source.without_range() == scope.without_range()) =>
        {
            (scope.range().cloned(), None)
        }
        scope => (None, scope.clone()),
    };
    let facts = binding(&target.candidate.binding);
    EdgeEntry {
        range: local.then(|| record.source.range().cloned()).flatten(),
        source: (!local).then(|| record.source.clone()),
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
