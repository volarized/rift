//! The `change` tool for a registered project: its two contexts name the project, and the
//! backend of that project compares the two states.

use rift_error::{RiftError, errors};
use rift_protocol::change::{ChangeParams, ChangeToolResult};
use rift_protocol::context::ReadContext;
use rift_protocol::identity::SourceNamespace;
use rmcp::handler::server::tool::IntoCallToolResult;
use rmcp::model::{CallToolRequestParams, CallToolResponse};

use super::RiftProxy;

/// The registered project both sides of a comparison read; `None` for the served project.
/// A side left out reads the live files of the project the other side names.
///
/// # Errors
/// Returns `read_invalid` naming `to` for two contexts that name different projects.
fn change_project(params: &ChangeParams) -> Result<Option<&str>, RiftError> {
    let from = params.from.as_ref().map(ReadContext::project);
    let to = params.to.as_ref().map(ReadContext::project);
    match (from, to) {
        (Some(from), Some(to)) if from != to => errors::server::read_invalid()
            .field("to")
            .violation("a change compares two states of one project; from names another")
            .fail(),
        (Some(named), _) | (None, Some(named)) => Ok(named),
        (None, None) => Ok(None),
    }
}

/// The context of the live files `request` compares, those of `to` when both sides read some:
/// the server of that worktree holds them indexed, where another one would read every file of
/// the worktree again. `None` for another tool, for a comparison without live files, and for
/// arguments the tool refuses. The live files of a profile are read beside its project.
pub(super) fn live_side(request: &CallToolRequestParams) -> Option<ReadContext> {
    if request.name != "change" {
        return None;
    }
    let arguments = request.arguments.clone()?;
    let params = serde_json::from_value::<ChangeParams>(arguments.into()).ok()?;
    change_project(&params).ok()?;
    [params.to, params.from]
        .into_iter()
        .flatten()
        .find(|context| {
            context.revision().is_none()
                && !context.staged()
                && context.profile().is_none()
                && context.package().is_none()
        })
}

/// Names `project` in the `from` and `to` contexts and in every local source of `answer`,
/// which the backend of that project answered as its own files.
///
/// # Errors
/// Returns the refusal of a source address that exceeds its encoded limit once qualified.
fn qualify(answer: &mut ChangeToolResult, project: &str) -> Result<(), RiftError> {
    for context in [answer.from.as_mut(), answer.to.as_mut()]
        .into_iter()
        .flatten()
    {
        context.value = context.value.clone().with_project(Some(project));
    }
    let sides = answer
        .changes
        .iter_mut()
        .flat_map(|change| [change.before.as_mut(), change.after.as_mut()])
        .flatten();
    for side in sides {
        if side.source.namespace() == SourceNamespace::Local {
            side.source = side.source.with_selector("project", project)?;
        }
    }
    Ok(())
}

impl RiftProxy {
    /// Compares two states of the registered project the `from` and `to` contexts of
    /// `request` name, through the backend of that project. `None` leaves a comparison in
    /// the served project, and arguments the tool refuses, to the next route.
    ///
    /// # Errors
    /// Returns `context_project_unknown` with one row per registered project for a project
    /// no registration names, `read_invalid` naming `to` for contexts that name different
    /// projects, and a forwarding refusal for an answer the backend did not type.
    pub(super) async fn change_read(
        &self,
        request: &CallToolRequestParams,
    ) -> Result<Option<Result<CallToolResponse, rmcp::ErrorData>>, RiftError> {
        let arguments = request.arguments.clone().unwrap_or_default();
        let Ok(mut params) = serde_json::from_value::<ChangeParams>(arguments.into()) else {
            return Ok(None);
        };
        let Some(project) = change_project(&params)?.map(str::to_owned) else {
            return Ok(None);
        };
        self.project_start(&project)?;
        let backend = self
            .backends
            .get(&project)
            .ok_or_else(|| self.registrations.refusal(&project, "change", "from"))?;
        // The backend serves the project as its own files; its profile stays.
        for side in [&mut params.from, &mut params.to] {
            *side = side.take().map(ReadContext::without_project);
        }
        let mut dispatched = request.clone();
        dispatched.arguments = serde_json::to_value(&params)
            .map_err(|source| errors::mcp::forward_failed().source(source).error())?
            .as_object()
            .cloned();
        let response = backend.forward_read(dispatched).await?;
        let Ok(CallToolResponse::Complete(mut result)) = response else {
            return Ok(Some(response));
        };
        if result.is_error == Some(true) {
            return Ok(Some(Ok(CallToolResponse::Complete(result))));
        }
        let structured = result.structured_content.take().ok_or_else(|| {
            errors::server::read_invalid()
                .field("structuredContent")
                .violation("project response has no structured result")
                .error()
        })?;
        let mut answer: ChangeToolResult = serde_json::from_value(structured)
            .map_err(|source| errors::mcp::forward_failed().source(source).error())?;
        answer.max_results = params
            .max_results
            .unwrap_or(rift_protocol::read::MAX_RESULTS_DEFAULT);
        qualify(&mut answer, &project)?;
        let response = crate::output::Json(answer)
            .into_call_tool_result()
            .map(|mut response| {
                if let CallToolResponse::Complete(answer) = &mut response {
                    answer.meta = result.meta.take();
                }
                response
            });
        Ok(Some(response))
    }
}
