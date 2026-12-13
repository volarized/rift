//! Acquires shared occurrence records and the metadata selected by a graph read.

use super::{AdjacencyStep, candidate_symbol, coverage_failure};
use rift_cloud_client::GlobalClient;
use rift_error::RiftError;
use rift_protocol::{
    context::{PublicationAgreement, PublicationEvidence},
    edge_read::{
        EdgeOccurrence, EdgeRecord, EdgeRecordId, EdgeRecordIdentity, QueryOccurrence, QuerySymbol,
    },
    identity::{
        Registry, SourceAddress, SourceNamespace, SourceTarget, SymbolFqdn, SymbolNamespace,
    },
    mcp_edges::{CandidateEdge, EdgesParams, SymbolEdgesResult},
    mcp_symbol::SymbolsParams,
    read::{Edge, ReadWarning, SourceUnitId, SourceUnitSpan, TraversalDirection},
    revision::Revision,
    symbol_read::{SymbolAddresses, SymbolCandidate, SymbolCandidatesResult, SymbolContribution},
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(serde::Serialize)]
pub(super) struct RemotePage {
    pub groups: Vec<RemoteGroup>,
    pub symbols: Vec<QuerySymbol>,
    pub sources: Vec<RemoteSource>,
    pub warnings: Vec<ReadWarning>,
}
#[derive(serde::Serialize)]
pub(super) struct RemoteGroup {
    pub seed: SymbolFqdn,
    pub edges: Vec<EdgeRecord>,
    pub occurrences: Vec<EdgeOccurrence>,
}
#[derive(serde::Serialize, PartialEq)]
pub(super) struct RemoteSource {
    pub unit: SourceUnitId,
    pub text: Option<String>,
}

pub(super) async fn acquire(
    client: &GlobalClient,
    seeds: &[SymbolFqdn],
    step: AdjacencyStep,
    revision: &Revision,
    source: bool,
    agreement: &mut PublicationAgreement,
    remaining: &mut rift_cloud_client::edges::EdgeReadLimits,
) -> Result<RemotePage, RiftError> {
    let direction = step.direction;
    let kind = step.kind;
    let addresses = seeds
        .iter()
        .map(rift_analysis::PackageAnalyzer::owner_address)
        .collect::<Result<Vec<_>, _>>()?;
    let request: EdgesParams = serde_json::from_value(serde_json::json!({"fqdn":addresses,"revision":revision,"direction":direction,"include":{"providers":true},"max_results":10000})).map_err(|_|coverage_failure())?;
    let answer = client.edges_with_evidence(&request).await?;
    agreement
        .observe(&answer.evidence)
        .map_err(|_| coverage_failure())?;
    let wanted = wanted_addresses(&answer.value, addresses.into_iter().collect())?;
    let candidates = metadata(client, wanted, agreement, remaining).await?;
    let mut page = RemotePage {
        groups: Vec::new(),
        symbols: Vec::new(),
        sources: Vec::new(),
        warnings: Vec::new(),
    };
    for (seed, result) in seeds.iter().zip(answer.value.symbols) {
        let SymbolEdgesResult::Candidates {
            candidates: selected,
            ..
        } = result
        else {
            return Err(coverage_failure());
        };
        let mut group = RemoteGroup {
            seed: seed.clone(),
            edges: Vec::new(),
            occurrences: Vec::new(),
        };
        for edge in selected
            .into_iter()
            .flat_map(|candidate| candidate.edges)
            .filter(|edge| edge.kinds.contains(&kind))
        {
            append(
                &mut group,
                seed,
                &edge,
                direction,
                &candidates,
                &answer.evidence,
            )?;
        }
        page.groups.push(group);
    }
    enrich(client, candidates, source, agreement, remaining, &mut page).await?;
    Ok(page)
}

fn wanted_addresses(
    result: &rift_protocol::mcp_edges::EdgesResult,
    mut wanted: BTreeSet<rift_protocol::identity::SymbolAddress>,
) -> Result<BTreeSet<rift_protocol::identity::SymbolAddress>, RiftError> {
    for result in &result.symbols {
        let SymbolEdgesResult::Candidates {
            candidates,
            pagination,
            ..
        } = result
        else {
            return Err(coverage_failure());
        };
        if pagination.total != candidates.len() as u64 {
            return Err(coverage_failure());
        }
        for edge in candidates.iter().flat_map(|candidate| &candidate.edges) {
            wanted.insert(edge.to.clone());
            wanted.extend(edge.from_symbol.clone());
        }
    }
    Ok(wanted)
}

async fn metadata(
    client: &GlobalClient,
    wanted: BTreeSet<rift_protocol::identity::SymbolAddress>,
    agreement: &mut PublicationAgreement,
    remaining: &mut rift_cloud_client::edges::EdgeReadLimits,
) -> Result<BTreeMap<rift_protocol::identity::SymbolAddress, Vec<SymbolCandidate>>, RiftError> {
    let mut candidates = BTreeMap::new();
    let mut metadata_bytes = 0_u64;
    for addresses in wanted
        .into_iter()
        .collect::<Vec<_>>()
        .chunks(rift_protocol::symbol_read::SYMBOL_FQDNS_MAX)
    {
        let params = SymbolsParams {
            fqdn: SymbolAddresses::new(addresses.to_vec()).map_err(|_| coverage_failure())?,
            revision: None,
            source: None,
            binding: None,
            include: BTreeSet::new(),
            page: 1,
            max_results: 10000,
        };
        claim(remaining)?;
        let metadata = client.symbols_with_evidence(&params).await?;
        let maximum = remaining
            .bytes_max
            .checked_sub(metadata_bytes)
            .ok_or_else(coverage_failure)?;
        let encoded = crate::proxy::encode_bounded(
            &metadata.value,
            usize::try_from(maximum).map_err(|_| coverage_failure())?,
        )
        .map_err(|_| coverage_failure())?;
        metadata_bytes = metadata_bytes
            .checked_add(encoded.len() as u64)
            .ok_or_else(coverage_failure)?;
        agreement
            .observe(&metadata.evidence)
            .map_err(|_| coverage_failure())?;
        for result in metadata.value.symbols {
            let SymbolCandidatesResult::Candidates {
                fqdn,
                candidates: found,
                pagination,
            } = result
            else {
                return Err(coverage_failure());
            };
            if pagination.total != found.len() as u64 {
                return Err(coverage_failure());
            }
            candidates.insert(fqdn, found);
        }
    }
    Ok(candidates)
}

fn append(
    group: &mut RemoteGroup,
    seed: &SymbolFqdn,
    edge: &CandidateEdge,
    direction: TraversalDirection,
    candidates: &BTreeMap<rift_protocol::identity::SymbolAddress, Vec<SymbolCandidate>>,
    evidence: &PublicationEvidence,
) -> Result<(), RiftError> {
    let from = match direction {
        TraversalDirection::Out => seed.clone(),
        TraversalDirection::In => {
            let address = edge.from_symbol.as_ref().ok_or_else(coverage_failure)?;
            SymbolFqdn::new(owner(&edge.from)?, &address.language(), &address.path())?
        }
    };
    for entry in &edge.entries {
        let to = if let Some(uri) = &entry.target_source {
            SymbolFqdn::new(owner(uri)?, &edge.to.language(), &edge.to.path())?
        } else {
            let selected = candidates.get(&edge.to).ok_or_else(coverage_failure)?;
            let [candidate] = selected.as_slice() else {
                return Err(coverage_failure());
            };
            candidate_symbol(candidate, None)?
                .fqdn
                .ok_or_else(coverage_failure)?
        };
        let at = entry.source.as_ref().unwrap_or(&edge.from);
        let range = entry
            .range
            .clone()
            .or_else(|| {
                entry
                    .source
                    .as_ref()
                    .and_then(|source| source.range().cloned())
            })
            .ok_or_else(coverage_failure)?;
        let occurrence = SourceUnitSpan {
            unit: unit(at)?,
            range,
        };
        let target_revision = entry.target_source.as_ref().map(revision).transpose()?;
        let record = Edge {
            from: from.clone(),
            to,
            kind: edge.kind.clone(),
            kinds: edge.kinds.clone(),
            providers: edge.providers.clone(),
            derivation: entry.derivation,
            confidence: entry.confidence,
            occurrence: Some(occurrence),
            target_source: entry.target_source.as_ref().map(span).transpose()?,
            target_revision,
            extensions: rift_protocol::read::Extensions::default(),
            producer: entry.producer.clone(),
        };
        let id = EdgeRecordId::derive(
            EdgeRecordIdentity::edge(&record),
            evidence.analyzer_revision(),
            evidence.corpus_revision(),
        );
        for kind in &record.kinds {
            let usage = QueryOccurrence {
                target: record.to.clone(),
                enclosing: Some(record.from.clone()),
                source: record.occurrence.clone().ok_or_else(coverage_failure)?,
                target_source: record.target_source.clone(),
                target_revision: record.target_revision.clone(),
                kind: *kind,
            };
            let usage_id = EdgeRecordId::derive(
                EdgeRecordIdentity::usage(&usage),
                evidence.analyzer_revision(),
                evidence.corpus_revision(),
            );
            group.occurrences.push(EdgeOccurrence {
                id: usage_id,
                edge: Some(id.clone()),
                occurrence: usage,
            });
        }
        group.edges.push(EdgeRecord { id, edge: record });
    }
    Ok(())
}

async fn enrich(
    client: &GlobalClient,
    candidates: BTreeMap<rift_protocol::identity::SymbolAddress, Vec<SymbolCandidate>>,
    source: bool,
    agreement: &mut PublicationAgreement,
    remaining: &mut rift_cloud_client::edges::EdgeReadLimits,
    page: &mut RemotePage,
) -> Result<(), RiftError> {
    let mut files = BTreeMap::new();
    let mut source_bytes = 0_u64;
    for candidate in candidates.into_values().flatten() {
        let registry = candidate
            .sources
            .first()
            .and_then(|source| source.uri.selector("registry"))
            .map(Registry::parse)
            .transpose()?;
        let symbol = candidate_symbol(&candidate, registry)?;
        let mut declarations = Vec::new();
        if source {
            for selected in candidate.sources {
                let uri = selected.uri.without_range();
                let physical = unit(&uri)?;
                if let std::collections::btree_map::Entry::Vacant(slot) =
                    files.entry(physical.clone())
                {
                    claim(remaining)?;
                    let read = client
                        .read_source_with_evidence(
                            &rift_protocol::source_bytes::ReadSourceParams::bytes(uri),
                        )
                        .await?;
                    agreement
                        .observe(&read.evidence)
                        .map_err(|_| coverage_failure())?;
                    let rift_protocol::source_bytes::ReadSourceResult::Read(read) = read.value
                    else {
                        return Err(coverage_failure());
                    };
                    let [rift_protocol::source_bytes::SourceContent::Text { text, .. }] =
                        read.contents.as_slice()
                    else {
                        return Err(coverage_failure());
                    };
                    source_bytes = source_bytes
                        .checked_add(text.len() as u64)
                        .filter(|bytes| *bytes <= remaining.bytes_max)
                        .ok_or_else(coverage_failure)?;
                    slot.insert(text.clone());
                }
                let text = files.get(&physical).ok_or_else(coverage_failure)?;
                let range = selected.uri.range().cloned().ok_or_else(coverage_failure)?;
                let before = text
                    .get(..usize::try_from(range.start).map_err(|_| coverage_failure())?)
                    .ok_or_else(coverage_failure)?;
                declarations.push(SymbolContribution {
                    origin: selected.origin,
                    path: None,
                    unit: Some(physical),
                    range,
                    line: 1 + before.bytes().filter(|byte| *byte == b'\n').count() as u64,
                    signature_indices: Vec::new(),
                    type_indices: Vec::new(),
                    documentation_indices: Vec::new(),
                });
            }
        }
        page.symbols.push(QuerySymbol {
            symbol,
            declarations,
        });
    }
    page.sources = files
        .into_iter()
        .map(|(unit, text)| RemoteSource {
            unit,
            text: Some(text),
        })
        .collect();
    Ok(())
}

fn owner(source: &SourceAddress) -> Result<SymbolNamespace, RiftError> {
    match source.namespace() {
        SourceNamespace::Stdlib => Ok(SymbolNamespace::Runtime {
            runtime: source
                .selector("runtime")
                .ok_or_else(coverage_failure)?
                .into(),
        }),
        SourceNamespace::Cargo
        | SourceNamespace::Npm
        | SourceNamespace::Pypi
        | SourceNamespace::Maven => SymbolNamespace::registry_package(
            source.namespace().as_str(),
            source.selector("registry").ok_or_else(coverage_failure)?,
            source.selector("package").ok_or_else(coverage_failure)?,
        ),
        _ => Err(coverage_failure()),
    }
}
fn unit(source: &SourceAddress) -> Result<SourceUnitId, RiftError> {
    let SourceTarget::Path(path) = source.target() else {
        return Err(coverage_failure());
    };
    Ok(SourceUnitId(
        rift_protocol::identity::released_source_identity(&owner(source)?, path)?,
    ))
}
fn span(source: &SourceAddress) -> Result<SourceUnitSpan, RiftError> {
    Ok(SourceUnitSpan {
        unit: unit(source)?,
        range: source.range().cloned().ok_or_else(coverage_failure)?,
    })
}
fn revision(source: &SourceAddress) -> Result<Revision, RiftError> {
    Revision::release(
        &owner(source)?,
        source.selector("revision").ok_or_else(coverage_failure)?,
    )
}

fn claim(remaining: &mut rift_cloud_client::edges::EdgeReadLimits) -> Result<(), RiftError> {
    remaining.requests_max = remaining
        .requests_max
        .checked_sub(1)
        .ok_or_else(coverage_failure)?;
    Ok(())
}
