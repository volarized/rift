//! Candidate edges projected from the occurrence publication of one read.

use std::collections::BTreeMap;

use rift_error::RiftError;
use rift_protocol::{
    context::LocalContext,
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

/// Grouping of occurrences into one edge: owning contribution and candidate, target candidate,
/// exact kind, portable kind and compatible target evidence.
type EdgeKey = (String, Vec<u8>, OccurrenceCandidate, String, Vec<u8>);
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
        edge_cursor: Option<&str>,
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
        let mut candidates: Vec<_> = candidates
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
        let mut selection = request.clone();
        selection.revision = Some(self.served_revision()?);
        let next_cursor = match page(&mut candidates, &selection, directions, edge_cursor) {
            Ok(cursor) => cursor,
            Err(reason) => return unavailable(reason),
        };
        Ok(SymbolEdgesResult::Candidates {
            fqdn: request.fqdn.clone(),
            candidates,
            pagination,
            next_cursor,
        })
    }
}

/// Pages entries in candidate, edge and range order, keeping every claim at one physical
/// occurrence together, including claims grouped under a different target or provider.
fn page(
    candidates: &mut [CandidateEdges],
    request: &SymbolCandidatesParams,
    directions: &[TraversalDirection],
    cursor: Option<&str>,
) -> Result<Option<String>, SymbolUnavailableReason> {
    let invalid = || SymbolUnavailableReason::Selection;
    let start = match cursor {
        None => 0,
        Some(cursor) => {
            let bytes = data_encoding::BASE64URL_NOPAD
                .decode(cursor.as_bytes())
                .map_err(|_| invalid())?;
            let (selection, selected_directions, offset): (
                SymbolCandidatesParams,
                Vec<TraversalDirection>,
                u64,
            ) = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
            if &selection != request || selected_directions != directions {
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
        let bytes = encoded(&(request, directions, offset))?;
        Ok(Some(data_encoding::BASE64URL_NOPAD.encode(&bytes)))
    }
}

fn binding(binding: &SymbolBinding) -> Option<SymbolBinding> {
    (!binding.is_empty()).then(|| binding.clone())
}

fn encoded(value: &impl serde::Serialize) -> Result<Vec<u8>, SymbolUnavailableReason> {
    serde_json::to_vec(value).map_err(|_| SymbolUnavailableReason::CorruptPublication)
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
    for portable in &candidate.portable {
        for index in &portable.records {
            let record = &candidate.records[*index];
            let Some(owner) = &record.owner else {
                continue;
            };
            let incoming = direction == TraversalDirection::In;
            let key = (
                owner.source.to_string(),
                encoded(&owner.candidate)?,
                record.target.candidate.clone(),
                record.kind.0.clone(),
                encoded(&(portable.kind, &portable.target))?,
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
