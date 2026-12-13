//! Released candidate edges acquired under one importer context and request deadline.

use std::collections::{BTreeMap, BTreeSet};

use rift_cloud_client::{GlobalClient, edges::EdgeReadLimits};
use rift_error::{RiftError, errors};
use rift_protocol::{
    context::PublicationAgreement,
    identity::{Registry, SourceAddress, SourceNamespace, SymbolFqdn, SymbolNamespace},
    mcp_edges::{CandidateEdges, EdgesParams, EdgesResult, SymbolEdgesResult},
    mcp_symbol::{SymbolsParams, SymbolsResult},
    revision::Revision,
    symbol_read::{SymbolCandidate, SymbolCandidatesResult, SymbolUnavailableReason},
};

use super::{RiftMcp, read_failure, within_deadline};
use crate::server::{RequestDeadline, ResolvedWorkspace, ToolFailure};

type Member = (usize, usize, SymbolFqdn);

struct ReleaseGroup {
    revision: Revision,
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
        result: Result<Vec<SymbolEdgesResult>, SymbolUnavailableReason>,
        params: &EdgesParams,
    ) {
        match result {
            Ok(answers) => {
                for answer in answers {
                    if let Some((index, _, _)) = group
                        .members
                        .iter()
                        .find(|(index, _, _)| params.fqdn.as_slice()[*index] == *answer.fqdn())
                    {
                        self.symbols[*index] = answer;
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
) -> Result<Vec<SymbolEdgesResult>, SymbolUnavailableReason> {
    let features = GlobalClient::edge_features(capabilities)
        .map_err(|_| SymbolUnavailableReason::NoResultsFound)?;
    let mut ids_max = rift_protocol::symbol_read::SYMBOL_FQDNS_MAX;
    for direction in params.directions() {
        let feature = features
            .iter()
            .find(|feature| feature.direction == direction)
            .ok_or(SymbolUnavailableReason::NoResultsFound)?;
        let bounds = client
            .edge_bounds(capabilities, direction, &feature.kinds)
            .map_err(|_| SymbolUnavailableReason::NoResultsFound)?;
        ids_max = ids_max.min(
            usize::try_from(bounds.max_ids).map_err(|_| SymbolUnavailableReason::ResultBound)?,
        );
    }
    let ids = group
        .members
        .iter()
        .map(|(_, _, id)| rift_analysis::PackageAnalyzer::owner_address(id))
        .collect::<Result<BTreeSet<_>, _>>()
        .map_err(|_| SymbolUnavailableReason::Selection)?
        .into_iter()
        .collect::<Vec<_>>();
    let mut answers = Vec::new();
    for ids in ids.chunks(ids_max) {
        remaining.requests_max = remaining
            .requests_max
            .checked_sub(1)
            .ok_or(SymbolUnavailableReason::ResultBound)?;
        let mut request = params.clone();
        request.fqdn = rift_protocol::symbol_read::SymbolAddresses::new(ids.to_vec())
            .map_err(|_| SymbolUnavailableReason::ResultBound)?;
        request.revision = Some(group.revision.clone());
        let answer = tokio::time::timeout_at(deadline.at(), client.edges_with_evidence(&request))
            .await
            .map_err(|_| SymbolUnavailableReason::ReadFailed)?
            .map_err(|_| SymbolUnavailableReason::ReadFailed)?;
        agreement
            .observe(&answer.evidence)
            .map_err(|_| SymbolUnavailableReason::ViewContext)?;
        let bytes = serde_json::to_vec(&answer.value)
            .map_err(|_| SymbolUnavailableReason::ResultBound)?
            .len();
        remaining.bytes_max = remaining
            .bytes_max
            .checked_sub(bytes as u64)
            .ok_or(SymbolUnavailableReason::ResultBound)?;
        answers.extend(answer.value.symbols);
    }
    Ok(answers)
}

fn invalid() -> RiftError {
    errors::server::read_unavailable()
        .operation("edges")
        .detail("the released candidate or occurrence selection is unavailable")
        .error()
}
