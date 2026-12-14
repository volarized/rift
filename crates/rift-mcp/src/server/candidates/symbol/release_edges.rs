//! Candidate edges at the release selected by a package or runtime source.

use std::collections::BTreeMap;

use rift_error::{RiftError, errors};
use rift_protocol::{
    context::LocalContext,
    edge_read::{EdgeInclude, EdgeSearchPage, EdgeSearchRequest, EdgeSearchResult, EdgeSelection},
    identity::{
        Registry, ReleaseOrigin, SourceAddress, SymbolAddressNamespace, SymbolFqdn, SymbolNamespace,
    },
    mcp_edges::{EdgesParams, EdgesResult, SymbolEdgesResult},
    occurrence::{OccurrenceCandidate, OccurrenceOwner, OccurrenceTarget, StoredOccurrence},
    read::{Edge, PackageIdentity, Pagination, RuntimeIdentity, TraversalDirection},
    revision::{Revision, RevisionPoint},
    source_bytes::selected_source_address,
    symbol_read::{ExactSymbolResult, SymbolBinding, SymbolFqdns, SymbolUnavailableReason},
};
use rift_server::CandidateEdgeProjection;

use super::{Json, RiftMcp, read_failure, release, release_symbol_pages};
use crate::output::ToolFailure;

impl RiftMcp {
    pub(super) async fn release_edges(
        &self,
        owner: &SymbolAddressNamespace,
        params: EdgesParams,
    ) -> Result<Json<EdgesResult>, ToolFailure> {
        let deadline = self.request_deadline().await;
        match tokio::time::timeout_at(
            deadline.at(),
            self.release_edges_at(owner, params, deadline),
        )
        .await
        {
            Ok(result) if !deadline.is_spent() => result,
            _ => Err(read_failure(self.readiness_failure(deadline).await)),
        }
    }

    async fn release_edges_at(
        &self,
        owner: &SymbolAddressNamespace,
        params: EdgesParams,
        deadline: crate::server::RequestDeadline,
    ) -> Result<Json<EdgesResult>, ToolFailure> {
        let super::ReleaseRead {
            client,
            exact,
            answer,
            revision,
            resolved,
        } = self
            .release_read(
                owner,
                params.source.as_ref(),
                params.fqdn.as_slice(),
                params.revision.as_ref(),
                deadline,
            )
            .await?;
        let registry = answer
            .value
            .symbols
            .iter()
            .find_map(|answer| match answer {
                ExactSymbolResult::Found { symbol, .. } => symbol.registry.clone(),
                _ => None,
            })
            .or_else(|| exact.registry.clone());
        let context = resolved
            .published
            .reads
            .local_context()
            .map_err(read_failure)?;
        let mut read = ReleasedEdges {
            selected: BTreeMap::new(),
            projections: BTreeMap::new(),
            revision: revision.clone(),
            registry,
            context,
            evidence: answer.evidence.clone(),
        };
        let unavailable = read
            .select(&client, deadline, &params, &exact, answer.value.symbols)
            .await?;
        read.answer(&client, &params, owner, &exact.fqdn, unavailable)
            .await
            .map(Json)
            .map_err(read_failure)
    }
}

struct ReleasedEdges {
    selected: BTreeMap<SymbolFqdn, Vec<SourceAddress>>,
    projections: BTreeMap<SymbolFqdn, CandidateEdgeProjection>,
    revision: Revision,
    registry: Option<Registry>,
    context: LocalContext,
    evidence: rift_protocol::context::PublicationEvidence,
}

impl ReleasedEdges {
    async fn select(
        &mut self,
        client: &rift_cloud_client::GlobalClient,
        deadline: crate::server::RequestDeadline,
        params: &EdgesParams,
        exact: &rift_protocol::symbol_read::ExactSymbolsParams,
        answers: Vec<ExactSymbolResult>,
    ) -> Result<BTreeMap<SymbolFqdn, SymbolUnavailableReason>, ToolFailure> {
        let mut unavailable = BTreeMap::new();
        for ((address, identity), first) in params.fqdn.iter().zip(exact.fqdn.iter()).zip(answers) {
            let pages = release_symbol_pages(client, deadline, exact, identity, first).await?;
            match release::contributions(&params.candidate(address), pages).map_err(read_failure)? {
                Ok(candidates) => {
                    self.selected.insert(
                        identity.clone(),
                        candidates
                            .into_iter()
                            .flat_map(|candidate| {
                                candidate.sources.into_iter().map(|source| source.uri)
                            })
                            .collect::<Vec<_>>(),
                    );
                }
                Err(reason) => {
                    unavailable.insert(identity.clone(), reason);
                }
            }
        }
        Ok(unavailable)
    }

    async fn answer(
        &mut self,
        client: &rift_cloud_client::GlobalClient,
        params: &EdgesParams,
        owner: &SymbolAddressNamespace,
        identities: &SymbolFqdns,
        mut unavailable: BTreeMap<SymbolFqdn, SymbolUnavailableReason>,
    ) -> Result<EdgesResult, RiftError> {
        let ids = identities
            .iter()
            .filter(|id| {
                self.selected
                    .get(*id)
                    .is_some_and(|sources| !sources.is_empty())
            })
            .cloned()
            .collect::<Vec<_>>();
        if !ids.is_empty() {
            let evidence = self.evidence.clone();
            let result = self.acquire(client, params, owner, ids, &evidence).await;
            if let Err(error) = result {
                rift_tracing::warn!(component = "server", operation = "read.edges", error = %error, "released candidate edge read failed");
                if error.slug() == errors::server::read_unavailable::SLUG
                    || error.slug() == errors::search::query_deadline_exceeded::SLUG
                {
                    return Err(error);
                }
                for id in identities {
                    if self
                        .selected
                        .get(id)
                        .is_some_and(|sources| !sources.is_empty())
                    {
                        unavailable.insert(id.clone(), SymbolUnavailableReason::ReadFailed);
                    }
                }
            }
        }
        let symbols = params
            .fqdn
            .iter()
            .zip(identities.iter())
            .map(|(address, id)| {
                let request = params.candidate(address);
                if let Some(reason) = unavailable.get(id) {
                    return Ok(SymbolEdgesResult::unavailable(&request, *reason));
                }
                self.finish(&request, id, params)
            })
            .collect::<Result<Vec<_>, RiftError>>()?;
        Ok(EdgesResult {
            revision: self.revision.clone(),
            symbols,
            warnings: Vec::new(),
        })
    }

    async fn acquire(
        &mut self,
        client: &rift_cloud_client::GlobalClient,
        params: &EdgesParams,
        owner: &SymbolAddressNamespace,
        ids: Vec<SymbolFqdn>,
        evidence: &rift_protocol::context::PublicationEvidence,
    ) -> Result<(), RiftError> {
        let capabilities = client.capabilities().await?;
        let (packages, runtimes) = domain(owner, &self.revision, self.registry.as_ref())?;
        for direction in params.directions() {
            let size = usize::try_from(client.edge_bounds(&capabilities, direction, &[])?.max_ids)
                .unwrap_or(usize::MAX);
            for batch in ids.chunks(size) {
                let request = EdgeSearchRequest {
                    edges: EdgeSelection {
                        fqdn: SymbolFqdns::new(batch.to_vec()).map_err(|_| invalid())?,
                        direction,
                        kinds: Vec::new(),
                    },
                    packages: packages.clone(),
                    runtimes: runtimes.clone(),
                    include: EdgeInclude {
                        providers: true,
                        source: false,
                    },
                    view: None,
                };
                let result = client
                    .edge_pages(
                        &request,
                        rift_cloud_client::edges::EdgeReadLimits { requests_max: 1 },
                    )
                    .await?;
                let EdgeSearchResult::Page(page) = result else {
                    return Err(invalid());
                };
                let actual = rift_protocol::context::PublicationEvidence::new(
                    &page.analyzer_revision,
                    &page.corpus_revision,
                )
                .map_err(|_| invalid())?;
                evidence.accept(&actual).map_err(|_| invalid())?;
                self.project(page, direction, params.include.unwrap_or_default())?;
            }
        }
        Ok(())
    }

    fn project(
        &mut self,
        page: EdgeSearchPage,
        direction: TraversalDirection,
        include: rift_protocol::mcp_edges::EdgesInclude,
    ) -> Result<(), RiftError> {
        let mut sources = self.selected.clone();
        for symbol in &page.symbols {
            let id = symbol.symbol.fqdn.as_ref().ok_or_else(invalid)?;
            let declarations = sources.entry(id.clone()).or_default();
            for declaration in &symbol.declarations {
                if let Some(span) = declaration.span() {
                    declarations.push(selected_source_address(
                        &span,
                        &self.revision,
                        self.registry.clone().map(ReleaseOrigin::from).as_ref(),
                    )?);
                }
            }
        }
        for group in page.groups {
            let selected = self.selected.get(&group.seed).ok_or_else(invalid)?.clone();
            let mut records = Vec::new();
            for record in &group.edges {
                records.extend(occurrences(
                    &record.edge,
                    record.id.as_str(),
                    &sources,
                    &self.revision,
                    self.registry.as_ref(),
                )?);
            }
            for original in &group.occurrences {
                let Some(linked) = original
                    .edge
                    .as_ref()
                    .and_then(|id| group.edges.iter().find(|edge| &edge.id == id))
                else {
                    return Err(invalid());
                };
                let mut edge = linked.edge.clone();
                edge.from = original.occurrence.enclosing.clone().ok_or_else(invalid)?;
                edge.to = original.occurrence.target.clone();
                edge.occurrence = Some(original.occurrence.source.clone());
                edge.target_source
                    .clone_from(&original.occurrence.target_source);
                edge.target_revision
                    .clone_from(&original.occurrence.target_revision);
                records.extend(occurrences(
                    &edge,
                    original.id.as_str(),
                    &sources,
                    &self.revision,
                    self.registry.as_ref(),
                )?);
            }
            let identity = identity(&group.seed)?;
            self.projections
                .entry(group.seed)
                .or_insert_with(|| CandidateEdgeProjection::new(selected))
                .add_records(&identity, records, &self.context, direction, include)
                .map_err(|_| invalid())?;
        }
        Ok(())
    }

    fn finish(
        &mut self,
        request: &rift_protocol::symbol_read::SymbolCandidatesParams,
        id: &SymbolFqdn,
        params: &EdgesParams,
    ) -> Result<SymbolEdgesResult, RiftError> {
        let present = self
            .selected
            .get(id)
            .is_some_and(|sources| !sources.is_empty());
        let pagination = Pagination::new(request.page, request.max_results, u64::from(present));
        let mut candidates = if present && request.page == 1 {
            vec![
                self.projections
                    .remove(id)
                    .unwrap_or_else(|| CandidateEdgeProjection::new(self.selected[id].clone()))
                    .finish(&SymbolBinding::default()),
            ]
        } else {
            Vec::new()
        };
        let mut selection = request.clone();
        selection.revision = Some(self.revision.clone());
        let next_cursor = rift_server::page_candidate_edges(
            &mut candidates,
            &selection,
            &params.directions(),
            params.edge_cursor.as_deref(),
            &self.evidence,
        )
        .map_err(|_| invalid())?;
        Ok(SymbolEdgesResult::Candidates {
            fqdn: request.fqdn.clone(),
            candidates,
            pagination,
            next_cursor,
        })
    }
}

fn identity(id: &SymbolFqdn) -> Result<OccurrenceCandidate, RiftError> {
    Ok(OccurrenceCandidate {
        owner: id.clone(),
        binding: SymbolBinding::default(),
        provider: "global".into(),
        member: rift_core::ProviderSymbolId::for_symbol(id.as_str())?
            .as_str()
            .into(),
    })
}

fn occurrences(
    edge: &Edge,
    key: &str,
    sources: &BTreeMap<SymbolFqdn, Vec<SourceAddress>>,
    revision: &Revision,
    registry: Option<&Registry>,
) -> Result<Vec<StoredOccurrence>, RiftError> {
    let span = edge.occurrence.as_ref().ok_or_else(invalid)?;
    let source = selected_source_address(
        span,
        revision,
        registry.cloned().map(ReleaseOrigin::from).as_ref(),
    )?;
    let owner = sources
        .get(&edge.from)
        .into_iter()
        .flatten()
        .filter(|owner| {
            owner.without_range() == source.without_range()
                && owner
                    .range()
                    .zip(source.range())
                    .is_some_and(|(owner, use_)| owner.start <= use_.start && owner.end >= use_.end)
        })
        .min_by_key(|owner| owner.range().map(|range| range.end - range.start))
        .ok_or_else(invalid)?;
    let target_source = edge
        .target_source
        .as_ref()
        .map(|span| {
            selected_source_address(
                span,
                edge.target_revision.as_ref().unwrap_or(revision),
                registry.cloned().map(ReleaseOrigin::from).as_ref(),
            )
        })
        .transpose()?;
    if edge.providers.is_empty() {
        return Err(invalid());
    }
    let owner_identity = identity(&edge.from)?;
    let target_identity = identity(&edge.to)?;
    edge.providers
        .iter()
        .map(|provider| {
            Ok(StoredOccurrence {
                source: source.clone(),
                key: key.to_owned(),
                owner: Some(OccurrenceOwner {
                    candidate: owner_identity.clone(),
                    symbol: rift_analysis::PackageAnalyzer::owner_address(&edge.from)?,
                    provider: "global".into(),
                    member: owner_identity.member.clone(),
                    source: owner.clone(),
                }),
                target: OccurrenceTarget {
                    candidate: target_identity.clone(),
                    symbol: rift_analysis::PackageAnalyzer::owner_address(&edge.to)?,
                    source: target_source.clone(),
                    scope: None,
                },
                kind: edge.kind.clone(),
                kinds: edge.kinds.clone(),
                provider: *provider,
                provider_revision: 1,
                producer: edge.producer.clone(),
                derivation: edge.derivation,
                confidence: edge.confidence,
            })
        })
        .collect()
}

fn domain(
    owner: &SymbolAddressNamespace,
    revision: &Revision,
    registry: Option<&Registry>,
) -> Result<(Vec<PackageIdentity>, Vec<RuntimeIdentity>), RiftError> {
    let RevisionPoint::Release(_, version) = revision.point() else {
        return Err(invalid());
    };
    match owner {
        SymbolNamespace::Package { manager, name, .. } => Ok((
            vec![PackageIdentity {
                manager: manager.clone(),
                registry: registry.map_or_else(
                    || {
                        SymbolNamespace::default_registry(manager)
                            .unwrap_or_default()
                            .into()
                    },
                    |registry| registry.as_str().into(),
                ),
                name: name.clone(),
                version: version.into(),
            }],
            Vec::new(),
        )),
        SymbolNamespace::Runtime { runtime } => Ok((
            Vec::new(),
            vec![RuntimeIdentity {
                runtime: runtime.clone(),
                version: version.into(),
            }],
        )),
        _ => Err(invalid()),
    }
}

fn invalid() -> RiftError {
    errors::client::response_invalid()
        .operation("edges")
        .field("occurrences")
        .violation("the selected release did not establish complete candidate edge evidence")
        .error()
}
