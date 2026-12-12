use super::{CANDIDATE_BYTES_MAX, RiftProxy, invalid};
use rift_error::{RiftError, errors};
use rift_protocol::identity::{SymbolAddressNamespace, SymbolFqdn};
use rift_protocol::mcp_edges::{EdgesParams, EdgesResult, SymbolEdges};
use rift_protocol::mcp_flows::{FlowsResult, FlowsToolParams};
use rift_protocol::mcp_symbol::{SymbolsParams, SymbolsResult};
use rift_protocol::symbol_read::{SymbolFqdns, SymbolUnavailableReason};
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
        let backend = self.symbols_backend(request, &params)?;
        let key = symbol_backend(&params)?.or_else(|| {
            self.backends
                .iter()
                .find_map(|(key, selected)| std::ptr::eq(selected, backend).then(|| key.clone()))
        });
        let name = key.as_deref().unwrap_or("local");
        let dispatched = dispatch_symbols(&params, name)?;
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
        let mut answer: SymbolsResult =
            serde_json::from_value(result.structured_content.clone().ok_or_else(|| {
                invalid(
                    "structuredContent",
                    "project response has no structured result",
                )
            })?)
            .map_err(|source| errors::mcp::forward_failed().source(source).error())?;
        if !answer.is_valid_for_request(&dispatched) {
            return Err(invalid("fqdn", "the project answered another symbol"));
        }
        for entry in &mut answer.symbols {
            super::super::identity::qualify_symbol_result(entry, name)?;
        }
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

    pub(in crate::proxy) fn symbols_backend(
        &self,
        request: &CallToolRequestParams,
        params: &SymbolsParams,
    ) -> Result<&Self, RiftError> {
        let key = symbol_backend(params)?;
        if let Some(key) = &key {
            self.project_backend(request, key)?;
        }
        if let Some(source) = params.source.as_ref()
            && source.namespace() == rift_protocol::identity::SourceNamespace::Local
        {
            let backend = self
                .source_backend(source)
                .map_err(|error| invalid("source", &error.message))?;
            return match self
                .backends
                .iter()
                .find(|(_, selected)| std::ptr::eq(*selected, backend))
            {
                Some((key, _)) => self.project_backend(request, key),
                None => Ok(backend),
            };
        }
        match key {
            Some(key) => self.project_backend(request, &key),
            None => Ok(self),
        }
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
            let owner = id.namespace();
            refuse_local_registry(&owner, params.has_registry())?;
            let key = super::super::identity::backend_key(&owner);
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
            let ids = SymbolFqdns::new(group.ids.iter().map(|(_, _, id)| id.clone()).collect())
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
        let Ok(params) = serde_json::from_value::<FlowsToolParams>(arguments.clone().into()) else {
            return Ok(Some(self.forward_read(request.clone()).await?));
        };
        let from = SymbolFqdn::parse(params.from.as_str())?;
        let to = SymbolFqdn::parse(params.to.as_str())?;
        if from.namespace() != to.namespace() {
            return Err(invalid("to", "a flow joins symbols of one owner"));
        }
        refuse_local_registry(&from.namespace(), params.registry.is_some())?;
        let key = super::super::identity::backend_key(&from.namespace());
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
            if !decoded.is_valid_for_request(&dispatched.clone().into()) {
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
    backend: &str,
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
    params = dispatch_symbols(&params, backend)?;
    request_with_arguments(request, &params)
}

fn symbol_backend(params: &SymbolsParams) -> Result<Option<String>, RiftError> {
    let Some(source) = params.source.as_ref() else {
        return Ok(None);
    };
    if source.namespace() != rift_protocol::identity::SourceNamespace::Local {
        return Ok(None);
    }
    let project = source.selector("project").unwrap_or("local");
    let profile = source.selector("profile");
    if (project != "local" && !rift_protocol::identity::valid_registration_name(project))
        || profile.is_some_and(|profile| !rift_protocol::identity::valid_registration_name(profile))
    {
        return Err(invalid(
            "source",
            "project and profile selectors require canonical registration names",
        ));
    }
    Ok(match (project, profile) {
        ("local", None) => None,
        ("local", Some(profile)) => Some(super::super::identity::profile_key(profile)),
        (project, Some(profile)) => Some(super::super::identity::project_profile_key(
            project, profile,
        )),
        (project, None) => Some(project.to_owned()),
    })
}

fn dispatch_symbols(params: &SymbolsParams, backend: &str) -> Result<SymbolsParams, RiftError> {
    let selected = symbol_backend(params)?;
    if selected
        .as_deref()
        .is_some_and(|selected| selected != backend)
    {
        return Err(invalid(
            "source",
            "source selectors conflict with the selected project",
        ));
    }
    let mut dispatched = params.clone();
    if let Some(source) = &params.source {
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
            dispatched.source = Some(uri.build()?);
        }
    }
    Ok(dispatched)
}

fn refuse_local_registry(
    owner: &SymbolAddressNamespace,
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

/// The symbols of one list a project answers: its backend key, absent for the primary
/// project, and each symbol's position in the list, its FQDN, and the FQDN sent to the project.
struct ProjectIds {
    key: Option<String>,
    ids: Vec<(usize, SymbolFqdn, SymbolFqdn)>,
}

/// One tool's list read the proxy splits by project: its parameters, answer, and entries.
trait ListRead: serde::Serialize + Sized {
    /// The answer one project returns.
    type Answer: serde::de::DeserializeOwned + serde::Serialize + crate::output::Render;
    /// One symbol's entry of the answer.
    type Entry;
    /// The request field that names the symbols.
    const FIELD: &'static str;

    fn ids(&self) -> &SymbolFqdns;
    fn has_registry(&self) -> bool;
    /// The same request naming `ids`.
    fn with_ids(&self, ids: SymbolFqdns) -> Self;
    /// Whether `answer` holds one valid entry per requested symbol, in request order.
    fn answers(&self, answer: &Self::Answer) -> bool;
    fn entries(answer: Self::Answer) -> Vec<Self::Entry>;
    fn answer(entries: Vec<Self::Entry>) -> Self::Answer;
    /// `entry` with its identities qualified with `backend`.
    fn qualify(entry: &mut Self::Entry, backend: &str) -> Result<(), RiftError>;
    /// The entry of `fqdn` when its project's read failed.
    fn unavailable(id: SymbolFqdn) -> Self::Entry;
}

impl ListRead for EdgesParams {
    type Answer = EdgesResult;
    type Entry = SymbolEdges;
    const FIELD: &'static str = "fqdn";

    fn ids(&self) -> &SymbolFqdns {
        &self.fqdn
    }

    fn has_registry(&self) -> bool {
        self.registry.is_some()
    }

    fn with_ids(&self, ids: SymbolFqdns) -> Self {
        let mut request = self.clone();
        request.fqdn = ids;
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

    fn unavailable(id: SymbolFqdn) -> SymbolEdges {
        SymbolEdges::unavailable(id, SymbolUnavailableReason::ReadFailed)
    }
}
