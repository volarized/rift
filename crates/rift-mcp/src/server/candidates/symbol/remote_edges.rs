//! Released candidate edges acquired under one importer context and request deadline.

use std::collections::{BTreeMap, BTreeSet};

use rift_cloud_client::GlobalClient;
use rift_error::{RiftError, errors};
use rift_protocol::{
    context::PublicationAgreement,
    identity::{Registry, SourceAddress, SourceNamespace, SymbolAddress, SymbolNamespace},
    mcp_edges::{CandidateEdges, EdgesRequest, EdgesResult, SymbolEdgesResult},
    mcp_symbol::{SymbolCandidateReads, SymbolsRequest},
    revision::Revision,
    symbol_read::{SymbolCandidate, SymbolCandidatesResult, SymbolUnavailableReason},
};

use super::{RiftMcp, read_failure, within_deadline};
use crate::server::{RequestDeadline, ResolvedWorkspace, ToolFailure};

type Member = (usize, usize, SymbolAddress);

struct ReleaseGroup {
    revision: Revision,
    members: Vec<Member>,
}

pub(super) async fn read(
    server: &RiftMcp,
    resolved: &ResolvedWorkspace,
    mut params: EdgesRequest,
    deadline: RequestDeadline,
) -> Result<EdgesResult, ToolFailure> {
    pin_request(resolved, &mut params).map_err(read_failure)?;
    let configuration = resolved.published.configuration.global_configuration();
    served_edges(
        &params,
        resolved.published.reads.dependency_context(),
        &configuration.registries,
    )
    .map_err(|owner| super::unserved_target(&owner))?;
    let slot = server
        .global
        .client(&configuration)
        .await
        .map_err(read_failure)?;
    let client = crate::global::served_client(
        &slot,
        resolved.published.reads.dependency_context(),
        &configuration.registries,
    )
    .map_err(read_failure)?;
    let request = SymbolsRequest {
        context: params.context.clone(),
        fqdn: params.fqdn.clone(),
        revision: params.revision.clone(),
        source: params.source.clone(),
        binding: params.binding.clone(),
        include: BTreeSet::new(),
        page: params.page,
        max_results: params.max_results,
    };
    let selected =
        within_deadline(deadline, "edges", client.symbols_with_evidence(&request)).await?;
    let mut agreement = PublicationAgreement::default();
    agreement
        .observe(&selected.evidence)
        .map_err(|_| read_failure(invalid()))?;
    let mut selection = SelectedEdges::new(selected.value).map_err(read_failure)?;
    let capabilities = within_deadline(deadline, "edges", client.capabilities()).await?;
    for group in std::mem::take(&mut selection.groups).into_values() {
        let pages = acquire(
            &client,
            &params,
            &group,
            &capabilities,
            &mut agreement,
            deadline,
        )
        .await?;
        selection.apply(&group, pages, &params);
    }
    selection.finish(&params).map_err(read_failure)
}

struct SelectedEdges {
    revision: Revision,
    symbols: Vec<SymbolEdgesResult>,
    groups: BTreeMap<(String, String), ReleaseGroup>,
}

impl SelectedEdges {
    fn new(value: SymbolCandidateReads) -> Result<Self, RiftError> {
        let mut groups = BTreeMap::<(String, String), ReleaseGroup>::new();
        let mut symbols = Vec::with_capacity(value.symbols.len());
        for (index, entry) in value.symbols.into_iter().enumerate() {
            let SymbolCandidatesResult {
                fqdn,
                candidates,
                pagination,
                ..
            } = entry;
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
            symbols.push(SymbolEdgesResult {
                fqdn,
                candidates: projected,
                pagination,
                next_cursor: None,
                closest: Vec::new(),
            });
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
        answers: Vec<SymbolEdgesResult>,
        params: &EdgesRequest,
    ) {
        for mut answer in answers {
            // The release answers under the address that defines the candidate, which can
            // differ from the address asked.
            if let Some((index, _, id)) =
                group.members.iter().find(|(_, _, id)| id == answer.fqdn())
            {
                let asked = &params.fqdn.as_slice()[*index];
                answer.fqdn.clone_from(asked);
                for edge in answer
                    .candidates
                    .iter_mut()
                    .flat_map(|candidate| &mut candidate.edges)
                    .filter(|edge| &edge.to == id)
                {
                    edge.to.clone_from(asked);
                }
                self.symbols[*index] = answer;
            }
        }
    }

    fn finish(self, params: &EdgesRequest) -> Result<EdgesResult, RiftError> {
        let result = EdgesResult {
            context: None,
            revision: self.revision,
            symbols: self.symbols,
            warnings: Vec::new(),
            library: Vec::new(),
        };
        if !result.is_valid_for_request(params) {
            return Err(invalid());
        }
        Ok(result)
    }
}

fn pin_request(resolved: &ResolvedWorkspace, params: &mut EdgesRequest) -> Result<(), RiftError> {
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

/// Refuses an edges read whose context, source or release revision names a package of a
/// registry the global index does not serve, returning that owner. It runs before any
/// request is built.
fn served_edges(
    params: &EdgesRequest,
    dependencies: &rift_dependency::DependencyContext,
    registries: &rift_protocol::configuration::RegistryConfiguration,
) -> Result<(), rift_protocol::identity::SymbolAddressNamespace> {
    let context = params.context.address_namespace();
    let mut targets = Vec::new();
    if matches!(
        params.context,
        SymbolNamespace::Package { .. } | SymbolNamespace::Runtime { .. }
    ) {
        targets.push((context.clone(), params.context.registry()));
    }
    if let Some(source) = &params.source {
        if let Ok(owner) = source_owner(source) {
            targets.push((
                owner.address_namespace(),
                source
                    .selector("registry")
                    .and_then(|registry| Registry::parse(registry).ok()),
            ));
        }
    } else if let Some(owner) = params
        .revision
        .as_ref()
        .filter(|revision| revision.release_version().is_some())
        .and_then(Revision::owner)
    {
        let registry = (owner == context)
            .then(|| params.context.registry())
            .flatten();
        targets.push((owner, registry));
    }
    for (owner, registry) in targets {
        crate::global::served_release(
            dependencies,
            &owner,
            registry.as_ref(),
            params
                .revision
                .as_ref()
                .filter(|revision| revision.owner().as_ref() == Some(&owner)),
            registries,
        )
        .map_err(|_| owner)?;
    }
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
) -> Result<((String, String), ReleaseGroup, SymbolAddress), RiftError> {
    let source = candidate.sources.first().ok_or_else(invalid)?;
    let package = source.origin.package.clone();
    let runtime = source.origin.runtime.clone();
    let (owner, revision) = match (&package, &runtime) {
        (Some(package), None) => (package.namespace()?, package.release()?),
        (None, Some(runtime)) => (runtime.namespace()?, runtime.release()?),
        _ => return Err(invalid()),
    };
    let id = candidate.symbol.fqdn.clone();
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
    params: &EdgesRequest,
    group: &ReleaseGroup,
    capabilities: &rift_cloud_client::Capabilities,
    agreement: &mut PublicationAgreement,
    deadline: RequestDeadline,
) -> Result<Vec<SymbolEdgesResult>, ToolFailure> {
    let features = GlobalClient::edge_features(capabilities).map_err(read_failure)?;
    let mut ids_max = rift_protocol::symbol_read::SYMBOL_FQDNS_MAX;
    for direction in params.directions() {
        let feature = features
            .iter()
            .find(|feature| feature.direction == direction)
            .ok_or_else(|| {
                read_failure(
                    errors::server::read_unsupported()
                        .capability("global edge operation with advertised count bounds")
                        .error(),
                )
            })?;
        let bounds = client
            .edge_bounds(capabilities, direction, &feature.kinds)
            .map_err(read_failure)?;
        ids_max = ids_max.min(usize::try_from(bounds.max_ids).map_err(|_| {
            read_failure(SymbolUnavailableReason::CorruptPublication.read_error(
                "edges",
                &rift_protocol::symbol_read::SymbolReadErrorContext::new(
                    "remote max_ids does not fit in usize",
                    "symbol",
                ),
            ))
        })?);
    }
    let ids = group
        .members
        .iter()
        .map(|(_, _, id)| id.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let mut answers = Vec::new();
    for ids in ids.chunks(ids_max) {
        let mut request = params.clone();
        request.fqdn =
            rift_protocol::symbol_read::SymbolFqdns::new(ids.to_vec()).map_err(|_| {
                read_failure(SymbolUnavailableReason::ResultBound.read_error(
                    "edges",
                    &rift_protocol::symbol_read::SymbolReadErrorContext::new(
                        "requested symbol list",
                        "symbol",
                    ),
                ))
            })?;
        request.revision = Some(group.revision.clone());
        let answer =
            within_deadline(deadline, "edges", client.edges_with_evidence(&request)).await?;
        agreement.observe(&answer.evidence).map_err(|_| {
            read_failure(SymbolUnavailableReason::ViewContext.read_error(
                "edges",
                &rift_protocol::symbol_read::SymbolReadErrorContext::new(
                    "the released publication",
                    "max_results",
                ),
            ))
        })?;
        answers.extend(answer.value.symbols);
    }
    Ok(answers)
}

fn invalid() -> RiftError {
    SymbolUnavailableReason::CorruptPublication.read_error(
        "edges",
        &rift_protocol::symbol_read::SymbolReadErrorContext::new(
            "the released symbol or occurrence selection failed validation",
            "symbol",
        ),
    )
}
