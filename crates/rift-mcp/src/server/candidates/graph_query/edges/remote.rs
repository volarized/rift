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
) -> Result<RemotePage, RiftError> {
    let direction = step.direction;
    let kind = step.kind;
    let addresses = seeds
        .iter()
        .map(rift_analysis::PackageAnalyzer::owner_address)
        .collect::<Result<Vec<_>, _>>()?;
    let max_results = client.capabilities().await?.bounds.page_limit_max;
    let request: EdgesParams = serde_json::from_value(serde_json::json!({"fqdn":addresses,"revision":revision,"direction":direction,"include":{"providers":true},"max_results":max_results})).map_err(|_|coverage_failure())?;
    let mut answer = client.edges_with_evidence(&request).await?;
    agreement
        .observe(&answer.evidence)
        .map_err(|_| coverage_failure())?;
    for result in &mut answer.value.symbols {
        let SymbolEdgesResult::Candidates {
            fqdn,
            candidates,
            pagination,
            next_cursor,
        } = result
        else {
            return Err(coverage_failure());
        };
        let mut selected = request.clone();
        selected.fqdn = SymbolAddresses::new(vec![fqdn.clone()]).map_err(|_| coverage_failure())?;
        loop {
            if let Some(cursor) = next_cursor.take() {
                selected.edge_cursor = Some(cursor);
            } else if selected.page < pagination.pages {
                selected.page += 1;
                selected.edge_cursor = None;
            } else {
                break;
            }
            let more = client.edges_with_evidence(&selected).await?;
            agreement
                .observe(&more.evidence)
                .map_err(|_| coverage_failure())?;
            let Some(SymbolEdgesResult::Candidates {
                candidates: found,
                next_cursor: cursor,
                ..
            }) = more.value.symbols.into_iter().next()
            else {
                return Err(coverage_failure());
            };
            candidates.extend(found);
            *next_cursor = cursor;
        }
    }
    let wanted = wanted_addresses(&answer.value, addresses.into_iter().collect())?;
    let candidates = metadata(client, wanted, agreement).await?;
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
    enrich(client, candidates, source, agreement, &mut page).await?;
    Ok(page)
}

fn wanted_addresses(
    result: &rift_protocol::mcp_edges::EdgesResult,
    mut wanted: BTreeSet<rift_protocol::identity::SymbolAddress>,
) -> Result<BTreeSet<rift_protocol::identity::SymbolAddress>, RiftError> {
    for result in &result.symbols {
        let SymbolEdgesResult::Candidates { candidates, .. } = result else {
            return Err(coverage_failure());
        };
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
) -> Result<BTreeMap<rift_protocol::identity::SymbolAddress, Vec<SymbolCandidate>>, RiftError> {
    let mut candidates = BTreeMap::new();
    for address in wanted {
        let params = SymbolsParams {
            fqdn: SymbolAddresses::new(vec![address]).map_err(|_| coverage_failure())?,
            revision: None,
            source: None,
            binding: None,
            include: BTreeSet::new(),
            page: 1,
            max_results: u64::try_from(client.capabilities().await?.bounds.page_limit_max)
                .map_err(|_| coverage_failure())?,
        };
        let metadata = super::candidate_pages(client, &params, agreement).await?;
        for result in metadata.symbols {
            let SymbolCandidatesResult::Candidates {
                fqdn,
                candidates: found,
                ..
            } = result
            else {
                return Err(coverage_failure());
            };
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
    page: &mut RemotePage,
) -> Result<(), RiftError> {
    let mut files = BTreeMap::new();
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

#[cfg(test)]
mod tests {
    use super::super::super::tests::{
        graph_adjacency_capability, graph_capabilities, graph_edges, graph_metadata, json_response,
    };
    use super::*;
    use serde_json::{Value, json};
    use std::sync::Arc;

    #[tokio::test]
    async fn acquisition_reads_every_edge_cursor_and_source_page_at_one_publication()
    -> Result<(), Box<dyn std::error::Error>> {
        let seen = Arc::new(tokio::sync::Mutex::new(Vec::<Value>::new()));
        let captured = Arc::clone(&seen);
        let source_pages = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let source_pages_seen = Arc::clone(&source_pages);
        let app = axum::Router::new()
            .route(
                "/v1/stats",
                axum::routing::get(|| async {
                    let mut stats = graph_capabilities(
                        &["cargo"],
                        &[graph_adjacency_capability("out", &["calls"])],
                    );
                    stats["capabilities"]["bounds"]["page_limit_max"] = json!(1);
                    stats["capabilities"]["bounds"]["page_limit_default"] = json!(1);
                    json_response(&stats)
                }),
            )
            .route(
                "/v1/edges",
                axum::routing::post(move |bytes: axum::body::Bytes| {
                    let captured = Arc::clone(&captured);
                    async move {
                        let request: Value = serde_json::from_slice(&bytes).expect("edge request");
                        let page = request["page"].as_u64().unwrap_or(1);
                        let cursor = request["edge_cursor"]
                            .as_str()
                            .map_or(0, |cursor| cursor.parse::<u64>().expect("cursor"));
                        let mut answer = graph_edges(&request, false);
                        answer["symbols"][0]["pagination"] =
                            json!({"page":page,"pages":2,"max_results":1,"total":2});
                        let start = 10 + if page == 1 { cursor } else { 65 };
                        answer["symbols"][0]["candidates"][0]["edges"][0]["entries"][0]["range"] =
                            json!({"start":start,"end":start+1});
                        if page == 1 && cursor < 64 {
                            answer["symbols"][0]["next_cursor"] = json!((cursor + 1).to_string());
                        }
                        captured.lock().await.push(request);
                        json_response(&answer)
                    }
                }),
            )
            .route(
                "/v1/symbols",
                axum::routing::post(move |bytes: axum::body::Bytes| {
                    let source_pages_seen = Arc::clone(&source_pages_seen);
                    async move {
                        source_pages_seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let request: Value =
                            serde_json::from_slice(&bytes).expect("metadata request");
                        let page = request["page"].as_u64().unwrap_or(1);
                        let mut answer = graph_metadata(&request);
                        answer["symbols"][0]["pagination"] =
                            json!({"page":page,"pages":2,"max_results":1,"total":2});
                        if page == 2 {
                            let uri = answer["symbols"][0]["candidates"][0]["sources"][0]["uri"]
                                .as_str()
                                .expect("source")
                                .replace("path=src/", "path=other/");
                            answer["symbols"][0]["candidates"][0]["sources"][0]["uri"] = json!(uri);
                        }
                        json_response(&answer)
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = listener.local_addr()?;
        let service = tokio::spawn(async move {
            axum::serve(listener, axum::Router::new().nest("/api", app)).await
        });
        let client = GlobalClient::new(rift_cloud_client::Config {
            endpoint: format!("http://{endpoint}/api"),
            ..Default::default()
        })?;
        let root = SymbolFqdn::parse("rift://symbol/cargo/demo/~/rust/demo#root")?;
        let mut agreement = PublicationAgreement::default();
        let page = acquire(
            &client,
            &[root],
            AdjacencyStep {
                direction: TraversalDirection::Out,
                kind: rift_protocol::read::EdgeKind::Calls,
            },
            &Revision::parse("rift://revision/cargo/demo@1.0.0")?,
            false,
            &mut agreement,
        )
        .await?;
        assert_eq!(page.groups[0].edges.len(), 66);
        assert_eq!(page.groups[0].occurrences.len(), 66);
        assert_eq!(page.symbols.len(), 2);
        assert_eq!(source_pages.load(std::sync::atomic::Ordering::SeqCst), 4);
        let seen = seen.lock().await;
        assert_eq!(seen.len(), 66);
        assert_eq!(
            seen.last().and_then(|request| request["page"].as_u64()),
            Some(2)
        );
        service.abort();
        Ok(())
    }
}
