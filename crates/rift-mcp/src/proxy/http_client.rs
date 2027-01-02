//! Bounded JSON messages from the elected loopback server.

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;

use futures_util::{StreamExt as _, stream};
use sse_stream::SseStream;

use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderName, HeaderValue, WWW_AUTHENTICATE};
use rift_error::{RiftError, errors};
use rift_protocol::message::MessageBuffer;
use rmcp::model::{ClientJsonRpcMessage, GetExtensions as _, JsonRpcMessage, ServerJsonRpcMessage};
use rmcp::transport::common::client_side_sse::BoxedSseResponse;
use rmcp::transport::common::http_header::{
    HEADER_LAST_EVENT_ID, HEADER_MCP_PROTOCOL_VERSION, HEADER_SESSION_ID, JSON_MIME_TYPE,
};
use rmcp::transport::streamable_http_client::{
    AuthRequiredError, InsufficientScopeError, StreamableHttpClient, StreamableHttpError,
    StreamableHttpPostResponse,
};
use serde::Serialize;

use crate::http::{OUTPUT_HEADER, OUTPUT_TEXT, WORKSPACE_ROOT_HEADER};
use crate::output::OutputPolicy;
use crate::transport::INBOUND_FRAME_BYTES_MAX;

/// The worktree one forwarded request reads, carried in the extensions of the request and
/// sent as the workspace root header of the POST that carries it, in place of the root the
/// connection names. Two requests on one connection so read two worktrees at once.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct WorktreeRoute(HeaderValue);

impl WorktreeRoute {
    /// The route to the worktree whose canonical root is `root`.
    ///
    /// # Errors
    /// Returns `forward_failed` for a root that is not UTF-8 or holds a byte a
    /// header value cannot carry.
    pub(crate) fn for_root(root: &Path) -> Result<Self, RiftError> {
        let refused = || {
            errors::mcp::forward_failed()
                .source(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("worktree root {} cannot travel in a header", root.display()),
                ))
                .error()
        };
        let root = root.to_str().ok_or_else(refused)?;
        HeaderValue::from_bytes(root.as_bytes())
            .map(Self)
            .map_err(|_| refused())
    }

    /// The canonical root of the worktree this route reads.
    pub(crate) fn root(&self) -> Option<&Path> {
        std::str::from_utf8(self.0.as_bytes()).ok().map(Path::new)
    }

    /// The route `message` carries; `None` for a message that reads the worktree its
    /// connection names.
    fn of_message(message: &ClientJsonRpcMessage) -> Option<&Self> {
        match message {
            JsonRpcMessage::Request(request) => request.request.extensions().get::<Self>(),
            _ => None,
        }
    }
}

/// Whether the proxy that sends `message` forwards the text of its answer alone.
fn asks_for_text(message: &ClientJsonRpcMessage) -> bool {
    match message {
        JsonRpcMessage::Request(request) => {
            request.request.extensions().get::<OutputPolicy>() == Some(&OutputPolicy::Text)
        }
        _ => false,
    }
}

/// Bounded JSON and SSE POST responses from Rift's loopback HTTP services.
#[derive(Clone, Debug)]
pub(super) struct HttpClient {
    inner: reqwest::Client,
    admission_refusal: Arc<std::sync::Mutex<Option<crate::http::WorkspaceRefusal>>>,
}

impl HttpClient {
    pub(super) fn new(inner: reqwest::Client) -> Self {
        Self {
            inner,
            admission_refusal: Arc::default(),
        }
    }

    /// The refusal observed by this connection's admission exchange.
    pub(super) fn admission_refusal(&self) -> Option<crate::http::WorkspaceRefusal> {
        *self
            .admission_refusal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl StreamableHttpClient for HttpClient {
    type Error = reqwest::Error;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<reqwest::Error>> {
        self.post_message_with_max_sse_event_size(
            uri,
            message,
            session_id,
            auth_header,
            custom_headers,
            INBOUND_FRAME_BYTES_MAX,
        )
        .await
    }

    async fn post_message_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<reqwest::Error>> {
        let route = WorktreeRoute::of_message(&message).cloned();
        let mut request = self
            .inner
            .post(uri.as_ref())
            .header(ACCEPT, "application/json, text/event-stream");
        for (name, value) in custom_headers {
            if [
                ACCEPT.as_str(),
                HEADER_SESSION_ID,
                HEADER_LAST_EVENT_ID,
                HEADER_MCP_PROTOCOL_VERSION,
            ]
            .iter()
            .any(|reserved| name.as_str().eq_ignore_ascii_case(reserved))
                && !name
                    .as_str()
                    .eq_ignore_ascii_case(HEADER_MCP_PROTOCOL_VERSION)
            {
                return Err(StreamableHttpError::ReservedHeaderConflict(
                    name.to_string(),
                ));
            }
            if route.is_some() && name.as_str().eq_ignore_ascii_case(WORKSPACE_ROOT_HEADER) {
                continue;
            }
            request = request.header(name, value);
        }
        if let Some(WorktreeRoute(root)) = route {
            request = request.header(WORKSPACE_ROOT_HEADER, root);
        }
        if asks_for_text(&message) {
            request = request.header(OUTPUT_HEADER, OUTPUT_TEXT);
        }
        if let Some(token) = auth_header {
            request = request.bearer_auth(token);
        }
        let session_attached = session_id.is_some();
        if let Some(session) = session_id {
            request = request.header(HEADER_SESSION_ID, session.as_ref());
        }
        let body = encode_message(&message, INBOUND_FRAME_BYTES_MAX)?;
        let response = request
            .header(CONTENT_TYPE, JSON_MIME_TYPE)
            .body(body)
            .send()
            .await?;
        if response.status() == reqwest::StatusCode::CONFLICT
            && let Some(refusal @ crate::http::WorkspaceRefusal::MainOnly) =
                crate::http::WorkspaceRefusal::named_by(response.headers())
        {
            *self
                .admission_refusal
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(refusal);
        }
        decode_response(
            response,
            &message,
            session_attached,
            INBOUND_FRAME_BYTES_MAX,
            max_sse_event_size,
        )
        .await
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session_id: Arc<str>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(), StreamableHttpError<reqwest::Error>> {
        self.inner
            .delete_session(uri, session_id, auth_header, custom_headers)
            .await
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<BoxedSseResponse, StreamableHttpError<reqwest::Error>> {
        self.inner
            .get_stream(uri, session_id, last_event_id, auth_header, custom_headers)
            .await
    }

    async fn get_stream_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> Result<BoxedSseResponse, StreamableHttpError<reqwest::Error>> {
        self.inner
            .get_stream_with_max_sse_event_size(
                uri,
                session_id,
                last_event_id,
                auth_header,
                custom_headers,
                max_sse_event_size,
            )
            .await
    }
}

async fn decode_response(
    response: reqwest::Response,
    message: &ClientJsonRpcMessage,
    session_attached: bool,
    limit: usize,
    max_sse_event_size: usize,
) -> Result<StreamableHttpPostResponse, StreamableHttpError<reqwest::Error>> {
    let status = response.status();
    if let Some(header) = response.headers().get(WWW_AUTHENTICATE)
        && matches!(
            status,
            reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
        )
    {
        let header = header
            .to_str()
            .map_err(|_| refused("invalid www-authenticate header value"))?;
        return Err(if status == reqwest::StatusCode::UNAUTHORIZED {
            StreamableHttpError::AuthRequired(AuthRequiredError::new(header.to_owned()))
        } else {
            StreamableHttpError::InsufficientScope(InsufficientScopeError::new(
                header.to_owned(),
                header_scope(header),
            ))
        });
    }
    if matches!(
        status,
        reqwest::StatusCode::ACCEPTED | reqwest::StatusCode::NO_CONTENT
    ) {
        return Ok(StreamableHttpPostResponse::Accepted);
    }
    if status == reqwest::StatusCode::SERVICE_UNAVAILABLE
        && response
            .headers()
            .contains_key(crate::storage::refusal::STORAGE_REFUSAL_HEADER)
        && let ClientJsonRpcMessage::Request(request) = message
    {
        use crate::failure::{McpErrorExt as _, WireFailure as _};
        let body = read_response(response, limit).await?;
        let refusal: crate::storage::refusal::StorageRefusal =
            serde_json::from_slice(&body).map_err(StreamableHttpError::Deserialize)?;
        return Ok(StreamableHttpPostResponse::Json(
            ServerJsonRpcMessage::error(
                refusal
                    .error()
                    .mcp()
                    .tool_error(rift_protocol::error::ErrorPhase::Read),
                Some(request.id.clone()),
            ),
            None,
        ));
    }
    if status == reqwest::StatusCode::SERVICE_UNAVAILABLE
        && crate::http::WorkspaceRefusal::named_by(response.headers())
            == Some(crate::http::WorkspaceRefusal::Preparing)
        && let ClientJsonRpcMessage::Request(request) = message
    {
        return Ok(preparation_answer(request.id.clone()));
    }
    if status == reqwest::StatusCode::CONFLICT
        && let Some(refusal) = crate::http::WorkspaceRefusal::named_by(response.headers())
    {
        return workspace_refusal(refusal, message);
    }
    if status == reqwest::StatusCode::NOT_FOUND && session_attached {
        if matches!(
            message,
            ClientJsonRpcMessage::Request(request)
                if matches!(&request.request, rmcp::model::ClientRequest::CallToolRequest(call)
                    if call.params.name == crate::feedback::TOOL_NAME)
        ) {
            return Err(refused("feedback session expired"));
        }
        return Err(StreamableHttpError::SessionExpired);
    }
    decode_body_response(response, message, limit, max_sse_event_size).await
}

async fn decode_body_response(
    response: reqwest::Response,
    message: &ClientJsonRpcMessage,
    limit: usize,
    max_sse_event_size: usize,
) -> Result<StreamableHttpPostResponse, StreamableHttpError<reqwest::Error>> {
    let status = response.status();
    let session = response
        .headers()
        .get(HEADER_SESSION_ID)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let one_way = matches!(
        message,
        ClientJsonRpcMessage::Notification(_)
            | ClientJsonRpcMessage::Response(_)
            | ClientJsonRpcMessage::Error(_)
    );
    if status.is_success() && response.content_length() == Some(0) && one_way {
        return Ok(StreamableHttpPostResponse::Accepted);
    }
    if status.is_success()
        && content_type
            .as_deref()
            .is_some_and(|value| value.starts_with("text/event-stream"))
    {
        return Ok(StreamableHttpPostResponse::Sse(
            read_sse_response(response, limit.min(max_sse_event_size))?,
            session,
        ));
    }
    if status.is_success()
        && !content_type
            .as_deref()
            .is_some_and(|value| value.starts_with(JSON_MIME_TYPE))
    {
        return Err(StreamableHttpError::UnexpectedContentType(content_type));
    }
    let body = read_response(response, limit).await?;
    match serde_json::from_slice::<ServerJsonRpcMessage>(&body) {
        Ok(parsed) if status.is_success() || matches!(parsed, JsonRpcMessage::Error(_)) => {
            Ok(StreamableHttpPostResponse::Json(parsed, session))
        }
        Err(_) if status.is_success() && one_way => Ok(StreamableHttpPostResponse::Accepted),
        _ => Err(StreamableHttpError::UnexpectedServerResponse(Cow::Owned(
            format!("HTTP {status}: invalid JSON-RPC response"),
        ))),
    }
}

/// The answer to a request that arrives while the server prepares its workspace.
fn preparation_answer(id: rmcp::model::RequestId) -> StreamableHttpPostResponse {
    use crate::failure::{McpErrorExt as _, WireFailure as _};
    let failure = errors::server::read_unavailable()
        .operation("workspace preparation")
        .detail(crate::http::WorkspaceRefusal::Preparing.remedy())
        .error()
        .mcp()
        .tool_error(rift_protocol::error::ErrorPhase::Read);
    StreamableHttpPostResponse::Json(ServerJsonRpcMessage::error(failure, Some(id)), None)
}

/// A replacement answers a typed read refusal without discarding the connection.
fn workspace_refusal(
    refusal: crate::http::WorkspaceRefusal,
    message: &ClientJsonRpcMessage,
) -> Result<StreamableHttpPostResponse, StreamableHttpError<reqwest::Error>> {
    if matches!(
        refusal,
        crate::http::WorkspaceRefusal::Changing | crate::http::WorkspaceRefusal::MainOnly
    ) && let ClientJsonRpcMessage::Request(request) = message
    {
        use crate::failure::{McpErrorExt as _, WireFailure as _};
        let error = match refusal {
            crate::http::WorkspaceRefusal::MainOnly => workspace_limit_error(refusal),
            _ => errors::server::read_unavailable()
                .operation("workspace replacement")
                .detail(refusal.remedy())
                .error(),
        }
        .mcp()
        .tool_error(rift_protocol::error::ErrorPhase::Read);
        return Ok(StreamableHttpPostResponse::Json(
            JsonRpcMessage::error(error, Some(request.id.clone())),
            None,
        ));
    }
    Err(StreamableHttpError::UnexpectedServerResponse(Cow::Owned(
        refusal.remedy(),
    )))
}

/// The workspace limit is a refused configuration, including during discovery.
pub(crate) fn workspace_limit_error(refusal: crate::http::WorkspaceRefusal) -> RiftError {
    errors::server::read_invalid()
        .field("server.workspaces")
        .violation(refusal.remedy())
        .error()
}

/// Matches rmcp's quoted and unquoted scope handling for authentication errors.
fn header_scope(header: &str) -> Option<String> {
    let start = header.to_ascii_lowercase().find("scope=")? + "scope=".len();
    let value = &header[start..];
    if let Some(quoted) = value.strip_prefix('"') {
        return Some(quoted[..quoted.find('"')?].to_owned());
    }
    let end = value
        .find(|character: char| character == ',' || character == ';' || character.is_whitespace())
        .unwrap_or(value.len());
    (end > 0).then(|| value[..end].to_owned())
}

/// Bounds the complete POST response before the SSE parser retains any bytes.
/// The response bound also bounds every event, including an unfinished event.
fn read_sse_response(
    response: reqwest::Response,
    limit: usize,
) -> Result<BoxedSseResponse, StreamableHttpError<reqwest::Error>> {
    let declared = response.content_length();
    if declared.is_some_and(|length| length > u64::try_from(limit).unwrap_or(u64::MAX)) {
        return Err(refused("SSE response exceeds byte limit"));
    }
    let bytes = stream::try_unfold(
        (response, 0_usize),
        move |(mut response, received)| async move {
            let chunk = response.chunk().await.map_err(io::Error::other)?;
            let Some(chunk) = chunk else {
                if declared
                    .is_some_and(|length| length != u64::try_from(received).unwrap_or(u64::MAX))
                {
                    return Err(io::Error::other("SSE response content length differs"));
                }
                return Ok(None);
            };
            let received = received
                .checked_add(chunk.len())
                .filter(|received| *received <= limit)
                .ok_or_else(|| io::Error::other("SSE response exceeds byte limit"))?;
            Ok(Some((chunk, (response, received))))
        },
    );
    Ok(SseStream::from_bytes_stream(bytes).boxed())
}

async fn read_response(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, StreamableHttpError<reqwest::Error>> {
    let declared = response.content_length();
    if declared.is_some_and(|length| length > u64::try_from(limit).unwrap_or(u64::MAX)) {
        return Err(refused("JSON-RPC response exceeds byte limit"));
    }
    let mut buffer = MessageBuffer::new(limit);
    while let Some(chunk) = response.chunk().await? {
        buffer
            .write_all(&chunk)
            .map_err(|_| refused("JSON-RPC response exceeds byte limit"))?;
    }
    let bytes = buffer.into_bytes();
    if declared.is_some_and(|length| length != u64::try_from(bytes.len()).unwrap_or(u64::MAX)) {
        return Err(refused("JSON-RPC response content length differs"));
    }
    Ok(bytes)
}

fn encode_message(
    message: &impl Serialize,
    limit: usize,
) -> Result<Vec<u8>, StreamableHttpError<reqwest::Error>> {
    encode_bounded(message, limit).map_err(StreamableHttpError::Deserialize)
}

/// Encodes a message into an allocation of its own length: retained encodings are charged
/// by their allocation, which the shared buffer grows past the bytes it holds.
pub(crate) fn encode_bounded(
    message: &impl Serialize,
    limit: usize,
) -> Result<Vec<u8>, serde_json::Error> {
    let mut bytes = rift_protocol::message::encode_bounded(message, limit)?;
    bytes.shrink_to_fit();
    Ok(bytes)
}

fn refused(message: &'static str) -> StreamableHttpError<reqwest::Error> {
    StreamableHttpError::UnexpectedServerResponse(Cow::Borrowed(message))
}

#[cfg(test)]
mod tests;
