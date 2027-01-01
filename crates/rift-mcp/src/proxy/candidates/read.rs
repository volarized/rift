use super::{CANDIDATE_BYTES_MAX, RiftProxy, invalid};
use crate::context::ListedCheckouts;
use crate::failure::{McpErrorExt as _, WireFailure as _};
use rift_error::{RiftError, errors};
use rift_protocol::context::{ReadContext, Worktree};
use rift_protocol::mcp_edges::{EdgesParams, EdgesToolResult};
use rift_protocol::mcp_flows::{FlowAddress, FlowsParams, FlowsToolResult};
use rift_protocol::mcp_sources::{SourceEntry, SourceFailure};
use rift_protocol::mcp_symbol::{SymbolsParams, SymbolsResult};
use rift_protocol::revision::{Revision, RevisionPoint};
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
            "sources" => self.sources_read(request).await,
            "search" => self.query_forward(request).await.map(Some),
            "change" => self.change_read(request).await,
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
        // A context the backend refuses is answered by the backend's own refusal.
        let Ok(route) = candidate_route(params.context()) else {
            return Ok(Some(self.forward_read(request.clone()).await?));
        };
        let backend = self.candidate_backend(request, &route, params.source())?;
        let name = self.backend_key(backend).unwrap_or("local");
        let mut dispatched = dispatch_source(&params, name)?;
        let at_commit = backend.source_at_commit(dispatched.source()).await?;
        if at_commit.is_some() {
            *dispatched.source_mut() = at_commit;
        }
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
        let value = result.structured_content.clone().ok_or_else(|| {
            invalid(
                "structuredContent",
                "project response has no structured result",
            )
        })?;
        let served = backend.served_worktree().await?;
        let selected: P::Answer = selected_answer(value.clone(), served.as_ref())?;
        if !dispatched.answers(&selected) {
            return Err(invalid("symbol", "the project answered another symbol"));
        }
        let mut answer: P::Answer = serde_json::from_value(value)
            .map_err(|source| errors::mcp::forward_failed().source(source).error())?;
        P::qualify(&mut answer, name)?;
        restore_owner(P::answer_context(&mut answer), name);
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
        let backend = match super::super::identity::backend_key(context) {
            Some(key) => self.project_backend(request, &key)?,
            None => self.source_selected_backend(request, source)?,
        };
        backend.accept_checkout(request, source, &mut super::super::call_checkouts())?;
        Ok(backend)
    }

    /// Accepts `source` in a read this connection forwards. The forwarded address names no
    /// worktree, so the one `source` names is compared with the checkout this connection reads
    /// for the call. The addresses of one call share `checkouts`.
    ///
    /// # Errors
    /// Returns the refusal of [`crate::context::accept_address`].
    fn accept_checkout(
        &self,
        request: &CallToolRequestParams,
        source: Option<&rift_protocol::identity::SourceAddress>,
        checkouts: &mut ListedCheckouts,
    ) -> Result<(), RiftError> {
        let root = self.call_root();
        let root = root.as_deref().unwrap_or(&self.root);
        source.map_or(Ok(()), |source| {
            crate::context::accept_address(checkouts, root, request.arguments.as_ref(), source)
        })
    }

    /// `source` at the full commit that its revision names now in the checkout this connection
    /// reads for the call, when it writes a branch, a tag, `HEAD` or a short commit id. The
    /// project then reads that commit, and its answer is compared with it, also when the name
    /// moves before the answer is there. `None` when the source keeps its spelling: it names no
    /// revision or a full commit, or a name that this lookup can't read, which the log tells and
    /// the project itself refuses.
    ///
    /// # Errors
    /// Returns `forward_failed` when the lookup does not finish, and the refusal of an address
    /// that the full commit makes longer than one may be.
    async fn source_at_commit(
        &self,
        source: Option<&rift_protocol::identity::SourceAddress>,
    ) -> Result<Option<rift_protocol::identity::SourceAddress>, RiftError> {
        let local = source
            .filter(|source| source.namespace() == rift_protocol::identity::SourceNamespace::Local);
        let Some(source) = local else {
            return Ok(None);
        };
        let written = source
            .selector("revision")
            .and_then(|written| Revision::parse(written).ok())
            .filter(|written| matches!(written.point(), RevisionPoint::Reference(_)));
        let Some(name) = written.and_then(|written| written.git_revision()) else {
            return Ok(None);
        };
        let root = self
            .call_root()
            .unwrap_or_else(|| std::sync::Arc::clone(&self.root));
        let budget = std::time::Duration::from_millis(self.server.timeouts.index.milliseconds());
        let commit = tokio::time::timeout(
            budget,
            tokio::task::spawn_blocking(move || {
                rift_server::ReadService::commit_of(&root, &name)
                    .inspect_err(|error| {
                        rift_tracing::debug!(component = "mcp", error = %error.slug(),
                        "the revision of a source is sent as written, its commit was not found");
                    })
                    .ok()
            }),
        )
        .await
        .map_err(|_| errors::mcp::forward_unanswered().waited(budget).error())?
        .map_err(|source| errors::mcp::forward_failed().source(source).error())?;
        commit
            .map(|commit| source.with_selector("revision", &commit.0))
            .transpose()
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

    /// The positions of the addresses of `params` that each backend reads, backends in order
    /// of first use. In a list, an address whose project cannot be selected, or that names
    /// another worktree than is read there, fills its place in `entries` with that error.
    fn source_groups(
        &self,
        request: &CallToolRequestParams,
        params: &rift_protocol::mcp_sources::SourcesParams,
        route: &rift_protocol::identity::SymbolNamespace,
        entries: &mut [Option<SourceEntry>],
    ) -> Result<Vec<(&Self, Vec<usize>)>, RiftError> {
        let from_context = super::super::identity::backend_key(route)
            .map(|key| self.project_backend(request, &key))
            .transpose()?;
        let mut groups: Vec<(&Self, Vec<usize>)> = Vec::new();
        let mut checkouts = super::super::call_checkouts();
        // These selectors alone choose the project, and no refusal of them names the address.
        let mut selections: Vec<(_, Result<&Self, RiftError>)> = Vec::new();
        for (position, address) in params.source.as_slice().iter().enumerate() {
            let selected = match from_context {
                Some(selected)
                    if address.namespace() != rift_protocol::identity::SourceNamespace::Local
                        || super::super::source::source_key(address).is_none() =>
                {
                    Ok(selected)
                }
                _ => {
                    let selectors = ["project", "profile", "worktree"];
                    let selectors = selectors.map(|key| address.selector(key));
                    let key = (address.namespace(), selectors);
                    let known = selections.iter().position(|(known, _)| *known == key);
                    let position = known.unwrap_or_else(|| {
                        let selected = self.source_selected_backend(request, Some(address));
                        selections.push((key, selected));
                        selections.len() - 1
                    });
                    selections[position].1.clone()
                }
            };
            let accepted = selected.and_then(|backend| {
                backend.accept_checkout(request, Some(address), &mut checkouts)?;
                Ok(backend)
            });
            let backend = match accepted {
                Ok(backend) => backend,
                Err(error) if entries.len() > 1 => {
                    let error = error
                        .mcp()
                        .wire_error(rift_protocol::error::ErrorPhase::Read);
                    entries[position] = Some(failed_entry(address.clone(), &error));
                    continue;
                }
                Err(error) => return Err(error),
            };
            match groups
                .iter_mut()
                .find(|(known, _)| std::ptr::eq(*known, backend))
            {
                Some((_, positions)) => positions.push(position),
                None => groups.push((backend, vec![position])),
            }
        }
        Ok(groups)
    }

    /// Reads each source address from the project its selectors name, or the one the context
    /// names, with the addresses of one project dispatched to that project's own `local`
    /// selectors in one call. The answer lists the sources in request order. When they belong to
    /// several projects, each entry names its own context. In a list, an address whose project
    /// cannot be selected or refuses the call answers with that error.
    async fn sources_read(
        &self,
        request: &CallToolRequestParams,
    ) -> Result<Option<Result<CallToolResponse, rmcp::ErrorData>>, RiftError> {
        use rift_protocol::identity::SourceAddress;
        use rift_protocol::mcp_sources::{SourceAddresses, SourcesParams, SourcesToolResult};

        let arguments = request.arguments.clone().unwrap_or_default();
        super::super::encode_bounded(&arguments, CANDIDATE_BYTES_MAX)
            .map_err(|source| errors::mcp::forward_failed().source(source).error())?;
        let Ok(params) = serde_json::from_value::<SourcesParams>(arguments.into()) else {
            return Ok(Some(self.forward_read(request.clone()).await?));
        };
        // A context the backend refuses is answered by the backend's own refusal.
        let Ok(route) = candidate_route(params.context.as_ref()) else {
            return Ok(Some(self.forward_read(request.clone()).await?));
        };
        let mut entries: Vec<Option<SourceEntry>> = vec![None; params.source.as_slice().len()];
        let groups = self.source_groups(request, &params, &route, &mut entries)?;
        // One project answers every address, or each entry says what it read.
        let several = groups.len() > 1 || entries.iter().any(Option::is_some);
        let mut context = None;
        let mut meta = None;
        for (backend, positions) in groups {
            let name = self.backend_key(backend).unwrap_or("local");
            let requested: Vec<SourceAddress> = positions
                .iter()
                .map(|position| params.source.as_slice()[*position].clone())
                .collect();
            let mut dispatched = params.clone();
            dispatched.context = dispatched.context.take().map(ReadContext::without_owner);
            dispatched.source = SourceAddresses::new(
                requested
                    .iter()
                    .map(|address| dispatch_local_source(address, name))
                    .collect::<Result<_, _>>()?,
            )
            .map_err(|violation| invalid("source", &violation.to_string()))?;
            let response = backend
                .forward_read(request_with_arguments(request, &dispatched)?)
                .await?;
            let Ok(CallToolResponse::Complete(mut result)) = response else {
                return Ok(Some(response));
            };
            if result.is_error == Some(true) {
                let failure = several
                    .then(|| crate::output::completed_failure(&result))
                    .flatten();
                let Some((error, identity)) = failure else {
                    return Ok(Some(Ok(CallToolResponse::Complete(result))));
                };
                if identity == errors::mcp::parameter_invalid::SLUG.as_str() {
                    // The page numbers apply to every address, so no project accepts them.
                    return Ok(Some(Ok(CallToolResponse::Complete(result))));
                }
                for (position, source) in positions.into_iter().zip(requested) {
                    entries[position] = Some(failed_entry(source, &error));
                }
                continue;
            }
            super::super::encode_bounded(&result, CANDIDATE_BYTES_MAX)
                .map_err(|source| errors::mcp::forward_failed().source(source).error())?;
            let value = result.structured_content.clone().ok_or_else(|| {
                invalid(
                    "structuredContent",
                    "project response has no structured result",
                )
            })?;
            let mut answer: SourcesToolResult = serde_json::from_value(value)
                .map_err(|source| errors::mcp::forward_failed().source(source).error())?;
            restore_owner(&mut answer.context, name);
            let answered = answered_entries(&requested, answer.sources, name)?;
            for (position, mut entry) in positions.into_iter().zip(answered) {
                if several {
                    entry.set_context(answer.context.clone());
                }
                entries[position] = Some(entry);
            }
            if !several {
                context = answer.context;
            }
            if meta.is_none() {
                meta = result.meta.take();
            }
        }
        Ok(Some(sources_response(entries, context, meta)?))
    }

    /// Reads flows in the project selected by their endpoint sources.
    async fn flow_read(
        &self,
        request: &CallToolRequestParams,
    ) -> Result<Option<Result<CallToolResponse, rmcp::ErrorData>>, RiftError> {
        let arguments = request.arguments.clone().unwrap_or_default();
        super::super::encode_bounded(&arguments, CANDIDATE_BYTES_MAX)
            .map_err(|source| errors::mcp::forward_failed().source(source).error())?;
        let Ok(params) = serde_json::from_value::<FlowsParams>(arguments.into()) else {
            return Ok(Some(self.forward_read(request.clone()).await?));
        };
        // A context the backend refuses is answered by the backend's own refusal.
        let (Ok(route), Ok(requested)) = (
            candidate_route(params.context.as_ref()),
            params.request(None),
        ) else {
            return Ok(Some(self.forward_read(request.clone()).await?));
        };
        // The context names the project or profile; an endpoint source names it too.
        let mut selected = super::super::identity::backend_key(&route)
            .map(|key| self.project_backend(request, &key))
            .transpose()?;
        for source in [requested.from.source(), requested.to.source()]
            .into_iter()
            .flatten()
        {
            let backend = self.source_selected_backend(request, Some(source))?;
            if selected.is_some_and(|selected| !std::ptr::eq(selected, backend)) {
                return Err(invalid("to", "a flow joins endpoints of one project"));
            }
            selected = Some(backend);
        }
        let from = match selected {
            Some(backend) => backend,
            None => self.source_selected_backend(request, None)?,
        };
        let mut checkouts = super::super::call_checkouts();
        for source in [requested.from.source(), requested.to.source()] {
            from.accept_checkout(request, source, &mut checkouts)?;
        }
        let key = match symbol_backend(requested.from.source())? {
            Some(key) => Some(key),
            None => symbol_backend(requested.to.source())?,
        }
        .or_else(|| self.backend_key(from).map(str::to_owned));
        let name = key.as_deref().unwrap_or("local");
        let mut dispatched = params.clone();
        // The backend serves the project or profile as its own files; revision and package
        // stay.
        dispatched.context = dispatched.context.take().map(ReadContext::without_owner);
        for endpoint in [&mut dispatched.from, &mut dispatched.to] {
            if let FlowAddress::Source(source) = endpoint {
                *source = dispatch_local_source(source, name)?;
            }
        }
        let dispatched_request = dispatched.request(None)?;
        let response = from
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
        let value = result.structured_content.clone().ok_or_else(|| {
            invalid(
                "structuredContent",
                "project response has no structured result",
            )
        })?;
        let served = from.served_worktree().await?;
        let selected: FlowsToolResult = selected_answer(value.clone(), served.as_ref())?;
        if !selected.is_valid_for_request(&dispatched_request) {
            return Err(invalid("from", "the project answered another pair"));
        }
        // A project read a checkout, so its answer names the revision, the staged files and
        // the package asked.
        let asked = dispatched.context.clone().unwrap_or_default();
        if !selected.context().is_some_and(|read| {
            read.value.revision() == asked.revision()
                && read.value.staged() == asked.staged()
                && read.value.package() == asked.package()
        }) {
            return Err(invalid("context", "the project answered another state"));
        }
        let mut answer: FlowsToolResult = serde_json::from_value(value)
            .map_err(|source| errors::mcp::forward_failed().source(source).error())?;
        super::super::identity::qualify_flows(&mut answer, name)?;
        restore_owner(answer.context_mut(), name);
        answer.echo(&requested);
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

    /// The worktree this connection serves, as an answer of its project names it in the
    /// address of a live file; `None` with one checkout or outside Git, where an answer
    /// names no worktree.
    async fn served_worktree(&self) -> Result<Option<Worktree>, RiftError> {
        let root = self
            .call_root()
            .unwrap_or_else(|| std::sync::Arc::clone(&self.root));
        if let Some(served) = super::super::call_checkouts().served(&root) {
            return Ok(Some(served.clone()));
        }
        tokio::task::spawn_blocking(move || {
            crate::context::AddressWorktrees::of(&root).map(|worktrees| worktrees.served().clone())
        })
        .await
        .map_err(|source| errors::mcp::forward_failed().source(source).error())
    }

    /// The backend of the registered project or profile `name`.
    ///
    /// # Errors
    /// Returns the refusal of a name no registration serves, and the one of
    /// [`Self::own_route`] when the worktree of the call has no folder for it.
    fn project_backend(
        &self,
        request: &CallToolRequestParams,
        name: &str,
    ) -> Result<&Self, RiftError> {
        let backend = self
            .backends
            .get(name)
            .ok_or_else(|| self.registrations.refusal(name, &request.name, "scope"))?;
        if let Some(project) = &backend.project {
            project.accept_root()?;
        }
        backend.own_route()?;
        Ok(backend)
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
    let key = symbol_backend(params.source.as_ref())?;
    params = dispatch_source(&params, key.as_deref().unwrap_or("local"))?;
    request_with_arguments(request, &params)
}

fn symbol_backend(
    source: Option<&rift_protocol::identity::SourceAddress>,
) -> Result<Option<String>, RiftError> {
    let Some(source) = source else {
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

/// The namespace whose backend serves a `symbols` or `edges` read: the registered project
/// or the profile its context names, also beside a package, whose release that backend
/// reads with its own configuration, and otherwise the owner the context selects.
///
/// # Errors
/// Returns the refusal of [`rift_protocol::identity::candidate_context`].
pub(in crate::proxy) fn candidate_route(
    context: Option<&ReadContext>,
) -> Result<rift_protocol::identity::SymbolNamespace, RiftError> {
    let (owner, _) = rift_protocol::identity::candidate_context(context)?;
    Ok(match context.map(rift_protocol::identity::context_owner) {
        None | Some(rift_protocol::identity::SymbolNamespace::Local) => owner,
        Some(selected) => selected,
    })
}

/// Names in `answer` the registered project and the profile whose backend, `backend`, read
/// it: the backend serves them as its own files, so its answer names none. They are the ones
/// the context selected or the ones a source or flow endpoint selected, and the context line
/// the answer prints reads the same files when passed back. The served project is not named.
pub(in crate::proxy) fn restore_owner(
    answer: &mut Option<rift_protocol::context::AnswerContext>,
    backend: &str,
) {
    let (project, profile) = super::super::identity::backend_context_owner(backend);
    if let Some(answer) = answer.as_mut()
        && (project.is_some() || profile.is_some())
    {
        answer.value = answer
            .value
            .clone()
            .with_project(project.as_deref())
            .with_profile(profile.as_deref());
    }
}

/// The entry of `source`, which could not be read for `error`.
fn failed_entry(
    source: rift_protocol::identity::SourceAddress,
    error: &rift_protocol::error::ErrorData,
) -> SourceEntry {
    SourceEntry::Failed(SourceFailure {
        source,
        context: None,
        code: error.code,
        message: error.message.clone(),
    })
}

/// The answer of `entries`.
fn sources_response(
    entries: Vec<Option<SourceEntry>>,
    context: Option<rift_protocol::context::AnswerContext>,
    meta: Option<rmcp::model::MetaObject>,
) -> Result<Result<CallToolResponse, rmcp::ErrorData>, RiftError> {
    let sources = entries.into_iter().flatten().collect::<Vec<_>>();
    let answer = rift_protocol::mcp_sources::SourcesToolResult { context, sources };
    let response = crate::output::Json(answer)
        .into_call_tool_result()
        .map(|mut response| {
            if let CallToolResponse::Complete(answer) = &mut response {
                answer.meta = meta;
            }
            response
        });
    bounded_response(response)
}

/// The entries a project answered, one for each address of `requested`, with the address as
/// this proxy names it.
fn answered_entries(
    requested: &[rift_protocol::identity::SourceAddress],
    answered: Vec<SourceEntry>,
    backend: &str,
) -> Result<Vec<SourceEntry>, RiftError> {
    use rift_protocol::identity::SourceNamespace;
    let (project, profile) = super::super::identity::backend_context_owner(backend);
    let another = || invalid("source", "the project answered another source");
    if answered.len() != requested.len() {
        return Err(another());
    }
    let mut entries = answered;
    for (entry, address) in entries.iter_mut().zip(requested) {
        let read = entry.source().clone();
        if read.namespace() != address.namespace()
            || read.target() != address.target()
            || read.range() != address.range()
            || read.selector("submodule") != address.selector("submodule")
        {
            return Err(another());
        }
        if read.namespace() == SourceNamespace::Local {
            entry.set_source(restored_source(
                &read,
                address,
                project.as_deref(),
                profile.as_deref(),
            )?);
        }
    }
    Ok(entries)
}

/// `answered`, the address a project read, with the project and profile that project is
/// registered as, and the worktree the request named when it named one other than `local`.
fn restored_source(
    answered: &rift_protocol::identity::SourceAddress,
    requested: &rift_protocol::identity::SourceAddress,
    project: Option<&str>,
    profile: Option<&str>,
) -> Result<rift_protocol::identity::SourceAddress, RiftError> {
    use rift_protocol::identity::{SourceAddress, SourceNamespace};
    let mut restored = SourceAddress::builder(SourceNamespace::Local, answered.target().clone());
    if let Some(project) = project {
        restored = restored.selector("project", project);
    }
    if let Some(profile) = profile {
        restored = restored.selector("profile", profile);
    }
    // `local` is the explicit spelling of the served worktree; the project's own answer
    // names a worktree only where it has several checkouts.
    if let Some(worktree) = requested
        .selector("worktree")
        .filter(|worktree| *worktree != "local")
        .or_else(|| {
            answered
                .selector("worktree")
                .filter(|worktree| *worktree != "local")
        })
    {
        restored = restored.selector("worktree", worktree);
    }
    for key in ["submodule", "revision", "cached"] {
        if let Some(value) = answered.selector(key) {
            restored = restored.selector(key, value);
        }
    }
    if let Some(range) = answered.range() {
        restored = restored.range(range.clone());
    }
    restored.build()
}

fn dispatch_source<P: CandidateRead>(params: &P, backend: &str) -> Result<P, RiftError> {
    let mut dispatched = params.clone();
    // The backend serves the project or profile as its own files.
    let context = dispatched.context_mut();
    *context = context.take().map(ReadContext::without_owner);
    if let Some(source) = params.source() {
        *dispatched.source_mut() = Some(dispatch_local_source(source, backend)?);
    }
    Ok(dispatched)
}

/// `source` with a local address rewritten to the `local` selectors of `backend`'s own
/// connection. Other namespaces pass unchanged.
fn dispatch_local_source(
    source: &rift_protocol::identity::SourceAddress,
    backend: &str,
) -> Result<rift_protocol::identity::SourceAddress, RiftError> {
    use rift_protocol::identity::{SourceAddress, SourceNamespace};
    if symbol_backend(Some(source))?
        .as_deref()
        .is_some_and(|selected| selected != backend)
    {
        return Err(invalid(
            "source",
            "source selectors conflict with the selected project",
        ));
    }
    if source.namespace() != SourceNamespace::Local {
        return Ok(source.clone());
    }
    let mut uri = SourceAddress::builder(SourceNamespace::Local, source.target().clone());
    for key in ["submodule", "revision", "cached"] {
        if let Some(value) = source.selector(key) {
            uri = uri.selector(key, value);
        }
    }
    // The resource router already accepted this connection's root. The explicit form is
    // what [`select_served`] writes for every address of an answer, which output spells
    // short, so the requested and the answered address compare equal.
    uri = uri
        .selector("worktree", "local")
        .selector("project", "local");
    if let Some(range) = source.range() {
        uri = uri.range(range.clone());
    }
    uri.build()
}

/// The answer `value` holds as the dispatched request selects it: every address of a live
/// file that names `served`, the worktree the answering connection serves, or names no
/// worktree or project, as an answer writes it, selects them with `local`, which is what the
/// dispatched source writes. An address that names another
/// worktree keeps it, so the answer of another checkout is not the one requested.
fn selected_answer<A: serde::de::DeserializeOwned>(
    mut value: serde_json::Value,
    served: Option<&Worktree>,
) -> Result<A, RiftError> {
    select_served(&mut value, served);
    serde_json::from_value(value)
        .map_err(|source| errors::mcp::forward_failed().source(source).error())
}

fn select_served(value: &mut serde_json::Value, served: Option<&Worktree>) {
    use rift_protocol::identity::{SOURCE_ADDRESS_PREFIX, SourceAddress, SourceNamespace};
    match value {
        serde_json::Value::String(text) if text.starts_with(SOURCE_ADDRESS_PREFIX) => {
            let selected = SourceAddress::parse(text).ok().and_then(|address| {
                let served_here = address.selector("worktree").is_none_or(|worktree| {
                    worktree == "local" || served.is_some_and(|served| worktree == served.as_str())
                });
                (address.namespace() == SourceNamespace::Local
                    && address
                        .selector("project")
                        .is_none_or(|project| project == "local")
                    && served_here)
                    .then(|| {
                        address
                            .with_selector("project", "local")
                            .and_then(|address| address.with_selector("worktree", "local"))
                            .ok()
                    })
                    .flatten()
            });
            if let Some(selected) = selected {
                selected.as_str().clone_into(text);
            }
        }
        serde_json::Value::Array(values) => {
            for value in values {
                select_served(value, served);
            }
        }
        serde_json::Value::Object(fields) => {
            for value in fields.values_mut() {
                select_served(value, served);
            }
        }
        _ => {}
    }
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

    fn context(&self) -> Option<&ReadContext>;
    fn context_mut(&mut self) -> &mut Option<ReadContext>;
    fn source(&self) -> Option<&rift_protocol::identity::SourceAddress>;
    fn source_mut(&mut self) -> &mut Option<rift_protocol::identity::SourceAddress>;
    /// Whether `answer` holds one valid entry per requested address, in request order.
    fn answers(&self, answer: &Self::Answer) -> bool;
    /// `answer` with its local sources qualified with `backend`.
    fn qualify(answer: &mut Self::Answer, backend: &str) -> Result<(), RiftError>;
    /// What `answer` read, as its context line names it.
    fn answer_context(
        answer: &mut Self::Answer,
    ) -> &mut Option<rift_protocol::context::AnswerContext>;
}

impl CandidateRead for SymbolsParams {
    type Answer = SymbolsResult;
    fn context(&self) -> Option<&ReadContext> {
        self.context.as_ref()
    }
    fn context_mut(&mut self) -> &mut Option<ReadContext> {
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

    fn answer_context(
        answer: &mut SymbolsResult,
    ) -> &mut Option<rift_protocol::context::AnswerContext> {
        &mut answer.context
    }

    fn qualify(answer: &mut SymbolsResult, backend: &str) -> Result<(), RiftError> {
        for entry in &mut answer.symbols {
            super::super::identity::qualify_symbol_result(entry, backend)?;
        }
        Ok(())
    }
}

impl CandidateRead for EdgesParams {
    type Answer = EdgesToolResult;
    fn context(&self) -> Option<&ReadContext> {
        self.context.as_ref()
    }
    fn context_mut(&mut self) -> &mut Option<ReadContext> {
        &mut self.context
    }

    fn source(&self) -> Option<&rift_protocol::identity::SourceAddress> {
        self.source.as_ref()
    }

    fn source_mut(&mut self) -> &mut Option<rift_protocol::identity::SourceAddress> {
        &mut self.source
    }

    fn answers(&self, answer: &EdgesToolResult) -> bool {
        answer.is_valid_for_request(self)
    }

    fn answer_context(
        answer: &mut EdgesToolResult,
    ) -> &mut Option<rift_protocol::context::AnswerContext> {
        &mut answer.context
    }

    fn qualify(answer: &mut EdgesToolResult, backend: &str) -> Result<(), RiftError> {
        for entry in &mut answer.symbols {
            super::super::identity::qualify_edges_result(entry, backend)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn source(worktree: &str, path: &str) -> String {
        format!("rift://source?namespace=local&project=local&worktree={worktree}&path={path}#0-24")
    }

    fn symbols_answer(worktree: &str) -> serde_json::Value {
        symbols_answer_from(&source(worktree, "parser.ts"))
    }

    fn symbols_answer_from(source: &str) -> serde_json::Value {
        json!({"symbols":[{
            "symbol":"rift://symbol/typescript/app/parser#parse",
            "name":"parse",
            "sources":[{"source":source,"path":"parser.ts","line":1,"kind":"function"}],
            "page":1,"pages":1}]})
    }

    fn parser_at(revision: &str) -> String {
        format!("rift://source?namespace=local&revision={revision}&path=parser.ts#0-24")
    }

    /// A read that selects the served worktree takes the answer of that worktree, by the
    /// name the answering connection serves, and refuses the answer of another checkout.
    #[test]
    fn a_symbols_answer_of_another_checkout_is_refused() -> Result<(), Box<dyn std::error::Error>> {
        let params: SymbolsParams = serde_json::from_value(json!({
            "symbol": "rift://symbol/typescript/app/parser#parse",
            "source": "rift://source?namespace=local&project=local&worktree=agent-a&path=parser.ts",
        }))?;
        let dispatched = dispatch_source(&params, "local")?;
        let agent = Worktree::Name("agent-a".to_owned());
        let other = Worktree::Name("codex-1".to_owned());
        let answers = |worktree: &str, served: Option<&Worktree>| {
            selected_answer::<SymbolsResult>(symbols_answer(worktree), served)
                .map(|answer| dispatched.answers(&answer))
        };
        assert!(answers("agent-a", Some(&agent))?);
        assert!(answers("local", Some(&agent))?);
        assert!(answers("local", None)?);
        assert!(answers(".", Some(&Worktree::Main))?);
        assert!(!answers("agent-a", Some(&other))?);
        assert!(!answers("agent-a", None)?);
        assert!(!answers(".", Some(&agent))?);
        Ok(())
    }

    /// A source at a branch, a tag, `HEAD` or a short commit id takes the answer of the commit
    /// the name had when the read was asked, and no other: when the branch moves meanwhile, an
    /// answer from its new commit is refused (#2098).
    #[tokio::test]
    async fn a_symbols_answer_of_another_commit_than_the_named_one_is_refused()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        rift_history::fixture::init(&root);
        let committed = |text: &str| -> Result<String, Box<dyn std::error::Error>> {
            std::fs::write(root.join("parser.ts"), text)?;
            rift_history::fixture::commit_all(&root, "change the parser");
            let repository = rift_history::Repository::open(&root)?;
            Ok(repository.resolve("HEAD")?.commit_id())
        };
        let first = committed("export const first = 1;\n")?;
        rift_history::fixture::git(&root, &["tag", "-a", "-m", "first", "v1"]);
        let second = committed("export const second = 2;\n")?;
        let identity = rift_protocol::lock::ProductIdentity {
            version: "0.0.11".to_owned(),
        };
        let proxy = RiftProxy::new(&root, identity, crate::output::OutputPolicy::default());

        let mut asked = Vec::new();
        for (written, commit) in [
            ("HEAD", &second),
            ("main", &second),
            (&second[..8], &second),
            ("HEAD~1", &first),
            ("v1", &first),
        ] {
            let params: SymbolsParams = serde_json::from_value(json!({
                "symbol": "rift://symbol/typescript/app/parser#parse",
                "source": parser_at(written),
            }))?;
            let mut dispatched = dispatch_source(&params, "local")?;
            dispatched.source = proxy.source_at_commit(dispatched.source.as_ref()).await?;
            asked.push((written, commit, dispatched));
        }
        let third = committed("export const third = 3;\n")?;
        for (written, commit, dispatched) in asked {
            for answered in [&first, &second, &third] {
                let answer = symbols_answer_from(&parser_at(answered));
                let answer = selected_answer::<SymbolsResult>(answer, None)?;
                assert_eq!(
                    dispatched.answers(&answer),
                    answered == commit,
                    "{written}: {answered}"
                );
            }
        }
        for unchanged in [
            parser_at(&first),
            parser_at("absent"),
            source("local", "parser.ts"),
        ] {
            let address = rift_protocol::identity::SourceAddress::parse(&unchanged)?;
            let named = proxy.source_at_commit(Some(&address)).await?;
            assert!(named.is_none(), "{unchanged}: {named:?}");
        }
        Ok(())
    }

    /// `page` applies to every address of a list, and one with fewer pages answers empty lists.
    #[test]
    fn an_edges_answer_past_the_last_page_of_a_symbol_is_taken()
    -> Result<(), Box<dyn std::error::Error>> {
        let long = "rift://symbol/typescript/app/parser#parse";
        let short = "rift://symbol/typescript/app/lexer#next";
        let params: EdgesParams =
            serde_json::from_value(json!({"symbol": [long, short], "page": 2, "max_results": 1}))?;
        let entry = |symbol: &str, pages: u64| {
            json!({"symbol": symbol, "edges": {"out": {"total": pages, "items": []}},
                "page": 2, "pages": pages})
        };
        let answers = |symbols: serde_json::Value| {
            serde_json::from_value::<EdgesToolResult>(json!({ "symbols": symbols }))
                .map(|answer| params.answers(&answer))
        };
        assert!(answers(json!([entry(long, 2), entry(short, 1)]))?);
        assert!(answers(json!([entry(long, 1), entry(short, 1)]))?);
        assert!(!answers(json!([entry(short, 1), entry(long, 2)]))?);
        assert!(!answers(json!([entry(long, 2)]))?);
        Ok(())
    }

    #[test]
    fn a_flows_answer_of_another_checkout_is_refused() -> Result<(), Box<dyn std::error::Error>> {
        const TO: &str = "rift://symbol/typescript/app/lexer#next";
        let request: rift_protocol::mcp_flows::FlowsToolParams =
            serde_json::from_value(json!({"from": source("local", "parser.ts"), "to": TO}))?;
        let agent = Worktree::Name("agent-a".to_owned());
        let other = Worktree::Name("codex-1".to_owned());
        let answers = |worktree: &str, served: Option<&Worktree>| {
            selected_answer::<FlowsToolResult>(
                json!({"from": source(worktree, "parser.ts"), "to": TO,
                    "flows": [], "total": 0, "page": 1, "pages": 0}),
                served,
            )
            .map(|answer| answer.is_valid_for_request(&request))
        };
        assert!(answers("agent-a", Some(&agent))?);
        assert!(!answers("agent-a", Some(&other))?);
        assert!(!answers("agent-a", None)?);
        Ok(())
    }
}
