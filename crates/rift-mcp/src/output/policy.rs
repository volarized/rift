//! Result metadata and the representations of a tool answer a proxy forwards.

use std::borrow::Cow;
use std::sync::Arc;

use rmcp::model::{
    CallToolResult, ClientNotification, ClientRequest, CustomResult, ErrorCode, Extensions,
    JsonObject, ListToolsResult, ProtocolVersion, ReadResourceResult, ResourceContents,
    ServerConfig, ServerResult,
};
use rmcp::service::{NotificationContext, RequestContext, RoleServer};
use rmcp::{ErrorData, Service};
use serde_json::json;

use crate::checkout_watch::ListenStreams;
use crate::http::{OUTPUT_HEADER, OUTPUT_TEXT};

/// Cache lifetime of the server discovery and tool listing, in milliseconds.
pub(crate) const LISTING_TTL_MS: u64 = 3_600_000;
const SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";

/// Adds server metadata to every stdio result after rmcp dispatch, and gives each
/// `subscriptions/listen` request the streams it opens on before rmcp acknowledges it.
#[derive(Clone)]
pub(crate) struct ServedResults<S> {
    pub(crate) service: S,
    pub(crate) streams: ListenStreams,
}

impl<S: Service<RoleServer>> Service<RoleServer> for ServedResults<S> {
    async fn handle_request(
        &self,
        request: ClientRequest,
        mut context: RequestContext<RoleServer>,
    ) -> Result<ServerResult, ErrorData> {
        match &request {
            // A later stream starts from the count this list was answered on.
            ClientRequest::ListToolsRequest(_) => {
                self.streams.checkouts().look().await;
            }
            ClientRequest::SubscriptionsListenRequest(_) => {
                let _ = context.extensions.insert(self.streams.for_request());
            }
            _ => {}
        }
        let result = self
            .service
            .handle_request(request, context)
            .await
            .map_err(|mut error| {
                if error.code == ErrorCode::INVALID_PARAMS
                    && let Some(message) = crate::skills::bounded_uri_refusal(&error.message)
                {
                    error.message = message.into();
                }
                error
            })?;
        server_info(result)
    }

    async fn handle_notification(
        &self,
        notification: ClientNotification,
        context: NotificationContext<RoleServer>,
    ) -> Result<(), ErrorData> {
        self.service
            .handle_notification(notification, context)
            .await
    }

    fn get_info(&self) -> ServerConfig {
        self.service.get_info()
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        self.service.supported_protocol_versions()
    }
}

/// Sets the server identity, retaining the result's other metadata and fields.
fn server_info(mut result: ServerResult) -> Result<ServerResult, ErrorData> {
    let meta = match &mut result {
        ServerResult::DiscoverResult(result) => &mut result.meta,
        ServerResult::ListToolsResult(result) => &mut result.meta,
        ServerResult::InitializeResult(result) => &mut result.meta,
        ServerResult::CompleteResult(result) => &mut result.meta,
        ServerResult::GetPromptResult(result) => &mut result.meta,
        ServerResult::ListPromptsResult(result) => &mut result.meta,
        ServerResult::ListResourcesResult(result) => &mut result.meta,
        ServerResult::ListResourceTemplatesResult(result) => &mut result.meta,
        ServerResult::ReadResourceResult(result) => &mut result.meta,
        ServerResult::ListSkillsResult(result) => &mut result.meta,
        ServerResult::GetSkillResult(result) => &mut result.meta,
        ServerResult::ElicitResult(result) => &mut result.meta,
        ServerResult::CreateTaskResult(result) => &mut result.meta,
        ServerResult::GetTaskResult(result) => &mut result.meta,
        ServerResult::CallToolResult(result) => &mut result.meta,
        ServerResult::InputRequiredResult(result) => &mut result.meta,
        ServerResult::TaskAckResult(result) => &mut result.meta,
        ServerResult::SubscriptionsListenResult(listen) => {
            set_server_info(&mut listen.meta.0);
            return Ok(result);
        }
        // EmptyResult has no metadata field. Custom results and future result
        // types carry the same metadata in their JSON object.
        _ => {
            let mut value = serde_json::to_value(result)
                .map_err(|error| ErrorData::internal_error(error.to_string(), None))?;
            result_metadata(&mut value)?;
            return Ok(ServerResult::CustomResult(CustomResult(value)));
        }
    };
    set_server_info(&mut meta.get_or_insert_default().0);
    Ok(result)
}

/// Adds metadata to a result serialized by the HTTP service.
pub(crate) fn result_metadata(result: &mut serde_json::Value) -> Result<(), ErrorData> {
    let meta = result
        .as_object_mut()
        .ok_or_else(|| ErrorData::internal_error("result must be an object", None))?
        .entry("_meta")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| ErrorData::internal_error("result _meta must be an object", None))?;
    set_server_info(meta);
    Ok(())
}

fn set_server_info(meta: &mut JsonObject) {
    meta.insert(
        SERVER_INFO.to_owned(),
        json!({"name": "rift", "version": env!("CARGO_PKG_VERSION")}),
    );
}

/// The media type of the JSON content of a resource read.
const JSON_MEDIA_TYPE: &str = "application/json";

/// The short form of a tool input schema: its dialect, type, required names, and for each
/// property its types and description. Definitions, references, examples, formats and bounds
/// stay out, because the server checks each argument when it reads the call. A schema without
/// `properties` stays as it is.
fn compact_input_schema(schema: &JsonObject) -> JsonObject {
    let Some(serde_json::Value::Object(properties)) = schema.get("properties") else {
        return schema.clone();
    };
    let definitions = schema.get("$defs");
    let mut compact = JsonObject::new();
    for key in ["$schema", "type"] {
        if let Some(value) = schema.get(key) {
            compact.insert(key.to_owned(), value.clone());
        }
    }
    let properties = properties
        .iter()
        .map(|(name, property)| {
            let mut short = JsonObject::new();
            let mut types = Vec::new();
            schema_types(property, definitions, &mut types);
            match types.as_slice() {
                [] => {}
                [one] => {
                    short.insert("type".to_owned(), json!(one));
                }
                several => {
                    short.insert("type".to_owned(), json!(several));
                }
            }
            if let Some(description) = property.get("description") {
                short.insert("description".to_owned(), description.clone());
            }
            (name.clone(), serde_json::Value::Object(short))
        })
        .collect();
    compact.insert(
        "properties".to_owned(),
        serde_json::Value::Object(properties),
    );
    if let Some(required) = schema.get("required") {
        compact.insert("required".to_owned(), required.clone());
    }
    compact
}

/// Collects the distinct types of `schema` in order, following references into `definitions`
/// and alternatives, and leaving `null` out.
fn schema_types(
    schema: &serde_json::Value,
    definitions: Option<&serde_json::Value>,
    types: &mut Vec<String>,
) {
    if let Some(name) = schema
        .get("$ref")
        .and_then(serde_json::Value::as_str)
        .and_then(|reference| reference.strip_prefix("#/$defs/"))
        && let Some(target) = definitions.and_then(|definitions| definitions.get(name))
    {
        schema_types(target, definitions, types);
    }
    match schema.get("type") {
        Some(serde_json::Value::String(name)) => push_type(types, name),
        Some(serde_json::Value::Array(names)) => {
            for name in names.iter().filter_map(serde_json::Value::as_str) {
                push_type(types, name);
            }
        }
        _ => {}
    }
    for key in ["anyOf", "oneOf"] {
        if let Some(serde_json::Value::Array(alternatives)) = schema.get(key) {
            for alternative in alternatives {
                schema_types(alternative, definitions, types);
            }
        }
    }
}

fn push_type(types: &mut Vec<String>, name: &str) {
    if name != "null" && !types.iter().any(|known| known == name) {
        types.push(name.to_owned());
    }
}

/// The representations of answers that one proxy forwards.
///
/// A proxy holds one policy for its whole lifetime, so the surface it
/// advertises stays stable.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OutputPolicy {
    /// Forwards `content` and `structuredContent`, lists `outputSchema`, and forwards every
    /// content of a resource read.
    All,
    /// Forwards `content` alone, lists no `outputSchema`, and forwards the contents of a
    /// resource read that are not JSON when another representation is present.
    #[default]
    Text,
}

impl OutputPolicy {
    /// The policy a request names in [`OUTPUT_HEADER`]. A request without that header, or one
    /// that came over no HTTP connection, gets every representation.
    pub(crate) fn requested(extensions: &Extensions) -> Self {
        let text_alone = extensions
            .get::<axum::http::request::Parts>()
            .and_then(|parts| parts.headers.get(OUTPUT_HEADER))
            .is_some_and(|value| value == OUTPUT_TEXT);
        if text_alone { Self::Text } else { Self::All }
    }

    /// One page of the tool listing, as this policy advertises it.
    ///
    /// `Text` removes `output_schema` from every tool and shortens each input schema to its
    /// dialect, type, required names and the types and description of each property; all
    /// other fields of the page and of its tools stay as received.
    #[must_use]
    pub fn select_listing(self, mut listing: ListToolsResult) -> ListToolsResult {
        match self {
            Self::All => {}
            Self::Text => {
                for tool in &mut listing.tools {
                    tool.output_schema = None;
                    tool.input_schema = Arc::new(compact_input_schema(&tool.input_schema));
                }
            }
        }
        listing
    }

    /// One completed tool result, as this policy forwards it.
    ///
    /// `Text` removes `structured_content`; `content`, `is_error`, and the
    /// other fields stay as received.
    #[must_use]
    pub fn select_result(self, mut result: CallToolResult) -> CallToolResult {
        match self {
            Self::All => {}
            Self::Text => result.structured_content = None,
        }
        result
    }

    /// One completed resource read, as this policy forwards it.
    ///
    /// `Text` removes the contents whose `mimeType` is `application/json`, but only when another
    /// content remains, so a resource that holds JSON alone stays readable. The other fields
    /// stay as received.
    #[must_use]
    pub fn select_resource(self, mut result: ReadResourceResult) -> ReadResourceResult {
        match self {
            Self::All => {}
            Self::Text => {
                let holds_text = result.contents.iter().any(|content| !is_json(content));
                if holds_text {
                    result.contents.retain(|content| !is_json(content));
                }
            }
        }
        result
    }
}

/// True when `content` declares the JSON media type.
fn is_json(content: &ResourceContents) -> bool {
    let (ResourceContents::TextResourceContents { mime_type, .. }
    | ResourceContents::BlobResourceContents { mime_type, .. }) = content
    else {
        return false;
    };
    mime_type
        .as_deref()
        .is_some_and(|mime_type| mime_type.eq_ignore_ascii_case(JSON_MEDIA_TYPE))
}

#[cfg(test)]
mod tests {
    use rmcp::model::{
        CallToolResult, ContentBlock, Icon, JsonObject, ListToolsResult, MetaObject,
        ReadResourceResult, ResourceContents, ServerResult, Tool, ToolAnnotations,
    };
    use serde_json::json;

    use super::{OutputPolicy, SERVER_INFO, server_info};

    #[test]
    fn every_result_kind_carries_server_info_and_keeps_other_metadata() {
        macro_rules! result {
            ($kind:ident, $body:tt) => {{
                let mut value = json!($body);
                value["_meta"]["page"] = json!(true);
                value["_meta"][SERVER_INFO] = json!({"name": "other", "version": "0.0.0"});
                ServerResult::$kind(serde_json::from_value(value).expect(stringify!($kind)))
            }};
        }

        let results = vec![
            result!(DiscoverResult, {
                "resultType": "complete", "supportedVersions": ["2026-07-28"],
                "capabilities": {}, "ttlMs": 5, "cacheScope": "public"
            }),
            result!(InitializeResult, {
                "protocolVersion": "2025-11-25", "capabilities": {},
                "serverInfo": {"name": "rift", "version": "0.0.0"}
            }),
            result!(CompleteResult, {"completion": {"values": []}}),
            result!(GetPromptResult, {"messages": []}),
            result!(ListPromptsResult, {"prompts": []}),
            result!(ListResourcesResult, {"resources": []}),
            result!(ListResourceTemplatesResult, {"resourceTemplates": []}),
            result!(ReadResourceResult, {"contents": []}),
            result!(SubscriptionsListenResult, {
                "resultType": "complete",
                "_meta": {"io.modelcontextprotocol/subscriptionId": 1}
            }),
            result!(ListToolsResult, {
                "resultType": "complete", "tools": [], "nextCursor": "page-2"
            }),
            result!(ListSkillsResult, {"skills": []}),
            result!(GetSkillResult, {"skill": crate::skills::entry()}),
            result!(ElicitResult, {"action": "cancel"}),
            result!(CreateTaskResult, {
                "resultType": "task", "taskId": "task-1", "status": "working",
                "createdAt": "2026-01-01T00:00:00Z", "lastUpdatedAt": "2026-01-01T00:00:00Z",
                "ttlMs": null
            }),
            result!(GetTaskResult, {
                "resultType": "complete", "taskId": "task-1", "status": "working",
                "createdAt": "2026-01-01T00:00:00Z", "lastUpdatedAt": "2026-01-01T00:00:00Z",
                "ttlMs": null
            }),
            result!(CallToolResult, {"content": [], "isError": false}),
            result!(CallToolResult, {"content": [], "isError": true}),
            result!(InputRequiredResult, {"resultType": "input_required", "requestState": "opaque"}),
            result!(TaskAckResult, {"resultType": "complete"}),
            result!(CustomResult, {"resultType": "complete", "extension": true}),
        ];
        for result in results {
            let mut expected = serde_json::to_value(&result).expect("result serializes");
            expected["_meta"][SERVER_INFO] =
                json!({"name": "rift", "version": env!("CARGO_PKG_VERSION")});
            let result = server_info(result).expect("result metadata");
            assert_eq!(
                serde_json::to_value(result).expect("result serializes"),
                expected
            );
        }
        let empty = server_info(ServerResult::empty(())).expect("empty result metadata");
        assert_eq!(
            serde_json::to_value(empty).expect("empty result serializes"),
            json!({"_meta": {SERVER_INFO: {"name": "rift", "version": env!("CARGO_PKG_VERSION")}}})
        );
    }

    fn object(value: serde_json::Value) -> JsonObject {
        serde_json::from_value(value).expect("test schema must be a JSON object")
    }

    fn meta(key: &str) -> MetaObject {
        let mut meta = MetaObject::new();
        meta.insert(key.to_owned(), json!(true));
        meta
    }

    /// A tool with every field but `output_schema`.
    fn bare_tool(name: &'static str) -> Tool {
        Tool::new(
            name,
            "describes the tool",
            object(json!({"type": "object"})),
        )
        .with_title("Title")
        .with_annotations(ToolAnnotations::with_title("Annotated"))
        .with_icons(vec![Icon::new("https://example.test/icon.png")])
        .with_meta(meta("tool"))
    }

    fn described_tool(name: &'static str) -> Tool {
        bare_tool(name).with_raw_output_schema(
            object(json!({"type": "object", "properties": {"hits": {"type": "integer"}}})).into(),
        )
    }

    fn listing(tools: Vec<Tool>) -> ListToolsResult {
        let mut listing = ListToolsResult::with_all_items(tools);
        listing.next_cursor = Some("page-2".to_owned());
        listing.meta = Some(meta("page"));
        listing
    }

    #[test]
    fn default_policy_is_text() {
        assert_eq!(OutputPolicy::default(), OutputPolicy::Text);
    }

    #[test]
    fn all_leaves_a_listing_unchanged() {
        let page = listing(vec![described_tool("search"), described_tool("symbols")]);
        assert_eq!(OutputPolicy::All.select_listing(page.clone()), page);
    }

    #[test]
    fn text_removes_output_schema_from_every_tool_and_keeps_the_rest() {
        let page = listing(vec![
            described_tool("search"),
            described_tool("symbols"),
            bare_tool("symbols"),
        ]);
        let expected = listing(vec![
            bare_tool("search"),
            bare_tool("symbols"),
            bare_tool("symbols"),
        ]);
        let selected = OutputPolicy::Text.select_listing(page);
        assert_eq!(selected, expected);
        assert!(
            selected
                .tools
                .iter()
                .all(|tool| tool.output_schema.is_none())
        );
        assert_eq!(selected.next_cursor.as_deref(), Some("page-2"));
        assert_eq!(selected.meta, Some(meta("page")));
    }

    #[test]
    fn text_writes_an_input_schema_as_types_and_descriptions() {
        let schema = object(json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$defs": {"Address": {"type": "string", "pattern": "^rift:"}},
            "examples": [{"symbol": "rift://symbol/a"}],
            "type": "object",
            "properties": {
                "symbol": {
                    "description": "One address, or a list.",
                    "oneOf": [
                        {"$ref": "#/$defs/Address"},
                        {"type": "array", "items": {"$ref": "#/$defs/Address"}}
                    ]
                },
                "source": {
                    "description": "One source.",
                    "anyOf": [{"$ref": "#/$defs/Address"}, {"type": "null"}]
                },
                "page": {"description": "Page.", "type": "integer", "minimum": 1}
            },
            "additionalProperties": false,
            "required": ["symbol"]
        }));
        let tool = Tool::new("symbols", "describes the tool", schema);
        let selected = OutputPolicy::Text.select_listing(listing(vec![tool]));
        assert_eq!(
            serde_json::Value::Object((*selected.tools[0].input_schema).clone()),
            json!({
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "type": "object",
                "properties": {
                    "symbol": {"type": ["string", "array"], "description": "One address, or a list."},
                    "source": {"type": "string", "description": "One source."},
                    "page": {"type": "integer", "description": "Page."}
                },
                "required": ["symbol"]
            })
        );
    }

    #[test]
    fn text_leaves_an_empty_listing_unchanged() {
        let page = ListToolsResult::with_all_items(Vec::new());
        assert_eq!(OutputPolicy::Text.select_listing(page.clone()), page);
    }

    #[test]
    fn all_leaves_a_success_result_unchanged() {
        let result = CallToolResult::structured(json!({"results": []}));
        assert_eq!(OutputPolicy::All.select_result(result.clone()), result);
    }

    #[test]
    fn text_removes_structured_content_from_a_success_result() {
        let result = CallToolResult::structured(json!({"results": []})).with_meta(Some(meta("r")));
        let selected = OutputPolicy::Text.select_result(result.clone());
        assert_eq!(selected.structured_content, None);
        assert_eq!(selected.content, result.content);
        assert_eq!(selected.is_error, Some(false));
        assert_eq!(selected.result_type, result.result_type);
        assert_eq!(selected.meta, Some(meta("r")));
    }

    #[test]
    fn text_keeps_is_error_on_an_error_result_with_structured_content() {
        let result = CallToolResult::structured_error(json!({"code": "invalid_request"}));
        assert_eq!(OutputPolicy::All.select_result(result.clone()), result);
        let selected = OutputPolicy::Text.select_result(result.clone());
        assert_eq!(selected.is_error, Some(true));
        assert_eq!(selected.structured_content, None);
        assert_eq!(selected.content, result.content);
    }

    #[test]
    fn text_leaves_a_result_without_structured_content_unchanged() {
        let result = CallToolResult::success(vec![ContentBlock::text("plain")]);
        assert_eq!(OutputPolicy::Text.select_result(result.clone()), result);
    }

    fn content(text: &str, mime_type: &str) -> ResourceContents {
        ResourceContents::text(text, "rift://map").with_mime_type(mime_type)
    }

    /// A read with the compact text first and the JSON body second.
    fn two_content_read() -> ReadResourceResult {
        ReadResourceResult::new(vec![
            content("map 3f9a1c2e", "text/plain"),
            content("{}", "application/json"),
        ])
        .with_ttl_ms(5)
    }

    #[test]
    fn all_leaves_a_resource_read_unchanged() {
        let result = two_content_read();
        assert_eq!(OutputPolicy::All.select_resource(result.clone()), result);
    }

    #[test]
    fn text_keeps_only_the_text_content_of_a_resource_read() {
        let result = two_content_read();
        let selected = OutputPolicy::Text.select_resource(result.clone());
        assert_eq!(
            selected.contents,
            vec![content("map 3f9a1c2e", "text/plain")]
        );
        assert_eq!(selected.ttl_ms, result.ttl_ms);
        assert_eq!(selected.result_type, result.result_type);
    }

    #[test]
    fn text_leaves_a_json_only_resource_read_unchanged() {
        let result = ReadResourceResult::new(vec![content("{}", "application/json")]);
        assert_eq!(OutputPolicy::Text.select_resource(result.clone()), result);
    }

    #[test]
    fn text_leaves_an_empty_resource_read_unchanged() {
        let result = ReadResourceResult::new(Vec::new());
        assert_eq!(OutputPolicy::Text.select_resource(result.clone()), result);
    }

    #[test]
    fn text_keeps_a_content_without_a_media_type_and_a_blob() {
        let blob = ResourceContents::blob("AAAA", "rift://map");
        let plain = ResourceContents::TextResourceContents {
            uri: "rift://map".to_owned(),
            mime_type: None,
            text: "t".to_owned(),
            meta: None,
        };
        let result = ReadResourceResult::new(vec![
            content("{}", "Application/JSON"),
            blob.clone(),
            plain.clone(),
        ]);
        let selected = OutputPolicy::Text.select_resource(result);
        assert_eq!(selected.contents, vec![blob, plain]);
    }
}
