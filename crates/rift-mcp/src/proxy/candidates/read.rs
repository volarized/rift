use super::{CANDIDATE_BYTES_MAX, RiftProxy, invalid};
use rift_error::{RiftError, errors};
use rift_protocol::identity::{Registry, SymbolAddressOwner, SymbolIdentity};
use rift_protocol::mcp_edges::{EdgesParams, EdgesResult};
use rift_protocol::mcp_facets::FacetsResult;
use rift_protocol::mcp_flows::{FlowsParams, FlowsResult};
use rift_protocol::mcp_symbol::{SymbolsParams, SymbolsResult};
use rift_protocol::read::{FacetsParams, SymbolId};
use rift_protocol::symbol_read::SymbolIds;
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
    /// symbol, and answers the entries in request order.
    async fn symbol_read(
        &self,
        request: &CallToolRequestParams,
    ) -> Result<Option<Result<CallToolResponse, rmcp::ErrorData>>, RiftError> {
        let arguments = request.arguments.clone().unwrap_or_default();
        super::super::encode_bounded(&arguments, CANDIDATE_BYTES_MAX)
            .map_err(|source| errors::mcp::forward_failed().source(source).error())?;
        let params: SymbolsParams = match serde_json::from_value(arguments.clone().into()) {
            Ok(params) => params,
            Err(_) => {
                // The owning router supplies its cached canonical examples before the
                // typed method is entered.
                return Ok(Some(self.forward_read(request.clone()).await?));
            }
        };
        let mut symbols = Vec::with_capacity(params.id.as_slice().len());
        let mut meta = None;
        for id in &params.id {
            let identity = SymbolIdentity::parse(id.as_str())?;
            refuse_local_registry(identity.owner(), params.registry.as_ref())?;
            let key = super::super::identity::backend_key(identity.owner());
            let name = key.as_deref().unwrap_or("local");
            let backend = match key {
                Some(ref key) => self.project_backend(request, key)?,
                None => self,
            };
            let mut dispatched = params.clone();
            dispatched.id = SymbolIds::one(super::super::identity::dispatch_id(id, name)?);
            let response = backend
                .forward_read(request_with_arguments(request, &dispatched)?)
                .await?;
            let Ok(CallToolResponse::Complete(result)) = &response else {
                return Ok(Some(response));
            };
            if result.is_error == Some(true) {
                return Ok(Some(response));
            }
            let mut decoded = decode_symbol(result)?;
            validate_symbol(&dispatched, &decoded)?;
            let mut requested = params.clone();
            requested.id = SymbolIds::one(id.clone());
            for symbol in &mut decoded.symbols {
                super::super::identity::qualify_symbol_result(symbol, name)?;
            }
            validate_symbol(&requested, &decoded)?;
            symbols.append(&mut decoded.symbols);
            if meta.is_none() {
                meta.clone_from(&result.meta);
            }
        }
        Ok(Some(symbol_response(SymbolsResult { symbols }, meta)?))
    }

    /// Reads the edges of each requested symbol from the project its owner names, one
    /// forwarded read per symbol, and answers the entries in request order.
    async fn edge_read(
        &self,
        request: &CallToolRequestParams,
    ) -> Result<Option<Result<CallToolResponse, rmcp::ErrorData>>, RiftError> {
        let arguments = request.arguments.clone().unwrap_or_default();
        super::super::encode_bounded(&arguments, CANDIDATE_BYTES_MAX)
            .map_err(|source| errors::mcp::forward_failed().source(source).error())?;
        let Ok(params) = serde_json::from_value::<EdgesParams>(arguments.clone().into()) else {
            return Ok(Some(self.forward_read(request.clone()).await?));
        };
        let mut symbols = Vec::with_capacity(params.id.as_slice().len());
        let mut meta = None;
        for id in &params.id {
            let identity = SymbolIdentity::parse(id.as_str())?;
            refuse_local_registry(identity.owner(), params.registry.as_ref())?;
            let key = super::super::identity::backend_key(identity.owner());
            let name = key.as_deref().unwrap_or("local");
            let backend = match key {
                Some(ref key) => self.project_backend(request, key)?,
                None => self,
            };
            let mut dispatched = params.clone();
            dispatched.id = SymbolIds::one(super::super::identity::dispatch_id(id, name)?);
            let response = backend
                .forward_read(request_with_arguments(request, &dispatched)?)
                .await?;
            let Ok(CallToolResponse::Complete(result)) = &response else {
                return Ok(Some(response));
            };
            if result.is_error == Some(true) {
                return Ok(Some(response));
            }
            super::super::encode_bounded(result, CANDIDATE_BYTES_MAX)
                .map_err(|source| errors::mcp::forward_failed().source(source).error())?;
            let value = result.structured_content.clone().ok_or_else(|| {
                invalid(
                    "structuredContent",
                    "captured response has no structured result",
                )
            })?;
            let mut decoded: EdgesResult = serde_json::from_value(value)
                .map_err(|source| errors::mcp::forward_failed().source(source).error())?;
            if !decoded.is_valid_for_request(&dispatched) {
                return Err(invalid("id", "the project answered another symbol"));
            }
            for entry in &mut decoded.symbols {
                super::super::identity::qualify_symbol_edges(entry, name)?;
            }
            symbols.append(&mut decoded.symbols);
            if meta.is_none() {
                meta.clone_from(&result.meta);
            }
        }
        let response = crate::output::Json(EdgesResult { symbols })
            .into_call_tool_result()
            .map(|mut response| {
                if let CallToolResponse::Complete(result) = &mut response {
                    result.meta = meta;
                }
                response
            });
        Ok(Some(bounded_response(response)?))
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

    /// Reads the facets of an accepted project or profile from its own server.
    async fn project_facets(
        &self,
        request: &CallToolRequestParams,
    ) -> Result<Option<Result<CallToolResponse, rmcp::ErrorData>>, RiftError> {
        let Ok(params) = facets_params(request) else {
            return Ok(None);
        };
        let identity = SymbolIdentity::parse(params.symbol.as_str())?;
        refuse_local_registry(identity.owner(), params.registry.as_ref())?;
        let Some(name) = super::super::identity::backend_key(identity.owner()) else {
            return Ok(None);
        };
        self.project_read(request, params, &name).await.map(Some)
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

    /// Forwards one read to the backend `request` selects with its identities dispatched to
    /// that backend, and qualifies the identities of the answer with `name` again.
    async fn project_read(
        &self,
        request: &CallToolRequestParams,
        mut params: FacetsParams,
        name: &str,
    ) -> Result<Result<CallToolResponse, rmcp::ErrorData>, RiftError> {
        let backend = self.project_backend(request, name)?;
        params.symbol = super::super::identity::dispatch_id(&params.symbol, name)?;
        let upstream = request_with_arguments(request, &params)?;
        let mut response = backend.forward_read(upstream).await?;
        if let Ok(CallToolResponse::Complete(result)) = &response
            && result.is_error != Some(true)
        {
            super::super::encode_bounded(result, CANDIDATE_BYTES_MAX)
                .map_err(|source| errors::mcp::forward_failed().source(source).error())?;
            let value = result.structured_content.clone().ok_or_else(|| {
                invalid(
                    "structuredContent",
                    "project response has no structured result",
                )
            })?;
            let meta = result.meta.clone();
            response = qualified_facets_response(value, &params.symbol, name)?;
            if let Ok(CallToolResponse::Complete(answered)) = &mut response {
                answered.meta = meta;
            }
        }
        Ok(response)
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
    let identity = SymbolIdentity::parse(params.symbol.as_str())?;
    refuse_local_registry(identity.owner(), params.registry.as_ref())?;
    params.symbol = super::super::identity::dispatch_id(&params.symbol, backend)?;
    request_with_arguments(request, &params)
}

fn qualified_facets_response(
    value: serde_json::Value,
    requested: &SymbolId,
    backend: &str,
) -> Result<Result<CallToolResponse, rmcp::ErrorData>, RiftError> {
    let mut result: FacetsResult = serde_json::from_value(value)
        .map_err(|source| errors::mcp::forward_failed().source(source).error())?;
    let identity = SymbolIdentity::parse(requested.as_str())?;
    if result.symbol != *requested || !result.revision.answers_for_symbol(&identity, None) {
        return Err(invalid("symbol", "the project answered another symbol"));
    }
    super::super::identity::qualify_facets(&mut result, backend)?;
    bounded_response(crate::output::Json(result).into_call_tool_result())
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

fn decode_symbol(result: &rmcp::model::CallToolResult) -> Result<SymbolsResult, RiftError> {
    super::super::encode_bounded(result, CANDIDATE_BYTES_MAX)
        .map_err(|source| errors::mcp::forward_failed().source(source).error())?;
    let value = result.structured_content.clone().ok_or_else(|| {
        invalid(
            "structuredContent",
            "captured response has no structured result",
        )
    })?;
    serde_json::from_value(value)
        .map_err(|source| errors::mcp::forward_failed().source(source).error())
}

fn symbol_response(
    decoded: SymbolsResult,
    meta: Option<rmcp::model::MetaObject>,
) -> Result<Result<CallToolResponse, rmcp::ErrorData>, RiftError> {
    let response = crate::output::Json(decoded)
        .into_call_tool_result()
        .map(|mut response| {
            if let CallToolResponse::Complete(result) = &mut response {
                result.meta = meta;
            }
            response
        });
    bounded_response(response)
}

fn validate_symbol(params: &SymbolsParams, result: &SymbolsResult) -> Result<(), RiftError> {
    if !result.is_valid_for_request(params) {
        return Err(invalid("id", "the project answered another symbol"));
    }
    Ok(())
}
