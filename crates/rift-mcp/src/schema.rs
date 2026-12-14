//! Deterministic export of the served MCP tool surface.
//!
//! [`schema_document`] serializes the same tool router [`RiftMcp`] runs, so
//! the exported document and the served surface come from one definition:
//! tool names and descriptions from the `#[tool]` methods, request and
//! response schemas derived from the `rift_protocol` wire models.
//! Export orchestration lives in `rift-schema-export`; this module owns only
//! the schema for the MCP surface served by [`RiftMcp`].

use std::sync::Arc;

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

/// The symbol the examples of a server reading the global scope by default name: a trait of a
/// crates.io release the global index holds.
const GLOBAL_EXAMPLE_SYMBOL: &str = "rift://symbol/rust/serde_core/ser#Serialize";

/// The caller the flow example of a server reading the global scope by default starts at, in
/// the package of [`GLOBAL_EXAMPLE_SYMBOL`].
const GLOBAL_EXAMPLE_CALLER: &str = "rift://symbol/rust/serde_core/ser#Serialize/serialize";

/// The callee the flow example of a server reading the global scope by default ends at.
const GLOBAL_EXAMPLE_CALLEE: &str = "rift://symbol/rust/serde_core/ser#Serializer/serialize_str";

/// The release of [`GLOBAL_EXAMPLE_SYMBOL`]'s package the pinned examples read.
const GLOBAL_EXAMPLE_REVISION: &str = "rift://revision/cargo/serde_core@1.0.229";

/// The search example of a server reading the global scope by default. Its `SERVICE :search`
/// names no `:scope`, so the workspace's default scope selects the package it names.
const GLOBAL_EXAMPLE_SEARCH: &str = concat!(
    "SELECT ?id ?registry ?name { SERVICE :search { ?hit :query \"Serialize\"; :target \"symbol\"; ",
    ":packages '[{\"manager\":\"cargo\",\"registry\":\"crates.io\",\"name\":\"serde_core\"}]'^^rdf:JSON; ",
    ":symbol ?symbol; :index ?index . ?symbol :fqdn ?id; :registry ?registry; :name ?name } } ORDER BY ?index LIMIT 5"
);

/// Replaces the examples of `search`, `edges`, `flows` with ones that read a package
/// release, for a server whose `[search] default_scope` is `global`, and drops every other
/// example that names a project: in nested input definitions and in output schemas too.
///
/// The declared examples name a project's own symbols and files, which a server holding no
/// project cannot answer. Symbol candidates retain their public-address examples because
/// their source selection is independent of the search default.
pub(crate) fn serve_global_examples(tools: &mut [rmcp::model::Tool]) {
    for tool in tools.iter_mut() {
        if tool.name == "symbols" {
            continue;
        }
        drop_local_examples(Arc::make_mut(&mut tool.input_schema));
        if let Some(output) = tool.output_schema.as_mut() {
            drop_local_examples(Arc::make_mut(output));
        }
    }
    for tool in tools {
        let mut examples = match tool.name.as_ref() {
            "search" => json!([{ "query": GLOBAL_EXAMPLE_SEARCH }]),
            "edges" => json!([
                { "fqdn": GLOBAL_EXAMPLE_SYMBOL },
                { "fqdn": GLOBAL_EXAMPLE_SYMBOL, "revision": GLOBAL_EXAMPLE_REVISION },
            ]),
            "flows" => json!([
                { "from": GLOBAL_EXAMPLE_CALLER, "to": GLOBAL_EXAMPLE_CALLEE },
            ]),
            _ => continue,
        };
        if tool.name != "search" {
            for example in examples.as_array_mut().expect("tool examples") {
                example["context"] = json!({"kind":"package", "manager":"cargo", "registry":"crates.io", "name":"serde_core"});
            }
        }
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
    let mut addresses = Vec::new();
    example_addresses(example, &mut addresses);
    addresses.iter().any(|address| {
        if address.starts_with("rift://symbol/") {
            SymbolAddress::parse(address).is_err()
                || example
                    .get("context")
                    .and_then(|value| serde_json::from_value::<SymbolNamespace>(value.clone()).ok())
                    .is_none_or(|context| context.is_local())
        } else if address.starts_with("rift://revision/") {
            !Revision::parse(address)
                .is_ok_and(|revision| matches!(revision.point(), RevisionPoint::Release(..)))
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
            if served.name == "symbols" {
                assert_eq!(served.input_schema, declared.input_schema);
                assert_eq!(served.output_schema, declared.output_schema);
                let schema = serde_json::Value::Object(served.input_schema.as_ref().clone());
                let validator = jsonschema::validator_for(&schema).expect("candidate input schema");
                for example in examples {
                    assert!(validator.is_valid(example), "{example}");
                }
                continue;
            }
            if !matches!(served.name.as_ref(), "search" | "edges" | "flows") {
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
        assert!(GLOBAL_EXAMPLE_SYMBOL.contains(&format!("/{}/", package.name)));
        assert!(GLOBAL_EXAMPLE_REVISION.contains(&format!("/{}@", package.name)));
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
        let mut symbols = 0_usize;
        for tool in &served {
            if tool.name == "symbols" {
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
                    let mut addresses = Vec::new();
                    example_addresses(example, &mut addresses);
                    symbols += addresses
                        .iter()
                        .filter(|address| address.starts_with("rift://symbol/"))
                        .count();
                }
            }
        }
        assert!(symbols > 0, "the global examples name package symbols");
    }

    #[test]
    fn feedback_advertises_a_non_idempotent_external_write() {
        let tool = tool_listing()
            .into_iter()
            .find(|tool| tool.name == "feedback")
            .expect("feedback is advertised");
        let annotations = tool.annotations.expect("feedback has annotations");
        assert_eq!(annotations.read_only_hint, Some(false));
        assert_eq!(annotations.destructive_hint, Some(false));
        assert_eq!(annotations.idempotent_hint, Some(false));
        assert_eq!(annotations.open_world_hint, Some(true));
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
                        assert!(!object.contains_key("warnings"), "{syntax_element}");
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
}
