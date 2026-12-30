use rift_error::{RiftError, errors};
use rift_protocol::context::PublicationAgreement;
use rift_protocol::identity::{SymbolAddress, SymbolNamespace};
use rift_protocol::read::{SearchParams, SearchScope};
use rift_protocol::search_read::{SearchReadResult, SearchUnavailable};
use rift_protocol::symbol_read::{CapturedView, CapturedViewId, SymbolUnavailableReason};
use rift_server::RetainedViewLimits;
use rmcp::handler::server::tool::IntoCallToolResult as _;
use rmcp::model::{
    CallToolRequest, CallToolRequestParams, CallToolResult, ClientRequest, ServerResult,
};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use crate::global::candidates::{
    CANDIDATE_BYTES_MAX, SearchCandidatePool, bounded_hits, captured_publication,
};
use crate::server::candidates::{
    SearchCandidateRequest, SearchCandidateResponse, SearchCandidateResult,
};

use super::RiftProxy;

mod read;
#[cfg(test)]
pub(in crate::proxy) use read::dispatch_symbols_request;
pub(in crate::proxy) use read::{candidate_route, restore_owner};

#[derive(Debug)]
pub(super) enum CandidateAnswer {
    Captured(CapturedCandidates),
    Response(CallToolResult),
    /// The reason the selected project cannot answer the retrieval.
    Unavailable(SymbolUnavailableReason),
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CapturedCandidates {
    pub(super) pools: Vec<SearchCandidatePool>,
    pub(super) ranking: rift_protocol::configuration::RankingConfiguration,
}

/// Captured combined searches in least-recent-use order, oldest first.
#[derive(Debug)]
pub(super) struct CandidateViews {
    rows: Mutex<Vec<SavedCandidateBytes>>,
    /// Keys of rows released to admit newer ones; locked after `rows` only.
    released: Mutex<std::collections::BTreeSet<String>>,
}

#[derive(Debug)]
struct SavedCandidateBytes {
    key: String,
    expires: SystemTime,
    bytes: Vec<u8>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedCandidateSearch {
    params: SearchParams,
    view: CapturedView,
    captured: CapturedCandidates,
    revision: Option<rift_protocol::revision::Revision>,
}
use crate::global::candidates::SavedCandidateBackend;

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(
    tag = "operation",
    content = "response",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum SavedCandidateRead {
    Search(Box<SavedCandidateSearch>),
}

impl Default for CandidateViews {
    fn default() -> Self {
        Self {
            rows: Mutex::new(Vec::with_capacity(
                RetainedViewLimits::for_server(
                    &rift_protocol::query::QueryConfiguration::default(),
                    rift_protocol::configuration::SERVER_MEMORY_DEFAULT,
                )
                .views_max(),
            )),
            released: Mutex::default(),
        }
    }
}

impl CandidateViews {
    fn save(
        &self,
        params: &SearchParams,
        captured: &CapturedCandidates,
        revision: Option<rift_protocol::revision::Revision>,
        limits: RetainedViewLimits,
        now: SystemTime,
    ) -> Result<CapturedView, RiftError> {
        let (view, expires) = captured_view(captured)?;
        if expires <= now {
            return Err(invalid("view", "captured search view has expired"));
        }
        let saved = SavedCandidateSearch {
            params: normalized_params(params),
            view: view.clone(),
            captured: captured.clone(),
            revision,
        };
        let bytes = combined_hits(&SavedCandidateRead::Search(Box::new(saved)))?;
        self.retain(&view, expires, bytes, limits, now)?;
        Ok(view)
    }

    /// Admits one encoded capture, charging its allocation and the owning table.
    fn retain(
        &self,
        view: &CapturedView,
        expires: SystemTime,
        bytes: Vec<u8>,
        limits: RetainedViewLimits,
        now: SystemTime,
    ) -> Result<(), RiftError> {
        let mut rows = self
            .rows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        rows.retain(|row| row.expires > now);
        let key = view.id.as_str().to_owned();
        let incoming = bytes.capacity().saturating_add(key.capacity());
        if retained_row_bytes(&[], 1, incoming).is_none_or(|size| size > limits.bytes_max()) {
            return Err(invalid(
                "view",
                "captured search exceeds server.limits.memory",
            ));
        }
        if rows.iter().any(|row| row.key == key) {
            return Err(invalid("view", "captured search view is already retained"));
        }
        // Each release scans the rows once; at most every retained row is released.
        let mut released = Vec::new();
        while !rows.is_empty()
            && (rows.len() >= limits.views_max()
                || retained_row_bytes(&rows, rows.len() + 1, incoming)
                    .is_none_or(|size| size > limits.bytes_max()))
        {
            released.push(rows.remove(0).key);
        }
        // Spare table capacity must never cost a view its place.
        let needed = rows.len() + 1;
        if rows.capacity() < needed {
            rows.reserve_exact(1);
        } else if retained_row_bytes(&rows, rows.capacity(), incoming)
            .is_none_or(|size| size > limits.bytes_max())
        {
            rows.shrink_to(needed);
        }
        rows.push(SavedCandidateBytes {
            key,
            expires,
            bytes,
        });
        drop(rows);
        self.release(released);
        Ok(())
    }

    /// Records released keys so a later continuation names its view expired.
    fn release(&self, released: Vec<String>) {
        if released.is_empty() {
            return;
        }
        let mut keys = self
            .released
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        keys.extend(released);
        while keys.len()
            > usize::try_from(rift_protocol::query::QUERY_RETAINED_VIEWS_MAX).unwrap_or(usize::MAX)
        {
            keys.pop_first();
        }
    }

    fn is_released(&self, key: &str) -> bool {
        self.released
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(key)
    }

    pub(super) fn backend(
        &self,
        id: &CapturedViewId,
        now: SystemTime,
    ) -> Result<Result<Option<SavedCandidateBackend>, SymbolUnavailableReason>, RiftError> {
        let rows = self
            .rows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut selected = None;
        let mut expired = false;
        for row in rows.iter() {
            for accepted in saved_backends(&row.bytes)?
                .into_iter()
                .filter(|accepted| accepted.view.id == *id)
            {
                if row.expires <= now {
                    expired = true;
                    continue;
                }
                if selected
                    .as_ref()
                    .is_some_and(|previous| previous != &accepted)
                {
                    return Ok(Err(SymbolUnavailableReason::ViewContext));
                }
                selected = Some(accepted);
            }
        }
        if expired {
            return Ok(Err(SymbolUnavailableReason::ViewExpired));
        }
        Ok(Ok(selected))
    }
    fn selected(
        &self,
        params: &SearchParams,
        now: SystemTime,
    ) -> Result<
        Result<Option<SavedCandidateSearch>, rift_protocol::symbol_read::SymbolUnavailableReason>,
        RiftError,
    > {
        let Some(id) = &params.view else {
            return Ok(Ok(None));
        };
        let mut rows = self
            .rows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = id.as_str().to_owned();
        let Some(position) = rows.iter().position(|row| row.key == key) else {
            drop(rows);
            return Ok(Err(if self.is_released(&key) {
                SymbolUnavailableReason::ViewExpired
            } else {
                SymbolUnavailableReason::ViewContext
            }));
        };
        if rows[position].expires <= now {
            rows.retain(|row| row.expires > now);
            return Ok(Err(
                rift_protocol::symbol_read::SymbolUnavailableReason::ViewExpired,
            ));
        }
        let row = rows.remove(position);
        let decoded = serde_json::from_slice(&row.bytes);
        rows.push(row);
        drop(rows);
        let SavedCandidateRead::Search(saved) =
            decoded.map_err(|source| errors::mcp::forward_failed().source(source).error())?;
        if saved.view.id != *id || saved.params != normalized_params(params) {
            return Ok(Err(
                rift_protocol::symbol_read::SymbolUnavailableReason::ViewContext,
            ));
        }
        Ok(Ok(Some(*saved)))
    }
}

/// Bytes `rows` and one incoming row of `incoming` bytes charge, with the table at
/// `capacity` rows.
fn retained_row_bytes(
    rows: &[SavedCandidateBytes],
    capacity: usize,
    incoming: usize,
) -> Option<usize> {
    rows.iter().fold(
        capacity
            .checked_mul(std::mem::size_of::<SavedCandidateBytes>())
            .and_then(|size| size.checked_add(incoming)),
        |sum, row| {
            sum.and_then(|sum| sum.checked_add(row.key.capacity()))
                .and_then(|sum| sum.checked_add(row.bytes.capacity()))
        },
    )
}

fn saved_backends(bytes: &[u8]) -> Result<Vec<SavedCandidateBackend>, RiftError> {
    let saved: SavedCandidateRead = serde_json::from_slice(bytes)
        .map_err(|source| errors::mcp::forward_failed().source(source).error())?;
    Ok(match saved {
        SavedCandidateRead::Search(saved) => saved
            .captured
            .pools
            .into_iter()
            .map(|pool| SavedCandidateBackend {
                namespace: pool.namespace,
                backend: pool.backend,
                root: pool.root,
                view: pool.view,
            })
            .collect(),
    })
}

pub(crate) fn normalized_params(params: &SearchParams) -> SearchParams {
    let mut normalized = params.clone();
    normalized.view = None;
    normalized.page = 1;
    normalized
}

pub(crate) fn captured_expiry(view: &CapturedView) -> Result<SystemTime, RiftError> {
    let expires: jiff::Timestamp = view
        .expires_at
        .parse()
        .map_err(|source| errors::mcp::forward_failed().source(source).error())?;
    let seconds = u64::try_from(expires.as_second())
        .map_err(|_| invalid("view", "captured view expiry precedes the clock bound"))?;
    SystemTime::UNIX_EPOCH
        .checked_add(Duration::new(
            seconds,
            u32::try_from(expires.subsec_nanosecond())
                .map_err(|_| invalid("view", "captured view expiry precedes the clock bound"))?,
        ))
        .ok_or_else(|| invalid("view", "captured view expiry exceeds the clock bound"))
}

fn captured_view(captured: &CapturedCandidates) -> Result<(CapturedView, SystemTime), RiftError> {
    let primary = captured
        .pools
        .iter()
        .find(|pool| pool.backend != "global")
        .ok_or_else(|| invalid("view", "captured project context is unavailable"))?;
    let mut view = primary.view.clone();
    let mut expires = captured_expiry(&view)?;
    let mut ids = std::collections::BTreeSet::new();
    for pool in &captured.pools {
        if !ids.insert(pool.view.id.as_str()) {
            return Err(invalid(
                "view",
                "captured backend view mapping is ambiguous",
            ));
        }
        let selected = captured_expiry(&pool.view)?;
        if selected < expires {
            expires = selected;
            view.expires_at.clone_from(&pool.view.expires_at);
        }
    }
    Ok((view, expires))
}

impl RiftProxy {
    /// The projects and profiles `params` searches, by backend name. The scope `all` leaves out
    /// one that the worktree of the call does not have, and one whose folder there is read
    /// already, as for a second worktree registered as a project.
    ///
    /// # Errors
    /// Returns the refusal of a scope no registration serves.
    pub(super) fn candidate_backends<'a>(
        &'a self,
        params: &SearchParams,
    ) -> Result<Vec<(&'a str, &'a Self)>, RiftError> {
        match (&params.scope, super::identity::scope_key(&params.scope)) {
            (_, Some(key)) => self
                .backends
                .get_key_value(&key)
                .map(|(name, backend)| vec![(name.as_str(), backend)])
                .ok_or_else(|| self.registrations.refusal(&key, "search", "scope")),
            (SearchScope::All, None) => {
                for backend in self.backends.values() {
                    if let Some(project) = &backend.project {
                        project.accept_root()?;
                    }
                }
                let mut roots = std::collections::BTreeSet::new();
                Ok(std::iter::once(("local", self))
                    .chain(
                        self.backends
                            .iter()
                            .map(|(name, backend)| (name.as_str(), backend)),
                    )
                    .filter(|(_, backend)| {
                        !backend.is_absent()
                            && roots.insert(
                                backend
                                    .call_root()
                                    .unwrap_or_else(|| std::sync::Arc::clone(&backend.root)),
                            )
                    })
                    .collect())
            }
            (_, None) => Ok(vec![("local", self)]),
        }
    }

    pub(super) async fn captured_search(
        &self,
        request: &CallToolRequestParams,
    ) -> Result<Option<Result<rmcp::model::CallToolResponse, rmcp::ErrorData>>, RiftError> {
        if request.name != "search" {
            return Ok(None);
        }
        let arguments = request.arguments.clone().unwrap_or_default();
        super::encode_bounded(&arguments, CANDIDATE_BYTES_MAX)
            .map_err(|source| errors::mcp::forward_failed().source(source).error())?;
        let params: SearchParams = serde_json::from_value(arguments.into()).map_err(|source| {
            errors::mcp::parameter_invalid()
                .tool("search")
                .field("arguments")
                .accepted(source.to_string())
                .error()
        })?;
        if params.pattern.is_some()
            || params.traversal.is_some()
            || params.change.is_some()
            || params.revision.is_some()
            || params.target == rift_protocol::read::SearchParamsTarget::Commit
        {
            if params.view.is_some() {
                return Err(invalid("view", "captured search selector is unavailable"));
            }
            return Ok(None);
        }
        let previous = match self.candidate_views.selected(&params, SystemTime::now())? {
            Ok(previous) => previous,
            Err(reason) => return Ok(Some(unavailable_search(reason))),
        };
        let pools = previous
            .as_ref()
            .map_or(&[][..], |saved| saved.captured.pools.as_slice());
        if previous.is_some() && !self.candidate_context_matches(&params, pools)? {
            return Ok(Some(unavailable_search(
                SymbolUnavailableReason::ViewContext,
            )));
        }
        let captured = match self.captured_candidates(&params, pools).await? {
            Err(error) => return Ok(Some(Err(error))),
            Ok(CandidateAnswer::Response(result)) => return Ok(Some(Ok(result.into()))),
            Ok(CandidateAnswer::Unavailable(reason)) => {
                return Ok(Some(unavailable_search(reason)));
            }
            Ok(CandidateAnswer::Captured(captured)) => captured,
        };
        let revision = match &previous {
            Some(saved) => saved.revision.clone(),
            None => self.query_routes.combined_revision(
                captured
                    .pools
                    .iter()
                    .filter(|pool| pool.backend != "global")
                    .map(|pool| pool.revision.as_ref()),
            )?,
        };
        let view = match previous {
            Some(saved) => {
                if combined_hits(&saved.captured)? != combined_hits(&captured)? {
                    return Err(invalid("view", "captured backend context does not match"));
                }
                saved.view
            }
            None => self.candidate_views.save(
                &params,
                &captured,
                revision.clone(),
                self.retention_limits().await?,
                SystemTime::now(),
            )?,
        };
        let policy = &captured.ranking;
        let weights = rift_ranking::RankingWeights::new(
            policy.identifier_weight,
            policy.lexical_weight,
            policy.history_weight,
        )?;
        let mut merged =
            crate::global::candidates::merge_candidate_pools(&params, &captured.pools, weights)?;
        merged.view = Some(view);
        merged.revision = revision;
        let answer = SearchReadResult::Results(Box::new(merged));
        let publication = captured_publication(&captured.pools)?;
        Ok(Some(retrieval_response(answer, &publication)))
    }

    fn candidate_context_matches(
        &self,
        params: &SearchParams,
        previous: &[SearchCandidatePool],
    ) -> Result<bool, RiftError> {
        if let Some(key) = super::identity::scope_key(&params.scope)
            && !self.backends.contains_key(&key)
        {
            return Ok(false);
        }
        for pool in previous.iter().filter(|pool| pool.backend != "global") {
            let selected = self
                .candidate_views
                .backend(&pool.view.id, SystemTime::now())?;
            let Ok(Some(selected)) = selected else {
                return Ok(false);
            };
            if selected.backend != pool.backend
                || selected.root != pool.root
                || selected.view != pool.view
                || selected.namespace != pool.namespace
            {
                return Ok(false);
            }
        }
        let accepted = self.candidate_backends(params)?;
        let projects = previous.iter().filter(|pool| pool.backend != "global");
        if projects.clone().count() != accepted.len() {
            return Ok(false);
        }
        for (name, backend) in accepted {
            let root = backend
                .call_root()
                .ok_or_else(|| invalid("root", "accepted project root is unavailable"))?;
            let root = root
                .to_str()
                .ok_or_else(|| invalid("root", "project root is not UTF-8"))?;
            if !projects
                .clone()
                .any(|pool| pool.backend == name && pool.root == root)
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Acquires each accepted project once and retains its immutable candidate context.
    pub(super) async fn captured_candidates(
        &self,
        params: &SearchParams,
        previous: &[SearchCandidatePool],
    ) -> Result<Result<CandidateAnswer, rmcp::ErrorData>, RiftError> {
        let mut pools = Vec::new();
        let mut ranking = None;
        for (name, backend) in self.candidate_backends(params)? {
            let root = backend
                .call_root()
                .ok_or_else(|| invalid("root", "accepted project root is unavailable"))?;
            let root = root
                .to_str()
                .ok_or_else(|| invalid("root", "project root is not UTF-8"))?;
            let request = dispatch_candidate_request(params, name, root, previous)?;
            let named = request.view.is_some();
            let result = backend.candidate_response(request).await?;
            let response = match result {
                Err(error) => return Ok(Err(error)),
                Ok(result) if result.is_error == Some(true) => {
                    return Ok(Ok(CandidateAnswer::Response(result)));
                }
                Ok(result) => match decode_response(&result)? {
                    SearchCandidateResult::Captured(response) => *response,
                    SearchCandidateResult::Unavailable(answer) => {
                        if let Some(reason) = view_refusal(&answer, named) {
                            return Ok(Ok(CandidateAnswer::Unavailable(reason)));
                        }
                        return Err(invalid("view", "captured search selector is unavailable"));
                    }
                },
            };
            validate_project_response(root, &response)?;
            if ranking.is_none() {
                ranking = Some(response.ranking);
                if let Some(global) = response.global {
                    validate_global_pool(&global)?;
                    pools.push(global);
                }
            } else if response.global.is_some() {
                return Err(invalid("scope", "named project returned global candidates"));
            }
            pools.push(SearchCandidatePool {
                backend: name.to_owned(),
                namespace: Some(response.namespace),
                root: root.to_owned(),
                view: response.view,
                revision: response.revision,
                publication: None,
                inputs: response.inputs,
            });
            combined_hits(&pools)?;
        }
        let ranking = ranking.ok_or_else(|| invalid("scope", "primary project is unavailable"))?;
        Ok(Ok(CandidateAnswer::Captured(CapturedCandidates {
            pools,
            ranking,
        })))
    }

    async fn candidate_response(
        &self,
        request: SearchCandidateRequest,
    ) -> Result<Result<CallToolResult, rmcp::ErrorData>, RiftError> {
        super::encode_bounded(&request, CANDIDATE_BYTES_MAX)
            .map_err(|source| errors::mcp::forward_failed().source(source).error())?;
        let value = serde_json::to_value(request)
            .map_err(|source| errors::mcp::forward_failed().source(source).error())?;
        let arguments = value
            .as_object()
            .cloned()
            .ok_or_else(|| invalid("arguments", "candidate request is not an object"))?;
        let request = ClientRequest::CallToolRequest(CallToolRequest::new(
            CallToolRequestParams::new("search_candidates").with_arguments(arguments),
        ));
        self.forward_registered(request, |result| match result {
            ServerResult::CallToolResult(result) => Some(result),
            _ => None,
        })
        .await
    }
}

/// Dispatches a search to one project's candidate producer, pinning its retained view.
fn dispatch_candidate_request(
    params: &SearchParams,
    name: &str,
    root: &str,
    previous: &[SearchCandidatePool],
) -> Result<SearchCandidateRequest, RiftError> {
    let view = previous
        .iter()
        .find(|pool| pool.backend == name && pool.root == root)
        .map(|pool| pool.view.clone());
    if !previous.is_empty() && view.is_none() {
        return Err(invalid("view", "captured backend mapping does not match"));
    }
    let mut selected = params.clone();
    selected.view = None;
    selected.page = 1;
    if name != "local" {
        selected.packages.clear();
        selected.scope = SearchScope::Local;
    }
    Ok(SearchCandidateRequest {
        params: selected,
        view,
    })
}

/// Encodes the hits of every project a combined search selects under their byte bound.
///
/// # Errors
/// As [`bounded_hits`].
fn combined_hits(hits: &impl serde::Serialize) -> Result<Vec<u8>, RiftError> {
    bounded_hits(hits, CANDIDATE_BYTES_MAX, "all searched projects together")
}

/// Reads the answer of one project to its part of a combined search. The project refuses
/// hits that do not fit the message, so the answer read here is bounded.
fn decode_response(result: &CallToolResult) -> Result<SearchCandidateResult, RiftError> {
    let value = result.structured_content.clone().ok_or_else(|| {
        invalid(
            "structuredContent",
            "candidate response has no structured result",
        )
    })?;
    serde_json::from_value(value)
        .map_err(|source| errors::mcp::forward_failed().source(source).error())
}

/// The reason a project refused the view a continued search named, as the combined
/// search answers it.
fn view_refusal(
    answer: &rift_protocol::search_read::SearchUnavailable,
    named: bool,
) -> Option<SymbolUnavailableReason> {
    let rift_protocol::search_read::SearchUnavailable::Unavailable { reason, .. } = answer;
    (named
        && matches!(
            reason,
            SymbolUnavailableReason::ViewExpired | SymbolUnavailableReason::ViewContext
        ))
    .then_some(*reason)
}

fn validate_project_response(
    root: &str,
    response: &SearchCandidateResponse,
) -> Result<(), RiftError> {
    if response.root != root {
        return Err(invalid(
            "root",
            "captured project root does not match accepted project",
        ));
    }
    match &response.namespace {
        SymbolNamespace::Local => {}
        _ => {
            return Err(invalid(
                "namespace",
                "captured namespace does not match accepted project",
            ));
        }
    }
    validate_inputs(&response.inputs, &response.namespace)
}

fn validate_inputs(
    inputs: &rift_server::SearchCandidateInputs,
    namespace: &SymbolNamespace,
) -> Result<(), RiftError> {
    for input in inputs.precise.iter().chain(&inputs.broad) {
        for item in &input.order {
            if let rift_protocol::read::SearchHitTarget::Symbol { symbol } = &item.hit.hit {
                if let Some(id) = &symbol.fqdn {
                    let identity = SymbolAddress::parse(id.as_str())?;
                    if identity.language() != symbol.language
                        || !namespace.is_local()
                        || symbol.origin.package.is_some()
                        || symbol.origin.runtime.is_some()
                    {
                        return Err(invalid(
                            "symbol.fqdn",
                            "candidate namespace does not match accepted project",
                        ));
                    }
                } else if item.hit.range.is_none()
                    || (item.hit.path.is_none() && item.hit.unit.is_none())
                {
                    return Err(invalid("range", "raw candidate has no physical binding"));
                }
            }
        }
    }
    Ok(())
}

fn validate_global_pool(pool: &SearchCandidatePool) -> Result<(), RiftError> {
    if pool.backend != "global" || pool.namespace.is_some() {
        return Err(invalid("scope", "global candidate backend does not match"));
    }
    for input in pool.inputs.precise.iter().chain(&pool.inputs.broad) {
        for item in &input.order {
            if let rift_protocol::read::SearchHitTarget::Symbol { symbol } = &item.hit.hit {
                symbol.fqdn.as_ref().ok_or_else(|| {
                    invalid("symbol.fqdn", "global candidate has no canonical identity")
                })?;
                if !matches!(
                    symbol
                        .origin
                        .package
                        .as_ref()
                        .map(rift_core::PackageIdentity::namespace)
                        .or_else(|| symbol
                            .origin
                            .runtime
                            .as_ref()
                            .map(rift_protocol::read::RuntimeIdentity::namespace))
                        .transpose()?
                        .ok_or_else(|| invalid(
                            "symbol.origin",
                            "global candidate has no source owner"
                        ))?,
                    SymbolNamespace::Package { .. } | SymbolNamespace::Runtime { .. }
                ) {
                    return Err(invalid(
                        "symbol.fqdn",
                        "global candidate has a project namespace",
                    ));
                }
            }
        }
    }
    Ok(())
}

fn invalid(field: &str, detail: &str) -> RiftError {
    errors::server::read_invalid()
        .field(field)
        .violation(detail)
        .error()
}

fn retrieval_response(
    answer: SearchReadResult,
    publication: &PublicationAgreement,
) -> Result<rmcp::model::CallToolResponse, rmcp::ErrorData> {
    let mut response = crate::output::Json(answer).into_call_tool_result()?;
    if let rmcp::model::CallToolResponse::Complete(result) = &mut response {
        crate::server::candidates::set_retrieval_publication(result, publication);
    }
    Ok(response)
}

fn unavailable_search(
    reason: SymbolUnavailableReason,
) -> Result<rmcp::model::CallToolResponse, rmcp::ErrorData> {
    retrieval_response(
        SearchReadResult::Unavailable(SearchUnavailable::Unavailable {
            reason,
            view: None,
            warnings: Vec::new(),
        }),
        &PublicationAgreement::Unread,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rift_protocol::symbol_read::{CapturedViewId, SymbolUnavailableReason};
    use serde_json::json;
    use std::error::Error as _;

    fn limits() -> RetainedViewLimits {
        RetainedViewLimits::for_server(
            &rift_protocol::query::QueryConfiguration::default(),
            rift_protocol::configuration::SERVER_MEMORY_DEFAULT,
        )
    }

    fn params() -> SearchParams {
        serde_json::from_value(json!({"query":"beacon","scope":"all","max_results":2}))
            .expect("search")
    }

    fn pool(backend: &str, root: &str, key: &str, expiry: &str) -> SearchCandidatePool {
        SearchCandidatePool {
            backend: backend.to_owned(),
            namespace: Some(SymbolNamespace::Local),
            root: root.to_owned(),
            view: CapturedView {
                id: CapturedViewId::parse(key).expect("captured key"),
                expires_at: expiry.to_owned(),
            },
            revision: None,
            publication: None,
            inputs: rift_server::SearchCandidateInputs::default(),
        }
    }

    fn captured() -> CapturedCandidates {
        CapturedCandidates {
            pools: vec![
                pool(
                    "local",
                    "/fixture/main",
                    "claims.primary",
                    "2030-01-01T00:15:00Z",
                ),
                pool("api", "/fixture/api", "claims.api", "2030-01-01T00:10:00Z"),
            ],
            ranking: rift_protocol::configuration::RankingConfiguration::default(),
        }
    }

    /// #766: a project's typed view refusal reaches the caller of a continued search.
    #[test]
    fn continued_search_keeps_a_project_view_refusal() {
        let answer = |reason| rift_protocol::search_read::SearchUnavailable::Unavailable {
            reason,
            view: None,
            warnings: Vec::new(),
        };
        for reason in [
            SymbolUnavailableReason::ViewExpired,
            SymbolUnavailableReason::ViewContext,
        ] {
            assert_eq!(view_refusal(&answer(reason), true), Some(reason));
            assert_eq!(view_refusal(&answer(reason), false), None);
        }
    }

    #[test]
    fn captured_search_project_owner_comes_from_same_root_and_view() {
        let captured = captured();
        let pool = &captured.pools[1];
        let id = SymbolAddress::new(
            &serde_json::from_value(json!("rust")).expect("language"),
            &rift_protocol::identity::SymbolPath::declaration(
                vec!["fixture".into()],
                vec!["beacon".into()],
            ),
        )
        .expect("modeled logical identity")
        .as_str()
        .to_owned();
        let hit = serde_json::from_value(json!({
            "hit": {"target": "symbol", "symbol": {
                "fqdn": id, "language": "rust", "name": "beacon", "kind": "function"
            }}, "path": "lib.rs", "line": 1, "range": {"start": 0, "end": 10}
        }))
        .expect("actual modeled physical binding");
        let mut inputs = pool.inputs.clone();
        inputs.precise.push(rift_server::SearchCandidateInput {
            kind: rift_ranking::RankingInputKind::Identifier,
            order: vec![rift_server::SearchCandidateItem {
                hit: std::sync::Arc::new(hit),
                ranked: rift_ranking::RankedIdentity::new(
                    rift_ranking::DocumentIdentity::new("provider-record").expect("record"),
                    rift_ranking::FieldSet::of(rift_ranking::SearchableField::Name),
                ),
            }],
        });
        let mut response = SearchCandidateResponse {
            root: pool.root.clone(),
            namespace: SymbolNamespace::Local,
            view: pool.view.clone(),
            revision: None,
            inputs,
            ranking: captured.ranking,

            global: None,
        };
        validate_project_response("/fixture/api", &response)
            .expect("actual local namespace in named backend");
        response.namespace = SymbolNamespace::NamedLocal {
            name: "api".to_owned(),
        };
        assert!(
            validate_project_response("/fixture/api", &response).is_err(),
            "named namespace must refuse a candidate established under Local"
        );
        response.inputs = rift_server::SearchCandidateInputs::default();
        assert!(
            validate_project_response("/fixture/api", &response).is_err(),
            "an empty backend still retains its actual Local namespace"
        );
        response.namespace = SymbolNamespace::NamedLocal {
            name: "foreign".to_owned(),
        };
        assert!(validate_project_response("/fixture/api", &response).is_err());
        response.namespace = SymbolNamespace::Local;
        response.root = "/fixture/replaced".to_owned();
        assert!(validate_project_response("/fixture/api", &response).is_err());
    }

    #[test]
    fn captured_search_backend_reuses_identical_global_view_between_captures() {
        let store = CandidateViews::default();
        let now = SystemTime::UNIX_EPOCH;
        let mut first = captured();
        first.pools[1].backend = "global".to_owned();
        first.pools[1].namespace = None;
        first.pools[1].root = first.pools[0].root.clone();
        store
            .save(&params(), &first, None, limits(), now)
            .expect("first capture");
        let mut second = first.clone();
        second.pools[0].view.id = CapturedViewId::parse("claims.second").expect("second view");
        store
            .save(&params(), &second, None, limits(), now)
            .expect("second capture");
        let selected = store
            .backend(&first.pools[1].view.id, now)
            .expect("decode")
            .expect("accepted")
            .expect("backend");
        assert_eq!(selected.backend, first.pools[1].backend);
        assert_eq!(selected.namespace, first.pools[1].namespace);
        assert_eq!(selected.root, first.pools[1].root);
        assert_eq!(selected.view, first.pools[1].view);
    }

    #[test]
    fn captured_search_backend_refuses_owner_replacement_under_same_view() {
        let store = CandidateViews::default();
        let now = SystemTime::UNIX_EPOCH;
        let first = captured();
        store
            .save(&params(), &first, None, limits(), now)
            .expect("first capture");
        let mut second = first.clone();
        second.pools[0].view.id = CapturedViewId::parse("claims.second").expect("second view");
        second.pools[1].namespace = Some(SymbolNamespace::NamedLocal {
            name: "api".to_owned(),
        });
        store
            .save(&params(), &second, None, limits(), now)
            .expect("second capture");
        assert!(matches!(
            store.backend(&first.pools[1].view.id, now),
            Ok(Err(SymbolUnavailableReason::ViewContext))
        ));
    }

    #[test]
    fn captured_search_backend_preserves_exact_root_view_and_minimum_expiry() {
        let store = CandidateViews::default();
        let captured = captured();
        let now = SystemTime::UNIX_EPOCH;
        let revision = super::super::query::QueryRoutes::default()
            .combined_revision([
                Some(
                    &rift_protocol::revision::Revision::tree("aaaaaaaaaaaaaaaa.1").expect("first"),
                ),
                Some(
                    &rift_protocol::revision::Revision::tree("bbbbbbbbbbbbbbbb.1").expect("second"),
                ),
            ])
            .expect("combined revision");
        let view = store
            .save(&params(), &captured, revision.clone(), limits(), now)
            .expect("capture");
        let mut continued = params();
        continued.view = Some(view.id.clone());
        assert_eq!(
            store
                .selected(&continued, now)
                .expect("saved read")
                .expect("context")
                .expect("capture")
                .revision,
            revision
        );
        let selected = store
            .backend(&captured.pools[1].view.id, now)
            .expect("decode")
            .expect("accepted")
            .expect("backend");
        assert_eq!(selected.backend, "api");
        assert_eq!(selected.root, "/fixture/api");
        assert_eq!(selected.view, captured.pools[1].view);
        assert!(matches!(
            store.backend(
                &captured.pools[0].view.id,
                captured_expiry(&view).expect("expiry")
            ),
            Ok(Err(SymbolUnavailableReason::ViewExpired))
        ));
        assert!(
            store
                .backend(
                    &CapturedViewId::parse("claims.independent").expect("view"),
                    now
                )
                .expect("decode")
                .expect("independent authority")
                .is_none()
        );
    }

    #[test]
    fn captured_search_backend_refuses_ambiguous_mapping_between_captures() {
        let store = CandidateViews::default();
        let now = SystemTime::UNIX_EPOCH;
        let first = captured();
        store
            .save(&params(), &first, None, limits(), now)
            .expect("first capture");
        let mut second = first.clone();
        second.pools[0].view.id = CapturedViewId::parse("claims.second").expect("second view");
        second.pools[1].root = "/fixture/replaced".to_owned();
        store
            .save(&params(), &second, None, limits(), now)
            .expect("second capture");
        assert!(matches!(
            store.backend(&first.pools[1].view.id, now),
            Ok(Err(SymbolUnavailableReason::ViewContext))
        ));
    }
    #[test]
    fn captured_search_keeps_backend_views_and_minimum_original_expiry() {
        let store = CandidateViews::default();
        let captured = captured();
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let view = store
            .save(&params(), &captured, None, limits(), now)
            .expect("capture");
        assert_eq!(view.id, captured.pools[0].view.id);
        assert_eq!(view.expires_at, captured.pools[1].view.expires_at);
        let mut request = params();
        request.view = Some(view.id.clone());
        request.page = 20;
        let saved = store
            .selected(&request, now)
            .expect("lookup")
            .expect("selected context")
            .expect("saved");
        assert_eq!(saved.view, view);
        assert_eq!(saved.captured.pools[0].view, captured.pools[0].view);
        assert_eq!(saved.captured.pools[1].view, captured.pools[1].view);
        assert!(matches!(
            store.selected(&request, captured_expiry(&view).expect("expiry")),
            Ok(Err(SymbolUnavailableReason::ViewExpired))
        ));
    }

    fn numbered(serial: usize) -> CapturedCandidates {
        let mut captured = captured();
        captured.pools[0].view.id =
            CapturedViewId::parse(&format!("claims.p{serial}")).expect("captured key");
        captured
    }

    #[test]
    fn full_candidate_store_releases_least_recently_used_search() {
        let store = CandidateViews::default();
        let limits = RetainedViewLimits::new(limits().views_max(), CANDIDATE_BYTES_MAX);
        let now = SystemTime::UNIX_EPOCH;
        let views: Vec<_> = (0..limits.views_max())
            .map(|serial| {
                store
                    .save(&params(), &numbered(serial), None, limits, now)
                    .expect("save")
            })
            .collect();
        let selected = |view: &CapturedView| {
            let mut request = params();
            request.view = Some(view.id.clone());
            store.selected(&request, now).expect("lookup")
        };
        assert!(
            matches!(selected(&views[0]), Ok(Some(_))),
            "reading the oldest search makes it the most recently used"
        );
        let next = store
            .save(&params(), &numbered(limits.views_max()), None, limits, now)
            .expect("a full store admits the next search");
        assert!(matches!(selected(&next), Ok(Some(_))));
        assert!(matches!(selected(&views[0]), Ok(Some(_))));
        assert!(
            matches!(
                selected(&views[1]),
                Err(SymbolUnavailableReason::ViewExpired)
            ),
            "a released search reads as expired"
        );
        assert_eq!(store.rows.lock().expect("rows").len(), limits.views_max());
        let mut oversized = numbered(limits.views_max() + 1);
        // Fits on the wire, but exceeds this smaller server memory limit.
        oversized.pools[0].root = "x".repeat(CANDIDATE_BYTES_MAX - 8192);
        let refused = store
            .save(
                &params(),
                &oversized,
                None,
                RetainedViewLimits::new(limits.views_max(), CANDIDATE_BYTES_MAX - 8192),
                now,
            )
            .expect_err("oversized search");
        assert!(
            refused.to_string().contains("exceeds server.limits.memory"),
            "{refused}"
        );
        assert_eq!(
            store.rows.lock().expect("rows").len(),
            limits.views_max(),
            "an oversized search releases nothing"
        );
        let fitted = store
            .save(&params(), &oversized, None, limits, now)
            .expect("freeing older views and spare table capacity makes room");
        assert!(matches!(selected(&fitted), Ok(Some(_))));
        assert!(matches!(
            selected(&views[2]),
            Err(SymbolUnavailableReason::ViewExpired)
        ));
    }

    #[test]
    fn captured_search_refuses_changed_query_scope_limit_and_unknown_view() {
        let store = CandidateViews::default();
        let now = SystemTime::UNIX_EPOCH;
        let view = store
            .save(&params(), &captured(), None, limits(), now)
            .expect("capture");
        for changed in [
            json!({"query":"other","scope":"all","max_results":2}),
            json!({"query":"beacon","scope":"local","max_results":2}),
            json!({"query":"beacon","scope":"all","max_results":3}),
        ] {
            let mut request: SearchParams = serde_json::from_value(changed).expect("search");
            request.view = Some(view.id.clone());
            assert!(matches!(
                store.selected(&request, now),
                Ok(Err(SymbolUnavailableReason::ViewContext))
            ));
        }
        let mut request = params();
        request.view = Some(CapturedViewId::parse("claims.unknown").expect("key"));
        assert!(matches!(
            store.selected(&request, now),
            Ok(Err(SymbolUnavailableReason::ViewContext))
        ));
    }

    #[test]
    fn captured_search_refuses_duplicate_backend_view_ids_and_invalid_expiry() {
        let mut captured = captured();
        captured.pools[1].view.id = captured.pools[0].view.id.clone();
        assert_eq!(
            captured_view(&captured).expect_err("ambiguous view").slug(),
            errors::server::read_invalid::SLUG
        );
        captured.pools[1].view.id = CapturedViewId::parse("claims.api").expect("key");
        captured.pools[1].view.expires_at = "not-a-time".to_owned();
        let error = captured_view(&captured).expect_err("expiry");
        assert_eq!(error.slug(), errors::mcp::forward_failed::SLUG);
        assert!(error.source().is_some());
    }

    #[test]
    fn captured_search_bounds_full_escaped_context_before_retention() {
        let mut captured = captured();
        captured.pools[1].root = "\u{0001}".repeat(CANDIDATE_BYTES_MAX / 4);
        let store = CandidateViews::default();
        let refused = store
            .save(&params(), &captured, None, limits(), SystemTime::UNIX_EPOCH)
            .expect_err("the escaped search passes the bound");
        assert_eq!(refused.slug(), errors::mcp::search_hits_too_large::SLUG);
        assert!(store.rows.lock().expect("rows").is_empty());
    }

    /// The bound counts the bytes of the encoded hits, and its refusal names whose hits
    /// passed it.
    #[test]
    fn hits_past_the_bound_of_a_combined_search_are_refused_by_name() {
        let hits = "\u{0001}".repeat(CANDIDATE_BYTES_MAX / 6 + 1);
        assert!(hits.len() < CANDIDATE_BYTES_MAX);
        let refused = combined_hits(&hits).expect_err("the combined bound");
        assert_eq!(refused.slug(), errors::mcp::search_hits_too_large::SLUG);
        assert!(
            refused
                .to_string()
                .contains("all searched projects together"),
            "{refused}"
        );
        assert!(
            refused
                .to_string()
                .contains(&CANDIDATE_BYTES_MAX.to_string()),
            "{refused}"
        );
    }

    fn selected_view(store: &CandidateViews, view: &CapturedView) -> bool {
        let mut request = params();
        request.view = Some(view.id.clone());
        matches!(
            store.selected(&request, SystemTime::UNIX_EPOCH),
            Ok(Ok(Some(_)))
        )
    }

    #[test]
    fn candidate_retention_uses_configured_count_and_lru() {
        let store = CandidateViews::default();
        let now = SystemTime::UNIX_EPOCH;
        let limits = RetainedViewLimits::new(2, 1 << 20);
        let first = store
            .save(&params(), &numbered(0), None, limits, now)
            .expect("first");
        let second = store
            .save(&params(), &numbered(1), None, limits, now)
            .expect("second");
        assert!(selected_view(&store, &first));
        let third = store
            .save(&params(), &numbered(2), None, limits, now)
            .expect("third");
        assert!(selected_view(&store, &first));
        assert!(!selected_view(&store, &second));
        assert!(selected_view(&store, &third));
    }

    #[test]
    fn candidate_retention_accepts_more_than_the_default_count() {
        let store = CandidateViews::default();
        let limits = RetainedViewLimits::new(257, 1 << 20);
        let views: Vec<_> = (0..257)
            .map(|serial| {
                store
                    .save(
                        &params(),
                        &numbered(serial),
                        None,
                        limits,
                        SystemTime::UNIX_EPOCH,
                    )
                    .expect("configured capture")
            })
            .collect();
        assert!(selected_view(&store, &views[0]));
        assert!(selected_view(&store, &views[256]));
        assert_eq!(store.rows.lock().expect("rows").len(), 257);
    }

    #[test]
    fn candidate_retention_uses_configured_bytes_and_preserves_views_on_refusal() {
        let store = CandidateViews::default();
        let limits = RetainedViewLimits::new(256, 1 << 20);
        let mut views = Vec::new();
        for serial in 0..20 {
            let mut captured = numbered(serial);
            captured.pools[0].root = "x".repeat(100 << 10);
            views.push(
                store
                    .save(&params(), &captured, None, limits, SystemTime::UNIX_EPOCH)
                    .expect("bounded capture"),
            );
        }
        assert!(!selected_view(&store, &views[0]));
        assert!(selected_view(&store, &views[19]));
        let before = {
            let rows = store.rows.lock().expect("rows");
            assert!(
                retained_row_bytes(&rows, rows.capacity(), 0).expect("bytes") <= limits.bytes_max()
            );
            rows.iter().map(|row| row.key.clone()).collect::<Vec<_>>()
        };
        let mut oversized = numbered(20);
        oversized.pools[0].root = "x".repeat(2 << 20);
        assert!(
            store
                .save(&params(), &oversized, None, limits, SystemTime::UNIX_EPOCH)
                .is_err()
        );
        assert_eq!(
            store
                .rows
                .lock()
                .expect("rows")
                .iter()
                .map(|row| row.key.clone())
                .collect::<Vec<_>>(),
            before
        );
    }

    #[test]
    fn candidate_retention_accepts_more_than_the_old_aggregate_byte_bound() {
        let store = CandidateViews::default();
        let limits = RetainedViewLimits::new(2, 64 << 20);
        let mut views = Vec::new();
        for serial in 0..2 {
            let mut captured = numbered(serial);
            captured.pools[0].root = "x".repeat(9 << 20);
            views.push(
                store
                    .save(&params(), &captured, None, limits, SystemTime::UNIX_EPOCH)
                    .expect("capture below the message bound"),
            );
        }
        assert!(views.iter().all(|view| selected_view(&store, view)));
    }
}
