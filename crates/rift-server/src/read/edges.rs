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
    read::{EdgeProvider, Pagination, TextRange, TraversalDirection},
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
        let mut candidates = BTreeMap::<SymbolCandidateIdentity, Adjacency>::new();
        for direction in directions {
            let selection = OccurrenceSelection {
                symbol: request.clone(),
                direction: *direction,
                providers: std::collections::BTreeSet::new(),
                kinds: std::collections::BTreeSet::new(),
            };
            let read = match self.occurrence_read(&publication, context, &selection)? {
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

/// Adds the owned records of `candidate` as grouped edges: its selected records and the
/// competing claims at their uses, each grouped by its own target. Ownerless uses establish no
/// source contribution and stay out of edge reads. Every record at one physical occurrence
/// gives its entry at the widest range any record links to that occurrence, so the claims of
/// several providers at one use name one range.
fn project(
    candidate: &CandidateOccurrences,
    direction: TraversalDirection,
    include: EdgesInclude,
    adjacency: &mut Adjacency,
) -> Result<(), SymbolUnavailableReason> {
    let occurrence = |record: &StoredOccurrence| {
        (
            record.source.without_range().to_string(),
            record.key.clone(),
        )
    };
    let mut widest = BTreeMap::<_, TextRange>::new();
    for record in &candidate.records {
        if let Some(range) = record.source.range() {
            widest
                .entry(occurrence(record))
                .and_modify(|kept| {
                    if width(range) > width(kept) {
                        kept.clone_from(range);
                    }
                })
                .or_insert_with(|| range.clone());
        }
    }
    for record in &candidate.records {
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
        let source = match widest.get(&occurrence(record)) {
            Some(range) => record
                .source
                .with_range(range.clone())
                .map_err(|_| SymbolUnavailableReason::CorruptPublication)?,
            None => record.source.clone(),
        };
        let entry = entry(record, &source, &owner.source);
        let (unit, occurrence) = occurrence(record);
        let key = (
            unit,
            occurrence,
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
    Ok(())
}

const fn width(range: &TextRange) -> u64 {
    range.end.saturating_sub(range.start)
}

/// The entry of `record` at `occurrence`, relative to the owner at `from`.
fn entry(record: &StoredOccurrence, occurrence: &SourceAddress, from: &SourceAddress) -> EdgeEntry {
    let local = occurrence.without_range() == from.without_range();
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
        range: local.then(|| occurrence.range().cloned()).flatten(),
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
