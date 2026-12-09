//! Tool failures: the one boundary from a failed tool path to the MCP result.
//!
//! A Rift operating failure is a completed result with `isError` set, its text in one block, and
//! its typed `ErrorData` as structured content, so a client can read `code` and `retry`.
//! Registered identities and machine guidance are available in client metadata. Other failures
//! stay the JSON-RPC errors the tool path returned.

use std::fmt;

use rift_protocol::error as wire;
use rmcp::ErrorData;
use rmcp::handler::server::tool::IntoCallToolResult;
use rmcp::model::{CallToolResponse, CallToolResult, ContentBlock, MetaObject};
use serde::Deserialize as _;

use super::render::text_of;
use crate::failure::{McpFailure, RIFT_ERROR_CODE, WireFailure as _};

/// The error a tool call ended in.
#[derive(Debug)]
pub(crate) enum ToolFailure {
    /// A registered failure a tool path raised, and the phase it stopped in.
    Registered(McpFailure, wire::ErrorPhase),
    /// The rmcp error the router returned, such as a refused parameter or an unknown tool.
    Router(ErrorData),
}

impl ToolFailure {
    /// The typed wire error, when the router error is a Rift operating failure.
    ///
    /// That is the Rift code with `data` that decodes into the typed wire error.
    fn operating_failure(error: &ErrorData) -> Option<wire::ErrorData> {
        if error.code != RIFT_ERROR_CODE {
            return None;
        }
        wire::ErrorData::deserialize(error.data.as_ref()?).ok()
    }
}

/// Client-only evidence for a failed tool call.
const ERROR_METADATA: &str = "rift/error";

/// The completed `isError` result of `error`: its compact text in one block, the typed wire
/// error as structured content, and the client evidence in metadata.
fn completed_error(error: &wire::ErrorData, identity: Option<&str>) -> Option<CallToolResponse> {
    let text = text_of(error).ok()?;
    let structured = serde_json::to_value(error).ok()?;
    let mut payload = structured.clone();
    if let Some(identity) = identity {
        payload
            .as_object_mut()?
            .insert("identity".to_owned(), identity.into());
    }
    let mut meta = MetaObject::new();
    meta.0.insert(ERROR_METADATA.to_owned(), payload);
    let mut result = CallToolResult::error(vec![ContentBlock::text(text)]);
    result.structured_content = Some(structured);
    result.meta = Some(meta);
    Some(result.into())
}

/// The typed wire error and registered identity of a completed registered failure, as
/// another Rift server answered it.
pub(crate) fn completed_failure(result: &CallToolResult) -> Option<(wire::ErrorData, String)> {
    if result.is_error != Some(true) {
        return None;
    }
    let mut payload = result.meta.as_ref()?.0.get(ERROR_METADATA)?.clone();
    let identity = payload.as_object_mut()?.remove("identity")?;
    let error = wire::ErrorData::deserialize(&payload).ok()?;
    Some((error, identity.as_str()?.to_owned()))
}

impl fmt::Display for ToolFailure {
    /// The registered error, or the router error as rmcp writes it.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Registered(failure, _) => fmt::Display::fmt(failure, formatter),
            Self::Router(error) => fmt::Display::fmt(error, formatter),
        }
    }
}

impl std::error::Error for ToolFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Registered(failure, _) => std::error::Error::source(failure),
            Self::Router(_) => None,
        }
    }
}

impl From<ErrorData> for ToolFailure {
    fn from(error: ErrorData) -> Self {
        Self::Router(error)
    }
}

impl From<ToolFailure> for ErrorData {
    /// The JSON-RPC error object of the failure, for a caller that answers with one, such as a
    /// resource read.
    fn from(failure: ToolFailure) -> Self {
        match failure {
            ToolFailure::Registered(failure, phase) => failure.tool_error(phase),
            ToolFailure::Router(error) => error,
        }
    }
}

impl IntoCallToolResult for ToolFailure {
    /// An operating failure completes with `isError`, its text, and its typed error as
    /// structured content. Any other failure, or one
    /// whose text cannot be written, stays the JSON-RPC error.
    fn into_call_tool_result(self) -> Result<CallToolResponse, ErrorData> {
        let completed = match &self {
            Self::Registered(failure, phase) => completed_error(
                &failure.wire_error(*phase),
                Some(failure.registered().slug().as_str()),
            ),
            Self::Router(error) => {
                Self::operating_failure(error).and_then(|error| completed_error(&error, None))
            }
        };
        completed.ok_or_else(|| self.into())
    }
}

#[cfg(test)]
#[path = "failure_tests.rs"]
mod tests;
