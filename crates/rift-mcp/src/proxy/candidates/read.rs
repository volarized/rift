use super::{CANDIDATE_BYTES_MAX, RiftProxy, invalid};
use rift_error::{RiftError, errors};
use rift_protocol::mcp_edges::{EdgesParams, EdgesResult};
use rift_protocol::mcp_flows::{FlowsResult, FlowsToolParams};
use rift_protocol::mcp_symbol::{SymbolsParams, SymbolsResult};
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
            "symbols" => self.candidate_read::<SymbolsParams>(request).await,
            "edges" => self.candidate_read::<EdgesParams>(request).await,
            "flows" => self.flow_read(request).await,
            "search" => self.query_forward(request).await.map(Some),
            _ => Ok(None),
        }
    }

    /// Reads candidates or candidate edges from the project that the request's source selector
    /// names, with that source dispatched to the project's own `local` selectors.
    async fn candidate_read<P: CandidateRead>(
        &self,
        request: &CallToolRequestParams,
    ) -> Result<Option<Result<CallToolResponse, rmcp::ErrorData>>, RiftError> {
        let arguments = request.arguments.clone().unwrap_or_default();
        super::super::encode_bounded(&arguments, CANDIDATE_BYTES_MAX)
            .map_err(|source| errors::mcp::forward_failed().source(source).error())?;
        let Ok(params) = serde_json::from_value::<P>(arguments.into()) else {
            // The owning router supplies its cached canonical examples before the typed
            // method is entered.
            return Ok(Some(self.forward_read(request.clone()).await?));
        };
        let backend = self.candidate_backend(request, params.context(), params.source())?;
        let name = self.backend_key(backend).unwrap_or("local");
        let dispatched = dispatch_source(&params)?;
        let response = backend
            .forward_read(request_with_arguments(request, &dispatched)?)
            .await?;
        let Ok(CallToolResponse::Complete(mut result)) = response else {
            return Ok(Some(response));
        };
        if result.is_error == Some(true) {
            return Ok(Some(Ok(CallToolResponse::Complete(result))));
        }
        super::super::encode_bounded(&result, CANDIDATE_BYTES_MAX)
            .map_err(|source| errors::mcp::forward_failed().source(source).error())?;
        let mut answer: P::Answer =
            serde_json::from_value(result.structured_content.clone().ok_or_else(|| {
                invalid(
                    "structuredContent",
                    "project response has no structured result",
                )
            })?)
            .map_err(|source| errors::mcp::forward_failed().source(source).error())?;
        if !dispatched.answers(&answer) {
            return Err(invalid("fqdn", "the project answered another symbol"));
        }
        P::qualify(&mut answer, name)?;
        let response = crate::output::Json(answer)
            .into_call_tool_result()
            .map(|mut response| {
                if let CallToolResponse::Complete(answer) = &mut response {
                    answer.meta = result.meta.take();
                }
                response
            });
        Ok(Some(bounded_response(response)?))
    }

    pub(in crate::proxy) fn candidate_backend(
        &self,
        request: &CallToolRequestParams,
        context: &rift_protocol::identity::SymbolNamespace,
        source: Option<&rift_protocol::identity::SourceAddress>,
    ) -> Result<&Self, RiftError> {
        match super::super::identity::backend_key(context) {
            Some(key) => self.project_backend(request, &key),
            None => self.source_selected_backend(request, source),
        }
    }

    pub(in crate::proxy) fn source_selected_backend(
        &self,
        request: &CallToolRequestParams,
        source: Option<&rift_protocol::identity::SourceAddress>,
    ) -> Result<&Self, RiftError> {
        let Some(source) = source
            .filter(|source| source.namespace() == rift_protocol::identity::SourceNamespace::Local)
        else {
            return Ok(self);
        };
        if let Some(key) = super::super::source::source_key(source) {
            self.project_backend(request, &key)?;
        }
        let backend = self
            .source_backend(source)
            .map_err(|error| invalid("source", &error.message))?;
        match self.backend_key(backend) {
            Some(key) => self.project_backend(request, key),
            None => Ok(backend),
        }
    }

    fn backend_key(&self, backend: &Self) -> Option<&str> {
        self.backends
            .iter()
            .find_map(|(key, selected)| std::ptr::eq(selected, backend).then_some(key.as_str()))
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
        let Ok(params) = serde_json::from_value::<FlowsToolParams>(arguments.clone().into()) else {
            return Ok(Some(self.forward_read(request.clone()).await?));
        };
        refuse_local_registry(&params.context, params.registry.is_some())?;
        let key = super::super::identity::backend_key(&params.context);
        let backend = match key {
            Some(ref key) => self.project_backend(request, key)?,
            None => self,
        };
        let mut dispatched = params.clone();
        if dispatched.context.is_local() {
            dispatched.context = rift_protocol::identity::SymbolNamespace::Local;
        }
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
            let decoded: FlowsResult = serde_json::from_value(value)
                .map_err(|source| errors::mcp::forward_failed().source(source).error())?;
            if !decoded.is_valid_for_request(&dispatched.clone().into()) {
                return Err(invalid("from", "the project answered another pair"));
            }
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

    fn project_backend(
        &self,
        request: &CallToolRequestParams,
        name: &str,
    ) -> Result<&Self, RiftError> {
        self.backends
            .get(name)
            .ok_or_else(|| self.registrations.refusal(name, &request.name, "scope"))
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

/// Dispatches a symbol request through the same owner mapping used by list reads.
#[cfg(test)]
pub(in crate::proxy) fn dispatch_symbols_request(
    request: &CallToolRequestParams,
) -> Result<CallToolRequestParams, RiftError> {
    let mut params: SymbolsParams = serde_json::from_value(
        request.arguments.clone().unwrap_or_default().into(),
    )
    .map_err(|source| {
        errors::mcp::parameter_invalid()
            .tool("symbols")
            .field("arguments")
            .accepted(source.to_string())
            .error()
    })?;
    params = dispatch_source(&params)?;
    request_with_arguments(request, &params)
}

/// The request a backend reads: local source selectors name that backend's own root.
fn dispatch_source<P: CandidateRead>(params: &P) -> Result<P, RiftError> {
    let mut dispatched = params.clone();
    if dispatched.context().is_local() {
        *dispatched.context_mut() = rift_protocol::identity::SymbolNamespace::Local;
    }
    if let Some(source) = params.source() {
        use rift_protocol::identity::{SourceAddress, SourceNamespace};
        if source.namespace() == SourceNamespace::Local {
            let mut uri = SourceAddress::builder(SourceNamespace::Local, source.target().clone());
            for key in ["worktree", "submodule", "revision", "cached"] {
                if let Some(value) = source.selector(key) {
                    // The resource router already accepted this connection's root.
                    uri = uri.selector(key, if key == "worktree" { "local" } else { value });
                }
            }
            uri = uri.selector("project", "local");
            if let Some(range) = source.range() {
                uri = uri.range(range.clone());
            }
            *dispatched.source_mut() = Some(uri.build()?);
        }
    }
    Ok(dispatched)
}

fn refuse_local_registry(
    owner: &rift_protocol::identity::SymbolNamespace,
    has_registry: bool,
) -> Result<(), RiftError> {
    if owner.is_local() && has_registry {
        return Err(invalid(
            "registry",
            "a local symbol has no defining registry",
        ));
    }
    Ok(())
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

/// One candidate read the proxy routes by its source selector: its parameters and answer.
trait CandidateRead: serde::Serialize + serde::de::DeserializeOwned + Clone {
    /// The answer one project returns.
    type Answer: serde::de::DeserializeOwned + serde::Serialize + crate::output::Render;

    fn context(&self) -> &rift_protocol::identity::SymbolNamespace;
    fn context_mut(&mut self) -> &mut rift_protocol::identity::SymbolNamespace;
    fn source(&self) -> Option<&rift_protocol::identity::SourceAddress>;
    fn source_mut(&mut self) -> &mut Option<rift_protocol::identity::SourceAddress>;
    /// Whether `answer` holds one valid entry per requested address, in request order.
    fn answers(&self, answer: &Self::Answer) -> bool;
    /// `answer` with its local sources qualified with `backend`.
    fn qualify(answer: &mut Self::Answer, backend: &str) -> Result<(), RiftError>;
}

impl CandidateRead for SymbolsParams {
    type Answer = SymbolsResult;
    fn context(&self) -> &rift_protocol::identity::SymbolNamespace {
        &self.context
    }
    fn context_mut(&mut self) -> &mut rift_protocol::identity::SymbolNamespace {
        &mut self.context
    }

    fn source(&self) -> Option<&rift_protocol::identity::SourceAddress> {
        self.source.as_ref()
    }

    fn source_mut(&mut self) -> &mut Option<rift_protocol::identity::SourceAddress> {
        &mut self.source
    }

    fn answers(&self, answer: &SymbolsResult) -> bool {
        answer.is_valid_for_request(self)
    }

    fn qualify(answer: &mut SymbolsResult, backend: &str) -> Result<(), RiftError> {
        for entry in &mut answer.symbols {
            super::super::identity::qualify_symbol_result(entry, backend)?;
        }
        Ok(())
    }
}

impl CandidateRead for EdgesParams {
    type Answer = EdgesResult;
    fn context(&self) -> &rift_protocol::identity::SymbolNamespace {
        &self.context
    }
    fn context_mut(&mut self) -> &mut rift_protocol::identity::SymbolNamespace {
        &mut self.context
    }

    fn source(&self) -> Option<&rift_protocol::identity::SourceAddress> {
        self.source.as_ref()
    }

    fn source_mut(&mut self) -> &mut Option<rift_protocol::identity::SourceAddress> {
        &mut self.source
    }

    fn answers(&self, answer: &EdgesResult) -> bool {
        answer.is_valid_for_request(self)
    }

    fn qualify(answer: &mut EdgesResult, backend: &str) -> Result<(), RiftError> {
        for entry in &mut answer.symbols {
            super::super::identity::qualify_edges_result(entry, backend)?;
        }
        Ok(())
    }
}
