//! Graph query execution and retention under the captured workspace owners.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::SystemTime;

use rift_error::{RiftError, errors};
use rift_protocol::query::{
    QUERY_MAX_RESULTS, QueryAnswer, QueryConfiguration, QueryParams, QueryReadResult, QueryResult,
};
use rift_protocol::read::{Pagination, ReadWarning, SearchHit, SearchHitTarget, SearchResult};
use rift_protocol::revision::RevisionPoint;
use rift_protocol::search_read::SearchUnavailable;
use rift_protocol::symbol_read::{CapturedView, SymbolUnavailableReason};
use rift_search::sparql::{
    AdjacencySelection, GraphDataset, GraphFact, GraphLimits, GraphQuery, QueryAnswerProjection,
    QueryCancellation, SemanticInventory,
};

use super::{RiftMcp, read_failure};
use crate::blocking::{Late, answered_by};
use crate::output::{Json, QueryDisplay, QueryOutput, ToolFailure};

pub(in crate::server::candidates) mod edges;
mod exact;
pub(in crate::server::candidates) mod installed;
#[cfg(test)]
mod inventory_tests;
mod retained;
pub(crate) mod retrieval;

use super::super::{
    AttemptEnd, RequestDeadline, StoreRead, moving_tree_failure, note_later_comparison,
    noting_moved_tree, refuse_moved_tree, tree_ended_attempt,
};
use edges::AcquiredAdjacency;
pub(crate) use edges::{EngineInventoryCache, EngineTargetReads, Installation};
pub(crate) use installed::KeptAnalyses;

/// Settings and presentation retained with one query execution.
pub(crate) struct QueryPageOptions<'a> {
    pub(crate) include: rift_protocol::query::QueryInclude,
    pub(crate) configuration: &'a QueryConfiguration,
    pub(crate) window_total: Option<usize>,
    pub(crate) page: u64,
    pub(crate) max_results: u64,
    pub(crate) warnings: Vec<ReadWarning>,
    pub(crate) display: QueryDisplay,
}

/// An address of a query that the project does not declare.
struct UndeclaredAddress {
    /// The dependencies that can hold it.
    holders: rift_server::DependencyHolders,
    /// Whether an edge of the project names it.
    used: bool,
}

/// The addresses the project does not declare.
type Undeclared =
    std::collections::BTreeMap<rift_protocol::identity::SymbolAddress, UndeclaredAddress>;

/// Whether an edge the project captured starts or ends at `address`.
fn has_project_edge(
    reads: &rift_server::ReadService,
    address: &rift_protocol::identity::SymbolAddress,
) -> Result<bool, RiftError> {
    use rift_protocol::read::TraversalDirection;
    for direction in [TraversalDirection::Out, TraversalDirection::In] {
        if !reads.edges_at(address, direction)?.list().is_empty() {
            return Ok(true);
        }
    }
    Ok(false)
}

fn commit_search(service: &rift_search::sparql::RetrievalSelection) -> bool {
    service.request.target == rift_protocol::read::SearchParamsTarget::Commit
        && service.flow_limit.is_none()
}

/// A directed flow reads the workspace but needs no search rows.
fn tree_searches(query: &GraphQuery) -> impl Iterator<Item = &rift_protocol::read::SearchParams> {
    query
        .retrieval_requests()
        .iter()
        .filter(|service| {
            !commit_search(service) && service.flow_from.is_none() && service.flow_to.is_none()
        })
        .map(|service| &service.request)
}

fn needs_local_ranking(query: &GraphQuery) -> bool {
    tree_searches(query).any(|request| {
        request.pattern.is_none() && request.scope != rift_protocol::read::SearchScope::Global
    })
}

/// What `query` reads beside the published tree. A query whose searches all match a
/// `pattern` reads file text alone.
fn store_read(query: &GraphQuery) -> StoreRead {
    if query.history_selection().is_some() {
        return StoreRead::History;
    }
    let services = query.retrieval_requests();
    if !query.reads_base() && !services.is_empty() && services.iter().all(commit_search) {
        return StoreRead::Commits;
    }
    StoreRead::searches(tree_searches(query))
}

/// A query can select a commit inside each service without naming one
/// for the whole query.
fn searches_commits_only(query: &GraphQuery) -> bool {
    let services = query.retrieval_requests();
    !query.reads_base()
        && !services.is_empty()
        && services.iter().all(|service| {
            super::super::searches_commits(&service.request, service.context.as_ref())
        })
}

/// What the dependencies answered for the addresses the project does not declare.
#[derive(Default)]
struct ReleasedCandidates {
    /// The defining addresses the asked releases hold for each address.
    owners: std::collections::BTreeMap<
        rift_protocol::identity::SymbolAddress,
        std::collections::BTreeSet<rift_protocol::identity::SymbolAddress>,
    >,
    /// The refusal of a query no address of which resolves.
    refusal: Option<ToolFailure>,
}

impl ReleasedCandidates {
    /// A failed probe leaves no release entry. Keep its cause ahead of a
    /// missing package when no project edge or other release answers.
    fn note_missing_release(
        &mut self,
        address: &rift_protocol::identity::SymbolAddress,
        dependencies: &rift_dependency::DependencyContext,
        inferred: Option<&rift_server::DependencyHolders>,
        unplaced: Option<&str>,
    ) {
        if let Some(holders) = inferred {
            for owner in holders.owners.iter().chain(holders.fallback.as_ref()) {
                if let Err(error) = rift_server::require_runtime_version(dependencies, owner) {
                    self.refusal = Some(read_failure(error));
                    return;
                }
            }
        }
        if let Some(manager) = unplaced
            && self.refusal.is_none()
        {
            rift_tracing::info!(
                component = "search",
                "no locked package is known to hold a searched symbol"
            );
            self.refusal = Some(unplaced_address(address, manager));
        }
    }
}

impl RiftMcp {
    /// The dependencies that can hold each address the project does not declare.
    ///
    /// An address the project declares needs no released candidate, so it is in no entry and
    /// its name reaches no request.
    async fn undeclared_addresses(
        &self,
        resolved: &super::super::ResolvedWorkspace,
        addresses: Vec<rift_protocol::identity::SymbolAddress>,
        deadline: RequestDeadline,
    ) -> Result<Undeclared, ToolFailure> {
        let reads = Arc::clone(&resolved.published.reads);
        answered_by(
            deadline.at(),
            self.lanes.read.run("dependency holders", move || {
                let mut undeclared = Undeclared::new();
                for address in addresses {
                    if let Some(holders) = reads.dependency_holders(&address)? {
                        let used = has_project_edge(&reads, &address)?;
                        undeclared.insert(address, UndeclaredAddress { holders, used });
                    }
                }
                Ok(undeclared)
            }),
        )
        .await
        .map_err(|late| read_failure(late_failure(late, deadline.budget())))?
        .map_err(read_failure)
    }

    /// The release symbols the dependencies answer for each undeclared address of a query.
    ///
    /// Only a dependency that can hold the address is asked, or the one `params` names. One
    /// the global index does not serve, or the lockfile pins at several releases, is left
    /// out and counted in the log. A failed request is logged where an edge of the project
    /// names the address, which then answers the search, and fails the search elsewhere. An
    /// address in a package the global index does not serve is in no request. `refusal` says
    /// what the caller can do when the project does not hold the address either.
    async fn released_graph_candidates(
        &self,
        resolved: &super::super::ResolvedWorkspace,
        addresses: Vec<rift_protocol::identity::SymbolAddress>,
        params: &QueryParams,
        deadline: RequestDeadline,
    ) -> Result<ReleasedCandidates, ToolFailure> {
        let mut answer = ReleasedCandidates::default();
        let configuration = resolved.published.configuration.global_configuration();
        if !configuration.enabled {
            return Ok(answer);
        }
        let undeclared = self
            .undeclared_addresses(resolved, addresses, deadline)
            .await?;
        let named = named_dependency(params);
        let release = params
            .revision
            .as_ref()
            .filter(|revision| revision.release_version().is_some());
        let dependencies = resolved.published.reads.dependency_context();
        let mut left_out = std::collections::BTreeSet::new();
        for (address, UndeclaredAddress { holders, used }) in undeclared {
            if let Some(owner) = super::symbol::release::unserved_package(
                &address,
                dependencies,
                &configuration.registries,
            ) {
                answer.refusal = Some(super::symbol::unserved_target(&owner));
                left_out.insert(owner);
                continue;
            }
            let mut unplaced = None;
            let mut owners = std::collections::BTreeSet::new();
            // The entries stand in manager order, so the runtime comes after every package.
            for entry in dependencies.entries() {
                let Some((owner, source)) =
                    release_selection(entry, &address).map_err(read_failure)?
                else {
                    continue;
                };
                let asked = named.as_ref().map_or_else(
                    || {
                        holders.owners.contains(&owner)
                            || (owners.is_empty() && holders.fallback.as_ref() == Some(&owner))
                    },
                    |named| named == &owner,
                );
                if !asked {
                    if named.is_none() && !holders.placed && owner.is_package() {
                        unplaced = Some(entry.manager.as_str());
                    }
                    continue;
                }
                let registry = source
                    .selector("registry")
                    .map(rift_protocol::identity::Registry::parse)
                    .transpose()
                    .map_err(read_failure)?;
                if release.is_none()
                    && crate::global::served_release(
                        dependencies,
                        &owner,
                        registry.as_ref(),
                        None,
                        &configuration.registries,
                    )
                    .is_err()
                {
                    answer.refusal = Some(super::symbol::unserved_target(&owner));
                    left_out.insert(owner);
                    continue;
                }
                match self
                    .graph_release_candidates(resolved, &owner, &source, &address, release)
                    .await
                {
                    Ok(found) => owners.extend(found),
                    Err(error) if used => rift_tracing::warn!(
                        component = "search",
                        %error,
                        "a dependency request failed; the search reads the project's edges"
                    ),
                    Err(error) => return Err(error),
                }
            }
            let inferred = (named.is_none() && !used && owners.is_empty()).then_some(&holders);
            answer.note_missing_release(&address, dependencies, inferred, unplaced);
            answer.owners.insert(address, owners);
        }
        if !left_out.is_empty() {
            rift_tracing::info!(
                component = "search",
                packages = left_out.len(),
                "search left out dependencies without one served release"
            );
        }
        Ok(answer)
    }

    async fn resolved_graph_queries(
        &self,
        params: &QueryParams,
        context: Option<&rift_protocol::context::ReadContext>,
        limits: GraphLimits,
        deadline: RequestDeadline,
    ) -> Result<
        Result<(super::super::ResolvedWorkspace, Vec<GraphQuery>), SearchUnavailable>,
        ToolFailure,
    > {
        let text = params.query.clone();
        let released = !params.context.is_local();
        let (parsed, addresses, read, symbols) = answered_by(
            deadline.at(),
            self.lanes.read.run("graph query parse", move || {
                let query = GraphQuery::parse(&text, &limits)?;
                let read = store_read(&query);
                let addresses = GraphQuery::symbol_addresses(&text, &limits)?;
                let symbols = query.symbol_selection().is_some()
                    && query.retrieval_requests().is_empty()
                    && !query.reads_package_namespaces();
                Ok((query, addresses, read, symbols))
            }),
        )
        .await
        .map_err(|late| read_failure(late_failure(late, deadline.budget())))?
        .map_err(read_failure)?;
        // The algebra decides what the query needs. Even a single triple or
        // service must see edits made while the server was stopped.
        if params.revision.is_none()
            && params.context.is_local()
            && addresses.is_empty()
            && !parsed.reads_base()
            && parsed.retrieval_requests().is_empty()
            && let Some(opening) = Box::pin(self.opening_workspace(deadline)).await?
        {
            return Ok(Ok((opening, vec![parsed])));
        }
        let local = symbols.then_some(addresses.as_slice());
        let resolved = self
            .graph_workspace(params, &parsed, read, local, deadline)
            .await?;
        if released && read == StoreRead::History {
            return Err(read_failure(not_served(
                "history of released packages and runtimes",
            )));
        }

        if let Some(requested) = &params.revision
            && let rift_protocol::revision::RevisionPoint::Release(owner, _) = requested.point()
            && resolved
                .published
                .reads
                .dependency_context()
                .select_release_origin(owner, None, Some(requested))
                .is_err()
        {
            return Ok(Err(unavailable(SymbolUnavailableReason::Selection)));
        }
        if addresses.is_empty() {
            return Ok(Ok((
                resolved,
                vec![super::super::request_plan::select_service_contexts(
                    parsed.with_default_context(context),
                )],
            )));
        }
        let queries = Box::pin(self.resolved_symbol_queries(
            &resolved,
            (&parsed, addresses),
            params,
            context,
            limits,
            deadline,
        ))
        .await?;
        Ok(Ok((resolved, queries)))
    }

    /// A constant can be declared only in a service's selected commit.
    /// Search those snapshots and include the checkout only if it is also read.
    async fn symbol_snapshots(
        resolved: &super::super::ResolvedWorkspace,
        query: &GraphQuery,
        deadline: RequestDeadline,
    ) -> Result<Vec<Arc<rift_server::ReadService>>, ToolFailure> {
        let mut snapshots = Vec::new();
        for service in query.retrieval_requests() {
            if let Some(plan) = super::super::request_plan::service_plan(service)
                && plan.answer.commit.is_some()
            {
                let selected = plan
                    .server
                    .service_workspace(&plan, query, deadline)
                    .await?;
                snapshots.push(Arc::clone(&selected.published.reads));
            }
        }
        if snapshots.is_empty() || !searches_commits_only(query) {
            snapshots.push(Arc::clone(&resolved.published.reads));
        }
        Ok(snapshots)
    }

    async fn resolved_symbol_queries(
        &self,
        resolved: &super::super::ResolvedWorkspace,
        (parsed, addresses): (&GraphQuery, Vec<rift_protocol::identity::SymbolAddress>),
        params: &QueryParams,
        context: Option<&rift_protocol::context::ReadContext>,
        limits: GraphLimits,
        deadline: RequestDeadline,
    ) -> Result<Vec<GraphQuery>, ToolFailure> {
        let snapshots = Self::symbol_snapshots(resolved, parsed, deadline).await?;
        let ReleasedCandidates {
            owners: released,
            refusal,
        } = if searches_commits_only(parsed) {
            ReleasedCandidates::default()
        } else {
            Box::pin(self.released_graph_candidates(resolved, addresses, params, deadline)).await?
        };
        let text = params.query.clone();
        let context = context.cloned();
        let queries: Vec<GraphQuery> = answered_by(
            deadline.at(),
            self.lanes.read.run("graph query parse", move || {
                GraphQuery::resolve_symbols(&text, &limits, |address| {
                    let request = rift_protocol::symbol_read::SymbolCandidatesParams {
                        fqdn: address.clone(),
                        revision: None,
                        source: None,
                        binding: None,
                        include: std::collections::BTreeSet::new(),
                        page: 1,
                        max_results: rift_protocol::symbol_read::SYMBOL_MAX_RESULTS,
                    };
                    let mut owners = std::collections::BTreeSet::new();
                    for reads in &snapshots {
                        let catalog = reads.symbol_candidate_catalog(&request)?;
                        owners.extend(
                            catalog
                                .contributions()
                                .map(|row| row.identity().owner().clone()),
                        );
                        if !owners.contains(address) && has_project_edge(reads, address)? {
                            owners.insert(address.clone());
                        }
                    }
                    owners.extend(released.get(address).into_iter().flatten().cloned());
                    Ok(owners.into_iter().collect())
                })
                .map(|queries| {
                    queries
                        .into_iter()
                        .map(|query| query.with_default_context(context.as_ref()))
                        .collect()
                })
            }),
        )
        .await
        .map_err(|late| read_failure(late_failure(late, deadline.budget())))?
        .map_err(read_failure)?;
        let queries = queries
            .into_iter()
            .map(super::super::request_plan::select_service_contexts)
            .collect::<Vec<_>>();
        if queries.is_empty()
            && let Some(refusal) = refusal
        {
            return Err(refusal);
        }
        Ok(queries)
    }

    /// Read the revision from this checkout's complete generation under the
    /// accepted policy. The supervisor still checks the folder. No read that
    /// needs file contents can share this selection.
    async fn opening_workspace(
        &self,
        deadline: RequestDeadline,
    ) -> Result<Option<super::super::ResolvedWorkspace>, ToolFailure> {
        use super::super::{REQUEST_TIME, RequestTime, ResolvedWorkspace};
        use crate::validation::{configuration_file_state, derivation_revision, read_published};

        self.supervise().await;
        if !self.preparation_runs().await {
            return Ok(None);
        }
        let current = Arc::clone(&read_published(&self.published).await.current);
        let root = self.root.clone();
        let cache = self.lanes.content_cache();
        let check = self.workspace_check();
        let reading = self.lanes.read.run("opening revision", move || {
            check()?;
            if current.preparation.is_none()
                || current.configuration.file_state != configuration_file_state(&root)
            {
                return Ok(None);
            }
            let owner = current.reads.workspace_index().namespace();
            let policy = derivation_revision(
                &rift_analysis::analyzer_revision().0,
                &current.configuration,
            );
            let Some(view) = cache.repository_view(owner, &policy)? else {
                return Ok(None);
            };
            let Some(head) = view.head()? else {
                return Ok(None);
            };
            let mut opening = ResolvedWorkspace::current(current, std::time::Duration::ZERO);
            opening.opening_revision = Some(Arc::new(rift_protocol::revision::Revision::tree(
                &head.revision,
            )?));
            Ok(Some(opening))
        });
        let result = answered_by(deadline.at(), reading)
            .await
            .map_err(|late| read_failure(late_failure(late, deadline.budget())))?
            .map_err(read_failure)?;
        if result.is_some() {
            let _ = REQUEST_TIME.try_with(RequestTime::start_tool);
        }
        Ok(result)
    }

    async fn graph_workspace(
        &self,
        params: &QueryParams,
        query: &GraphQuery,
        read: StoreRead,
        symbols: Option<&[rift_protocol::identity::SymbolAddress]>,
        deadline: RequestDeadline,
    ) -> Result<super::super::ResolvedWorkspace, ToolFailure> {
        let files = crate::server::git_files(params.revision.as_ref());
        if params.context.is_local()
            && files.is_none()
            && (read == StoreRead::Commits || searches_commits_only(query))
        {
            return self.commit_workspace().await;
        }
        let commit = files.as_ref().is_some_and(|files| files.revision.is_some());
        let phase = super::super::wire::ErrorPhase::Read;
        let resolved = if commit {
            self.revision_for_snapshot(deadline, read).await?
        } else if files.is_some() {
            // Staged files still follow the checkout.
            let stored = if read == StoreRead::History {
                StoreRead::History
            } else if read.code_only() {
                StoreRead::Code
            } else {
                StoreRead::Unread
            };
            self.published_for_answer(phase, deadline, stored).await?
        } else {
            note_later_comparison();
            self.published_workspace(phase, deadline, read).await?
        };
        // A staged ranking cannot answer even with a known dependency context.
        // Leave global searches and patterns independent of the local ranking.
        if read != StoreRead::Unread
            && resolved.staged_search_rows
            && params.revision.is_none()
            && needs_local_ranking(query)
        {
            return Err(Self::first_text_index_pending());
        }
        let owner = named_dependency(params);
        // Only addresses that might need a release can make a local symbol
        // inventory depend on the version probe. A revision can change its declarations.
        let configuration = &resolved.published.configuration;
        let local = match symbols {
            None => false,
            Some([]) => true,
            Some(_) if !configuration.global_configuration().enabled => true,
            Some(_) if files.is_some() => false,
            Some(addresses) => {
                let addresses = addresses.to_vec();
                let reads = Arc::clone(&resolved.published.reads);
                answered_by(
                    deadline.at(),
                    self.lanes.read.run("local graph symbols", move || {
                        for address in &addresses {
                            if !reads.declares(address)? {
                                return Ok(false);
                            }
                        }
                        Ok(true)
                    }),
                )
                .await
                .map_err(|late| read_failure(late_failure(late, deadline.budget())))?
                .map_err(read_failure)?
            }
        };
        // The commit snapshot has its own context. Waiting for the checkout's
        // package discovery would only discard its result below.
        let mut resolved = if (commit || local) && owner.is_none() {
            resolved
        } else {
            self.with_known_dependency_context(resolved, deadline)
                .await?
        };
        if let Some(owner) = owner {
            rift_server::require_runtime_version(
                resolved.published.reads.dependency_context(),
                &owner,
            )
            .map_err(read_failure)?;
        }
        if let Some(files) = files {
            // Only queries without retrieval can share the commit index with symbols and edges.
            let documentation = if read.stores() == StoreRead::Unread {
                rift_index::SnapshotDocumentation::LeftOut
            } else {
                rift_index::SnapshotDocumentation::Collected
            };
            let reads = self
                .source_state_snapshot(&resolved, files, documentation)
                .await?;
            resolved.published = Arc::new(resolved.published.at_reads(reads));
            resolved.current_tree_refusal = None;
        }
        // The wait for the dependency context can return another publication, so the store is
        // attached to the reads this query keeps.
        if read == StoreRead::History
            && let Some(history) = &self.history
        {
            resolved
                .published
                .reads
                .attach_history_store(history.stored());
        }
        Ok(resolved)
    }

    #[cfg(test)]
    pub(in crate::server) async fn graph_query(
        &self,
        params: QueryParams,
    ) -> Result<Json<QueryOutput>, ToolFailure> {
        crate::context::QueryRevisions::scope(self.graph_query_in_context(params, None)).await
    }

    /// Answers one query from one publication, and starts it over on the newer one when the
    /// tree moved under one of its reads, until the deadline of the request.
    ///
    /// Each attempt waits for a publication that holds the tree, so one follows another only
    /// after a further edit.
    ///
    /// # Errors
    ///
    /// Returns the failure of the answer, and `read_unavailable` when the tree kept moving
    /// until the deadline.
    pub(in crate::server) async fn graph_query_in_context(
        &self,
        params: QueryParams,
        context: Option<rift_protocol::context::ReadContext>,
    ) -> Result<Json<QueryOutput>, ToolFailure> {
        accept_query_page(&params)?;
        let deadline = self.request_deadline().await;
        let mut reread_until = Some(deadline);
        loop {
            let attempt = self.under_one_deadline(self.planned_graph_attempt(
                params.clone(),
                context.as_ref(),
                deadline,
            ));
            let (answer, end) = noting_moved_tree(reread_until, Box::pin(attempt)).await;
            match end {
                AttemptEnd::Answered => return answer,
                AttemptEnd::TreeMoved => {}
                AttemptEnd::DependencyMoved => reread_until = None,
            }
            if deadline.is_spent() {
                return Err(moving_tree_failure("search"));
            }
            rift_tracing::debug!(
                component = "read",
                operation = "read.query",
                ?end,
                "files moved during a query, which starts over"
            );
        }
    }

    async fn planned_graph_attempt(
        &self,
        params: QueryParams,
        context: Option<&rift_protocol::context::ReadContext>,
        deadline: RequestDeadline,
    ) -> Result<Json<QueryOutput>, ToolFailure> {
        let Some(context) = context.filter(|context| context.package().is_some()) else {
            return self
                .graph_query_services_attempt(params, context, deadline)
                .await;
        };
        let omitted = super::super::request_plan::PACKAGE_CONTEXT_OMITTED
            .try_with(|omitted| *omitted)
            .unwrap_or(false);
        let query =
            GraphQuery::parse(&params.query, &GraphLimits::default()).map_err(read_failure)?;
        if omitted && self.package_query_reads_project(query).await? {
            self.require_package_worktree().await?;
        }
        let plan = self
            .package_request_plan(context, omitted, deadline)
            .await?;
        // The selected server serves the profile already.
        let read = plan.context.clone().without_owner();
        let Json(mut output) = plan
            .run(Box::pin(plan.server.graph_query_services_attempt(
                params,
                Some(&read),
                deadline,
            )))
            .await?;
        if let QueryReadResult::Results(result) = &mut output.result {
            result.context = Some(plan.answer.clone());
        }
        Ok(Json(output))
    }

    async fn graph_query_services_attempt(
        &self,
        params: QueryParams,
        context: Option<&rift_protocol::context::ReadContext>,
        deadline: RequestDeadline,
    ) -> Result<Json<QueryOutput>, ToolFailure> {
        let plans = self.plan_query_services(&params, context, deadline).await?;
        super::super::request_plan::SERVICE_PLANS
            .scope(
                plans,
                Box::pin(self.graph_query_attempt(params, context, deadline)),
            )
            .await
    }

    /// The body of [`Self::graph_query_in_context`], over one publication.
    async fn graph_query_attempt(
        &self,
        mut params: QueryParams,
        context: Option<&rift_protocol::context::ReadContext>,
        deadline: RequestDeadline,
    ) -> Result<Json<QueryOutput>, ToolFailure> {
        let limits = GraphLimits::default();
        let (resolved, queries) = match Box::pin(
            self.resolved_graph_queries(&params, context, limits, deadline),
        )
        .await?
        {
            Ok(selected) => selected,
            Err(reason) => return Ok(Json(QueryReadResult::Unavailable(reason).into())),
        };
        // The worker has no task-local state. Pass it the deadline after index readiness.
        let deadline = deadline.current();
        let Some(query) = queries.first() else {
            return Ok(Json(
                QueryReadResult::Unavailable(unavailable(SymbolUnavailableReason::NoResultsFound))
                    .into(),
            ));
        };
        let Some(revision) =
            selected_query_revision(&resolved, query, params.revision.as_ref(), &params.context)
                .map_err(read_failure)?
        else {
            return Ok(Json(
                QueryReadResult::Unavailable(unavailable(SymbolUnavailableReason::Selection))
                    .into(),
            ));
        };
        read_recorded_release(&mut params, &revision);
        let search_configuration = &resolved
            .published
            .configuration
            .accepted_for_tool(super::super::wire::ErrorPhase::Read)?
            .search;
        // Every read of the query's retrieval requests comes after this line, so each
        // one meets the scope the accepted workspace selects.
        let queries = queries
            .into_iter()
            .map(|query| query.with_default_scope(&search_configuration.default_scope))
            .collect::<Vec<_>>();
        let query = &queries[0];
        // Each read of the staged files names a tree of its own, so a later page finds the
        // answer of its first page under what the request names.
        let staged = params
            .revision
            .as_ref()
            .filter(|_| resolved.published.reads.serves_staged());
        // A file that only got a new time moves the served revision and no row.
        let text_revision = resolved
            .published
            .reads
            .text_revision()
            .map_err(read_failure)?;
        let served = resolved.opening_revision.is_none()
            && matches!(revision.point(), RevisionPoint::Tree(_));
        let key = query_key(
            query,
            params.language,
            staged.unwrap_or(if served { &text_revision } else { &revision }),
            resolved.published.epoch,
            &params.context,
        )
        .and_then(|key| key.with_settings(&resolved))
        .map_err(read_failure)?;
        let configuration = search_configuration.query.clone();
        let limits = limits
            .with_resolutions_max(configuration.resolutions)
            .with_evaluation_deadline(deadline.at().into_std(), deadline.budget());
        let continues = params.page > 1;
        let named = params.revision.as_ref() == Some(&revision)
            && query
                .retrieval_requests()
                .iter()
                .all(|selection| selection.context.is_none());
        if continues || named {
            let paging = (params.page, params.max_results, params.include.clone());
            let kept = self
                .retained_query_page(
                    key.clone(),
                    paging,
                    revision.clone(),
                    configuration,
                    deadline,
                    resolved.published.engine_inventory.targets.clone(),
                )
                .await?;
            if let Some(output) = kept {
                return Ok(output);
            }
        }
        let answer =
            Box::pin(self.evaluate_queries(&resolved, queries, limits, deadline, &params, key))
                .await
                .transpose()
                .ok_or_else(captured_edges_busy)?;
        let answered = answer
            .as_ref()
            .is_ok_and(|output| !matches!(output.result, QueryReadResult::Unavailable(_)));
        if !answered && resolved.read != StoreRead::Commits {
            self.note_tree_moved_under(&resolved, deadline).await;
        }
        let mut output = answer?;
        if let QueryReadResult::Results(answer) = &mut output.result {
            answer.revision = Some(revision);
        }
        Ok(Json(output))
    }

    /// Compares the tree with `resolved` after a read of it gave no answer. A file that moves
    /// under a read fails it for a reason of that read; the comparison notes the move, and the
    /// query starts over.
    async fn note_tree_moved_under(
        &self,
        resolved: &super::super::ResolvedWorkspace,
        deadline: RequestDeadline,
    ) {
        if deadline.is_spent() || tree_ended_attempt() {
            return;
        }
        let compared = Box::pin(self.accept_unmoved_tree(resolved));
        if let Ok(Err(error)) = tokio::time::timeout_at(deadline.at(), compared).await {
            rift_tracing::debug!(
                component = "read",
                operation = "read.query",
                %error,
                "a read of a query failed, and the tree is not the one it read"
            );
        }
    }

    /// Reads what `queries` select from `resolved`, and evaluates them over it.
    /// No worker for the captured edges returns `None`. Checking the tree again
    /// on the same workers would spend the rest of the request in their queue.
    async fn evaluate_queries(
        &self,
        resolved: &super::super::ResolvedWorkspace,
        queries: Vec<GraphQuery>,
        limits: GraphLimits,
        deadline: RequestDeadline,
        params: &QueryParams,
        key: QueryKey,
    ) -> Result<Option<QueryOutput>, ToolFailure> {
        edges::retained::QuerySources::begin();
        let snapshots = Arc::new(rift_history_store::StoreSnapshots::default());
        let prepared = super::super::GRAPH_HISTORY.scope(
            Arc::clone(&snapshots),
            self.prepare_graphs(resolved, queries, limits, deadline, params),
        );
        // Check that graph preparation is Send separately from the outer query scope.
        let prepared: futures_util::future::BoxFuture<'_, _> = Box::pin(prepared);
        let graphs = match prepared.await? {
            Ok(graphs) => graphs,
            Err(GraphUnavailable::WorkersBusy) => return Ok(None),
            Err(GraphUnavailable::Search(reason)) => {
                return Ok(Some(QueryReadResult::Unavailable(reason).into()));
            }
        };
        let captured = graphs.iter().any(|(_, graph)| graph.acquired.check_expired);
        let paging = (params.page, params.max_results, params.include.clone());
        let views = Arc::clone(&self.local_views);
        let lists_few_hits = lists_few_hits(&graphs);
        let targets = edges::retained::QuerySources::take();
        let evaluate = move |cancellation: &QueryCancellation| {
            AcquiredGraph::evaluate(
                graphs,
                (deadline, snapshots),
                cancellation,
                &views,
                paging,
                key,
                targets,
            )
        };
        let answer = async {
            if lists_few_hits {
                self.lanes.run_short_query("search hits", evaluate).await
            } else {
                self.lanes.run_graph_query("graph query", evaluate).await
            }
            .map_err(read_failure)
        };
        graph_worker(deadline, captured, Box::pin(answer)).await
    }

    async fn prepare_graphs(
        &self,
        resolved: &super::super::ResolvedWorkspace,
        queries: Vec<GraphQuery>,
        limits: GraphLimits,
        deadline: RequestDeadline,
        params: &QueryParams,
    ) -> Result<Result<Vec<(GraphQuery, AcquiredGraph)>, GraphUnavailable>, ToolFailure> {
        let requested = params.revision.as_ref();
        let mut graphs = Vec::new();
        for query in queries {
            match Box::pin(self.prepare_graph(
                resolved,
                &query,
                limits,
                deadline,
                requested,
                &params.context,
            ))
            .await?
            {
                Ok(graph) => graphs.push((query, graph)),
                Err(reason) => return Ok(Err(reason)),
            }
        }
        Ok(Ok(graphs))
    }

    /// A page of the kept answer `key` names; `None` when none is kept. A later page reads
    /// the answer its first page came from. A first page takes one only from its own epoch.
    async fn retained_query_page(
        &self,
        key: QueryKey,
        paging: (u64, u64, rift_protocol::query::QueryInclude),
        revision: rift_protocol::revision::Revision,
        configuration: QueryConfiguration,
        deadline: RequestDeadline,
        active: edges::retained::RetainedTargets,
    ) -> Result<Option<Json<QueryOutput>>, ToolFailure> {
        let views = Arc::clone(&self.local_views);
        answered_by(
            deadline.at(),
            self.lanes.read.run("retained query page", move || {
                let Some((view, bytes, material)) = views.get().and_then(|views| {
                    views.query_with_witnesses::<QueryMaterial>(&key.answer, paging.1)
                }) else {
                    return Ok(None);
                };
                let (epoch, answer, warnings, display): KeptAnswer =
                    serde_json::from_slice(&bytes).map_err(encoding_failure)?;
                if paging.0 == 1 && epoch != key.epoch {
                    return Ok(None);
                }
                let window = material.as_ref().and_then(|held| held.symbols.as_ref());
                if window
                    .is_some_and(|page| paging.0 != 1 || usize::try_from(paging.1) != Ok(page.size))
                {
                    // Replay the ordered scan against the same revision, keeping the view.
                    return Ok(None);
                }
                let mut output = query_page(
                    Some(&view),
                    &answer,
                    QueryPageOptions {
                        window_total: window.map(|page| page.total),
                        include: paging.2,
                        configuration: &configuration,
                        page: paging.0,
                        max_results: paging.1,
                        warnings,
                        display,
                    },
                )?;
                if let QueryReadResult::Results(answer) = &mut output.result {
                    answer.revision = Some(revision);
                }
                if let Some(held) = material {
                    retained::publish(&output, &held.targets, Some(&active));
                }
                Ok(Some(Json(output)))
            }),
        )
        .await
        .map_err(|late| read_failure(late_failure(late, deadline.budget())))?
        .map_err(read_failure)
    }

    /// Acquires what `query` reads from `resolved`, the publication whose accepted
    /// configuration already selected the query's default scope.
    async fn prepare_graph(
        &self,
        resolved: &super::super::ResolvedWorkspace,
        query: &GraphQuery,
        limits: GraphLimits,
        deadline: RequestDeadline,
        requested_revision: Option<&rift_protocol::revision::Revision>,
        context: &rift_protocol::identity::SymbolNamespace,
    ) -> Result<Result<AcquiredGraph, GraphUnavailable>, ToolFailure> {
        let selected = query.adjacency_selection();
        let reads_local = selected.is_none() || query.names_local_graph();
        let local_semantics = reads_local.then(|| query.semantic_inventory()).flatten();
        let selected = selected.filter(|_| local_semantics.is_none());
        let configuration = resolved
            .published
            .configuration
            .search_configuration()
            .query;
        let exact = match answered_by(
            deadline.at(),
            Box::pin(self.acquire_exact_graph(
                resolved,
                query,
                requested_revision,
                context,
                deadline,
            )),
        )
        .await
        .map_err(|late| read_failure(late_failure(late, deadline.budget())))?
        {
            Ok(Ok(exact)) => exact,
            Ok(Err(reason)) => return Ok(Err(GraphUnavailable::Search(reason))),
            Err(error) if error.slug() == errors::server::search_coverage_unavailable::SLUG => {
                return Ok(Err(GraphUnavailable::Search(unavailable(
                    SymbolUnavailableReason::NoResultsFound,
                ))));
            }
            Err(error) => return Err(read_failure(error)),
        };
        if !configuration.local_symbol_inventory
            && selected.is_none()
            && needs_local_symbol_inventory(query, local_semantics)
        {
            return Err(read_failure(not_served(
                "a query over all local symbols ([search.query] local_symbol_inventory is false)",
            )));
        }
        let mut acquired = match self
            .prepare_edges(
                resolved,
                query,
                selected.as_ref(),
                local_semantics,
                deadline,
                context,
            )
            .await?
        {
            Ok(acquired) => acquired,
            Err(reason) => return Ok(Err(GraphUnavailable::Search(reason))),
        };
        let reads_current_tree =
            resolved.read != StoreRead::Commits && !resolved.published.serves_git_files();
        // The searches take over the publication this query compared with the tree only where
        // the comparison after them starts the query over for a tree that moved meanwhile.
        let compared = reads_current_tree.then_some(resolved);
        // A SERVICE search can need the same workers as the final evaluation.
        let search = crate::server::LIST_DEADLINE.scope(
            deadline,
            self.prepare_retrievals(resolved, compared, query, deadline),
        );
        let retrieved =
            match graph_worker(deadline, acquired.check_expired, Box::pin(search)).await? {
                Some(Ok(retrieved)) => retrieved,
                Some(Err(reason)) => return Ok(Err(GraphUnavailable::Search(reason))),
                None => return Ok(Err(GraphUnavailable::WorkersBusy)),
            };
        if let Err(reason) = accept_acquired_publications(&acquired, exact.as_ref(), &retrieved) {
            return Ok(Err(GraphUnavailable::Search(unavailable(reason.reason()))));
        }
        let reads = Arc::clone(&resolved.published.reads);
        let mut warnings = acquired.take_warnings();
        if resolved.read != StoreRead::Commits {
            warnings.extend(local_semantics.and_then(|_| reads.edge_identity_warning()));
        }
        add_read_warnings(
            &mut warnings,
            resolved.read,
            || reads.moving_sources(),
            &retrieved,
        );
        Ok(Ok(AcquiredGraph {
            limits,
            reads,
            selected,
            local_semantics,
            acquired,
            exact,
            retrieved,
            configuration,
            warnings,
        }))
    }

    /// Whether the tree still matches `resolved` once the searches of a query are done. A
    /// query whose time ends before that is known took too long: the same query would again.
    pub(super) async fn searched_tree_matches(
        &self,
        resolved: &super::super::ResolvedWorkspace,
        deadline: RequestDeadline,
    ) -> Result<bool, ToolFailure> {
        let late = || read_failure(deadline_failure(deadline.budget()));
        if deadline.is_spent() {
            return Err(late());
        }
        let matches = Box::pin(self.engine_tree_matches(resolved));
        tokio::time::timeout_at(deadline.at(), matches)
            .await
            .map_err(|_elapsed| late())?
    }

    async fn prepare_retrievals(
        &self,
        resolved: &super::super::ResolvedWorkspace,
        compared: Option<&super::super::ResolvedWorkspace>,
        query: &GraphQuery,
        deadline: RequestDeadline,
    ) -> Result<Result<Vec<AcquiredRetrieval>, SearchUnavailable>, ToolFailure> {
        use edges::FlowAcquisition;

        let mut retrieved = Vec::new();
        for selection in query.retrieval_requests() {
            let plan = selection
                .flow_limit
                .and_then(|_| super::super::request_plan::service_plan(selection));
            let server = plan.as_ref().map_or(self, |plan| &plan.server);
            let selected;
            let workspace = if let Some(plan) = &plan {
                selected = server.service_workspace(plan, query, deadline).await?;
                &selected
            } else {
                resolved
            };
            let acquisition = FlowAcquisition::new(server, workspace, deadline);
            if let Some(anchor) = selection.flow_from.as_ref().or(selection.flow_to.as_ref()) {
                let acquired = Box::pin(acquisition.directed(selection, anchor)).await;
                let flows = match acquired {
                    Ok(flows) => flows,
                    Err(error) if lacks_coverage(&error) => {
                        return Ok(Err(unavailable(SymbolUnavailableReason::NoResultsFound)));
                    }
                    Err(error) => return Err(read_failure(error)),
                };
                let flow_view = if plan.is_some() {
                    let input = workspace
                        .published
                        .reads
                        .local_search_view_input()
                        .map_err(read_failure)?;
                    let limits = server.retrieval_views.limits_for(
                        &workspace
                            .published
                            .configuration
                            .search_configuration()
                            .query,
                    );
                    Some(
                        server
                            .retrieval_views
                            .capture(input, limits)
                            .map_err(read_failure)?
                            .ok_or_else(|| read_failure(retention_failure()))?,
                    )
                } else {
                    None
                };
                retrieved.push(AcquiredRetrieval {
                    result: None,
                    publication: flows.publication.clone(),
                    flows: Some(flows),
                    flow_view,
                });
                continue;
            }
            let retrieval = Box::pin(self.query_retrieval(selection, compared));
            let (result, publication) = match retrieval.await? {
                Ok(result) => result,
                Err(reason) => return Ok(Err(reason)),
            };
            let flows = if let Some(limit) = selection.flow_limit {
                let ranked = result.as_ref();
                let ranked_rows = ranked.results.len();
                let flow_acquisition = &acquisition;
                let acquired = rift_tracing::traced!(
                    component = "search",
                    operation = "search.flows.acquire",
                    ranked_rows = ranked_rows,
                    async move {
                        Box::pin(flow_acquisition.acquire(ranked, limit, selection.flow_page)).await
                    }
                )
                .await;
                match acquired {
                    Ok(flows) => Some(flows),
                    Err(error) if lacks_coverage(&error) => {
                        return Ok(Err(unavailable(SymbolUnavailableReason::NoResultsFound)));
                    }
                    Err(error) => return Err(read_failure(error)),
                }
            } else {
                None
            };
            retrieved.push(AcquiredRetrieval {
                result: Some(result),
                flow_view: None,
                flows,
                publication,
            });
        }
        if !retrieved.is_empty()
            && compared.is_some()
            && !self.searched_tree_matches(resolved, deadline).await?
        {
            return Err(read_failure(refuse_moved_tree("search")));
        }
        Ok(Ok(retrieved))
    }

    async fn service_workspace(
        &self,
        plan: &crate::server::request_plan::RepositoryRequestPlan,
        query: &GraphQuery,
        deadline: RequestDeadline,
    ) -> Result<super::super::ResolvedWorkspace, ToolFailure> {
        let params = QueryParams {
            revision: plan.revision()?,
            ..QueryParams::default()
        };
        // A ranked search needs documentation. Request it with its graph so
        // both the ranking and the walk can use one snapshot.
        let read = if plan.answer.commit.is_some() {
            store_read(query)
        } else {
            StoreRead::Unread
        };
        plan.run(Box::pin(
            self.graph_workspace(&params, query, read, None, deadline),
        ))
        .await
    }
    async fn prepare_edges(
        &self,
        resolved: &super::super::ResolvedWorkspace,
        query: &GraphQuery,
        selected: Option<&AdjacencySelection>,
        local_semantics: Option<SemanticInventory>,
        deadline: RequestDeadline,
        context: &rift_protocol::identity::SymbolNamespace,
    ) -> Result<Result<AcquiredAdjacency, SearchUnavailable>, ToolFailure> {
        if selected.is_some() && query.names_local_graph() {
            return Err(read_failure(not_served(
                "a walk over edges in a query that selects its graph with FROM or GRAPH; leave out \
                 that clause",
            )));
        }
        let reads_no_edges = query.symbol_selection().is_some()
            || query.history_selection().is_some()
            || query.syntax_element_selection().is_some()
            || query.reads_only_package_namespaces()
            || !query.reads_base();
        if selected.is_none() && local_semantics.is_none() && !reads_no_edges {
            return Err(read_failure(not_served(query.unserved())));
        }
        let acquire = async {
            if let Some(selected) = selected {
                let rows_stand = !query.is_exact();
                self.acquire_adjacency(resolved, selected, rows_stand, deadline, context)
                    .await
            } else if let Some(required) = local_semantics {
                Ok(Ok(self
                    .acquire_semantic_inventory(resolved, required, query, deadline)
                    .await?))
            } else {
                Ok(Ok(AcquiredAdjacency::default()))
            }
        };
        let result = match answered_by(deadline.at(), Box::pin(acquire)).await {
            Ok(result) => result,
            Err(late) => {
                return Err(read_failure(self.edges_failure(deadline, Some(late)).await));
            }
        };
        match result {
            Err(error) if error.slug() == errors::lsp::engine_analyzing::SLUG => {
                Err(read_failure(self.edges_failure(deadline, None).await))
            }
            Ok(acquired) => acquired.map(Ok).map_err(read_failure),
            Err(error) if lacks_coverage(&error) => {
                Ok(Err(unavailable(SymbolUnavailableReason::NoResultsFound)))
            }
            Err(error) => Err(read_failure(error)),
        }
    }
}

#[derive(Debug)]
enum GraphUnavailable {
    Search(SearchUnavailable),
    WorkersBusy,
}

/// An abandoned check can still hold every worker. Give both retrieval and
/// evaluation the same cutoff for admission. Running work keeps its deadline.
async fn graph_worker<T>(
    deadline: RequestDeadline,
    captured: bool,
    answer: impl Future<Output = Result<T, ToolFailure>>,
) -> Result<Option<T>, ToolFailure> {
    let read = async {
        if captured {
            let reserve = deadline.at() - deadline.graph_check_end();
            crate::blocking::admitted_by(deadline.at() - reserve / 2, answer).await
        } else {
            Some(answer.await)
        }
    };
    answered_by(deadline.at(), read)
        .await
        .map_err(|late| read_failure(late_failure(late, deadline.budget())))?
        .transpose()
}

fn captured_edges_busy() -> ToolFailure {
    let error = errors::server::read_unavailable()
        .operation("graph query")
        .detail("the language server check took too long and no worker was free to evaluate the captured edges")
        .error();
    rift_tracing::warn!(
        component = "read",
        operation = "read.edges",
        %error,
        "no worker was free to evaluate the captured edges"
    );
    read_failure(error)
}

/// Whether evaluating `graphs` only turns the few hits of one search into rows.
fn lists_few_hits(graphs: &[(GraphQuery, AcquiredGraph)]) -> bool {
    let [(query, graph)] = graphs else {
        return false;
    };
    let hits = graph.retrieved.iter();
    query.lists_hits()
        && few_separate_hits(
            hits.filter_map(|search| search.result.as_ref())
                .flat_map(|result| &result.results),
        )
}

/// Whether `hits` are no more than one answer page holds rows, and no two describe the same
/// symbol, as the declarations of an overloaded function do.
///
/// Every hit becomes facts first, whatever the query's own `LIMIT` is. Hits of one symbol
/// share its facts, so each of them meets the values of all the others.
fn few_separate_hits<'a>(hits: impl Iterator<Item = &'a SearchHit>) -> bool {
    let mut symbols = HashSet::new();
    (1..).zip(hits).all(|(count, hit)| {
        let separate = match &hit.hit {
            SearchHitTarget::Symbol { symbol } => symbol
                .fqdn
                .as_ref()
                .is_none_or(|address| symbols.insert(address)),
            _ => true,
        };
        separate && count <= QUERY_MAX_RESULTS
    })
}

fn accept_query_page(params: &QueryParams) -> Result<(), ToolFailure> {
    rift_server::accept_page(params.page).map_err(read_failure)?;
    rift_server::accepted_max_results(params.max_results, rift_protocol::query::QUERY_MAX_RESULTS)
        .map_err(read_failure)?;
    Ok(())
}

/// The package or runtime `params` names, by its release or by its context.
fn named_dependency(
    params: &QueryParams,
) -> Option<rift_protocol::identity::SymbolAddressNamespace> {
    if let Some(revision) = &params.revision
        && let rift_protocol::revision::RevisionPoint::Release(owner, _) = revision.point()
    {
        return Some(owner.clone());
    }
    (!params.context.is_local()).then(|| params.context.address_namespace())
}

/// The refusal of an address that no rule places in one of the locked packages.
fn unplaced_address(
    address: &rift_protocol::identity::SymbolAddress,
    manager: &str,
) -> ToolFailure {
    let module = rift_core::excerpt(&address.path().module().join("/"));
    read_failure(
        errors::server::read_invalid()
            .field("context")
            .violation(format!(
                "no locked package is known to hold `{module}`; name the package in `context`, such as `package=pkg:{manager}/<name>@<version>`"
            ))
            .error(),
    )
}

/// The release source that can establish this address among the accepted dependency entries.
fn release_selection(
    entry: &rift_protocol::dependencies::PackageContextEntry,
    address: &rift_protocol::identity::SymbolAddress,
) -> Result<
    Option<(
        rift_protocol::identity::SymbolAddressNamespace,
        rift_protocol::identity::SourceAddress,
    )>,
    RiftError,
> {
    use rift_protocol::identity::{SourceAddress, SourceNamespace, SourceTarget, SymbolNamespace};
    use rift_syntax::ShippedLanguage;
    if entry.availability != rift_protocol::dependencies::PackageAvailability::Canonical
        || entry.version.is_none()
    {
        return Ok(None);
    }
    let language = rift_syntax::definitions()
        .iter()
        .map(|definition| definition.shipped())
        .find(|language| language.language() == address.language());
    let namespace = match (entry.manager.as_str(), language) {
        ("cargo", Some(ShippedLanguage::Rust)) => SourceNamespace::Cargo,
        ("pypi", Some(ShippedLanguage::Python)) => SourceNamespace::Pypi,
        (
            "npm",
            Some(
                ShippedLanguage::JavaScript
                | ShippedLanguage::TypeScript
                | ShippedLanguage::TypeScriptTsx,
            ),
        ) => SourceNamespace::Npm,
        ("maven", Some(ShippedLanguage::Java | ShippedLanguage::Kotlin)) => SourceNamespace::Maven,
        (rift_dependency::STANDARD_LIBRARY_MANAGER, _) => {
            let Some(library) =
                rift_dependency::StandardLibrary::from_name(&entry.name).filter(|library| {
                    Some(*library)
                        == rift_dependency::StandardLibrary::for_language(
                            &address.language().identity_segment(),
                        )
                })
            else {
                return Ok(None);
            };
            let owner = library.symbol_namespace().address_namespace();
            let source = SourceAddress::builder(
                SourceNamespace::Stdlib,
                SourceTarget::Key(address.to_string()),
            )
            .selector("runtime", library.symbol_runtime())
            .build()?;
            return Ok(Some((owner, source)));
        }
        _ => return Ok(None),
    };
    let Some(registry) = &entry.registry else {
        return Ok(None);
    };
    let owner = SymbolNamespace::Package {
        manager: entry.manager.clone(),
        registry: (),
        name: entry.name.clone(),
    };
    let source = SourceAddress::builder(namespace, SourceTarget::Key(address.to_string()))
        .selector("package", &entry.name)
        .selector("registry", registry)
        .build()?;
    Ok(Some((owner, source)))
}

/// Drops a requested release that `selected` replaced: the recorded release reads the
/// served index, as a read that names no release does.
fn read_recorded_release(params: &mut QueryParams, selected: &rift_protocol::revision::Revision) {
    if params
        .revision
        .as_ref()
        .is_some_and(|requested| requested.release_version().is_some() && requested != selected)
    {
        params.revision = None;
    }
}

/// A collected exact selection uses its dependency publication, while a local query
/// uses the served index revision. Conflicting release selection remains unavailable.
fn selected_query_revision(
    resolved: &super::super::ResolvedWorkspace,
    query: &GraphQuery,
    requested: Option<&rift_protocol::revision::Revision>,
    context: &rift_protocol::identity::SymbolNamespace,
) -> Result<Option<rift_protocol::revision::Revision>, RiftError> {
    if let Some(revision) = resolved.opening_revision.as_deref() {
        return Ok(Some(revision.clone()));
    }
    let Some(requested) = requested.filter(|revision| {
        matches!(
            revision.point(),
            rift_protocol::revision::RevisionPoint::Release(_, _)
        )
    }) else {
        resolved.published.reads.accept_revision(requested)?;
        return resolved.published.reads.served_revision().map(Some);
    };
    let configuration = resolved.published.configuration.global_configuration();
    let owner = context.address_namespace();
    let registry = match &owner {
        rift_protocol::identity::SymbolNamespace::Package { manager, .. } => {
            configuration.registries.for_manager(manager)
        }
        _ => None,
    };
    let dependencies = resolved.published.reads.dependency_context();
    if query.names_local_graph() || query.selected_symbol().is_none() {
        // The release the workspace records is the one its served index already reads.
        let recorded = dependencies
            .select_release_origin(&owner, registry.as_ref(), None)
            .ok()
            .flatten()
            .is_some_and(|(revision, _)| &revision == requested);
        if !recorded {
            return Ok(None);
        }
        return resolved.published.reads.served_revision().map(Some);
    }
    Ok(dependencies
        .select_release_origin(&owner, registry.as_ref(), Some(requested))
        .ok()
        .flatten()
        .filter(|(revision, _)| revision == requested)
        .map(|(revision, _)| revision))
}

/// Adds what the publication and the acquired retrievals warn about.
fn add_read_warnings(
    warnings: &mut Vec<ReadWarning>,
    read: StoreRead,
    moving: impl FnOnce() -> Vec<ReadWarning>,
    retrieved: &[AcquiredRetrieval],
) {
    // For commit-only services the publication supplies settings, not files.
    if read != StoreRead::Commits {
        extend_warnings(warnings, moving());
    }
    let retrieved = retrieved
        .iter()
        .filter_map(|entry| entry.result.as_ref())
        .flat_map(|result| &result.warnings);
    extend_warnings(warnings, retrieved.cloned());
}

fn extend_warnings(target: &mut Vec<ReadWarning>, warnings: impl IntoIterator<Item = ReadWarning>) {
    for warning in warnings {
        if !target.contains(&warning) {
            target.push(warning);
        }
    }
}

struct AcquiredGraph {
    limits: GraphLimits,
    reads: Arc<rift_server::ReadService>,
    selected: Option<AdjacencySelection>,
    local_semantics: Option<SemanticInventory>,
    acquired: AcquiredAdjacency,
    exact: Option<exact::ExactFacts>,
    retrieved: Vec<AcquiredRetrieval>,
    configuration: QueryConfiguration,
    warnings: Vec<ReadWarning>,
}

struct AcquiredRetrieval {
    result: Option<Box<SearchResult>>,
    flows: Option<edges::AcquiredFlows>,
    flow_view: Option<CapturedView>,
    publication: rift_protocol::context::PublicationAgreement,
}

fn accept_acquired_publications(
    acquired: &AcquiredAdjacency,
    exact: Option<&exact::ExactFacts>,
    retrieved: &[AcquiredRetrieval],
) -> Result<(), rift_protocol::context::SelectionUnavailable> {
    use rift_protocol::context::PublicationAgreement;
    let mut agreement = PublicationAgreement::default();
    let observations = std::iter::once(&acquired.publication)
        .chain(exact.map(|exact| &exact.publication))
        .chain(retrieved.iter().map(|retrieved| &retrieved.publication));
    for observation in observations {
        agreement.join(observation)?;
    }
    Ok(())
}

fn project_retrievals(
    query: &GraphQuery,
    retrieved: &mut [AcquiredRetrieval],
    dataset: &mut rift_search::sparql::GraphDatasetBuilder,
    warnings: &mut Vec<ReadWarning>,
) -> Result<(), RiftError> {
    for (selection, entry) in query.retrieval_requests().iter().zip(retrieved) {
        if let Some(flows) = entry.flows.take() {
            let flows = flows.finish(warnings);
            dataset.insert_flows(selection, &flows)?;
        } else if let Some(result) = &entry.result {
            rift_tracing::traced!(
                component = "search",
                operation = "search.retrieval.project",
                ranked_rows = result.results.len(),
                { dataset.insert_retrieval(selection, result) }
            )?;
        }
        // From here on only the view of the result is read.
        if let Some(result) = &mut entry.result {
            result.results = Vec::new();
        }
    }
    Ok(())
}

fn project_local_endpoints(
    input: &rift_server::LocalSymbolViewInput,
    reads: &rift_server::ReadService,
    acquired: &edges::AcquiredAdjacency,
    selected: &rift_search::sparql::AdjacencySelection,
    dataset: &mut rift_search::sparql::GraphDatasetBuilder,
    cancellation: &QueryCancellation,
    deadline: std::time::Instant,
) -> Result<(), RiftError> {
    if !selected.symbol_details && selected.syntax_elements.is_none() {
        return Ok(());
    }
    for endpoint in acquired.local_endpoints() {
        {
            let symbols = rift_search::sparql::SymbolSelection::Identified(endpoint.as_str());
            if let Some(syntax_elements) = selected.syntax_elements {
                input.project_syntax_elements(
                    reads,
                    rift_search::sparql::SyntaxSelection {
                        unit: None,
                        symbols,
                        source: syntax_elements.source,
                    },
                    dataset,
                    cancellation,
                    deadline,
                )?;
            } else {
                input.project_symbols(reads, symbols, dataset, cancellation, deadline)?;
            }
        }
    }
    Ok(())
}

fn project_semantic_inventory(
    reads: &rift_server::ReadService,
    input: &rift_server::LocalSymbolViewInput,
    acquired: &AcquiredAdjacency,
    required: SemanticInventory,
    dataset: &mut rift_search::sparql::GraphDatasetBuilder,
    cancellation: &QueryCancellation,
    deadline: RequestDeadline,
) -> Result<(), RiftError> {
    if required.symbols {
        use rift_search::sparql::SymbolSelection;
        let end = deadline.at().into_std();
        if let Some(symbols) = acquired.named_symbols() {
            for symbol in symbols {
                let selection = SymbolSelection::Identified(symbol.as_str());
                input.project_symbols(reads, selection, dataset, cancellation, end)?;
            }
        } else {
            input.project_symbols(reads, SymbolSelection::All, dataset, cancellation, end)?;
        }
    }
    acquired.project_captured_inventory(dataset, input, reads, cancellation, deadline)?;
    acquired.project_local(
        dataset,
        input,
        rift_search::sparql::SemanticEdges {
            relations: required.edges.relations
                || required.adjacency.references
                || required.adjacency.calls,
            ..required.edges
        },
        required.occurrences,
    )?;
    Ok(())
}

/// Whether a symbol selection needs the captured inventory beyond direct lookups.
const fn reads_inventory(selection: rift_search::sparql::SymbolSelection<'_>) -> bool {
    !matches!(
        selection,
        rift_search::sparql::SymbolSelection::Identified(_)
            | rift_search::sparql::SymbolSelection::AnyIdentified(_)
    )
}

/// Whether the selected projection needs the inventory of local symbol FQDNs.
fn needs_local_symbol_inventory(query: &GraphQuery, semantics: Option<SemanticInventory>) -> bool {
    if let Some(required) = semantics {
        return required.symbols;
    }
    query
        .history_selection()
        .or_else(|| {
            query
                .syntax_element_selection()
                .map(|selection| selection.symbols)
        })
        .or_else(|| query.symbol_selection())
        .is_some_and(reads_inventory)
}

/// What a projection that reads the captured inventory, or one exact selection, reads from.
#[derive(Clone, Copy)]
struct InventoryProjection<'read> {
    query: &'read GraphQuery,
    input: &'read rift_server::LocalSymbolViewInput,
    reads: &'read rift_server::ReadService,
    acquired: &'read AcquiredAdjacency,
    local_semantics: Option<SemanticInventory>,
    exact: Option<&'read exact::ExactFacts>,
}

/// Projects the local facts a query without an adjacency selection reads. Returns whether
/// the projection read the captured inventory rather than one exact identity.
fn project_inventory(
    projection: InventoryProjection<'_>,
    symbols: Option<&mut rift_search::sparql::NameWindow>,
    dataset: &mut rift_search::sparql::GraphDatasetBuilder,
    cancellation: &QueryCancellation,
    deadline: RequestDeadline,
    snapshots: &rift_history_store::StoreSnapshots,
) -> Result<bool, RiftError> {
    let InventoryProjection {
        query,
        input,
        reads,
        acquired,
        local_semantics,
        exact,
    } = projection;
    if let Some(required) = local_semantics {
        return project_semantic_inventory(
            reads,
            input,
            acquired,
            required,
            dataset,
            cancellation,
            deadline,
        )
        .map(|()| true);
    }
    if let Some(exact) = exact {
        exact.project(dataset)?;
        return Ok(false);
    }
    if let Some(selection) = query.history_selection() {
        input.project_history_with(
            reads,
            snapshots,
            selection,
            dataset,
            cancellation,
            deadline.at().into_std(),
        )?;
        return Ok(reads_inventory(selection));
    }
    if let Some(selection) = query.syntax_element_selection() {
        input.project_syntax_elements(
            reads,
            selection,
            dataset,
            cancellation,
            deadline.at().into_std(),
        )?;
        return Ok(reads_inventory(selection.symbols));
    }
    if let Some(window) = symbols {
        input.project_name_window(
            reads,
            window,
            dataset,
            cancellation,
            deadline.at().into_std(),
        )?;
        return Ok(true);
    }
    if let Some(selection) = query.symbol_selection() {
        input.project_symbol_rows(
            reads,
            selection,
            query.symbol_scan().as_ref(),
            dataset,
            cancellation,
            deadline.at().into_std(),
        )?;
        return Ok(reads_inventory(selection));
    }
    Ok(false)
}

fn constrain_provider_expiry<'view>(
    view: &mut CapturedView,
    providers: impl Iterator<Item = &'view CapturedView>,
) -> Result<bool, RiftError> {
    let now = SystemTime::now();
    let mut expiry = crate::proxy::captured_expiry(view)?;
    for provider in providers {
        let selected = crate::proxy::captured_expiry(provider)?;
        if selected <= now {
            return Ok(false);
        }
        if selected < expiry {
            view.expires_at.clone_from(&provider.expires_at);
            expiry = selected;
        }
    }
    Ok(true)
}

#[derive(Default)]
struct Projection {
    symbols: Option<rift_search::sparql::NameWindow>,
    acquired: Vec<AcquiredAdjacency>,
    retrieved: Vec<AcquiredRetrieval>,
    warnings: Vec<ReadWarning>,
    missing_names: bool,
}
impl AcquiredGraph {
    fn project(
        self,
        query: &GraphQuery,
        dataset: &mut rift_search::sparql::GraphDatasetBuilder,
        projection: &mut Projection,
        cancellation: &QueryCancellation,
        deadline: RequestDeadline,
        snapshots: &rift_history_store::StoreSnapshots,
    ) -> Result<bool, RiftError> {
        let Self {
            limits: _,
            reads,
            selected,
            local_semantics,
            acquired,
            exact,
            mut retrieved,
            configuration: _,
            mut warnings,
        } = self;
        record_acquired_gaps(&acquired, &mut warnings);
        let mut acquired = acquired.settle_claims(&reads)?;
        if query.reads_names() {
            let kinds = acquired.project_endpoint_names(&reads, dataset, cancellation)?;
            if !kinds.is_empty() {
                projection.missing_names = true;
                warnings.push(ReadWarning::EdgeCoverageMissing {
                        kinds: kinds.into_iter().collect(),
                        detail: "Some endpoints without captured declarations have no established name. Joins on their names may omit rows.".to_owned(),
                    });
            }
        }
        let input = reads.local_search_view_input()?;

        if let Some(selected) = &selected {
            if let Err(error) =
                acquired.project(dataset, selected, &input, query.edge_reification())
            {
                if lacks_coverage(&error) {
                    return Ok(false);
                }
                return Err(error);
            }
            project_local_endpoints(
                &input,
                &reads,
                &acquired,
                selected,
                dataset,
                cancellation,
                deadline.at().into_std(),
            )?;
        } else {
            let inventory_read = project_inventory(
                InventoryProjection {
                    query,
                    input: &input,
                    reads: &reads,
                    acquired: &acquired,
                    local_semantics,
                    exact: exact.as_ref(),
                },
                projection.symbols.as_mut(),
                dataset,
                cancellation,
                deadline,
                snapshots,
            )?;
            if inventory_read {
                extend_warnings(&mut warnings, input.warnings()?);
            }
        }
        project_retrievals(query, &mut retrieved, dataset, &mut warnings)?;
        if query.names_local_graph() {
            dataset.publish_local_graph();
        }
        extend_warnings(&mut projection.warnings, warnings);
        projection.acquired.push(acquired);
        projection.retrieved.extend(retrieved);
        Ok(true)
    }

    fn evaluate(
        graphs: Vec<(GraphQuery, Self)>,
        (deadline, snapshots): (RequestDeadline, Arc<rift_history_store::StoreSnapshots>),
        cancellation: &QueryCancellation,
        views: &std::sync::OnceLock<rift_server::LocalSymbolViews>,
        paging: (u64, u64, rift_protocol::query::QueryInclude),
        key: QueryKey,
        sources: edges::retained::QuerySources,
    ) -> Result<QueryOutput, RiftError> {
        let (query, first) = &graphs[0];
        let query = query.clone();
        let configuration = first.configuration.clone();
        let reads = Arc::clone(&first.reads);
        let input = reads.local_search_view_input()?;
        let mut dataset = local_graph(&query, first.limits, &reads, cancellation)?;
        let symbols = if graphs.len() == 1
            && first.selected.is_none()
            && first.local_semantics.is_none()
            && first.exact.is_none()
        {
            query.ordered_symbol_name(&Pagination::new(paging.0, paging.1, 0))
        } else {
            None
        };
        let mut projection = Projection {
            symbols,
            ..Projection::default()
        };
        for (query, graph) in graphs {
            if !graph.project(
                &query,
                &mut dataset,
                &mut projection,
                cancellation,
                deadline,
                &snapshots,
            )? {
                return Ok(query_unavailable(SymbolUnavailableReason::NoResultsFound).into());
            }
        }
        let Projection {
            symbols,
            acquired: all_acquired,
            retrieved: all_retrieved,
            warnings: all_warnings,
            missing_names,
        } = projection;
        drop(snapshots);
        let dataset = dataset.build_cancellable(cancellation)?;
        let answer = match evaluate_local_graph(&dataset, &query, symbols.as_ref(), cancellation)? {
            Ok(answer) => answer,
            Err(reason) => return Ok(query_unavailable(reason).into()),
        };
        drop(dataset);
        if let Some(refusal) = missing_answer(
            &answer,
            missing_names,
            all_acquired.iter().any(AcquiredAdjacency::left_out_steps),
            &all_warnings,
        ) {
            return Ok(refusal.into());
        }
        let views = views.get().ok_or_else(retention_failure)?;
        let material = Arc::new(QueryMaterial {
            targets: retained::select(sources, &answer, cancellation)?,
            symbols,
        });
        let retention = QueryRetention {
            key,
            answer: &answer,
            configuration: &configuration,
            paging,
            warnings: all_warnings,
            acquired: &all_acquired,
            retrieved: &all_retrieved,
            material: Arc::clone(&material),
        };
        let output = retention.store(views, input, cancellation)?;
        retained::publish(&output, &material.targets, None);
        Ok(output)
    }
}

fn missing_answer(
    answer: &QueryAnswer,
    missing_names: bool,
    missing_steps: bool,
    warnings: &[ReadWarning],
) -> Option<QueryReadResult> {
    let empty = match answer {
        QueryAnswer::Bindings { bindings, .. } => {
            bindings.is_empty() && (missing_names || missing_steps)
        }
        QueryAnswer::Graph { triples } => triples.is_empty() && missing_names,
        QueryAnswer::Boolean { .. } => false,
    };
    empty.then(|| {
        QueryReadResult::Unavailable(SearchUnavailable::Unavailable {
            reason: SymbolUnavailableReason::NoResultsFound,
            view: None,
            warnings: warnings.to_vec(),
        })
    })
}

fn record_acquired_gaps(acquired: &AcquiredAdjacency, warnings: &mut Vec<ReadWarning>) {
    if acquired.is_incomplete() {
        warnings.push(ReadWarning::EdgeCoverageMissing {
            kinds: Vec::new(),
            detail: "some selected edges have no established provider facts".to_owned(),
        });
    }
}

fn local_graph(
    query: &GraphQuery,
    limits: GraphLimits,
    reads: &rift_server::ReadService,
    cancellation: &QueryCancellation,
) -> Result<rift_search::sparql::GraphDatasetBuilder, RiftError> {
    let mut dataset = GraphDataset::builder(limits).cancelled_by(cancellation);
    if query.reads_package_namespaces() {
        for namespace in reads.dependency_context().package_namespaces() {
            if cancellation.is_cancelled() {
                return errors::search::query_cancelled().fail();
            }
            dataset.insert(GraphFact::PackageNamespace(namespace))?;
        }
    }
    Ok(dataset)
}

/// Names one answer, and the epoch of the publication it is read from.
///
/// The epoch stands apart from the name: files the index leaves out move it too, and the
/// later pages of an answer keep their first page's answer across such a move. So does the
/// time of an indexed file whose text stays, because the name holds the revision of the text.
#[derive(Clone, Debug, Eq, PartialEq)]
struct QueryKey {
    answer: Vec<u8>,
    epoch: u64,
    /// Whether the query orders its rows.
    ordered: bool,
    contexts: Vec<rift_protocol::query::QueryServiceContext>,
}

impl QueryKey {
    /// Settings can change before the watcher advances the epoch.
    fn with_settings(
        mut self,
        resolved: &super::super::ResolvedWorkspace,
    ) -> Result<Self, RiftError> {
        let settings = &resolved.published.configuration.accepted;
        serde_json::to_writer(&mut self.answer, &settings.as_ref().ok())
            .map_err(encoding_failure)?;
        Ok(self)
    }
}

/// What a kept answer holds for its pages, with the epoch it was read at.
type KeptAnswer = (u64, QueryAnswer, Vec<ReadWarning>, QueryDisplay);

/// Most kept answers one evaluation is compared with before it is stored.
const COMPARISONS_MAX: usize = 8;

/// Material shared with later pages, charged to the same bound as the encoded rows.
#[derive(Default)]
struct QueryMaterial {
    targets: edges::retained::QueryTargets,
    symbols: Option<rift_search::sparql::NameWindow>,
}

impl QueryMaterial {
    fn is_empty(&self) -> bool {
        self.targets.is_empty() && self.symbols.is_none()
    }

    fn bytes(&self) -> usize {
        let targets = if self.targets.is_empty() {
            0
        } else {
            self.targets.bytes()
        };
        targets.saturating_add(self.symbols.as_ref().map_or(0, |rows| rows.omitted_bytes))
    }
}

struct QueryRetention<'answer> {
    key: QueryKey,
    answer: &'answer QueryAnswer,
    configuration: &'answer QueryConfiguration,
    paging: (u64, u64, rift_protocol::query::QueryInclude),
    warnings: Vec<ReadWarning>,
    acquired: &'answer [AcquiredAdjacency],
    retrieved: &'answer [AcquiredRetrieval],
    material: Arc<QueryMaterial>,
}

impl QueryRetention<'_> {
    /// Keeps the answer for its later pages and answers the page asked for.
    ///
    /// For a query without an order, a kept answer with the same rows keeps the order it has:
    /// another reader may be between two of its pages. An ordered query and an answer of one
    /// page always answer anew. The two are compared outside the lock, so that a large answer
    /// holds up no other reader; when another reader stored one meanwhile, that one is
    /// compared, at most [`COMPARISONS_MAX`] times in all.
    ///
    /// A name window is scanned again on its revision and continues the retained view.
    /// Without a retained answer [`unkept_page`] refuses every later page with rows.
    fn store(
        self,
        views: &rift_server::LocalSymbolViews,
        input: rift_server::LocalSymbolViewInput,
        cancellation: &QueryCancellation,
    ) -> Result<QueryOutput, RiftError> {
        static STORING: std::sync::Mutex<()> = std::sync::Mutex::new(());
        if let Some(window) = &self.material.symbols
            && let Some((view, bytes, Some(material))) =
                views.query_with_witnesses::<QueryMaterial>(&self.key.answer, self.paging.1)
            && material
                .symbols
                .as_ref()
                .is_some_and(|first| first.total == window.total)
        {
            let (epoch, _, warnings, display): KeptAnswer =
                serde_json::from_slice(&bytes).map_err(encoding_failure)?;
            if self.paging.0 > 1
                || (epoch == self.key.epoch
                    && self.warnings == warnings
                    && display.contexts == self.key.contexts)
            {
                let mut options = self.page_options(display);
                options.warnings = warnings;
                return query_page(Some(&view), self.answer, options);
            }
        }
        if self.paging.0 > 1 {
            let display =
                QueryDisplay::for_answer(self.answer).with_contexts(self.key.contexts.clone());
            return unkept_page(self.answer, self.page_options(display));
        }
        let rows = match self.answer {
            QueryAnswer::Bindings { bindings, .. } => self
                .material
                .symbols
                .as_ref()
                .map_or(bindings.len(), |rows| rows.total),
            QueryAnswer::Graph { triples } => triples.len(),
            QueryAnswer::Boolean { .. } => 1,
        };
        let pagination = Pagination::new(1, self.paging.1, u64::try_from(rows).unwrap_or(u64::MAX));
        let compares = pagination.pages > 1 && !self.key.ordered;
        let lookup =
            || views.query_with_witnesses::<QueryMaterial>(&self.key.answer, self.paging.1);
        let mut held = compares.then(lookup).flatten();
        let mut comparisons = 1;
        loop {
            let alike = match &held {
                Some((view, bytes, _)) => {
                    let kept: KeptAnswer =
                        serde_json::from_slice(bytes).map_err(encoding_failure)?;
                    (sorted_rows(&kept.1)? == sorted_rows(self.answer)?).then_some((view, kept))
                }
                None => None,
            };
            if let Some((view, (epoch, older, warnings, display))) = &alike
                && self.material.is_empty()
                && held
                    .as_ref()
                    .is_some_and(|(_, _, targets)| targets.is_none())
                && *epoch == self.key.epoch
                && *warnings == self.warnings
                && display.contexts == self.key.contexts
            {
                return query_page(Some(view), older, self.page_options(display.clone()));
            }
            let answer = alike
                .as_ref()
                .map_or(self.answer, |(_, (_, older, ..))| older);
            let display = QueryDisplay::for_answer(answer)
                .with_blank_prefix(
                    self.material
                        .symbols
                        .as_ref()
                        .map_or(0, |rows| rows.blank_prefix),
                )
                .with_contexts(self.key.contexts.clone());
            let kept = (self.key.epoch, answer, &self.warnings, &display);
            let bytes = serde_json::to_vec(&kept).map_err(encoding_failure)?;
            let storing = STORING
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let now = lookup();
            let same = match (&held, &now) {
                (Some((_, before, _)), Some((_, stored, _))) => Arc::ptr_eq(before, stored),
                (_, stored) => stored.is_none(),
            };
            if same || !compares || comparisons == COMPARISONS_MAX {
                return self.capture(
                    views,
                    input,
                    (answer, bytes, display),
                    &pagination,
                    cancellation,
                );
            }
            drop(storing);
            held = now;
            comparisons += 1;
        }
    }

    fn capture(
        &self,
        views: &rift_server::LocalSymbolViews,
        input: rift_server::LocalSymbolViewInput,
        (answer, bytes, display): (&QueryAnswer, Vec<u8>, QueryDisplay),
        pagination: &Pagination,
        cancellation: &QueryCancellation,
    ) -> Result<QueryOutput, RiftError> {
        let expires = self
            .provider_views()
            .map(crate::proxy::captured_expiry)
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .min();
        let mut input = input.with_query(self.key.answer.clone(), bytes, expires, pagination);
        if !self.material.is_empty() {
            input = input.with_query_witnesses(Arc::clone(&self.material), self.material.bytes());
        }
        let mut response = None;
        let limits = views.limits_for(self.configuration);
        views.capture_with(input, limits, |view| {
            let mut view = view.clone();
            if !constrain_provider_expiry(&mut view, self.provider_views())? {
                response = Some(query_unavailable(SymbolUnavailableReason::ViewExpired).into());
                return Ok(false);
            }
            if cancellation.is_cancelled() {
                return errors::search::query_cancelled().fail();
            }
            response = Some(query_page(Some(&view), answer, self.page_options(display))?);
            Ok(true)
        })?;
        response.ok_or_else(|| errors::core::server_memory_limit().error())
    }

    fn page_options(&self, display: QueryDisplay) -> QueryPageOptions<'_> {
        QueryPageOptions {
            window_total: self.material.symbols.as_ref().map(|page| page.total),
            include: self.paging.2.clone(),
            configuration: self.configuration,
            page: self.paging.0,
            max_results: self.paging.1,
            warnings: self.warnings.clone(),
            display,
        }
    }

    fn provider_views(&self) -> impl Iterator<Item = &CapturedView> {
        self.acquired
            .iter()
            .filter_map(AcquiredAdjacency::remote_view)
            .chain(self.retrieved.iter().filter_map(|entry| {
                entry
                    .flow_view
                    .as_ref()
                    .or_else(|| entry.result.as_ref()?.view.as_ref())
            }))
    }
}

/// The rows of `answer` in one order, whichever order the evaluation gave them.
fn sorted_rows(answer: &QueryAnswer) -> Result<Vec<String>, RiftError> {
    let rows: Result<Vec<_>, _> = match answer {
        QueryAnswer::Bindings { bindings, .. } => {
            bindings.iter().map(serde_json::to_string).collect()
        }
        QueryAnswer::Graph { triples } => triples.iter().map(serde_json::to_string).collect(),
        QueryAnswer::Boolean { value } => Ok(vec![value.to_string()]),
    };
    let mut rows = rows.map_err(encoding_failure)?;
    rows.sort_unstable();
    Ok(rows)
}

fn query_key(
    query: &GraphQuery,
    language: rift_protocol::query::QueryLanguage,
    revision: &rift_protocol::revision::Revision,
    epoch: u64,
    context: &rift_protocol::identity::SymbolNamespace,
) -> Result<QueryKey, RiftError> {
    let selected = query
        .retrieval_requests()
        .iter()
        .map(|selection| {
            (
                &selection.request,
                selection.context.as_ref(),
                &selection.flow_from,
                &selection.flow_to,
                selection.flow_limit,
                selection.flow_page,
                super::super::request_plan::service_plan(selection)
                    .and_then(|plan| plan.answer.commit.clone()),
            )
        })
        .collect::<Vec<_>>();
    let mut answer = serde_json::to_vec(&(
        query.normalized_text()?,
        language,
        revision,
        selected,
        context,
    ))
    .map_err(encoding_failure)?;
    super::super::request_plan::append_service_settings(&mut answer).map_err(encoding_failure)?;
    // Publication movement invalidates dependency and configuration selections even
    // when a git commit remains the served revision.
    Ok(QueryKey {
        answer,
        epoch,
        ordered: query.is_ordered(),
        contexts: super::super::request_plan::service_contexts(),
    })
}

fn evaluate_local_graph(
    dataset: &GraphDataset,
    query: &GraphQuery,
    window: Option<&rift_search::sparql::NameWindow>,
    cancellation: &QueryCancellation,
) -> Result<Result<QueryAnswer, SymbolUnavailableReason>, RiftError> {
    rift_tracing::traced!(
        component = "search",
        operation = "search.graph.evaluate",
        triples = dataset.triple_count(),
        { evaluate_acquired_query(dataset, query, window, cancellation) }
    )
}

fn evaluate_acquired_query(
    dataset: &GraphDataset,
    query: &GraphQuery,
    window: Option<&rift_search::sparql::NameWindow>,
    cancellation: &QueryCancellation,
) -> Result<Result<QueryAnswer, SymbolUnavailableReason>, RiftError> {
    let projected = window.map(|_| query.without_slice());
    let mut answer: QueryAnswer =
        match dataset.evaluate(projected.as_ref().unwrap_or(query), cancellation)? {
            Ok(mut answer) => {
                if let (Some(window), rift_search::sparql::GraphAnswer::Solutions(table)) =
                    (window, &mut answer)
                {
                    // Shared IRIs outside the page were projected only to check their choices.
                    table.rows = table
                        .rows
                        .drain(..)
                        .skip(window.preceding)
                        .take(window.rows())
                        .collect();
                    #[cfg(test)]
                    NAME_ROWS.set(NAME_ROWS.get() + table.rows.len());
                }
                answer.into()
            }
            Err(reason) => return Ok(Err(reason)),
        };
    dataset.annotate_providers(&mut answer)?;
    Ok(Ok(answer))
}

#[cfg(test)]
thread_local! {
    static NAME_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Selects one fixed-size answer page within the accepted response byte bound.
pub(crate) fn query_page(
    view: Option<&CapturedView>,
    answer: &QueryAnswer,
    options: QueryPageOptions<'_>,
) -> Result<QueryOutput, RiftError> {
    let provider = rift_search::sparql::VocabularyProperty::Provider.iri();
    let visible = |triple: &&rift_protocol::query::RdfTriple| {
        !matches!(&triple.predicate,
        rift_protocol::query::RdfTerm::Iri { value } if value == provider.as_str())
    };
    let total = match answer {
        QueryAnswer::Bindings { bindings, .. } => options.window_total.unwrap_or(bindings.len()),
        QueryAnswer::Graph { triples } => triples.iter().filter(visible).count(),
        QueryAnswer::Boolean { .. } => 1,
    };
    let pagination = Pagination::new(options.page, options.max_results, total as u64);
    let paged = !matches!(answer, QueryAnswer::Boolean { .. });
    let start = pagination.offset().min(total);
    let end = start
        .saturating_add(usize::try_from(options.max_results).unwrap_or(usize::MAX))
        .min(total);
    let answer = match answer {
        QueryAnswer::Bindings {
            variables,
            bindings,
        } => {
            let rows = if options.window_total.is_some() {
                bindings.clone()
            } else {
                bindings[start..end].to_vec()
            };
            QueryAnswer::Bindings {
                variables: variables.clone(),
                bindings: rows,
            }
        }
        QueryAnswer::Graph { triples } => QueryAnswer::Graph {
            triples: triples
                .iter()
                .filter(visible)
                .skip(start)
                .take(end - start)
                .cloned()
                .collect(),
        },
        QueryAnswer::Boolean { value } => QueryAnswer::Boolean { value: *value },
    };
    let answer = answer.project(options.include);
    let output = QueryOutput::new(
        QueryReadResult::Results(Box::new(QueryResult {
            contexts: options.display.contexts.clone(),
            context: None,
            answer,
            view: view.cloned(),
            revision: None,
            pagination: paged.then_some(pagination),
            warnings: options.warnings,
        })),
        options.display,
    );
    let maximum =
        usize::try_from(options.configuration.page_limit.bytes()).map_err(|_| page_failure())?;
    crate::proxy::encode_bounded(&output, maximum).map_err(|_| page_failure())?;
    Ok(output)
}
pub(super) fn deadline_failure(budget: std::time::Duration) -> RiftError {
    errors::search::query_deadline_exceeded()
        .timeout_ms(u64::try_from(budget.as_millis()).unwrap_or(u64::MAX))
        .error()
}

/// The failure of a query that `late` held up until its `budget` ended.
fn late_failure(late: Late, budget: std::time::Duration) -> RiftError {
    match late {
        Late::Queued => errors::server::read_unavailable()
            .operation("graph query")
            .detail(format!(
                "waiting for a free worker took {}ms",
                budget.as_millis()
            ))
            .error(),
        Late::Working => deadline_failure(budget),
    }
}

fn encoding_failure(source: serde_json::Error) -> RiftError {
    errors::mcp::forward_failed().source(source).error()
}

fn page_failure() -> RiftError {
    errors::server::read_invalid()
        .field("search.query.page_limit")
        .violation("one query row exceeds the accepted page limit; select fewer or smaller fields")
        .error()
}

/// A later page of `answer`, evaluated because the answer of its first page is not kept.
///
/// A page past the last holds no row, so any evaluation answers it. So does a boolean, which
/// has no pages.
///
/// # Errors
/// Refuses a page with rows, see [`page_not_kept`].
pub(crate) fn unkept_page(
    answer: &QueryAnswer,
    options: QueryPageOptions<'_>,
) -> Result<QueryOutput, RiftError> {
    let page = options.page;
    let output = query_page(None, answer, options)?;
    let without_rows = match &output.result {
        QueryReadResult::Results(result) => result
            .pagination
            .as_ref()
            .is_none_or(|pagination| pagination.page > pagination.pages),
        QueryReadResult::Unavailable(_) => false,
    };
    if without_rows {
        Ok(output)
    } else {
        Err(page_not_kept(page))
    }
}

/// Refuses a later page whose first page's answer is no longer kept. Another evaluation
/// gives the rows in another order, so its pages would repeat some rows and miss others.
fn page_not_kept(page: u64) -> RiftError {
    errors::server::read_invalid()
        .field("page")
        .violation(format!(
            "page {page} continues the answer of page 1, which is not kept: files changed \
             since, it expired, other answers took its place, or page 1 was not read; read page 1 \
             again"
        ))
        .error()
}

fn retention_failure() -> RiftError {
    errors::server::read_unavailable()
        .operation("query retention")
        .detail("retained query material is unavailable; repeat the original query")
        .error()
}
/// Refuses a request whose cause is known, by the capability that is off or not supported.
fn not_served(capability: impl std::fmt::Display) -> RiftError {
    errors::server::read_unsupported()
        .capability(capability)
        .error()
}

fn lacks_coverage(error: &RiftError) -> bool {
    matches!(
        error.slug(),
        errors::server::search_coverage_unavailable::SLUG | errors::server::read_unsupported::SLUG
    )
}

fn unavailable(reason: SymbolUnavailableReason) -> SearchUnavailable {
    if reason == SymbolUnavailableReason::NoResultsFound {
        rift_tracing::warn!(
            component = "read",
            operation = "read.query",
            "selected source evidence cannot establish the requested query"
        );
    }
    SearchUnavailable::Unavailable {
        reason,
        view: None,
        warnings: Vec::new(),
    }
}

fn query_unavailable(reason: SymbolUnavailableReason) -> QueryReadResult {
    QueryReadResult::Unavailable(unavailable(reason))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rift_protocol::{identity::SymbolNamespace, query::QueryLanguage, read::PAGE_LIMIT_MAX};
    use serde_json::{Value, json};

    #[test]
    fn a_commit_only_flow_ignores_changing_files_in_the_checkout() {
        let moving = || {
            vec![ReadWarning::SourceChanging {
                unit: rift_protocol::identity::SourceAddress::parse(
                    "rift://source?namespace=local&path=moving.rs",
                )
                .expect("source"),
                detail: "file changed".to_owned(),
            }]
        };
        let mut warnings = Vec::new();
        add_read_warnings(&mut warnings, StoreRead::Commits, moving, &[]);
        assert!(warnings.is_empty());
        add_read_warnings(&mut warnings, StoreRead::Code, moving, &[]);
        assert_eq!(warnings, moving());
    }

    #[test]
    fn an_empty_name_join_preserves_its_missing_relations() {
        let warnings = [ReadWarning::EdgeCoverageMissing {
            kinds: vec![rift_protocol::read::EdgeKind::Calls],
            detail: "missing endpoint name".into(),
        }];
        for answer in [
            QueryAnswer::Graph { triples: vec![] },
            QueryAnswer::Bindings {
                variables: vec!["name".into()],
                bindings: vec![],
            },
        ] {
            assert!(missing_answer(&answer, false, false, &warnings).is_none());
            let Some(QueryReadResult::Unavailable(SearchUnavailable::Unavailable {
                warnings: held,
                ..
            })) = missing_answer(&answer, true, false, &warnings)
            else {
                panic!("missing refusal")
            };
            assert_eq!(held, warnings);
        }
    }

    #[test]
    fn hits_of_one_symbol_or_past_a_page_are_not_few_separate_hits()
    -> Result<(), Box<dyn std::error::Error>> {
        let symbol = |name: &str| {
            serde_json::from_value::<SearchHit>(json!({"hit": {"target": "symbol", "symbol": {
                "fqdn": format!("rift://symbol/typescript/@scope/parser/sub#{name}"), "name": name,
                "kind": "function", "language": "typescript"
            }}}))
        };
        let file =
            serde_json::from_value::<SearchHit>(json!({"hit": {"target": "file", "size": 1}}))?;
        let (one, other) = (symbol("one")?, symbol("other")?);
        let page = usize::try_from(QUERY_MAX_RESULTS)?;

        assert!(few_separate_hits([&one, &other, &file, &file].into_iter()));
        assert!(!few_separate_hits([&one, &other, &one].into_iter()));
        assert!(few_separate_hits(std::iter::repeat_n(&file, page)));
        assert!(!few_separate_hits(std::iter::repeat_n(&file, page + 1)));
        Ok(())
    }

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    pub(super) mod dependency_inventory;

    /// The code a client reads for a registered failure.
    fn wire_code(failure: &ToolFailure) -> Option<rift_protocol::error::ErrorCode> {
        use crate::failure::WireFailure as _;
        match failure {
            ToolFailure::Registered(failure, phase) => Some(failure.wire_error(*phase).code),
            ToolFailure::Router(_) => None,
        }
    }

    #[test]
    fn an_unplaced_address_shows_a_bounded_part_of_its_module() -> TestResult {
        let long = "a".repeat(100_000);
        for (module, shown) in [
            ("yaml/nodes".to_owned(), "yaml/nodes".to_owned()),
            (format!("yaml/{long}"), format!("yaml/{}...", &long[..195])),
        ] {
            let address = format!("rift://symbol/python/{module}#load");
            let address = rift_protocol::identity::SymbolAddress::parse(&address)?;
            let ToolFailure::Registered(error, _) = unplaced_address(&address, "pypi") else {
                return Err("a registered failure".into());
            };
            let expected = format!(
                "no locked package is known to hold `{shown}`; name the package in `context`, \
                 such as `package=pkg:pypi/<name>@<version>`"
            );
            assert!(error.registered().message().contains(&expected), "{error}");
        }
        Ok(())
    }

    #[test]
    fn query_pages_project_requested_providers_before_counting_graph_rows() -> TestResult {
        use rift_protocol::query::{QuerySection, RdfTerm, RdfTriple};
        use rift_protocol::read::EdgeProvider;
        let providers = [
            EdgeProvider::Engine,
            EdgeProvider::Lsp,
            EdgeProvider::Static,
        ]
        .into_iter()
        .collect();
        let edge = RdfTerm::BlankNode {
            value: "edge".to_owned(),
            providers,
        };
        let triple = |predicate: &str, object| RdfTriple {
            subject: edge.clone(),
            predicate: RdfTerm::Iri {
                value: format!("urn:rift:vocabulary:{predicate}"),
            },
            object,
        };
        let mut triples = vec![triple(
            "to",
            RdfTerm::Iri {
                value: "rift://symbol/rust/app#callee".to_owned(),
            },
        )];
        triples.extend(["engine", "lsp", "static"].map(|provider| {
            triple(
                "provider",
                RdfTerm::Literal {
                    value: provider.to_owned(),
                    datatype: "http://www.w3.org/2001/XMLSchema#string".to_owned(),
                },
            )
        }));
        let answer = QueryAnswer::Graph { triples };
        let view = CapturedView {
            id: rift_protocol::symbol_read::CapturedViewId::parse("provider.first")?,
            expires_at: "2099-01-01T00:00:00Z".to_owned(),
        };
        for included in [false, true] {
            for page in [1, 2] {
                let output = query_page(
                    Some(&view),
                    &answer,
                    QueryPageOptions {
                        include: included
                            .then_some(QuerySection::Providers)
                            .into_iter()
                            .collect(),
                        window_total: None,
                        configuration: &QueryConfiguration::default(),
                        page,
                        max_results: 1,
                        warnings: Vec::new(),
                        display: QueryDisplay::default(),
                    },
                )?;
                let QueryReadResult::Results(result) = output.result else {
                    panic!("paged graph")
                };
                assert_eq!(result.pagination, Some(Pagination::new(page, 1, 1)));
                let QueryAnswer::Graph { triples } = &result.answer else {
                    panic!("graph answer")
                };
                assert_eq!(triples.len(), usize::from(page == 1));
                if page == 1 {
                    let value = serde_json::to_value(&triples[0])?;
                    assert!(
                        value["predicate"]["value"]
                            .as_str()
                            .is_some_and(|value| !value.ends_with(":provider"))
                    );
                    assert_eq!(
                        value["subject"].get("providers"),
                        included
                            .then(|| json!(["engine", "lsp", "static"]))
                            .as_ref()
                    );
                }
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_directed_flow_keeps_the_commit_selected_by_its_plan() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        rift_history::fixture::init(root);
        crate::server::hermetic_workspace(root, "[global]\nenabled = false\n")?;
        let write = |name| {
            std::fs::write(
                root.join("index.ts"),
                format!(
                    "export function {name}() {{ return 1; }}\nexport function caller() {{ return {name}(); }}\n"
                ),
            )
        };
        write("lantern")?;
        rift_history::fixture::commit_all(root, "call lantern");
        let server =
            RiftMcp::build_settled_unwatched(root, rift_index::WorkspaceIndexLimits::default())
                .await?;
        let params = QueryParams {
            query: "SELECT DISTINCT ?target { SERVICE :flows { ?flow :context 'revision=HEAD'; \
                    :from <rift://symbol/typescript/index#caller>; :steps ?step . \
                    ?step :index ?index; :value ?target } }"
                .to_owned(),
            ..Default::default()
        };
        let deadline = server.request_deadline().await;
        let plans = server.plan_query_services(&params, None, deadline).await?;
        write("harbor")?;
        rift_history::fixture::commit_all(root, "call harbor");
        let Json(output) = crate::server::request_plan::SERVICE_PLANS
            .scope(
                plans,
                Box::pin(server.graph_query_attempt(params, None, deadline)),
            )
            .await?;
        let QueryReadResult::Results(result) = output.result else {
            return Err("expected the call planned before HEAD moved".into());
        };
        let rows = serde_json::to_string(&result.answer)?;
        assert!(
            rows.contains("#lantern") && !rows.contains("#harbor"),
            "{rows}"
        );
        Ok(())
    }

    #[test]
    fn directed_flows_beside_commit_searches_need_code_without_ranking() -> TestResult {
        let limits = GraphLimits::default();
        let commits = "SERVICE :search { ?hit :target 'commit'; :query 'beacon' }";
        let flows = "SERVICE :flows { ?flow :to <rift://symbol/python/builtins#len>; :steps ?step . ?step :value ?symbol }";
        let query = GraphQuery::parse(&format!("SELECT ?hit {{ {commits} }}"), &limits)?;
        assert_eq!(store_read(&query), StoreRead::Commits);
        let product = format!("SELECT ?hit ?symbol {{ {commits} {flows} }}");
        assert!(matches!(GraphQuery::parse(&product, &limits),
            Err(error) if error.slug() == rift_error::errors::search::query_feature_refused::SLUG));
        let query = GraphQuery::parse(
            &format!("SELECT ?hit ?symbol {{ {{ {commits} }} UNION {{ {flows} }} }}"),
            &limits,
        )?;
        assert_eq!(store_read(&query), StoreRead::Code);
        assert!(!needs_local_ranking(&query));
        Ok(())
    }

    #[test]
    fn query_key_names_normalized_text_revision_and_selection() -> TestResult {
        use rift_protocol::read::SearchScope;
        use rift_protocol::revision::Revision;
        let limits = GraphLimits::default();
        let revision = Revision::tree("aaaaaaaaaaaaaaaa.1")?;
        let statement = "SELECT ?hit { SERVICE :search { ?hit :query 'beacon' } }";
        let original =
            GraphQuery::parse(statement, &limits)?.with_default_scope(&SearchScope::Local);
        let spaced = GraphQuery::parse(&format!("  {statement}\n# page"), &limits)?
            .with_default_scope(&SearchScope::Local);
        let key = query_key(
            &original,
            QueryLanguage::Sparql,
            &revision,
            1,
            &rift_protocol::identity::SymbolNamespace::Local,
        )?;
        assert_eq!(
            key,
            query_key(
                &spaced,
                QueryLanguage::Sparql,
                &revision,
                1,
                &rift_protocol::identity::SymbolNamespace::Local
            )?
        );
        let global = original.clone().with_default_scope(&SearchScope::Global);
        assert_ne!(
            key,
            query_key(
                &global,
                QueryLanguage::Sparql,
                &revision,
                1,
                &rift_protocol::identity::SymbolNamespace::Local
            )?
        );
        assert_ne!(
            key,
            query_key(
                &original,
                QueryLanguage::Sparql,
                &revision,
                2,
                &rift_protocol::identity::SymbolNamespace::Local
            )?
        );
        let moved = Revision::tree("bbbbbbbbbbbbbbbb.1")?;
        assert_ne!(
            key,
            query_key(
                &original,
                QueryLanguage::Sparql,
                &moved,
                1,
                &rift_protocol::identity::SymbolNamespace::Local
            )?
        );
        let package = |name| {
            GraphQuery::parse(
                &format!(
                    "SELECT ?hit {{ SERVICE :search {{ ?hit :query 'beacon'; :scope 'global'; :packages '[{{\"manager\":\"cargo\",\"registry\":\"crates.io\",\"name\":\"{name}\"}}]'^^rdf:JSON }} }}"
                ),
                &limits,
            )
        };
        let serde = package("serde")?;
        let tokio = package("tokio")?;
        assert_ne!(
            query_key(
                &serde,
                QueryLanguage::Sparql,
                &revision,
                1,
                &rift_protocol::identity::SymbolNamespace::Local
            )?,
            query_key(
                &tokio,
                QueryLanguage::Sparql,
                &revision,
                1,
                &rift_protocol::identity::SymbolNamespace::Local
            )?
        );
        Ok(())
    }

    #[tokio::test]
    async fn occurrence_inventory_does_not_project_unrequested_symbols_and_edges() -> TestResult {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "")?;
        std::fs::write(
            directory.path().join("entry.ts"),
            "interface Value {}\ntype Alias = Value;\nconst unused = { first: 1, second: 2, third: 3 };\n",
        )?;
        let root = directory.path().canonicalize()?;
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        let limits = GraphLimits::default();
        let query = GraphQuery::parse(
            "SELECT (COUNT(*) AS ?n) { ?target :usages ?usage }",
            &limits,
        )?;
        let deadline = server.request_deadline().await;
        let resolved = server
            .published_workspace(
                super::super::super::wire::ErrorPhase::Read,
                deadline,
                crate::server::StoreRead::Rows,
            )
            .await
            .map_err(|failure| format!("{failure:?}"))?;
        let revision = resolved.published.reads.served_revision()?;
        let epoch = resolved.published.epoch;
        let key = query_key(
            &query,
            QueryLanguage::Sparql,
            &revision,
            epoch,
            &rift_protocol::identity::SymbolNamespace::Local,
        )?;
        let graph = server
            .prepare_graph(
                &resolved,
                &query,
                limits,
                deadline,
                None,
                &rift_protocol::identity::SymbolNamespace::Local,
            )
            .await
            .map_err(|failure| format!("{failure:?}"))?
            .map_err(|reason| format!("{reason:?}"))?;
        let output = AcquiredGraph::evaluate(
            vec![(query, graph)],
            (deadline, Arc::default()),
            &QueryCancellation::new(),
            &server.local_views,
            (1, 10, rift_protocol::query::QueryInclude::default()),
            key,
            edges::retained::QuerySources::default(),
        )?;
        assert!(
            matches!(&output.result, QueryReadResult::Results(result)
                if matches!(&result.answer, QueryAnswer::Bindings { bindings, .. }
                    if matches!(&bindings[0]["n"], rift_protocol::query::RdfTerm::Literal { value, .. } if value == "1"))),
            "{:?}",
            output.result
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_values_query_shares_the_commit_snapshot_of_edges() -> TestResult {
        use crate::parameters::Parameters;
        use crate::server::{SOURCE_STATE_BUILDS, one_source_state};

        let directory = tempfile::tempdir()?;
        let root = directory.path();
        rift_history::fixture::init(root);
        crate::server::hermetic_workspace(root, "[global]\nenabled = false\n")?;
        let source = root.join("index.ts");
        std::fs::write(
            &source,
            "export function leaf() {}\nexport function caller() { leaf(); }\n",
        )?;
        rift_history::fixture::commit_all(root, "call leaf");
        let commit = rift_history::Repository::open(root)?
            .resolve("HEAD")?
            .commit_id();
        std::fs::write(source, "export function other() {}\n")?;
        let server =
            RiftMcp::build_settled(root, rift_index::WorkspaceIndexLimits::default()).await?;
        let leaf = "rift://symbol/typescript/index#leaf";
        let request =
            serde_json::from_value(json!({"symbol": [leaf], "context": "revision=HEAD"}))?;
        let before = SOURCE_STATE_BUILDS.get();
        // Keep the first answer alive while a separate request reads the same commit.
        let (edges, _held) = Box::pin(one_source_state(async {
            let edges = server.edges(Parameters(request)).await;
            (edges, crate::server::SOURCE_STATE.with(Arc::clone))
        }))
        .await;
        assert!(serde_json::to_string(&edges?.0)?.contains("index#caller"));
        let query = QueryParams {
            context: SymbolNamespace::Local,
            revision: Some(rift_protocol::revision::Revision::commit(&commit)?),
            query: format!("SELECT DISTINCT ?s {{ VALUES ?s {{ <{leaf}> }} ?s :name ?name }}"),
            ..Default::default()
        };
        let Json(output) = Box::pin(one_source_state(server.graph_query(query))).await?;
        assert!(matches!(output.result, QueryReadResult::Results(answer)
            if matches!(&answer.answer, QueryAnswer::Bindings { bindings, .. }
                if bindings.len() == 1 && matches!(&bindings[0]["s"],
                    rift_protocol::query::RdfTerm::Iri { value } if value == leaf))));
        assert_eq!(SOURCE_STATE_BUILDS.get() - before, 1);
        Ok(())
    }

    #[tokio::test]
    async fn query_pages_select_bindings_at_the_requested_revision() -> TestResult {
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "")?;
        std::fs::write(
            directory.path().join("Cargo.toml"),
            "[package]\nname='graph_fixture'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
        )?;
        std::fs::write(
            directory.path().join("lib.rs"),
            "pub fn alpha() {}\npub fn beta() {}\n",
        )?;
        let root = directory.path().canonicalize()?;
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        let mut params = QueryParams {
            context: rift_protocol::identity::SymbolNamespace::Local,
            query:
                "SELECT ?name { ?symbol a :Symbol; :name ?name; :kind 'function' } ORDER BY ?name"
                    .to_owned(),
            max_results: 1,
            ..Default::default()
        };
        for page in 1..=3 {
            params.page = page;
            let QueryReadResult::Results(answer) = server
                .graph_query(params.clone())
                .await
                .map_err(|error| format!("{error:?}"))?
                .0
                .result
            else {
                return Err("query result".into());
            };
            assert_eq!(answer.pagination, Some(Pagination::new(page, 1, 2)));
            params.revision = answer.revision.clone();
            if page == 1 {
                params.query = format!("  {}\n# page", params.query);
            }
            let QueryAnswer::Bindings { bindings, .. } = answer.answer else {
                return Err("bindings".into());
            };
            assert_eq!(bindings.len(), usize::from(page <= 2));
        }
        let evaluations = drain
            .queued_records()
            .iter()
            .filter(|record| {
                record.message() == "worker admitted"
                    && serde_json::from_str::<Value>(record.fields())
                        .is_ok_and(|fields| fields["work"] == "graph query")
            })
            .count();
        assert_eq!(evaluations, 1, "later pages read the retained answer");
        let previous_revision = params.revision.take();
        std::fs::write(
            root.join("lib.rs"),
            "pub fn alpha() {}\npub fn beta() {}\npub fn gamma() {}\n",
        )?;
        server.validation.observe_whole_workspace()?;
        params.page = 1;
        let QueryReadResult::Results(answer) = server
            .graph_query(params.clone())
            .await
            .map_err(|error| format!("{error:?}"))?
            .0
            .result
        else {
            return Err("query result".into());
        };
        assert_ne!(answer.revision, previous_revision);
        assert_eq!(answer.pagination, Some(Pagination::new(1, 1, 3)));
        params.revision = answer.revision;
        params.page = 2;
        server
            .graph_query(params)
            .await
            .map_err(|error| format!("{error:?}"))?;
        let evaluations = drain
            .queued_records()
            .iter()
            .filter(|record| {
                record.message() == "worker admitted"
                    && serde_json::from_str::<Value>(record.fields())
                        .is_ok_and(|fields| fields["work"] == "graph query")
            })
            .count();
        assert_eq!(evaluations, 1, "a moved revision evaluates once");
        Ok(())
    }

    /// The same rows keep the order another reader pages through, unless the query orders them:
    /// a changed ranking answers in its new order. An answer of one page is always the new one.
    #[tokio::test]
    async fn an_ordered_query_answers_in_its_new_order() -> TestResult {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "")?;
        std::fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let root = directory.path().canonicalize()?;
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        let resolved = server
            .published_workspace(
                super::super::super::wire::ErrorPhase::Read,
                server.request_deadline().await,
                crate::server::StoreRead::Rows,
            )
            .await
            .map_err(|failure| format!("{failure:?}"))?;
        let reads = &resolved.published.reads;
        let revision = reads.served_revision()?;
        let configuration = QueryConfiguration::default();
        let answer = |names: [&str; 3]| QueryAnswer::Bindings {
            variables: vec!["name".to_owned()],
            bindings: names
                .into_iter()
                .map(|name| {
                    let value = name.to_owned();
                    let term = rift_protocol::query::RdfTerm::Iri { value };
                    std::collections::BTreeMap::from([("name".to_owned(), term)])
                })
                .collect(),
        };
        let first = answer(["urn:a", "urn:b", "urn:c"]);
        let later = answer(["urn:c", "urn:a", "urn:b"]);
        for (order, max_results, kept) in [
            ("", 2, true),
            ("", 3, false),
            ("ORDER BY DESC(COUNT(?caller))", 2, false),
        ] {
            let query = GraphQuery::parse(
                &format!("SELECT ?name {{ ?caller :calls ?name }} GROUP BY ?name {order}"),
                &GraphLimits::default(),
            )?;
            let views = rift_server::LocalSymbolViews::new([7; 32]);
            let read = |answer: &QueryAnswer| -> TestResult<QueryAnswer> {
                let retention = QueryRetention {
                    key: query_key(
                        &query,
                        QueryLanguage::Sparql,
                        &revision,
                        resolved.published.epoch,
                        &SymbolNamespace::Local,
                    )?,
                    answer,
                    configuration: &configuration,
                    paging: (
                        1,
                        max_results,
                        rift_protocol::query::QueryInclude::default(),
                    ),
                    warnings: Vec::new(),
                    acquired: &[],
                    retrieved: &[],
                    material: Arc::default(),
                };
                let input = reads.local_search_view_input()?;
                let output = retention.store(&views, input, &QueryCancellation::new())?;
                match output.result {
                    QueryReadResult::Results(result) => Ok(result.answer),
                    other @ QueryReadResult::Unavailable(_) => {
                        Err(format!("query result: {other:?}").into())
                    }
                }
            };
            read(&first)?;
            let QueryAnswer::Bindings { bindings, .. } = read(&later)? else {
                return Err("the rows of a SELECT".into());
            };
            let QueryAnswer::Bindings { bindings: rows, .. } = (if kept { &first } else { &later })
            else {
                return Err("the rows of a SELECT".into());
            };
            assert_eq!(bindings, rows[..bindings.len()], "{order} {max_results}");
        }
        Ok(())
    }

    /// The tree revision `server` publishes now.
    async fn served_tree(server: &RiftMcp) -> TestResult<String> {
        Ok(server
            .published
            .read()
            .await
            .current
            .reads
            .tree_revision()
            .to_owned())
    }

    #[test]
    fn ordered_name_reads_only_the_page() -> TestResult {
        let root = tempfile::tempdir()?;
        for number in 0..43 {
            std::fs::write(
                root.path().join(format!("part{number}.js")),
                "export function shared() {}\n",
            )?;
        }
        let reads = Arc::new(rift_server::ReadService::build(
            root.path(),
            rift_index::WorkspaceIndexLimits::default(),
            &rift_core::SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            rift_protocol::configuration::HistoryConfiguration::default(),
        )?);
        reads.prepare_reads();
        let views = std::sync::OnceLock::from(rift_server::LocalSymbolViews::new([7; 32]));
        for (name, order, total) in [
            ("shared", "?item", 43),
            ("absent", "?item", 0),
            ("shared", "DESC(?item) LIMIT 8 OFFSET 2", 8),
        ] {
            let limits = GraphLimits::default();
            let query = GraphQuery::parse(
                &format!("SELECT DISTINCT ?item {{ ?item :name '{name}' }} ORDER BY {order}"),
                &limits,
            )?;
            let key = query_key(
                &query,
                QueryLanguage::Sparql,
                &reads.served_revision()?,
                1,
                &SymbolNamespace::Local,
            )?;
            let graph = AcquiredGraph {
                limits,
                reads: Arc::clone(&reads),
                selected: None,
                local_semantics: None,
                acquired: AcquiredAdjacency::default(),
                exact: None,
                retrieved: Vec::new(),
                configuration: QueryConfiguration::default(),
                warnings: Vec::new(),
            };
            NAME_ROWS.set(0);
            let assembled = rift_index::objects_assembled();
            let before = rift_index::symbol_rows_read();
            let output = AcquiredGraph::evaluate(
                vec![(query, graph)],
                (
                    RequestDeadline::starting(std::time::Duration::from_secs(60)),
                    Arc::default(),
                ),
                &QueryCancellation::new(),
                &views,
                (1, 5, rift_protocol::query::QueryInclude::default()),
                key,
                edges::retained::QuerySources::default(),
            )?;
            let read = rift_index::symbol_rows_read() - before + NAME_ROWS.get();
            let QueryReadResult::Results(result) = output.result else {
                return Err("name query result".into());
            };
            assert_eq!(result.pagination, Some(Pagination::new(1, 5, total)));
            let QueryAnswer::Bindings { bindings, .. } = result.answer else {
                return Err("name bindings".into());
            };
            assert_eq!(bindings.len(), usize::try_from(total.min(5))?);
            assert_eq!(read, bindings.len(), "{name} read {read} rows");
            assert!(rift_index::objects_assembled() - assembled <= bindings.len());
            if order.starts_with("DESC") {
                let mut expected = (0..43)
                    .map(|n| format!("rift://symbol/javascript/part{n}#shared"))
                    .collect::<Vec<_>>();
                expected.sort();
                let wanted = expected
                    .into_iter()
                    .rev()
                    .skip(2)
                    .take(5)
                    .map(|value| rift_protocol::query::RdfTerm::Iri { value })
                    .collect::<Vec<_>>();
                assert_eq!(
                    bindings
                        .iter()
                        .map(|row| row["item"].clone())
                        .collect::<Vec<_>>(),
                    wanted
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn ordered_name_pages_keep_each_address_once() -> TestResult {
        let root = tempfile::tempdir()?;
        crate::server::hermetic_workspace(root.path(), "")?;
        let mut expected = Vec::new();
        for number in 0..23 {
            std::fs::write(
                root.path().join(format!("part{number}.js")),
                "export function shared() {}\n",
            )?;
            expected.push(format!("rift://symbol/javascript/part{number}#shared"));
        }
        expected.sort();
        let server = RiftMcp::build_settled(
            &root.path().canonicalize()?,
            rift_index::WorkspaceIndexLimits::default(),
        )
        .await?;
        let mut request = QueryParams {
            context: SymbolNamespace::Local,
            query: "SELECT DISTINCT ?item { ?item :name 'shared' } ORDER BY ?item".to_owned(),
            max_results: 7,
            ..Default::default()
        };
        let mut view = None;
        for (page, size) in [(1, 7), (2, 7), (3, 7), (4, 7), (5, 7), (5, 5)] {
            request.page = page;
            request.max_results = size;
            let output = server
                .graph_query(request.clone())
                .await
                .map_err(|error| format!("{error:?}"))?
                .0;
            let QueryReadResult::Results(result) = output.result else {
                return Err("name query result".into());
            };
            let pagination = Pagination::new(page, size, 23);
            assert_eq!(result.pagination.as_ref(), Some(&pagination));
            if page == 1 {
                view = result.view.clone();
                assert!(view.is_some());
                request.revision = result.revision.clone();
            }
            assert_eq!(result.view, view);
            let QueryAnswer::Bindings { bindings, .. } = result.answer else {
                return Err("bindings".into());
            };
            let actual = bindings
                .iter()
                .map(|row| match &row["item"] {
                    rift_protocol::query::RdfTerm::Iri { value } => value,
                    term => panic!("expected an address, found {term:?}"),
                })
                .collect::<Vec<_>>();
            assert_eq!(
                actual,
                expected
                    .iter()
                    .skip(pagination.offset())
                    .take(usize::try_from(size)?)
                    .collect::<Vec<_>>()
            );
        }
        Ok(())
    }

    /// The rows on page `page` of the answer to `query`, seven to a page.
    async fn rows_on_page(
        server: &RiftMcp,
        query: &str,
        page: u64,
    ) -> Result<(Vec<String>, Pagination), String> {
        let request = QueryParams {
            context: SymbolNamespace::Local,
            query: query.to_owned(),
            page,
            max_results: 7,
            ..Default::default()
        };
        let output = server
            .graph_query(request)
            .await
            .map_err(|error| format!("{error:?}"))?
            .0;
        let QueryReadResult::Results(answer) = output.result else {
            return Err(format!("query result: {:?}", output.result));
        };
        let rows = match answer.answer {
            QueryAnswer::Bindings { bindings, .. } => {
                bindings.iter().map(|row| format!("{row:?}")).collect()
            }
            QueryAnswer::Graph { triples } => {
                triples.iter().map(|triple| format!("{triple:?}")).collect()
            }
            QueryAnswer::Boolean { .. } => Vec::new(),
        };
        let pagination = answer.pagination.ok_or("a paged answer")?;
        Ok((rows, pagination))
    }

    #[tokio::test]
    async fn memory_pressure_keeps_the_pages_of_the_current_search() -> TestResult {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "")?;
        let root = directory.path().canonicalize()?;
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        let mut rows = Vec::new();
        for page in 1..=3 {
            // The workspace alone can exceed the budget, even after every release.
            while server.validation.release_answer() {}
            let request = QueryParams {
                context: SymbolNamespace::Local,
                query: "SELECT ?n { VALUES ?n { 4 2 1 5 3 } } ORDER BY ?n".to_owned(),
                max_results: 2,
                page,
                ..Default::default()
            };
            let output = server
                .graph_query(request)
                .await
                .map_err(|error| format!("{error:?}"))?
                .0;
            let QueryReadResult::Results(answer) = output.result else {
                return Err("query result".into());
            };
            assert_eq!(answer.pagination, Some(Pagination::new(page, 2, 5)));
            let QueryAnswer::Bindings { bindings, .. } = answer.answer else {
                return Err("query bindings".into());
            };
            for row in bindings {
                let rift_protocol::query::RdfTerm::Literal { value, .. } = &row["n"] else {
                    return Err("literal".into());
                };
                rows.push(value.clone());
            }
        }
        assert_eq!(rows, ["1", "2", "3", "4", "5"]);
        Ok(())
    }

    #[tokio::test]
    async fn memory_pressure_between_pages_keeps_both_searches() -> TestResult {
        use rift_protocol::configuration::SERVER_MEMORY_DEFAULT;

        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "")?;
        let root = directory.path().canonicalize()?;
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        let budget = Arc::new(
            crate::memory::MemoryBudget::new(SERVER_MEMORY_DEFAULT)
                .with_usage(|| SERVER_MEMORY_DEFAULT - (1 << 20)),
        );
        budget.workspace(&server.validation);
        let mut readers = [(43, None, Vec::new()), (56, None, Vec::new())];
        for page in 1..=3 {
            // Both readers have their first page before the next worker needs memory.
            if page > 1 {
                drop(
                    budget
                        .admit(rift_search::sparql::COMPUTED_BYTES_MAX as u64, true)
                        .await?,
                );
            }
            for (count, view, rows) in &mut readers {
                let values = (1..=*count)
                    .rev()
                    .map(|n| n.to_string())
                    .collect::<Vec<_>>()
                    .join(" ");
                let request = QueryParams {
                    context: SymbolNamespace::Local,
                    query: format!("SELECT ?n {{ VALUES ?n {{ {values} }} }} ORDER BY ?n"),
                    max_results: 20,
                    page,
                    ..Default::default()
                };
                let output = server
                    .graph_query(request)
                    .await
                    .map_err(|error| format!("{error:?}"))?
                    .0;
                let QueryReadResult::Results(answer) = output.result else {
                    return Err("query result".into());
                };
                assert_eq!(answer.pagination, Some(Pagination::new(page, 20, *count)));
                let held = answer.view.ok_or("missing view")?;
                assert_eq!(view.get_or_insert_with(|| held.clone()), &held);
                let QueryAnswer::Bindings { bindings, .. } = answer.answer else {
                    return Err("query bindings".into());
                };
                for row in bindings {
                    let rift_protocol::query::RdfTerm::Literal { value, .. } = &row["n"] else {
                        return Err("literal".into());
                    };
                    rows.push(value.parse::<u64>()?);
                }
            }
        }
        for (count, _, rows) in readers {
            assert_eq!(rows, (1..=count).collect::<Vec<_>>());
        }
        Ok(())
    }

    /// The pages of one answer hold each of its rows once, whatever the form of the query and
    /// without a revision in the request. After an edit a later page is refused.
    #[tokio::test]
    async fn the_pages_of_a_query_hold_every_row_once() -> TestResult {
        const FUNCTIONS: usize = 40;
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "")?;
        std::fs::write(
            directory.path().join("Cargo.toml"),
            "[package]\nname='graph_fixture'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
        )?;
        let source = (0..FUNCTIONS)
            .map(|position| format!("pub fn beacon_{position}() {{}}\n"))
            .collect::<Vec<_>>()
            .concat();
        std::fs::write(directory.path().join("lib.rs"), &source)?;
        let root = directory.path().canonicalize()?;
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        let functions = "?symbol a :Symbol; :name ?name; :kind 'function'";
        let forms = [
            (format!("SELECT ?name {{ {functions} }}"), Some(FUNCTIONS)),
            (format!("SELECT ?name {{ {functions} }} LIMIT 20"), Some(20)),
            (
                format!("SELECT ?name {{ {{ SELECT ?name {{ {functions} }} LIMIT 20 }} }}"),
                Some(20),
            ),
            (
                format!("CONSTRUCT {{ ?symbol :name ?name }} WHERE {{ {functions} }}"),
                Some(FUNCTIONS),
            ),
            (format!("DESCRIBE ?symbol {{ {functions} }}"), None),
        ];
        for (query, expected) in &forms {
            let (mut rows, pagination) = rows_on_page(&server, query, 1).await?;
            for page in 2..=pagination.pages {
                // Another reader asks the same query between two pages of this one. A LIMIT
                // without an order can give that reader other rows.
                if expected.is_some() && !query.contains("LIMIT") {
                    let (first, _) = rows_on_page(&server, query, 1).await?;
                    assert_eq!(first, rows[..first.len()], "{query}");
                }
                let (more, later) = rows_on_page(&server, query, page).await?;
                assert_eq!(later.total, pagination.total, "{query}");
                rows.extend(more);
            }
            let total = usize::try_from(pagination.total)?;
            assert!(total >= expected.unwrap_or(FUNCTIONS), "{query}: {total}");
            assert!(
                expected.is_none_or(|expected| expected == total),
                "{query}: {total}"
            );
            assert_eq!(rows.len(), total, "{query}");
            let distinct = rows.iter().collect::<std::collections::BTreeSet<_>>();
            assert_eq!(distinct.len(), total, "{query}: {rows:?}");
        }
        // A later page continues page 1 while the indexed text stays: over a new time of a
        // file, a save of the same bytes, and a new file the index leaves out.
        let query = &forms[0].0;
        let seconds = std::time::Duration::from_secs;
        let time = |after: u64| std::time::UNIX_EPOCH + seconds(1_750_000_000 + after);
        for (step, name) in [(1, "lib.rs"), (2, "lib.rs"), (3, "image.rs")] {
            let (first, _) = rows_on_page(&server, query, 1).await?;
            let before = served_tree(&server).await?;
            match step {
                2 => std::fs::write(root.join(name), &source)?,
                3 => std::fs::write(root.join(name), b"a\0b")?,
                _ => {}
            }
            std::fs::File::options()
                .write(true)
                .open(root.join(name))?
                .set_modified(time(step))?;
            server
                .validation
                .observe_paths([rift_core::ProjectPath::new(name)?])?;
            // The read can serve a retained page while an observed edit is still pending.
            crate::server::tests::wait_for_complete_publication(&server)
                .await
                .map_err(|error| error.to_string())?;
            let (second, _) = rows_on_page(&server, query, 2).await?;
            assert_ne!(served_tree(&server).await?, before, "{name}, step {step}");
            assert_eq!(second.len(), 7, "{name}, step {step}");
            assert!(second.iter().all(|row| !first.contains(row)), "{second:?}");
        }
        std::fs::write(
            root.join("lib.rs"),
            format!("{source}pub fn gamma() {{}}\n"),
        )?;
        server.validation.observe_whole_workspace()?;
        crate::server::tests::wait_for_complete_publication(&server)
            .await
            .map_err(|error| error.to_string())?;
        let refused = rows_on_page(&server, query, 2)
            .await
            .expect_err("the files changed");
        assert!(refused.contains("read page 1 again"), "{refused}");
        let moved = rows_on_page(&server, query, 1).await?.1.total;
        assert_eq!(usize::try_from(moved)?, FUNCTIONS + 1);
        Ok(())
    }

    /// A query at both structure bounds answers, and answers again from what was retained: no
    /// thread its request passes needs more stack than it has.
    #[tokio::test]
    async fn a_query_at_the_structure_bounds_answers() -> TestResult {
        use rift_search::sparql::{BRACKETS_MAX, OPERATORS_MAX};
        let directory = tempfile::tempdir()?;
        // An unoptimized build parses this text slowly.
        crate::server::hermetic_workspace(directory.path(), "[server]\ntimeouts.index = '2m'\n")?;
        std::fs::write(directory.path().join("lib.py"), "def alpha():\n    pass\n")?;
        let root = directory.path().canonicalize()?;
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        let (open, close) = ("(".repeat(BRACKETS_MAX - 2), ")".repeat(BRACKETS_MAX - 2));
        let chain = "+1".repeat(OPERATORS_MAX);
        let mut params = QueryParams {
            context: rift_protocol::identity::SymbolNamespace::Local,
            query: format!("SELECT ?x {{ BIND({open}1{chain}{close} AS ?x) }}"),
            ..Default::default()
        };
        let sum = (OPERATORS_MAX + 1).to_string();
        for _ in 0..2 {
            let QueryReadResult::Results(answer) = server
                .graph_query(params.clone())
                .await
                .map_err(|error| format!("{error:?}"))?
                .0
                .result
            else {
                return Err("query result".into());
            };
            assert!(
                matches!(&answer.answer, QueryAnswer::Bindings { bindings, .. }
                    if matches!(&bindings[0]["x"], rift_protocol::query::RdfTerm::Literal { value, .. } if *value == sum)),
                "{:?}",
                answer.answer
            );
            params.revision = answer.revision;
        }
        Ok(())
    }

    /// Every edit replaces the publication, and a search after it retains its answer. What
    /// stays is the current publication and the whole index it may lie over.
    #[tokio::test]
    async fn searches_between_edits_hold_no_earlier_publication() -> TestResult {
        const HELD_MAX: usize = 2;
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "")?;
        std::fs::write(
            directory.path().join("Cargo.toml"),
            "[package]\nname='graph_fixture'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
        )?;
        std::fs::write(directory.path().join("lib.rs"), "pub fn first() {}\n")?;
        let root = directory.path().canonicalize()?;
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        let mut publications = Vec::new();
        for edit in 1..=6 {
            let functions = (0..=edit)
                .map(|function| format!("pub fn held_{function}() {{}}"))
                .collect::<Vec<_>>()
                .join("\n");
            std::fs::write(root.join("lib.rs"), functions)?;
            server.validation.observe_whole_workspace()?;
            let output = server
                .graph_query(QueryParams {
                    context: SymbolNamespace::Local,
                    query: "SELECT ?name { ?symbol a :Symbol; :name ?name; :kind 'function' }"
                        .to_owned(),
                    max_results: 1,
                    ..Default::default()
                })
                .await
                .map_err(|error| format!("{error:?}"))?
                .0;
            let QueryReadResult::Results(answer) = output.result else {
                return Err("query result".into());
            };
            assert_eq!(answer.pagination, Some(Pagination::new(1, 1, edit + 1)));
            publications.push(Arc::downgrade(
                &server.published_index().await.symbol_view()?,
            ));
        }
        let held = || {
            publications
                .iter()
                .filter(|publication| publication.strong_count() > 0)
                .count()
        };
        // A background pass may still read the publication before the last one.
        let settled = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while held() > HELD_MAX {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(settled.is_ok(), "{} publications are held", held());
        Ok(())
    }

    #[tokio::test]
    async fn repeated_query_pages_do_not_exhaust_retained_views() -> TestResult {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "")?;
        std::fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let root = directory.path().canonicalize()?;
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        let mut request = QueryParams {
            context: rift_protocol::identity::SymbolNamespace::Local,
            query: "SELECT ?value { VALUES ?value { 1 2 } } ORDER BY ?value".to_owned(),
            max_results: 1,
            ..Default::default()
        };
        for page in 0..300 {
            request.page = page % 2 + 1;
            let output = server
                .graph_query(request.clone())
                .await
                .map_err(|error| format!("{error:?}"))?
                .0;
            let QueryReadResult::Results(answer) = output.result else {
                return Err("query result".into());
            };
            assert_eq!(answer.pagination, Some(Pagination::new(request.page, 1, 2)));
            request.revision = answer.revision.clone();
        }
        Ok(())
    }

    #[tokio::test]
    async fn distinct_queries_past_the_view_bound_release_the_oldest_answer() -> TestResult {
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(
            directory.path(),
            "[search.query]\nretained_views = 2\n",
        )?;
        std::fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let root = directory.path().canonicalize()?;
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        let query = |first: u64| QueryParams {
            context: rift_protocol::identity::SymbolNamespace::Local,
            query: format!(
                "SELECT ?value {{ VALUES ?value {{ {first} {} }} }} ORDER BY ?value",
                first + 1
            ),
            max_results: 1,
            ..Default::default()
        };
        let read = |request: QueryParams| {
            let server = server.clone();
            async move {
                let output = server
                    .graph_query(request)
                    .await
                    .map_err(|error| format!("{error:?}"))?
                    .0;
                match output.result {
                    QueryReadResult::Results(answer) => Ok::<_, String>(answer),
                    QueryReadResult::Unavailable(unavailable) => Err(format!("{unavailable:?}")),
                }
            }
        };
        let mut evaluations = move || {
            drain
                .queued_records()
                .iter()
                .filter(|record| {
                    record.message() == "worker admitted"
                        && serde_json::from_str::<Value>(record.fields())
                            .is_ok_and(|fields| fields["work"] == "graph query")
                })
                .count()
        };
        let first = read(query(0)).await?;
        for distinct in 1..=5 {
            let answer = read(query(distinct * 10)).await?;
            assert_eq!(answer.pagination, Some(Pagination::new(1, 1, 2)));
        }
        assert_eq!(
            evaluations(),
            6,
            "every distinct query past the bound is answered"
        );
        let mut released = query(0);
        released.page = 2;
        released.revision = first.revision.clone();
        let refused = read(released).await.expect_err("a released answer");
        assert!(refused.contains("read page 1 again"), "{refused}");
        assert_eq!(
            evaluations(),
            1,
            "a released answer is evaluated again to tell a page past its last"
        );
        let mut retained = query(50);
        retained.page = 2;
        retained.revision = first.revision;
        let answer = read(retained).await?;
        assert_eq!(answer.pagination, Some(Pagination::new(2, 1, 2)));
        assert_eq!(
            evaluations(),
            0,
            "a retained view still answers its later page"
        );
        Ok(())
    }

    /// A page past the last is empty, also when nobody read page 1. It keeps no answer, so a
    /// page with rows is still refused after it.
    #[tokio::test]
    async fn a_page_past_the_last_is_empty_without_a_kept_answer() -> TestResult {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "")?;
        std::fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let root = directory.path().canonicalize()?;
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        let read = |query: &str, page: u64| {
            let server = server.clone();
            let request = QueryParams {
                context: rift_protocol::identity::SymbolNamespace::Local,
                query: query.to_owned(),
                max_results: 1,
                page,
                ..Default::default()
            };
            async move {
                let output = server
                    .graph_query(request)
                    .await
                    .map_err(|error| format!("{error:?}"))?
                    .0;
                match output.result {
                    QueryReadResult::Results(answer) => Ok::<_, String>(answer),
                    QueryReadResult::Unavailable(unavailable) => Err(format!("{unavailable:?}")),
                }
            }
        };
        let rows = "SELECT ?value { VALUES ?value { 1 2 } } ORDER BY ?value";
        let past = read(rows, 99).await?;
        assert_eq!(past.pagination, Some(Pagination::new(99, 1, 2)));
        assert!(
            matches!(&past.answer, QueryAnswer::Bindings { bindings, .. } if bindings.is_empty()),
            "{past:?}"
        );
        let refused = read(rows, 2).await.expect_err("page 1 was not read");
        assert!(refused.contains("read page 1 again"), "{refused}");
        read(rows, 1).await?;
        let past = read(rows, 3).await?;
        assert_eq!(past.pagination, Some(Pagination::new(3, 1, 2)));
        let boolean = read("ASK { VALUES ?value { 1 } }", 2).await?;
        assert_eq!(boolean.answer, QueryAnswer::Boolean { value: true });
        assert_eq!(boolean.pagination, None);
        Ok(())
    }

    #[tokio::test]
    async fn graph_query_acquires_complete_local_semantics_for_general_algebra() -> TestResult {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(
            directory.path(),
            "[global]\nenabled = false\n[languages.toml]\nenabled = false\n[languages.python]\nstdlib = false\n[languages.python.lsp]\nembedded = 'ty'\n",
        )?;
        std::fs::write(
            directory.path().join("pyproject.toml"),
            "[project]\nname = 'graph-fixture'\nversion = '0.1.0'\n[build-system]\nrequires=['setuptools==80.9.0']\nbuild-backend='setuptools.build_meta'\n[tool.setuptools]\npy-modules=['helper','main']\n",
        )?;
        std::fs::write(
            directory.path().join("helper.py"),
            "def beacon() -> int:\n    return other()\n\ndef other() -> int:\n    return 0\n",
        )?;
        std::fs::write(
            directory.path().join("main.py"),
            "from helper import beacon\n\nbeacon()\n\ndef caller() -> int:\n    return beacon() + beacon()\n\ncaller()\n",
        )?;
        let root = directory.path().canonicalize()?;
        dependency_inventory::observed_python_environment(&root)?;
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        server.start_fixture_python().await?;
        let count = server
            .graph_query(QueryParams {
                context: rift_protocol::identity::SymbolNamespace::Local,
                query: "SELECT ?name ?kind (COUNT(?usage) AS ?n) FROM <urn:rift:graph:local> { \
                        ?symbol :name ?name; :usages ?usage . ?usage :kind ?kind . FILTER (?name = 'beacon') \
                        } GROUP BY ?name ?kind ORDER BY ?kind"
                    .to_owned(),
                language: QueryLanguage::Sparql,
                ..Default::default()
            })
            .await
            .map_err(|failure| format!("{failure:?}"))?
            .0
            .result;
        assert!(
            matches!(&count, QueryReadResult::Results(result)
                if matches!(&result.answer, QueryAnswer::Bindings { bindings, .. }
                    if bindings.len() == 3
                        && bindings.iter().zip([("calls", "3"), ("imports", "1"), ("references", "4")]).all(|(row, (kind, count))|
                            matches!(&row["kind"], rift_protocol::query::RdfTerm::Literal { value, .. } if value == kind)
                            && matches!(&row["n"], rift_protocol::query::RdfTerm::Literal { value, .. } if value == count)))),
            "{count:?}"
        );

        let negative = server
            .graph_query(QueryParams {
                context: rift_protocol::identity::SymbolNamespace::Local,
                query: "ASK { ?caller a :Symbol; :name 'caller' . \
                        FILTER NOT EXISTS { ?caller :references ?target . ?target :name 'other' } }"
                    .to_owned(),
                language: QueryLanguage::Sparql,
                ..Default::default()
            })
            .await
            .map_err(|failure| format!("{failure:?}"))?
            .0
            .result;
        assert!(
            matches!(&negative, QueryReadResult::Results(result)
                if matches!(&result.answer, QueryAnswer::Boolean { value: true })),
            "{negative:?}"
        );
        let mixed = server
            .graph_query(QueryParams {
            context: rift_protocol::identity::SymbolNamespace::Local,
                query: "SELECT DISTINCT ?name { ?start :calls/:references ?end; :name 'caller' . ?end :name ?name } ORDER BY ?name"
                    .to_owned(),
                language: QueryLanguage::Sparql,
            ..Default::default()
            })
            .await
            .map_err(|failure| format!("{failure:?}"))?
            .0.result;
        assert!(
            matches!(&mixed, QueryReadResult::Results(result)
                if matches!(&result.answer, QueryAnswer::Bindings { bindings, .. }
                    if bindings.len() == 2
                        && bindings.iter().zip(["int", "other"]).all(|(row, expected)|
                            matches!(&row["name"], rift_protocol::query::RdfTerm::Literal { value, .. } if value == expected)))),
            "{mixed:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn graph_query_keeps_each_local_usage_and_its_exact_source() -> TestResult {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(
            directory.path(),
            "[global]\nenabled = false\n[languages.python.lsp]\nembedded = 'ty'\n",
        )?;
        std::fs::write(
            directory.path().join("pyproject.toml"),
            "[build-system]\nrequires=['setuptools==80.9.0']\nbuild-backend='setuptools.build_meta'\n[tool.setuptools]\npy-modules=['helper','main']\n",
        )?;
        std::fs::write(
            directory.path().join("helper.py"),
            "def beacon() -> int:\n    return 7\n",
        )?;
        std::fs::write(
            directory.path().join("main.py"),
            "from helper import beacon\n\nresult = beacon()\n\ndef caller() -> int:\n    return beacon() + beacon()\n",
        )?;
        let root = directory.path().canonicalize()?;
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        let published = Arc::clone(&server.published.read().await.current);
        let id = crate::server::declared_fqdn(&published.reads, "beacon")?;
        let params = QueryParams {
            query: format!(
                "SELECT ?start ?text {{ <{}> :usages ?usage . ?usage :range/:start ?start ; :source ?text . FILTER (?text = 'beacon') }} ORDER BY DESC(?start + 1)",
                id.as_str()
            ),
            ..Default::default()
        };
        let result = server
            .graph_query(params)
            .await
            .map_err(|failure| format!("{failure:?}"))?
            .0
            .result;
        let QueryReadResult::Results(result) = result else {
            return Err(format!("expected captured usages, received {result:?}").into());
        };
        let QueryAnswer::Bindings { bindings, .. } = result.answer else {
            return Err("expected usage bindings".into());
        };
        assert_eq!(bindings.len(), 4, "{bindings:?}");
        assert!(bindings.iter().all(|binding| matches!(
            &binding["text"], rift_protocol::query::RdfTerm::Literal { value, .. } if value == "beacon"
        )));
        let count = server
            .graph_query(QueryParams {
                query: format!(
                    "SELECT (COUNT(?usage) AS ?n) {{ <{}> :usages ?usage }}",
                    id.as_str()
                ),
                ..Default::default()
            })
            .await
            .map_err(|failure| format!("{failure:?}"))?
            .0
            .result;
        assert!(
            matches!(count, QueryReadResult::Results(ref result)
            if matches!(&result.answer, QueryAnswer::Bindings { bindings, .. }
                if matches!(&bindings[0]["n"], rift_protocol::query::RdfTerm::Literal { value, .. } if value == "4"))),
            "{count:?}"
        );

        let metadata = server
            .graph_query(QueryParams {
                query: format!(
                    "SELECT DISTINCT ?name {{ ?caller :references <{}>; :name ?name }}",
                    id.as_str()
                ),
                ..Default::default()
            })
            .await
            .map_err(|failure| format!("{failure:?}"))?
            .0
            .result;
        assert!(
            matches!(metadata, QueryReadResult::Results(ref result)
            if matches!(&result.answer, QueryAnswer::Bindings { bindings, .. }
                if bindings.iter().any(|row| matches!(&row["name"], rift_protocol::query::RdfTerm::Literal { value, .. } if value == "caller")))),
            "{metadata:?}"
        );
        let evidence = server.graph_query(QueryParams {
            query: format!("SELECT ?source ?unit {{ ?syntax_element :of <{}> ; :index 0 ; :source ?source ; :range [ :unit ?unit ; :start ?start ; :end ?end ] }}", id.as_str()),
        ..Default::default()
        }).await.map_err(|failure| format!("{failure:?}"))?.0.result;
        assert!(
            matches!(evidence, QueryReadResult::Results(ref result)
            if matches!(&result.answer, QueryAnswer::Bindings { bindings, .. }
                if matches!(&bindings[0]["unit"], rift_protocol::query::RdfTerm::Iri { value } if value == "rift://source?namespace=local&path=helper.py")
                && matches!(&bindings[0]["source"], rift_protocol::query::RdfTerm::Literal { value, .. } if value.contains("return 7")))),
            "{evidence:?}"
        );
        Ok(())
    }

    const ROOT: &str = "rift://symbol/rust/demo#root";
    const A: &str = "rift://symbol/rust/demo#a";
    const B: &str = "rift://symbol/rust/dependency#b";
    const C: &str = "rift://symbol/rust/dependency#c";

    pub(super) fn json_response(value: &Value) -> impl axum::response::IntoResponse + use<> {
        let mut value = value.clone();
        if (value.get("symbols").is_some()
            || value.get("results").is_some()
            || value.get("contents").is_some()
            || value.get("outcome").is_some())
            && let Some(fields) = value.as_object_mut()
        {
            fields
                .entry("analyzer_revision")
                .or_insert(json!("analyzer-v1"));
            fields
                .entry("corpus_revision")
                .or_insert(json!("corpus-v1"));
        }
        ([("content-type", "application/json")], value.to_string())
    }

    /// The stats answer carrying graph capabilities.
    pub(super) fn graph_capabilities(managers: &[&str], edges: &[Value]) -> Value {
        json!({
            "namespaces": [], "capabilities": {
            "supported_package_managers": managers,
                    "supported_features": ["search", "symbols", "edges", "sources"],
                    "analyzer_revision": "analyzer-v1",
                    "corpus_revision": "corpus-v1",
                    "required_search_fields": ["name","qualified_name","documentation","signature"],
                    "bounds": {
                        "request_body_bytes_max": 1_048_576, "response_body_bytes_max": 1_048_576,
                        "dependency_entries_max": 100, "query_bytes_max": 4096, "query_terms_max": 32,
                        "query_term_bytes_max": 256, "identifiers_max": 16, "identifier_bytes_max": 4096,
                        "packages_max": 100, "page_limit_min": 1, "page_limit_max": 100,
                        "page_limit_default": 10,
                        "warnings_max": 32, "source_bytes_max": 1_048_576
                    },
                    "edge_features": edges
            }
        })
    }

    pub(super) fn graph_adjacency_capability(direction: &str, kinds: &[&str]) -> Value {
        json!({
            "direction": direction, "kinds": kinds, "bounds": {
                "max_ids": 8, "max_kinds": 4, "max_edges": 100,
                "max_occurrences": 100, "max_symbols": 100, "max_sources": 100
            }
        })
    }

    fn graph_id(address: &Value) -> &'static str {
        [
            ROOT,
            A,
            B,
            C,
            PACKAGE_GREETING,
            PACKAGE_BRIDGE,
            PACKAGE_ENTRY,
            PACKAGE_OUTER,
        ]
        .into_iter()
        .find(|id| graph_address(id) == *address)
        .expect("known graph address")
    }

    fn remote_query(query: String) -> TestResult<QueryParams> {
        Ok(QueryParams {
            context: SymbolNamespace::registry_package("cargo", "crates.io", "demo")?,
            query,
            ..Default::default()
        })
    }

    fn resolved_fixture_query(text: &str) -> TestResult<GraphQuery> {
        let queries = GraphQuery::resolve_symbols(text, &GraphLimits::default(), |address| {
            Ok::<_, rift_error::RiftError>(vec![address.clone()])
        })?;
        queries
            .into_iter()
            .next()
            .ok_or_else(|| "fixture candidate".into())
    }

    fn graph_address(id: &str) -> Value {
        let id = rift_protocol::identity::SymbolAddress::parse(id).expect("graph identity");
        json!(id)
    }

    fn graph_fixture_symbol(id: &str) -> (Value, String) {
        let identity = rift_protocol::identity::SymbolAddress::parse(id).expect("graph identity");
        let (manager, registry, package) = if [ROOT, A].contains(&id) {
            ("cargo", "crates.io", "demo")
        } else if [B, C].contains(&id) {
            ("cargo", "crates.io", "dependency")
        } else if id == PACKAGE_GREETING {
            ("pypi", "pypi.org", "greeting")
        } else {
            ("pypi", "pypi.org", "otherpkg")
        };
        let name = id.split_once('#').expect("declaration").1;
        let version = if [ROOT, A, PACKAGE_GREETING].contains(&id) {
            "1.0.0"
        } else {
            "2.0.0"
        };
        let language = identity.language();
        let extension = if manager == "pypi" { "py" } else { "rs" };
        let text = format!("// header\nfn {name}() {{ \"café\"; }}");
        let uri = format!(
            "rift://source?namespace={manager}&registry={registry}&package={package}&revision={version}&path=src/{name}.{extension}#10-{}",
            text.len()
        );
        (
            json!({"symbol":{"fqdn":graph_address(id),"name":name,"kind":"function"},
            "sources":[{"uri":uri,"language":language,"origin":{"source_kind":"authored","location":"dependency",
                "package":{"manager":manager,"registry":registry,"name":package,"version":version}}}]}),
            text,
        )
    }

    pub(super) fn graph_metadata(request: &Value) -> Value {
        let addresses = request["fqdn"]
            .as_array()
            .cloned()
            .unwrap_or_else(|| vec![request["fqdn"].clone()]);
        let symbols = addresses.into_iter().map(|address| {
            let (candidate, _) = graph_fixture_symbol(graph_id(&address));
            json!({"fqdn":address,"candidates":[candidate],"pagination":{"page":1,"pages":1,"max_results":request["max_results"],"total":1}})
        }).collect::<Vec<_>>();
        json!({"revision":request.get("revision").cloned().unwrap_or(json!("pkg:cargo/demo@1.0.0")),"symbols":symbols})
    }

    pub(super) fn graph_edges(request: &Value, incoming: bool) -> Value {
        let addresses = request["fqdn"]
            .as_array()
            .cloned()
            .unwrap_or_else(|| vec![request["fqdn"].clone()]);
        let symbols=addresses.into_iter().map(|address| {
            let seed=graph_id(&address);
            let (next, kind) = match seed {
                ROOT => (A,"calls"), A => (B,"references"), B => (C,"calls"),
                PACKAGE_GREETING => (PACKAGE_BRIDGE,"calls"), PACKAGE_BRIDGE => (PACKAGE_ENTRY,"calls"), PACKAGE_ENTRY => (PACKAGE_OUTER,"calls"),
                _ => panic!("graph edge seed")
            };
            let (selected,_) = graph_fixture_symbol(seed);
            let (other,_) = graph_fixture_symbol(next);
            let (from,to)=if incoming {(&other,&selected)} else {(&selected,&other)};
            let edge=json!({"from":from["sources"][0]["uri"],"from_symbol":from["symbol"]["fqdn"],
                "to":to["symbol"]["fqdn"],"kind":kind,"kinds":[kind],"providers":["static"],
                "entries":[{"range":{"start":10,"end":11},"derivation":"resolution","target_source":to["sources"][0]["uri"]}]});
            json!({"fqdn":address,"candidates":[{"sources":[selected["sources"][0]["uri"]],"edges":[edge]}],
                "pagination":{"page":1,"pages":1,"max_results":request["max_results"],"total":1}})
        }).collect::<Vec<_>>();
        json!({"revision":request["revision"],"symbols":symbols})
    }

    fn graph_metadata_routes(router: axum::Router) -> axum::Router {
        use axum::routing::post;
        router.route("/rift/v1/symbols",post(|bytes:axum::body::Bytes|async move {
            let request:Value=serde_json::from_slice(&bytes).expect("symbol request");
            json_response(&graph_metadata(&request))
        })).route("/rift/v1/sources",post(|bytes:axum::body::Bytes|async move {
            let request:Value=serde_json::from_slice(&bytes).expect("source request");
            let id=[ROOT,A,B,C].into_iter().find(|id| {
                let (candidate,_)=graph_fixture_symbol(id);
                candidate["sources"][0]["uri"].as_str().expect("URI").split('#').next()==request["uri"].as_str()
            }).expect("known source");
            let (_,text)=graph_fixture_symbol(id);
            json_response(&json!({"contents":[{"uri":request["uri"],"mimeType":"text/plain","text":text}]}))
        }))
    }

    fn graph_edge_routes(requests: Arc<tokio::sync::Mutex<Vec<Value>>>) -> axum::Router {
        use axum::routing::post;
        axum::Router::new()
            .route(
                "/rift/v1/stats",
                axum::routing::get(|| async {
                    json_response(&graph_capabilities(
                        &["cargo"],
                        &[graph_adjacency_capability("out", &["calls", "references"])],
                    ))
                }),
            )
            .route(
                "/rift/v1/edges",
                post(move |bytes: axum::body::Bytes| {
                    let requests = Arc::clone(&requests);
                    async move {
                        let request: Value =
                            serde_json::from_slice(&bytes).expect("occurrence request");
                        let mut response = graph_edges(&request, false);
                        let mut observed = requests.lock().await;
                        observed.push(request);
                        if observed.len() > 3 {
                            response["corpus_revision"] = json!("changed-corpus");
                        }
                        json_response(&response)
                    }
                }),
            )
    }

    fn remote_graph_routes(requests: Arc<tokio::sync::Mutex<Vec<Value>>>) -> axum::Router {
        graph_metadata_routes(graph_edge_routes(requests))
    }

    const PACKAGE_GREETING: &str = "rift://symbol/python/greeting/core#greet";
    const PACKAGE_BRIDGE: &str = "rift://symbol/python/otherpkg#bridge";
    const PACKAGE_ENTRY: &str = "rift://symbol/python/otherpkg#entry";
    const PACKAGE_OUTER: &str = "rift://symbol/python/otherpkg#outer";

    fn reverse_graph_routes() -> axum::Router {
        graph_metadata_routes(
            axum::Router::new()
                .route(
                    "/rift/v1/stats",
                    axum::routing::get(|| async {
                        json_response(&graph_capabilities(
                            &["pypi"],
                            &[graph_adjacency_capability("in", &["calls"])],
                        ))
                    }),
                )
                .route(
                    "/rift/v1/edges",
                    axum::routing::post(|bytes: axum::body::Bytes| async move {
                        let request: Value =
                            serde_json::from_slice(&bytes).expect("incoming occurrence request");
                        assert_eq!(request["direction"], "in");
                        assert_eq!(
                            request["context"]["packages"]
                                .as_array()
                                .expect("exact domain")
                                .len(),
                            2
                        );
                        json_response(&graph_edges(&request, true))
                    }),
                ),
        )
    }

    fn reverse_graph_workspace(
        root: &std::path::Path,
        endpoint: std::net::SocketAddr,
    ) -> TestResult {
        crate::server::hermetic_workspace(
            root,
            &format!(
                "[source]\nexclude = ['.venv/**']\n\
                 [languages.toml]\nenabled = false\n\
                 [languages.python]\nstdlib = false\n\
                 [languages.python.lsp]\nembedded = 'ty'\n\
                 [global]\nenabled = true\nendpoint = 'http://{endpoint}/rift'\nattempts = 1\n"
            ),
        )?;
        let site_packages = root.join(if cfg!(windows) {
            ".venv/Lib/site-packages"
        } else {
            ".venv/lib/python3.12/site-packages"
        });
        let files = [
            (
                root.join("pyproject.toml"),
                "[project]\nname = 'app'\nversion = '0.1.0'\ndependencies = ['greeting', 'otherpkg']\n\
              [build-system]\nrequires = ['setuptools==80.9.0']\nbuild-backend = 'setuptools.build_meta'\n\
              [tool.setuptools]\npy-modules = ['app']\n",
            ),
            (
                root.join("uv.lock"),
                "version = 1\n[[package]]\nname = 'app'\nversion = '0.1.0'\nsource = {editable='.'}\n\
              [[package]]\nname = 'greeting'\nversion = '1.0.0'\nsource = {registry='https://pypi.org/simple'}\n\
              [[package]]\nname = 'otherpkg'\nversion = '2.0.0'\nsource = {registry='https://pypi.org/simple'}\n",
            ),
            (
                root.join("app.py"),
                "from greeting.core import greet\n\ndef hello() -> str:\n    return greet('rift')\n\ndef entry() -> str:\n    return hello()\n",
            ),
            (
                root.join(".venv/pyvenv.cfg"),
                "home=/usr/bin\nversion_info=3.12.4\n",
            ),
            (
                site_packages.join("greeting/__init__.py"),
                "from greeting.core import greet\n",
            ),
            (
                site_packages.join("greeting/core.py"),
                "def greet(name: str) -> str:\n    return name\n",
            ),
            (
                site_packages.join("greeting-1.0.0.dist-info/RECORD"),
                "greeting/__init__.py,,\ngreeting/core.py,,\ngreeting-1.0.0.dist-info/RECORD,,\n",
            ),
        ];
        for (path, source) in files {
            std::fs::create_dir_all(path.parent().ok_or("fixture file parent")?)?;
            std::fs::write(path, source)?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn graph_query_combines_package_and_local_incoming_calls() -> TestResult {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let endpoint = listener.local_addr()?;
        let service =
            tokio::spawn(async move { axum::serve(listener, reverse_graph_routes()).await });
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        reverse_graph_workspace(&root, endpoint)?;
        let limits = rift_index::WorkspaceIndexLimits::default();
        let server = RiftMcp::build_settled(&root, limits).await?;
        let query = QueryParams {
            context: SymbolNamespace::registry_package("pypi", "pypi.org", "greeting")?,
            query: format!("SELECT DISTINCT ?caller {{ ?caller :calls <{PACKAGE_GREETING}> }}"),
            language: QueryLanguage::Sparql,
            ..Default::default()
        };
        let inverse = QueryParams {
            context: SymbolNamespace::registry_package("pypi", "pypi.org", "otherpkg")?,
            query: format!(
                "SELECT DISTINCT ?caller {{ <{PACKAGE_BRIDGE}> ^:calls/^:calls ?caller }}"
            ),
            language: QueryLanguage::Sparql,
            ..Default::default()
        };
        for (query, expected) in [
            (
                query.clone(),
                ["rift://symbol/python/app#hello", PACKAGE_BRIDGE].as_slice(),
            ),
            (inverse, [PACKAGE_OUTER].as_slice()),
        ] {
            let response = server
                .graph_query(query)
                .await
                .map_err(|failure| format!("{failure:?}"))?
                .0
                .result;
            let QueryReadResult::Results(result) = response else {
                return Err(
                    format!("expected complete local and package callers: {response:?}").into(),
                );
            };
            let QueryAnswer::Bindings { bindings, .. } = result.answer else {
                return Err("expected caller bindings".into());
            };
            let ids = bindings
                .iter()
                .filter_map(|row| match &row["caller"] {
                    rift_protocol::query::RdfTerm::Iri { value } => Some(value.as_str()),
                    _ => None,
                })
                .collect::<std::collections::BTreeSet<_>>();
            assert_eq!(ids, expected.iter().copied().collect());
        }

        let witness = server
            .graph_query(QueryParams {
                context: SymbolNamespace::registry_package("pypi", "pypi.org", "greeting")?,
                query: format!("ASK {{ <{PACKAGE_GREETING}> ^:calls/^:calls ?caller }}"),
                language: QueryLanguage::Sparql,
                ..Default::default()
            })
            .await
            .map_err(|failure| format!("{failure:?}"))?
            .0
            .result;
        assert!(
            matches!(
                &witness,
                QueryReadResult::Results(result)
                    if matches!(result.answer, QueryAnswer::Boolean { value: true })
            ),
            "{witness:?}"
        );

        // One server owns a workspace's store: the first ends before the second opens it,
        // or its rebuild of the new files would stamp the store the second one reads.
        server.validation.cancellation.cancel();
        drop(server);
        // A declaration whose own header is unreadable keeps no identity.
        std::fs::write(
            root.join("unestablished.py"),
            "def stray():\n    pass\n\n\ndef might_call(:\n    pass\n",
        )?;
        let partial = RiftMcp::build_settled(&root, limits).await?;
        let response = partial
            .graph_query(query)
            .await
            .map_err(|failure| format!("{failure:?}"))?
            .0
            .result;
        assert_identified_incoming_callers(response)?;
        service.abort();
        Ok(())
    }

    /// A file without readable text and one with a call no one can name each leave the index
    /// short. The callers in the other files are known all the same.
    #[tokio::test]
    async fn callers_of_a_package_symbol_are_answered_beside_a_broken_file() -> TestResult {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let endpoint = listener.local_addr()?;
        let service =
            tokio::spawn(async move { axum::serve(listener, reverse_graph_routes()).await });
        for (path, text) in [
            ("unreadable.py", "def held(): pass\n\0"),
            (
                "broken.py",
                "def held():\n    return absent('rift')\n\ndef cut(:\n",
            ),
        ] {
            let directory = tempfile::tempdir()?;
            let root = directory.path().canonicalize()?;
            reverse_graph_workspace(&root, endpoint)?;
            std::fs::write(root.join(path), text)?;
            let limits = rift_index::WorkspaceIndexLimits::default();
            let server = RiftMcp::build_settled(&root, limits).await?;
            let response = server
                .graph_query(QueryParams {
                    context: SymbolNamespace::registry_package("pypi", "pypi.org", "greeting")?,
                    query: format!("SELECT ?caller {{ ?caller :calls <{PACKAGE_GREETING}> }}"),
                    language: QueryLanguage::Sparql,
                    ..Default::default()
                })
                .await
                .map_err(|failure| format!("{path}: {failure:?}"))?
                .0
                .result;
            let QueryReadResult::Results(answer) = response else {
                return Err(format!("{path}: {response:?}").into());
            };
            let QueryAnswer::Bindings { bindings, .. } = &answer.answer else {
                return Err(format!("{path}: {answer:?}").into());
            };
            let callers = bindings
                .iter()
                .filter_map(|row| match &row["caller"] {
                    rift_protocol::query::RdfTerm::Iri { value } => Some(value.as_str()),
                    _ => None,
                })
                .collect::<std::collections::BTreeSet<_>>();
            let expected = ["rift://symbol/python/app#hello", PACKAGE_BRIDGE];
            assert_eq!(callers, expected.into(), "{path}");
        }
        service.abort();
        Ok(())
    }

    fn assert_identified_incoming_callers(response: QueryReadResult) -> TestResult {
        let QueryReadResult::Results(answer) = response else {
            return Err(format!("identified callers remain available: {response:?}").into());
        };
        let expected = ["rift://symbol/python/app#hello", PACKAGE_BRIDGE];
        assert!(
            matches!(&answer.answer, QueryAnswer::Bindings { bindings, .. }
        if bindings.len() == expected.len() && bindings.iter().all(|row|
            matches!(&row["caller"], rift_protocol::query::RdfTerm::Iri { value }
                if expected.contains(&value.as_str())))),
            "{answer:?}"
        );
        assert!(
            answer.warnings.iter().any(
                |warning| matches!(warning, ReadWarning::EdgeCoverageMissing { detail, .. }
            if detail.contains("identities"))
            ),
            "{:?}",
            answer.warnings
        );
        Ok(())
    }

    #[tokio::test]
    async fn graph_query_walks_mixed_hops_across_exact_releases_in_one_captured_view() -> TestResult
    {
        let requests_seen = Arc::new(tokio::sync::Mutex::new(Vec::<Value>::new()));
        let app = remote_graph_routes(Arc::clone(&requests_seen));
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let endpoint = listener.local_addr()?;
        let service = tokio::spawn(async move { axum::serve(listener, app).await });
        let directory = tempfile::tempdir()?;
        std::fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        crate::server::hermetic_workspace(
            directory.path(),
            &format!(
                "[global]\nenabled = true\nendpoint = 'http://{endpoint}/rift'\nattempts = 1\n\n\
                 [[dependencies.packages]]\nmanager = 'cargo'\nregistry = 'crates.io'\nname = 'demo'\nversion = '1.0.0'\n\n\
                 [[dependencies.packages]]\nmanager = 'cargo'\nregistry = 'crates.io'\nname = 'dependency'\nversion = '2.0.0'\n"
            ),
        )?;
        let root = directory.path().canonicalize()?;
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        let published = Arc::clone(&server.published.read().await.current);
        assert!(
            published
                .reads
                .dependency_context()
                .select_release(
                    &rift_protocol::identity::SymbolNamespace::Package {
                        manager: "cargo".into(),
                        registry: (),
                        name: "demo".into()
                    },
                    None
                )
                .expect("unambiguous release")
                .is_some(),
            "expected exact release in {:?}",
            published.reads.dependency_context().entries()
        );
        assert!(published.configuration.global_configuration().enabled);
        let query = format!("SELECT ?callee {{ <{ROOT}> :calls/:references/:calls ?callee }}");
        let graph = resolved_fixture_query(&query)?;
        assert!(graph.adjacency_selection().is_some(), "{graph:?}");
        let result = server
            .graph_query(remote_query(query.clone())?)
            .await
            .map_err(|failure| format!("{failure:?}"))?
            .0
            .result;
        let QueryReadResult::Results(result) = result else {
            return Err(format!(
                "expected captured remote path, received {result:?} after {:?} requests",
                requests_seen.lock().await.as_slice()
            )
            .into());
        };
        let QueryAnswer::Bindings { bindings, .. } = result.answer else {
            return Err("expected call bindings".into());
        };
        assert_eq!(bindings.len(), 1, "{bindings:?}");
        assert!(
            matches!(&bindings[0]["callee"], rift_protocol::query::RdfTerm::Iri { value } if value == "rift://symbol/rust/dependency#c")
        );
        let requests_seen = requests_seen.lock().await;
        assert!(
            requests_seen
                .iter()
                .all(|request| request["direction"] == "out")
        );
        assert_eq!(requests_seen[0]["revision"], "pkg:cargo/demo@1.0.0");
        assert_eq!(requests_seen[1]["revision"], "pkg:cargo/demo@1.0.0");
        assert_eq!(requests_seen[2]["revision"], "pkg:cargo/dependency@2.0.0");
        assert_eq!(requests_seen.len(), 3);
        assert!(requests_seen.iter().all(|request| request["context"]["packages"]
            == json!([
                {"manager":"cargo","registry":"crates.io","name":"demo","version":"1.0.0"},
                {"manager":"cargo","registry":"crates.io","name":"dependency","version":"2.0.0"}
            ])));
        drop(requests_seen);
        let changed = server
            .graph_query(remote_query(query.replacen(
                "SELECT ?callee",
                "SELECT DISTINCT ?callee",
                1,
            ))?)
            .await
            .map(|answer| answer.0.result)
            .map_err(|failure| format!("{failure:?}"));
        assert!(
            matches!(&changed, Err(_) | Ok(QueryReadResult::Unavailable(_))),
            "{changed:?}"
        );
        service.abort();
        Ok(())
    }

    #[tokio::test]
    async fn graph_query_answers_from_retained_edge_witnesses() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        crate::server::hermetic_workspace(&root, "")?;
        std::fs::write(
            root.join("main.mjs"),
            "import { start as run } from './helper.mjs';\nexport function caller() { run(); { const run = 0; run(); } }\n",
        )?;
        std::fs::write(root.join("helper.mjs"), "export function start() {}\n")?;
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        let source_symbol = static_endpoint(&server, "caller").await?;
        let target_symbol = static_endpoint(&server, "start").await?;
        for (query, witnesses) in [
            (
                format!("SELECT ?callee {{ <{source_symbol}> :calls ?callee }}"),
                true,
            ),
            (
                format!("SELECT (COUNT(?callee) AS ?n) {{ <{source_symbol}> :calls ?callee }}"),
                false,
            ),
        ] {
            let graph = resolved_fixture_query(&query)?;
            assert!(graph.adjacency_selection().is_some(), "{query}");
            let response = server
                .graph_query(QueryParams {
                    query,
                    ..Default::default()
                })
                .await
                .map_err(|failure| format!("{failure:?}"))?
                .0
                .result;
            let warnings = match &response {
                QueryReadResult::Results(answer) if witnesses => {
                    assert!(
                        matches!(&answer.answer, QueryAnswer::Bindings { bindings, .. }
                        if matches!(bindings.as_slice(), [row] if matches!(
                            row.get("callee"), Some(rift_protocol::query::RdfTerm::Iri { value }) if value == target_symbol.as_str()
                        ))),
                        "{answer:?}"
                    );
                    &answer.warnings
                }
                QueryReadResult::Results(answer) => {
                    assert!(
                        matches!(&answer.answer, QueryAnswer::Bindings { bindings, .. }
                        if matches!(bindings.as_slice(), [row] if matches!(row.get("n"),
                            Some(rift_protocol::query::RdfTerm::Literal { value, .. }) if value == "1"))),
                        "{answer:?}"
                    );
                    &answer.warnings
                }
                other @ QueryReadResult::Unavailable(_) => {
                    return Err(format!("unexpected query result: {other:?}").into());
                }
            };
            assert!(
                warnings
                    .iter()
                    .any(|warning| matches!(warning, ReadWarning::EdgeCoverageMissing { .. })),
                "{response:?}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn graph_query_reads_captured_declaration_excerpts_without_an_exact_syntax_element_read()
    -> TestResult {
        let requests = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let app = remote_graph_routes(Arc::clone(&requests));
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let endpoint = listener.local_addr()?;
        let service = tokio::spawn(async move { axum::serve(listener, app).await });
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        crate::server::hermetic_workspace(
            &root,
            &format!(
                "[global]\nenabled = true\nendpoint = 'http://{endpoint}/rift'\nattempts = 1\n\n\
                 [[dependencies.packages]]\nmanager = 'cargo'\nregistry = 'crates.io'\nname = 'demo'\nversion = '1.0.0'\n"
            ),
        )?;
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        let statement = format!(
            "SELECT ?source ?unit ?start ?end ?revision ?provider {{ <{ROOT}> :calls ?target . \
             ?edge a :Edge; :from <{ROOT}>; :to ?target; :provider ?provider . \
             ?syntax_element :of ?target; :index 0; :source ?source; :contribution ?contribution . \
             ?contribution :of ?target; :unit ?unit; :start ?start; :end ?end; :revision ?revision }}"
        );
        let response = server
            .graph_query(QueryParams {
                context: SymbolNamespace::registry_package("cargo", "crates.io", "demo")?,
                query: statement,
                language: QueryLanguage::Sparql,
                ..Default::default()
            })
            .await
            .map_err(|failure| format!("{failure:?}"))?
            .0
            .result;
        let QueryReadResult::Results(result) = response else {
            return Err(
                format!("expected captured declaration excerpt, received {response:?}").into(),
            );
        };
        let QueryAnswer::Bindings { bindings, .. } = result.answer else {
            return Err("expected declaration bindings".into());
        };
        assert_eq!(bindings.len(), 1);
        let row = serde_json::to_value(&bindings[0])?;
        assert_eq!(row["source"]["value"], "fn a() { \"café\"; }");
        assert_eq!(
            row["unit"]["value"],
            "rift://source?namespace=cargo&registry=crates.io&package=demo&revision=1.0.0&path=src/a.rs"
        );
        assert_eq!(row["provider"]["value"], "static");
        assert_eq!(row["start"]["value"], "10");
        assert_eq!(row["end"]["value"], "29");
        assert_eq!(row["revision"]["value"], "pkg:cargo/demo@1.0.0");

        let Err(metadata) = server.graph_query(QueryParams {
            context: SymbolNamespace::registry_package("cargo", "crates.io", "demo")?,
            query: format!("SELECT ?kind {{ <{ROOT}> :calls ?target . ?syntax_element :of ?target; :index 0; :kind ?kind }}"),
            language: QueryLanguage::Sparql,
        ..Default::default()
        }).await else {
            return Err("the kind of a reached syntax element is not served".into());
        };
        assert_eq!(
            wire_code(&metadata),
            Some(rift_protocol::error::ErrorCode::CapabilityUnavailable)
        );
        assert!(
            format!("{metadata:?}").contains("kind or language of the syntax elements"),
            "{metadata:?}"
        );
        let requests = requests.lock().await;
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0]["include"], json!({"providers": true}));
        service.abort();
        Ok(())
    }

    fn remote_source_page(request: &Value) -> Value {
        let uri = rift_protocol::identity::SourceAddress::parse(
            request["uri"].as_str().expect("source URI"),
        )
        .expect("selected source");
        let unit = uri.without_range();
        let first = unit
            .with_range(rift_protocol::read::TextRange { start: 0, end: 12 })
            .expect("first declaration");
        let second = unit
            .with_range(rift_protocol::read::TextRange { start: 13, end: 25 })
            .expect("second declaration");
        let range = uri.range().cloned().expect("selected range");
        let full = "fn root() {}\nfn root() {}";
        let text = &full[usize::try_from(range.start).expect("fixture start")
            ..usize::try_from(range.end).expect("fixture end")];
        let syntax = [
            json!({"index":0,"unit":unit,"contribution":first,"language":"rust","kind":"function_item","range":{"start":0,"end":12}}),
            json!({"index":1,"parent":0,"unit":unit,"contribution":first,"language":"rust","kind":"identifier","range":{"start":3,"end":7}}),
            json!({"index":2,"unit":unit,"contribution":second,"language":"rust","kind":"function_item","range":{"start":13,"end":25}}),
            json!({"index":3,"parent":2,"unit":unit,"contribution":second,"language":"rust","kind":"identifier","range":{"start":16,"end":20}}),
        ]
        .into_iter()
        .filter(|element| {
            element["range"]["start"].as_u64() >= Some(range.start)
                && element["range"]["end"].as_u64() <= Some(range.end)
        })
        .collect::<Vec<_>>();
        json!({"contents":[{"uri":uri,"mimeType":"text/plain","text":text}],"syntax":syntax})
    }

    fn remote_syntax_symbols(request: &Value) -> Value {
        const RELEASE: &str = "pkg:cargo/demo@1.0.0";
        assert_eq!(request["fqdn"], graph_address(ROOT));
        assert_eq!(request["revision"], RELEASE);
        let (mut candidate, _) = graph_fixture_symbol(ROOT);
        let original = candidate["sources"][0].clone();
        candidate["sources"] = json!([original.clone(), original]);
        for (index, range) in ["0-12", "13-25"].into_iter().enumerate() {
            candidate["sources"][index]["uri"] = json!(format!(
                "rift://source?namespace=cargo&registry=crates.io&package=demo&revision=1.0.0&path=src/lib.rs#{range}"
            ));
        }
        let entry = json!({"fqdn":graph_address(ROOT),"candidates":[candidate],"pagination":{"page":1,"pages":1,"max_results":request["max_results"],"total":2}});
        json!({"revision":RELEASE,"symbols":[entry]})
    }

    async fn assert_unavailable_syntax(server: &RiftMcp) -> TestResult {
        for text in [
            format!(
                "SELECT ?kind {{ ?element a :SyntaxElement; :of <{ROOT}>; :kind ?kind FILTER(?kind = 'identifier') }}"
            ),
            format!("ASK {{ ?element a :SyntaxElement; :of <{ROOT}>; :kind 'absent_kind' }}"),
            format!(
                "SELECT ?kind {{ ?element a :SyntaxElement; :of <{ROOT}>; :kind ?kind FILTER(?kind = 'absent_kind') }}"
            ),
            format!(
                "SELECT (COUNT(?element) AS ?count) {{ ?element a :SyntaxElement; :of <{ROOT}>; :index ?index }}"
            ),
            format!(
                "SELECT ?index ?parent {{ ?element a :SyntaxElement; :of <{ROOT}>; :index ?index OPTIONAL {{ ?element :parent ?parent_element . ?parent_element :index ?parent }} }}"
            ),
        ] {
            let failure = server
                .graph_query(QueryParams {
                    query: text.clone(),
                    ..Default::default()
                })
                .await
                .err()
                .ok_or("failed remote selection must return one error")?;
            assert!(
                format!("{failure:?}").contains("read_unavailable"),
                "{text}: {failure:?}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn graph_query_reads_remote_syntax_element_pages_at_the_selected_release() -> TestResult {
        use axum::response::IntoResponse as _;
        const UNIT: &str = "rift://source?namespace=cargo&registry=crates.io&package=demo&revision=1.0.0&path=src/lib.rs";
        let pages = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = Arc::clone(&pages);
        let partial = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let selection = Arc::clone(&partial);
        let app = graph_edge_routes(Arc::new(tokio::sync::Mutex::new(Vec::new())))
        .route("/rift/v1/symbols", axum::routing::post(move |bytes: axum::body::Bytes| {
            async move {
            let request: Value = serde_json::from_slice(&bytes).expect("exact symbol request");
            if selection.load(std::sync::atomic::Ordering::Relaxed) {
                return (axum::http::StatusCode::SERVICE_UNAVAILABLE, [("content-type", "application/problem+json")], json!({"type":"about:blank","title":"Service unavailable","detail":"read failed","status":503,"code":"rift.server.read_unavailable"}).to_string()).into_response();
            }
            json_response(&remote_syntax_symbols(&request)).into_response()
        }}))
        .route("/rift/v1/sources", axum::routing::post(move |bytes: axum::body::Bytes| {
            let observed = Arc::clone(&observed);
            async move {
                let request: Value = serde_json::from_slice(&bytes).expect("exact syntax element request");
                let file = "rift://source?namespace=cargo&registry=crates.io&package=demo&revision=1.0.0&path=src/lib.rs";
                assert!(
                    request["uri"] == format!("{file}#0-25"),
                    "the selected contributions share one source read: {request}"
                );
                assert_eq!(request["include"], json!(["syntax"]));
                observed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                json_response(&remote_source_page(&request))
            }
        }));
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let endpoint = listener.local_addr()?;
        let service = tokio::spawn(async move { axum::serve(listener, app).await });
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(
            directory.path(),
            &format!(
                "[global]\nenabled = true\nendpoint = 'http://{endpoint}/rift'\nattempts = 1\n\n\
                 [[dependencies.packages]]\nmanager = 'cargo'\nregistry = 'crates.io'\nname = 'demo'\nversion = '1.0.0'\n"
            ),
        )?;
        let root = directory.path().canonicalize()?;
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        let result = server
            .graph_query(QueryParams {
            context: SymbolNamespace::registry_package("cargo", "crates.io", "demo")?,
                query: format!(
                    "SELECT ?i ?text ?start ?revision {{
                        ?element :of <{ROOT}> ; :contribution ?contribution ; :index ?i ; :source ?text .
                        ?contribution :revision ?revision ; :start ?start ; :unit <{UNIT}> .
                    }} ORDER BY ?i ?start"
                ),
                language: QueryLanguage::Sparql,
                ..Default::default()
            })
            .await
            .map_err(|failure| format!("{failure:?}"))?
            .0
            .result;
        let QueryReadResult::Results(result) = result else {
            return Err(format!("expected exact syntax element rows, received {result:?}").into());
        };
        let QueryAnswer::Bindings { bindings, .. } = result.answer else {
            return Err("expected exact syntax element bindings".into());
        };
        assert_eq!(pages.load(std::sync::atomic::Ordering::Relaxed), 1);
        let sources = bindings
            .iter()
            .map(|row| match &row["text"] {
                rift_protocol::query::RdfTerm::Literal { value, .. } => value.as_str(),
                _ => "",
            })
            .collect::<Vec<_>>();
        assert_eq!(sources, ["fn root() {}", "fn root() {}", "root", "root"]);
        let starts = bindings
            .iter()
            .map(|row| match &row["start"] {
                rift_protocol::query::RdfTerm::Literal { value, .. } => value.as_str(),
                _ => "",
            })
            .collect::<Vec<_>>();
        assert_eq!(starts, ["0", "13", "0", "13"]);
        assert!(bindings.iter().all(|row| {
            matches!(&row["revision"], rift_protocol::query::RdfTerm::Iri { value } if value == "pkg:cargo/demo@1.0.0")
        }));
        partial.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_unavailable_syntax(&server).await?;
        service.abort();
        Ok(())
    }

    #[tokio::test]
    async fn graph_query_selects_the_local_graph_and_its_complete_symbol_inventory() -> TestResult {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "")?;
        std::fs::write(
            directory.path().join("Cargo.toml"),
            "[package]\nname='graph_fixture'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
        )?;
        std::fs::write(
            directory.path().join("lib.rs"),
            "pub fn alpha() {}\npub fn beta() {}\n",
        )?;
        let root = directory.path().canonicalize()?;
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        let params = QueryParams {
            context: rift_protocol::identity::SymbolNamespace::Local,
            query: "SELECT (COUNT(?symbol) AS ?n) FROM NAMED <urn:rift:graph:local> { GRAPH <urn:rift:graph:local> { ?symbol a :Symbol ; :name ?name FILTER(?name IN ('alpha', 'beta')) } }".to_owned(),
            language: QueryLanguage::Sparql,
        ..Default::default()
        };
        let result = server
            .graph_query(params)
            .await
            .map_err(|failure| format!("{failure:?}"))?
            .0
            .result;
        assert!(
            matches!(result, QueryReadResult::Results(ref result)
            if matches!(&result.answer, QueryAnswer::Bindings { bindings, .. }
                if matches!(&bindings[0]["n"], rift_protocol::query::RdfTerm::Literal { value, .. } if value == "2"))),
            "{result:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_walk_in_a_query_with_from_is_refused_by_that_combination() -> TestResult {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "")?;
        std::fs::write(
            directory.path().join("Cargo.toml"),
            "[package]\nname='graph_fixture'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
        )?;
        std::fs::write(
            directory.path().join("lib.rs"),
            "pub fn alpha() { beta(); }\npub fn beta() {}\n",
        )?;
        let root = directory.path().canonicalize()?;
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        let caller = static_endpoint(&server, "alpha").await?;
        let Err(failure) = server
            .graph_query(QueryParams {
                query: format!(
                    "SELECT ?target ?source FROM <urn:rift:graph:local> {{ \
                     <{caller}> :calls ?target . \
                     ?element :of ?target; :index 0; :source ?source }}"
                ),
                ..Default::default()
            })
            .await
        else {
            return Err("a walk beside FROM is not served".into());
        };
        assert_eq!(
            wire_code(&failure),
            Some(rift_protocol::error::ErrorCode::CapabilityUnavailable)
        );
        assert!(
            format!("{failure:?}").contains("selects its graph with FROM"),
            "{failure:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_describe_from_the_local_graph_reads_the_project_under_a_package() -> TestResult {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "")?;
        std::fs::write(
            directory.path().join("Cargo.toml"),
            "[package]\nname='graph_fixture'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
        )?;
        std::fs::write(directory.path().join("lib.rs"), "pub fn alpha() {}\n")?;
        let root = directory.path().canonicalize()?;
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        let alpha = static_endpoint(&server, "alpha").await?;
        let result = server
            .graph_query(QueryParams {
                context: SymbolNamespace::registry_package("cargo", "crates.io", "demo")?,
                query: format!("DESCRIBE <{alpha}> FROM <urn:rift:graph:local>"),
                ..Default::default()
            })
            .await
            .map_err(|failure| format!("{failure:?}"))?
            .0
            .result;
        assert!(
            matches!(&result, QueryReadResult::Results(result)
            if matches!(&result.answer, QueryAnswer::Graph { triples }
                if triples.iter().any(|triple| matches!(&triple.object,
                    rift_protocol::query::RdfTerm::Literal { value, .. } if value == "alpha")))),
            "{result:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn graph_projects_only_manifest_package_links_and_keeps_symbols_local() -> TestResult {
        use rift_protocol::identity::SymbolAddress;
        use rift_protocol::query::RdfTerm;

        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(
            directory.path(),
            "[[dependencies.packages]]
manager='pypi'
registry='pypi.org'
name='graph-fixture'
version='1.0.0'
",
        )?;
        std::fs::write(
            directory.path().join("Cargo.toml"),
            "[package]
name='graph-fixture'
version='1.0.0'
[lib]
path='lib.rs'
",
        )?;
        std::fs::write(
            directory.path().join("lib.rs"),
            "pub fn alpha() {}
pub fn beta() {}
",
        )?;
        let root = directory.path().canonicalize()?;
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        let query = "SELECT ?value FROM NAMED <urn:rift:graph:local> {
            GRAPH <urn:rift:graph:local> {
                <rift://namespace/local> a :Namespace; :packageNamespace ?value .
                ?value a :Namespace .
            }
        }";
        for (query, expected) in [
            (query, Some("rift://namespace/cargo/graph-fixture")),
            (
                "SELECT ?value { <rift://namespace/local> :packageNamespace ?value . }",
                Some("rift://namespace/cargo/graph-fixture"),
            ),
            ("SELECT ?value { ?value a :Symbol; :name 'alpha' . }", None),
        ] {
            let response = server
                .graph_query(QueryParams {
                    context: rift_protocol::identity::SymbolNamespace::Local,
                    query: query.to_owned(),
                    language: QueryLanguage::Sparql,
                    ..Default::default()
                })
                .await
                .map_err(|failure| format!("{failure:?}"))?
                .0
                .result;
            let QueryReadResult::Results(result) = response else {
                return Err(format!("expected query results, got {response:?}").into());
            };
            let QueryAnswer::Bindings { bindings, .. } = &result.answer else {
                return Err(format!("expected bindings, got {:?}", result.answer).into());
            };
            let [binding] = bindings.as_slice() else {
                return Err(format!("expected one binding, got {bindings:?}").into());
            };
            let RdfTerm::Iri { value } = &binding["value"] else {
                return Err(format!("expected an IRI, got {binding:?}").into());
            };
            if let Some(expected) = expected {
                assert_eq!(value, expected);
            } else {
                assert!(SymbolAddress::parse(value)?.as_str() == value, "{value}");
            }
        }
        let unsupported = server
            .graph_query(QueryParams {
            context: rift_protocol::identity::SymbolNamespace::Local,
                query: "SELECT ?value { <rift://namespace/local> :packageNamespace ?value .                          ?value :unservedNamespaceField ?unknown . }".to_owned(),
                language: QueryLanguage::Sparql,
                ..Default::default()
            })
            .await
            .map(|answer| answer.0.result);
        let Err(refused) = unsupported else {
            return Err(format!("expected a refusal, got {unsupported:?}").into());
        };
        let refused = format!("{refused:?}");
        assert!(
            refused.contains("the unknown property `:unservedNamespaceField`"),
            "{refused}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn graph_query_projects_regex_occurrences_from_the_original_producer() -> TestResult {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "")?;
        std::fs::write(
            directory.path().join("lib.rs"),
            "fn a() { /* signal signal */ }\n",
        )?;
        let root = directory.path().canonicalize()?;
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        let params = QueryParams {
            context: rift_protocol::identity::SymbolNamespace::Local,
            query: "SELECT ?start ?path { SERVICE :search { ?hit :pattern 'signal'; :target 'file'; :path ?path; :start ?start; :matched_by/:value 'content' } } ORDER BY ?start".to_owned(),
            language: QueryLanguage::Sparql,
        ..Default::default()
        };
        let result = server
            .graph_query(params)
            .await
            .map_err(|failure| format!("{failure:?}"))?
            .0
            .result;
        let QueryReadResult::Results(result) = result else {
            return Err(format!("expected producer regex results, received {result:?}").into());
        };
        let QueryAnswer::Bindings { bindings, .. } = result.answer else {
            return Err("expected regex bindings".into());
        };
        assert_eq!(bindings.len(), 2, "{bindings:?}");
        let positions = bindings
            .iter()
            .filter_map(|binding| match binding.get("start") {
                Some(rift_protocol::query::RdfTerm::Literal { value, .. }) => Some(value.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(positions, ["12", "19"]);
        Ok(())
    }

    /// A server over one text file of `lines` lines, each one match of [`ROW_PATTERN`].
    async fn server_over_rows(lines: usize) -> TestResult<(tempfile::TempDir, RiftMcp)> {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "")?;
        std::fs::write(directory.path().join("rows.txt"), "x;\n".repeat(lines))?;
        let root = directory.path().canonicalize()?;
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        Ok((directory, server))
    }

    /// Matches each line of [`server_over_rows`] once.
    const ROW_PATTERN: &str = "x;";

    /// How many matches of [`ROW_PATTERN`] a query over `scope` finds.
    async fn rows_found(server: &RiftMcp, scope: &str) -> TestResult<u64> {
        let params = QueryParams {
            context: rift_protocol::identity::SymbolNamespace::Local,
            query: format!(
                "SELECT ?start {{ SERVICE :search {{ ?hit :pattern '{ROW_PATTERN}'; \
                 :scope '{scope}'; :target 'file'; :start ?start }} }}"
            ),
            max_results: 1,
            ..Default::default()
        };
        let result = server
            .graph_query(params)
            .await
            .map_err(|failure| format!("{failure:?}"))?
            .0
            .result;
        let QueryReadResult::Results(result) = result else {
            return Err(format!("expected rows, received {result:?}").into());
        };
        Ok(result.pagination.ok_or("bindings are paged")?.total)
    }

    /// A query finds every match of a pattern with more matches than the largest page holds,
    /// before and after an edit, and in a scope that reaches packages as well.
    #[tokio::test]
    async fn a_query_finds_the_matches_past_the_largest_page() -> TestResult {
        let lines = usize::try_from(PAGE_LIMIT_MAX)? + 1;
        let (directory, server) = server_over_rows(lines).await?;
        assert_eq!(rows_found(&server, "local").await?, PAGE_LIMIT_MAX + 1);

        std::fs::write(directory.path().join("rows.txt"), "x;\n".repeat(lines + 1))?;
        server.validation.observe_whole_workspace()?;
        for scope in ["local", "all"] {
            assert_eq!(
                rows_found(&server, scope).await?,
                PAGE_LIMIT_MAX + 2,
                "{scope}"
            );
        }
        Ok(())
    }

    /// Pages read one by one hold the matches of one tree: an edit between two of them
    /// starts the read again, and every row comes from the tree after it.
    #[tokio::test]
    async fn an_edit_between_two_pages_reads_them_all_from_the_new_tree() -> TestResult {
        let lines = usize::try_from(PAGE_LIMIT_MAX)? + 1;
        let (directory, server) = server_over_rows(lines).await?;
        let path = directory.path().join("rows.txt");
        let mut pages = Vec::new();
        let request = serde_json::from_value(json!({"pattern": ROW_PATTERN, "target": "file"}))?;

        let read = |request: rift_protocol::read::SearchParams| {
            pages.push(request.page);
            if pages.len() == 2 {
                std::fs::write(&path, format!("\n{}", "x;\n".repeat(lines)))
                    .expect("the fixture write must land");
                server
                    .validation
                    .observe_whole_workspace()
                    .expect("the edit is observed");
            }
            server.graph_search(request)
        };
        let collected = Box::pin(retrieval::collect_retrieval(request, 0, read_failure, read))
            .await
            .map_err(|failure| format!("{failure:?}"))?;

        let held = collected.map_err(|reason| format!("{reason:?}"))?.0;
        assert!(pages.starts_with(&[1, 2, 1]), "{pages:?}");
        let starts = held
            .results
            .iter()
            .filter_map(|hit| hit.range.as_ref().map(|range| range.start))
            .collect::<Vec<_>>();
        assert_eq!(
            starts,
            (0..=PAGE_LIMIT_MAX)
                .map(|index| 1 + index * 3)
                .collect::<Vec<_>>()
        );
        Ok(())
    }

    /// The regex occurrences of `signal` one statement answers, or the unavailability it
    /// answered with.
    async fn signal_occurrences(
        server: &RiftMcp,
        scope_input: &str,
    ) -> Result<Result<usize, SearchUnavailable>, Box<dyn std::error::Error + Send + Sync>> {
        let params = QueryParams {
            context: rift_protocol::identity::SymbolNamespace::Local,
            query: format!(
                "SELECT ?start {{ SERVICE :search {{ ?hit :pattern 'signal'; {scope_input} :target 'file'; :start ?start }} }}"
            ),
            language: QueryLanguage::Sparql,
            ..Default::default()
        };
        let result = server
            .graph_query(params)
            .await
            .map_err(|failure| format!("{failure:?}"))?
            .0
            .result;
        match result {
            QueryReadResult::Unavailable(unavailable) => Ok(Err(unavailable)),
            QueryReadResult::Results(result) => match result.answer {
                QueryAnswer::Bindings { bindings, .. } => Ok(Ok(bindings.len())),
                other => Err(format!("expected bindings, received {other:?}").into()),
            },
        }
    }

    /// `[search] default_scope = "global"` sends a service naming no `:scope` to package
    /// facts, which this workspace disables, while a service naming `local` still reads
    /// the project.
    #[tokio::test]
    async fn graph_query_reads_the_configured_default_scope_for_a_service_naming_none() -> TestResult
    {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(
            directory.path(),
            "[global]\nenabled = false\n\n[search]\ndefault_scope = \"global\"\n",
        )?;
        std::fs::write(
            directory.path().join("lib.rs"),
            "fn a() { /* signal signal */ }\n",
        )?;
        let root = directory.path().canonicalize()?;
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;

        let unnamed = signal_occurrences(&server, "").await?;
        let global = signal_occurrences(&server, ":scope 'global';").await?;
        let local = signal_occurrences(&server, ":scope 'local';").await?;

        assert_eq!(local, Ok(2), "a named local scope reads the project");
        assert_eq!(unnamed, global, "an unnamed scope reads the default");
        Ok(())
    }

    #[tokio::test]
    async fn graph_ask_answers_uncovered_edges_from_established_facts() -> TestResult {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "")?;
        std::fs::write(directory.path().join("lib.rs"), "fn alpha() {}\n")?;
        let root = directory.path().canonicalize()?;
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        for query in [
            "ASK { ?a :calls ?b }",
            "SELECT (COUNT(?usage) AS ?n) FROM <urn:rift:graph:local> { ?symbol :usages ?usage }",
        ] {
            let result = server
                .graph_query(QueryParams {
                    query: query.to_owned(),
                    language: QueryLanguage::Sparql,
                    ..Default::default()
                })
                .await
                .map_err(|failure| format!("{failure:?}"))?
                .0
                .result;
            assert!(
                matches!(result, QueryReadResult::Results(_)),
                "{query}: {result:?}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn graph_ask_accepts_static_call_witness_without_a_language_engine() -> TestResult {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "")?;
        std::fs::write(
            directory.path().join("main.mjs"),
            "import { start as run } from './helper.mjs';\n\
             export function caller() { run(); { const run = 0; run(); } }\n",
        )?;
        std::fs::write(
            directory.path().join("helper.mjs"),
            "export function start() {}\nexport function decoy() {}\n",
        )?;
        let root = directory.path().canonicalize()?;
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        let source_symbol = static_endpoint(&server, "caller").await?;
        let target_symbol = static_endpoint(&server, "start").await?;
        for query in [
            format!("ASK {{ <{source_symbol}> :calls <{target_symbol}> }}"),
            format!("ASK {{ <{source_symbol}> :calls ?callee . ?callee :name 'start' }}"),
            format!("ASK {{ ?caller :calls <{target_symbol}> . ?caller :name 'caller' }}"),
            format!("ASK {{ <{target_symbol}> :usages ?usage . ?usage :source 'run' }}"),
        ] {
            let result = server
                .graph_query(QueryParams {
                    context: rift_protocol::identity::SymbolNamespace::Local,
                    query: query.clone(),
                    language: QueryLanguage::Sparql,
                    ..Default::default()
                })
                .await
                .map_err(|failure| format!("{failure:?}"))?
                .0
                .result;
            assert!(
                matches!(&result, QueryReadResult::Results(result)
                    if matches!(&result.answer, QueryAnswer::Boolean { value: true })),
                "{query}: {result:?}"
            );
        }
        for (query, expected) in [
            (
                format!("ASK {{ <{source_symbol}> :calls ?callee . ?callee :name 'decoy' }}"),
                false,
            ),
            (
                format!(
                    "ASK {{ <{source_symbol}> :name 'caller' . FILTER NOT EXISTS {{ <{source_symbol}> :calls ?callee . ?callee :name 'decoy' }} }}"
                ),
                true,
            ),
        ] {
            let result = server
                .graph_query(QueryParams {
                    context: rift_protocol::identity::SymbolNamespace::Local,
                    query: query.clone(),
                    language: QueryLanguage::Sparql,
                    ..Default::default()
                })
                .await
                .map_err(|failure| format!("{failure:?}"))?
                .0
                .result;
            assert!(
                matches!(&result, QueryReadResult::Results(result)
                if matches!(&result.answer, QueryAnswer::Boolean { value } if *value == expected)),
                "{query}: {result:?}"
            );
        }
        Ok(())
    }

    /// Asserts that whole-inventory and seeded reads of one workspace answer static edges to
    /// `expected` dependency and standard-library symbols, and that the inventory names
    /// the edge kinds whose sites static analysis left without a target.
    async fn assert_external_edges(
        files: &[(&str, &str)],
        heritage: &str,
        expected: &[&str],
    ) -> TestResult {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "[global]\nenabled = false\n")?;
        for (path, text) in files {
            let path = directory.path().join(path);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(path, text)?;
        }
        let root = directory.path().canonicalize()?;
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        let caller = static_endpoint(&server, "encode").await?;
        let mut answers = String::new();
        for query in [
            "SELECT ?a ?b { ?a :calls ?b }".to_owned(),
            format!("SELECT ?a ?b {{ ?a {heritage} ?b }}"),
        ] {
            let output = server
                .graph_query(QueryParams {
                    context: rift_protocol::identity::SymbolNamespace::Local,
                    query: query.clone(),
                    language: QueryLanguage::Sparql,
                    max_results: 100,
                    ..Default::default()
                })
                .await
                .map_err(|failure| format!("{failure:?}"))?
                .0
                .result;
            assert!(
                matches!(&output, QueryReadResult::Results(_)),
                "{query}: {output:?}"
            );
            let rendered = format!("{output:?}");
            assert!(
                rendered.contains("EdgeCoverageMissing") && rendered.contains("Calls"),
                "{query}: {rendered}"
            );
            answers.push_str(&rendered);
        }
        for target in expected {
            assert!(answers.contains(target), "{target} not in {answers}");
        }
        let target = expected.first().ok_or("an expected target")?;
        let seeded = server
            .graph_query(QueryParams {
                context: rift_protocol::identity::SymbolNamespace::Local,
                query: format!("ASK {{ <{caller}> :calls <{target}> }}"),
                language: QueryLanguage::Sparql,
                ..Default::default()
            })
            .await
            .map_err(|failure| format!("{failure:?}"))?
            .0
            .result;
        assert!(
            matches!(&seeded, QueryReadResult::Results(result)
            if matches!(&result.answer, QueryAnswer::Boolean { value: true })),
            "{caller}: {seeded:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn graph_query_serves_rust_edges_to_dependency_and_standard_library_symbols() -> TestResult
    {
        let files = [
            (
                "Cargo.toml",
                "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nserde_json = \"1\"\n",
            ),
            (
                "src/lib.rs",
                "use std::fmt;\npub struct Task;\nimpl fmt::Display for Task {\n    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { Ok(()) }\n}\npub fn encode(task: &Task) -> String { task.label(); serde_json::to_string(&1).unwrap_or_default() }\n",
            ),
        ];
        Box::pin(assert_external_edges(
            &files,
            ":implements",
            &[
                "rift://symbol/rust/serde_json#to_string",
                "rift://symbol/rust/std/fmt#Display",
            ],
        ))
        .await
    }

    #[tokio::test]
    async fn graph_query_serves_python_edges_to_dependency_and_standard_library_symbols()
    -> TestResult {
        let files = [
            (
                "pyproject.toml",
                "[project]\nname = 'app'\nversion = '0.1.0'\ndependencies = ['greeting==1.0.0']\n[build-system]\nrequires=['setuptools==80.9.0']\nbuild-backend='setuptools.build_meta'\n[tool.setuptools]\npy-modules=['app']\n",
            ),
            (
                "app.py",
                "import os\nfrom greeting.core import greet, Base\n\nclass Child(Base):\n    pass\n\ndef encode(items):\n    greet()\n    items.sort()\n    return len(os.path.join('a', 'b'))\n",
            ),
        ];
        Box::pin(assert_external_edges(
            &files,
            ":extends",
            &[
                "rift://symbol/python/greeting/core#greet",
                "rift://symbol/python/builtins#len",
                "rift://symbol/python/os/path#join",
                "rift://symbol/python/greeting/core#Base",
            ],
        ))
        .await
    }

    #[tokio::test]
    async fn graph_query_serves_typescript_edges_to_dependency_and_standard_library_symbols()
    -> TestResult {
        let files = [
            (
                "package.json",
                "{\"name\":\"app\",\"version\":\"1.0.0\",\"dependencies\":{\"zod\":\"4.6.7\"}}",
            ),
            (
                "src/app.ts",
                "import { parse, ZodType } from \"zod\";\nexport class Shape implements ZodType {}\nexport function encode() { undeclared(); return parse(1); }\n",
            ),
        ];
        Box::pin(assert_external_edges(
            &files,
            ":implements",
            &[
                "rift://symbol/javascript/zod#parse",
                "rift://symbol/javascript/zod#ZodType",
            ],
        ))
        .await
    }

    #[tokio::test]
    async fn graph_walks_read_a_project_symbol_whose_address_a_package_has_too() -> TestResult {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "[global]\nenabled = false\n")?;
        for (path, text) in [
            (
                "package.json",
                "{\"name\":\"fixture\",\"version\":\"1.0.0\",\"dependencies\":{\"lib\":\"1.0.0\"}}",
            ),
            ("leaf.mjs", "export function leaf() {}\n"),
            (
                "lib.mjs",
                "import { leaf } from './leaf.mjs';\nexport function load() { leaf(); }\n",
            ),
            (
                "app.mjs",
                "import { load } from './lib.mjs';\nexport function run() { load(); }\n",
            ),
            (
                "other.mjs",
                "import { load } from 'lib';\nexport function far() { load(); }\n",
            ),
        ] {
            std::fs::write(directory.path().join(path), text)?;
        }
        let root = directory.path().canonicalize()?;
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        let [leaf, load, run, far] = ["leaf#leaf", "lib#load", "app#run", "other#far"]
            .map(|name| format!("rift://symbol/javascript/{name}"));
        for (pattern, expected) in [
            // One address names the project's function and the package's.
            (format!("?found :calls <{load}>"), vec![&run, &far]),
            (format!("?found :calls/:calls <{leaf}>"), vec![&run, &far]),
            (format!("<{run}> :calls/:calls ?found"), vec![&leaf]),
            (format!("<{far}> :calls/:calls ?found"), vec![&leaf]),
        ] {
            let result = server
                .graph_query(QueryParams {
                    context: rift_protocol::identity::SymbolNamespace::Local,
                    query: format!("SELECT DISTINCT ?found {{ {pattern} }}"),
                    language: QueryLanguage::Sparql,
                    ..Default::default()
                })
                .await
                .map_err(|failure| format!("{pattern}: {failure:?}"))?
                .0
                .result;
            let QueryReadResult::Results(result) = result else {
                return Err(format!("{pattern}: {result:?}").into());
            };
            let QueryAnswer::Bindings { bindings, .. } = result.answer else {
                return Err(format!("{pattern}: expected bindings").into());
            };
            let found = bindings
                .iter()
                .filter_map(|row| match row.get("found") {
                    Some(rift_protocol::query::RdfTerm::Iri { value }) => Some(value),
                    _ => None,
                })
                .collect::<std::collections::BTreeSet<_>>();
            assert_eq!(found, expected.into_iter().collect(), "{pattern}");
        }
        Ok(())
    }

    pub(super) async fn static_endpoint(
        server: &RiftMcp,
        name: &str,
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        let name_literal = oxrdf::Literal::from(name);
        let result = server
            .graph_query(QueryParams {
                context: rift_protocol::identity::SymbolNamespace::Local,
                query: format!("SELECT ?symbol {{ ?symbol a :Symbol; :name {name_literal} }}"),
                language: QueryLanguage::Sparql,
                ..Default::default()
            })
            .await
            .map_err(|failure| format!("{failure:?}"))?
            .0
            .result;
        let QueryReadResult::Results(result) = result else {
            return Err(format!("expected a captured symbol for {name}, found {result:?}").into());
        };
        let QueryAnswer::Bindings { bindings, .. } = result.answer else {
            return Err(format!("expected captured symbol bindings for {name}").into());
        };
        match bindings.as_slice() {
            [row] => match row.get("symbol") {
                Some(rift_protocol::query::RdfTerm::Iri { value }) => Ok(value.clone()),
                other => Err(format!("expected an IRI for {name}, found {other:?}").into()),
            },
            _ => Err(format!("expected one symbol for {name}, found {bindings:?}").into()),
        }
    }
}
