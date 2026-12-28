//! Deterministic export of the served MCP tool surface.
//!
//! [`schema_document`] serializes the same tool router [`RiftMcp`] runs, so
//! the exported document and the served surface come from one definition:
//! tool names and descriptions from the `#[tool]` methods, request and
//! response schemas derived from the `rift_protocol` wire models.
//! Export orchestration lives in `rift-schema-export`; this module owns only
//! the schema for the MCP surface served by [`RiftMcp`].

use std::sync::Arc;

use rift_protocol::context::ReadContext;
use rmcp::handler::server::router::tool::ToolRouter;
use serde_json::json;

use crate::RiftMcp;

/// One-line summary rendered at the top of the exported document.
const DOCUMENT_DESCRIPTION: &str =
    "Tools served by the Rift MCP server, with the JSON Schemas derived from the Rust wire models.";

impl RiftMcp {
    /// The tool router the server serves and [`schema_document`] exports: the routes the
    /// `#[tool]` methods declare, with no optional output property advertising a `null` arm.
    ///
    /// rmcp derives every tool schema through its own `SchemaSettings::draft2020_12()`
    /// generator, which takes no transform, and schemars gives each `Option<T>` field a
    /// `null` arm. An input keeps it: a caller may send `null` for an optional parameter, and
    /// the arm shows that omitting it is allowed. The wire models omit an absent optional
    /// answer field, so every served output schema passes
    /// [`rift_protocol::schema::strip_optional_null_arms`] here, the one path from the
    /// declared routes to a caller.
    pub(crate) fn tool_router() -> ToolRouter<Self> {
        let mut router = Self::declared_tool_router();
        for route in router.map.values_mut() {
            let tool = &mut route.attr;
            if let Some(output) = tool.output_schema.as_mut() {
                let output = Arc::make_mut(output);
                rift_protocol::schema::strip_optional_null_arms(output);
                rift_protocol::schema::strip_response_warnings(output);
                if tool.name.as_ref() == "search" {
                    // This result union contains only objects. Keep its union constraints
                    // while declaring the root type required by earlier MCP clients.
                    output.insert("type".to_owned(), json!("object"));
                }
            }
        }
        router
    }
}

/// The argument that names what a tool reads.
const CONTEXT_FIELD: &str = "context";

/// The tool that reads the files of the project also under a context that names a package.
const SEARCH_TOOL: &str = "search";

/// The tool that compares two states, each named by a context of its own.
const CHANGE_TOOL: &str = "change";

/// The arguments of [`CHANGE_TOOL`] that each take a context.
const CHANGE_SIDES: [&str; 2] = ["from", "to"];

/// Whether `tool` reads code: its input takes a `context`.
pub(crate) fn takes_context(tool: &rmcp::model::Tool) -> bool {
    tool.input_schema
        .get("properties")
        .and_then(serde_json::Value::as_object)
        .is_some_and(|properties| properties.contains_key(CONTEXT_FIELD))
}

/// Whether the served tool `name` reads code, by the schema the router declares for it.
fn tool_takes_context(name: &str) -> bool {
    static READING_TOOLS: std::sync::LazyLock<Vec<String>> = std::sync::LazyLock::new(|| {
        RiftMcp::tool_router()
            .list_all()
            .iter()
            .filter(|tool| takes_context(tool))
            .map(|tool| tool.name.to_string())
            .collect()
    });
    READING_TOOLS.iter().any(|tool| tool == name)
}

/// A context argument of a call that names no worktree although what it reads differs
/// between worktrees.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnnamedContext {
    /// The argument: `context`, or `from` or `to` of a `change`.
    pub argument: &'static str,
    /// What the argument reads. A side of a `change` left out reads the project the other
    /// side names.
    pub context: ReadContext,
    /// Whether the call is refused without a worktree in a repository with several checkouts.
    /// `false` for a search under a package: its query decides whether it reads packages
    /// alone.
    pub required: bool,
}

/// The context arguments of a call of the tool `name` that name no worktree although they
/// need one, as [`ReadContext::lacks_worktree`] decides, and
/// [`ReadContext::search_lacks_worktree`] for a search; one left out reads live files.
///
/// A context the tool refuses, such as a malformed one, is not listed: the tool names what is
/// wrong with it.
#[must_use]
pub fn contexts_without_worktree(
    name: &str,
    arguments: Option<&serde_json::Map<String, serde_json::Value>>,
) -> Vec<UnnamedContext> {
    let names: &[&'static str] = if tool_takes_context(name) {
        &[CONTEXT_FIELD]
    } else if name == CHANGE_TOOL {
        &CHANGE_SIDES
    } else {
        return Vec::new();
    };
    let written = |argument: &'static str| {
        arguments
            .and_then(|arguments| arguments.get(argument))
            .filter(|value| !value.is_null())
    };
    let project = names
        .iter()
        .copied()
        .filter_map(|argument| ReadContext::parse(written(argument)?.as_str()?).ok())
        .find_map(|context| context.project().map(str::to_owned));
    names
        .iter()
        .copied()
        .filter_map(|argument| {
            let (context, required) = match written(argument) {
                None => (
                    ReadContext::default().with_project(project.as_deref()),
                    true,
                ),
                Some(value) => {
                    let value = value.as_str()?;
                    let required = ReadContext::lacks_worktree(value);
                    let searched = name == SEARCH_TOOL && ReadContext::search_lacks_worktree(value);
                    if !required && !searched {
                        return None;
                    }
                    (ReadContext::parse(value).ok()?, required)
                }
            };
            Some(UnnamedContext {
                argument,
                context,
                required,
            })
        })
        .collect()
}

/// The tools `tools/list` serves for a repository with `checkouts` checkouts: with more
/// than one, every tool that reads code lists `context` as required, and `change` lists
/// `from` and `to`, since a call must name each worktree it reads.
pub(crate) fn require_context(tools: &mut [rmcp::model::Tool], checkouts: usize) {
    if checkouts < 2 {
        return;
    }
    for tool in tools {
        let arguments: &[&str] = if takes_context(tool) {
            &[CONTEXT_FIELD]
        } else if tool.name == CHANGE_TOOL {
            &CHANGE_SIDES
        } else {
            continue;
        };
        let schema = Arc::make_mut(&mut tool.input_schema);
        let required = schema
            .entry("required")
            .or_insert_with(|| serde_json::Value::Array(Vec::new()));
        if let serde_json::Value::Array(required) = required {
            for argument in arguments {
                if !required.iter().any(|field| field == argument) {
                    required.push(json!(argument));
                }
            }
        }
    }
}

/// The search example of a server reading the global scope by default. Its `SERVICE :search`
/// names no `:scope`, so the workspace's default scope selects the package it names.
const GLOBAL_EXAMPLE_SEARCH: &str = concat!(
    "SELECT ?id ?registry ?name { SERVICE :search { ?hit :query \"Serialize\"; :target \"symbol\"; ",
    ":packages '[{\"manager\":\"cargo\",\"registry\":\"crates.io\",\"name\":\"serde_core\"}]'^^rdf:JSON; ",
    ":symbol ?symbol; :index ?index . ?symbol :fqdn ?id; :registry ?registry; :name ?name } } ORDER BY ?index LIMIT 5"
);

/// Replaces the example of `search` with one that reads a package release, for a server whose
/// `[search] default_scope` is `global`, and drops every other example that names a project:
/// in nested input definitions and in output schemas too.
///
/// The declared examples name a project's own symbols and files, which a server holding no
/// project cannot answer. Symbol, edge and flow candidates retain their public-address
/// examples because their source selection is independent of the search default.
pub(crate) fn serve_global_examples(tools: &mut [rmcp::model::Tool]) {
    for tool in tools.iter_mut() {
        if matches!(
            tool.name.as_ref(),
            "symbols" | "edges" | "flows" | "sources"
        ) {
            continue;
        }
        drop_local_examples(Arc::make_mut(&mut tool.input_schema));
        if let Some(output) = tool.output_schema.as_mut() {
            drop_local_examples(Arc::make_mut(output));
        }
    }
    for tool in tools
        .iter_mut()
        .filter(|tool| tool.name.as_ref() == "search")
    {
        let examples = json!([{ "query": GLOBAL_EXAMPLE_SEARCH }]);
        Arc::make_mut(&mut tool.input_schema).insert("examples".to_owned(), examples);
    }
}

/// Removes, at every depth of `schema`, each example that names a project, and an `examples`
/// list left empty.
fn drop_local_examples(schema: &mut serde_json::Map<String, serde_json::Value>) {
    if let Some(serde_json::Value::Array(examples)) = schema.get_mut("examples") {
        examples.retain(|example| !names_a_project(example));
        if examples.is_empty() {
            schema.remove("examples");
        }
    }
    for value in schema.values_mut() {
        drop_local_examples_in(value);
    }
}

fn drop_local_examples_in(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(object) => drop_local_examples(object),
        serde_json::Value::Array(items) => items.iter_mut().for_each(drop_local_examples_in),
        _ => {}
    }
}

/// Whether `example` names what only a project index answers: a project path, a symbol whose
/// owner is neither a package nor a runtime, a revision other than a release,
/// or a project source unit.
fn names_a_project(example: &serde_json::Value) -> bool {
    use rift_protocol::identity::{SymbolAddress, SymbolNamespace};
    use rift_protocol::revision::{Revision, RevisionPoint};

    if has_path_field(example) {
        return true;
    }
    let project_revision = example
        .get(rift_protocol::revision::REVISION_FIELD)
        .and_then(serde_json::Value::as_str)
        .is_some_and(|revision| {
            !Revision::parse(revision)
                .is_ok_and(|revision| matches!(revision.point(), RevisionPoint::Release(..)))
        });
    if project_revision {
        return true;
    }
    let mut addresses = Vec::new();
    example_addresses(example, &mut addresses);
    addresses.iter().any(|address| {
        if address.starts_with("rift://symbol/") {
            SymbolAddress::parse(address).is_err()
                || example
                    .get("context")
                    .and_then(|value| serde_json::from_value::<SymbolNamespace>(value.clone()).ok())
                    .is_none_or(|context| context.is_local())
        } else {
            rift_protocol::identity::SourceAddress::parse(address).is_ok_and(|source| {
                source.namespace() == rift_protocol::identity::SourceNamespace::Local
            })
        }
    })
}

fn has_path_field(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(fields) => {
            fields.contains_key("path") || fields.values().any(has_path_field)
        }
        serde_json::Value::Array(items) => items.iter().any(has_path_field),
        _ => false,
    }
}

/// Every `rift://` address an example names, in example text order: whole string values,
/// and the addresses a SPARQL example holds inside its query text.
fn example_addresses(value: &serde_json::Value, addresses: &mut Vec<String>) {
    match value {
        serde_json::Value::String(text) => {
            let mut rest = text.as_str();
            while let Some(start) = rest.find("rift://") {
                let tail = &rest[start..];
                let end = tail
                    .find(|character: char| {
                        character.is_whitespace() || matches!(character, '>' | '"' | '\'')
                    })
                    .unwrap_or(tail.len());
                addresses.push(tail[..end].to_owned());
                rest = &tail[end..];
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                example_addresses(item, addresses);
            }
        }
        serde_json::Value::Object(fields) => {
            for field in fields.values() {
                example_addresses(field, addresses);
            }
        }
        _ => {}
    }
}

/// Renders the document the docs site publishes: one entry per served tool
/// with its name, description, input schema, and output schema, sorted by
/// name.
///
/// Output is pretty-printed, ends with a trailing newline, and is
/// byte-identical across calls because `serde_json` stores objects as sorted
/// maps.
#[must_use]
pub fn schema_document() -> String {
    let mut tools = RiftMcp::tool_router().list_all();
    tools.sort_by(|left, right| left.name.cmp(&right.name));
    let document = McpDocument {
        description: DOCUMENT_DESCRIPTION.to_owned(),
        tools: tools
            .into_iter()
            .map(|tool| McpToolDefinition {
                name: tool.name.into_owned(),
                description: tool.description.map(std::borrow::Cow::into_owned),
                input_schema: (*tool.input_schema).clone(),
                output_schema: tool.output_schema.map(|schema| (*schema).clone()),
            })
            .collect(),
    };
    let document = serde_json::to_value(document).unwrap_or_default();
    rift_protocol::schema::render_json_document(document)
}

/// The JSON Schema of the document [`schema_document`] renders, which the docs build turns
/// into the TypeScript type its components read the document through.
#[must_use]
pub fn schema_document_schema() -> String {
    let schema = serde_json::to_value(schemars::schema_for!(McpDocument)).unwrap_or_default();
    rift_protocol::schema::render_json_document(schema)
}

/// The document the docs site publishes as `mcp.json`.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct McpDocument {
    /// What the document describes.
    pub description: String,
    /// Every served tool, sorted by name.
    pub tools: Vec<McpToolDefinition>,
}

/// One served tool of [`McpDocument`].
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct McpToolDefinition {
    /// The tool's name.
    pub name: String,
    /// The tool's description.
    pub description: Option<String>,
    /// JSON Schema of the tool's arguments.
    pub input_schema: serde_json::Map<String, serde_json::Value>,
    /// JSON Schema of the tool's structured answer.
    pub output_schema: Option<serde_json::Map<String, serde_json::Value>>,
}

/// Returns the served tool listing `RiftMcp` runs, sorted by name.
///
/// `RiftMcp::tool_router` is `pub(crate)`, so this is the one path a
/// consumer outside this crate has to the same [`rmcp::model::Tool`] values
/// [`schema_document`] serializes. `rift configure skill` reads each tool's
/// name, description, and JSON Schema straight from these typed values to
/// generate its skill, rather than round-tripping the exported
/// document back through JSON.
#[must_use]
pub fn tool_listing() -> Vec<rmcp::model::Tool> {
    RiftMcp::tool_router().list_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each example a server reading the global scope by default lists is a request its tool
    /// accepts, and the search example's service selects the package it names under the
    /// default scope.
    #[test]
    fn global_examples_are_accepted_requests_naming_a_package_release() {
        let declared = tool_listing();
        let mut served = declared.clone();
        serve_global_examples(&mut served);
        for (declared, served) in declared.iter().zip(&served) {
            let examples = served.input_schema["examples"]
                .as_array()
                .expect("every tool lists examples");
            if matches!(
                served.name.as_ref(),
                "symbols" | "edges" | "flows" | "sources"
            ) {
                assert_eq!(served.input_schema, declared.input_schema);
                assert_eq!(served.output_schema, declared.output_schema);
                let schema = serde_json::Value::Object(served.input_schema.as_ref().clone());
                let validator = jsonschema::validator_for(&schema).expect("candidate input schema");
                for example in examples {
                    assert!(validator.is_valid(example), "{example}");
                }
                continue;
            }
            if served.name.as_ref() != "search" {
                let kept = declared.input_schema["examples"]
                    .as_array()
                    .expect("every tool lists examples")
                    .iter()
                    .filter(|example| !names_a_project(example))
                    .collect::<Vec<_>>();
                assert_eq!(
                    examples.iter().collect::<Vec<_>>(),
                    kept,
                    "{} keeps its examples that name no project",
                    served.name
                );
                continue;
            }
            let schema = serde_json::Value::Object(served.input_schema.as_ref().clone());
            let validator = jsonschema::validator_for(&schema).expect("input schema compiles");
            for example in examples {
                assert!(validator.is_valid(example), "{}: {example}", served.name);
                let text = example.to_string();
                assert!(
                    !text.contains("rift://symbol/local") && !text.contains("\"path\""),
                    "{}: {example}",
                    served.name
                );
            }
        }
        let query = rift_search::sparql::GraphQuery::parse(
            GLOBAL_EXAMPLE_SEARCH,
            &rift_search::sparql::GraphLimits::default(),
        )
        .expect("the search example parses")
        .with_default_scope(&rift_protocol::read::SearchScope::Global);
        let [selection] = query.retrieval_requests() else {
            panic!("the search example selects one producer");
        };
        assert_eq!(
            selection.request.scope,
            rift_protocol::read::SearchScope::Global
        );
        let [package] = selection.request.packages.as_slice() else {
            panic!("the search example names one package");
        };
        assert_eq!(
            (package.manager.as_str(), package.registry.as_deref()),
            ("cargo", Some("crates.io"))
        );
        assert_eq!(package.name, "serde_core");
    }

    /// The input schema of `tool`, then its output schema when it has one.
    fn tool_schemas(tool: &rmcp::model::Tool) -> Vec<serde_json::Value> {
        std::iter::once(tool.input_schema.as_ref())
            .chain(tool.output_schema.as_deref())
            .map(|schema| serde_json::Value::Object(schema.clone()))
            .collect()
    }

    /// Every `examples` list at any depth of `schema`.
    fn every_examples_list<'a>(
        schema: &'a serde_json::Value,
        lists: &mut Vec<&'a serde_json::Value>,
    ) {
        match schema {
            serde_json::Value::Object(fields) => {
                if let Some(examples) = fields.get("examples") {
                    lists.push(examples);
                }
                for field in fields.values() {
                    every_examples_list(field, lists);
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    every_examples_list(item, lists);
                }
            }
            _ => {}
        }
    }

    /// Global search, edge and flow examples name released sources at every schema depth.
    /// Symbol candidate examples keep the declared source-selection contract.
    #[test]
    fn global_examples_name_package_or_runtime_namespaces_alone() {
        let declared = tool_listing();
        let mut declared_lists = 0_usize;
        for tool in &declared {
            let schemas = tool_schemas(tool);
            let mut lists = Vec::new();
            for schema in &schemas {
                every_examples_list(schema, &mut lists);
            }
            declared_lists += lists
                .iter()
                .filter(|examples| {
                    examples
                        .as_array()
                        .is_some_and(|items| items.iter().any(names_a_project))
                })
                .count();
        }
        assert!(
            declared_lists > 0,
            "the declared schemas carry project examples"
        );
        let mut served = declared.clone();
        serve_global_examples(&mut served);
        for tool in &served {
            if matches!(
                tool.name.as_ref(),
                "symbols" | "edges" | "flows" | "sources"
            ) {
                let original = declared
                    .iter()
                    .find(|original| original.name == tool.name)
                    .expect("declared candidate tool");
                assert_eq!(tool_schemas(tool), tool_schemas(original));
                continue;
            }
            let schemas = tool_schemas(tool);
            let mut lists = Vec::new();
            for schema in &schemas {
                every_examples_list(schema, &mut lists);
            }
            for examples in lists {
                let items = examples.as_array().expect("examples are a list");
                assert!(!items.is_empty(), "{}: an empty examples list", tool.name);
                for example in items {
                    assert!(!names_a_project(example), "{}: {example}", tool.name);
                }
            }
        }
    }

    #[test]
    fn every_tool_lists_its_title_and_annotations() {
        let expected = [
            ("change", "Compare two states"),
            ("edges", "Read edges"),
            ("feedback", "Send feedback"),
            ("flows", "Find flows"),
            ("search", "Search"),
            ("sources", "Read sources"),
            ("symbols", "Read symbols"),
        ];
        let tools = tool_listing();
        assert_eq!(tools.len(), expected.len());
        for (tool, (name, title)) in tools.iter().zip(expected) {
            assert_eq!(tool.name, name);
            let tool = serde_json::to_value(tool).expect("tool serializes");
            assert_eq!(tool["title"], title, "{name}");
            let annotations = if name == "feedback" {
                json!({
                    "readOnlyHint": false,
                    "destructiveHint": false,
                    "openWorldHint": true
                })
            } else {
                json!({"readOnlyHint": true})
            };
            assert_eq!(tool["annotations"], annotations, "{name}");
        }
    }

    /// The example of the feedback tool reports about a tool the server has.
    #[test]
    fn the_feedback_example_names_a_served_tool() {
        let tools = tool_listing();
        let feedback = tools
            .iter()
            .find(|tool| tool.name == "feedback")
            .expect("feedback");
        let text = feedback.input_schema["examples"][0]["text"]
            .as_str()
            .expect("the example carries a report");
        let named = text
            .strip_prefix("The ")
            .and_then(|rest| rest.split_once(" tool "))
            .map(|(name, _)| name);
        assert!(
            tools.iter().any(|tool| Some(tool.name.as_ref()) == named),
            "{text}"
        );
    }

    #[test]
    fn symbols_and_edges_serve_their_mock_descriptions() {
        let tools = tool_listing();
        let description = |name: &str| {
            tools
                .iter()
                .find(|tool| tool.name == name)
                .and_then(|tool| tool.description.as_deref())
                .expect("tool description")
                .to_owned()
        };
        assert_eq!(
            description("symbols"),
            "Rift will fetch a symbol (or list of symbols) from the index at a given context (with one checkout, the default is its live files)."
        );
        assert_eq!(
            description("edges"),
            "Reads every edge of a symbol: what it calls, uses and contains, and what calls, uses and contains it. Each edge names the line where it is written. `edges` also asks the configured language server; `symbols` does not.\n\nUse `flows` for a path between two symbols."
        );
        let edges = tools
            .iter()
            .find(|tool| tool.name == "edges")
            .expect("edges");
        assert!(edges.input_schema["properties"].get("binding").is_none());
    }

    #[test]
    fn tool_listing_output_schemas_follow_the_output_policy() {
        // Served tools/list coverage: proxy::tests::
        // text_output_strips_schemas_and_structured_content_through_the_handlers.
        use crate::output::OutputPolicy;

        let listing = rmcp::model::ListToolsResult::with_all_items(tool_listing());
        let all = OutputPolicy::All.select_listing(listing.clone());
        assert_eq!(all, listing);
        for tool in &all.tools {
            let tool = serde_json::to_value(tool).expect("tool serializes");
            assert!(tool["outputSchema"].is_object(), "{}", tool["name"]);
        }

        let text = OutputPolicy::default().select_listing(listing);
        // The text listing writes each input schema in its short form; every other field is the
        // full listing without `outputSchema`.
        let mut expected = serde_json::to_value(all).expect("listing serializes");
        let mut text = serde_json::to_value(text).expect("listing serializes");
        for listing in [&mut expected, &mut text] {
            for tool in listing["tools"].as_array_mut().expect("tool listing") {
                let tool = tool.as_object_mut().expect("tool object");
                tool.remove("outputSchema");
                tool.remove("inputSchema");
            }
        }
        assert_eq!(text, expected);
    }

    /// Bytes of the tool array of a default `tools/list` answer, as compact JSON.
    fn listing_bytes(tools: Vec<rmcp::model::Tool>) -> usize {
        use crate::output::OutputPolicy;

        let listing = OutputPolicy::default()
            .select_listing(rmcp::model::ListToolsResult::with_all_items(tools));
        serde_json::to_string(&listing.tools)
            .expect("tools serialize")
            .len()
    }

    /// The tool array of `tools/list` without `--output all` stays within 12 KB, the size of a
    /// client's first read.
    #[test]
    fn tool_listing_stays_within_twelve_kilobytes() {
        const LIMIT: usize = 12 * 1024;
        let bytes = listing_bytes(tool_listing());
        assert!(
            bytes <= LIMIT,
            "tool array has {bytes} bytes, limit {LIMIT}"
        );
    }

    #[test]
    fn tool_listing_size_gate_counts_a_long_description() {
        let mut tools = tool_listing();
        let base = listing_bytes(tools.clone());
        tools[0].description = Some(std::borrow::Cow::Owned("x".repeat(6 * 1024)));
        assert!(listing_bytes(tools) > base + 5 * 1024);
    }

    #[test]
    fn tool_output_schemas_exclude_operator_diagnostics() {
        let document: serde_json::Value =
            serde_json::from_str(&schema_document()).expect("exported MCP document");
        for tool in document["tools"].as_array().expect("tool listing") {
            let schema = &tool["output_schema"];
            for definition in [
                "ReadWarning",
                "DocumentationWarning",
                "GlobalPageWarningCode",
            ] {
                assert!(schema["$defs"].get(definition).is_none(), "{definition}");
            }
            let mut pending = vec![schema];
            while let Some(syntax_element) = pending.pop() {
                match syntax_element {
                    serde_json::Value::Object(object) => {
                        // The `edges` answer serves the standard library targets without a source.
                        let served = object.get("warnings").is_some_and(|warnings| {
                            warnings["items"]["$ref"]
                                .as_str()
                                .is_some_and(|name| name.ends_with("/EdgeWarning"))
                        });
                        assert!(
                            served || !object.contains_key("warnings"),
                            "{syntax_element}"
                        );
                        pending.extend(object.values());
                    }
                    serde_json::Value::Array(items) => pending.extend(items),
                    serde_json::Value::String(value) => assert_ne!(value, "warnings"),
                    _ => {}
                }
            }
        }
    }

    #[test]
    fn object_output_unions_keep_their_original_constraints() {
        let declared = RiftMcp::declared_tool_router().list_all();
        let served = tool_listing();
        for name in ["symbols", "search"] {
            let original = declared
                .iter()
                .find(|tool| tool.name == name)
                .expect("declared tool");
            let current = served
                .iter()
                .find(|tool| tool.name == name)
                .expect("served tool");
            let mut expected = original
                .output_schema
                .as_deref()
                .expect("declared output")
                .clone();
            rift_protocol::schema::strip_optional_null_arms(&mut expected);
            rift_protocol::schema::strip_response_warnings(&mut expected);
            expected.entry("type").or_insert(json!("object"));
            let actual = current
                .output_schema
                .as_deref()
                .expect("served output")
                .clone();
            assert_eq!(
                actual, expected,
                "{name} keeps every original union constraint"
            );
        }
    }

    /// The names of the listed tools whose input lists `argument` as required.
    fn requiring(tools: &[rmcp::model::Tool], argument: &str) -> Vec<String> {
        tools
            .iter()
            .filter(|tool| {
                tool.input_schema
                    .get("required")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|required| required.iter().any(|field| field == argument))
            })
            .map(|tool| tool.name.to_string())
            .collect()
    }

    /// With one checkout a call may leave `context` out; with two, every tool that reads code
    /// requires it, `change` requires both of its sides, and the rest of each schema is the
    /// one the router declares.
    #[test]
    fn context_is_required_on_every_reading_tool_with_two_checkouts() {
        let mut one = tool_listing();
        super::require_context(&mut one, 1);
        assert_eq!(requiring(&one, "context"), Vec::<String>::new());
        assert_eq!(one, tool_listing());

        let mut two = tool_listing();
        super::require_context(&mut two, 2);
        let mut reading: Vec<String> = tool_listing()
            .iter()
            .filter(|tool| super::takes_context(tool))
            .map(|tool| tool.name.to_string())
            .collect();
        reading.sort();
        let mut required = requiring(&two, "context");
        required.sort();
        assert_eq!(required, ["edges", "flows", "search", "sources", "symbols"]);
        assert_eq!(required, reading);
        for name in &reading {
            assert!(super::tool_takes_context(name), "{name}");
        }
        assert!(!super::tool_takes_context("change"));
        for side in ["from", "to"] {
            assert!(
                requiring(&two, side).contains(&"change".to_owned()),
                "{side}"
            );
        }
        let declared = tool_listing();
        for tool in &two {
            let original = declared
                .iter()
                .find(|declared| declared.name == tool.name)
                .ok_or("declared tool")
                .unwrap_or_else(|missing| panic!("{missing} {}", tool.name));
            let mut listed = tool.input_schema.as_ref().clone();
            if let Some(serde_json::Value::Array(required)) = listed.get_mut("required") {
                let sides = tool.name == "change";
                required.retain(|field| {
                    field != "context" && !(sides && (field == "from" || field == "to"))
                });
                if required.is_empty() && !original.input_schema.contains_key("required") {
                    listed.remove("required");
                }
            }
            assert_eq!(&listed, original.input_schema.as_ref(), "{}", tool.name);
        }
        let mut again = two.clone();
        super::require_context(&mut again, 3);
        assert_eq!(again, two, "context is listed once");
    }

    /// A context left out, and one that needs a worktree and names none, is listed under its
    /// argument. A side of a change left out reads the project the other side names, and a
    /// context the tool refuses is left to it.
    #[test]
    fn a_call_lists_each_context_that_names_no_worktree() {
        let unnamed = |tool: &str, arguments: &serde_json::Value| -> Vec<(&'static str, String)> {
            super::contexts_without_worktree(tool, arguments.as_object())
                .into_iter()
                .map(|unnamed| (unnamed.argument, unnamed.context.value()))
                .collect()
        };
        let live = "worktree=.".to_owned();
        let head = "worktree=.&revision=HEAD".to_owned();
        for tool in ["edges", "flows", "search", "sources", "symbols"] {
            for (arguments, value) in [
                (json!({}), &live),
                (json!({"context": null}), &live),
                (json!({"context": ""}), &live),
                (json!({"context": "revision=HEAD"}), &head),
            ] {
                let expected = [("context", value.clone())];
                assert_eq!(unnamed(tool, &arguments), expected, "{tool} {arguments}");
            }
            for arguments in [
                json!({"context": "worktree=."}),
                json!({"context": "revision=main"}),
                json!({"context": "branch=main"}),
                json!({"context": 1}),
            ] {
                assert!(unnamed(tool, &arguments).is_empty(), "{tool} {arguments}");
            }
        }
        assert_eq!(
            unnamed("change", &json!({})),
            [("from", live.clone()), ("to", live.clone())]
        );
        assert_eq!(
            unnamed("change", &json!({"from": "revision=HEAD", "to": null})),
            [("from", head), ("to", live.clone())]
        );
        assert_eq!(
            unnamed("change", &json!({"from": "revision=main"})),
            [("to", live)]
        );
        assert_eq!(
            unnamed(
                "change",
                &json!({"from": "worktree=agent-a&project=sample"})
            ),
            [("to", "worktree=.&project=sample".to_owned())]
        );
        for named in [
            json!({"from": "worktree=.", "to": "context: worktree=agent-a"}),
            json!({"from": "revision=main", "to": "revision=v0.0.126"}),
            json!({"from": "worktree=.", "to": {"revision": "HEAD"}}),
            json!({"from": "worktree=.", "to": "package=pkg:cargo/serde@1.0.228"}),
        ] {
            assert!(unnamed("change", &named).is_empty(), "{named}");
        }
        assert!(unnamed("feedback", &json!({})).is_empty());
    }

    /// A search under a package that names no worktree is listed and not required, since its
    /// query may read packages alone. The other tools read the release itself.
    #[test]
    fn a_search_under_a_package_is_listed_without_being_required() {
        let package = "package=pkg:cargo/serde@1.0.228";
        let listed = |tool: &str, context: &str| -> Vec<(String, bool)> {
            super::contexts_without_worktree(tool, json!({"context": context}).as_object())
                .into_iter()
                .map(|unnamed| (unnamed.context.value(), unnamed.required))
                .collect()
        };
        assert_eq!(
            listed("search", package),
            [(format!("worktree=.&{package}"), false)]
        );
        assert_eq!(
            listed("search", "staged=true"),
            [("worktree=.&staged=true".to_owned(), true)]
        );
        assert!(listed("search", &format!("worktree=agent-a&{package}")).is_empty());
        for tool in ["edges", "flows", "sources", "symbols"] {
            assert!(listed(tool, package).is_empty(), "{tool}");
        }
    }
}
