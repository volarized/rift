use super::RiftMcp;
use super::read_failure;
use crate::output::Json;
use rift_error::{RiftError, errors};
use rift_protocol::identity::{SymbolIdentity, SymbolOwner};
use rift_protocol::mcp_edges::{EdgesParams, EdgesResult, SymbolEdges};
use rift_protocol::mcp_flows::{FLOWS_MAX_RESULTS, FlowsParams, FlowsResult};
use rift_protocol::mcp_symbol::{SymbolResult, SymbolSections, SymbolsParams, SymbolsResult};
use rift_protocol::read::SymbolId;
use rift_protocol::read::SymbolInclude;
use rift_protocol::symbol_read::{ExactSymbolParams, ExactSymbolResult};

mod projections;

pub(in crate::server) use projections::project_facets;

impl RiftMcp {
    /// Reads each requested symbol and its requested sections from one selected revision, in
    /// request order. The first refused read refuses the request.
    pub(in crate::server) async fn read_symbols(
        &self,
        params: SymbolsParams,
    ) -> Result<Json<SymbolsResult>, super::ToolFailure> {
        let sections = params.selection();
        let mut symbols = Vec::with_capacity(params.id.as_slice().len());
        for id in &params.id {
            let Json(answer) =
                Box::pin(self.read_mcp_symbol(params.exact(id, &sections), &sections)).await?;
            symbols.push(answer);
        }
        Ok(Json(SymbolsResult { symbols }))
    }

    /// Reads the edges of each requested symbol from one selected revision, in request order.
    /// The first refused read refuses the request.
    pub(in crate::server) async fn read_edges(
        &self,
        params: EdgesParams,
    ) -> Result<Json<EdgesResult>, super::ToolFailure> {
        let mut symbols = Vec::with_capacity(params.id.as_slice().len());
        for id in &params.id {
            symbols.push(Box::pin(self.symbol_edges(&params, id)).await?);
        }
        Ok(Json(EdgesResult { symbols }))
    }

    /// Reads the edges of one symbol: a project symbol from the tree the request selects, a
    /// package or runtime symbol from the global API at its selected release.
    async fn symbol_edges(
        &self,
        params: &EdgesParams,
        id: &SymbolId,
    ) -> Result<SymbolEdges, super::ToolFailure> {
        let identity = SymbolIdentity::parse(id.as_str()).map_err(read_failure)?;
        if matches!(
            identity.owner(),
            SymbolOwner::Package { .. } | SymbolOwner::Runtime { .. }
        ) {
            return self.global_symbol_edges(identity.owner(), params, id).await;
        }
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

    /// Reads the edges of a package or runtime symbol at the release the request names, the
    /// workspace pins, or the global API reads by default.
    async fn global_symbol_edges(
        &self,
        owner: &rift_protocol::identity::SymbolAddressOwner,
        params: &EdgesParams,
        id: &SymbolId,
    ) -> Result<SymbolEdges, super::ToolFailure> {
        let deadline = self.request_deadline().await;
        let resolved = self
            .published_workspace(super::wire::ErrorPhase::Read, deadline)
            .await?;
        resolved
            .published
            .configuration
            .accepted_for_tool(super::wire::ErrorPhase::Read)?;
        let configuration = resolved.published.configuration.global_configuration();
        let mut registry = params.registry.clone();
        let mut revision = params.revision.clone();
        select_package_release(
            &configuration.registries,
            resolved.published.reads.dependency_context(),
            owner,
            &mut registry,
            &mut revision,
        );
        let client = within_deadline(deadline, "edges", self.global.client(&configuration)).await?;
        // The exact read establishes the release and whether it holds the symbol, so a
        // failed edge read is never mistaken for a symbol without edges.
        let exact = ExactSymbolParams {
            id: id.clone(),
            registry,
            include: SymbolInclude::default(),
            revision,
            page: 1,
            max_results: 1,
        };
        let revision = match within_deadline(deadline, "edges", client.symbols(&exact)).await? {
            ExactSymbolResult::Found { revision, .. } => revision,
            ExactSymbolResult::Missing { revision, .. } => {
                return Ok(SymbolEdges::Missing {
                    id: id.clone(),
                    revision,
                    warnings: Vec::new(),
                });
            }
            ExactSymbolResult::Unavailable {
                revision, reason, ..
            } => {
                return Ok(SymbolEdges::Unavailable {
                    id: id.clone(),
                    revision,
                    reason,
                    warnings: Vec::new(),
                });
            }
        };
        let edges = Box::pin(projections::release_symbol_edges(
            &client, deadline, id, &revision,
        ))
        .await;
        Ok(match edges {
            Some(edges) => SymbolEdges::Found {
                id: id.clone(),
                revision,
                edges,
                warnings: Vec::new(),
            },
            None => SymbolEdges::Unavailable {
                id: id.clone(),
                revision: Some(revision),
                reason: rift_protocol::symbol_read::SymbolUnavailableReason::ReadFailed,
                warnings: Vec::new(),
            },
        })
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
        let from = SymbolIdentity::parse(params.from.as_str()).map_err(read_failure)?;
        let to = SymbolIdentity::parse(params.to.as_str()).map_err(read_failure)?;
        if from.owner() != to.owner() {
            return Err(read_failure(
                errors::server::read_invalid()
                    .field("to")
                    .violation("a flow joins symbols of one owner")
                    .error(),
            ));
        }
        if !matches!(
            from.owner(),
            SymbolOwner::Package { .. } | SymbolOwner::Runtime { .. }
        ) {
            return Box::pin(self.local_flows(&params)).await.map(Json);
        }
        let deadline = self.request_deadline().await;
        let resolved = self
            .published_workspace(super::wire::ErrorPhase::Read, deadline)
            .await?;
        resolved
            .published
            .configuration
            .accepted_for_tool(super::wire::ErrorPhase::Read)?;
        let configuration = resolved.published.configuration.global_configuration();
        select_package_release(
            &configuration.registries,
            resolved.published.reads.dependency_context(),
            from.owner(),
            &mut params.registry,
            &mut params.revision,
        );
        let client = within_deadline(deadline, "flows", self.global.client(&configuration)).await?;
        let flows = within_deadline(deadline, "flows", client.flows(&params)).await?;
        Ok(Json(flows))
    }

    /// Reads one symbol and its requested sections from one selected revision.
    pub(in crate::server) async fn read_mcp_symbol(
        &self,
        mut exact: ExactSymbolParams,
        sections: &SymbolSections,
    ) -> Result<Json<SymbolResult>, super::ToolFailure> {
        let sections = sections.clone();
        // The history section cannot refuse an already established symbol.
        exact.include.history = false;
        let owner = SymbolIdentity::parse(exact.id.as_str()).map_err(read_failure)?;
        if matches!(
            owner.owner(),
            SymbolOwner::Package { .. } | SymbolOwner::Runtime { .. }
        ) {
            return self
                .global_mcp_symbol(owner.owner(), exact, &sections)
                .await;
        }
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
            .published_workspace(super::wire::ErrorPhase::Read, deadline)
            .await?;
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
    ) -> Result<Json<rift_protocol::mcp_facets::FacetsResult>, super::ToolFailure> {
        let deadline = self.request_deadline().await;
        let resolved = self
            .published_workspace(super::wire::ErrorPhase::Read, deadline)
            .await?;
        resolved
            .published
            .configuration
            .accepted_for_tool(super::wire::ErrorPhase::Read)?;
        let configuration = resolved.published.configuration.global_configuration();
        let mut selected = params.clone();
        let identity = SymbolIdentity::parse(selected.symbol.as_str()).map_err(read_failure)?;
        select_package_release(
            &configuration.registries,
            resolved.published.reads.dependency_context(),
            identity.owner(),
            &mut selected.registry,
            &mut selected.revision,
        );
        let client =
            within_deadline(deadline, "facets", self.global.client(&configuration)).await?;
        let facets =
            within_deadline(deadline, "facets", Box::pin(client.facets(&selected))).await?;
        let mut facets = rift_protocol::mcp_facets::FacetsResult::from(facets);
        projections::attach_release_facet_edges(&client, deadline, &mut facets).await;
        Ok(Json(facets))
    }

    async fn global_mcp_symbol(
        &self,
        owner: &rift_protocol::identity::SymbolAddressOwner,
        mut exact: ExactSymbolParams,
        sections: &SymbolSections,
    ) -> Result<Json<SymbolResult>, super::ToolFailure> {
        let deadline = self.request_deadline().await;
        let resolved = self
            .published_workspace(super::wire::ErrorPhase::Read, deadline)
            .await?;
        resolved
            .published
            .configuration
            .accepted_for_tool(super::wire::ErrorPhase::Read)?;
        let configuration = resolved.published.configuration.global_configuration();
        select_package_release(
            &configuration.registries,
            resolved.published.reads.dependency_context(),
            owner,
            &mut exact.registry,
            &mut exact.revision,
        );

        let client =
            within_deadline(deadline, "symbols", self.global.client(&configuration)).await?;
        let answer = within_deadline(
            deadline,
            "symbols",
            client.symbols_with_available_documentation(&exact),
        )
        .await?;
        let mut answer = SymbolResult::from_exact(answer, sections);
        if let SymbolResult::Found(found) = &mut answer {
            Box::pin(projections::release_sections(
                &client, deadline, sections, &exact.id, found,
            ))
            .await;
        }
        Ok(Json(answer))
    }
}

fn select_package_release(
    defaults: &rift_protocol::configuration::RegistryConfiguration,
    context: &rift_dependency::DependencyContext,
    owner: &rift_protocol::identity::SymbolAddressOwner,
    registry: &mut Option<rift_protocol::identity::Registry>,
    revision: &mut Option<rift_protocol::revision::Revision>,
) {
    if revision.is_none()
        && let SymbolOwner::Package { manager, .. } = owner
    {
        if registry.is_none() {
            *registry = defaults.for_manager(manager);
        }
        *revision = crate::global::workspace_release(context, owner, registry.as_ref());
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

        let package = SymbolIdentity::parse("rift://symbol/npm/example/typescript/example#parse")?;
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
                package.owner(),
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
            "id": "rift://symbol/local/typescript/@file/index.ts#known",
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
        let [identity] = params.id.as_slice() else {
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
        let digests = publication.reads.workspace_digests();
        let changes = PathChanges::default();
        let reason = StaleIndexReason::RebuildSuperseded {
            epoch: publication.epoch + 1,
            changes: &changes,
        };
        let stale =
            ResolvedWorkspace::stale(publication, &digests, None, &reason, phase, Duration::ZERO)?;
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
            "id": request()?.id, "include": ["edges"]
        }));
        assert!(refused.is_err(), "the symbol read names no edges section");
        let params: EdgesParams = serde_json::from_value(json!({"id": request()?.id}))?;
        let Json(mut answer) = server.read_edges(params).await?;
        let entry = answer.symbols.remove(0);
        assert!(answer.symbols.is_empty());
        assert_eq!(entry.id(), &request()?.id.as_slice()[0]);
        assert!(matches!(entry, SymbolEdges::Found { .. }), "{entry:#?}");
        let edges = entry.edges();
        let absent = format!("{}_absent", request()?.id.as_slice()[0].as_str());
        let params: EdgesParams = serde_json::from_value(json!({"id": absent}))?;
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
            .read_facets(rift_protocol::read::FacetsParams::of(
                request()?.id.as_slice()[0].clone(),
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
    async fn flows_lead_from_the_first_caller_to_the_last_callee() -> TestResult {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "")?;
        std::fs::write(
            directory.path().join("index.ts"),
            "export function parse() { return 1; }\nexport function load() { return parse(); }\nexport function main() { return load(); }\n",
        )?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        let id = |name: &str| format!("rift://symbol/local/typescript/@file/index.ts#{name}");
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
                    .map(|step| step.as_str().to_owned())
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
            "id": request()?.id, "revision": "rift://revision/git/HEAD"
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
