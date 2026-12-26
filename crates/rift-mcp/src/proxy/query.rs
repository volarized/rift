//! Routes graph queries and combines the existing project retrieval producers.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use rift_error::{RiftError, errors};
use rift_protocol::context::PublicationAgreement;
use rift_protocol::query::{QueryAnswer, QueryParams, QueryReadResult};
use rift_protocol::read::{
    ReadWarning, SearchParams, SearchParamsTarget, SearchResult, SearchScope,
};
use rift_protocol::revision::Revision;
use rift_protocol::search_read::{SearchReadResult, SearchUnavailable};
use rift_protocol::symbol_read::{CapturedView, CapturedViewId, SymbolUnavailableReason};
use rift_search::sparql::{GraphDataset, GraphLimits, GraphQuery, QueryCancellation};
use rift_server::RetainedViewLimits;
use rmcp::handler::server::tool::IntoCallToolResult as _;
use rmcp::model::{CallToolRequestParams, CallToolResponse};

use super::{RiftProxy, identity};
use crate::output::{QueryDisplay, QueryOutput};
use crate::server::candidates::{QueryPageOptions, collect_retrieval, query_page};
use crate::validation::ConfigurationState;

const QUERY_WORKERS: usize = 2;
const VIEW_PREFIX: &str = "proxy.";

type Response = Result<CallToolResponse, rmcp::ErrorData>;

#[derive(Debug)]
pub(super) struct QueryRoutes {
    blocking: Arc<tokio::sync::Semaphore>,
    /// Evaluated combined answers in least-recent-use order, oldest first.
    retained: Mutex<Vec<RetainedAnswer>>,
    revision: Mutex<Option<CombinedRevision>>,
}

/// The most recently read producer identities and their aggregate counter.
#[derive(Debug)]
struct CombinedRevision {
    origin: String,
    serial: u64,
    producers: BTreeSet<Revision>,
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

    /// Retains one answer, releasing the least recently used ones past the count or byte
    /// bound. An answer larger than the byte bound alone is not retained.
    fn retain(&self, answer: RetainedAnswer, limits: RetainedViewLimits, now: SystemTime) {
        let bytes_max = limits.bytes_max();
        let incoming = answer.bytes.len().saturating_add(answer.key.capacity());
        if incoming > bytes_max {
            return;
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
    }

    async fn work<T: Send + 'static>(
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
enum ProducerFailure {
    Internal(RiftError),
    Forwarded(Box<Response>),
}

impl From<RiftError> for ProducerFailure {
    fn from(error: RiftError) -> Self {
        Self::Internal(error)
    }
}

impl RiftProxy {
    /// Reads the primary project's accepted bounds on the existing query worker.
    pub(super) async fn retention_limits(&self) -> Result<RetainedViewLimits, RiftError> {
        let root = Arc::clone(&self.root);
        self.query_routes
            .work(move || {
                Ok(RetainedViewLimits::from(
                    &ConfigurationState::accept(&root)
                        .search_configuration()
                        .query,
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
        let limits = GraphLimits::default();
        let deadline = tokio::time::Instant::now() + self.forward_budget;
        let root = Arc::clone(&self.root);
        let parsed = tokio::time::timeout_at(
            deadline,
            self.query_routes.work(move || {
                parsed_query(&root, &parameters.query, &limits)
                    .map(|query| query.with_default_context(default_context.as_ref()))
            }),
        )
        .await
        .map_err(|_| query_failure("query parsing exceeded its request deadline"))?;
        let Ok(query) = parsed else {
            return self.forward_read(request.clone()).await;
        };
        let mut response = self.query_plan(request, query, limits, deadline).await?;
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
        deadline: tokio::time::Instant,
    ) -> Result<Response, RiftError> {
        let parameters: rift_protocol::query::QueryToolParams =
            serde_json::from_value(request.arguments.clone().unwrap_or_default().into())
                .map_err(|error| query_failure(&error.to_string()))?;
        // The project or profile the context names owns the read, also beside a package,
        // whose release that backend reads.
        let route = super::candidates::candidate_route(parameters.context.as_ref())?;
        if let Some(backend) = identity::backend_key(&route) {
            let mut dispatched = request.clone();
            dispatched.arguments.get_or_insert_default().insert(
                "context".into(),
                serde_json::to_value(
                    parameters
                        .context
                        .map(rift_protocol::context::ReadContext::without_owner),
                )
                .map_err(|_| query_failure("invalid source context"))?,
            );
            return self.forward_query_to(&backend, dispatched).await;
        }
        let mut combined = false;
        for service in query.retrieval_requests() {
            let backends = self.candidate_backends(&service.request)?;
            combined |= service
                .context
                .as_ref()
                .is_some_and(|context| Some(context) != parameters.context.as_ref())
                || backends.len() != 1
                || backends[0].0 != "local";
        }
        if !combined {
            return self.forward_read(request.clone()).await;
        }
        if query.reads_base()
            || query
                .retrieval_requests()
                .iter()
                .any(|service| service.flow_limit.is_some())
        {
            return Ok(render(unavailable(SymbolUnavailableReason::NoResultsFound)));
        }
        tokio::time::timeout_at(deadline, self.evaluate_retrieval(request, query, limits))
            .await
            .map_err(|_| query_failure("combined retrieval exceeded its request deadline"))?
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
        let selected = match self.collect_producers(&query).await? {
            Ok(selected) => selected,
            Err(response) => return Ok(*response),
        };
        let revision = self
            .query_routes
            .combined_revision(selected.iter().map(|result| result.revision.as_ref()))?;
        served_revision(params.revision.as_ref(), revision.as_ref())?;
        let key = revision
            .as_ref()
            .map(|revision| answer_key(&query, params.language, revision, &context, &selected))
            .transpose()?;
        if let Some(response) = self
            .retained_page(key.as_deref(), &params, &context, revision.as_ref())
            .await?
        {
            return Ok(response);
        }
        let cancellation = QueryCancellation::new();
        let _guard = CancelQuery(cancellation.clone());
        let root = Arc::clone(&self.root);
        let (mut answer, retained, retention) = self
            .query_routes
            .work(move || {
                let configuration = ConfigurationState::accept(&root)
                    .search_configuration()
                    .query;
                let limits = limits.with_resolutions_max(configuration.resolutions);
                let (dataset, warnings) = retrieval_dataset(&query, &selected, limits)?;
                let mut answer: QueryAnswer = match dataset.evaluate(&query, &cancellation)? {
                    Ok(answer) => answer.into(),
                    Err(reason) => {
                        let limits = RetainedViewLimits::from(&configuration);
                        return Ok((unavailable(reason).into(), None, limits));
                    }
                };
                dataset.annotate_providers(&mut answer)?;
                let view = proxy_view(selected.iter().filter_map(|result| result.view.as_ref()))?;
                if cancellation.is_cancelled() {
                    return errors::search::query_cancelled().fail();
                }
                let display = QueryDisplay::for_answer(&answer);
                let retained = key
                    .map(|key| {
                        let bytes = serde_json::to_vec(&(&answer, &warnings, &display))
                            .map_err(encoding_failure)?;
                        Ok::<_, RiftError>(RetainedAnswer {
                            key,
                            expires: super::captured_expiry(&view)?,
                            view: view.clone(),
                            bytes: bytes.into(),
                        })
                    })
                    .transpose()?;
                let page = query_page(
                    &view,
                    &answer,
                    QueryPageOptions {
                        include: params.include,
                        configuration: &configuration,
                        page: params.page,
                        max_results: params.max_results,
                        warnings,
                        display,
                    },
                )?;
                Ok((page, retained, RetainedViewLimits::from(&configuration)))
            })
            .await?;
        if let Some(retained) = retained {
            self.query_routes
                .retain(retained, retention, SystemTime::now());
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
        let root = self.context_start(&context)?;
        let project = context.project().map(str::to_owned);
        let context = context.without_project();
        self.query_routes
            .work(move || crate::context::resolve_context(&root, &context))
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
    ) -> Result<Result<Vec<Box<SearchResult>>, Box<Response>>, RiftError> {
        let mut selected = Vec::new();
        let mut publication = PublicationAgreement::default();
        for service in query.retrieval_requests() {
            let mut request = service.request.clone();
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
                request.revision = context
                    .commit
                    .as_deref()
                    .map(Revision::commit)
                    .transpose()?;
                if let Some(scope) = service.context.as_ref().and_then(owner_scope) {
                    request.scope = scope;
                }
                route
            } else {
                None
            };
            let producer = async {
                if request.pattern.is_some() && request.scope == SearchScope::All {
                    self.combined_pattern(&request).await
                } else {
                    collect_retrieval(request.clone(), ProducerFailure::from, |request| {
                        self.query_producer(request)
                    })
                    .await
                }
            };
            let producer = match route {
                Some(route) => super::CALL_ROUTE.scope(route, producer).await,
                None => producer.await,
            };
            let (result, observed) = match producer {
                Ok(Ok(result)) => result,
                Ok(Err(reason)) => {
                    return Ok(Err(Box::new(render(QueryReadResult::Unavailable(reason)))));
                }
                Err(ProducerFailure::Forwarded(response)) => return Ok(Err(response)),
                Err(ProducerFailure::Internal(error)) => return Err(error),
            };
            if let Err(reason) = publication.join(&observed) {
                return Ok(Err(Box::new(render(unavailable(reason.reason())))));
            }
            selected.push(result);
        }
        Ok(Ok(selected))
    }

    /// Pages the retained combined answer `key` names, at the revision its producers
    /// currently serve in `context`; `None` when that answer is not retained.
    async fn retained_page(
        &self,
        key: Option<&[u8]>,
        params: &QueryParams,
        context: &rift_protocol::context::AnswerContext,
        revision: Option<&Revision>,
    ) -> Result<Option<Response>, RiftError> {
        let (Some(key), Some(revision)) = (key, revision) else {
            return Ok(None);
        };
        let Some((view, bytes)) = self.query_routes.retained(key, SystemTime::now()) else {
            return Ok(None);
        };
        let (include, page, max_results) =
            (params.include.clone(), params.page, params.max_results);
        let root = Arc::clone(&self.root);
        let mut answer = self
            .query_routes
            .work(move || {
                let configuration = ConfigurationState::accept(&root)
                    .search_configuration()
                    .query;
                let (answer, warnings, display): (QueryAnswer, Vec<ReadWarning>, QueryDisplay) =
                    serde_json::from_slice(&bytes).map_err(encoding_failure)?;
                query_page(
                    &view,
                    &answer,
                    QueryPageOptions {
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
            result.revision = Some(revision.clone());
            result.context = Some(context.clone());
        }
        Ok(Some(render(answer)))
    }

    async fn combined_pattern(
        &self,
        request: &SearchParams,
    ) -> Result<Result<(Box<SearchResult>, PublicationAgreement), SearchUnavailable>, ProducerFailure>
    {
        if request.view.is_some() {
            return Ok(Err(unavailable_read(SymbolUnavailableReason::ViewContext)));
        }
        let mut results = Vec::new();
        let mut publication = PublicationAgreement::default();
        let mut warnings = Vec::new();
        let mut views = Vec::new();
        let mut revisions = Vec::new();
        for (name, backend) in self.candidate_backends(request)? {
            let mut dispatched = request.clone();
            dispatched.max_results = None;
            dispatched.page = 1;
            if name != "local" {
                dispatched.scope = SearchScope::Local;
                dispatched.packages.clear();
            }
            let collected = collect_retrieval(dispatched, ProducerFailure::from, |page| {
                backend.direct_producer(page)
            })
            .await?;
            let (mut result, observed) = match collected {
                Ok(result) => result,
                Err(reason) => return Ok(Err(reason)),
            };
            if let Err(reason) = publication.join(&observed) {
                return Ok(Err(unavailable_read(reason.reason())));
            }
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
        let ranking = request.pattern.is_none()
            && request.change.is_none()
            && request.revision.is_none()
            && request.target != SearchParamsTarget::Commit;
        let response = if ranking {
            let request = producer_request("search", &request)?;
            self.captured_search(&request)
                .await?
                .ok_or_else(|| query_failure("the ranked producer has no response"))?
        } else {
            let selected = self.candidate_backends(&request)?;
            let [(name, backend)] = selected.as_slice() else {
                return self.direct_producer(request).await;
            };
            let mut dispatched = request;
            if *name != "local" {
                dispatched.scope = SearchScope::Local;
            }
            return backend.direct_producer(dispatched).await;
        };
        producer_result(response)
    }
    async fn direct_producer(
        &self,
        request: SearchParams,
    ) -> Result<(SearchReadResult, PublicationAgreement), ProducerFailure> {
        let response = self
            .forward_read(producer_request("search_retrieval", &request)?)
            .await?;
        producer_result(response)
    }
}

/// The scope of the registered project and the profile `context` names, whose backend a
/// producer reads; `None` for the served project, which keeps the scope its service names.
fn owner_scope(context: &rift_protocol::context::ReadContext) -> Option<SearchScope> {
    use rift_protocol::identity::SymbolNamespace;
    match rift_protocol::identity::context_owner(context) {
        SymbolNamespace::NamedLocal { name } => Some(SearchScope::NamedLocal { name }),
        SymbolNamespace::ProfileLocal { name } => Some(SearchScope::ProfileLocal { name }),
        SymbolNamespace::NamedProfileLocal { project, name } => {
            Some(SearchScope::NamedProfileLocal { project, name })
        }
        _ => None,
    }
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

fn producer_result(
    response: Response,
) -> Result<(SearchReadResult, PublicationAgreement), ProducerFailure> {
    let result = completed_producer(response)?;
    let result_value = decode(&result)?;
    let publication = crate::server::candidates::retrieval_publication(&result)?;
    Ok((result_value, publication))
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
    /// Preserves a shared producer revision, or advances the aggregate counter when
    /// producer revisions change. Retained pages keep their captured revision.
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
                producers: BTreeSet::new(),
            });
        }
        let current = current.as_mut().expect("revision origin initialized");
        if current.producers != distinct {
            current.serial = current
                .serial
                .checked_add(1)
                .ok_or_else(|| query_failure("combined revision exhausted"))?;
            current.producers = distinct;
        }
        Revision::tree(&format!("{}.{}", current.origin, current.serial)).map(Some)
    }
}

/// Names one combined answer by its normalized statement, language, producer revision, the
/// context it read, and in service order each retrieval selection with the context it
/// names and the revision its producer answered at.
///
/// The combined revision names a set of producer revisions, so two services that exchange
/// their contexts keep it; the ordered pairs tell those answers apart.
fn answer_key(
    query: &GraphQuery,
    language: rift_protocol::query::QueryLanguage,
    revision: &Revision,
    context: &rift_protocol::context::AnswerContext,
    produced: &[Box<SearchResult>],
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
                result.revision.as_ref(),
            )
        })
        .collect::<Vec<_>>();
    serde_json::to_vec(&(
        query.normalized_text(),
        language,
        revision,
        selected,
        context,
    ))
    .map_err(encoding_failure)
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

fn worker_failure(error: tokio::task::JoinError) -> RiftError {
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
    selected: &[Box<SearchResult>],
    limits: GraphLimits,
) -> Result<(GraphDataset, Vec<ReadWarning>), RiftError> {
    let mut dataset = GraphDataset::builder(limits);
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
            Some(admitted)
        );
    }
}
