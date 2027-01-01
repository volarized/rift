mod graph_query;
pub(super) use graph_query::installed::InstalledAnalyses;
mod parts;
pub(crate) use graph_query::{EngineInventoryCache, EngineTargetReads, Installation, KeptAnalyses};
pub(crate) use graph_query::{
    QueryPageOptions, query_page, retrieval::collect_retrieval, unkept_page,
};
pub(crate) use parts::{RETRIEVAL_AFTER_KEY, RETRIEVAL_CONTEXT_KEY, RETRIEVAL_HISTORY_KEY};
mod symbol;

use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use rift_error::{RiftError, errors};
use rift_protocol::context::PublicationAgreement;
use rift_protocol::read::{SearchParams, SearchScope};
use rift_protocol::symbol_read::CapturedView;
use rift_server::{RetainedViewLimits, SearchCandidateInputs, SearchCandidateMatches, SearchRows};
use rmcp::handler::server::tool::IntoCallToolResult as _;
use rmcp::model::{CallToolRequestParams, CallToolResponse, CallToolResult, MetaObject};

use crate::failure::McpErrorExt as _;
use serde::{Deserialize, Serialize};

use super::{RiftMcp, ToolFailure, wire};

use crate::global::candidates::{CANDIDATE_BYTES_MAX, bounded_hits};
use crate::transport::ANSWER_BYTES_MAX;

/// Publication agreement carried by an internal retrieval producer, including empty pages.
pub(crate) const RETRIEVAL_PUBLICATION_KEY: &str = "rift/retrieval-publication";

pub(crate) fn set_retrieval_publication(
    result: &mut CallToolResult,
    publication: &PublicationAgreement,
    text_revisions: &[Option<rift_protocol::revision::Revision>],
) {
    let value = serde_json::to_value(publication)
        .unwrap_or_else(|error| unreachable!("publication agreement serializes: {error}"));
    let meta = result.meta.get_or_insert_with(MetaObject::new);
    meta.insert(RETRIEVAL_PUBLICATION_KEY.to_owned(), value);
    meta.insert(
        "rift/retrieval-text-revisions".to_owned(),
        serde_json::to_value(text_revisions)
            .unwrap_or_else(|error| unreachable!("text revision serializes: {error}")),
    );
}

pub(crate) fn retrieval_text_revisions(
    result: &CallToolResult,
) -> Result<Vec<Option<rift_protocol::revision::Revision>>, RiftError> {
    let value = result
        .meta
        .as_ref()
        .and_then(|meta| meta.0.get("rift/retrieval-text-revisions"))
        .ok_or_else(|| {
            crate::global::publication_failure(
                rift_protocol::context::SelectionUnavailable::NoResultsFound,
            )
        })?;
    serde_json::from_value(value.clone()).map_err(|_| {
        crate::global::publication_failure(
            rift_protocol::context::SelectionUnavailable::NoResultsFound,
        )
    })
}

pub(crate) fn retrieval_publication(
    result: &CallToolResult,
) -> Result<PublicationAgreement, RiftError> {
    let value = result
        .meta
        .as_ref()
        .and_then(|meta| meta.0.get(RETRIEVAL_PUBLICATION_KEY))
        .ok_or_else(|| {
            crate::global::publication_failure(
                rift_protocol::context::SelectionUnavailable::NoResultsFound,
            )
        })?;
    serde_json::from_value(value.clone()).map_err(|_| {
        crate::global::publication_failure(
            rift_protocol::context::SelectionUnavailable::NoResultsFound,
        )
    })
}

// The default `[search.query] retained_views`, the rows' initial capacity.
const SLOTS_DEFAULT: usize = 256;
// The largest `[search.query] retained_views`, `QUERY_RETAINED_VIEWS_MAX`; a test pins it.
const RELEASED_KEYS_MAX: usize = 4096;
/// Most symbols the refusal of a source selection names; the rest are counted.
const REFUSED_SYMBOLS_NAMED_MAX: usize = 3;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SearchCandidateRequest {
    pub(crate) offset: usize,
    pub(crate) params: SearchParams,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) view: Option<CapturedView>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SearchCandidateResponse {
    pub(crate) text_revision: Option<rift_protocol::revision::Revision>,
    pub(crate) root: String,
    pub(crate) namespace: rift_protocol::identity::SymbolNamespace,
    pub(crate) view: CapturedView,
    /// The revision the captured candidates read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) revision: Option<rift_protocol::revision::Revision>,
    pub(crate) inputs: SearchCandidateInputs,
    pub(crate) ranking: rift_protocol::configuration::RankingConfiguration,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) global: Option<crate::global::candidates::SearchCandidatePool>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub(crate) enum SearchCandidateResult<T = Box<SearchCandidateResponse>> {
    Captured(T),
    Unavailable(rift_protocol::search_read::SearchUnavailable),
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum CandidateCall {
    Read(Box<SearchCandidateRequest>),
    Release { release: CapturedView },
}

/// A byte range of one encoded response. The orders in `SearchCandidateInputs` refer
/// to the same table of hits across every range.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SearchCandidatePart {
    pub(crate) view: CapturedView,
    pub(crate) offset: usize,
    pub(crate) total: usize,
    pub(crate) data: String,
}

fn structured_result(answer: &impl Serialize) -> Result<CallToolResult, RiftError> {
    let mut result = CallToolResult::success(Vec::new());
    result.structured_content = Some(serde_json::to_value(answer).map_err(|source| {
        errors::mcp::answer_structure_failed()
            .source(source)
            .error()
    })?);
    Ok(result)
}

/// Encodes only the requested range. Base64 can split even one large hit and adds
/// four JSON string bytes per three input bytes, without escaping.
pub(crate) fn candidate_part(
    view: &CapturedView,
    offset: usize,
    bytes: &[u8],
    limit: usize,
    root: &str,
) -> Result<(CallToolResult, bool), RiftError> {
    let remaining = bytes
        .get(offset..)
        .filter(|bytes| !bytes.is_empty())
        .ok_or_else(|| {
            errors::server::read_invalid()
                .field("offset")
                .violation("the offset is outside the captured search")
                .error()
        })?;
    let searched = format!("the project at `{root}`");
    let mut part = SearchCandidatePart {
        view: view.clone(),
        offset,
        total: bytes.len(),
        data: String::new(),
    };
    let header = bounded_hits(&structured_result(&part)?, limit, &searched)?.len();
    let count = remaining.len().min((limit - header) / 4 * 3);
    if count == 0 {
        return errors::mcp::search_hits_too_large()
            .limit(limit)
            .searched(searched)
            .fail();
    }
    part.data = data_encoding::BASE64.encode(&remaining[..count]);
    let result = structured_result(&part)?;
    drop(part);
    bounded_hits(&result, limit, &searched)?;
    Ok((result, count == remaining.len()))
}

/// Captured candidate answers in least-recent-use order, oldest first.
#[derive(Debug)]
pub(crate) struct CandidateResponses {
    #[cfg(test)]
    worker_steps: std::sync::atomic::AtomicUsize,
    bytes: Mutex<Vec<SavedCandidateBytes>>,
    /// Views whose rows were released to admit newer ones or passed the byte bound; locked
    /// after `bytes` only.
    released: Mutex<std::collections::BTreeSet<String>>,
}

#[derive(Debug)]
struct SavedCandidateBytes {
    transfer: Option<CandidateTransfer>,
    _timer: Option<tokio_util::task::AbortOnDropHandle<()>>,
    id: String,
    expires: SystemTime,
    context: Vec<u8>,
    bytes: Vec<u8>,
}

#[derive(Debug)]
struct CandidateTransfer {
    _lease: Arc<()>,
    deadline: tokio::time::Instant,
}

impl SavedCandidateBytes {
    fn expired(&self, now: SystemTime) -> bool {
        self.expires <= now
            || self
                .transfer
                .as_ref()
                .is_some_and(|transfer| transfer.deadline <= tokio::time::Instant::now())
    }
}

impl Default for CandidateResponses {
    fn default() -> Self {
        Self {
            bytes: Mutex::new(Vec::with_capacity(SLOTS_DEFAULT)),
            released: Mutex::default(),
            #[cfg(test)]
            worker_steps: std::sync::atomic::AtomicUsize::default(),
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SavedContext {
    params: SearchParams,
    view: CapturedView,
    root: String,
    namespace: rift_protocol::identity::SymbolNamespace,
}

#[cfg(test)]
tokio::task_local! {
    /// Called each time a search asks whether its caller still waits, on the thread it asks on.
    pub(super) static SEARCH_ASKS: Arc<dyn Fn() + Send + Sync>;
}

/// The hits of one search in their ranked lists, and the material a later page reads.
type CapturedCandidates = (SearchCandidateInputs, rift_server::LocalSymbolViewInput);

/// One search over `reads`, with what the search store answered for it.
struct CandidateRead {
    reads: Arc<rift_server::ReadService>,
    params: SearchParams,
    answer: rift_server::StoreAnswer,
    references: rift_server::EngineReferences,
    #[cfg(test)]
    asks: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl CandidateRead {
    fn matches(&self) -> Result<SearchCandidateMatches, RiftError> {
        self.reads
            .search_candidate_matches(&self.params, &self.answer, &self.references)
    }

    /// Builds the hits of `matches`, or of the names it matches first, until `ended`.
    fn hits(
        self,
        matches: Option<SearchCandidateMatches>,
        ended: impl Fn() -> bool,
    ) -> Result<CapturedCandidates, RiftError> {
        let matches = match matches {
            Some(matches) => matches,
            None => self.matches()?,
        };
        let stopped = || {
            #[cfg(test)]
            if let Some(asks) = &self.asks {
                asks();
            }
            ended()
        };
        self.reads.search_candidate_view_input(
            &self.params,
            &self.answer,
            &self.references,
            matches,
            &stopped,
        )
    }
}

/// Whether a ranked list of `entries` holds more than a query lists as one of its short steps.
fn is_long(entries: usize) -> bool {
    u64::try_from(entries).unwrap_or(u64::MAX) > rift_protocol::query::QUERY_MAX_RESULTS
}

fn large_inputs(inputs: &SearchCandidateInputs) -> bool {
    is_long(
        inputs
            .precise
            .iter()
            .chain(&inputs.broad)
            .chain(&inputs.history)
            .map(|input| input.order.len())
            .sum(),
    )
}

fn validate_candidate_query(params: &SearchParams) -> Result<(), ToolFailure> {
    let Some(query) = params.query.as_deref() else {
        return Ok(());
    };
    rift_ranking::ParsedQuery::parse(query).map_err(|error| {
        read_failure(
            errors::server::read_invalid()
                .field("query")
                .violation(error.detail())
                .error(),
        )
    })?;
    Ok(())
}

fn search_deadline() -> Option<super::RequestDeadline> {
    super::LIST_DEADLINE
        .try_with(|deadline| deadline.current())
        .ok()
}

/// Refuses the next step of a search once the query or list read it belongs to has no time
/// left: these steps hold the thread that would end the wait, and their answer would be
/// refused as late. A search outside of both goes on.
fn refuse_late_search(deadline: Option<super::RequestDeadline>) -> Result<(), RiftError> {
    match deadline.filter(|deadline| deadline.is_spent()) {
        Some(late) => Err(graph_query::deadline_failure(late.budget())),
        None => Ok(()),
    }
}

impl RiftMcp {
    /// Answers a ranked text search from the candidates it captures or the view it names,
    /// with the package publication those candidates were read at; `None` for any other
    /// search. The publication comes from the answer itself: another search may release the
    /// retained rows before this one returns. `compared` is the publication the query of this
    /// search compared with the tree and compares again after its searches.
    pub(in crate::server) async fn captured_query(
        &self,
        params: &SearchParams,
        rows: SearchRows,
        compared: Option<&super::ResolvedWorkspace>,
    ) -> Result<
        Option<(
            rift_protocol::search_read::SearchReadResult,
            PublicationAgreement,
        )>,
        ToolFailure,
    > {
        use rift_protocol::search_read::{SearchReadResult, SearchUnavailable};
        use rift_protocol::symbol_read::SymbolUnavailableReason;
        let unread = |answer| {
            (
                SearchReadResult::Unavailable(answer),
                PublicationAgreement::Unread,
            )
        };
        let unavailable = |reason, view| {
            unread(SearchUnavailable::Unavailable {
                reason,
                view,
                warnings: Vec::new(),
            })
        };
        if params.traversal.is_some()
            || params.pattern.is_some()
            || params.change.is_some()
            || params.revision.is_some()
            || params.target == rift_protocol::read::SearchParamsTarget::Commit
        {
            return Ok(params
                .view
                .as_ref()
                .map(|_| unavailable(SymbolUnavailableReason::ViewContext, None)));
        }
        let normalized = crate::proxy::normalized_params(params);
        let selected = match params.view.as_ref() {
            Some(view) => {
                let read = self.candidate_responses.read_used(view.as_str(), |row| {
                    serde_json::from_slice::<SavedContext>(&row.context)
                        .map(|saved| (saved, row.expires))
                });
                let Some(read) = read else {
                    let reason = self.candidate_responses.missing_reason(view.as_str());
                    return Ok(Some(unavailable(reason, None)));
                };
                let (saved, expires) = read.map_err(transport_failure)?;
                if expires <= SystemTime::now() {
                    return Ok(Some(unavailable(
                        SymbolUnavailableReason::ViewExpired,
                        Some(saved.view),
                    )));
                }
                if saved.params != normalized {
                    return Ok(Some(unavailable(
                        SymbolUnavailableReason::ViewContext,
                        Some(saved.view),
                    )));
                }
                Some(saved.view)
            }
            None => None,
        };
        let captured =
            Box::pin(self.search_candidates_over(&normalized, selected.as_ref(), compared)).await?;
        let captured = match captured {
            SearchCandidateResult::Captured(answer) => *answer,
            SearchCandidateResult::Unavailable(answer) => return Ok(Some(unread(answer))),
        };
        let mut pools = vec![crate::global::candidates::SearchCandidatePool {
            backend: "local".to_owned(),
            root: captured.root,
            namespace: Some(captured.namespace),
            view: captured.view.clone(),
            revision: captured.revision,
            text_revision: captured.text_revision,
            publication: None,
            inputs: captured.inputs,
        }];
        pools.extend(captured.global);
        let params = params.clone();
        let large = pools.iter().any(|pool| large_inputs(&pool.inputs));
        Box::pin(
            self.candidate_step("merge search hits", large, move |proceed| {
                let answer = Self::merge_captured_query(
                    &params,
                    rows,
                    &captured.ranking,
                    captured.view,
                    &pools,
                    proceed,
                )?;
                let publication = crate::global::candidates::captured_publication(&pools)?;
                Ok(Some((answer, publication)))
            }),
        )
        .await
    }

    /// Keep short lists on the read lane. The graph lane bounds the work
    /// and memory of long orders, including encoding and copying the hits.
    async fn candidate_step<T: Send + 'static>(
        &self,
        operation: &'static str,
        large: bool,
        work: impl FnOnce(&dyn Fn() -> Result<(), RiftError>) -> Result<T, RiftError> + Send + 'static,
    ) -> Result<T, ToolFailure> {
        // Resolve the tool deadline before leaving the request task for a worker.
        let deadline = search_deadline();
        refuse_late_search(deadline).map_err(read_failure)?;
        #[cfg(test)]
        let observed = (
            Arc::clone(&self.lanes.read.rayon_pool),
            Arc::clone(&self.candidate_responses),
        );
        let run = move |end: &rift_search::sparql::QueryCancellation| {
            #[cfg(test)]
            if observed.0.current_thread_index().is_some() {
                observed
                    .1
                    .worker_steps
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            let proceed = || {
                if end.is_cancelled() {
                    return errors::server::read_cancelled().fail();
                }
                refuse_late_search(deadline)
            };
            proceed()?;
            work(&proceed)
        };
        if large {
            self.lanes.run_graph_query(operation, run).await
        } else {
            self.lanes.run_short_query(operation, run).await
        }
        .map_err(read_failure)
    }

    fn merge_captured_query(
        params: &SearchParams,
        rows: SearchRows,
        ranking: &rift_protocol::configuration::RankingConfiguration,
        view: CapturedView,
        pools: &[crate::global::candidates::SearchCandidatePool],
        proceed: &dyn Fn() -> Result<(), RiftError>,
    ) -> Result<rift_protocol::search_read::SearchReadResult, RiftError> {
        use crate::global::candidates::merge_candidate_rows;

        let weights = rift_ranking::RankingWeights::new(
            ranking.identifier_weight,
            ranking.lexical_weight,
            ranking.history_weight,
        )?;
        let mut result = merge_candidate_rows(params, rows, pools, weights, proceed)?;
        result.text_revisions = pools
            .iter()
            .filter(|pool| params.scope != SearchScope::Global && pool.backend == "local")
            .map(|pool| pool.text_revision.clone())
            .collect();
        result.view = Some(view);
        Ok(rift_protocol::search_read::SearchReadResult::Results(
            Box::new(result),
        ))
    }

    /// Builds the hits of one search over `resolved`.
    ///
    /// A long list takes seconds on a large repository. It is built in one of the places of
    /// the graph queries, so the short steps of all requests keep every read permit. The query
    /// around the search holds no place meanwhile: it takes one for its graph after this. A
    /// step ends at its next candidate once its caller stops waiting.
    async fn captured_candidates(
        &self,
        resolved: &super::ResolvedWorkspace,
        params: SearchParams,
        answer: rift_server::StoreAnswer,
        references: rift_server::EngineReferences,
    ) -> Result<CapturedCandidates, ToolFailure> {
        resolved
            .published
            .configuration
            .accepted_for_tool(wire::ErrorPhase::Read)?;
        let reads = Arc::clone(&resolved.published.reads);
        if let Some(history) = &self.history {
            reads.attach_history_store(history.stored());
        }
        let read = CandidateRead {
            reads,
            params,
            answer,
            references,
            #[cfg(test)]
            asks: SEARCH_ASKS.try_with(Arc::clone).ok(),
        };
        // Files the request forces in are parsed first, on the threads of the read lane.
        let paths = read.params.paths.as_ref();
        let forced = paths.is_some_and(|paths| !paths.force_include.is_empty());
        let long = if forced || !is_long(read.answer.longest_input()) {
            let step = move |awaited: &tokio_util::sync::CancellationToken| {
                let matches = read.matches()?;
                if is_long(read.answer.longest_input().max(matches.names())) {
                    return Ok(Err(Box::new((read, Some(matches)))));
                }
                read.hits(Some(matches), || awaited.is_cancelled()).map(Ok)
            };
            let lane = &self.lanes.read;
            let answer = lane.run_while_awaited("current workspace read", step).await;
            match answer.map_err(read_failure)? {
                Ok(captured) => return Ok(captured),
                Err(long) => long,
            }
        } else {
            Box::new((read, None))
        };
        self.lanes
            .run_graph_query("large search hits", move |cancellation| {
                let (read, matches) = *long;
                read.hits(matches, || cancellation.is_cancelled())
            })
            .await
            .map_err(read_failure)
    }

    /// Only the first request can capture a project. Every later range reads that view.
    pub(super) async fn search_candidates_call(
        &self,
        request: CallToolRequestParams,
        operation: &rift_tracing::Span,
    ) -> Result<CallToolResponse, rmcp::ErrorData> {
        match self.search_candidates_part(request).await {
            Ok(result) => Ok(result.into()),
            Err(failure) => {
                if let ToolFailure::Registered(error, _) = &failure {
                    operation.record("error.type", error.registered().slug().as_str());
                }
                failure.into_call_tool_result()
            }
        }
    }

    async fn search_candidates_part(
        &self,
        request: CallToolRequestParams,
    ) -> Result<CallToolResult, ToolFailure> {
        let SearchCandidateRequest {
            params,
            view,
            offset,
        } = match candidate_request(request)? {
            CandidateCall::Read(request) => *request,
            CandidateCall::Release { release } => {
                self.candidate_responses.finish(&release);
                return Ok(CallToolResult::success(Vec::new()));
            }
        };
        let view = match view {
            Some(view) => view,
            None if offset != 0 => {
                return Err(unavailable("a later part requires the captured view"));
            }
            None => {
                Box::pin(self.capture_candidates(&params, None, true))
                    .await?
                    .view
            }
        };
        let result = self.saved_candidates(&params, &view, SystemTime::now(), |bytes, root| {
            candidate_part(&view, offset, bytes, ANSWER_BYTES_MAX, root).map_err(read_failure)
        })?;
        match result {
            Ok((part, last)) => {
                if last || crate::blocking::request_cancelled() {
                    self.candidate_responses.finish(&view);
                }
                Ok(part)
            }
            Err(reason) => {
                let answer = rift_protocol::search_read::SearchUnavailable::Unavailable {
                    reason,
                    view: Some(view),
                    warnings: Vec::new(),
                };
                let result = structured_result(&answer).map_err(read_failure)?;
                bounded_hits(&result, ANSWER_BYTES_MAX, "the project").map_err(read_failure)?;
                Ok(result)
            }
        }
    }

    #[cfg(test)]
    async fn search_candidates_request(
        &self,
        request: CallToolRequestParams,
    ) -> Result<SearchCandidateResult, ToolFailure> {
        let requested: SearchCandidateRequest = candidate_request(request)?;
        Box::pin(self.search_candidates_over(&requested.params, requested.view.as_ref(), None))
            .await
    }

    /// Reads the publication `compared` when the caller already compared the tree.
    async fn search_candidates_over(
        &self,
        params: &SearchParams,
        view: Option<&CapturedView>,
        compared: Option<&super::ResolvedWorkspace>,
    ) -> Result<SearchCandidateResult, ToolFailure> {
        refuse_late_search(search_deadline()).map_err(read_failure)?;
        if let Some(view) = view {
            return self.held_candidates(params, view, SystemTime::now());
        }
        let response = self.capture_candidates(params, compared, false).await?;
        Ok(SearchCandidateResult::Captured(response))
    }

    /// The proxy must be able to read every part. A local query can use the
    /// captured hits directly even if a later page would find them released.
    async fn capture_candidates(
        &self,
        params: &SearchParams,
        compared: Option<&super::ResolvedWorkspace>,
        require_retention: bool,
    ) -> Result<Box<SearchCandidateResponse>, ToolFailure> {
        self.local_views
            .get()
            .ok_or_else(|| unavailable("retained read material is unavailable"))?;
        validate_candidate_query(params)?;
        let compared = compared.filter(|_| params.scope.is_project());
        let (resolved, ranking, references, deadline) =
            self.current_search_inputs(params, compared).await?;
        let captured =
            self.captured_candidates(&resolved, params.clone(), ranking.answer, references);
        let (mut inputs, mut material) = Box::pin(captured).await?;
        inputs.warnings.extend(ranking.warnings);
        if params.scope == rift_protocol::read::SearchScope::Global {
            inputs.precise.clear();
            inputs.broad.clear();
        }
        let (mut global, global_warnings) = self
            .package_candidate_pool(&resolved, params, deadline)
            .await?;
        inputs.warnings.extend(global_warnings);
        if require_retention {
            crate::output::record_warnings(&mut inputs.warnings);
            if let Some(pool) = &mut global {
                crate::output::record_warnings(&mut pool.inputs.warnings);
            }
        }
        let configuration = resolved.published.configuration.search_configuration();
        let root = material
            .root()
            .to_str()
            .ok_or_else(|| unavailable("project root is not UTF-8"))?
            .to_owned();
        let namespace = material.namespace().clone();
        let revision = resolved
            .published
            .reads
            .served_revision()
            .map_err(read_failure)?;
        let text_revision = resolved
            .published
            .reads
            .text_revision()
            .map_err(read_failure)?;
        let limits = rift_server::RetainedViewLimits::for_server(
            &configuration.query,
            self.lanes.memory.limit(),
        );
        let transfer = require_retention.then(|| {
            let lease = Arc::new(());
            material.hold_during_transfer(&lease);
            CandidateTransfer {
                _lease: lease,
                deadline: deadline.at(),
            }
        });
        let params = params.clone();
        let large = large_inputs(&inputs)
            || global
                .as_ref()
                .is_some_and(|pool| large_inputs(&pool.inputs));
        let local = Arc::clone(&self.local_views);
        let responses = Arc::clone(&self.candidate_responses);
        // The worker needs the request runtime to arm the saved transfer's expiry timer.
        let runtime = tokio::runtime::Handle::current();
        self.candidate_step("encode search hits", large, move |proceed| {
            let _entered = runtime.enter();
            let mut response = None;
            let views = local
                .get()
                .expect("local views were checked before capture");
            views.capture_with(material, limits, |view| {
                let answer = SearchCandidateResponse {
                    text_revision: Some(text_revision.clone()),
                    root,
                    namespace,
                    view: view.clone(),
                    revision: Some(revision),
                    inputs,
                    ranking: configuration.ranking,
                    global,
                };
                proceed()?;
                if !Self::save_candidates(&responses, &params, &answer, limits, transfer)?
                    && require_retention
                {
                    return errors::mcp::search_hits_too_large()
                        .limit(limits.bytes_max())
                        .searched(format!("the project at `{}`", answer.root))
                        .fail();
                }
                response = Some(answer);
                Ok(true)
            })?;
            response
                .map(Box::new)
                .ok_or_else(|| errors::core::server_memory_limit().error())
        })
        .await
    }

    async fn package_candidate_pool(
        &self,
        resolved: &super::ResolvedWorkspace,
        params: &SearchParams,
        deadline: super::RequestDeadline,
    ) -> Result<
        (
            Option<crate::global::candidates::SearchCandidatePool>,
            Vec<rift_protocol::read::ReadWarning>,
        ),
        ToolFailure,
    > {
        if params.target == rift_protocol::read::SearchParamsTarget::File
            || params.scope.is_project()
        {
            return Ok((None, Vec::new()));
        }
        let query = params
            .query
            .as_deref()
            .ok_or_else(|| unavailable("search query is required"))?;
        let query = rift_ranking::ParsedQuery::parse(query).map_err(read_failure)?;
        let configuration = resolved.published.configuration.global_configuration();
        let context = crate::global::ReadContext::accepted(
            &resolved.published.reads,
            &params.scope,
            params.revision.as_ref(),
            &params.packages,
            &configuration.registries,
        )
        .map_err(read_failure)?;
        let (route, mut captured) = self
            .global_read(
                deadline,
                &configuration,
                &context,
                |client, packages| async move {
                    crate::global::captured_package_search(&client, params, &query, &packages).await
                },
            )
            .await?;
        captured.candidates.warnings.extend(route.warnings());
        let warnings = std::mem::take(&mut captured.candidates.warnings);
        let pool = crate::global::candidates::package_candidate_pool(
            params,
            configuration.endpoint,
            captured,
        )
        .map_err(read_failure)?;
        Ok((pool, warnings))
    }

    /// Store the selection separately so a range read need not decode all the hits.
    fn save_candidates(
        responses: &Arc<CandidateResponses>,
        params: &SearchParams,
        response: &SearchCandidateResponse,
        limits: RetainedViewLimits,
        transfer: Option<CandidateTransfer>,
    ) -> Result<bool, RiftError> {
        let id = response.view.id.as_str().to_owned();
        let expires = crate::proxy::captured_expiry(&response.view)?;
        let context = SavedContext {
            params: crate::proxy::normalized_params(params),
            view: response.view.clone(),
            root: response.root.clone(),
            namespace: response.namespace.clone(),
        };
        let encoded =
            crate::proxy::encode_bounded(&context, limits.bytes_max()).and_then(|context| {
                let remaining = limits.bytes_max().saturating_sub(context.capacity());
                crate::proxy::encode_bounded(response, remaining).map(|bytes| (context, bytes))
            });
        match encoded {
            Ok((context, bytes)) => {
                responses.save_bytes(id, expires, context, bytes, limits, transfer)
            }
            Err(source) if source.is_io() => {
                responses.leave_out(id, limits);
                Ok(false)
            }
            Err(source) => errors::mcp::answer_structure_failed().source(source).fail(),
        }
    }

    fn held_candidates(
        &self,
        params: &SearchParams,
        view: &CapturedView,
        now: SystemTime,
    ) -> Result<SearchCandidateResult, ToolFailure> {
        let saved = self.saved_candidates(params, view, now, decode_candidates)?;
        Ok(match saved {
            Ok(response) => SearchCandidateResult::Captured(response),
            Err(reason) => SearchCandidateResult::Unavailable(
                rift_protocol::search_read::SearchUnavailable::Unavailable {
                    reason,
                    view: Some(view.clone()),
                    warnings: Vec::new(),
                },
            ),
        })
    }

    fn saved_candidates<T>(
        &self,
        params: &SearchParams,
        view: &CapturedView,
        now: SystemTime,
        read: impl FnOnce(&[u8], &str) -> Result<T, ToolFailure>,
    ) -> Result<Result<T, rift_protocol::symbol_read::SymbolUnavailableReason>, ToolFailure> {
        use rift_protocol::symbol_read::SymbolUnavailableReason;
        let held = self.candidate_responses.read_used_at(
            view.id.as_str(),
            now,
            |row| -> Result<_, ToolFailure> {
                let saved = serde_json::from_slice::<SavedContext>(&row.context)
                    .map_err(transport_failure)?;
                if saved.params != crate::proxy::normalized_params(params) || &saved.view != view {
                    return Ok(Err(SymbolUnavailableReason::ViewContext));
                }
                let value = read(&row.bytes, &saved.root)?;
                Ok(Ok((saved, value)))
            },
        );
        let Some(held) = held else {
            let expired = crate::proxy::captured_expiry(view).map_err(read_failure)? <= now;
            return Ok(Err(if expired {
                SymbolUnavailableReason::ViewExpired
            } else {
                self.candidate_responses.missing_reason(view.id.as_str())
            }));
        };
        let (saved, value) = match held? {
            Ok(found) => found,
            Err(reason) => return Ok(Err(reason)),
        };
        // capture_with holds the view lock while saving. Release the row lock before
        // asking the view store to check the selection.
        let views = self
            .local_views
            .get()
            .ok_or_else(|| unavailable("retained read material is unavailable"))?;
        Ok(
            match views.captured_view_at(
                &view.id,
                std::path::Path::new(&saved.root),
                &saved.namespace,
                now,
            ) {
                Ok(accepted) if &accepted == view => Ok(value),
                Ok(_) => Err(SymbolUnavailableReason::ViewContext),
                Err(reason) => Err(reason),
            },
        )
    }
}

fn decode_candidates(
    bytes: &[u8],
    _root: &str,
) -> Result<Box<SearchCandidateResponse>, ToolFailure> {
    serde_json::from_slice(bytes).map_err(transport_failure)
}

fn candidate_request<T: serde::de::DeserializeOwned>(
    request: CallToolRequestParams,
) -> Result<T, ToolFailure> {
    let arguments = request.arguments.unwrap_or_default();
    crate::proxy::encode_bounded(&arguments, CANDIDATE_BYTES_MAX).map_err(transport_failure)?;
    serde_json::from_value(arguments.into()).map_err(|error| {
        errors::mcp::parameter_invalid()
            .tool("search_candidates")
            .field("arguments")
            .accepted(error.to_string())
            .mcp()
            .tool_failure(wire::ErrorPhase::Read)
    })
}

impl RiftMcp {
    /// What `context` reads, resolved against the repository of this server: the commit its
    /// `revision` names, resolved inside the worktree the context names as Git resolves it so
    /// `HEAD` is that worktree's own, and the context the answer names. No context reads the
    /// live files of the only checkout; a repository with several refuses such a call first.
    ///
    /// # Errors
    /// Returns the refusal of [`crate::context::resolve_context`], such as a history refusal
    /// for a revision that names no commit.
    pub(in crate::server) async fn call_context(
        &self,
        context: Option<&rift_protocol::context::ReadContext>,
    ) -> Result<
        (
            Option<rift_protocol::revision::Revision>,
            rift_protocol::context::AnswerContext,
        ),
        RiftError,
    > {
        let (commit, answer, _) = self.call_context_worktree(context, false).await?;
        Ok((commit, answer))
    }

    /// [`Self::call_context`], with the folder of the worktree the context selects.
    pub(in crate::server) async fn call_context_worktree(
        &self,
        context: Option<&rift_protocol::context::ReadContext>,
        sources: bool,
    ) -> Result<
        (
            Option<rift_protocol::revision::Revision>,
            rift_protocol::context::AnswerContext,
            std::path::PathBuf,
        ),
        RiftError,
    > {
        let root = self.root.clone();
        let context = context.cloned().unwrap_or_default();
        let revisions = crate::context::QueryRevisions::current();
        let resolved = self
            .lanes
            .read
            .run("context resolution", move || {
                if sources {
                    revisions.resolve_sources(&root, &context)
                } else {
                    revisions.resolve(&root, &context)
                }
            })
            .await?;
        let commit = match resolved.reads() {
            crate::context::ContextReads::Commit(named) => Some(
                rift_protocol::revision::Revision::commit(&named.revision().commit_id())?,
            ),
            crate::context::ContextReads::Staged { .. } => {
                Some(rift_protocol::revision::Revision::staged())
            }
            crate::context::ContextReads::Live => None,
        };
        Ok((
            commit,
            resolved.answer(),
            resolved.worktree().root().to_path_buf(),
        ))
    }
}

/// `failure` with a refused source selection naming the worktree and revision the call read:
/// the source is the one the caller sent, and the context is what the call selected.
pub(in crate::server) fn naming_context(
    failure: ToolFailure,
    operation: &str,
    symbols: &rift_protocol::symbol_read::SymbolFqdns,
    source: Option<&rift_protocol::identity::SourceAddress>,
    context: &rift_protocol::context::AnswerContext,
) -> ToolFailure {
    let (ToolFailure::Registered(refused, _), Some(source)) = (&failure, source) else {
        return failure;
    };
    if refused.registered().slug() != errors::server::read_selection::SLUG {
        return failure;
    }
    read_failure(
        errors::server::read_selection()
            .operation(operation)
            .detail(format!(
                "source {} is not a source of {} in context {context}",
                rift_core::excerpt(source.as_str()),
                named_symbols(symbols)
            ))
            .error(),
    )
}

/// The first `REFUSED_SYMBOLS_NAMED_MAX` of `symbols`, each shortened, and how many follow.
fn named_symbols(symbols: &rift_protocol::symbol_read::SymbolFqdns) -> String {
    let mut symbols = symbols.iter();
    let named: Vec<_> = symbols
        .by_ref()
        .take(REFUSED_SYMBOLS_NAMED_MAX)
        .map(|symbol| rift_core::excerpt(symbol.as_str()))
        .collect();
    let named = named.join(", ");
    match symbols.count() {
        0 => named,
        remaining => format!("{named} and {remaining} more"),
    }
}

pub(in crate::server) fn read_failure(error: RiftError) -> ToolFailure {
    error.mcp().tool_failure(wire::ErrorPhase::Read)
}

fn transport_failure(source: serde_json::Error) -> ToolFailure {
    read_failure(errors::mcp::forward_failed().source(source).error())
}

fn unavailable(detail: &str) -> ToolFailure {
    read_failure(
        errors::server::read_unavailable()
            .operation("search_candidates")
            .detail(detail)
            .error(),
    )
}

#[cfg(test)]
mod captured_search_startup_tests {
    use super::{RiftMcp, SearchCandidateRequest, SearchCandidateResult, SearchParams};
    use rmcp::model::CallToolRequestParams;

    #[tokio::test]
    async fn direct_search_keeps_original_capture_after_source_changes()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let directory = tempfile::tempdir()?;
        super::super::hermetic_workspace(directory.path(), "")?;
        std::fs::write(
            directory.path().join("Cargo.toml"),
            "[package]\nname='captured_fixture'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
        )?;
        std::fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let root = directory.path().canonicalize()?;
        let server =
            RiftMcp::build_settled(&root, super::super::WorkspaceIndexLimits::default()).await?;
        let mut params: SearchParams = serde_json::from_value(serde_json::json!({
            "query": "beacon", "scope": "local", "include": {"source": true}
        }))?;
        let initial = server
            .graph_search(params.clone())
            .await
            .map_err(|failure| format!("{failure:?}"))?
            .0;
        let rift_protocol::search_read::SearchReadResult::Results(initial) = initial else {
            return Err("initial search must return captured results".into());
        };
        assert!(!initial.results.is_empty());
        let view = initial
            .view
            .clone()
            .ok_or("initial search must issue a view")?;
        std::fs::write(directory.path().join("lib.rs"), "pub fn replacement() {}\n")?;
        params.view = Some(view.id.clone());
        let later = server
            .graph_search(params.clone())
            .await
            .map_err(|failure| format!("{failure:?}"))?
            .0;
        let rift_protocol::search_read::SearchReadResult::Results(later) = later else {
            return Err("held search must return original results".into());
        };
        assert_eq!(later, initial);
        params.page = 2;
        let page = server
            .graph_search(params.clone())
            .await
            .map_err(|failure| format!("{failure:?}"))?
            .0;
        let rift_protocol::search_read::SearchReadResult::Results(page) = page else {
            return Err("empty later page must keep capture".into());
        };
        assert!(page.results.is_empty());
        assert_eq!(page.view.as_ref(), Some(&view));
        params.query = Some("replacement".to_owned());
        assert!(matches!(
            server
                .graph_search(params)
                .await
                .map_err(|failure| format!("{failure:?}"))?
                .0,
            rift_protocol::search_read::SearchReadResult::Unavailable(
                rift_protocol::search_read::SearchUnavailable::Unavailable {
                    reason: rift_protocol::symbol_read::SymbolUnavailableReason::ViewContext,
                    ..
                }
            )
        ));
        Ok(())
    }

    /// The store holds the rows of one search, so the second search releases those of the
    /// first before its caller has the answer.
    #[tokio::test]
    async fn a_search_answers_when_another_one_releases_its_rows()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        use rift_protocol::context::PublicationAgreement;
        use rift_protocol::search_read::SearchReadResult;
        use rift_protocol::symbol_read::SymbolUnavailableReason;

        let directory = tempfile::tempdir()?;
        super::super::hermetic_workspace(directory.path(), "[search.query]\nretained_views = 1\n")?;
        std::fs::write(
            directory.path().join("Cargo.toml"),
            "[package]\nname='captured_fixture'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
        )?;
        std::fs::write(
            directory.path().join("lib.rs"),
            "pub fn beacon() {}\npub fn lantern() {}\n",
        )?;
        let root = directory.path().canonicalize()?;
        let server =
            RiftMcp::build_settled(&root, super::super::WorkspaceIndexLimits::default()).await?;
        let mut answers = Vec::new();
        for query in ["beacon", "lantern"] {
            let params: SearchParams =
                serde_json::from_value(serde_json::json!({"query": query, "scope": "local"}))?;
            let answer = server
                .captured_query(&params, rift_server::SearchRows::Page, None)
                .await
                .map_err(|failure| format!("{failure:?}"))?
                .ok_or("ranked text is captured")?;
            answers.push(answer);
        }
        let mut views = Vec::new();
        for (answer, publication) in answers {
            let SearchReadResult::Results(page) = answer else {
                return Err("each search must answer its hits".into());
            };
            assert!(!page.results.is_empty());
            assert!(matches!(publication, PublicationAgreement::Unread));
            views.push(page.view.ok_or("a captured search names its view")?);
        }
        assert_eq!(
            server
                .candidate_responses
                .missing_reason(views[0].id.as_str()),
            SymbolUnavailableReason::ViewExpired,
            "the second search released the rows of the first"
        );
        Ok(())
    }

    /// A query without time left ends before its search keeps the hits, before it merges hits
    /// kept earlier, and before it compares the tree again. The refusal says that the query
    /// took too long.
    #[tokio::test]
    async fn a_search_of_a_query_without_time_left_ends_before_its_next_step()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        use std::time::Duration;

        use rift_error::errors;
        use rift_protocol::search_read::SearchReadResult;
        use rift_server::SearchRows;

        use super::super::{LIST_DEADLINE, RequestDeadline, ToolFailure};

        let directory = tempfile::tempdir()?;
        super::super::hermetic_workspace(directory.path(), "")?;
        std::fs::write(
            directory.path().join("Cargo.toml"),
            "[package]\nname='captured_fixture'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
        )?;
        std::fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let root = directory.path().canonicalize()?;
        let server =
            RiftMcp::build_settled(&root, super::super::WorkspaceIndexLimits::default()).await?;
        let mut params: SearchParams =
            serde_json::from_value(serde_json::json!({"query": "beacon", "scope": "local"}))?;
        let enough = RequestDeadline::starting(Duration::from_secs(30));
        let compared = server
            .search_workspace(&params, enough)
            .await
            .map_err(|failure| format!("{failure:?}"))?;
        let rows = SearchRows::Every;
        let (answer, _) = server
            .captured_query(&params, rows, Some(&compared))
            .await
            .map_err(|failure| format!("{failure:?}"))?
            .ok_or("ranked text is captured")?;
        let SearchReadResult::Results(page) = answer else {
            return Err("a search with time left must answer its hits".into());
        };
        assert!(!page.results.is_empty());

        assert_eq!(
            server
                .candidate_responses
                .worker_steps
                .load(std::sync::atomic::Ordering::Relaxed),
            2,
            "encoding and merging must both run on workers"
        );
        let spent = RequestDeadline::starting(Duration::ZERO);
        let keep = Box::pin(server.search_candidates_over(&params, None, Some(&compared)));
        let kept = LIST_DEADLINE.scope(spent, keep).await.map(drop);
        params.view = Some(page.view.ok_or("a captured search names its view")?.id);
        let merge = Box::pin(server.captured_query(&params, rows, Some(&compared)));
        let merged = LIST_DEADLINE.scope(spent, merge).await.map(drop);
        let matched = server
            .searched_tree_matches(&compared, spent)
            .await
            .map(drop);
        for (step, outcome) in [("keep", kept), ("merge", merged), ("compare", matched)] {
            let Err(ToolFailure::Registered(error, _)) = &outcome else {
                return Err(format!("{step}: a late search must be refused: {outcome:?}").into());
            };
            assert_eq!(
                error.registered().slug(),
                errors::search::query_deadline_exceeded::SLUG,
                "{step}"
            );
        }
        Ok(())
    }

    /// A query reads every hit of a ranked search at once, so no later page has to come from
    /// the retained rows.
    #[tokio::test]
    async fn a_query_reads_every_hit_of_a_ranked_search_at_once()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        use rift_protocol::search_read::SearchReadResult;
        use rift_server::SearchRows;

        let directory = tempfile::tempdir()?;
        super::super::hermetic_workspace(directory.path(), "")?;
        std::fs::write(
            directory.path().join("Cargo.toml"),
            "[package]\nname='captured_fixture'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
        )?;
        std::fs::write(
            directory.path().join("lib.rs"),
            "pub fn beacon_first() {}\npub fn beacon_second() {}\n",
        )?;
        let root = directory.path().canonicalize()?;
        let server =
            RiftMcp::build_settled(&root, super::super::WorkspaceIndexLimits::default()).await?;
        let params: SearchParams = serde_json::from_value(serde_json::json!({
            "query": "beacon", "scope": "local", "target": "symbol", "max_results": 1
        }))?;
        for (rows, held, pages) in [(SearchRows::Page, 1, 2), (SearchRows::Every, 2, 1)] {
            let (answer, _) = server
                .graph_search_over(params.clone(), rows, None)
                .await
                .map_err(|failure| format!("{failure:?}"))?;
            let SearchReadResult::Results(page) = answer else {
                return Err("the search must answer its hits".into());
            };
            assert_eq!(page.results.len(), held, "{rows:?}");
            assert_eq!(page.pagination.pages, pages, "{rows:?}");
        }
        Ok(())
    }

    /// A server over `files` files of four functions `beacon_<file>_<serial>` each. The
    /// documentation of a function takes 512 KiB in an encoded hit.
    async fn documented_server(
        directory: &std::path::Path,
        files: usize,
        configuration: &str,
    ) -> Result<RiftMcp, Box<dyn std::error::Error + Send + Sync>> {
        super::super::hermetic_workspace(directory, configuration)?;
        std::fs::write(
            directory.join("Cargo.toml"),
            "[package]\nname='captured_fixture'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
        )?;
        // A tab takes two bytes in an encoded hit and is no word to search for.
        let documentation = format!("Lights{}up.", "\t".repeat(256 << 10));
        let mut modules = Vec::new();
        for file in 0..files {
            modules.push(format!("mod part_{file};\n"));
            let declarations: Vec<_> = (0..4)
                .map(|serial| {
                    format!("/// {documentation}\npub fn beacon_{file}_{serial}() {{}}\n")
                })
                .collect();
            let path = directory.join(format!("part_{file}.rs"));
            std::fs::write(path, declarations.concat())?;
        }
        std::fs::write(directory.join("lib.rs"), modules.concat())?;
        let root = directory.canonicalize()?;
        let limits = super::super::WorkspaceIndexLimits::default();
        let server = RiftMcp::build_settled(&root, limits).await?;
        server.search_index_ready().await?;
        Ok(server)
    }

    type TransferResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    #[tokio::test]
    async fn ranked_workers_use_the_search_deadline_after_the_index_is_ready() -> TransferResult {
        use crate::server::{LIST_DEADLINE, REQUEST_TIME, RequestDeadline, RequestTime, ToolTime};
        use std::time::Duration;

        let directory = tempfile::tempdir()?;
        let server = documented_server(directory.path(), 0, "").await?;
        // The index finished in time. Its deadline has since passed, but the
        // request still has its search budget for encoding and merging hits.
        let index = RequestDeadline::starting(Duration::ZERO);
        let budget = Duration::from_secs(10);
        let (ready, _receiver) =
            tokio::sync::watch::channel(Some(RequestDeadline::starting(budget)));
        let time = RequestTime {
            index,
            opening: std::cell::Cell::new(None),
            preparing: std::cell::Cell::new(None),
            tool: ToolTime::new("search", budget),
            ready,
            unfinished: std::cell::Cell::new(None),
            workers: None,
            held: std::cell::OnceCell::new(),
        };
        let steps = async {
            for large in [false, true] {
                server
                    .candidate_step("merge search hits", large, |proceed| proceed())
                    .await
                    .map_err(|failure| format!("{failure:?}"))?;
            }
            Ok(())
        };
        REQUEST_TIME
            .scope(time, LIST_DEADLINE.scope(index, steps))
            .await
    }

    async fn transfer_call(
        server: &RiftMcp,
        args: serde_json::Value,
    ) -> TransferResult<rmcp::model::CallToolResult> {
        let call = CallToolRequestParams::new("search_candidates")
            .with_arguments(serde_json::from_value(args)?);
        let rmcp::model::CallToolResponse::Complete(result) = server
            .search_candidates_call(call, &rift_tracing::Span::current())
            .await?
        else {
            return Err("expected a complete tool response".into());
        };
        Ok(result)
    }

    fn transfer_start() -> serde_json::Value {
        serde_json::json!({"params":{"query":"beacon","scope":"local","target":"symbol"},"offset":0})
    }

    async fn start_transfer(server: &RiftMcp) -> TransferResult<super::SearchCandidatePart> {
        let result = transfer_call(server, transfer_start()).await?;
        assert_ne!(result.is_error, Some(true), "{:?}", result.content);
        let part: super::SearchCandidatePart =
            serde_json::from_value(result.structured_content.ok_or("first part")?)?;
        assert!(data_encoding::BASE64.decode(part.data.as_bytes())?.len() < part.total);
        Ok(part)
    }

    #[tokio::test]
    async fn ranked_transfer_keeps_its_place_until_the_last_part() -> TransferResult {
        let directory = tempfile::tempdir()?;
        let server =
            documented_server(directory.path(), 7, "[search.query]\nretained_views = 1\n").await?;
        let first = start_transfer(&server).await?;
        let other = transfer_call(&server, transfer_start()).await?;
        assert_eq!(
            other.is_error,
            Some(true),
            "the only place belongs to the transfer"
        );
        let (_, identity) = crate::output::completed_failure(&other).ok_or("slot refusal")?;
        assert_eq!(
            identity,
            rift_error::errors::core::server_memory_limit::SLUG.as_str()
        );
        let mut next = transfer_start();
        let offset = data_encoding::BASE64.decode(first.data.as_bytes())?.len();
        next["offset"] = serde_json::json!(offset);
        next["view"] = serde_json::to_value(&first.view)?;
        let result = transfer_call(&server, next).await?;
        let last: super::SearchCandidatePart =
            serde_json::from_value(result.structured_content.ok_or("last part")?)?;
        assert_eq!(last.view, first.view);
        assert_eq!(last.offset, offset);
        assert_eq!(
            offset + data_encoding::BASE64.decode(last.data.as_bytes())?.len(),
            first.total
        );
        assert_ne!(start_transfer(&server).await?.view, first.view);
        Ok(())
    }

    #[tokio::test]
    async fn ranked_transfer_cancellation_releases_the_response() -> TransferResult {
        let directory = tempfile::tempdir()?;
        let server = documented_server(directory.path(), 7, "").await?;
        let first = start_transfer(&server).await?;
        let result = transfer_call(&server, serde_json::json!({"release":first.view})).await?;
        assert!(
            server
                .candidate_responses
                .bytes
                .lock()
                .expect("rows")
                .is_empty()
        );
        assert_ne!(result.is_error, Some(true));
        Ok(())
    }

    #[tokio::test]
    async fn ranked_transfer_deadline_releases_bytes_while_idle() -> TransferResult {
        use std::time::Duration;
        let directory = tempfile::tempdir()?;
        let server = documented_server(directory.path(), 7, "").await?;
        let wait = Duration::from_secs(60);
        let deadline = super::super::RequestDeadline::starting(wait);
        let first = super::super::LIST_DEADLINE
            .scope(deadline, start_transfer(&server))
            .await?;
        assert!(
            server
                .candidate_responses
                .read_used(first.view.id.as_str(), |_| ())
                .is_some()
        );
        tokio::time::pause();
        tokio::time::advance(wait + Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert!(
            server
                .candidate_responses
                .bytes
                .lock()
                .expect("rows")
                .is_empty()
        );
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn ranked_transfer_expiry_releases_bytes_without_another_request() -> TransferResult {
        use std::time::{Duration, SystemTime};
        let store = std::sync::Arc::new(super::CandidateResponses::default());
        let wait = Duration::from_secs(10);
        assert!(store.save_bytes(
            "claims.one".to_owned(),
            SystemTime::now() + wait,
            Vec::new(),
            vec![1; 1024],
            rift_server::RetainedViewLimits::new(1, 1 << 20),
            None
        )?);
        assert_eq!(store.bytes.lock().expect("rows").len(), 1);
        tokio::time::advance(wait + Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert!(store.bytes.lock().expect("rows").is_empty());
        Ok(())
    }

    /// The project can answer a proxy even when its hits need several messages.
    #[tokio::test]
    async fn ranked_search_sends_hits_larger_than_one_frame()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        use rmcp::model::CallToolResponse;

        let directory = tempfile::tempdir()?;
        let server = documented_server(directory.path(), 9, "").await?;
        let mut request = SearchCandidateRequest {
            offset: 0,
            params: serde_json::from_value(
                serde_json::json!({"query":"beacon","scope":"local","target":"symbol"}),
            )?,
            view: None,
        };
        let mut parts = 0;
        loop {
            let expected = request.view.as_ref().and_then(|view| {
                server
                    .candidate_responses
                    .read_used(view.id.as_str(), |row| row.bytes[request.offset..].to_vec())
            });
            let arguments = serde_json::to_value(&request)?;
            let call = CallToolRequestParams::new("search_candidates")
                .with_arguments(serde_json::from_value(arguments)?);
            let answer = server
                .search_candidates_call(call, &rift_tracing::Span::current())
                .await?;
            let CallToolResponse::Complete(result) = answer else {
                return Err("the search must complete".into());
            };
            assert_ne!(result.is_error, Some(true), "{:?}", result.content);
            assert!(result.content.is_empty(), "the part travels once");
            let mut frame = serde_json::json!({"jsonrpc":"2.0","id":1,"result":result});
            crate::output::result_metadata(&mut frame["result"])?;
            crate::proxy::encode_bounded(&frame, crate::transport::INBOUND_FRAME_BYTES_MAX)?;
            let part: super::SearchCandidatePart =
                serde_json::from_value(result.structured_content.ok_or("part")?)?;
            assert_eq!(request.offset, part.offset);
            assert!(part.total > crate::transport::INBOUND_FRAME_BYTES_MAX);
            if let Some(view) = &request.view {
                assert_eq!(&part.view, view);
            } else {
                request.view = Some(part.view.clone());
                std::fs::write(directory.path().join("lib.rs"), "pub fn replacement() {}")?;
            }
            let bytes = data_encoding::BASE64.decode(part.data.as_bytes())?;
            assert!(!bytes.is_empty());
            request.offset += bytes.len();
            if let Some(expected) = expected {
                assert_eq!(request.offset + expected.len() - bytes.len(), part.total);
                assert_eq!(&expected[..bytes.len()], bytes);
            } else {
                assert!(
                    server
                        .candidate_responses
                        .read_used(part.view.id.as_str(), |row| {
                            row.bytes.len() == part.total && row.bytes[..request.offset] == bytes
                        })
                        .ok_or("retained response")?
                );
            }
            parts += 1;
            if request.offset == part.total {
                break;
            }
        }
        assert!(parts > 1);
        assert_eq!(
            server.candidate_responses.bytes.lock().expect("rows").len(),
            0
        );
        Ok(())
    }

    /// The encoded hits of one word pass the byte bound of the retained rows. A query counts
    /// all of them and selects one, and only a later read of their view finds them gone.
    #[tokio::test]
    async fn a_query_answers_hits_past_the_byte_bound_of_the_retained_rows()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        use rift_protocol::query::{QueryAnswer, QueryParams, QueryReadResult, RdfTerm};
        use rift_protocol::search_read::{SearchReadResult, SearchUnavailable};
        use rift_protocol::symbol_read::SymbolUnavailableReason;
        use rift_server::SearchRows;

        const FILES: usize = 9;
        const HITS: usize = FILES * 4;

        let directory = tempfile::tempdir()?;
        let mut server = documented_server(directory.path(), FILES, "").await?;
        server.lanes.memory =
            std::sync::Arc::new(crate::memory::MemoryBudget::new(16 << 20).with_usage(|| 0));

        let arguments = serde_json::json!({
            "offset": 0, "params": {"query":"beacon","scope":"local","target":"symbol"}
        });
        let call = CallToolRequestParams::new("search_candidates")
            .with_arguments(serde_json::from_value(arguments)?);
        let rmcp::model::CallToolResponse::Complete(refused) = server
            .search_candidates_call(call, &rift_tracing::Span::current())
            .await?
        else {
            return Err("the search must complete".into());
        };
        let (error, identity) =
            crate::output::completed_failure(&refused).ok_or("project budget refusal")?;
        assert_eq!(
            identity,
            rift_error::errors::mcp::search_hits_too_large::SLUG.as_str()
        );
        assert_eq!(error.retry, super::wire::RetryDirective::Never);
        let root = directory.path().canonicalize()?;
        assert!(
            error.message.contains(root.to_str().ok_or("project root")?),
            "{}",
            error.message
        );
        let mut params: SearchParams = serde_json::from_value(serde_json::json!({
            "query": "beacon", "scope": "local", "target": "symbol"
        }))?;
        let (answer, _) = server
            .graph_search_over(params.clone(), SearchRows::Every, None)
            .await
            .map_err(|failure| format!("{failure:?}"))?;
        let SearchReadResult::Results(page) = answer else {
            return Err("the search must answer its hits".into());
        };
        assert_eq!(page.results.len(), HITS);
        assert!(
            crate::proxy::encode_bounded(&page.results, super::CANDIDATE_BYTES_MAX).is_err(),
            "the hits of the fixture pass the bound"
        );
        params.view = Some(page.view.ok_or("a captured search names its view")?.id);
        let (later, _) = server
            .graph_search_over(params, SearchRows::Every, None)
            .await
            .map_err(|failure| format!("{failure:?}"))?;
        assert!(matches!(
            later,
            SearchReadResult::Unavailable(SearchUnavailable::Unavailable {
                reason: SymbolUnavailableReason::ViewExpired,
                ..
            })
        ));

        let service = "{ SERVICE :search { ?hit :query 'beacon'; :scope 'local'; \
             :target 'symbol' } }";
        let mut answers = Vec::new();
        for query in [
            format!("SELECT (COUNT(*) AS ?n) {service}"),
            format!("SELECT ?hit {service} LIMIT 1"),
        ] {
            let output = server
                .graph_query(QueryParams {
                    query,
                    max_results: 10,
                    ..QueryParams::default()
                })
                .await
                .map_err(|failure| format!("{failure:?}"))?
                .0;
            let QueryReadResult::Results(result) = output.result else {
                return Err(format!("expected rows, received {:?}", output.result).into());
            };
            let QueryAnswer::Bindings { bindings, .. } = result.answer else {
                return Err("a SELECT answers bindings".into());
            };
            assert_eq!(bindings.len(), 1);
            answers.push(bindings);
        }
        assert!(
            matches!(
                answers[0][0].get("n"),
                Some(RdfTerm::Literal { value, .. }) if *value == HITS.to_string()
            ),
            "{:?}",
            answers[0]
        );
        assert!(answers[1][0].contains_key("hit"), "{:?}", answers[1]);
        Ok(())
    }

    #[tokio::test]
    async fn captured_search_empty_inputs_keep_original_view_and_request_context()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let directory = tempfile::tempdir()?;
        super::super::hermetic_workspace(directory.path(), "")?;
        std::fs::write(
            directory.path().join("Cargo.toml"),
            "[package]\nname='captured_fixture'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
        )?;
        std::fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let root = directory.path().canonicalize()?;
        let server =
            RiftMcp::build_settled(&root, super::super::WorkspaceIndexLimits::default()).await?;
        let params: SearchParams = serde_json::from_value(serde_json::json!({
            "query": "captured_nonexistent_symbol_329b", "scope": "local",
            "paths": {"include": ["missing.rs"]}
        }))?;
        let request = serde_json::to_value(SearchCandidateRequest {
            offset: 0,
            params: params.clone(),
            view: None,
        })?
        .as_object()
        .ok_or("candidate arguments must be an object")?
        .clone();
        let captured = server
            .search_candidates_request(
                CallToolRequestParams::new("search_candidates").with_arguments(request),
            )
            .await
            .map_err(|failure| format!("{failure:?}"))?;
        let SearchCandidateResult::Captured(captured) = captured else {
            return Err("settled candidate read must capture results".into());
        };
        assert!(
            captured
                .inputs
                .precise
                .iter()
                .all(|input| input.order.is_empty())
        );
        assert!(
            captured
                .inputs
                .broad
                .iter()
                .all(|input| input.order.is_empty())
        );
        assert_eq!(std::path::Path::new(&captured.root), server.root);
        let authority = server
            .local_views
            .get()
            .ok_or("startup must initialize local views")?;
        let selected = authority
            .captured_view(captured.view.id.as_str(), &server.root, &captured.namespace)?
            .map_err(|reason| format!("{reason:?}"))?;
        assert_eq!(selected, captured.view);
        let now = std::time::SystemTime::now();
        let continued = server
            .saved_candidates(&params, &selected, now, super::decode_candidates)
            .map_err(|failure| format!("{failure:?}"))?
            .map_err(|reason| format!("{reason:?}"))?;
        assert_eq!(continued.view, selected);
        let mut changed = params;
        changed.query = Some("beacon".to_owned());
        assert_eq!(
            server
                .saved_candidates(&changed, &selected, now, super::decode_candidates)
                .map_err(|failure| format!("{failure:?}"))?
                .err(),
            Some(rift_protocol::symbol_read::SymbolUnavailableReason::ViewContext)
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn captured_search_continuation_keeps_startup_root_after_symlink_changes()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let directory = tempfile::tempdir()?;
        let first = directory.path().join("first");
        let second = directory.path().join("second");
        let link = directory.path().join("project");
        for root in [&first, &second] {
            std::fs::create_dir(root)?;
            super::super::hermetic_workspace(root, "")?;
            std::fs::write(
                root.join("Cargo.toml"),
                "[package]\nname='captured_fixture'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
            )?;
        }
        std::fs::write(first.join("lib.rs"), "pub fn beacon() {}\n")?;
        std::fs::write(second.join("lib.rs"), "pub fn replacement() {}\n")?;
        std::os::unix::fs::symlink(&first, &link)?;
        let server =
            RiftMcp::build_settled(&link, super::super::WorkspaceIndexLimits::default()).await?;
        assert_eq!(server.root, link, "engine root retains caller spelling");
        let params: SearchParams =
            serde_json::from_value(serde_json::json!({"query":"beacon","scope":"local"}))?;
        let arguments = serde_json::to_value(SearchCandidateRequest {
            offset: 0,
            params: params.clone(),
            view: None,
        })?
        .as_object()
        .ok_or("candidate arguments must be an object")?
        .clone();
        let captured = server
            .search_candidates_request(
                CallToolRequestParams::new("search_candidates").with_arguments(arguments),
            )
            .await
            .map_err(|failure| format!("{failure:?}"))?;
        let SearchCandidateResult::Captured(captured) = captured else {
            return Err("settled candidate read must capture results".into());
        };
        let original_root = first.canonicalize()?;
        assert_eq!(std::path::Path::new(&captured.root), original_root);
        std::fs::remove_file(&link)?;
        std::os::unix::fs::symlink(&second, &link)?;
        assert_ne!(link.canonicalize()?, original_root);
        let arguments = serde_json::to_value(SearchCandidateRequest {
            offset: 0,
            params,
            view: Some(captured.view.clone()),
        })?
        .as_object()
        .ok_or("candidate arguments must be an object")?
        .clone();
        let continued = server
            .search_candidates_request(
                CallToolRequestParams::new("search_candidates").with_arguments(arguments),
            )
            .await
            .map_err(|failure| format!("{failure:?}"))?;
        let SearchCandidateResult::Captured(continued) = continued else {
            return Err("settled candidate read must capture results".into());
        };
        assert_eq!(continued.view, captured.view);
        assert_eq!(continued.root, captured.root);
        assert_eq!(continued.namespace, captured.namespace);
        let authority = server.local_views.get().ok_or("captured authority")?;
        let foreign = authority.captured_view(
            captured.view.id.as_str(),
            &second.canonicalize()?,
            &captured.namespace,
        )?;
        assert_eq!(
            foreign,
            Err(rift_protocol::symbol_read::SymbolUnavailableReason::ViewContext)
        );
        Ok(())
    }
}

impl CandidateResponses {
    /// Admit a capture under both bounds. Only rows outside a transfer can
    /// make room for a new answer.
    fn save_bytes(
        self: &Arc<Self>,
        id: String,
        expires: SystemTime,
        context: Vec<u8>,
        encoded: Vec<u8>,
        limits: RetainedViewLimits,
        transfer: Option<CandidateTransfer>,
    ) -> Result<bool, RiftError> {
        let mut saved = self
            .bytes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = SystemTime::now();
        saved.retain(|row| !row.expired(now));
        if saved.iter().any(|row| row.id == id) {
            refuse_candidates(&saved, &encoded, limits);
            return errors::server::read_unavailable()
                .operation("search_candidates")
                .detail("captured candidates repeat a retained view")
                .fail();
        }
        let incoming = id
            .capacity()
            .saturating_add(context.capacity())
            .saturating_add(encoded.capacity());
        if saved.len() == saved.capacity()
            && saved.len() < limits.views_max()
            && retained_candidate_bytes(&saved, saved.len() + 1, incoming)
                .is_some_and(|bytes| bytes <= limits.bytes_max())
        {
            saved.reserve_exact(1);
        }
        if retained_candidate_bytes(&saved[..0], saved.capacity(), incoming)
            .is_none_or(|bytes| bytes > limits.bytes_max())
        {
            drop(saved);
            self.leave_out(id, limits);
            return Ok(false);
        }
        let mut released = Vec::new();
        while !saved.is_empty()
            && (saved.len() >= limits.views_max()
                || saved.len() == saved.capacity()
                || retained_candidate_bytes(&saved, saved.capacity(), incoming)
                    .is_none_or(|bytes| bytes > limits.bytes_max()))
        {
            let Some(index) = saved.iter().position(|row| row.transfer.is_none()) else {
                drop(saved);
                self.release(released);
                self.leave_out(id, limits);
                return Ok(false);
            };
            released.push(saved.remove(index).id);
        }
        let timer = self.expiry_timer(&id, expires, transfer.as_ref());
        saved.push(SavedCandidateBytes {
            transfer,
            _timer: timer,
            id,
            expires,
            context,
            bytes: encoded,
        });
        drop(saved);
        self.release(released);
        Ok(true)
    }

    /// Keep a timer only while the row lives. The timer never owns the store.
    fn expiry_timer(
        self: &Arc<Self>,
        id: &str,
        expires: SystemTime,
        transfer: Option<&CandidateTransfer>,
    ) -> Option<tokio_util::task::AbortOnDropHandle<()>> {
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        let expiry = tokio::time::Instant::now()
            + expires
                .duration_since(SystemTime::now())
                .unwrap_or_default();
        let end = transfer.map_or(expiry, |transfer| expiry.min(transfer.deadline));
        let store = Arc::downgrade(self);
        let id = id.to_owned();
        Some(tokio_util::task::AbortOnDropHandle::new(runtime.spawn(
            async move {
                tokio::time::sleep_until(end).await;
                if let Some(store) = store.upgrade() {
                    store.remove_if(&id, |_| true);
                }
            },
        )))
    }

    fn finish(&self, view: &CapturedView) {
        self.remove_if(view.id.as_str(), |row| {
            row.transfer.is_some()
                && serde_json::from_slice::<SavedContext>(&row.context)
                    .is_ok_and(|context| context.view == *view)
        });
    }

    fn remove_if(&self, id: &str, remove: impl FnOnce(&SavedCandidateBytes) -> bool) {
        let mut rows = self
            .bytes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(index) = rows.iter().position(|row| row.id == id)
            && remove(&rows[index])
        {
            self.release(vec![rows.remove(index).id]);
        }
    }

    /// Names the view `id` released, whose rows alone pass the byte bound.
    fn leave_out(&self, id: String, limits: RetainedViewLimits) {
        rift_tracing::debug!(
            component = "mcp",
            operation = "search_candidates",
            bytes_max = limits.bytes_max(),
            "captured candidates past the byte bound are answered without being retained"
        );
        self.release(vec![id]);
    }

    /// Records released view ids so a later continuation names its view expired.
    fn release(&self, released: Vec<String>) {
        if released.is_empty() {
            return;
        }
        let mut keys = self
            .released
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        keys.extend(released);
        while keys.len() > RELEASED_KEYS_MAX {
            keys.pop_first();
        }
    }

    /// Reads one row through `read` and marks it the most recently used.
    ///
    /// `read` runs while the rows are locked and must not call this store.
    fn read_used<T>(&self, id: &str, read: impl FnOnce(&SavedCandidateBytes) -> T) -> Option<T> {
        self.read_used_at(id, SystemTime::now(), read)
    }

    fn read_used_at<T>(
        &self,
        id: &str,
        now: SystemTime,
        read: impl FnOnce(&SavedCandidateBytes) -> T,
    ) -> Option<T> {
        let mut saved = self
            .bytes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let position = saved.iter().position(|row| row.id == id)?;
        let row = saved.remove(position);
        if row.expired(now) {
            self.release(vec![row.id]);
            return None;
        }
        let answer = read(&row);
        saved.push(row);
        Some(answer)
    }

    /// Why no row answers `fqdn`: released to admit newer rows, or never retained here.
    fn missing_reason(&self, id: &str) -> rift_protocol::symbol_read::SymbolUnavailableReason {
        use rift_protocol::symbol_read::SymbolUnavailableReason;
        let released = self
            .released
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(id);
        if released {
            SymbolUnavailableReason::ViewExpired
        } else {
            SymbolUnavailableReason::ViewContext
        }
    }
}

/// Bytes `rows` and an incoming row of `incoming` bytes charge, with the table at
/// `capacity` rows.
fn retained_candidate_bytes(
    rows: &[SavedCandidateBytes],
    capacity: usize,
    incoming: usize,
) -> Option<usize> {
    rows.iter().fold(
        capacity
            .checked_mul(std::mem::size_of::<SavedCandidateBytes>())
            .and_then(|bytes| bytes.checked_add(incoming)),
        |sum, row| {
            sum.and_then(|bytes| bytes.checked_add(row.id.capacity()))
                .and_then(|bytes| bytes.checked_add(row.context.capacity()))
                .and_then(|bytes| bytes.checked_add(row.bytes.capacity()))
        },
    )
}

fn refuse_candidates(saved: &[SavedCandidateBytes], encoded: &[u8], limits: RetainedViewLimits) {
    let stored_bytes = saved
        .iter()
        .try_fold(0usize, |sum, row| sum.checked_add(row.bytes.len()));
    rift_tracing::warn!(
        component = "mcp",
        operation = "search_candidates",
        rows = saved.len(),
        views_max = limits.views_max(),
        bytes_max = limits.bytes_max(),
        ?stored_bytes,
        incoming_bytes = encoded.len(),
        "captured candidates repeat a retained view"
    );
}

#[cfg(test)]
mod tests {
    use super::{
        CANDIDATE_BYTES_MAX, CandidateResponses, RetainedViewLimits, RiftMcp, SLOTS_DEFAULT,
        SearchCandidateResult,
    };
    use rmcp::model::CallToolRequestParams;
    use std::time::{Duration, SystemTime};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn a_refused_selection_shows_a_bounded_part_of_its_addresses() -> TestResult {
        let long = "a".repeat(100_000);
        let source = format!("rift://source?namespace=local&path={long}");
        let symbols =
            ["b", "c", "d", "e", "f"].map(|name| format!("rift://symbol/rust/app#{name}{long}"));
        let shown = symbols
            .each_ref()
            .map(|symbol| format!("{}...", &symbol[..200]));
        for (count, named) in [
            (1, shown[0].clone()),
            (3, shown[..3].join(", ")),
            (5, format!("{} and 2 more", shown[..3].join(", "))),
        ] {
            let refused = super::read_failure(
                rift_error::errors::server::read_selection()
                    .operation("edges")
                    .detail("selection")
                    .error(),
            );
            let refused = super::naming_context(
                refused,
                "edges",
                &serde_json::from_value(serde_json::json!(symbols[..count]))?,
                Some(&rift_protocol::identity::SourceAddress::parse(&source)?),
                &serde_json::from_value(
                    serde_json::json!({"value": "worktree=.", "worktree": "/work"}),
                )?,
            );
            let super::ToolFailure::Registered(error, _) = refused else {
                return Err("a registered failure".into());
            };
            let expected = format!(
                "source {}... is not a source of {named} in context worktree=.",
                &source[..200]
            );
            assert!(error.registered().message().contains(&expected), "{error}");
        }
        Ok(())
    }

    #[test]
    fn all_scope_keeps_captured_local_text_revisions() {
        use rift_protocol::symbol_read::{CapturedView, CapturedViewId};
        let revision =
            rift_protocol::revision::Revision::tree("aaaaaaaaaaaaaaaa.1").expect("revision");
        let view = CapturedView {
            id: CapturedViewId::parse("claims.primary").expect("view"),
            expires_at: "2030-01-01T00:00:00Z".to_owned(),
        };
        let pool = crate::global::candidates::SearchCandidatePool {
            text_revision: Some(revision.clone()),
            namespace: None,
            backend: "local".to_owned(),
            root: String::new(),
            view: view.clone(),
            revision: None,
            publication: None,
            inputs: rift_server::SearchCandidateInputs::default(),
        };
        let params = serde_json::from_value(serde_json::json!({"query": "beacon", "scope": "all"}))
            .expect("params");
        let result = RiftMcp::merge_captured_query(
            &params,
            rift_server::SearchRows::Page,
            &rift_protocol::configuration::RankingConfiguration::default(),
            view,
            &[pool],
            &|| Ok(()),
        )
        .expect("merged search");
        let rift_protocol::search_read::SearchReadResult::Results(result) = result else {
            panic!("results");
        };
        assert_eq!(result.text_revisions, [Some(revision)]);
    }

    #[test]
    fn retrieval_publication_requires_explicit_valid_metadata() {
        use rift_protocol::context::{PublicationAgreement, PublicationEvidence};
        let mut result = rmcp::model::CallToolResult::structured(serde_json::json!({}));
        assert!(super::retrieval_publication(&result).is_err());
        for publication in [
            PublicationAgreement::Unread,
            PublicationAgreement::Read(
                PublicationEvidence::new("analyzer-v1", "corpus-v1").expect("evidence"),
            ),
        ] {
            super::set_retrieval_publication(&mut result, &publication, &[]);
            let revision = rift_protocol::revision::Revision::tree("aaaaaaaaaaaaaaaa.1")
                .expect("text revision");
            super::set_retrieval_publication(&mut result, &publication, &[Some(revision.clone())]);
            assert_eq!(
                super::retrieval_text_revisions(&result).expect("text metadata"),
                vec![Some(revision)]
            );
            let decoded = super::retrieval_publication(&result).expect("explicit publication");
            assert_eq!(
                serde_json::to_value(decoded).expect("decoded"),
                serde_json::to_value(publication).expect("encoded")
            );
        }
        for invalid in [
            serde_json::json!(null),
            serde_json::json!({"state":"read","evidence":null}),
            serde_json::json!({"state":"read","evidence":{"analyzer_revision":"","corpus_revision":"corpus-v1"}}),
        ] {
            result
                .meta
                .as_mut()
                .expect("metadata")
                .insert(super::RETRIEVAL_PUBLICATION_KEY.to_owned(), invalid);
            assert!(super::retrieval_publication(&result).is_err());
        }
    }

    fn request() -> Result<CallToolRequestParams, serde_json::Error> {
        Ok(
            CallToolRequestParams::new("search_candidates").with_arguments(serde_json::from_value(
                serde_json::json!({
                    "offset": 0, "params": {"query": "beacon", "scope": "local", "target": "symbol"}
                }),
            )?),
        )
    }

    #[tokio::test]
    async fn preparing_query_refuses_unterminated_quote_without_retaining_candidates() -> TestResult
    {
        let (_directory, assembled) = super::super::tests::starting_fixture().await?;
        let params = serde_json::from_value(serde_json::json!({
            "query": "\"beacon", "scope": "local", "target": "symbol"
        }))?;
        let failure = assembled
            .server
            .graph_search(params)
            .await
            .expect_err("preparing publication must refuse the malformed query");
        let super::ToolFailure::Registered(failure, phase) = failure else {
            return Err("query refusal must remain registered".into());
        };
        assert_eq!(phase, super::wire::ErrorPhase::Read);
        assert!(
            failure
                .registered()
                .context()
                .any(|(key, value)| key == "field" && value == "query")
        );
        assert!(
            assembled
                .server
                .candidate_responses
                .bytes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        );
        Ok(())
    }

    /// A history candidate carries its declaration's text only when the requested page can
    /// hold it, so a candidate answer reads no text a later page alone would show.
    #[tokio::test]
    async fn history_candidates_carry_text_only_within_the_requested_page() -> TestResult {
        let directory = tempfile::tempdir()?;
        let (assembled, _) = super::super::tests::removed_file_server(
            directory.path(),
            "pub fn beacon_first() {}\npub fn beacon_second() {}\n",
        )
        .await?;
        let server = assembled.supervised().await;
        super::super::tests::wait_for_complete_publication(&server).await?;
        server.lexical_committed().await?;
        let mut texts = Vec::new();
        for page in [1, 2] {
            let request = CallToolRequestParams::new("search_candidates").with_arguments(
                serde_json::from_value(serde_json::json!({
                    "offset": 0, "params": {
                        "query": "beacon", "scope": "local", "target": "symbol",
                        "include": {"source": true}, "max_results": 1, "page": page
                    }
                }))?,
            );
            let SearchCandidateResult::Captured(answer) =
                server.search_candidates_request(request).await?
            else {
                return Err("a served project captures candidates".into());
            };
            let history = answer
                .inputs
                .history
                .iter()
                .flat_map(|input| &input.order)
                .map(|item| item.hit.source.clone())
                .collect::<Vec<_>>();
            texts.push(history);
        }
        // The first page holds one hit, so only the best history candidate can reach it.
        assert_eq!(texts[0].len(), 2, "{texts:?}");
        assert_eq!(texts[0].iter().flatten().count(), 1, "{texts:?}");
        assert!(
            texts[0][0]
                .as_deref()
                .is_some_and(|text| text.starts_with("pub fn beacon_"))
        );
        // The second page can hold either one.
        assert_eq!(texts[1].iter().flatten().count(), 2, "{texts:?}");
        Ok(())
    }

    #[tokio::test]
    async fn a_read_during_preparation_allocates_no_candidates_then_captures_ready() -> TestResult {
        let (_directory, assembled) = super::super::tests::starting_fixture().await?;
        let refused = assembled
            .server
            .search_candidates_request(request()?)
            .await
            .expect_err("a read during preparation waits out the readiness timeout");
        let super::ToolFailure::Registered(failure, _) = refused else {
            return Err("the readiness refusal is registered".into());
        };
        assert_eq!(
            failure.slug(),
            super::errors::server::read_unavailable::SLUG
        );
        assert!(
            assembled
                .server
                .candidate_responses
                .bytes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        );
        let initial = crate::validation::discover_initial_workspace(&assembled.context)
            .await?
            .ok_or("initial discovery was cancelled")?;
        super::super::tests::finish_preparation(&assembled, initial).await?;
        let answer = assembled
            .server
            .search_candidates_request(request()?)
            .await?;
        let SearchCandidateResult::Captured(answer) = answer else {
            return Err("ready publication must capture candidates".into());
        };
        assert!(!answer.inputs.precise.is_empty());
        assert_eq!(
            assembled
                .server
                .candidate_responses
                .bytes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            1
        );
        let views = assembled.server.local_views.get().ok_or("local views")?;
        let foreign_root = tempfile::tempdir()?;
        assert_eq!(
            views.captured_view(
                answer.view.id.as_str(),
                foreign_root.path(),
                &answer.namespace
            )?,
            Err(rift_protocol::symbol_read::SymbolUnavailableReason::ViewContext)
        );
        let accepted = views.captured_view(
            answer.view.id.as_str(),
            std::path::Path::new(&answer.root),
            &answer.namespace,
        )?;
        assert_eq!(accepted, Ok(answer.view));
        Ok(())
    }

    #[tokio::test]
    async fn held_candidates_survive_new_preparation() -> TestResult {
        let (directory, assembled) = super::super::tests::starting_fixture().await?;
        let initial = crate::validation::discover_initial_workspace(&assembled.context)
            .await?
            .ok_or("initial discovery was cancelled")?;
        super::super::tests::finish_preparation(&assembled, initial).await?;
        let answer = assembled
            .server
            .search_candidates_request(request()?)
            .await?;
        let SearchCandidateResult::Captured(original) = answer else {
            return Err("ready publication must capture candidates".into());
        };
        let pending = RiftMcp::assemble(
            super::super::absolute_root(directory.path())?,
            rift_index::WorkspaceIndexLimits::default(),
            None,
            crate::identity::BuildCheckout::Unversioned,
            crate::validation::unwatched,
            crate::validation::LexicalLane::spawn,
            None,
        )
        .await?;
        let publication = std::sync::Arc::clone(&pending.server.published.read().await.current);
        assert!(publication.preparation.is_some());
        assembled.server.published.write().await.current = publication;
        let params = serde_json::json!({
            "offset": 0, "params": {"query": "beacon", "scope": "local", "target": "symbol"},
            "view": original.view
        });
        let request = CallToolRequestParams::new("search_candidates")
            .with_arguments(serde_json::from_value(params)?);
        let selected = assembled.server.search_candidates_request(request).await?;
        let SearchCandidateResult::Captured(selected) = selected else {
            return Err("held view must answer during preparation".into());
        };
        assert_eq!(
            serde_json::to_value(selected)?,
            serde_json::to_value(original)?
        );
        assert_eq!(
            assembled
                .server
                .candidate_responses
                .bytes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            1
        );
        Ok(())
    }

    /// #766: a continued candidate read names why its view is gone, as `search` pages do.
    #[tokio::test]
    async fn released_candidate_views_answer_typed_reasons() -> TestResult {
        use rift_protocol::symbol_read::SymbolUnavailableReason;
        let (_directory, assembled) = super::super::tests::starting_fixture().await?;
        let initial = crate::validation::discover_initial_workspace(&assembled.context)
            .await?
            .ok_or("initial discovery was cancelled")?;
        super::super::tests::finish_preparation(&assembled, initial).await?;
        let SearchCandidateResult::Captured(captured) = assembled
            .server
            .search_candidates_request(request()?)
            .await?
        else {
            return Err("ready publication must capture candidates".into());
        };
        let params: super::SearchParams = serde_json::from_value(serde_json::json!({
            "query": "beacon", "scope": "local", "target": "symbol"
        }))?;
        let reason = |answer: SearchCandidateResult| match answer {
            SearchCandidateResult::Unavailable(
                rift_protocol::search_read::SearchUnavailable::Unavailable { reason, view, .. },
            ) => Ok((reason, view)),
            SearchCandidateResult::Captured(_) => Err("a gone view must not answer candidates"),
        };
        let now = SystemTime::now();
        let held = assembled
            .server
            .held_candidates(&params, &captured.view, now)
            .map_err(|failure| format!("{failure:?}"))?;
        assert!(matches!(held, SearchCandidateResult::Captured(_)));
        let mut changed = params.clone();
        changed.query = Some("other".to_owned());
        assert_eq!(
            reason(
                assembled
                    .server
                    .held_candidates(&changed, &captured.view, now)
                    .map_err(|failure| format!("{failure:?}"))?
            )?
            .0,
            SymbolUnavailableReason::ViewContext
        );
        let later = now + Duration::from_mins(16);
        assert_eq!(
            reason(
                assembled
                    .server
                    .held_candidates(&params, &captured.view, later)
                    .map_err(|failure| format!("{failure:?}"))?
            )?,
            (
                SymbolUnavailableReason::ViewExpired,
                Some(captured.view.clone())
            )
        );
        assert!(
            assembled
                .server
                .candidate_responses
                .bytes
                .lock()
                .expect("rows")
                .is_empty()
        );
        let mut unknown = captured.view.clone();
        unknown.id = rift_protocol::symbol_read::CapturedViewId::parse("unknown.view")?;
        let arguments = serde_json::json!({"offset":0, "params": params, "view": unknown});
        let answer = assembled
            .server
            .search_candidates_request(
                CallToolRequestParams::new("search_candidates")
                    .with_arguments(serde_json::from_value(arguments)?),
            )
            .await
            .map_err(|failure| format!("{failure:?}"))?;
        let value = serde_json::to_value(&answer)?;
        assert_eq!(value["outcome"], "unavailable", "{value}");
        assert_eq!(value["reason"], "view_context", "{value}");
        let mut expired = unknown;
        expired.expires_at = "2000-01-01T00:00:00Z".to_owned();
        assert_eq!(
            reason(
                assembled
                    .server
                    .held_candidates(&params, &expired, now)
                    .map_err(|failure| format!("{failure:?}"))?
            )?
            .0,
            SymbolUnavailableReason::ViewExpired
        );
        Ok(())
    }

    #[test]
    fn aggregate_capacity_releases_the_least_recently_used_candidate() -> TestResult {
        use rift_protocol::symbol_read::SymbolUnavailableReason;
        let responses = std::sync::Arc::new(CandidateResponses::default());
        let limits = RetainedViewLimits::new(SLOTS_DEFAULT, CANDIDATE_BYTES_MAX);
        let id = String::from("first");
        let table_bytes = responses
            .bytes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .capacity()
            * std::mem::size_of::<super::SavedCandidateBytes>();
        let mut bytes = Vec::with_capacity(CANDIDATE_BYTES_MAX - table_bytes - id.capacity());
        bytes.push(7);
        let expires = SystemTime::now() + Duration::from_secs(60);
        responses.save_bytes(id, expires, Vec::new(), bytes, limits, None)?;
        responses.save_bytes(
            String::from("next"),
            expires,
            Vec::new(),
            vec![8],
            limits,
            None,
        )?;
        let saved = responses
            .bytes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].id, "next");
        assert_eq!(saved[0].bytes, [8]);
        drop(saved);
        assert_eq!(
            responses.missing_reason("first"),
            SymbolUnavailableReason::ViewExpired
        );
        assert_eq!(
            responses.missing_reason("never"),
            SymbolUnavailableReason::ViewContext
        );
        Ok(())
    }

    #[test]
    fn candidate_bounds_follow_the_retained_view_bounds() {
        let defaults = rift_protocol::query::QueryConfiguration::default();
        assert_eq!(u64::try_from(SLOTS_DEFAULT), Ok(defaults.retained_views));
        assert_eq!(
            u64::try_from(super::RELEASED_KEYS_MAX),
            Ok(rift_protocol::query::QUERY_RETAINED_VIEWS_MAX)
        );
    }

    #[test]
    fn oversized_candidates_are_left_out_beside_the_retained_ones() -> TestResult {
        use rift_protocol::symbol_read::SymbolUnavailableReason;
        let responses = std::sync::Arc::new(CandidateResponses::default());
        let limits = RetainedViewLimits::new(SLOTS_DEFAULT, CANDIDATE_BYTES_MAX);
        let expires = SystemTime::now() + Duration::from_secs(60);
        responses.save_bytes(
            String::from("first"),
            expires,
            Vec::new(),
            vec![7],
            limits,
            None,
        )?;
        let oversized = Vec::with_capacity(CANDIDATE_BYTES_MAX);
        responses.save_bytes(
            String::from("oversized"),
            expires,
            Vec::new(),
            oversized,
            limits,
            None,
        )?;
        let saved = responses
            .bytes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].id, "first");
        assert_eq!(saved[0].bytes, [7]);
        assert_eq!(saved[0].expires, expires);
        drop(saved);
        assert_eq!(
            responses.missing_reason("oversized"),
            SymbolUnavailableReason::ViewExpired
        );
        Ok(())
    }

    #[test]
    fn candidate_encoding_retains_message_bound() {
        let exact = "x".repeat(CANDIDATE_BYTES_MAX - 2);
        let accepted = crate::proxy::encode_bounded(&exact, CANDIDATE_BYTES_MAX);
        assert!(accepted.is_ok());
        if let Ok(encoded) = accepted {
            assert_eq!(encoded.len(), CANDIDATE_BYTES_MAX);
        }
        let over = "x".repeat(CANDIDATE_BYTES_MAX - 1);
        assert!(crate::proxy::encode_bounded(&over, CANDIDATE_BYTES_MAX).is_err());
    }

    #[test]
    fn duplicate_slots_and_expiry_release_the_least_recently_used_candidate() -> TestResult {
        let responses = std::sync::Arc::new(CandidateResponses::default());
        let limits = RetainedViewLimits::new(SLOTS_DEFAULT, CANDIDATE_BYTES_MAX);
        let expires = SystemTime::now() + Duration::from_secs(60);
        responses.save_bytes(
            String::from("expired"),
            SystemTime::UNIX_EPOCH,
            Vec::new(),
            vec![0],
            limits,
            None,
        )?;
        for serial in 0..SLOTS_DEFAULT {
            responses.save_bytes(
                format!("view-{serial}"),
                expires,
                Vec::new(),
                vec![1],
                limits,
                None,
            )?;
        }
        assert!(
            responses
                .save_bytes(
                    String::from("view-0"),
                    expires,
                    Vec::new(),
                    vec![2],
                    limits,
                    None
                )
                .is_err(),
            "a retained view is never saved twice"
        );
        assert_eq!(
            responses.read_used("view-0", |row| row.bytes.clone()),
            Some(vec![1]),
            "reading the oldest row makes it the most recently used"
        );
        responses.save_bytes(
            String::from("overflow"),
            expires,
            Vec::new(),
            vec![3],
            limits,
            None,
        )?;
        let saved = responses
            .bytes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(saved.len(), SLOTS_DEFAULT);
        assert!(
            saved
                .iter()
                .all(|row| row.id != "expired" && row.id != "view-1")
        );
        assert!(saved.iter().any(|row| row.id == "view-0"));
        assert_eq!(saved.last().map(|row| row.id.as_str()), Some("overflow"));
        drop(saved);
        responses.save_bytes(
            String::from("narrow"),
            expires,
            Vec::new(),
            vec![4],
            RetainedViewLimits::new(2, limits.bytes_max()),
            None,
        )?;
        let saved = responses
            .bytes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ids: Vec<_> = saved.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(
            ids,
            ["overflow", "narrow"],
            "a lowered bound releases down to it"
        );
        Ok(())
    }
}
