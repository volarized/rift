use super::RiftMcp;
use super::read_failure;
use crate::output::Json;
use rift_error::{RiftError, errors};
use rift_index::ProviderClaims;
use rift_protocol::identity::{SymbolAddress, SymbolNamespace};
use rift_protocol::mcp_edges::{EdgesParams, EdgesResult};
use rift_protocol::mcp_flows::{FLOWS_MAX_RESULTS, FlowsToolParams, FlowsToolResult};
use rift_protocol::mcp_symbol::{SymbolsParams, SymbolsResult};
use rift_protocol::symbol_read::{ExactSymbolResult, ExactSymbolsParams, SymbolUnavailableReason};

mod release;
mod release_edges;

impl RiftMcp {
    /// Reads selected candidates from one accepted workspace publication or released source.
    pub(in crate::server) async fn read_symbols(
        &self,
        mut params: SymbolsParams,
    ) -> Result<Json<SymbolsResult>, super::ToolFailure> {
        self.under_one_deadline(Box::pin(async {
            let owner = release::selected_owner(&params.context, params.source.as_ref())
                .map_err(read_failure)?;
            if let Some(owner) = owner {
                return Box::pin(self.release_symbols(&owner, params)).await;
            }
            if params.revision.is_none() {
                params.revision = source_revision(params.source.as_ref()).map_err(read_failure)?;
            }
            let git = params
                .revision
                .as_ref()
                .and_then(rift_protocol::revision::Revision::git_revision);
            let answer = if let Some(selection) = git_state(params.source.as_ref(), git.as_ref()) {
                self.read_in_source_state(selection, move |reads| candidate_read(reads, &params))
                    .await?
            } else if git.is_some() {
                self.read_at(git, move |reads| candidate_read(reads, &params))
                    .await?
            } else {
                let deadline = self.request_deadline().await;
                let resolved = self
                    .published_workspace(super::wire::ErrorPhase::Read, deadline)
                    .await?;
                let resolved = self.with_known_dependency_context(resolved, deadline).await;
                self.symbols_in_publication(&resolved, params).await?
            };
            Ok(answer)
        }))
        .await
    }

    /// Reads the candidates of package or runtime symbols from the one release the request's
    /// source selects, with one exact read in that release's publication.
    async fn release_symbols(
        &self,
        owner: &rift_protocol::identity::SymbolAddressNamespace,
        params: SymbolsParams,
    ) -> Result<Json<SymbolsResult>, super::ToolFailure> {
        let deadline = self.request_deadline().await;
        let ReleaseRead {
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
                params.context.registry(),
                deadline,
            )
            .await?;
        let mut symbols = Vec::with_capacity(params.fqdn.as_slice().len());
        for ((address, identity), first) in params
            .fqdn
            .iter()
            .zip(exact.fqdn.iter())
            .zip(answer.value.symbols)
        {
            let pages = release_symbol_pages(&client, deadline, &exact, identity, first).await?;
            symbols.push(
                release::candidates(&params.candidate(address), pages).map_err(read_failure)?,
            );
        }
        Ok(Json(SymbolsResult {
            revision,
            symbols,
            warnings: resolved.context_pending.clone().into_iter().collect(),
        }))
    }

    /// Reads candidate owners through the same complete release pages as `symbols`.
    pub(in crate::server::candidates) async fn graph_release_candidates(
        &self,
        owner: &rift_protocol::identity::SymbolAddressNamespace,
        source: &rift_protocol::identity::SourceAddress,
        address: &rift_protocol::identity::SymbolAddress,
        requested: Option<&rift_protocol::revision::Revision>,
        deadline: crate::server::RequestDeadline,
    ) -> Result<Vec<SymbolAddress>, super::ToolFailure> {
        let read = self
            .release_read(
                owner,
                Some(source),
                std::slice::from_ref(address),
                requested,
                None,
                deadline,
            )
            .await?;
        let mut owners = Vec::new();
        for (identity, first) in read.exact.fqdn.iter().zip(read.answer.value.symbols) {
            let pages =
                release_symbol_pages(&read.client, deadline, &read.exact, identity, first).await?;
            if pages.iter().any(|page| matches!(page, ExactSymbolResult::Found { symbol, .. } if symbol.fqdn.as_ref() == Some(identity))) {
                owners.push(identity.clone());
            }
        }
        Ok(owners)
    }

    async fn release_read(
        &self,
        owner: &rift_protocol::identity::SymbolAddressNamespace,
        source: Option<&rift_protocol::identity::SourceAddress>,
        addresses: &[rift_protocol::identity::SymbolAddress],
        requested: Option<&rift_protocol::revision::Revision>,
        selected_registry: Option<rift_protocol::identity::Registry>,
        deadline: crate::server::RequestDeadline,
    ) -> Result<ReleaseRead, super::ToolFailure> {
        let (mut registry, mut revision) = source
            .map(|source| release::source_release(owner, source, requested))
            .transpose()
            .map_err(read_failure)?
            .unwrap_or((None, requested.cloned()));
        registry = release::select_registry(registry, selected_registry).map_err(read_failure)?;
        let resolved = self
            .published_workspace(super::wire::ErrorPhase::Read, deadline)
            .await?;
        let resolved = self.with_known_dependency_context(resolved, deadline).await;
        resolved
            .published
            .configuration
            .accepted_for_tool(super::wire::ErrorPhase::Read)?;
        let configuration = resolved.published.configuration.global_configuration();
        select_package_release(
            &configuration.registries,
            resolved.published.reads.dependency_context(),
            owner,
            &mut registry,
            &mut revision,
        )
        .map_err(read_failure)?;
        let exact = release::exact_request(addresses, owner, registry, revision.clone())
            .map_err(read_failure)?;
        let client =
            within_deadline(deadline, "symbols", self.global.client(&configuration)).await?;
        let answer =
            within_deadline(deadline, "symbols", client.symbols_with_evidence(&exact)).await?;
        let revision = answer
            .value
            .symbols
            .iter()
            .find_map(ExactSymbolResult::revision)
            .cloned()
            .or(revision)
            .ok_or_else(unavailable_release)?;
        Ok(ReleaseRead {
            client,
            exact,
            answer,
            revision,
            resolved,
        })
    }

    async fn symbols_in_publication(
        &self,
        resolved: &super::super::ResolvedWorkspace,
        params: SymbolsParams,
    ) -> Result<Json<SymbolsResult>, super::ToolFailure> {
        self.current_tree_read(resolved, move |reads| candidate_read(reads, &params))
            .await
    }

    /// Reads candidate edges from one accepted workspace publication or released source.
    pub(in crate::server) async fn read_edges(
        &self,
        mut params: EdgesParams,
    ) -> Result<Json<EdgesResult>, super::ToolFailure> {
        self.under_one_deadline(Box::pin(async {
            if let Some(owner) = release::selected_owner(&params.context, params.source.as_ref())
                .map_err(read_failure)?
            {
                return Box::pin(self.release_edges(&owner, params)).await;
            }
            if params.revision.is_none() {
                params.revision = source_revision(params.source.as_ref()).map_err(read_failure)?;
            }
            let git = params
                .revision
                .as_ref()
                .and_then(rift_protocol::revision::Revision::git_revision);
            if let Some(selection) = git_state(params.source.as_ref(), git.as_ref()) {
                return self
                    .read_in_source_state(selection, move |reads| {
                        edge_read(reads, &params, &rift_index::ProviderClaims::default())
                    })
                    .await;
            }
            if git.is_some() {
                return self
                    .read_at(git, move |reads| {
                        edge_read(reads, &params, &rift_index::ProviderClaims::default())
                    })
                    .await;
            }
            let deadline = self.request_deadline().await;
            let resolved = self
                .published_workspace(super::wire::ErrorPhase::Read, deadline)
                .await?;
            let resolved = self.with_known_dependency_context(resolved, deadline).await;
            let requests = params
                .fqdn
                .iter()
                .map(|fqdn| params.candidate(fqdn))
                .collect::<Vec<_>>();
            let claims = self
                .provider_claims(&resolved, &requests, &params.directions(), deadline.at())
                .await
                .map_err(read_failure)?;
            self.current_tree_read(&resolved, move |reads| edge_read(reads, &params, &claims))
                .await
        }))
        .await
    }

    /// Reads paths between selected endpoints from local claims or their selected global owner.
    pub(in crate::server) async fn read_flows(
        &self,
        mut params: FlowsToolParams,
    ) -> Result<Json<FlowsToolResult>, super::ToolFailure> {
        params.context.validate().map_err(read_failure)?;
        if !(1..=FLOWS_MAX_RESULTS).contains(&params.max_results) {
            return Err(read_failure(
                errors::server::read_invalid()
                    .field("max_results")
                    .violation(format!("a flows read lists 1 to {FLOWS_MAX_RESULTS} flows"))
                    .error(),
            ));
        }
        self.under_one_deadline(Box::pin(async {
            use rift_protocol::mcp_flows::FlowsParams;
            if let (Some((from, registry, revision)), Some((to, other_registry, other_revision))) = (remote_endpoint(&params.from, &params.context).map_err(read_failure)?, remote_endpoint(&params.to, &params.context).map_err(read_failure)?) {
                if registry != other_registry || revision != other_revision || params.revision.as_ref().is_some_and(|requested| Some(requested) != revision.as_ref()) {
                    return Err(read_failure(errors::server::read_invalid().field("to").violation("a flow selects one registry and revision").error()));
                }
                let remote = FlowsParams { context: from.0.clone(), from: from.1, to: to.1, registry: params.registry.map(rift_protocol::identity::Registry::from).or(registry).or_else(|| from.0.registry()), revision: params.revision.clone().or(revision), max_results: params.max_results };
                if from.0 != to.0 || params.cursor.is_some() {
                    return Err(read_failure(
                        errors::server::read_invalid()
                            .field("to")
                            .violation(
                                "a global flow joins symbols of one owner without a local cursor",
                            )
                            .error(),
                    ));
                }
                return Box::pin(self.release_flows(params, remote)).await;
            }
            if params.registry.is_some() {
                return Err(read_failure(
                    errors::server::read_invalid()
                        .field("registry")
                        .violation("a local flow has no package registry")
                        .error(),
                ));
            }
            if params.revision.is_none() {
                let from = source_revision(params.from.source()).map_err(read_failure)?;
                let to = source_revision(params.to.source()).map_err(read_failure)?;
                params.revision = from.or(to);
            }
            let git = params
                .revision
                .as_ref()
                .and_then(rift_protocol::revision::Revision::git_revision);
            if git.is_some() {
                return self
                    .read_at(git, move |reads| flow_read(reads, &params, &ProviderClaims::default()))
                    .await;
            }
            let deadline = self.request_deadline().await;
            let resolved = self
                .published_workspace(super::wire::ErrorPhase::Read, deadline)
                .await?;
            let resolved = self.with_known_dependency_context(resolved, deadline).await;
            let claims = self.flow_provider_claims(&resolved, &params, deadline.at()).await.map_err(read_failure)?;
            self.current_tree_read(&resolved, move |reads| flow_read(reads, &params, &claims))
                .await
        }))
        .await
    }

    /// Reads the selected release and projects its flows into endpoint results.
    async fn release_flows(
        &self,
        params: FlowsToolParams,
        mut remote: rift_protocol::mcp_flows::FlowsParams,
    ) -> Result<Json<FlowsToolResult>, super::ToolFailure> {
        use rift_protocol::mcp_flows::{CandidateFlow, CandidateFlowStep};
        let deadline = self.request_deadline().await;
        let resolved = self
            .published_workspace(super::wire::ErrorPhase::Read, deadline)
            .await?;
        let resolved = self.with_known_dependency_context(resolved, deadline).await;
        resolved
            .published
            .configuration
            .accepted_for_tool(super::wire::ErrorPhase::Read)?;
        let configuration = resolved.published.configuration.global_configuration();
        select_package_release(
            &configuration.registries,
            resolved.published.reads.dependency_context(),
            &remote.context.address_namespace(),
            &mut remote.registry,
            &mut remote.revision,
        )
        .map_err(read_failure)?;
        let client = within_deadline(deadline, "flows", self.global.client(&configuration)).await?;
        let mut answer = within_deadline(deadline, "flows", client.flows(&remote)).await?;
        answer.warnings.extend(resolved.context_pending.clone());
        let flows = answer
            .flows
            .into_iter()
            .map(|flow| CandidateFlow {
                steps: flow
                    .steps
                    .into_iter()
                    .map(|step| CandidateFlowStep {
                        symbol: step.symbol,
                        kind: step
                            .kind
                            .map(|kind| rift_protocol::read::ExactKind(kind.as_ref().to_owned())),
                        source: None,
                        binding: None,
                    })
                    .collect(),
            })
            .collect();
        Ok(Json(FlowsToolResult::Flows {
            from: params.from,
            to: params.to,
            revision: answer.revision,
            flows,
            next_cursor: None,
            unresolved: Vec::new(),
            warnings: answer.warnings,
        }))
    }
}

type RemoteEndpoint = (
    (SymbolNamespace, SymbolAddress),
    Option<rift_protocol::identity::Registry>,
    Option<rift_protocol::revision::Revision>,
);

/// Resolves an explicitly selected package or runtime source to its internal owner.
fn remote_endpoint(
    endpoint: &rift_protocol::mcp_flows::FlowEndpoint,
    context: &SymbolNamespace,
) -> Result<Option<RemoteEndpoint>, RiftError> {
    use rift_protocol::{identity::SourceNamespace, mcp_flows::FlowEndpoint};
    let selection = match endpoint {
        FlowEndpoint::Selection(selection) => selection,
        FlowEndpoint::Symbol(symbol)
            if matches!(
                context,
                SymbolNamespace::Package { .. } | SymbolNamespace::Runtime { .. }
            ) =>
        {
            return Ok(Some(((context.clone(), symbol.clone()), None, None)));
        }
        _ => return Ok(None),
    };
    let Some(source) = selection.source.as_ref() else {
        return if matches!(
            context,
            SymbolNamespace::Package { .. } | SymbolNamespace::Runtime { .. }
        ) {
            Ok(Some((
                (context.clone(), selection.fqdn.clone()),
                None,
                None,
            )))
        } else {
            Ok(None)
        };
    };
    if matches!(
        source.namespace(),
        SourceNamespace::Local | SourceNamespace::Git | SourceNamespace::Url
    ) {
        return Ok(None);
    }
    let Some(owner) = release::selected_owner(context, Some(source))? else {
        return Ok(None);
    };
    if selection.binding.is_some() {
        return errors::server::read_invalid()
            .field("binding")
            .violation("a global flow selects its owner and revision through the source")
            .fail();
    }
    let (registry, revision) = release::source_release(&owner, source, None)?;
    let registry = release::select_registry(registry, context.registry())?;
    let owner = owner.with_registry(registry.as_ref())?;
    Ok(Some(((owner, selection.fqdn.clone()), registry, revision)))
}

struct ReleaseRead {
    client: rift_cloud_client::GlobalClient,
    exact: ExactSymbolsParams,
    answer: rift_protocol::context::PublicationRead<rift_protocol::symbol_read::ExactSymbolsResult>,
    revision: rift_protocol::revision::Revision,
    resolved: crate::server::ResolvedWorkspace,
}

async fn release_symbol_pages(
    client: &rift_cloud_client::GlobalClient,
    deadline: crate::server::RequestDeadline,
    exact: &ExactSymbolsParams,
    identity: &SymbolAddress,
    first: ExactSymbolResult,
) -> Result<Vec<ExactSymbolResult>, super::ToolFailure> {
    let ExactSymbolResult::Found {
        revision,
        pagination,
        ..
    } = &first
    else {
        return Ok(vec![first]);
    };
    let expected = rift_protocol::read::Pagination::new(1, exact.max_results, pagination.total);
    let mut collected =
        release::accept_page(&first, identity, revision, &expected).map_err(read_failure)?;
    let mut pages = Vec::new();
    for page in 2..=expected.pages {
        let request = release::exact_page(exact, identity, revision, page);
        let more =
            within_deadline(deadline, "symbols", client.symbols_with_evidence(&request)).await?;
        let [answer] = more.value.symbols.as_slice() else {
            return Err(read_failure(release::invalid_page()));
        };
        let pagination = rift_protocol::read::Pagination {
            page,
            ..expected.clone()
        };
        let count =
            release::accept_page(answer, identity, revision, &pagination).map_err(read_failure)?;
        collected = collected
            .checked_add(count)
            .ok_or_else(|| read_failure(release::invalid_page()))?;
        pages.extend(more.value.symbols);
    }
    if collected != expected.total {
        return Err(read_failure(release::invalid_page()));
    }
    pages.insert(0, first);
    Ok(pages)
}

fn select_package_release(
    defaults: &rift_protocol::configuration::RegistryConfiguration,
    context: &rift_dependency::DependencyContext,
    owner: &rift_protocol::identity::SymbolAddressNamespace,
    registry: &mut Option<rift_protocol::identity::Registry>,
    revision: &mut Option<rift_protocol::revision::Revision>,
) -> Result<(), RiftError> {
    if let SymbolNamespace::Package { manager, .. } = owner
        && registry.is_none()
    {
        *registry = defaults.for_manager(manager);
    }
    let selected = context
        .select_release_origin(owner, registry.as_ref(), revision.as_ref())
        .map_err(|reason| {
            if reason == rift_protocol::context::SelectionUnavailable::Conflicting {
                return errors::server::read_invalid()
                    .field(if revision.is_some() {
                        "revision"
                    } else {
                        "registry"
                    })
                    .violation("the requested selection conflicts with the dependency context")
                    .error();
            }
            errors::server::read_unavailable()
                .operation("select release")
                .detail(format!(
                    "context selection unavailable: {:?}",
                    reason.reason()
                ))
                .error()
        })?;
    if let Some((selected, origin)) = selected {
        *revision = Some(selected);
        *registry = origin;
    }
    Ok(())
}

/// Awaits one global API read within the request's remaining time, refusing
/// `read_unavailable` naming `operation` once that time is spent.
async fn within_deadline<T>(
    deadline: crate::server::RequestDeadline,
    operation: &'static str,
    read: impl Future<Output = Result<T, RiftError>>,
) -> Result<T, super::ToolFailure> {
    tokio::time::timeout_at(deadline.at(), read)
        .await
        .map_err(|_| {
            read_failure(
                errors::server::read_unavailable()
                    .operation(operation)
                    .detail("a request spent its whole readiness budget")
                    .error(),
            )
        })?
        .map_err(read_failure)
}

impl super::ReadAnswer for FlowsToolResult {
    fn warnings_mut(&mut self) -> &mut Vec<super::ReadWarning> {
        self.warnings_mut()
    }
}

impl super::ReadAnswer for EdgesResult {
    fn warnings_mut(&mut self) -> &mut Vec<super::ReadWarning> {
        &mut self.warnings
    }
}

impl super::ReadAnswer for SymbolsResult {
    fn warnings_mut(&mut self) -> &mut Vec<super::ReadWarning> {
        &mut self.warnings
    }
}

fn source_revision(
    source: Option<&rift_protocol::identity::SourceAddress>,
) -> Result<Option<rift_protocol::revision::Revision>, RiftError> {
    source
        .filter(|source| source.namespace() == rift_protocol::identity::SourceNamespace::Local)
        .and_then(|source| source.selector("revision"))
        .map(|revision| {
            rift_protocol::revision::Revision::parse(&format!("rift://revision/git/{revision}"))
        })
        .transpose()
}

/// Normalizes the local source selector of one candidate request to this connection's
/// context. A source pinned to another revision than the one served is a selection failure.
fn select_source(
    reads: &rift_server::ReadService,
    served: &rift_protocol::revision::Revision,
    revision: Option<&rift_protocol::revision::Revision>,
    mut request: rift_protocol::symbol_read::SymbolCandidatesParams,
) -> Result<
    Result<rift_protocol::symbol_read::SymbolCandidatesParams, SymbolUnavailableReason>,
    RiftError,
> {
    let Some(source) = request.source.as_ref() else {
        return Ok(Ok(request));
    };
    match select_local_source(reads, served, revision, source)? {
        Ok(selected) => request.source = Some(selected),
        Err(reason) => return Ok(Err(reason)),
    }
    Ok(Ok(request))
}

/// Normalizes one local source selector to this connection's context. Other namespaces pass
/// unchanged. A source pinned to another revision than the one served is a selection failure.
fn select_local_source(
    reads: &rift_server::ReadService,
    served: &rift_protocol::revision::Revision,
    revision: Option<&rift_protocol::revision::Revision>,
    source: &rift_protocol::identity::SourceAddress,
) -> Result<Result<rift_protocol::identity::SourceAddress, SymbolUnavailableReason>, RiftError> {
    use rift_protocol::{
        identity::{SourceAddress, SourceNamespace},
        revision::RevisionPoint,
    };
    if source.namespace() != SourceNamespace::Local {
        return Ok(Ok(source.clone()));
    }
    let selected = source_revision(Some(source))?;
    if selected.is_some() && selected.as_ref() != revision && selected.as_ref() != Some(served) {
        let agrees = selected
            .as_ref()
            .and_then(rift_protocol::revision::Revision::git_revision)
            .and_then(|revision| {
                rift_history::Repository::open(reads.workspace_index().root())
                    .ok()?
                    .resolve(&revision.0)
                    .ok()
            })
            .is_some_and(|resolved| matches!(served.point(), RevisionPoint::Commit(commit) if commit == resolved.commit_id()));
        if !agrees {
            return Ok(Err(SymbolUnavailableReason::Selection));
        }
    }
    let mut normalized = SourceAddress::builder(SourceNamespace::Local, source.target().clone());
    for key in ["project", "worktree", "submodule", "cached", "profile"] {
        if let Some(value) = source.selector(key) {
            let value =
                if key == "worktree" && reads.workspace_index().root().to_str() == Some(value) {
                    "local"
                } else {
                    value
                };
            normalized = normalized.selector(key, value);
        }
    }
    if selected.is_some()
        && let RevisionPoint::Commit(commit) = served.point()
    {
        normalized = normalized.selector("revision", commit);
    }
    if let Some(range) = source.range() {
        normalized = normalized.range(range.clone());
    }
    Ok(Ok(normalized.build()?))
}

/// The Git state a local source's `cached` or `submodule` selector names, read at `git`
/// when the request selects a revision. `None` when the source names neither, so the
/// current tree or the revision alone serves the read.
fn git_state(
    source: Option<&rift_protocol::identity::SourceAddress>,
    git: Option<&rift_protocol::read::RevisionId>,
) -> Option<rift_server::SourceStateSelection> {
    let source = source
        .filter(|source| source.namespace() == rift_protocol::identity::SourceNamespace::Local)?;
    let cached = source.selector("cached").is_some();
    let submodule = source.selector("submodule").map(str::to_owned);
    (cached || submodule.is_some()).then(|| rift_server::SourceStateSelection {
        revision: git.filter(|_| !cached).cloned(),
        cached,
        submodule,
    })
}

fn candidate_read(
    reads: &rift_server::ReadService,
    params: &SymbolsParams,
) -> Result<SymbolsResult, RiftError> {
    use rift_protocol::symbol_read::SymbolCandidatesResult;
    let (served, context) = (reads.served_revision()?, reads.local_context()?);
    let symbols = params
        .fqdn
        .iter()
        .map(|fqdn| {
            let request = params.candidate(fqdn);
            match select_source(reads, &served, params.revision.as_ref(), request.clone())? {
                Ok(request) => reads.symbol_candidates(&request, &context),
                Err(reason) => Ok(SymbolCandidatesResult::unavailable(&request, reason)),
            }
        })
        .collect::<Result<Vec<_>, RiftError>>()?;
    Ok(SymbolsResult {
        revision: served,
        symbols,
        warnings: Vec::new(),
    })
}

fn edge_read(
    reads: &rift_server::ReadService,
    params: &EdgesParams,
    claims: &rift_index::ProviderClaims,
) -> Result<EdgesResult, RiftError> {
    use rift_protocol::mcp_edges::SymbolEdgesResult;
    let (served, context) = (reads.served_revision()?, reads.local_context()?);
    let directions = params.directions();
    let mut symbols = Vec::with_capacity(params.fqdn.as_slice().len());
    for fqdn in &params.fqdn {
        let request = params.candidate(fqdn);
        let answer = match select_source(reads, &served, params.revision.as_ref(), request.clone())?
        {
            Ok(request) => reads.symbol_edges_in_context(
                &request,
                &directions,
                params.include.unwrap_or_default(),
                params.edge_cursor.as_deref(),
                &context,
                claims,
            )?,
            Err(reason) => SymbolEdgesResult::unavailable(&request, reason),
        };
        symbols.push(answer);
    }
    Ok(EdgesResult {
        revision: served,
        symbols,
        warnings: Vec::new(),
    })
}

fn flow_read(
    reads: &rift_server::ReadService,
    params: &FlowsToolParams,
    claims: &ProviderClaims,
) -> Result<FlowsToolResult, RiftError> {
    let (served, context) = (reads.served_revision()?, reads.local_context()?);
    let mut request = params.clone();
    for endpoint in [&mut request.from, &mut request.to] {
        let Some(source) = endpoint.source_mut() else {
            continue;
        };
        match select_local_source(reads, &served, params.revision.as_ref(), source)? {
            Ok(selected) => *source = selected,
            Err(reason) => return Ok(FlowsToolResult::unavailable(params, served, reason)),
        }
    }
    let mut answer = reads.flows_in_context(&request, &context, claims)?;
    answer.echo(params);
    Ok(answer)
}

/// The refusal of a release read that established no release.
fn unavailable_release() -> super::ToolFailure {
    read_failure(
        errors::server::read_unavailable()
            .operation("select release")
            .detail("the read established no release")
            .error(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::{BlockingExecutor, ResolvedWorkspace, StaleIndexReason, ToolFailure};
    use rift_index::{PathChanges, WorkspaceIndexLimits};
    use rift_protocol::symbol_read::SymbolCandidatesResult;
    use serde_json::json;
    use std::future::{Future as _, poll_fn};
    use std::sync::Arc;
    use std::task::Poll;
    use std::time::Duration;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    #[test]
    fn global_flow_endpoints_select_the_source_owner_and_release() -> TestResult {
        let endpoint = serde_json::from_value(json!({
            "fqdn": "rift://symbol/rust/demo#parse",
            "source": "rift://source?namespace=cargo&registry=crates.io&package=demo&revision=1.0.0&artifact=demo.crate&path=src/lib.rs"
        }))?;
        let (symbol, registry, revision) =
            remote_endpoint(&endpoint, &SymbolNamespace::Local)?.ok_or("package endpoint")?;
        assert_eq!(symbol.1.as_str(), "rift://symbol/rust/demo#parse");
        assert_eq!(registry.ok_or("registry")?.as_str(), "crates.io");
        assert_eq!(
            revision.ok_or("release")?.to_string(),
            "rift://revision/cargo/demo@1.0.0"
        );
        Ok(())
    }

    #[test]
    fn global_flow_source_and_context_registries_must_agree() -> TestResult {
        let context = SymbolNamespace::Package {
            manager: "cargo".into(),
            registry: "crates.io".into(),
            name: "demo".into(),
        };
        let endpoint = serde_json::from_value(json!({
            "fqdn": "rift://symbol/rust/demo#parse",
            "source": "rift://source?namespace=cargo&registry=registry.example&package=demo&revision=1.0.0&artifact=demo.crate&path=src/lib.rs"
        }))?;
        let error = remote_endpoint(&endpoint, &context).expect_err("conflicting registries");
        assert_eq!(error.slug(), errors::server::read_invalid::SLUG);
        Ok(())
    }

    #[test]
    fn global_flow_addresses_use_the_request_context() -> TestResult {
        let context = SymbolNamespace::Package {
            manager: "cargo".into(),
            registry: "crates.io".into(),
            name: "demo".into(),
        };
        let endpoint = serde_json::from_value(json!("rift://symbol/rust/demo#parse"))?;
        let ((owner, symbol), _, _) =
            remote_endpoint(&endpoint, &context)?.ok_or("package endpoint")?;
        assert_eq!(owner, context);
        assert_eq!(symbol.as_str(), "rift://symbol/rust/demo#parse");
        Ok(())
    }

    #[test]
    fn exact_reads_use_the_configured_registry_when_unselected() -> TestResult {
        use rift_protocol::configuration::RegistryConfiguration;
        use rift_protocol::identity::Registry;

        let context = rift_dependency::DependencyContext::default();
        let configured = Registry::parse("registry.example/team")?;
        let explicit = Registry::parse("npmjs.org")?;
        let defaults = RegistryConfiguration {
            npm: Some(configured.clone()),
            ..RegistryConfiguration::default()
        };
        for (mut registry, expected) in [(None, configured), (Some(explicit.clone()), explicit)] {
            let mut revision = None;
            select_package_release(
                &defaults,
                &context,
                &rift_protocol::identity::SymbolNamespace::Package {
                    manager: "npm".into(),
                    registry: (),
                    name: "example".into(),
                },
                &mut registry,
                &mut revision,
            )?;
            assert_eq!(registry, Some(expected));
            assert!(revision.is_none());
        }
        Ok(())
    }

    async fn read_one(
        server: &RiftMcp,
        params: SymbolsParams,
    ) -> Result<SymbolCandidatesResult, ToolFailure> {
        let Json(mut answer) = server.read_symbols(params).await?;
        assert_eq!(
            answer.symbols.len(),
            1,
            "one requested id answers one entry"
        );
        Ok(answer.symbols.remove(0))
    }

    fn request() -> TestResult<SymbolsParams> {
        Ok(serde_json::from_value(json!({
            "fqdn": "rift://symbol/typescript/index#known",
            "include": ["signatures", "documentation"]
        }))?)
    }

    async fn fixture() -> TestResult<(tempfile::TempDir, RiftMcp)> {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "")?;
        std::fs::write(
            directory.path().join("index.ts"),
            "export function known(x: number) { return x; }\n",
        )?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        Ok((directory, server))
    }

    #[tokio::test]
    async fn exact_source_uses_the_accepted_publication_after_a_file_edit() -> TestResult {
        let (directory, server) = fixture().await?;
        let phase = crate::server::wire::ErrorPhase::Read;
        let current = server
            .published_workspace(phase, server.request_deadline().await)
            .await?;
        assert!(current.stale.is_none());
        assert!(current.published.preparation.is_none());
        let params = request()?;
        let accepted = server
            .symbols_in_publication(&current, params.clone())
            .await?
            .0;
        let [
            SymbolCandidatesResult::Candidates {
                fqdn, candidates, ..
            },
        ] = accepted.symbols.as_slice()
        else {
            return Err("the verified current snapshot must establish the symbol".into());
        };
        assert_eq!(fqdn, &params.fqdn.as_slice()[0]);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].sources.len(), 1);
        let source = &candidates[0].sources[0];
        assert_eq!(
            source.uri.target(),
            &rift_protocol::identity::SourceTarget::Path("index.ts".into())
        );
        assert_eq!(
            source.uri.range().ok_or("source range")?.start,
            "export ".len() as u64
        );
        assert_eq!(source.uri.selector("project"), Some("local"));
        assert_eq!(source.uri.selector("worktree"), Some("local"));
        let resource = server.read_source_resource(&source.uri.to_string()).await?;
        let [rmcp::model::ResourceContents::TextResourceContents { text, .. }] =
            resource.contents.as_slice()
        else {
            return Err("source bytes".into());
        };
        assert_eq!(text, "function known(x: number) { return x; }");
        let selected = rift_protocol::identity::SourceAddress::builder(
            rift_protocol::identity::SourceNamespace::Local,
            source.uri.target().clone(),
        )
        .selector(
            "worktree",
            directory
                .path()
                .canonicalize()?
                .to_str()
                .ok_or("root text")?,
        )
        .build()?;
        let mut selected_params = params.clone();
        selected_params.source = Some(selected);
        assert_eq!(server.read_symbols(selected_params).await?.0, accepted);
        assert_eq!(
            accepted.symbols[0],
            read_one(&server, params.clone()).await?
        );

        let publication = Arc::clone(&current.published);
        let captured = rift_index::TreeCapture::default();
        let changes = PathChanges::default();
        let reason = StaleIndexReason::RebuildSuperseded {
            epoch: publication.epoch + 1,
            changes: &changes,
        };
        let stale =
            ResolvedWorkspace::stale(publication, &captured, None, &reason, phase, Duration::ZERO)?;
        assert!(stale.stale.is_none());
        std::fs::write(
            directory.path().join("index.ts"),
            "export function known() {}\n",
        )?;
        assert_eq!(
            accepted,
            server.symbols_in_publication(&stale, params).await?.0
        );
        Ok(())
    }

    /// The single candidate of `name` in `answer`'s first entry.
    fn only_candidate<'a>(
        answer: &'a EdgesResult,
        name: &str,
    ) -> TestResult<&'a rift_protocol::mcp_edges::CandidateEdges> {
        use rift_protocol::mcp_edges::SymbolEdgesResult;
        match answer.symbols.as_slice() {
            [SymbolEdgesResult::Candidates { candidates, .. }] if candidates.len() == 1 => {
                Ok(&candidates[0])
            }
            other => Err(format!("one candidate of {name}: {other:#?}").into()),
        }
    }

    /// The `calls` edges of `candidate`. Calls also read their callee name.
    fn calls(
        candidate: &rift_protocol::mcp_edges::CandidateEdges,
    ) -> Vec<&rift_protocol::mcp_edges::CandidateEdge> {
        candidate
            .edges
            .iter()
            .filter(|edge| edge.kind.0 == "calls")
            .collect()
    }

    async fn edge_server(body: &str) -> TestResult<(tempfile::TempDir, RiftMcp)> {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "")?;
        std::fs::write(directory.path().join("index.ts"), body)?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        Ok((directory, server))
    }

    async fn read_edges_of(server: &RiftMcp, name: &str) -> TestResult<EdgesResult> {
        let params: EdgesParams = serde_json::from_value(json!({
            "fqdn": format!("rift://symbol/typescript/index#{name}"),
            "include": {"providers": true}
        }))?;
        let Json(answer) = server.read_edges(params.clone()).await?;
        assert!(answer.is_valid_for_request(&params), "{answer:#?}");
        Ok(answer)
    }

    #[tokio::test]
    async fn edges_carry_every_established_kind_in_both_directions() -> TestResult {
        let (_directory, server) = edge_server(
            "export const limit = 3;\nexport class Base { open() { return 1; } }\nexport class Child extends Base { open() { return 2; } }\nexport function known() { return limit; }\n",
        )
        .await?;
        let kinds = |answer: &EdgesResult, name: &str| -> TestResult<Vec<(String, String)>> {
            Ok(only_candidate(answer, name)?
                .edges
                .iter()
                .map(|edge| (edge.kind.0.clone(), edge.to.as_str().to_owned()))
                .collect())
        };
        let child = read_edges_of(&server, "Child").await?;
        assert!(
            kinds(&child, "Child")?
                .iter()
                .any(|(kind, to)| kind == "extends" && to.ends_with("#Base")),
            "{child:#?}"
        );
        let method = kinds(&child, "Child")?
            .into_iter()
            .find(|(kind, to)| kind == "contains" && to.ends_with("open"))
            .ok_or(format!("Child contains open: {child:#?}"))?
            .1;
        let name = method.rsplit_once('#').ok_or("method address")?.1;
        let open = read_edges_of(&server, name).await?;
        assert!(
            kinds(&open, name)?
                .iter()
                .any(|(kind, to)| kind == "overrides" && to.contains("Base")),
            "{open:#?}"
        );
        let base = read_edges_of(&server, "Base").await?;
        let incoming = only_candidate(&base, "Base")?
            .edges
            .iter()
            .find(|edge| edge.kind.0 == "extends")
            .ok_or("incoming extends edge")?;
        assert!(
            incoming
                .from_symbol
                .as_ref()
                .is_some_and(|symbol| symbol.as_str().ends_with("#Child"))
        );
        let known = read_edges_of(&server, "known").await?;
        assert!(
            kinds(&known, "known")?
                .iter()
                .any(|(kind, to)| kind == "reads" && to.ends_with("#limit")),
            "{known:#?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn local_targets_bind_their_owner_with_each_scope() -> TestResult {
        let body = "export function run() { const first = () => 1; const second = () => 2; return first() + second(); }\n";
        let (_directory, server) = edge_server(body).await?;
        let answer = read_edges_of(&server, "run").await?;
        let candidate = only_candidate(&answer, "run")?;
        let scopes = calls(candidate)
            .into_iter()
            .filter(|edge| edge.to.as_str().ends_with("#run"))
            .flat_map(|edge| &edge.entries)
            .filter_map(|entry| entry.target_binding.as_ref()?.range.clone())
            .map(|range| {
                let (start, end) = (usize::try_from(range.start)?, usize::try_from(range.end)?);
                Ok(body[start..end].to_owned())
            })
            .collect::<Result<std::collections::BTreeSet<_>, std::num::TryFromIntError>>()?;
        assert_eq!(scopes.len(), 2, "{candidate:#?}");
        assert!(
            scopes.iter().any(|scope| scope.contains("first")),
            "{scopes:?}"
        );
        assert!(
            scopes.iter().any(|scope| scope.contains("second")),
            "{scopes:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn candidate_edges_keep_each_call() -> TestResult {
        let (_directory, server) = edge_server(
            "export function helper() { return 1; }\nexport function known() { return helper() + helper(); }\nexport function caller() { return known(); }\n",
        )
        .await?;
        let answer = read_edges_of(&server, "known").await?;
        let candidate = only_candidate(&answer, "known")?;
        let helper = calls(candidate)
            .into_iter()
            .filter(|edge| edge.to.as_str().ends_with("#helper"))
            .collect::<Vec<_>>();
        let [helper] = helper.as_slice() else {
            return Err(format!("one edge to helper: {candidate:#?}").into());
        };
        assert_eq!(helper.kind.0, "calls");
        assert_eq!(helper.kinds, [rift_protocol::read::EdgeKind::Calls]);
        assert_eq!(
            helper.providers,
            std::collections::BTreeSet::from([rift_protocol::read::EdgeProvider::Static])
        );
        assert_eq!(helper.entries.len(), 2, "two calls are two occurrences");
        assert!(
            helper
                .entries
                .iter()
                .all(|entry| entry.target_source.is_some())
        );
        assert!(helper.from_symbol.is_none());
        let caller = candidate
            .edges
            .iter()
            .find(|edge| {
                edge.from_symbol
                    .as_ref()
                    .is_some_and(|symbol| symbol.as_str().ends_with("#caller"))
            })
            .ok_or("incoming edge from caller")?;
        assert!(caller.to.as_str().ends_with("#known"));

        let absent = read_edges_of(&server, "known_absent").await?;
        assert!(
            matches!(
                absent.symbols.as_slice(),
                [rift_protocol::mcp_edges::SymbolEdgesResult::Candidates { candidates, .. }]
                    if candidates.is_empty()
            ),
            "{absent:#?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn each_direction_lists_every_neighbour_and_an_unused_symbol_keeps_its_module()
    -> TestResult {
        use rift_protocol::read::TraversalDirection;
        use std::fmt::Write as _;

        let mut source = String::new();
        for index in 0..6 {
            writeln!(
                source,
                "export function leaf{index}() {{ return {index}; }}"
            )?;
        }
        source.push_str(
            "export function hub() { return leaf0() + leaf1() + leaf2() + leaf3() + leaf4() + leaf5(); }\n",
        );
        for index in 0..6 {
            writeln!(
                source,
                "export function caller{index}() {{ return hub(); }}"
            )?;
        }
        source.push_str("export function lonely() { return 0; }\n");
        let (_directory, server) = edge_server(&source).await?;
        for direction in [TraversalDirection::In, TraversalDirection::Out] {
            let params: EdgesParams = serde_json::from_value(json!({
                "fqdn": "rift://symbol/typescript/index#hub", "direction": direction, "max_results": 100
            }))?;
            let answer = server.read_edges(params).await?.0;
            let candidate = only_candidate(&answer, "hub")?;
            assert_eq!(calls(candidate).len(), 6, "{candidate:#?}");
            for index in 0..6 {
                let neighbour = match direction {
                    TraversalDirection::In => format!("#caller{index}"),
                    TraversalDirection::Out => format!("#leaf{index}"),
                };
                assert!(
                    candidate.edges.iter().any(|edge| {
                        let end = match direction {
                            TraversalDirection::In => edge.from_symbol.as_ref(),
                            TraversalDirection::Out => Some(&edge.to),
                        };
                        end.is_some_and(|end| end.as_str().ends_with(&neighbour))
                    }),
                    "{candidate:#?}"
                );
            }
        }
        let lonely = read_edges_of(&server, "lonely").await?;
        let candidate = only_candidate(&lonely, "lonely")?;
        let owners = candidate
            .edges
            .iter()
            .map(|edge| edge.from_symbol.as_ref().map(ToString::to_string))
            .collect::<Vec<_>>();
        assert_eq!(
            owners,
            [Some("rift://symbol/typescript/index".to_owned())],
            "only its module reaches an unused symbol: {candidate:#?}"
        );
        assert_eq!(candidate.sources.len(), 1);
        Ok(())
    }

    /// Data files beside the code hold no calls and leave its occurrences published.
    #[tokio::test]
    async fn python_calls_publish_beside_a_pyproject_manifest() -> TestResult {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "")?;
        std::fs::write(
            directory.path().join("pyproject.toml"),
            "[project]\nname = \"beacon\"\nversion = \"1.0.0\"\n",
        )?;
        std::fs::write(
            directory.path().join("main.py"),
            "def helper():\n    return 1\n\ndef known():\n    return helper()\n",
        )?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        let params: EdgesParams =
            serde_json::from_value(json!({"fqdn": "rift://symbol/python/main#known"}))?;
        let answer = server.read_edges(params).await?.0;
        let candidate = only_candidate(&answer, "known")?;
        assert!(
            candidate
                .edges
                .iter()
                .any(|edge| edge.to.as_str().ends_with("#helper")),
            "{candidate:#?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn nested_calls_stay_distinct_and_module_scope_calls_belong_to_the_module() -> TestResult
    {
        let body = "export function f(x?: number) { return 1; }\nexport function g() { return f(f()); }\nf();\n";
        let (_directory, server) = edge_server(body).await?;
        let outgoing = read_edges_of(&server, "g").await?;
        let candidate = only_candidate(&outgoing, "g")?;
        let outgoing_calls = calls(candidate);
        let [edge] = outgoing_calls.as_slice() else {
            return Err(format!("one call edge to f: {candidate:#?}").into());
        };
        assert!(edge.to.as_str().ends_with("#f"));
        let ranges = edge
            .entries
            .iter()
            .map(|entry| entry.range.clone().ok_or("occurrence range"))
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(ranges.len(), 2, "{edge:#?}");
        let outer = &body[usize::try_from(ranges[0].start)?..usize::try_from(ranges[0].end)?];
        let inner = &body[usize::try_from(ranges[1].start)?..usize::try_from(ranges[1].end)?];
        assert_eq!((outer, inner), ("f(f())", "f()"));
        let incoming = read_edges_of(&server, "f").await?;
        let candidate = only_candidate(&incoming, "f")?;
        let callers = calls(candidate)
            .iter()
            .map(|edge| {
                (
                    edge.from_symbol.as_ref().map(ToString::to_string),
                    edge.entries.len(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            callers,
            [
                (Some("rift://symbol/typescript/index".to_owned()), 1),
                (Some("rift://symbol/typescript/index#g".to_owned()), 2)
            ],
            "the module owns its module-scope call: {candidate:#?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn contributions_answer_one_entry_per_symbol_in_request_order() -> TestResult {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "")?;
        std::fs::write(
            directory.path().join("index.ts"),
            "export function parse() { return 1; }\nexport function load() { return parse(); }\n",
        )?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        let id = |name: &str| format!("rift://symbol/typescript/index#{name}");
        let one: SymbolsParams = serde_json::from_value(json!({"fqdn":id("load")}))?;
        let listed: SymbolsParams = serde_json::from_value(json!({"fqdn":[id("load")]}))?;
        assert_eq!(one, listed);
        let params: SymbolsParams =
            serde_json::from_value(json!({"fqdn":[id("load"),id("absent"),id("parse")]}))?;
        let answer = server.read_symbols(params.clone()).await?.0;
        assert!(answer.is_valid_for_request(&params));
        let counts = answer
            .symbols
            .iter()
            .map(|entry| match entry {
                SymbolCandidatesResult::Candidates { candidates, .. } => candidates.len(),
                SymbolCandidatesResult::Unavailable { .. } => usize::MAX,
            })
            .collect::<Vec<_>>();
        assert_eq!(counts, [1, 0, 1]);
        Ok(())
    }

    /// The symbol steps of each flow `answer` lists, and whether it logged a walk warning.
    fn flow_steps(answer: &FlowsToolResult) -> TestResult<(Vec<Vec<String>>, bool)> {
        let FlowsToolResult::Flows {
            flows, warnings, ..
        } = answer
        else {
            return Err(format!("the walk must find a flow: {answer:#?}").into());
        };
        let steps = flows
            .iter()
            .map(|flow| {
                flow.steps
                    .iter()
                    .map(|step| step.symbol.as_str().to_owned())
                    .collect()
            })
            .collect();
        Ok((steps, warnings.is_empty()))
    }

    /// Whether `answer` reports `reason`.
    fn unavailable(answer: &FlowsToolResult, reason: SymbolUnavailableReason) -> bool {
        matches!(answer, FlowsToolResult::Unavailable { reason: answered, .. } if *answered == reason)
    }

    #[tokio::test]
    async fn flows_lead_from_the_first_caller_to_the_last_callee() -> TestResult {
        let (_directory, server) = edge_server(
            "export function parse() { return 1; }\nexport function load() { return parse(); }\nexport function main() { return load(); }\n",
        )
        .await?;
        let id = |name: &str| format!("rift://symbol/typescript/index#{name}");
        let params: FlowsToolParams =
            serde_json::from_value(json!({"from": id("main"), "to": id("parse")}))?;
        let Json(answer) = server.read_flows(params.clone()).await?;
        let (steps, complete) = flow_steps(&answer)?;
        assert!(!steps.is_empty());
        assert!(
            steps
                .iter()
                .all(|steps| *steps == vec![id("main"), id("load"), id("parse")])
        );
        assert!(complete, "{answer:#?}");
        let reversed: FlowsToolParams =
            serde_json::from_value(json!({"from": id("parse"), "to": id("main")}))?;
        let Json(answer) = server.read_flows(reversed).await?;
        assert!(
            unavailable(&answer, SymbolUnavailableReason::NoResultsFound),
            "{answer:#?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn flow_pages_continue_over_the_same_publication() -> TestResult {
        let (_directory, server) = edge_server(
            "export function leaf() { return 1; }\nexport function a() { return leaf(); }\nexport function b() { return leaf(); }\nexport function main() { a(); b(); }\n",
        ).await?;
        let mut params: FlowsToolParams = serde_json::from_value(json!({
            "from": "rift://symbol/typescript/index#main", "to": "rift://symbol/typescript/index#leaf", "max_results": 32
        }))?;
        let Json(full) = server.read_flows(params.clone()).await?;
        let FlowsToolResult::Flows {
            flows: full,
            revision,
            next_cursor,
            ..
        } = full
        else {
            return Err("full flow set".into());
        };
        assert!(next_cursor.is_none());
        assert!(u64::try_from(full.len())? < params.max_results);
        assert!(!full.is_empty());
        params.revision = Some(revision);
        let mut first_cursor = None;
        for size in [1, 2] {
            params.max_results = size;
            params.cursor = None;
            let mut collected = Vec::new();
            for _ in 0..=full.len() {
                let Json(page) = server.read_flows(params.clone()).await?;
                let FlowsToolResult::Flows {
                    flows, next_cursor, ..
                } = page
                else {
                    return Err("flow page continues".into());
                };
                assert!(u64::try_from(flows.len())? <= size);
                assert!(flows.iter().all(|flow| !collected.contains(flow)));
                let end = collected.len() + flows.len();
                assert_eq!(flows, full[collected.len()..end]);
                collected.extend(flows);
                first_cursor = first_cursor.or_else(|| next_cursor.clone());
                params.cursor = next_cursor;
                if params.cursor.is_none() {
                    break;
                }
            }
            assert!(params.cursor.is_none(), "enumeration ends");
            assert_eq!(collected, full);
        }
        params.cursor = Some(first_cursor.ok_or("first page has a continuation")?);
        std::mem::swap(&mut params.from, &mut params.to);
        let Json(refused) = server.read_flows(params).await?;
        assert!(unavailable(&refused, SymbolUnavailableReason::Selection));
        Ok(())
    }

    #[tokio::test]
    async fn a_source_endpoint_selects_only_an_exact_contribution() -> TestResult {
        let body =
            "export function leaf() { return 1; }\nexport function main() { return leaf(); }\n";
        let (_directory, server) = edge_server(body).await?;
        let edges = read_edges_of(&server, "main").await?;
        let source = only_candidate(&edges, "main")?
            .sources
            .first()
            .ok_or("main has a source")?
            .clone();
        let leaf = json!({"fqdn": "rift://symbol/typescript/index#leaf"});
        let params: FlowsToolParams =
            serde_json::from_value(json!({"from": source.to_string(), "to": leaf}))?;
        let Json(answer) = server.read_flows(params).await?;
        let (steps, _) = flow_steps(&answer)?;
        assert!(!steps.is_empty(), "{answer:#?}");
        assert!(
            steps.iter().all(|steps| *steps
                == vec![
                    "rift://symbol/typescript/index#main",
                    "rift://symbol/typescript/index#leaf"
                ]),
            "{answer:#?}"
        );
        let call = body.find("return leaf()").ok_or("the call")?;
        let scope = format!(
            "rift://source?namespace=local&path=index.ts#{call}-{}",
            call + "return leaf()".len()
        );
        let statement: FlowsToolParams =
            serde_json::from_value(json!({"from": scope, "to": leaf}))?;
        let Json(answer) = server.read_flows(statement).await?;
        assert!(
            unavailable(&answer, SymbolUnavailableReason::NoResultsFound),
            "a statement range records no callable scope: {answer:#?}"
        );
        let leaf_source = only_candidate(&read_edges_of(&server, "leaf").await?, "leaf")?
            .sources
            .first()
            .ok_or("leaf has a source")?
            .to_string();
        let conflicting: FlowsToolParams = serde_json::from_value(json!({
            "from": {"fqdn": "rift://symbol/typescript/index#main", "source": leaf_source},
            "to": leaf
        }))?;
        let Json(answer) = server.read_flows(conflicting).await?;
        assert!(
            unavailable(&answer, SymbolUnavailableReason::Selection),
            "a source of another symbol conflicts: {answer:#?}"
        );
        let unknown: FlowsToolParams = serde_json::from_value(json!({
            "from": "rift://source?namespace=local&path=missing.ts#0-4",
            "to": "rift://symbol/typescript/index#leaf"
        }))?;
        let Json(answer) = server.read_flows(unknown).await?;
        assert!(
            unavailable(&answer, SymbolUnavailableReason::NoResultsFound),
            "{answer:#?}"
        );
        let absent: FlowsToolParams = serde_json::from_value(json!({
            "from": "rift://symbol/typescript/index#main",
            "to": "rift://symbol/typescript/index#absent"
        }))?;
        let Json(answer) = server.read_flows(absent).await?;
        assert!(
            unavailable(&answer, SymbolUnavailableReason::NoResultsFound),
            "{answer:#?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn flows_during_preparation_fail_once_the_readiness_timeout_ends() -> TestResult {
        let (_directory, server) = edge_server(
            "export function leaf() { return 1; }\nexport function caller() { return leaf(); }\n",
        )
        .await?;
        let params: FlowsToolParams = serde_json::from_value(json!({
            "from": "rift://symbol/typescript/index#caller",
            "to": "rift://symbol/typescript/index#leaf"
        }))?;
        assert!(
            !flow_steps(&server.read_flows(params.clone()).await?.0)?
                .0
                .is_empty()
        );
        server.publish_preparing_fixture().await?;
        let Err(ToolFailure::Registered(failure, _)) = server.read_flows(params).await else {
            return Err("preparation must fail after the readiness timeout".into());
        };
        assert_eq!(
            failure.registered().slug(),
            errors::server::read_unavailable::SLUG
        );
        Ok(())
    }

    #[tokio::test]
    async fn exact_source_of_a_git_revision_uses_committed_bytes() -> TestResult {
        let directory = tempfile::tempdir()?;
        rift_history::fixture::init(directory.path());
        crate::server::hermetic_workspace(directory.path(), "")?;
        let path = directory.path().join("index.ts");
        std::fs::write(&path, "export function known() { return 1; }\n")?;
        rift_history::fixture::commit_all(directory.path(), "introduce known");
        std::fs::write(&path, "export function known() { return 2; }\n")?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        let params = serde_json::from_value(json!({
            "fqdn": request()?.fqdn, "revision": "rift://revision/git/HEAD"
        }))?;
        let SymbolCandidatesResult::Candidates { candidates, .. } =
            read_one(&server, params).await?
        else {
            return Err("the committed function is found".into());
        };
        let source = &candidates[0].sources[0].uri;
        let commit = source.selector("revision").ok_or("commit pin")?;
        assert_eq!(commit.len(), 40);
        assert_eq!(
            source.range().ok_or("committed range")?.start,
            "export ".len() as u64
        );
        let resource = server.read_source_resource(&source.to_string()).await?;
        let [rmcp::model::ResourceContents::TextResourceContents { text, .. }] =
            resource.contents.as_slice()
        else {
            return Err("committed source bytes".into());
        };
        assert_eq!(text, "function known() { return 1; }");
        Ok(())
    }

    #[tokio::test]
    async fn an_exact_read_during_preparation_fails_after_the_readiness_timeout() -> TestResult {
        let (_directory, assembled) = crate::server::tests::starting_fixture().await?;
        let Err(ToolFailure::Registered(failure, _)) =
            read_one(&assembled.server, request()?).await
        else {
            return Err("a read during preparation fails once the readiness timeout ends".into());
        };
        assert_eq!(failure.slug(), errors::server::read_unavailable::SLUG);
        Ok(())
    }

    #[tokio::test]
    async fn exact_symbol_waiting_for_capture_capacity_observes_cancellation() -> TestResult {
        let (_directory, mut server) = fixture().await?;
        server.blocking = BlockingExecutor::isolated(1, 1_000);
        let pool = server.blocking.clone();
        let (started, admitted) = tokio::sync::oneshot::channel();
        let (release, held) = std::sync::mpsc::sync_channel(0);
        let task = tokio::spawn(async move {
            pool.run("hold exact symbol capture permit", move || {
                let _ = started.send(());
                let _ = held.recv_timeout(Duration::from_secs(2));
                Ok(())
            })
            .await
        });
        admitted.await?;

        let mut pending = Box::pin(server.read_symbols(request()?));
        poll_fn(|context| {
            assert!(pending.as_mut().poll(context).is_pending());
            Poll::Ready(())
        })
        .await;
        server.validation.cancellation.cancel();
        let result = tokio::time::timeout(Duration::from_secs(1), pending).await;
        let _ = release.send(());
        task.await??;
        let Err(ToolFailure::Registered(failure, _)) = result? else {
            return Err("a cancelled capture must refuse the exact read".into());
        };
        assert_eq!(
            failure.registered().slug(),
            errors::server::read_cancelled::SLUG
        );
        Ok(())
    }
}
