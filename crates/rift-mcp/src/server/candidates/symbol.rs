use super::RiftMcp;
use super::read_failure;
use crate::output::Json;
use rift_error::{RiftError, errors};
use rift_protocol::identity::{Registry, ReleaseOrigin, SymbolFqdn, SymbolNamespace};
use rift_protocol::mcp_edges::{EdgesParams, EdgesResult, SymbolEdges};
use rift_protocol::mcp_flows::{FLOWS_MAX_RESULTS, FlowsParams, FlowsResult};
use rift_protocol::mcp_symbol::{SymbolsParams, SymbolsResult};
use rift_protocol::read::SymbolInclude;
use rift_protocol::symbol_read::{ExactSymbolResult, ExactSymbolsParams, SymbolUnavailableReason};

mod projections;
mod release;

impl RiftMcp {
    /// Reads selected candidates from one accepted local publication.
    pub(in crate::server) async fn read_symbols(
        &self,
        mut params: SymbolsParams,
    ) -> Result<Json<SymbolsResult>, super::ToolFailure> {
        self.under_one_deadline(Box::pin(async {
            let owner = params
                .source
                .as_ref()
                .map(release::release_owner)
                .transpose()
                .map_err(read_failure)?
                .flatten();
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
        let Some(source) = params.source.as_ref() else {
            return Err(unavailable_release());
        };
        let (mut registry, mut revision) =
            release::source_release(owner, source, params.revision.as_ref())
                .map_err(read_failure)?;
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
            owner,
            &mut registry,
            &mut revision,
        )
        .map_err(read_failure)?;
        let exact = release::exact_request(
            params.fqdn.as_slice(),
            owner,
            source,
            registry,
            revision.clone(),
        )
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

    async fn symbols_in_publication(
        &self,
        resolved: &super::super::ResolvedWorkspace,
        params: SymbolsParams,
    ) -> Result<Json<SymbolsResult>, super::ToolFailure> {
        self.current_tree_read(resolved, move |reads| candidate_read(reads, &params))
            .await
    }

    /// Reads the edges of each requested symbol from one selected revision, in request order,
    /// under one request deadline. The package and runtime symbols that read one release go
    /// to the global API together: one exact read establishes each symbol's release and
    /// presence, then one edge read per direction lists the edges of every found symbol. In a
    /// list of several, a failed global read is the unavailable entry of each of its symbols;
    /// a refused project read, or the failed read of a list of one, refuses the request.
    pub(in crate::server) async fn read_edges(
        &self,
        params: EdgesParams,
    ) -> Result<Json<EdgesResult>, super::ToolFailure> {
        let registry = params.registry.map(Registry::from);
        let several = params.fqdn.as_slice().len() > 1;
        self.under_one_deadline(Box::pin(async {
            let mut symbols: Vec<Option<SymbolEdges>> = vec![None; params.fqdn.as_slice().len()];
            let lists = self
                .release_lists(
                    "edges",
                    &params.fqdn,
                    registry.as_ref(),
                    params.revision.as_ref(),
                )
                .await?;
            for group in lists.iter().flat_map(|lists| &lists.groups) {
                let Some(lists) = &lists else { break };
                match Box::pin(release_group_edges(lists, group)).await {
                    Ok(entries) => {
                        for ((position, _), entry) in group.ids.iter().zip(entries) {
                            symbols[*position] = Some(entry);
                        }
                    }
                    Err(_) if several => {
                        for (position, id) in &group.ids {
                            symbols[*position] = Some(SymbolEdges::unavailable(
                                id.clone(),
                                SymbolUnavailableReason::ReadFailed,
                            ));
                        }
                    }
                    Err(failure) => return Err(failure),
                }
            }
            if let Some(lists) = &lists {
                lists.warn_pending(&mut symbols);
            }
            for (slot, id) in symbols.iter_mut().zip(&params.fqdn) {
                if slot.is_none() {
                    *slot = Some(Box::pin(self.symbol_edges(&params, id)).await?);
                }
            }
            Ok(Json(EdgesResult {
                symbols: symbols.into_iter().flatten().collect(),
            }))
        }))
        .await
    }

    /// Groups the package and runtime symbols of `fqdns` by the release each reads: the
    /// registry and revision the request names, else those the workspace pins. `None` when
    /// `fqdns` names no package or runtime symbol.
    pub(in crate::server) async fn release_lists(
        &self,
        operation: &'static str,
        fqdns: &rift_protocol::symbol_read::SymbolFqdns,
        registry: Option<&rift_protocol::identity::Registry>,
        revision: Option<&rift_protocol::revision::Revision>,
    ) -> Result<Option<ReleaseLists>, super::ToolFailure> {
        let mut owners = Vec::new();
        for (position, fqdn) in fqdns.iter().enumerate() {
            let owner = fqdn.namespace();
            if matches!(
                owner,
                SymbolNamespace::Package { .. } | SymbolNamespace::Runtime { .. }
            ) {
                owners.push((position, fqdn.clone(), owner));
            }
        }
        if owners.is_empty() {
            return Ok(None);
        }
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
        let mut groups: Vec<ReleaseGroup> = Vec::new();
        for (position, id, owner) in owners {
            let mut registry = registry.cloned();
            let mut revision = revision.cloned();
            select_package_release(
                &configuration.registries,
                resolved.published.reads.dependency_context(),
                &owner,
                &mut registry,
                &mut revision,
            )
            .map_err(read_failure)?;
            match groups
                .iter_mut()
                .find(|group| group.registry == registry && group.revision == revision)
            {
                Some(group) => group.ids.push((position, id)),
                None => groups.push(ReleaseGroup {
                    registry,
                    revision,
                    ids: vec![(position, id)],
                }),
            }
        }
        let client =
            within_deadline(deadline, operation, self.global.client(&configuration)).await?;
        Ok(Some(ReleaseLists {
            client,
            deadline,
            groups,
            context_pending: resolved.context_pending.clone(),
        }))
    }

    /// Reads the edges of one project symbol from the tree the request selects.
    async fn symbol_edges(
        &self,
        params: &EdgesParams,
        id: &SymbolFqdn,
    ) -> Result<SymbolEdges, super::ToolFailure> {
        let revision = params.revision.clone();
        let git = revision
            .as_ref()
            .and_then(rift_protocol::revision::Revision::git_revision);
        let id = id.clone();
        let Json(edges) = self
            .read_at(git, move |reads| {
                projections::project_symbol_edges(reads, &id, revision.as_ref())
            })
            .await?;
        Ok(edges)
    }

    /// Reads the flows from `params.from` to `params.to`: a project pair from the served tree,
    /// a package or runtime pair from the global API at its selected release.
    pub(in crate::server) async fn read_flows(
        &self,
        mut params: FlowsParams,
    ) -> Result<Json<FlowsResult>, super::ToolFailure> {
        if !(1..=FLOWS_MAX_RESULTS).contains(&params.max_results) {
            return Err(read_failure(
                errors::server::read_invalid()
                    .field("max_results")
                    .violation(format!("a flows read lists 1 to {FLOWS_MAX_RESULTS} flows"))
                    .error(),
            ));
        }
        let from = SymbolFqdn::parse(params.from.as_str()).map_err(read_failure)?;
        let to = SymbolFqdn::parse(params.to.as_str()).map_err(read_failure)?;
        if from.namespace() != to.namespace() {
            return Err(read_failure(
                errors::server::read_invalid()
                    .field("to")
                    .violation("a flow joins symbols of one owner")
                    .error(),
            ));
        }
        if !matches!(
            from.namespace(),
            SymbolNamespace::Package { .. } | SymbolNamespace::Runtime { .. }
        ) {
            return Box::pin(self.local_flows(&params)).await.map(Json);
        }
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
            &from.namespace(),
            &mut params.registry,
            &mut params.revision,
        )
        .map_err(read_failure)?;
        let client = within_deadline(deadline, "flows", self.global.client(&configuration)).await?;
        let mut flows = within_deadline(deadline, "flows", client.flows(&params)).await?;
        flows.warnings.extend(resolved.context_pending.clone());
        Ok(Json(flows))
    }
}

async fn release_symbol_pages(
    client: &rift_cloud_client::GlobalClient,
    deadline: crate::server::RequestDeadline,
    exact: &ExactSymbolsParams,
    identity: &SymbolFqdn,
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

/// The global client of one list read and its package and runtime symbols grouped by
/// release, under the list's one deadline.
pub(in crate::server) struct ReleaseLists {
    pub(in crate::server) client: rift_cloud_client::GlobalClient,
    pub(in crate::server) deadline: crate::server::RequestDeadline,
    pub(in crate::server) groups: Vec<ReleaseGroup>,
    /// The `dependency_context_pending` warning of a list whose releases were selected
    /// while the workspace's dependency context was still being read.
    pub(in crate::server) context_pending: Option<super::ReadWarning>,
}

impl ReleaseLists {
    fn read<'read>(
        &'read self,
        publication: &'read rift_protocol::context::PublicationEvidence,
    ) -> projections::ReleaseRead<'read> {
        projections::ReleaseRead {
            client: &self.client,
            deadline: self.deadline,
            publication,
        }
    }

    /// Adds the pending context warning of this list to the entry of each of its symbols,
    /// so no entry names a release selected without the workspace's versions silently.
    pub(in crate::server) fn warn_pending<A: super::ReadAnswer>(&self, entries: &mut [Option<A>]) {
        let Some(warning) = &self.context_pending else {
            return;
        };
        for (position, _) in self.groups.iter().flat_map(|group| &group.ids) {
            if let Some(entry) = entries.get_mut(*position).and_then(Option::as_mut) {
                entry.warnings_mut().push(warning.clone());
            }
        }
    }
}

/// The package and runtime symbols of one list that read one release, each with its position
/// in the list.
pub(in crate::server) struct ReleaseGroup {
    pub(in crate::server) registry: Option<rift_protocol::identity::Registry>,
    pub(in crate::server) revision: Option<rift_protocol::revision::Revision>,
    pub(in crate::server) ids: Vec<(usize, SymbolFqdn)>,
}

impl ReleaseGroup {
    /// The symbols of this group as one request's selector.
    pub(in crate::server) fn symbol_fqdns(
        &self,
    ) -> Result<rift_protocol::symbol_read::SymbolFqdns, super::ToolFailure> {
        rift_protocol::symbol_read::SymbolFqdns::new(
            self.ids.iter().map(|(_, id)| id.clone()).collect(),
        )
        .map_err(|violation| {
            read_failure(
                errors::server::read_invalid()
                    .field("fqdn")
                    .violation(violation.to_string())
                    .error(),
            )
        })
    }
}

/// The edges entry of each symbol of `group`, in group order: one exact read establishes
/// each symbol's release and presence, then one edge read per direction and release lists
/// the edges of every found symbol.
async fn release_group_edges(
    lists: &ReleaseLists,
    group: &ReleaseGroup,
) -> Result<Vec<SymbolEdges>, super::ToolFailure> {
    let exact = ExactSymbolsParams {
        fqdn: group.symbol_fqdns()?,
        registry: group.registry.clone(),
        include: SymbolInclude::default(),
        revision: group.revision.clone(),
        page: 1,
        max_results: 1,
    };
    let answer = within_deadline(
        lists.deadline,
        "edges",
        lists.client.symbols_with_evidence(&exact),
    )
    .await?;
    let mut entries: Vec<Option<SymbolEdges>> = vec![None; group.ids.len()];
    let mut found: Vec<(
        rift_protocol::revision::Revision,
        Option<Registry>,
        Vec<usize>,
    )> = Vec::new();
    for (index, ((_, id), exact)) in group.ids.iter().zip(answer.value.symbols).enumerate() {
        match exact {
            ExactSymbolResult::Found {
                revision, symbol, ..
            } => {
                match found.iter_mut().find(|(release, registry, _)| {
                    *release == revision && *registry == symbol.registry
                }) {
                    Some((_, _, members)) => members.push(index),
                    None => found.push((revision, symbol.registry, vec![index])),
                }
            }
            ExactSymbolResult::Missing {
                revision, origin, ..
            } => {
                entries[index] = Some(SymbolEdges::Missing {
                    fqdn: id.clone(),
                    revision,
                    origin,
                    warnings: Vec::new(),
                });
            }
            ExactSymbolResult::Unavailable {
                revision, reason, ..
            } => {
                entries[index] = Some(SymbolEdges::Unavailable {
                    fqdn: id.clone(),
                    revision,
                    reason,
                    warnings: Vec::new(),
                });
            }
        }
    }
    for (revision, registry, members) in found {
        let ids = rift_protocol::symbol_read::SymbolFqdns::new(
            members
                .iter()
                .map(|index| group.ids[*index].1.clone())
                .collect(),
        )
        .map_err(|violation| {
            read_failure(
                errors::server::read_invalid()
                    .field("fqdn")
                    .violation(violation.to_string())
                    .error(),
            )
        })?;
        let edges = Box::pin(projections::release_symbol_edges(
            lists.read(&answer.evidence),
            &ids,
            &revision,
            registry.as_ref(),
        ))
        .await;
        for (position, index) in members.into_iter().enumerate() {
            let id = group.ids[index].1.clone();
            entries[index] = Some(match &edges {
                Some(edges) => SymbolEdges::Found {
                    fqdn: id,
                    revision: revision.clone(),
                    origin: registry.clone().map(ReleaseOrigin::from),
                    edges: edges[position].clone(),
                    warnings: Vec::new(),
                },
                None => SymbolEdges::Unavailable {
                    fqdn: id,
                    revision: Some(revision.clone()),
                    reason: SymbolUnavailableReason::ReadFailed,
                    warnings: Vec::new(),
                },
            });
        }
    }
    Ok(entries.into_iter().flatten().collect())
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

impl super::ReadAnswer for FlowsResult {
    fn warnings_mut(&mut self) -> &mut Vec<super::ReadWarning> {
        &mut self.warnings
    }
}

impl super::ReadAnswer for SymbolEdges {
    fn warnings_mut(&mut self) -> &mut Vec<super::ReadWarning> {
        SymbolEdges::warnings_mut(self)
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
    use rift_protocol::{
        identity::{SourceAddress, SourceNamespace},
        revision::RevisionPoint,
        symbol_read::{SymbolCandidatesResult, SymbolUnavailableReason},
    };
    let served = reads.served_revision()?;
    let context = reads.local_context()?;
    let symbols = params
        .fqdn
        .iter()
        .map(|fqdn| {
            let mut request = params.candidate(fqdn);
            if let Some(source) = &request.source
                && source.namespace() == SourceNamespace::Local
            {
                let selected = source_revision(Some(source))?;
                if selected.is_some()
                    && selected != params.revision
                    && selected.as_ref() != Some(&served)
                {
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
                        return Ok(SymbolCandidatesResult::unavailable(
                            &request, SymbolUnavailableReason::Selection,
                        ));
                    }
                }
                let mut normalized =
                    SourceAddress::builder(SourceNamespace::Local, source.target().clone());
                for key in ["project", "worktree", "submodule", "cached", "profile"] {
                    if let Some(value) = source.selector(key) {
                        let value = if key == "worktree"
                            && reads.workspace_index().root().to_str() == Some(value)
                        {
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
                request.source = Some(normalized.build()?);
            }
            reads.symbol_candidates(&request, &context)
        })
        .collect::<Result<Vec<_>, RiftError>>()?;
    Ok(SymbolsResult {
        revision: served,
        symbols,
        warnings: Vec::new(),
    })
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
    fn exact_reads_use_the_configured_registry_when_unselected() -> TestResult {
        use rift_protocol::configuration::RegistryConfiguration;
        use rift_protocol::identity::Registry;

        let package = SymbolFqdn::parse("rift://symbol/npm/example/~/typescript/example#parse")?;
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
                &package.namespace(),
                &mut registry,
                &mut revision,
            )?;
            assert_eq!(registry, Some(expected));
            assert!(revision.is_none());
        }
        Ok(())
    }

    /// The one entry a single-symbol request answers.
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

    #[tokio::test]
    async fn symbol_edges_are_unique_in_both_directions_and_leave_the_symbol_read() -> TestResult {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "")?;
        std::fs::write(
            directory.path().join("index.ts"),
            "export function helper() { return 1; }\nexport function known() { return helper() + helper(); }\nexport function caller() { return known(); }\n",
        )?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        let refused = serde_json::from_value::<SymbolsParams>(json!({
            "fqdn": "rift://symbol/local/~/typescript/@file/index.ts#known", "include": ["edges"]
        }));
        assert!(refused.is_err(), "the symbol read names no edges section");
        let params: EdgesParams = serde_json::from_value(
            json!({"fqdn": "rift://symbol/local/~/typescript/@file/index.ts#known"}),
        )?;
        let Json(mut answer) = server.read_edges(params).await?;
        let entry = answer.symbols.remove(0);
        assert!(answer.symbols.is_empty());
        assert_eq!(
            entry.fqdn(),
            &SymbolFqdn::parse("rift://symbol/local/~/typescript/@file/index.ts#known")?
        );
        assert!(matches!(entry, SymbolEdges::Found { .. }), "{entry:#?}");
        let edges = entry.edges();
        let absent = format!(
            "{}_absent",
            "rift://symbol/local/~/typescript/@file/index.ts#known"
        );
        let params: EdgesParams = serde_json::from_value(json!({"fqdn": absent}))?;
        let Json(missing) = server.read_edges(params).await?;
        assert!(
            matches!(missing.symbols.as_slice(), [SymbolEdges::Missing { .. }]),
            "{missing:#?}"
        );
        assert_eq!(
            edges
                .iter()
                .filter(|edge| edge.kind.0 == "calls" && edge.symbol.as_str().ends_with("#helper"))
                .count(),
            1,
            "repeated calls share a target and kind: {edges:#?}"
        );
        assert!(
            edges.iter().any(|edge| edge.kind.0 == "calls"
                && edge.direction == rift_protocol::read::TraversalDirection::In
                && edge.symbol.as_str().ends_with("#caller")),
            "{edges:#?}"
        );

        let result = read_one(&server, request()?).await?;
        let wire = serde_json::to_value(result)?;
        assert_eq!(
            wire["candidates"][0]["sources"]
                .as_array()
                .ok_or("sources")?
                .len(),
            1
        );
        assert!(wire["candidates"][0].get("edges").is_none());
        Ok(())
    }

    #[tokio::test]
    async fn each_contribution_lists_five_edges_per_direction_with_totals() -> TestResult {
        use rift_protocol::read::TraversalDirection;
        use std::fmt::Write as _;

        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "")?;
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
        std::fs::write(directory.path().join("index.ts"), source)?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        for name in ["hub", "lonely"] {
            let params: EdgesParams = serde_json::from_value(
                json!({"fqdn":format!("rift://symbol/local/~/typescript/@file/index.ts#{name}")}),
            )?;
            let answer = server.read_edges(params).await?.0;
            let [entry] = answer.symbols.as_slice() else {
                return Err("one edge entry".into());
            };
            if name == "hub" {
                for direction in [TraversalDirection::In, TraversalDirection::Out] {
                    let edges = entry
                        .edges()
                        .iter()
                        .filter(|edge| edge.direction == direction)
                        .collect::<Vec<_>>();
                    assert!(edges.len() > 6, "{edges:?}");
                    for index in 0..6 {
                        let target = match direction {
                            TraversalDirection::In => format!("#caller{index}"),
                            TraversalDirection::Out => format!("#leaf{index}"),
                        };
                        assert!(
                            edges
                                .iter()
                                .any(|edge| edge.symbol.as_str().ends_with(&target)),
                            "{edges:?}"
                        );
                    }
                }
            } else {
                assert!(!entry.edges().iter().any(|edge| edge.kind.0 == "calls"));
            }
        }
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

    #[tokio::test]
    async fn flows_lead_from_the_first_caller_to_the_last_callee() -> TestResult {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "")?;
        std::fs::write(
            directory.path().join("index.ts"),
            "export function parse() { return 1; }\nexport function load() { return parse(); }\nexport function main() { return load(); }\n",
        )?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        let id = |name: &str| format!("rift://symbol/local/~/typescript/@file/index.ts#{name}");
        let params: FlowsParams =
            serde_json::from_value(json!({"from": id("main"), "to": id("parse")}))?;
        let Json(answer) = server.read_flows(params.clone()).await?;
        assert!(answer.is_valid_for_request(&params), "{answer:#?}");
        let steps = answer
            .flows
            .iter()
            .map(|flow| {
                flow.steps
                    .iter()
                    .map(|step| step.symbol.as_str().to_owned())
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            steps,
            vec![vec![id("main"), id("load"), id("parse")]],
            "{answer:#?}"
        );
        let reversed: FlowsParams =
            serde_json::from_value(json!({"from": id("parse"), "to": id("main")}))?;
        assert!(server.read_flows(reversed).await?.0.flows.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn flows_during_preparation_fail_once_the_readiness_timeout_ends() -> TestResult {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(
            directory.path(),
            "[server]\nreadiness_timeout = \"1s\"\n",
        )?;
        std::fs::write(
            directory.path().join("index.ts"),
            "export function leaf() { return 1; }\nexport function caller() { return leaf(); }\n",
        )?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        let params: FlowsParams = serde_json::from_value(json!({
            "from": "rift://symbol/local/~/typescript/@file/index.ts#caller",
            "to": "rift://symbol/local/~/typescript/@file/index.ts#leaf"
        }))?;
        assert_eq!(server.read_flows(params.clone()).await?.0.flows.len(), 1);
        server.publish_preparing_fixture().await?;
        let Err(ToolFailure::Registered(failure, _)) = server.read_flows(params).await else {
            return Err("preparation must fail the walk, never answer no flow".into());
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
