use super::{CANDIDATE_BYTES_MAX, RiftProxy, invalid};
use rift_error::{RiftError, errors};
use rift_protocol::identity::{Registry, SymbolAddressOwner, SymbolIdentity};
use rift_protocol::mcp_edges::{EdgesParams, EdgesResult, SymbolEdges};
use rift_protocol::mcp_facets::{FacetsEntry, FacetsResult};
use rift_protocol::mcp_flows::{FlowsParams, FlowsResult};
use rift_protocol::mcp_symbol::{SymbolResult, SymbolsParams, SymbolsResult};
use rift_protocol::read::{FacetsParams, SymbolId};
use rift_protocol::symbol_read::{SymbolIds, SymbolUnavailableReason};
use rmcp::handler::server::tool::IntoCallToolResult;
use rmcp::model::{
    CallToolRequest, CallToolRequestParams, CallToolResponse, ClientRequest, ServerResult,
};

impl RiftProxy {
    /// Routes one read to the project whose owner its identities or scope name, with those
    /// identities dispatched to that project's own `local` owner. `None` leaves the request
    /// to the next route.
    pub(in crate::proxy) async fn routed_read(
        &self,
        request: &CallToolRequestParams,
    ) -> Result<Option<Result<CallToolResponse, rmcp::ErrorData>>, RiftError> {
        match request.name.as_ref() {
            "symbols" => self.symbol_read(request).await,
            "edges" => self.edge_read(request).await,
            "flows" => self.flow_read(request).await,
            "search" => self.query_forward(request).await.map(Some),
            "facets" => self.project_facets(request).await,
            _ => Ok(None),
        }
    }

    /// Reads each requested symbol from the project its owner names, one forwarded read per
    /// project, and answers the entries in request order.
    async fn symbol_read(
        &self,
        request: &CallToolRequestParams,
    ) -> Result<Option<Result<CallToolResponse, rmcp::ErrorData>>, RiftError> {
        let arguments = request.arguments.clone().unwrap_or_default();
        super::super::encode_bounded(&arguments, CANDIDATE_BYTES_MAX)
            .map_err(|source| errors::mcp::forward_failed().source(source).error())?;
        let Ok(params) = serde_json::from_value::<SymbolsParams>(arguments.into()) else {
            // The owning router supplies its cached canonical examples before the typed
            // method is entered.
            return Ok(Some(self.forward_read(request.clone()).await?));
        };
        self.list_read(request, &params).await.map(Some)
    }

    /// Reads the edges of each requested symbol from the project its owner names, one
    /// forwarded read per project, and answers the entries in request order.
    async fn edge_read(
        &self,
        request: &CallToolRequestParams,
    ) -> Result<Option<Result<CallToolResponse, rmcp::ErrorData>>, RiftError> {
        let arguments = request.arguments.clone().unwrap_or_default();
        super::super::encode_bounded(&arguments, CANDIDATE_BYTES_MAX)
            .map_err(|source| errors::mcp::forward_failed().source(source).error())?;
        let Ok(params) = serde_json::from_value::<EdgesParams>(arguments.into()) else {
            return Ok(Some(self.forward_read(request.clone()).await?));
        };
        self.list_read(request, &params).await.map(Some)
    }

    /// Reads one list of symbols split by the project each owner names: one forwarded request
    /// per project, all in flight together, each answer's entries qualified back and placed at
    /// their symbols' positions. A list one project answers keeps that project's response,
    /// refusals included; in a list several projects answer, a project's failed read is the
    /// typed unavailable entry of each of its symbols, and the other entries stand.
    async fn list_read<P: ListRead>(
        &self,
        request: &CallToolRequestParams,
        params: &P,
    ) -> Result<Result<CallToolResponse, rmcp::ErrorData>, RiftError> {
        let mut groups: Vec<ProjectIds> = Vec::new();
        for (position, id) in params.ids().iter().enumerate() {
            let identity = SymbolIdentity::parse(id.as_str())?;
            refuse_local_registry(identity.owner(), params.registry())?;
            let key = super::super::identity::backend_key(identity.owner());
            let name = key.as_deref().unwrap_or("local");
            let dispatched = super::super::identity::dispatch_id(id, name)?;
            match groups.iter_mut().find(|group| group.key == key) {
                Some(group) => group.ids.push((position, id.clone(), dispatched)),
                None => groups.push(ProjectIds {
                    key,
                    ids: vec![(position, id.clone(), dispatched)],
                }),
            }
        }
        let mut forwarded = Vec::with_capacity(groups.len());
        for group in &groups {
            let backend = match group.key {
                Some(ref key) => self.project_backend(request, key)?,
                None => self,
            };
            let ids = SymbolIds::new(group.ids.iter().map(|(_, _, id)| id.clone()).collect())
                .map_err(|violation| invalid(P::FIELD, &violation.to_string()))?;
            let dispatched = params.with_ids(ids);
            let upstream = request_with_arguments(request, &dispatched)?;
            forwarded.push(async move { (dispatched, backend.forward_read(upstream).await) });
        }
        let answers = futures_util::future::join_all(forwarded).await;
        let alone = groups.len() == 1;
        let mut entries: Vec<Option<P::Entry>> = std::iter::repeat_with(|| None)
            .take(params.ids().as_slice().len())
            .collect();
        let mut meta = None;
        for (group, (dispatched, response)) in groups.iter().zip(answers) {
            let name = group.key.as_deref().unwrap_or("local");
            let answered = match response {
                Ok(Ok(CallToolResponse::Complete(result))) if result.is_error != Some(true) => {
                    Some(result)
                }
                response if alone => return response,
                _ => None,
            };
            let Some(result) = answered else {
                for (position, id, _) in &group.ids {
                    entries[*position] = Some(P::unavailable(id.clone()));
                }
                continue;
            };
            super::super::encode_bounded(&result, CANDIDATE_BYTES_MAX)
                .map_err(|source| errors::mcp::forward_failed().source(source).error())?;
            let value = result.structured_content.clone().ok_or_else(|| {
                invalid(
                    "structuredContent",
                    "project response has no structured result",
                )
            })?;
            let answer: P::Answer = serde_json::from_value(value)
                .map_err(|source| errors::mcp::forward_failed().source(source).error())?;
            if !dispatched.answers(&answer) {
                return Err(invalid(P::FIELD, "the project answered another symbol"));
            }
            for ((position, _, _), mut entry) in group.ids.iter().zip(P::entries(answer)) {
                P::qualify(&mut entry, name)?;
                entries[*position] = Some(entry);
            }
            if meta.is_none() {
                meta.clone_from(&result.meta);
            }
        }
        let entries = entries
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| invalid(P::FIELD, "a project answered no entry for a symbol"))?;
        let response = crate::output::Json(P::answer(entries))
            .into_call_tool_result()
            .map(|mut response| {
                if let CallToolResponse::Complete(result) = &mut response {
                    result.meta = meta;
                }
                response
            });
        bounded_response(response)
    }

    /// Reads the flows between a pair of symbols from the project that owns both, with the
    /// pair dispatched to that project's own `local` owner.
    async fn flow_read(
        &self,
        request: &CallToolRequestParams,
    ) -> Result<Option<Result<CallToolResponse, rmcp::ErrorData>>, RiftError> {
        let arguments = request.arguments.clone().unwrap_or_default();
        super::super::encode_bounded(&arguments, CANDIDATE_BYTES_MAX)
            .map_err(|source| errors::mcp::forward_failed().source(source).error())?;
        let Ok(params) = serde_json::from_value::<FlowsParams>(arguments.clone().into()) else {
            return Ok(Some(self.forward_read(request.clone()).await?));
        };
        let from = SymbolIdentity::parse(params.from.as_str())?;
        let to = SymbolIdentity::parse(params.to.as_str())?;
        if from.owner() != to.owner() {
            return Err(invalid("to", "a flow joins symbols of one owner"));
        }
        refuse_local_registry(from.owner(), params.registry.as_ref())?;
        let key = super::super::identity::backend_key(from.owner());
        let name = key.as_deref().unwrap_or("local");
        let backend = match key {
            Some(ref key) => self.project_backend(request, key)?,
            None => self,
        };
        let mut dispatched = params.clone();
        dispatched.from = super::super::identity::dispatch_id(&params.from, name)?;
        dispatched.to = super::super::identity::dispatch_id(&params.to, name)?;
        let mut response = backend
            .forward_read(request_with_arguments(request, &dispatched)?)
            .await?;
        if let Ok(CallToolResponse::Complete(result)) = &response
            && result.is_error != Some(true)
        {
            super::super::encode_bounded(result, CANDIDATE_BYTES_MAX)
                .map_err(|source| errors::mcp::forward_failed().source(source).error())?;
            let value = result.structured_content.clone().ok_or_else(|| {
                invalid(
                    "structuredContent",
                    "captured response has no structured result",
                )
            })?;
            let mut decoded: FlowsResult = serde_json::from_value(value)
                .map_err(|source| errors::mcp::forward_failed().source(source).error())?;
            if !decoded.is_valid_for_request(&dispatched) {
                return Err(invalid("from", "the project answered another pair"));
            }
            super::super::identity::qualify_flows(&mut decoded, name)?;
            let meta = result.meta.clone();
            response = bounded_response(crate::output::Json(decoded).into_call_tool_result().map(
                |mut response| {
                    if let CallToolResponse::Complete(result) = &mut response {
                        result.meta = meta;
                    }
                    response
                },
            ))?;
        }
        Ok(Some(response))
    }

    /// Reads the facets of each requested symbol from the project its owner names, one
    /// forwarded read per project, and answers the entries in request order. A request naming
    /// only primary project symbols goes to the primary server unchanged.
    async fn project_facets(
        &self,
        request: &CallToolRequestParams,
    ) -> Result<Option<Result<CallToolResponse, rmcp::ErrorData>>, RiftError> {
        let Ok(params) = facets_params(request) else {
            return Ok(None);
        };
        let mut primary = true;
        for id in &params.symbol {
            let identity = SymbolIdentity::parse(id.as_str())?;
            refuse_local_registry(identity.owner(), params.registry.as_ref())?;
            primary &= super::super::identity::backend_key(identity.owner()).is_none();
        }
        if primary {
            return Ok(None);
        }
        self.list_read(request, &params).await.map(Some)
    }

    fn project_backend(
        &self,
        request: &CallToolRequestParams,
        name: &str,
    ) -> Result<&Self, RiftError> {
        self.backends
            .get(name)
            .ok_or_else(|| self.extra.refusal(name, &request.name, "scope"))
    }

    pub(in crate::proxy) async fn forward_read(
        &self,
        request: CallToolRequestParams,
    ) -> Result<Result<CallToolResponse, rmcp::ErrorData>, RiftError> {
        self.forward_registered(
            ClientRequest::CallToolRequest(CallToolRequest::new(request)),
            |result| match result {
                ServerResult::CallToolResult(result) => Some(CallToolResponse::Complete(result)),
                ServerResult::InputRequiredResult(result) => {
                    Some(CallToolResponse::InputRequired(result))
                }
                ServerResult::CreateTaskResult(result) => Some(CallToolResponse::Task(result)),
                _ => None,
            },
        )
        .await
    }
}

fn facets_params(request: &CallToolRequestParams) -> serde_json::Result<FacetsParams> {
    serde_json::from_value(request.arguments.clone().unwrap_or_default().into())
}

fn refuse_local_registry(
    owner: &SymbolAddressOwner,
    registry: Option<&Registry>,
) -> Result<(), RiftError> {
    if owner.is_local() && registry.is_some() {
        return Err(invalid(
            "registry",
            "a local symbol has no defining registry",
        ));
    }
    Ok(())
}

/// `request` with its selector dispatched to `backend`'s own `local` owner.
#[cfg(test)]
pub(in crate::proxy) fn dispatch_facets_request(
    request: &CallToolRequestParams,
    backend: &str,
) -> Result<CallToolRequestParams, RiftError> {
    let mut params = facets_params(request).map_err(|source| {
        errors::mcp::parameter_invalid()
            .tool("facets")
            .field("arguments")
            .accepted(source.to_string())
            .error()
    })?;
    let mut dispatched = Vec::with_capacity(params.symbol.as_slice().len());
    for id in &params.symbol {
        let identity = SymbolIdentity::parse(id.as_str())?;
        refuse_local_registry(identity.owner(), params.registry.as_ref())?;
        dispatched.push(super::super::identity::dispatch_id(id, backend)?);
    }
    params.symbol = SymbolIds::new(dispatched)
        .map_err(|violation| invalid("symbol", &violation.to_string()))?;
    request_with_arguments(request, &params)
}

fn bounded_response(
    response: Result<CallToolResponse, rmcp::ErrorData>,
) -> Result<Result<CallToolResponse, rmcp::ErrorData>, RiftError> {
    if let Ok(CallToolResponse::Complete(result)) = &response {
        super::super::encode_bounded(result, CANDIDATE_BYTES_MAX)
            .map_err(|source| errors::mcp::forward_failed().source(source).error())?;
    }
    Ok(response)
}

fn request_with_arguments(
    request: &CallToolRequestParams,
    params: &impl serde::Serialize,
) -> Result<CallToolRequestParams, RiftError> {
    let mut upstream = request.clone();
    let value = serde_json::to_value(params)
        .map_err(|source| errors::mcp::forward_failed().source(source).error())?;
    upstream.arguments = Some(
        value
            .as_object()
            .cloned()
            .ok_or_else(|| invalid("arguments", "request arguments are not an object"))?,
    );
    Ok(upstream)
}

/// The symbols of one list a project answers: its backend key, absent for the primary
/// project, and each symbol's position in the list, its ID, and its dispatched ID.
struct ProjectIds {
    key: Option<String>,
    ids: Vec<(usize, SymbolId, SymbolId)>,
}

/// One tool's list read the proxy splits by project: its parameters, answer, and entries.
trait ListRead: serde::Serialize + Sized {
    /// The answer one project returns.
    type Answer: serde::de::DeserializeOwned + serde::Serialize + crate::output::Render;
    /// One symbol's entry of the answer.
    type Entry;
    /// The request field that names the symbols.
    const FIELD: &'static str;

    fn ids(&self) -> &SymbolIds;
    fn registry(&self) -> Option<&Registry>;
    /// The same request naming `ids`.
    fn with_ids(&self, ids: SymbolIds) -> Self;
    /// Whether `answer` holds one valid entry per requested symbol, in request order.
    fn answers(&self, answer: &Self::Answer) -> bool;
    fn entries(answer: Self::Answer) -> Vec<Self::Entry>;
    fn answer(entries: Vec<Self::Entry>) -> Self::Answer;
    /// `entry` with its identities qualified with `backend`.
    fn qualify(entry: &mut Self::Entry, backend: &str) -> Result<(), RiftError>;
    /// The entry of `id` when its project's read failed.
    fn unavailable(id: SymbolId) -> Self::Entry;
}

impl ListRead for SymbolsParams {
    type Answer = SymbolsResult;
    type Entry = SymbolResult;
    const FIELD: &'static str = "id";

    fn ids(&self) -> &SymbolIds {
        &self.id
    }

    fn registry(&self) -> Option<&Registry> {
        self.registry.as_ref()
    }

    fn with_ids(&self, ids: SymbolIds) -> Self {
        let mut request = self.clone();
        request.id = ids;
        request
    }

    fn answers(&self, answer: &SymbolsResult) -> bool {
        answer.is_valid_for_request(self)
    }

    fn entries(answer: SymbolsResult) -> Vec<SymbolResult> {
        answer.symbols
    }

    fn answer(symbols: Vec<SymbolResult>) -> SymbolsResult {
        SymbolsResult { symbols }
    }

    fn qualify(entry: &mut SymbolResult, backend: &str) -> Result<(), RiftError> {
        super::super::identity::qualify_symbol_result(entry, backend)
    }

    fn unavailable(id: SymbolId) -> SymbolResult {
        SymbolResult::Unavailable {
            id,
            revision: None,
            reason: SymbolUnavailableReason::ReadFailed,
            warnings: Vec::new(),
        }
    }
}

impl ListRead for EdgesParams {
    type Answer = EdgesResult;
    type Entry = SymbolEdges;
    const FIELD: &'static str = "id";

    fn ids(&self) -> &SymbolIds {
        &self.id
    }

    fn registry(&self) -> Option<&Registry> {
        self.registry.as_ref()
    }

    fn with_ids(&self, ids: SymbolIds) -> Self {
        let mut request = self.clone();
        request.id = ids;
        request
    }

    fn answers(&self, answer: &EdgesResult) -> bool {
        answer.is_valid_for_request(self)
    }

    fn entries(answer: EdgesResult) -> Vec<SymbolEdges> {
        answer.symbols
    }

    fn answer(symbols: Vec<SymbolEdges>) -> EdgesResult {
        EdgesResult { symbols }
    }

    fn qualify(entry: &mut SymbolEdges, backend: &str) -> Result<(), RiftError> {
        super::super::identity::qualify_symbol_edges(entry, backend)
    }

    fn unavailable(id: SymbolId) -> SymbolEdges {
        SymbolEdges::unavailable(id, SymbolUnavailableReason::ReadFailed)
    }
}

impl ListRead for FacetsParams {
    type Answer = FacetsResult;
    type Entry = FacetsEntry;
    const FIELD: &'static str = "symbol";

    fn ids(&self) -> &SymbolIds {
        &self.symbol
    }

    fn registry(&self) -> Option<&Registry> {
        self.registry.as_ref()
    }

    fn with_ids(&self, ids: SymbolIds) -> Self {
        let mut request = self.clone();
        request.symbol = ids;
        request
    }

    fn answers(&self, answer: &FacetsResult) -> bool {
        answer.symbols.len() == self.symbol.as_slice().len()
            && answer.symbols.iter().zip(&self.symbol).all(|(entry, id)| {
                entry.symbol() == id
                    && match entry {
                        FacetsEntry::Read(facets) => {
                            SymbolIdentity::parse(id.as_str()).is_ok_and(|identity| {
                                facets.revision.answers_for_symbol(&identity, None)
                            })
                        }
                        FacetsEntry::Unavailable(_) => true,
                    }
            })
    }

    fn entries(answer: FacetsResult) -> Vec<FacetsEntry> {
        answer.symbols
    }

    fn answer(symbols: Vec<FacetsEntry>) -> FacetsResult {
        FacetsResult { symbols }
    }

    fn qualify(entry: &mut FacetsEntry, backend: &str) -> Result<(), RiftError> {
        match entry {
            FacetsEntry::Read(facets) => super::super::identity::qualify_facets(facets, backend),
            FacetsEntry::Unavailable(unavailable) => {
                super::super::identity::qualify_id(&mut unavailable.symbol, backend)
            }
        }
    }

    fn unavailable(id: SymbolId) -> FacetsEntry {
        FacetsEntry::unavailable(id, SymbolUnavailableReason::ReadFailed)
    }
}
