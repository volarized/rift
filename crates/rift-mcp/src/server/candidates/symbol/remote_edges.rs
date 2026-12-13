//! Released candidate edges acquired under one importer context and request deadline.

use std::collections::{BTreeMap, BTreeSet};

use rift_cloud_client::{GlobalClient, edges::EdgeReadLimits};
use rift_error::{RiftError, errors};
use rift_protocol::{
    context::PublicationAgreement,
    edge_read::{EdgeInclude, EdgeSearchPage, EdgeSearchRequest, EdgeSearchResult, EdgeSelection},
    identity::{
        Registry, ReleaseOrigin, SourceAddress, SourceNamespace, SymbolFqdn, SymbolNamespace,
    },
    mcp_edges::{
        CandidateEdge, CandidateEdges, EdgeEntry, EdgesParams, EdgesResult, SymbolEdgesResult,
    },
    mcp_symbol::{SymbolsParams, SymbolsResult},
    read::{Edge, PackageIdentity, RuntimeIdentity, TraversalDirection},
    revision::Revision,
    symbol_read::{SymbolCandidate, SymbolCandidatesResult, SymbolFqdns, SymbolUnavailableReason},
};

use super::{RiftMcp, read_failure, within_deadline};
use crate::server::{RequestDeadline, ResolvedWorkspace, ToolFailure};

type Member = (usize, usize, SymbolFqdn);

struct ReleaseGroup {
    revision: Revision,
    package: Option<PackageIdentity>,
    runtime: Option<RuntimeIdentity>,
    members: Vec<Member>,
}

pub(super) async fn read(
    server: &RiftMcp,
    resolved: &ResolvedWorkspace,
    mut params: EdgesParams,
    deadline: RequestDeadline,
) -> Result<EdgesResult, ToolFailure> {
    pin_request(resolved, &mut params).map_err(read_failure)?;
    let configuration = resolved.published.configuration.global_configuration();
    let client = server
        .global
        .client(&configuration)
        .await
        .map_err(read_failure)?
        .with_read_context(
            crate::global::importer_context(resolved.published.reads.dependency_context())
                .map_err(read_failure)?,
        )
        .map_err(read_failure)?;
    let request = SymbolsParams {
        fqdn: params.fqdn.clone(),
        revision: params.revision.clone(),
        source: params.source.clone(),
        binding: params.binding.clone(),
        include: BTreeSet::new(),
        page: params.page,
        max_results: params.max_results,
    };
    let selected =
        match within_deadline(deadline, "edges", client.symbols_with_evidence(&request)).await {
            Ok(selected) => selected,
            Err(error) => {
                return match params
                    .revision
                    .as_ref()
                    .filter(|_| params.fqdn.as_slice().len() > 1)
                {
                    Some(revision) => Ok(unavailable_selection(
                        &params,
                        revision.clone(),
                        SymbolUnavailableReason::ReadFailed,
                    )),
                    None => Err(error),
                };
            }
        };
    let mut agreement = PublicationAgreement::default();
    agreement
        .observe(&selected.evidence)
        .map_err(|_| read_failure(invalid()))?;
    let mut selection = SelectedEdges::new(selected.value).map_err(read_failure)?;
    let capabilities = within_deadline(deadline, "edges", client.capabilities()).await?;
    let mut remaining = EdgeReadLimits {
        requests_max: 64,
        records_max: 10_000,
        bytes_max: 16 * 1024 * 1024,
    };
    for group in std::mem::take(&mut selection.groups).into_values() {
        let pages = acquire(
            &client,
            &params,
            &group,
            &capabilities,
            &mut remaining,
            &mut agreement,
            deadline,
        )
        .await;
        selection.apply(&group, pages, &params);
    }
    selection.finish(&params).map_err(read_failure)
}

fn unavailable_selection(
    params: &EdgesParams,
    revision: Revision,
    reason: SymbolUnavailableReason,
) -> EdgesResult {
    EdgesResult {
        revision,
        symbols: params
            .fqdn
            .iter()
            .map(|fqdn| SymbolEdgesResult::unavailable(&params.candidate(fqdn), reason))
            .collect(),
        warnings: Vec::new(),
    }
}

struct SelectedEdges {
    revision: Revision,
    symbols: Vec<SymbolEdgesResult>,
    groups: BTreeMap<(String, String), ReleaseGroup>,
}

impl SelectedEdges {
    fn new(value: SymbolsResult) -> Result<Self, RiftError> {
        let mut groups = BTreeMap::<(String, String), ReleaseGroup>::new();
        let mut symbols = Vec::with_capacity(value.symbols.len());
        for (index, entry) in value.symbols.into_iter().enumerate() {
            match entry {
                SymbolCandidatesResult::Unavailable { fqdn, reason } => {
                    symbols.push(SymbolEdgesResult::Unavailable { fqdn, reason });
                }
                SymbolCandidatesResult::Candidates {
                    fqdn,
                    candidates,
                    pagination,
                } => {
                    let mut projected = Vec::with_capacity(candidates.len());
                    for (candidate_index, candidate) in candidates.iter().enumerate() {
                        let (key, mut group, id) = release_group(candidate)?;
                        group.members.push((index, candidate_index, id.clone()));
                        groups
                            .entry(key)
                            .and_modify(|held| held.members.push((index, candidate_index, id)))
                            .or_insert(group);
                        projected.push(CandidateEdges {
                            binding: candidate.binding.clone(),
                            sources: candidate
                                .sources
                                .iter()
                                .map(|source| source.uri.clone())
                                .collect(),
                            edges: Vec::new(),
                        });
                    }
                    symbols.push(SymbolEdgesResult::Candidates {
                        fqdn,
                        candidates: projected,
                        pagination,
                    });
                }
            }
        }
        Ok(Self {
            revision: value.revision,
            symbols,
            groups,
        })
    }

    fn apply(
        &mut self,
        group: &ReleaseGroup,
        result: Result<Vec<(TraversalDirection, EdgeSearchPage)>, SymbolUnavailableReason>,
        params: &EdgesParams,
    ) {
        match result {
            Ok(pages) => {
                for (index, candidate_index, id) in &group.members {
                    let SymbolEdgesResult::Candidates { candidates, .. } =
                        &mut self.symbols[*index]
                    else {
                        continue;
                    };
                    let candidate = &mut candidates[*candidate_index];
                    let edges = project(candidate, id, group, &pages, params);
                    if let Ok(edges) = edges {
                        candidate.edges = edges;
                    } else {
                        rift_tracing::warn!(
                            component = "global",
                            operation = "edges",
                            "the candidate occurrence selection has no established answer"
                        );
                        self.symbols[*index] = SymbolEdgesResult::unavailable(
                            &params.candidate(&params.fqdn.as_slice()[*index]),
                            SymbolUnavailableReason::NoResultsFound,
                        );
                    }
                }
            }
            Err(reason) => {
                rift_tracing::warn!(
                    component = "global",
                    operation = "edges",
                    "the released edge read has no established answer"
                );
                for (index, _, _) in &group.members {
                    self.symbols[*index] = SymbolEdgesResult::unavailable(
                        &params.candidate(&params.fqdn.as_slice()[*index]),
                        reason,
                    );
                }
            }
        }
    }

    fn finish(mut self, params: &EdgesParams) -> Result<EdgesResult, RiftError> {
        let result = EdgesResult {
            revision: self.revision.clone(),
            symbols: std::mem::take(&mut self.symbols),
            warnings: Vec::new(),
        };
        if !result.is_valid_for_request(params) {
            return Err(invalid());
        }
        if rift_protocol::message::encode_bounded(
            &result,
            crate::global::candidates::CANDIDATE_BYTES_MAX,
        )
        .is_ok()
        {
            return Ok(result);
        }
        Ok(EdgesResult {
            revision: self.revision,
            symbols: params
                .fqdn
                .iter()
                .map(|fqdn| {
                    SymbolEdgesResult::unavailable(
                        &params.candidate(fqdn),
                        SymbolUnavailableReason::ResultBound,
                    )
                })
                .collect(),
            warnings: Vec::new(),
        })
    }
}

fn pin_request(resolved: &ResolvedWorkspace, params: &mut EdgesParams) -> Result<(), RiftError> {
    let Some(source) = params.source.as_ref() else {
        return if params
            .revision
            .as_ref()
            .is_some_and(|revision| revision.release_version().is_some())
        {
            Ok(())
        } else {
            Err(invalid())
        };
    };
    let owner = source_owner(source)?;
    let explicit = source
        .selector("revision")
        .map(|version| Revision::release(&owner, version))
        .transpose()?;
    if explicit
        .as_ref()
        .zip(params.revision.as_ref())
        .is_some_and(|(source, selected)| source != selected)
    {
        return Err(invalid());
    }
    let registry = source
        .selector("registry")
        .map(Registry::parse)
        .transpose()?;
    params.revision = resolved
        .published
        .reads
        .dependency_context()
        .select_release_origin(
            &owner.address_namespace(),
            registry.as_ref(),
            params.revision.as_ref().or(explicit.as_ref()),
        )
        .map_err(|_| invalid())?
        .map(|(revision, _)| revision);
    Ok(())
}

fn source_owner(source: &SourceAddress) -> Result<SymbolNamespace, RiftError> {
    match source.namespace() {
        SourceNamespace::Stdlib => Ok(SymbolNamespace::Runtime {
            runtime: source.selector("runtime").ok_or_else(invalid)?.to_owned(),
        }),
        SourceNamespace::Cargo
        | SourceNamespace::Npm
        | SourceNamespace::Pypi
        | SourceNamespace::Maven => SymbolNamespace::registry_package(
            source.namespace().as_str(),
            source.selector("registry").ok_or_else(invalid)?,
            source.selector("package").ok_or_else(invalid)?,
        ),
        _ => Err(invalid()),
    }
}

fn release_group(
    candidate: &SymbolCandidate,
) -> Result<((String, String), ReleaseGroup, SymbolFqdn), RiftError> {
    let source = candidate.sources.first().ok_or_else(invalid)?;
    let package = source.origin.package.clone();
    let runtime = source.origin.runtime.clone();
    let (owner, revision) = match (&package, &runtime) {
        (Some(package), None) => (package.namespace()?, package.release()?),
        (None, Some(runtime)) => (runtime.namespace()?, runtime.release()?),
        _ => return Err(invalid()),
    };
    let id = SymbolFqdn::new(
        owner.clone(),
        &candidate.symbol.fqdn.language(),
        &candidate.symbol.fqdn.path(),
    )?;
    let key = (owner.namespace_iri()?, revision.to_string());
    Ok((
        key,
        ReleaseGroup {
            revision,
            package,
            runtime,
            members: Vec::new(),
        },
        id,
    ))
}

async fn acquire(
    client: &GlobalClient,
    params: &EdgesParams,
    group: &ReleaseGroup,
    capabilities: &rift_cloud_client::Capabilities,
    remaining: &mut EdgeReadLimits,
    agreement: &mut PublicationAgreement,
    deadline: RequestDeadline,
) -> Result<Vec<(TraversalDirection, EdgeSearchPage)>, SymbolUnavailableReason> {
    let features = GlobalClient::edge_features(capabilities)
        .map_err(|_| SymbolUnavailableReason::NoResultsFound)?;
    let mut pages = Vec::new();
    for direction in params.directions() {
        let feature = features
            .iter()
            .find(|feature| feature.direction == direction)
            .ok_or(SymbolUnavailableReason::NoResultsFound)?;
        let ids = group
            .members
            .iter()
            .map(|(_, _, id)| id.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let bounds = client
            .edge_bounds(capabilities, direction, &feature.kinds)
            .map_err(|_| SymbolUnavailableReason::NoResultsFound)?;
        let max =
            usize::try_from(bounds.max_ids).map_err(|_| SymbolUnavailableReason::ResultBound)?;
        for ids in ids.chunks(max) {
            let request = EdgeSearchRequest {
                edges: EdgeSelection {
                    fqdn: SymbolFqdns::new(ids.to_vec())
                        .map_err(|_| SymbolUnavailableReason::ResultBound)?,
                    direction,
                    kinds: feature.kinds.clone(),
                },
                packages: group.package.iter().cloned().collect(),
                runtimes: group.runtime.iter().cloned().collect(),
                include: EdgeInclude {
                    providers: params.include.unwrap_or_default().providers,
                    source: false,
                },
                view: None,
            };
            let page = acquire_batch(client, &request, remaining, agreement, deadline).await?;
            pages.push((direction, page));
        }
    }
    Ok(pages)
}

async fn acquire_batch(
    client: &GlobalClient,
    request: &EdgeSearchRequest,
    remaining: &mut EdgeReadLimits,
    agreement: &mut PublicationAgreement,
    deadline: RequestDeadline,
) -> Result<EdgeSearchPage, SymbolUnavailableReason> {
    let answer = tokio::time::timeout_at(deadline.at(), client.edge_pages(request, *remaining))
        .await
        .map_err(|_| SymbolUnavailableReason::ReadFailed)?
        .map_err(|_| SymbolUnavailableReason::ReadFailed)?;
    remaining.requests_max = remaining
        .requests_max
        .checked_sub(1)
        .ok_or(SymbolUnavailableReason::ResultBound)?;
    let EdgeSearchResult::Page(page) = answer else {
        return Err(SymbolUnavailableReason::NoResultsFound);
    };
    if page.groups.iter().any(|group| !group.complete) {
        return Err(SymbolUnavailableReason::NoResultsFound);
    }
    let evidence = rift_protocol::context::PublicationEvidence::new(
        &page.analyzer_revision,
        &page.corpus_revision,
    )
    .map_err(|_| SymbolUnavailableReason::ViewContext)?;
    agreement
        .observe(&evidence)
        .map_err(|_| SymbolUnavailableReason::ViewContext)?;
    let records = page
        .groups
        .iter()
        .map(|group| group.edges.len() + group.occurrences.len())
        .sum::<usize>();
    remaining.records_max = remaining
        .records_max
        .checked_sub(records as u64)
        .ok_or(SymbolUnavailableReason::ResultBound)?;
    let bytes = serde_json::to_vec(&page)
        .map_err(|_| SymbolUnavailableReason::ResultBound)?
        .len();
    remaining.bytes_max = remaining
        .bytes_max
        .checked_sub(bytes as u64)
        .ok_or(SymbolUnavailableReason::ResultBound)?;
    Ok(page)
}

fn project(
    candidate: &CandidateEdges,
    id: &SymbolFqdn,
    group: &ReleaseGroup,
    pages: &[(TraversalDirection, EdgeSearchPage)],
    params: &EdgesParams,
) -> Result<Vec<CandidateEdge>, RiftError> {
    if candidate
        .binding
        .as_ref()
        .is_some_and(|binding| !binding.is_empty())
    {
        return Err(invalid());
    }
    let mut grouped = BTreeMap::<_, CandidateEdge>::new();
    for (direction, page) in pages {
        let Some(selected) = page.groups.iter().find(|group| &group.seed == id) else {
            continue;
        };
        for record in &selected.edges {
            if !belongs_to_candidate(candidate, &record.edge, *direction, group)? {
                continue;
            }
            let edge = project_edge(candidate, &record.edge, page, *direction, group, params)?;
            let key = (
                edge.from.to_string(),
                edge.from_symbol.as_ref().map(ToString::to_string),
                edge.to.to_string(),
                edge.kind.0.clone(),
            );
            if let Some(held) = grouped.get_mut(&key) {
                held.entries.extend(edge.entries);
                held.providers.extend(edge.providers);
                held.kinds.extend(edge.kinds);
                held.kinds.sort();
                held.kinds.dedup();
            } else {
                grouped.insert(key, edge);
            }
        }
    }
    for edge in grouped.values_mut() {
        edge.entries
            .sort_by_key(|entry| entry.range.as_ref().map(|range| (range.start, range.end)));
    }
    Ok(grouped.into_values().collect())
}

fn belongs_to_candidate(
    candidate: &CandidateEdges,
    edge: &Edge,
    direction: TraversalDirection,
    group: &ReleaseGroup,
) -> Result<bool, RiftError> {
    if edge
        .target_revision
        .as_ref()
        .is_some_and(|revision| revision != &group.revision)
    {
        return Err(invalid());
    }
    let span = match direction {
        TraversalDirection::Out => edge.occurrence.as_ref(),
        TraversalDirection::In => edge.target_source.as_ref(),
    }
    .ok_or_else(invalid)?;
    let origin = group
        .package
        .as_ref()
        .map(|package| Registry::parse(&package.registry).map(ReleaseOrigin::from))
        .transpose()?;
    let at = rift_protocol::source_bytes::selected_source_address(
        span,
        &group.revision,
        origin.as_ref(),
    )?;
    Ok(candidate.sources.iter().any(|source| {
        source.without_range() == at.without_range()
            && match direction {
                TraversalDirection::Out => source.range().is_some_and(|range| {
                    range.start <= span.range.start && span.range.end <= range.end
                }),
                TraversalDirection::In => source.range() == Some(&span.range),
            }
    }))
}

fn project_edge(
    candidate: &CandidateEdges,
    edge: &Edge,
    page: &EdgeSearchPage,
    direction: TraversalDirection,
    group: &ReleaseGroup,
    params: &EdgesParams,
) -> Result<CandidateEdge, RiftError> {
    let origin = group
        .package
        .as_ref()
        .map(|package| Registry::parse(&package.registry).map(ReleaseOrigin::from))
        .transpose()?;
    let span = edge.occurrence.as_ref().ok_or_else(invalid)?;
    let at = rift_protocol::source_bytes::selected_source_address(
        span,
        &group.revision,
        origin.as_ref(),
    )?;
    let from = match direction {
        TraversalDirection::Out => candidate
            .sources
            .iter()
            .find(|source| {
                source.without_range() == at.without_range()
                    && source.range().is_some_and(|range| {
                        range.start <= span.range.start && span.range.end <= range.end
                    })
            })
            .cloned()
            .ok_or_else(invalid)?,
        TraversalDirection::In => incoming_source(page, edge, &group.revision, origin.as_ref())?,
    };
    let target_source = edge
        .target_source
        .as_ref()
        .map(|span| {
            rift_protocol::source_bytes::selected_source_address(
                span,
                edge.target_revision.as_ref().unwrap_or(&group.revision),
                origin.as_ref(),
            )
        })
        .transpose()?;
    Ok(CandidateEdge {
        from,
        from_symbol: (direction == TraversalDirection::In)
            .then(|| rift_analysis::PackageAnalyzer::owner_address(&edge.from))
            .transpose()?,
        from_binding: None,
        to: rift_analysis::PackageAnalyzer::owner_address(&edge.to)?,
        providers: if params.include.unwrap_or_default().providers {
            edge.providers.clone()
        } else {
            BTreeSet::new()
        },
        kind: edge.kind.clone(),
        kinds: edge.kinds.clone(),
        entries: vec![EdgeEntry {
            range: Some(span.range.clone()),
            source: None,
            derivation: edge.derivation,
            confidence: edge.confidence,
            target_source,
            target_binding: None,
            producer: edge.producer.clone(),
        }],
    })
}

fn incoming_source(
    page: &EdgeSearchPage,
    edge: &Edge,
    revision: &Revision,
    origin: Option<&ReleaseOrigin>,
) -> Result<SourceAddress, RiftError> {
    let occurrence = edge.occurrence.as_ref().ok_or_else(invalid)?;
    let symbol = page
        .symbols
        .iter()
        .find(|symbol| symbol.symbol.fqdn.as_ref() == Some(&edge.from))
        .ok_or_else(invalid)?;
    let mut sources = symbol
        .declarations
        .iter()
        .filter_map(rift_protocol::symbol_read::SymbolContribution::span)
        .filter(|span| {
            span.unit == occurrence.unit
                && span.range.start <= occurrence.range.start
                && occurrence.range.end <= span.range.end
        });
    let span = sources.next().ok_or_else(invalid)?;
    if sources.next().is_some() {
        return Err(invalid());
    }
    rift_protocol::source_bytes::selected_source_address(&span, revision, origin)
}

fn invalid() -> RiftError {
    errors::server::read_unavailable()
        .operation("edges")
        .detail("the released candidate or occurrence selection is unavailable")
        .error()
}
