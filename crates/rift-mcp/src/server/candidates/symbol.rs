use super::RiftMcp;
use super::read_failure;
use crate::output::Json;
use rift_error::{RiftError, errors};
use rift_protocol::identity::{Registry, ReleaseOrigin, SymbolFqdn, SymbolNamespace};
use rift_protocol::mcp_edges::{EdgesParams, EdgesResult, SymbolEdges};
use rift_protocol::mcp_flows::{FLOWS_MAX_RESULTS, FlowsParams, FlowsResult};
use rift_protocol::mcp_symbol::{SymbolResult, SymbolSections, SymbolsParams, SymbolsResult};
use rift_protocol::read::SymbolInclude;
use rift_protocol::symbol_read::{
    ExactSymbolParams, ExactSymbolResult, ExactSymbolsParams, SymbolUnavailableReason,
};

mod projections;

pub(in crate::server) use projections::project_facets;

impl RiftMcp {
    /// Reads each requested symbol and its requested sections from one selected revision, in
    /// request order, under one request deadline. The package and runtime symbols that read
    /// one release go to the global API in one request. In a list of several, a failed global
    /// read is the unavailable answer of each of its symbols; a refused project read, or the
    /// failed read of a list of one, refuses the request.
    pub(in crate::server) async fn read_symbols(
        &self,
        params: SymbolsParams,
    ) -> Result<Json<SymbolsResult>, super::ToolFailure> {
        let sections = params.selection();
        let registry = params.registry.map(Registry::from);
        let several = params.fqdn.as_slice().len() > 1;
        self.under_one_deadline(Box::pin(async {
            let mut symbols: Vec<Option<SymbolResult>> = vec![None; params.fqdn.as_slice().len()];
            let lists = self
                .release_lists(
                    "symbols",
                    &params.fqdn,
                    registry.as_ref(),
                    params.revision.as_ref(),
                )
                .await?;
            for group in lists.iter().flat_map(|lists| &lists.groups) {
                let Some(lists) = &lists else { break };
                let mut request =
                    ExactSymbolsParams::from(params.exact(&group.ids[0].1, &sections));
                request.fqdn = group.symbol_fqdns()?;
                request.registry.clone_from(&group.registry);
                request.revision.clone_from(&group.revision);
                // The history section cannot refuse an already established symbol.
                request.include.history = false;
                let read = lists.client.symbols_with_available_documentation(&request);
                match within_deadline(lists.deadline, "symbols", read).await {
                    Ok(answer) => {
                        for ((position, id), exact) in group.ids.iter().zip(answer.symbols) {
                            let mut answer = SymbolResult::from_exact(exact, &sections);
                            if let SymbolResult::Found(found) = &mut answer {
                                Box::pin(projections::release_sections(
                                    &lists.client,
                                    lists.deadline,
                                    &sections,
                                    id,
                                    found,
                                ))
                                .await;
                            }
                            symbols[*position] = Some(answer);
                        }
                        let found =
                            symbols
                                .iter_mut()
                                .enumerate()
                                .filter_map(|(position, answer)| match answer {
                                    Some(SymbolResult::Found(found))
                                        if group
                                            .ids
                                            .iter()
                                            .any(|(member, _)| *member == position) =>
                                    {
                                        Some(&mut **found)
                                    }
                                    _ => None,
                                });
                        Box::pin(projections::attach_release_symbol_edges(
                            &lists.client,
                            lists.deadline,
                            found,
                        ))
                        .await;
                    }
                    Err(_) if several => {
                        for (position, id) in &group.ids {
                            symbols[*position] = Some(SymbolResult::Unavailable {
                                fqdn: id.clone(),
                                revision: None,
                                reason: SymbolUnavailableReason::ReadFailed,
                                warnings: Vec::new(),
                            });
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
                    let read =
                        Box::pin(self.read_mcp_symbol(params.exact(id, &sections), &sections));
                    *slot = Some(read.await?.0);
                }
            }
            Ok(Json(SymbolsResult {
                symbols: symbols.into_iter().flatten().collect(),
            }))
        }))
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
            );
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
        );
        let client = within_deadline(deadline, "flows", self.global.client(&configuration)).await?;
        let mut flows = within_deadline(deadline, "flows", client.flows(&params)).await?;
        flows.warnings.extend(resolved.context_pending.clone());
        Ok(Json(flows))
    }

    /// Reads one project symbol and its requested sections from one selected revision.
    pub(in crate::server) async fn read_mcp_symbol(
        &self,
        mut exact: ExactSymbolParams,
        sections: &SymbolSections,
    ) -> Result<Json<SymbolResult>, super::ToolFailure> {
        let sections = sections.clone();
        // The history section cannot refuse an already established symbol.
        exact.include.history = false;
        let git = exact
            .revision
            .as_ref()
            .and_then(rift_protocol::revision::Revision::git_revision);
        if git.is_some() {
            return self
                .read_at(git, move |reads| {
                    projections::project_symbol(reads, &exact, &sections, true, false)
                })
                .await;
        }
        let deadline = self.request_deadline().await;
        let resolved = self
            .published_or_preparing(super::wire::ErrorPhase::Read, deadline)
            .await?;
        let resolved = self.with_known_dependency_context(resolved, deadline).await;
        self.mcp_symbol_in_publication(&resolved, exact, sections)
            .await
    }

    /// Reads an exact symbol from the publication this request already resolved.
    async fn mcp_symbol_in_publication(
        &self,
        resolved: &super::super::ResolvedWorkspace,
        exact: ExactSymbolParams,
        sections: SymbolSections,
    ) -> Result<Json<SymbolResult>, super::ToolFailure> {
        let ready = resolved.published.preparation.is_none();
        let verified_current = resolved.verified_current;
        self.current_tree_read(resolved, true, move |reads| {
            projections::project_symbol(reads, &exact, &sections, ready, verified_current)
        })
        .await
    }

    /// Reads the facets of a package or runtime symbol from the global API, which holds the
    /// facts of that symbol's release.
    pub(in crate::server) async fn global_facets(
        &self,
        params: &rift_protocol::read::FacetsParams,
    ) -> Result<Json<rift_protocol::mcp_facets::SymbolFacets>, super::ToolFailure> {
        let lists = self
            .release_lists(
                "facets",
                &params.fqdn,
                params.registry.as_ref(),
                params.revision.as_ref(),
            )
            .await?;
        let (Some(lists), [_]) = (lists, params.fqdn.as_slice()) else {
            return Err(read_failure(
                errors::server::read_invalid()
                    .field("fqdn")
                    .violation("one read names one package or runtime symbol")
                    .error(),
            ));
        };
        let mut facets = Box::pin(release_group_facets(&lists, &lists.groups[0], params)).await?;
        let Some(rift_protocol::mcp_facets::FacetsEntry::Read(mut facets)) = facets.pop() else {
            return Err(read_failure(
                errors::client::response_invalid()
                    .operation("facets")
                    .field("symbols")
                    .violation("the answer names no facets for the requested symbol")
                    .error(),
            ));
        };
        facets.warnings.extend(lists.context_pending.clone());
        Ok(Json(facets))
    }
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
    let answer = within_deadline(lists.deadline, "edges", lists.client.symbols(&exact)).await?;
    let mut entries: Vec<Option<SymbolEdges>> = vec![None; group.ids.len()];
    let mut found: Vec<(
        rift_protocol::revision::Revision,
        Option<Registry>,
        Vec<usize>,
    )> = Vec::new();
    for (index, ((_, id), exact)) in group.ids.iter().zip(answer.symbols).enumerate() {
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
            &lists.client,
            lists.deadline,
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

/// The facets of each symbol of `group`, in group order, with one `/v1/facets` request for
/// the group and one edge read per direction and release for the edges of every symbol.
pub(in crate::server) async fn release_group_facets(
    lists: &ReleaseLists,
    group: &ReleaseGroup,
    params: &rift_protocol::read::FacetsParams,
) -> Result<Vec<rift_protocol::mcp_facets::FacetsEntry>, super::ToolFailure> {
    use rift_protocol::mcp_facets::{FacetsEntry, FacetsResult};

    let mut request = params.clone();
    request.fqdn = group.symbol_fqdns()?;
    request.registry.clone_from(&group.registry);
    request.revision.clone_from(&group.revision);
    let answer = within_deadline(
        lists.deadline,
        "facets",
        Box::pin(lists.client.facets(&request)),
    )
    .await?;
    let mut facets = FacetsResult::from(answer).symbols;
    let read = facets.iter_mut().filter_map(|entry| match entry {
        FacetsEntry::Read(symbol) => Some(symbol),
        FacetsEntry::Unavailable(_) => None,
    });
    projections::attach_release_facet_edges(&lists.client, lists.deadline, read).await;
    Ok(facets)
}

fn select_package_release(
    defaults: &rift_protocol::configuration::RegistryConfiguration,
    context: &rift_dependency::DependencyContext,
    owner: &rift_protocol::identity::SymbolAddressNamespace,
    registry: &mut Option<rift_protocol::identity::Registry>,
    revision: &mut Option<rift_protocol::revision::Revision>,
) {
    if let SymbolNamespace::Package { manager, .. } = owner {
        if registry.is_none() {
            *registry = defaults.for_manager(manager);
        }
        if revision.is_none() {
            *revision = crate::global::workspace_release(context, owner, registry.as_ref());
        }
    }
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

impl super::ReadAnswer for SymbolResult {
    fn warnings_mut(&mut self) -> &mut Vec<super::ReadWarning> {
        match self {
            Self::Found(found) => &mut found.warnings,
            Self::Missing { warnings, .. } | Self::Unavailable { warnings, .. } => warnings,
        }
    }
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
    use rift_protocol::symbol_read::SymbolUnavailableReason;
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
            );
            assert_eq!(registry, Some(expected));
            assert!(revision.is_none());
        }
        Ok(())
    }

    /// The one entry a single-symbol request answers.
    async fn read_one(
        server: &RiftMcp,
        params: SymbolsParams,
    ) -> Result<SymbolResult, ToolFailure> {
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
            "fqdn": "rift://symbol/local/~/typescript/@file/index.ts#known",
            "exclude": ["documentation"]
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
        assert!(current.verified_current);
        assert!(current.stale.is_none());
        assert!(current.published.preparation.is_none());
        let params = request()?;
        let [identity] = params.fqdn.as_slice() else {
            return Err("the request names one id".into());
        };
        let identity = identity.clone();
        let sections = params.selection();
        let accepted = server
            .mcp_symbol_in_publication(
                &current,
                params.exact(&identity, &sections),
                sections.clone(),
            )
            .await?
            .0;
        let SymbolResult::Found(found) = &accepted else {
            return Err("the verified current snapshot must establish the symbol".into());
        };
        assert!(accepted.is_valid_for(&identity));
        assert_eq!(found.revision, current.published.reads.served_revision()?);
        assert_eq!(found.declarations.len(), 1);
        let declaration = &found.declarations[0];
        assert_eq!(
            declaration
                .binding
                .path
                .as_ref()
                .map(|path| path.0.as_str()),
            Some("index.ts")
        );
        let source = declaration.source.as_ref().ok_or("source is selected")?;
        assert_eq!(source.span.unit.as_str(), "rift://source/project/index.ts");
        assert_eq!(source.span.range, declaration.binding.range);
        assert_eq!(source.span.range.start, "export ".len() as u64);
        assert_eq!(source.text, "function known(x: number) { return x; }");
        assert_eq!(accepted, read_one(&server, params.clone()).await?);

        let publication = Arc::clone(&current.published);
        let captured = rift_index::TreeCapture::default();
        let changes = PathChanges::default();
        let reason = StaleIndexReason::RebuildSuperseded {
            epoch: publication.epoch + 1,
            changes: &changes,
        };
        let stale =
            ResolvedWorkspace::stale(publication, &captured, None, &reason, phase, Duration::ZERO)?;
        assert!(!stale.verified_current);
        assert!(stale.stale.is_none());
        std::fs::write(
            directory.path().join("index.ts"),
            "export function known() {}\n",
        )?;
        assert_eq!(
            accepted,
            server
                .mcp_symbol_in_publication(&stale, params.exact(&identity, &sections), sections)
                .await?
                .0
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
            "fqdn": request()?.fqdn, "include": ["edges"]
        }));
        assert!(refused.is_err(), "the symbol read names no edges section");
        let params: EdgesParams = serde_json::from_value(json!({"fqdn": request()?.fqdn}))?;
        let Json(mut answer) = server.read_edges(params).await?;
        let entry = answer.symbols.remove(0);
        assert!(answer.symbols.is_empty());
        assert_eq!(entry.fqdn(), &request()?.fqdn.as_slice()[0]);
        assert!(matches!(entry, SymbolEdges::Found { .. }), "{entry:#?}");
        let edges = entry.edges();
        let absent = format!("{}_absent", request()?.fqdn.as_slice()[0].as_str());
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

        let facets = server
            .read_symbol_facets(rift_protocol::read::FacetsParams::of(
                request()?.fqdn.as_slice()[0].clone(),
            ))
            .await?
            .0;
        let edges = &facets.declarations[0].edges;
        assert!(
            edges.iter().any(|edge| edge.kind.0 == "calls"
                && edge.direction == rift_protocol::read::TraversalDirection::Out
                && edge.symbol.as_str().ends_with("#helper")),
            "{edges:#?}"
        );
        assert!(
            !edges
                .iter()
                .any(|edge| edge.symbol.as_str().ends_with("#caller")),
            "{edges:#?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn each_facet_lists_five_edges_per_direction_with_totals() -> TestResult {
        use rift_protocol::mcp_symbol::FACET_EDGES_SHOWN_MAX;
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
        let read = |name: &str| {
            serde_json::from_value::<SymbolsParams>(json!({
                "fqdn": format!("rift://symbol/local/~/typescript/@file/index.ts#{name}")
            }))
        };
        let answer = read_one(&server, read("hub")?).await?;
        assert!(answer.is_valid_for(&read("hub")?.fqdn.as_slice()[0]));
        let SymbolResult::Found(hub) = answer else {
            return Err("hub is found".into());
        };
        let [facet] = hub.declarations.as_slice() else {
            return Err("hub has one declaration".into());
        };
        let [arriving, leaving] = facet.edges.as_slice() else {
            return Err(format!("both directions: {:#?}", facet.edges).into());
        };
        let params: EdgesParams = serde_json::from_value(json!({"fqdn": read("hub")?.fqdn}))?;
        let Json(mut tool) = server.read_edges(params).await?;
        let tool = tool.symbols.remove(0);
        for (edges, direction) in [
            (arriving, TraversalDirection::In),
            (leaving, TraversalDirection::Out),
        ] {
            let known: Vec<_> = tool
                .edges()
                .iter()
                .filter(|edge| edge.direction == direction)
                .map(|edge| (edge.kind.0.as_str(), edge.symbol.as_str()))
                .collect();
            assert!(known.len() > 6, "{known:#?}");
            assert_eq!(edges.direction, direction);
            assert_eq!(
                (edges.total, edges.shown, edges.edges.len()),
                (known.len() as u64, FACET_EDGES_SHOWN_MAX, 5),
                "{facet:#?}"
            );
            for edge in &edges.edges {
                assert!(
                    known.contains(&(edge.kind.0.as_str(), edge.fqdn.as_str())),
                    "{edge:#?}"
                );
                let name = edge.fqdn.as_str().rsplit('#').next().unwrap_or_default();
                let declared = match (name.strip_prefix("leaf"), name.strip_prefix("caller")) {
                    (Some(index), _) => index.parse::<u64>()? + 1,
                    (_, Some(index)) => index.parse::<u64>()? + 8,
                    _ => continue,
                };
                assert_eq!(
                    (edge.path.as_ref().map(|path| path.0.as_str()), edge.line),
                    (Some("index.ts"), Some(declared)),
                    "{edge:#?}"
                );
            }
        }
        assert!(
            arriving.edges.iter().any(|edge| edge.kind.0 == "calls")
                && leaving.edges.iter().any(|edge| edge.kind.0 == "calls"),
            "{facet:#?}"
        );

        let SymbolResult::Found(lonely) = read_one(&server, read("lonely")?).await? else {
            return Err("lonely is found".into());
        };
        // Its module contains it; it calls nothing, so its facet omits the `out` direction.
        let [facet] = lonely.declarations.as_slice() else {
            return Err("lonely has one declaration".into());
        };
        let [contained] = facet.edges.as_slice() else {
            return Err(format!("only incoming edges: {facet:#?}").into());
        };
        assert_eq!(
            (contained.direction, contained.total, contained.shown),
            (TraversalDirection::In, 1, 1),
            "{facet:#?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn facets_answer_one_entry_per_symbol_in_request_order() -> TestResult {
        use rift_protocol::mcp_facets::FacetsEntry;

        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "")?;
        std::fs::write(
            directory.path().join("index.ts"),
            "export function parse() { return 1; }\nexport function load() { return parse(); }\n",
        )?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        let id = |name: &str| format!("rift://symbol/local/~/typescript/@file/index.ts#{name}");
        let one: rift_protocol::read::FacetsParams =
            serde_json::from_value(json!({"fqdn": id("load")}))?;
        let listed: rift_protocol::read::FacetsParams =
            serde_json::from_value(json!({"fqdn": [id("load")]}))?;
        assert_eq!(one, listed);
        let params: rift_protocol::read::FacetsToolParams =
            serde_json::from_value(json!({"fqdn": [id("load"), id("absent"), id("parse")]}))?;
        let Json(answer) = server
            .facets(crate::parameters::Parameters(params))
            .await
            .map_err(|failure| format!("{failure:?}"))?;
        let symbols = answer
            .symbols
            .iter()
            .map(|entry| entry.fqdn().as_str().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(symbols, [id("load"), id("absent"), id("parse")]);
        assert!(matches!(
            answer.symbols.as_slice(),
            [FacetsEntry::Read(first), FacetsEntry::Unavailable(missing), FacetsEntry::Read(last)]
                if first.declarations.len() == 1 && last.declarations.len() == 1
                    && missing.reason == SymbolUnavailableReason::ReadFailed
        ));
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
    async fn flows_during_preparation_refuse_with_missing_coverage() -> TestResult {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "")?;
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
            return Err("preparation must refuse an unready walk, never answer no flow".into());
        };
        assert_eq!(
            failure.registered().slug(),
            errors::server::search_coverage_unavailable::SLUG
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
        let SymbolResult::Found(found) = read_one(&server, params).await? else {
            return Err("the committed function is found".into());
        };
        assert!(matches!(
            found.revision.point(),
            rift_protocol::revision::RevisionPoint::Commit(_)
        ));
        let declaration = &found.declarations[0];
        let source = declaration.source.as_ref().ok_or("committed source")?;
        assert_eq!(source.span.range, declaration.binding.range);
        assert_eq!(source.span.range.start, "export ".len() as u64);
        assert_eq!(source.text, "function known() { return 1; }");
        Ok(())
    }

    #[tokio::test]
    async fn preparing_exact_read_keeps_its_typed_response() -> TestResult {
        let (_directory, assembled) = crate::server::tests::starting_fixture().await?;
        let result = read_one(&assembled.server, request()?).await?;
        assert!(matches!(
            result,
            SymbolResult::Unavailable {
                reason: SymbolUnavailableReason::IndexPreparing,
                ..
            }
        ));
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
