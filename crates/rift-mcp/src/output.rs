//! Tool answer output: compact text, structured content, and proxy selection.

mod failure;
mod policy;
mod render;
mod text;
mod warnings;

use rift_error::{RiftError, errors};
use rift_protocol::error as wire;
use rmcp::ErrorData;
use rmcp::handler::server::tool::IntoCallToolResult;
use rmcp::model::{CallToolResponse, CallToolResult, ContentBlock};
use serde::Serialize;

use crate::failure::{McpErrorExt as _, WireFailure as _};
pub(crate) use render::Render;
use render::text_of;
use text::TextError;

pub(crate) use failure::{ToolFailure, completed_failure};
pub use policy::OutputPolicy;
pub(crate) use policy::{LISTING_TTL_MS, ServedResults, result_metadata};
pub(crate) use render::{QueryDisplay, QueryOutput};
pub(crate) use warnings::{log_warnings, record_warnings};

/// A typed tool answer that serves as compact text and as structured content.
///
/// The name is `Json` because the rmcp tool macro derives `outputSchema` from a return type whose
/// final path identifier is `Json`, and the schema comes from the wrapped type.
pub(crate) struct Json<T>(pub(crate) T);

impl<T: Render + Serialize> IntoCallToolResult for Json<T> {
    fn into_call_tool_result(mut self) -> Result<CallToolResponse, ErrorData> {
        self.0.log_warnings();
        self.encode()
    }
}

tokio::task_local! {
    /// The worktrees the answers of one tool call name in their typed addresses.
    static ADDRESS_WORKTREES: Option<crate::context::AddressWorktrees>;
}

/// Runs `call`, one tool call of a server, so that each answer it encodes writes the typed
/// addresses of live files with their worktree from `worktrees`. `None` leaves addresses as
/// the call wrote them.
pub(crate) async fn naming_worktrees<F: Future>(
    worktrees: Option<crate::context::AddressWorktrees>,
    call: F,
) -> F::Output {
    ADDRESS_WORKTREES.scope(worktrees, call).await
}

impl<T: Render + Serialize> Json<T> {
    /// The answer with its typed addresses naming their worktree, and its structured
    /// content. The naming runs on the typed fields before the text is rendered, so the
    /// text prints a renamed address only where the answer holds one as a typed field.
    fn named(self) -> Result<(T, serde_json::Value), serde_json::Error> {
        let structured = serde_json::to_value(&self.0)?;
        let mut named = structured.clone();
        let renamed = ADDRESS_WORKTREES
            .try_with(|worktrees| {
                worktrees
                    .as_ref()
                    .is_some_and(|worktrees| worktrees.name_typed(&mut named))
            })
            .unwrap_or(false);
        if renamed && let Some(answer) = self.0.reread(&named) {
            return Ok((answer?, named));
        }
        Ok((self.0, structured))
    }

    fn encode(self) -> Result<CallToolResponse, ErrorData> {
        let (answer, structured) = match self.named() {
            Ok(named) => named,
            Err(error) => return refused(AnswerFault::Structured(error)),
        };
        let content = if answer.has_text() {
            match text_of(&answer) {
                Ok(text) => vec![ContentBlock::text(text)],
                Err(error) => return refused(AnswerFault::Text(error)),
            }
        } else {
            Vec::new()
        };
        let mut result = if answer.is_error() {
            CallToolResult::error(content)
        } else {
            CallToolResult::success(content)
        };
        result.structured_content = Some(structured);
        result.meta = match answer.metadata() {
            Ok(meta) => meta,
            Err(error) => return refused(AnswerFault::Structured(error)),
        };
        Ok(result.into())
    }
}

/// The compact text of a resource, or the JSON-RPC error a resource read answers with.
///
/// A resource read has no `isError` form, so a text the writer refuses is the same registered
/// failure a tool answer reports, carried as the error object of the read.
///
/// # Errors
///
/// Returns the registered failure when the text crosses the byte limit or cannot be written.
pub(crate) fn resource_text<T: Render + ?Sized>(answer: &T) -> Result<String, ErrorData> {
    text_of(answer).map_err(|error| {
        answer_error(AnswerFault::Text(error))
            .mcp()
            .tool_error(wire::ErrorPhase::Read)
    })
}

/// Why an answer could not be served.
enum AnswerFault {
    /// The text writer refused the answer.
    Text(TextError),
    /// The answer did not serialize into structured content.
    Structured(serde_json::Error),
}

/// The completed error result for an answer that could not be served.
fn refused(fault: AnswerFault) -> Result<CallToolResponse, ErrorData> {
    answer_error(fault)
        .mcp()
        .tool_failure(wire::ErrorPhase::Read)
        .into_call_tool_result()
}

/// The registered error for an answer that could not be served.
///
/// Every fault keeps its error as source.
fn answer_error(fault: AnswerFault) -> RiftError {
    match fault {
        AnswerFault::Text(error) => errors::mcp::answer_text_failed().source(error).error(),
        AnswerFault::Structured(error) => {
            errors::mcp::answer_structure_failed().source(error).error()
        }
    }
}

#[cfg(test)]
#[path = "output/json_tests.rs"]
mod tests;
