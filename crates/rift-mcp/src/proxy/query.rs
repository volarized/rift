//! Routes graph queries and combines the existing project retrieval producers.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use rift_error::{RiftError, errors};
use rift_protocol::context::{PublicationAgreement, ReadContext};
use rift_protocol::identity::context_owner;
use rift_protocol::query::{QueryAnswer, QueryParams, QueryReadResult, QueryServiceContext};
use rift_protocol::read::{
    ReadWarning, SearchParams, SearchParamsTarget, SearchResult, SearchScope,
};
use rift_protocol::revision::Revision;
use rift_protocol::search_read::{SearchReadResult, SearchUnavailable};
use rift_protocol::symbol_read::{CapturedView, CapturedViewId, SymbolUnavailableReason};
use rift_search::sparql::{
    GraphDataset, GraphLimits, GraphQuery, QueryCancellation, RetrievalSelection,
};
use rift_server::RetainedViewLimits;
use rmcp::handler::server::tool::IntoCallToolResult as _;
use rmcp::model::{CallToolRequestParams, CallToolResponse};

use super::{RiftProxy, identity};
use crate::output::{QueryDisplay, QueryOutput};
use crate::server::candidates::{QueryPageOptions, collect_retrieval, query_page, unkept_page};
use crate::validation::ConfigurationState;

const QUERY_WORKERS: usize = 2;
const VIEW_PREFIX: &str = "proxy.";
/// Most sets of producer revisions whose combined revision the proxy remembers.
const PRODUCER_SETS_MAX: usize = 64;

type CollectedProducers = (
    Vec<SearchResult>,
    Vec<QueryServiceContext>,
    BTreeMap<String, u64>,
    ProducerSettings,
);

/// Settings are local to the proxy. Keep one copy per selected folder,
/// including worktrees and profiles, even if several services read it.
type ProducerSettings =
    BTreeMap<Arc<Path>, Box<rift_protocol::configuration::WorkspaceConfiguration>>;

type Response = Result<CallToolResponse, rmcp::ErrorData>;

#[derive(Debug)]
pub(super) struct QueryRoutes {
    blocking: Arc<tokio::sync::Semaphore>,
    /// Evaluated combined answers in least-recent-use order, oldest first.
    retained: Mutex<Vec<RetainedAnswer>>,
    revision: Mutex<Option<CombinedRevision>>,
}

/// The producer identities read last, oldest first, each with its aggregate counter.
#[derive(Debug)]
struct CombinedRevision {
    origin: String,
    serial: u64,
    producers: Vec<(u64, BTreeSet<Revision>)>,
}

tokio::task_local! {
    static HISTORY_PUBLICATIONS: std::cell::RefCell<BTreeMap<String, u64>>;
    static STAGED_INDEX_STATES: std::cell::RefCell<BTreeMap<std::path::PathBuf, Option<rift_protocol::file_identity::FileStat>>>;
    static STAGED_CAPTURES: std::cell::RefCell<BTreeMap<std::path::PathBuf, rift_protocol::symbol_read::CapturedViewId>>;
}

/// One evaluated combined answer, keyed by its statement, selections, revision, and the
/// context it read.
#[derive(Debug)]
struct RetainedAnswer {
    key: Vec<u8>,
    view: CapturedView,
    expires: SystemTime,
    bytes: Arc<[u8]>,
}

impl Default for QueryRoutes {
    fn default() -> Self {
        Self {
            blocking: Arc::new(tokio::sync::Semaphore::new(QUERY_WORKERS)),
            retained: Mutex::new(Vec::new()),
            revision: Mutex::new(None),
        }
    }
}

impl QueryRoutes {
    /// The unexpired answer `key` names, made the most recently used.
    fn retained(&self, key: &[u8], now: SystemTime) -> Option<(CapturedView, Arc<[u8]>)> {
        let mut rows = self
            .retained
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        rows.retain(|row| row.expires > now);
        let position = rows.iter().position(|row| row.key == key)?;
        let row = rows.remove(position);
        let found = (row.view.clone(), Arc::clone(&row.bytes));
        rows.push(row);
        Some(found)
    }

    /// Retains the answer `page` was cut from.
    ///
    /// # Errors
    /// Refuses an answer with later pages that is larger than the byte bound: those pages
    /// would have nothing to read.
    fn keep(
        &self,
        page: &QueryReadResult,
        answer: RetainedAnswer,
        limits: RetainedViewLimits,
    ) -> Result<(), RiftError> {
        let continued = matches!(page, QueryReadResult::Results(result)
            if result.pagination.as_ref().is_some_and(|pagination| pagination.pages > 1));
        if !self.retain(answer, limits, SystemTime::now()) && continued {
            return errors::server::read_invalid()
                .field("query")
                .violation(
                    "the answer is too large to page within server.limits.memory. Narrow the query",
                )
                .fail();
        }
        Ok(())
    }

    /// Retains one answer, releasing the least recently used ones past the count or byte
    /// bound. An answer larger than the byte bound alone is not retained, which answers
    /// `false`.
    fn retain(&self, answer: RetainedAnswer, limits: RetainedViewLimits, now: SystemTime) -> bool {
        let bytes_max = limits.bytes_max();
        let incoming = answer.bytes.len().saturating_add(answer.key.capacity());
        if incoming > bytes_max {
            return false;
        }
        let mut rows = self
            .retained
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        rows.retain(|row| row.expires > now && row.key != answer.key);
        // Each retained row holds at most `bytes_max` bytes, so the sum stays bounded.
        let mut retained: usize = rows
            .iter()
            .map(|row| row.bytes.len().saturating_add(row.key.capacity()))
            .sum();
        while !rows.is_empty()
            && (rows.len() >= limits.views_max()
                || retained
                    .checked_add(incoming)
                    .is_none_or(|size| size > bytes_max))
        {
            let released = rows.remove(0);
            retained -= released.bytes.len().saturating_add(released.key.capacity());
        }
        rows.push(answer);
        true
    }

    pub(super) async fn work<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> Result<T, RiftError> + Send + 'static,
    ) -> Result<T, RiftError> {
        let permit = Arc::clone(&self.blocking)
            .acquire_owned()
            .await
            .map_err(|_| query_failure("the query worker is closed"))?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            work()
        })
        .await
        .map_err(worker_failure)?
    }
}

#[derive(Debug)]
pub(super) enum ProducerFailure {
    Internal(RiftError),
    Forwarded(Box<Response>),
    RestartStaged,
    RestartHistory,
}

impl From<RiftError> for ProducerFailure {
    fn from(error: RiftError) -> Self {
        Self::Internal(error)
    }
}

impl RiftProxy {
    fn query_root(&self) -> Result<Arc<Path>, RiftError> {
        Ok(self
            .own_route()?
            .and_then(|route| route.root().map(Arc::from))
            .unwrap_or_else(|| Arc::clone(&self.root)))
    }

    /// The checkout sets the view count. All worktrees share the server's memory limit.
    pub(super) async fn retention_limits(&self) -> Result<RetainedViewLimits, RiftError> {
        let root = self.query_root()?;
        let memory = self.server.limits.memory.bytes();
        self.query_routes
            .work(move || {
                let accepted = ConfigurationState::accept(&root);
                Ok(RetainedViewLimits::for_server(
                    &accepted.search_configuration().query,
                    memory,
                ))
            })
            .await
    }

    /// Uses the primary backend for ordinary queries. Explicit registered owners route
    /// to their project. The proxy evaluates retrieval spanning accepted projects.
    pub(super) async fn query_forward(
        &self,
        request: &CallToolRequestParams,
    ) -> Result<Response, RiftError> {
        let parameters: rift_protocol::query::QueryToolParams =
            match serde_json::from_value(request.arguments.clone().unwrap_or_default().into()) {
                Ok(parameters) => parameters,
                Err(_) => return self.forward_read(request.clone()).await,
            };
        rift_server::accept_page(parameters.page)?;
        rift_server::accepted_max_results(
            parameters.max_results,
            rift_protocol::query::QUERY_MAX_RESULTS,
        )?;
        parameters.request(None)?;
        let default_context = parameters.context.clone();
        let default_lacks_worktree = request
            .arguments
            .as_ref()
            .and_then(|arguments| arguments.get("context"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(ReadContext::search_lacks_worktree);
        let limits = GraphLimits::default();
        let deadline = tokio::time::Instant::now() + super::forward_budget(&self.server, "search");
        let root = self.query_root()?;
        let parsed = tokio::time::timeout_at(
            deadline,
            self.query_routes.work(move || {
                parsed_query(&root, &parameters.query, &limits).map(|query| {
                    query
                        .with_default_lacking_worktree(default_lacks_worktree)
                        .with_default_context(default_context.as_ref())
                })
            }),
        )
        .await
        .map_err(|_| query_failure("query parsing exceeded its request deadline"))?;
        let Ok(query) = parsed else {
            return self.forward_read(request.clone()).await;
        };
        // Under a package, a query can read the project as well. The backend would take the
        // files of the main worktree for it.
        if default_lacks_worktree
            && !query.reads_release_alone()
            && let Some(context) = &parameters.context
        {
            super::one_checkout(self.context_start(context).await?).await?;
        }
        let mut response = self.query_plan(request, query, limits).await?;
        if let Ok(CallToolResponse::Complete(result)) = &mut response {
            QueryOutput::take_display(&mut result.meta);
        }
        Ok(response)
    }

    async fn query_plan(
        &self,
        request: &CallToolRequestParams,
        query: GraphQuery,
        limits: GraphLimits,
    ) -> Result<Response, RiftError> {
        let parameters: rift_protocol::query::QueryToolParams =
            serde_json::from_value(request.arguments.clone().unwrap_or_default().into())
                .map_err(|error| query_failure(&error.to_string()))?;
        for service in query.retrieval_requests() {
            accept_service_scope(service)?;
        }
        self.accept_service_worktrees(&query).await?;
        // The project or profile the context names owns the read, also beside a package,
        // whose release that backend reads.
        let route = super::candidates::candidate_route(parameters.context.as_ref())?;
        if let Some(backend) = identity::backend_key(&route)
            && !self
                .services_read_elsewhere(&query, parameters.context.as_ref())
                .await?
        {
            let mut dispatched = request.clone();
            dispatched.arguments.get_or_insert_default().insert(
                "context".into(),
                parameters
                    .context
                    .map_or(serde_json::Value::Null, |context| {
                        let lacks = request
                            .arguments
                            .as_ref()
                            .and_then(|arguments| arguments.get("context"))
                            .and_then(serde_json::Value::as_str)
                            .is_some_and(ReadContext::search_lacks_worktree);
                        serde_json::Value::String(super::package::written_context(
                            &context.without_owner(),
                            lacks,
                        ))
                    }),
            );
            return self.forward_query_to(&backend, dispatched).await;
        }
        // A named backend reaches this point only when a service reads elsewhere.
        let mut combined = identity::backend_key(&route).is_some();
        for service in query.retrieval_requests() {
            let backends = self.candidate_backends(&service.request)?;
            combined |= service.context.as_ref().is_some_and(|context| {
                let local_flow = parameters.context.is_none()
                    && !query.reads_base()
                    && query.retrieval_requests().len() == 1
                    && service.flow_limit.is_some()
                    && context.revision().is_some()
                    && context.project().is_none()
                    && context.profile().is_none()
                    && context.package().is_none();
                !local_flow
                    && Some(context) != parameters.context.as_ref()
                    && !(context.package().is_some()
                        && (context.project(), context.profile())
                            == parameters.context.as_ref().map_or((None, None), |default| {
                                (default.project(), default.profile())
                            }))
            }) || backends.len() != 1
                || backends[0].0 != "local";
        }
        if !combined {
            return self.forward_read(request.clone()).await;
        }
        let refused = if query
            .retrieval_requests()
            .iter()
            .any(|service| service.flow_limit.is_some())
        {
            Some("SERVICE :flows over several projects or contexts")
        } else if query.reads_base() {
            Some("graph patterns outside SERVICE :search over several projects or contexts")
        } else {
            None
        };
        if let Some(capability) = refused {
            return errors::server::read_unsupported()
                .capability(capability)
                .fail();
        }
        crate::context::QueryRevisions::scope(Box::pin(
            self.evaluate_retrieval(request, query, limits),
        ))
        .await
    }

    /// Accepts the services of `query` whose context needs a worktree and names none when the
    /// repository they read has one checkout. That is the repository of the project the
    /// service names, or else of the one the search argument names. A service under a package
    /// needs none when it reads packages alone.
    ///
    /// Every route takes this check first: a backend resolves the context of a service itself,
    /// and one without a worktree reads the main worktree there.
    ///
    /// # Errors
    /// Returns `context_required` with one row per worktree for a repository with several
    /// checkouts, and `context_project_unknown` for a project no registration names.
    async fn accept_service_worktrees(&self, query: &GraphQuery) -> Result<(), RiftError> {
        for service in query.retrieval_requests() {
            let Some(own) = service
                .context
                .as_ref()
                .filter(|_| service.context_lacks_worktree)
            else {
                continue;
            };
            if own.package().is_some() && reads_packages_alone(service, own) {
                continue;
            }
            super::one_checkout(self.context_start(own).await?).await?;
        }
        Ok(())
    }

    /// Whether a service of `query` reads another project, profile or checkout than `context`,
    /// the search argument. One call reads one checkout in the backend of a project or
    /// profile, so the proxy reads the services of such a query one by one. A commit is the
    /// same in every checkout of a repository. A package is not: a search under it reads the
    /// live files of the worktree beside it.
    ///
    /// # Errors
    /// Returns the refusal of [`crate::context::resolve_context`] for either context.
    async fn services_read_elsewhere(
        &self,
        query: &GraphQuery,
        context: Option<&ReadContext>,
    ) -> Result<bool, RiftError> {
        let Some(context) = context else {
            return Ok(false);
        };
        for service in query.retrieval_requests() {
            let Some(own) = &service.context else {
                continue;
            };
            if (own.project(), own.profile()) != (context.project(), context.profile()) {
                return Ok(true);
            }
            // One that needs a worktree and names none is accepted only where every checkout
            // answers it alike.
            let same_everywhere = own.revision().is_some() || service.context_lacks_worktree;
            if same_everywhere || own.worktree() == context.worktree() {
                continue;
            }
            // One checkout has two spellings, its Git name and its folder.
            let start = self.context_start(context).await?;
            let called = context.clone().without_project();
            let called = super::context_route(&start, called).await?;
            let served = super::context_route(&start, own.clone().without_project()).await?;
            if served != called {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn forward_query_to(
        &self,
        backend: &str,
        request: CallToolRequestParams,
    ) -> Result<Response, RiftError> {
        let owner = self
            .backends
            .get(backend)
            .ok_or_else(|| self.registrations.refusal(backend, "search", "scope"))?;
        let max_results = request
            .arguments
            .as_ref()
            .and_then(|arguments| arguments.get("max_results"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(rift_protocol::read::MAX_RESULTS_DEFAULT);
        let response = owner.forward_read(request).await?;
        let Ok(CallToolResponse::Complete(result)) = &response else {
            return Ok(response);
        };
        if result.is_error == Some(true) {
            return Ok(response);
        }
        let mut answer =
            decode::<rift_protocol::query::QueryToolResult>(result)?.into_result(max_results);
        if let QueryReadResult::Results(result) = &mut answer {
            super::candidates::restore_owner(&mut result.context, backend);
            for selected in &mut result.contexts {
                let mut context = Some(selected.context.clone());
                super::candidates::restore_owner(&mut context, backend);
                if let Some(context) = context {
                    selected.context = context;
                }
            }
        }
        let mut meta = result.meta.clone();
        let display = QueryOutput::take_display(&mut meta);
        let mut qualified = render(QueryOutput::new(answer, display));
        if let Ok(CallToolResponse::Complete(qualified)) = &mut qualified {
            qualified.meta = meta;
        }
        Ok(qualified)
    }

    async fn evaluate_retrieval(
        &self,
        request: &CallToolRequestParams,
        query: GraphQuery,
        limits: GraphLimits,
    ) -> Result<Response, RiftError> {
        let params = serde_json::from_value::<rift_protocol::query::QueryToolParams>(
            request.arguments.clone().unwrap_or_default().into(),
        )
        .map_err(|error| query_failure(&error.to_string()))?
        .request(None)?;
        rift_server::accept_page(params.page)?;
        rift_server::accepted_max_results(
            params.max_results,
            rift_protocol::query::QUERY_MAX_RESULTS,
        )?;
        let context = self.combined_context(request).await?;
        let collected = match self.collect_producers(&query).await? {
            Ok(selected) => selected,
            Err(response) => return Ok(*response),
        };
        let budget = std::time::Duration::from_millis(self.server.timeouts.search.milliseconds());
        crate::server::ToolTime::new("search", budget)
            .after_producers(|deadline| {
                let limits = limits.with_evaluation_deadline(deadline, budget);
                self.combined_answer(query, limits, params, context, collected)
            })
            .await?
    }

    async fn combined_answer(
        &self,
        query: GraphQuery,
        limits: GraphLimits,
        params: QueryParams,
        context: rift_protocol::context::AnswerContext,
        (selected, contexts, history, settings): CollectedProducers,
    ) -> Result<Response, RiftError> {
        let revision = self
            .query_routes
            .combined_revision(selected.iter().map(|result| result.revision.as_ref()))?;
        served_revision(params.revision.as_ref(), revision.as_ref())?;
        let key = answer_key(&query, params.language, &context, &selected)?;
        let mut key = self
            .query_routes
            .work(move || {
                let mut key = key;
                for (root, accepted) in settings {
                    if *accepted != rift_server::load_configuration(&root)? {
                        return Err(query_failure("project settings changed during the search"));
                    }
                    serde_json::to_writer(
                        &mut key,
                        &(root.as_os_str().as_encoded_bytes(), accepted),
                    )
                    .map_err(encoding_failure)?;
                }
                Ok(key)
            })
            .await?;
        key.extend(serde_json::to_vec(&(&contexts, history)).map_err(encoding_failure)?);
        if let Some(response) = self
            .retained_page(&key, &params, &context, revision.as_ref())
            .await?
        {
            return Ok(response);
        }
        let cancellation = QueryCancellation::new();
        let _guard = CancelQuery(cancellation.clone());
        let root = self.query_root()?;
        let memory = self.server.limits.memory.bytes();
        let saved_contexts = contexts;
        let (mut answer, retained, retention) = self
            .query_routes
            .work(move || {
                let accepted = ConfigurationState::accept(&root);
                let configuration = accepted.search_configuration().query;
                let limits = limits.with_resolutions_max(configuration.resolutions);
                let (dataset, warnings) =
                    retrieval_dataset(&query, &selected, limits, &cancellation)?;
                let mut answer: QueryAnswer = match dataset.evaluate(&query, &cancellation)? {
                    Ok(answer) => answer.into(),
                    Err(reason) => {
                        let limits = RetainedViewLimits::for_server(&configuration, memory);
                        return Ok((unavailable(reason).into(), None, limits));
                    }
                };
                dataset.annotate_providers(&mut answer)?;
                let retention = RetainedViewLimits::for_server(&configuration, memory);
                let options = QueryPageOptions {
                    window_total: None,
                    include: params.include,
                    configuration: &configuration,
                    page: params.page,
                    max_results: params.max_results,
                    warnings,
                    display: QueryDisplay::for_answer(&answer).with_contexts(saved_contexts),
                };
                if params.page > 1 {
                    return Ok((unkept_page(&answer, options)?, None, retention));
                }
                let view = proxy_view(selected.iter().filter_map(|result| result.view.as_ref()))?;
                if cancellation.is_cancelled() {
                    return errors::search::query_cancelled().fail();
                }
                let bytes = serde_json::to_vec(&(&answer, &options.warnings, &options.display))
                    .map_err(encoding_failure)?;
                let retained = RetainedAnswer {
                    key,
                    expires: super::captured_expiry(&view)?,
                    view: view.clone(),
                    bytes: bytes.into(),
                };
                let page = query_page(Some(&view), &answer, options)?;
                Ok((page, Some(retained), retention))
            })
            .await?;
        if let Some(retained) = retained {
            self.query_routes
                .keep(&answer.result, retained, retention)?;
        }
        if let QueryReadResult::Results(result) = &mut answer.result {
            result.revision = revision;
            result.context = Some(context);
        }
        Ok(render(answer))
    }

    /// The context a combined query names: the worktree its `context` string names, which
    /// the call is routed to, or with none the live files of the only checkout.
    ///
    /// # Errors
    /// Returns the refusal of [`crate::context::resolve_context`].
    async fn combined_context(
        &self,
        request: &CallToolRequestParams,
    ) -> Result<rift_protocol::context::AnswerContext, RiftError> {
        let context = match request
            .arguments
            .as_ref()
            .and_then(|arguments| arguments.get("context"))
        {
            Some(serde_json::Value::String(value)) => {
                rift_protocol::context::ReadContext::parse(value)?
            }
            _ => rift_protocol::context::ReadContext::default(),
        };
        let root = self.context_start(&context).await?;
        let project = context.project().map(str::to_owned);
        let context = context.without_project();
        let revisions = crate::context::QueryRevisions::current();
        self.query_routes
            .work(move || revisions.resolve(&root, &context))
            .await
            .map(|resolved| {
                let mut answer = resolved.answer();
                answer.value = answer.value.with_project(project.as_deref());
                answer
            })
    }

    /// Reads every retrieval request of `query` from its producers, or the response that
    /// ends the query early.
    async fn collect_producers(
        &self,
        query: &GraphQuery,
    ) -> Result<Result<CollectedProducers, Box<Response>>, RiftError> {
        let mut changed = "the staged files";
        for _ in 0..crate::validation::INDEX_CAPTURE_ATTEMPTS_MAX {
            match STAGED_INDEX_STATES
                .scope(
                    std::cell::RefCell::default(),
                    STAGED_CAPTURES.scope(
                        std::cell::RefCell::default(),
                        HISTORY_PUBLICATIONS.scope(
                            std::cell::RefCell::default(),
                            self.collect_producers_in_capture(query),
                        ),
                    ),
                )
                .await
            {
                Ok(answer) => return Ok(answer),
                Err(ProducerFailure::RestartStaged) => changed = "the staged files",
                Err(ProducerFailure::RestartHistory) => changed = "the commit history",
                Err(ProducerFailure::Internal(error)) => return Err(error),
                Err(ProducerFailure::Forwarded(response)) => return Ok(Err(response)),
            }
        }
        Err(query_failure(&format!(
            "{changed} kept changing while the search was read"
        )))
    }

    async fn producer_settings(
        &self,
        request: &SearchParams,
        settings: &mut ProducerSettings,
    ) -> Result<(), RiftError> {
        // The call route here is the service's own worktree.
        for (_, backend) in self.candidate_backends(request)? {
            let root = backend.query_root()?;
            if let std::collections::btree_map::Entry::Vacant(entry) = settings.entry(root) {
                let folder = Arc::clone(entry.key());
                let accepted = self
                    .query_routes
                    .work(move || rift_server::load_configuration(&folder).map(Box::new))
                    .await?;
                entry.insert(accepted);
            }
        }
        Ok(())
    }

    async fn collect_producers_in_capture(
        &self,
        query: &GraphQuery,
    ) -> Result<Result<CollectedProducers, Box<Response>>, ProducerFailure> {
        let mut selected = Vec::new();
        let mut contexts = Vec::new();
        let root = self.query_root()?;
        let folder = Arc::clone(&root);
        let accepted = self
            .query_routes
            .work(move || rift_server::load_configuration(&folder).map(Box::new))
            .await?;
        let mut settings = BTreeMap::from([(root, accepted)]);
        let mut publication = PublicationAgreement::default();
        let staged = Revision::staged();
        for (index, service) in query.retrieval_requests().iter().enumerate() {
            let (mut request, reader, route) = self.routed_producer(service, &staged).await?;
            let producer = Box::pin(async {
                reader.producer_settings(&request, &mut settings).await?;
                if request.pattern.is_some() && request.scope == SearchScope::All {
                    reader.combined_pattern(service, &request).await
                } else {
                    service.restrict_files(&mut request);
                    let collection =
                        collect_retrieval(request.clone(), 0, ProducerFailure::from, |request| {
                            reader.query_producer(request)
                        });
                    let backends = reader.candidate_backends(&request)?;
                    if let [(_, backend)] = backends.as_slice() {
                        backend.producer_answer(collection).await?
                    } else {
                        // Each ranked candidate request uses the wait of its own project.
                        collection.await
                    }
                }
            });
            let producer = async {
                if let Some(context) = service
                    .context
                    .as_ref()
                    .filter(|context| context.package().is_some())
                {
                    super::package::PRODUCER_CONTEXT
                        .scope(
                            Some(super::package::written_context(
                                &context.clone().without_owner(),
                                service.context_lacks_worktree,
                            )),
                            producer,
                        )
                        .await
                } else {
                    producer.await
                }
            };
            let (producer, selected_context) = super::package::SELECTED_CONTEXT
                .scope(std::cell::RefCell::default(), async {
                    let result = match route {
                        Some(route) => super::CALL_ROUTE.scope(route, producer).await,
                        None => producer.await,
                    };
                    (
                        result,
                        super::package::SELECTED_CONTEXT.with(|context| context.borrow().clone()),
                    )
                })
                .await;
            if let Some(mut context) = selected_context {
                if let Some(owner) = &service.context {
                    context.value = context
                        .value
                        .with_project(owner.project())
                        .with_profile(owner.profile());
                }
                contexts.push(QueryServiceContext {
                    service: index as u64 + 1,
                    context,
                });
            }
            let (mut result, observed) = match producer {
                Ok(Ok(result)) => result,
                Ok(Err(reason)) => {
                    return Ok(Err(Box::new(render(QueryReadResult::Unavailable(reason)))));
                }
                Err(ProducerFailure::Forwarded(response)) => return Ok(Err(response)),
                Err(error) => return Err(error),
            };
            if let Err(reason) = publication.join(&observed) {
                return Ok(Err(Box::new(render(unavailable(reason.reason())))));
            }
            // The shared capture checks the Git index state across services. Snapshot
            // revisions belong to their individual reads.
            if request.revision.as_ref() == Some(&staged) {
                result.revision = None;
                result.text_revisions.clear();
            }
            selected.push(*result);
        }
        let history = HISTORY_PUBLICATIONS.with(std::cell::RefCell::take);
        Ok(Ok((selected, contexts, history, settings)))
    }

    async fn routed_producer<'a>(
        &'a self,
        service: &RetrievalSelection,
        staged: &Revision,
    ) -> Result<(SearchParams, &'a Self, Option<super::CallRoute>), ProducerFailure> {
        let mut request = service.request.clone();
        let mut reader = self;
        let route = if let Some(context) = &service.context {
            rift_protocol::identity::candidate_context(Some(context))?;
            let mut routed = producer_request("search_retrieval", &request)?;
            routed.arguments.get_or_insert_default().insert(
                "context".into(),
                serde_json::to_value(context).map_err(encoding_failure)?,
            );
            let route = self
                .call_route(&mut routed, &serde_json::Map::new())
                .await?;
            let context = self.combined_context(&routed).await?;
            // A release names no tree of the project, so a search under a package
            // context reads the served files.
            request.revision = if context.value.staged() {
                Some(staged.clone())
            } else {
                let commit = context.commit.as_deref();
                commit.map(Revision::commit).transpose()?
            };
            if let Some(backend) = service
                .context
                .as_ref()
                .and_then(|own| identity::backend_key(&context_owner(own)))
            {
                reader = self
                    .backends
                    .get(&backend)
                    .ok_or_else(|| self.registrations.refusal(&backend, "search", "scope"))?;
                let root = route.as_ref().and_then(|call| call.route.root());
                request.scope = reader.scope_in_project(service, root).await?;
            }
            route
        } else {
            None
        };
        Ok((request, reader, route))
    }

    /// The scope `service` reads in the project or profile this connection serves from `root`,
    /// as a query of that project alone reads it: packages when the service, or else the
    /// `[search] default_scope` of that project, selects them, and otherwise its own files.
    async fn scope_in_project(
        &self,
        service: &RetrievalSelection,
        root: Option<&Path>,
    ) -> Result<SearchScope, RiftError> {
        let scope = if service.names_scope() {
            service.request.scope.clone()
        } else {
            let root = root.map_or_else(|| Arc::clone(&self.root), Arc::from);
            self.query_routes
                .work(move || {
                    Ok(ConfigurationState::accept(&root)
                        .search_configuration()
                        .default_scope)
                })
                .await?
        };
        Ok(match scope {
            SearchScope::Global | SearchScope::All => scope,
            _ => SearchScope::Local,
        })
    }

    /// Pages the retained combined answer `key` names, at the revision its producers
    /// currently serve in `context`; `None` when no answer is retained.
    async fn retained_page(
        &self,
        key: &[u8],
        params: &QueryParams,
        context: &rift_protocol::context::AnswerContext,
        revision: Option<&Revision>,
    ) -> Result<Option<Response>, RiftError> {
        // Producers that name no revision may have moved, so a first page reads them again.
        if params.page == 1 && revision.is_none() {
            return Ok(None);
        }
        let Some((view, bytes)) = self.query_routes.retained(key, SystemTime::now()) else {
            return Ok(None);
        };
        let (include, page, max_results) =
            (params.include.clone(), params.page, params.max_results);
        let root = self.query_root()?;
        let mut answer = self
            .query_routes
            .work(move || {
                let configuration = ConfigurationState::accept(&root)
                    .search_configuration()
                    .query;
                let (answer, warnings, display): (QueryAnswer, Vec<ReadWarning>, QueryDisplay) =
                    serde_json::from_slice(&bytes).map_err(encoding_failure)?;
                query_page(
                    Some(&view),
                    &answer,
                    QueryPageOptions {
                        window_total: None,
                        include,
                        configuration: &configuration,
                        page,
                        max_results,
                        warnings,
                        display,
                    },
                )
            })
            .await?;
        if let QueryReadResult::Results(result) = &mut answer.result {
            result.revision = revision.cloned();
            result.context = Some(context.clone());
        }
        Ok(Some(render(answer)))
    }

    /// One project has one wait across its pages, starting when it is asked.
    pub(super) async fn producer_answer<T>(
        &self,
        answer: impl Future<Output = T>,
    ) -> Result<T, RiftError> {
        let budget = super::forward_budget(&self.server, "search");
        crate::blocking::answering_until(tokio::time::Instant::now() + budget, answer)
            .await
            .ok_or_else(|| errors::mcp::forward_unanswered().waited(budget).error())
    }

    async fn combined_pattern(
        &self,
        service: &RetrievalSelection,
        request: &SearchParams,
    ) -> Result<Result<(Box<SearchResult>, PublicationAgreement), SearchUnavailable>, ProducerFailure>
    {
        if request.view.is_some() {
            return Ok(Err(unavailable_read(SymbolUnavailableReason::ViewContext)));
        }
        let mut results = Vec::new();
        let mut matches = 0;
        let mut bounds = rift_server::PatternBounds::default();
        let mut publication = PublicationAgreement::default();
        let mut warnings = Vec::new();
        let mut views = Vec::new();
        let mut revisions = Vec::new();
        let mut text_revisions = Vec::new();
        for (name, backend) in self.candidate_backends(request)? {
            let mut dispatched = request.clone();
            dispatched.max_results = None;
            dispatched.page = 1;
            if name != "local" {
                dispatched.scope = SearchScope::Local;
                dispatched.packages.clear();
            }
            service.restrict_files(&mut dispatched);
            let read = backend.producer_answer(collect_retrieval(
                dispatched,
                matches,
                ProducerFailure::from,
                |page| backend.direct_producer(page),
            ));
            let collected = if name == "local" {
                read.await??
            } else {
                super::package::PRODUCER_CONTEXT.scope(None, read).await??
            };
            let (mut result, observed) = match collected {
                Ok(result) => result,
                Err(reason) => return Ok(Err(reason)),
            };
            if let Err(reason) = publication.join(&observed) {
                return Ok(Err(unavailable_read(reason.reason())));
            }
            matches += crate::global::file_matches(&result.results);
            for source in result.results.iter().filter_map(|hit| hit.source.as_ref()) {
                bounds.retain_source(source.len())?;
            }
            text_revisions.extend_from_slice(retrieval_revisions(&result));
            results.append(&mut result.results);
            for warning in result.warnings {
                if !warnings.contains(&warning) {
                    warnings.push(warning);
                }
            }
            views.extend(result.view);
            revisions.push(result.revision);
        }
        crate::global::order_search_hits(&mut results, request.order);
        let pagination = rift_protocol::read::Pagination::new(
            1,
            results.len().max(1) as u64,
            results.len() as u64,
        );
        Ok(Ok((
            Box::new(SearchResult {
                text_revisions,
                view: Some(proxy_view(views.iter())?),
                revision: self
                    .query_routes
                    .combined_revision(revisions.iter().map(Option::as_ref))?,
                results,
                pagination,
                warnings,
            }),
            publication,
        )))
    }

    async fn query_producer(
        &self,
        request: SearchParams,
    ) -> Result<(SearchReadResult, PublicationAgreement), ProducerFailure> {
        // Every project answers a search of scope `all`, so it goes to each of them as it does
        // without a package.
        let package = request.scope != SearchScope::All
            && super::package::PRODUCER_CONTEXT
                .try_with(Option::is_some)
                .unwrap_or(false);
        let ranking = !package
            && request.pattern.is_none()
            && request.change.is_none()
            && request.revision.is_none()
            && request.target != SearchParamsTarget::Commit;
        if ranking {
            if request.traversal.is_some() {
                return Err(query_failure("the ranked producer has no response").into());
            }
            return self.captured_search(&request).await;
        }
        let selected = self.candidate_backends(&request)?;
        let [(name, backend)] = selected.as_slice() else {
            return self.direct_producer(request).await;
        };
        let mut dispatched = request;
        if *name != "local" {
            dispatched.scope = SearchScope::Local;
        }
        backend.direct_producer(dispatched).await
    }

    async fn direct_producer(
        &self,
        request: SearchParams,
    ) -> Result<(SearchReadResult, PublicationAgreement), ProducerFailure> {
        let staged = request.revision.as_ref() == Some(&Revision::staged());
        let shared = staged && STAGED_CAPTURES.try_with(|_| ()).is_ok();
        for attempt in 0..crate::validation::INDEX_CAPTURE_ATTEMPTS_MAX {
            let answer = self.direct_producer_parts(request.clone()).await?;
            let moved = matches!(
                &answer.0,
                SearchReadResult::Unavailable(SearchUnavailable::Unavailable {
                    reason: SymbolUnavailableReason::ViewContext
                        | SymbolUnavailableReason::ViewExpired,
                    ..
                })
            );
            if moved && shared {
                // Earlier services may already have read this capture. Only a new whole
                // collection may release it and read the first service again.
                return Err(ProducerFailure::RestartStaged);
            }
            if moved
                && request.view.is_none()
                && attempt + 1 < crate::validation::INDEX_CAPTURE_ATTEMPTS_MAX
            {
                continue;
            }
            return Ok(answer);
        }
        unreachable!("the last capture returns its answer")
    }

    async fn accept_staged_index(&self, root: &Path) -> Result<(), ProducerFailure> {
        if STAGED_INDEX_STATES.try_with(|_| ()).is_err() {
            return Ok(());
        }
        let root = root.to_path_buf();
        let state = self
            .query_routes
            .work(move || {
                let Some(repository) = rift_history::Repository::discover(&root)? else {
                    return Ok(None);
                };
                let directory = repository.administrative_directory().to_path_buf();
                let stat = match std::fs::metadata(directory.join("index")) {
                    Ok(metadata) => Some(rift_protocol::file_identity::FileStat::of(&metadata)),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                    Err(error) => {
                        return errors::server::read_unavailable()
                            .operation("staged index identity")
                            .detail(error.to_string())
                            .fail();
                    }
                };
                Ok(Some((directory, stat)))
            })
            .await?;
        if let Some((directory, stat)) = state {
            let accepted = STAGED_INDEX_STATES.with(|held| {
                let mut held = held.borrow_mut();
                match held.entry(directory) {
                    std::collections::btree_map::Entry::Occupied(entry) => *entry.get() == stat,
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        entry.insert(stat);
                        true
                    }
                }
            });
            if !accepted {
                return Err(ProducerFailure::RestartStaged);
            }
        }
        Ok(())
    }

    async fn read_producer_part(
        &self,
        request: &SearchParams,
        capture: Option<&CapturedViewId>,
        after: u64,
    ) -> Result<(rmcp::model::CallToolResult, Option<u64>), ProducerFailure> {
        let mut call = producer_request("search_retrieval", request)?;
        if let Ok(Some(context)) = super::package::PRODUCER_CONTEXT.try_with(Clone::clone) {
            call.arguments
                .get_or_insert_default()
                .insert("context".to_owned(), context.into());
        }
        if let Some(capture) = capture {
            call.arguments.get_or_insert_default().insert(
                "capture".to_owned(),
                serde_json::to_value(capture).map_err(encoding_failure)?,
            );
        }
        if after > 0 {
            call.arguments
                .get_or_insert_default()
                .insert("after".to_owned(), after.into());
        }
        let result = completed_producer(self.forward_read(call).await?)?;
        accept_selected_context(&result)?;
        let next = result
            .meta
            .as_ref()
            .and_then(|meta| meta.0.get(crate::server::candidates::RETRIEVAL_AFTER_KEY))
            .and_then(serde_json::Value::as_u64);
        Ok((result, next))
    }

    async fn direct_producer_parts(
        &self,
        request: SearchParams,
    ) -> Result<(SearchReadResult, PublicationAgreement), ProducerFailure> {
        let explicit_view = request.view.is_some();
        let mut request = request;
        let staged = request.revision.as_ref() == Some(&Revision::staged());
        let root = self
            .call_root()
            .unwrap_or_else(|| Arc::clone(&self.root))
            .to_path_buf();
        if staged {
            self.accept_staged_index(&root).await?;
        }
        let mut capture = staged
            .then(|| {
                STAGED_CAPTURES
                    .try_with(|held| held.borrow().get(&root).cloned())
                    .ok()
                    .flatten()
                    .or_else(|| request.view.clone())
            })
            .flatten();
        let mut after = 0_u64;
        let mut held: Option<Box<SearchResult>> = None;
        let mut publication = PublicationAgreement::default();
        loop {
            let response = self
                .read_producer_part(&request, capture.as_ref(), after)
                .await;
            if staged {
                self.accept_staged_index(&root).await?;
            }
            let (result, next) = response?;
            let observed = crate::server::candidates::retrieval_publication(&result)?;
            if let Err(reason) = publication.join(&observed) {
                let reason = match reason {
                    rift_protocol::context::SelectionUnavailable::Stale => {
                        SymbolUnavailableReason::ViewContext
                    }
                    other => other.reason(),
                };
                return Ok((
                    SearchReadResult::Unavailable(unavailable_read(reason)),
                    publication,
                ));
            }
            let mut page = match decode(&result)? {
                SearchReadResult::Results(page) => page,
                unavailable @ SearchReadResult::Unavailable(_) => {
                    return Ok((unavailable, publication));
                }
            };
            if after == 0 && request.target == SearchParamsTarget::Commit {
                accept_history_publication(&result)?;
            }
            page.text_revisions = crate::server::candidates::retrieval_text_revisions(&result)?;
            if staged && capture.is_none() {
                capture = page.view.as_ref().map(|view| view.id.clone());
                if let Some(capture) = &capture {
                    let _ = STAGED_CAPTURES
                        .try_with(|held| held.borrow_mut().insert(root.clone(), capture.clone()));
                }
            }
            if held.as_ref().is_some_and(|held| {
                held.view != page.view
                    || held.revision != page.revision
                    || held.pagination != page.pagination
            }) {
                return Ok((
                    SearchReadResult::Unavailable(unavailable_read(
                        SymbolUnavailableReason::ViewContext,
                    )),
                    publication,
                ));
            }
            accept_producer_offset(&page, after, next, staged)?;
            if let Some(held) = &mut held {
                held.results.append(&mut page.results);
            } else {
                request.view = page.view.as_ref().map(|view| view.id.clone());
                held = Some(page);
            }
            if let Some(next) = next {
                after = next;
            } else {
                let mut page =
                    held.ok_or_else(|| query_failure("the retrieval page has no first part"))?;
                if !explicit_view {
                    page.view = None;
                }
                return Ok((SearchReadResult::Results(page), publication));
            }
        }
    }
}

/// A fill or prune can commit between two producer calls, including two
/// pages of one service. Restart the entire collection before joining rows.
fn accept_history_publication(result: &rmcp::model::CallToolResult) -> Result<(), ProducerFailure> {
    let evidence = result
        .meta
        .as_ref()
        .and_then(|meta| meta.0.get(crate::server::candidates::RETRIEVAL_HISTORY_KEY))
        .ok_or_else(|| query_failure("the commit search supplied no history generation"))?;
    let (store, generation): (String, u64) =
        serde_json::from_value(evidence.clone()).map_err(encoding_failure)?;
    let accepted = HISTORY_PUBLICATIONS
        .with(|held| *held.borrow_mut().entry(store).or_insert(generation) == generation);
    if !accepted {
        return Err(ProducerFailure::RestartHistory);
    }
    Ok(())
}

fn accept_selected_context(result: &rmcp::model::CallToolResult) -> Result<(), ProducerFailure> {
    if let Some(context) = result
        .meta
        .as_ref()
        .and_then(|meta| meta.0.get(crate::server::candidates::RETRIEVAL_CONTEXT_KEY))
    {
        let context: rift_protocol::context::AnswerContext =
            serde_json::from_value(context.clone()).map_err(encoding_failure)?;
        let accepted = super::package::SELECTED_CONTEXT
            .try_with(|held| {
                let mut held = held.borrow_mut();
                if let Some(previous) = &*held {
                    previous == &context
                } else {
                    *held = Some(context);
                    true
                }
            })
            .unwrap_or(true);
        if !accepted {
            return Err(query_failure(
                "the selected package checkout changed while the service was read",
            )
            .into());
        }
    }
    Ok(())
}

fn accept_producer_offset(
    page: &SearchResult,
    after: u64,
    next: Option<u64>,
    staged: bool,
) -> Result<(), ProducerFailure> {
    let count = u64::try_from(page.results.len())
        .map_err(|_| query_failure("the row count exceeds the offset"))?;
    if let Some(next) = next
        && (count == 0
            || after.checked_add(count) != Some(next)
            || next > page.pagination.max_results
            || (!staged && next > rift_protocol::read::PAGE_LIMIT_MAX))
    {
        return Err(query_failure("the next part does not follow the selected rows").into());
    }
    Ok(())
}

/// Refuses a service whose explicit project or profile selections disagree.
fn accept_service_scope(service: &RetrievalSelection) -> Result<(), RiftError> {
    if !service.names_scope() {
        return Ok(());
    }
    let Some(context) = &service.context else {
        return Ok(());
    };
    let Some(selected) = identity::backend_key(&context_owner(context)) else {
        return Ok(());
    };
    let Some(scope) = service.request.scope.project_namespace() else {
        return Ok(());
    };
    if identity::backend_key(&scope).as_ref() != Some(&selected) {
        let scope = scope.local_scope()?;
        return errors::server::read_invalid()
            .field("scope")
            .violation(format!(
                "scope `{scope}` conflicts with context `{context}`"
            ))
            .fail();
    }
    Ok(())
}

/// Whether `service`, which reads `own`, reads packages and no file of a project. The scope
/// of a service that leaves it to another project is known only there, so it counts as
/// reading files.
fn reads_packages_alone(service: &RetrievalSelection, own: &ReadContext) -> bool {
    let known = service.names_scope() || identity::backend_key(&context_owner(own)).is_none();
    known && service.request.scope == SearchScope::Global
}

/// Parses one statement and selects the workspace's `[search] default_scope` for every
/// service naming no `:scope`, so backend routing meets the scope the primary server
/// evaluates the same statement under.
///
/// Each call accepts `rift.toml` again, as the server does after an edit: two reads of a
/// file of at most `CONFIGURATION_FILE_BYTES_MAX` bytes and one parse. A file acceptance
/// refuses selects `local`, and the primary server then answers with that refusal.
fn parsed_query(
    root: &Path,
    statement: &str,
    limits: &GraphLimits,
) -> Result<GraphQuery, RiftError> {
    let query = GraphQuery::parse(statement, limits)?;
    let default_scope = ConfigurationState::accept(root)
        .search_configuration()
        .default_scope;
    Ok(query.with_default_scope(&default_scope))
}

fn producer_request(
    name: &'static str,
    request: &SearchParams,
) -> Result<CallToolRequestParams, RiftError> {
    let arguments = serde_json::to_value(request).map_err(encoding_failure)?;
    let serde_json::Value::Object(arguments) = arguments else {
        return Err(query_failure("producer request is not an object"));
    };
    Ok(CallToolRequestParams::new(name).with_arguments(arguments))
}

fn completed_producer(response: Response) -> Result<rmcp::model::CallToolResult, ProducerFailure> {
    match response {
        Ok(CallToolResponse::Complete(result)) if result.is_error != Some(true) => Ok(result),
        response => Err(ProducerFailure::Forwarded(Box::new(response))),
    }
}

fn decode<T: serde::de::DeserializeOwned>(
    result: &rmcp::model::CallToolResult,
) -> Result<T, RiftError> {
    let value = result
        .structured_content
        .as_ref()
        .ok_or_else(|| query_failure("the backend has no structured query result"))?;
    super::encode_bounded(value, crate::global::candidates::CANDIDATE_BYTES_MAX)
        .map_err(encoding_failure)?;
    serde_json::from_value(value.clone()).map_err(encoding_failure)
}

impl QueryRoutes {
    /// Preserves a shared producer revision, or gives each set of producer revisions its own
    /// aggregate counter, which it keeps while other queries read other producers.
    pub(super) fn combined_revision<'a>(
        &self,
        revisions: impl IntoIterator<Item = Option<&'a Revision>>,
    ) -> Result<Option<Revision>, RiftError> {
        let mut distinct = BTreeSet::new();
        for revision in revisions {
            let Some(revision) = revision else {
                return Ok(None);
            };
            distinct.insert(revision.clone());
        }
        if distinct.len() <= 1 {
            return Ok(distinct.pop_first());
        }
        let mut current = self
            .revision
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if current.is_none() {
            let entropy = crate::http::token_entropy("combined revision origin")?;
            *current = Some(CombinedRevision {
                origin: data_encoding::HEXLOWER.encode(&entropy[..8]),
                serial: 0,
                producers: Vec::new(),
            });
        }
        let current = current.as_mut().expect("revision origin initialized");
        let known = current
            .producers
            .iter()
            .position(|(_, held)| *held == distinct);
        let (serial, producers) = if let Some(position) = known {
            current.producers.remove(position)
        } else {
            current.serial = current
                .serial
                .checked_add(1)
                .ok_or_else(|| query_failure("combined revision exhausted"))?;
            (current.serial, distinct)
        };
        if current.producers.len() == PRODUCER_SETS_MAX {
            current.producers.remove(0);
        }
        current.producers.push((serial, producers));
        Revision::tree(&format!("{}.{serial}", current.origin)).map(Some)
    }
}

/// Names one combined answer by its normalized statement, language and context, with each
/// retrieval selection and its producer text revisions in service order. Exchanging the
/// contexts of two services changes the key even when their set of revisions stays the same.
fn answer_key(
    query: &GraphQuery,
    language: rift_protocol::query::QueryLanguage,
    context: &rift_protocol::context::AnswerContext,
    produced: &[SearchResult],
) -> Result<Vec<u8>, RiftError> {
    let selections = query.retrieval_requests();
    if selections.len() != produced.len() {
        return Err(query_failure("a retrieval service has no producer answer"));
    }
    let selected = selections
        .iter()
        .zip(produced)
        .map(|(selection, result)| {
            (
                &selection.request,
                selection.context.as_ref(),
                retrieval_revisions(result),
            )
        })
        .collect::<Vec<_>>();
    serde_json::to_vec(&(query.normalized_text()?, language, selected, context))
        .map_err(encoding_failure)
}

/// Text producers carry their original revisions; history retains its served revision.
fn retrieval_revisions(result: &SearchResult) -> &[Option<Revision>] {
    if result.text_revisions.is_empty() {
        std::slice::from_ref(&result.revision)
    } else {
        &result.text_revisions
    }
}

fn proxy_view<'a>(
    mut views: impl Iterator<Item = &'a CapturedView>,
) -> Result<CapturedView, RiftError> {
    let expires = jiff::Timestamp::now()
        .checked_add(jiff::SignedDuration::from_mins(15))
        .map_err(|_| query_failure("query expiry is out of range"))?;
    let expires = views.try_fold(expires, |expires, view| {
        view.expires_at
            .parse::<jiff::Timestamp>()
            .map(|selected| selected.min(expires))
            .map_err(|_| query_failure("invalid producer expiry"))
    })?;
    let id = CapturedViewId::parse(&format!("{VIEW_PREFIX}{}", crate::http::mint_token()?))?;
    Ok(CapturedView {
        id,
        expires_at: expires.to_string(),
    })
}

fn unavailable(reason: SymbolUnavailableReason) -> QueryReadResult {
    QueryReadResult::Unavailable(unavailable_read(reason))
}

fn unavailable_read(reason: SymbolUnavailableReason) -> SearchUnavailable {
    SearchUnavailable::Unavailable {
        reason,
        view: None,
        warnings: Vec::new(),
    }
}

fn render(answer: impl Into<QueryOutput>) -> Response {
    crate::output::Json(answer.into()).into_call_tool_result()
}

fn query_failure(detail: &str) -> RiftError {
    errors::server::read_unavailable()
        .operation("search")
        .detail(detail)
        .error()
}

pub(super) fn worker_failure(error: tokio::task::JoinError) -> RiftError {
    errors::mcp::forward_failed().source(error).error()
}

fn encoding_failure(error: serde_json::Error) -> RiftError {
    errors::mcp::forward_failed().source(error).error()
}

struct CancelQuery(QueryCancellation);
impl Drop for CancelQuery {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Refuses a package release the producers do not serve.
fn served_revision(
    requested: Option<&Revision>,
    revision: Option<&Revision>,
) -> Result<(), RiftError> {
    if let Some(requested) = requested
        && revision != Some(requested)
    {
        return errors::server::read_revision_unserved()
            .revision(requested.to_string())
            .served(revision.map_or_else(|| "no revision".to_owned(), ToString::to_string))
            .fail();
    }
    Ok(())
}

fn retrieval_dataset(
    query: &GraphQuery,
    selected: &[SearchResult],
    limits: GraphLimits,
    cancellation: &QueryCancellation,
) -> Result<(GraphDataset, Vec<ReadWarning>), RiftError> {
    let mut dataset = GraphDataset::builder(limits).cancelled_by(cancellation);
    let mut warnings = Vec::new();
    for (service, result) in query.retrieval_requests().iter().zip(selected) {
        dataset.insert_retrieval(service, result)?;
        for warning in &result.warnings {
            if !warnings.contains(warning) {
                warnings.push(warning.clone());
            }
        }
    }
    let dataset = dataset.build();
    Ok((dataset, warnings))
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod revision_tests {
    use super::QueryRoutes;
    use rift_protocol::revision::Revision;

    #[test]
    fn producer_changes_advance_revisions_and_keep_single_producer_identity() {
        let routes = QueryRoutes::default();
        let first = Revision::tree("aaaaaaaaaaaaaaaa.1").expect("first producer");
        let second = Revision::tree("bbbbbbbbbbbbbbbb.1").expect("second producer");
        assert_eq!(
            routes
                .combined_revision([Some(&first), Some(&first)])
                .expect("shared"),
            Some(first.clone())
        );
        assert_eq!(
            routes
                .combined_revision([Some(&first), None])
                .expect("unversioned"),
            None
        );
        assert_eq!(routes.combined_revision([]).expect("empty"), None);
        let admitted = routes
            .combined_revision([Some(&first), Some(&second)])
            .expect("first capture")
            .expect("revision");
        let next = routes
            .combined_revision([Some(&first), Some(&second)])
            .expect("next capture")
            .expect("revision");
        assert_ne!(admitted, first);
        assert_ne!(admitted, second);
        assert_eq!(admitted, next);
        let changed = Revision::tree("bbbbbbbbbbbbbbbb.2").expect("changed producer");
        assert_ne!(
            routes
                .combined_revision([Some(&first), Some(&changed)])
                .expect("changed revision"),
            Some(admitted.clone())
        );
        assert_eq!(
            routes
                .combined_revision([Some(&first), Some(&second)])
                .expect("the producers read before"),
            Some(admitted)
        );
    }
}
