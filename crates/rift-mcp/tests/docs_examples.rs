//! Capture the documentation fixtures through the live, in-process MCP surface.

#[allow(dead_code)]
mod global_api;
mod hermetic_search;
mod settled_edges;
#[allow(dead_code)]
mod workspace_client;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use global_api::{FixtureOptions, GlobalFixture, SymbolFixture};
use rift_history::fixture::{commit_all_at, git, init};
use rift_protocol::error::{ErrorCode, RetryDirective};
use rift_protocol::identity::{SourceAddress, SymbolAddress};
use rift_protocol::revision::Revision;
use rmcp::{
    RoleClient, RoleServer, ServiceExt as _,
    model::{CallToolRequestParams, CallToolResponse, CallToolResult, ReadResourceRequestParams},
    service::{RequestContext, RunningService},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use workspace_client::{
    TestResult, captured_seed, query_after_population, resource_json, resource_text,
    served_prepared_workspace, served_workspace, symbol_request, tool_request,
};

const MAP_URI: &str = "rift://map";
const FIXTURE_CONFIGURATION: &str = include_str!("fixtures/docs-example/rift.toml");

/// Keeps the capture's loopback endpoint out of the illustrated configuration and tree revision.
fn served_configuration(endpoint: &str) -> String {
    format!(
        "{FIXTURE_CONFIGURATION}\n\
         [global]\nenabled = true\nendpoint = \"{endpoint}\"\nattempts = 1\n\n\
         [source]\nexclude = [\"rift.toml\"]\n"
    )
}

const PACKAGE_QUERIES: &[(&str, &str)] = &[
    (
        "package-scope",
        r#"SELECT ?id ?registry ?name {
  SERVICE :search {
    ?hit :query "beacon"; :target "symbol"; :scope "global";
         :packages '[{"manager":"cargo","registry":"crates.io","name":"demo"}]'^^rdf:JSON;
         :symbol ?symbol; :index ?index .
    ?symbol :fqdn ?id; :registry ?registry; :name ?name
  }
}
ORDER BY ?index
LIMIT 5"#,
    ),
    (
        "pinned-package",
        r#"SELECT ?id ?registry ?name {
  SERVICE :search {
    ?hit :query "beacon"; :target "symbol"; :scope "all";
         :packages '[{"manager":"cargo","registry":"crates.io","name":"demo","version":"1.0.0"}]'^^rdf:JSON;
         :symbol ?symbol; :index ?index .
    ?symbol :fqdn ?id; :name ?name .
    OPTIONAL { ?symbol :registry ?registry }
  }
}
ORDER BY ?index
LIMIT 5"#,
    ),
];
const FIXTURE: &[(&str, &str, &str)] = &[
    (
        "Cargo.toml",
        "toml",
        include_str!("fixtures/docs-example/Cargo.toml"),
    ),
    (
        "README.md",
        "markdown",
        include_str!("fixtures/docs-example/README.md"),
    ),
    ("rift.toml", "toml", FIXTURE_CONFIGURATION),
    (
        "rust-toolchain.toml",
        "toml",
        include_str!("fixtures/docs-example/rust-toolchain.toml"),
    ),
    (
        "src/config.rs",
        "rust",
        include_str!("fixtures/docs-example/src/config.rs"),
    ),
    (
        "src/error.rs",
        "rust",
        include_str!("fixtures/docs-example/src/error.rs"),
    ),
    (
        "src/lib.rs",
        "rust",
        include_str!("fixtures/docs-example/src/lib.rs"),
    ),
    (
        "src/main.rs",
        "rust",
        include_str!("fixtures/docs-example/src/main.rs"),
    ),
];

const QUERIES: &[(&str, &str)] = &[
    (
        "select-symbols",
        "SELECT ?symbol ?name { ?symbol a :Symbol; :name ?name } ORDER BY ?name ?symbol LIMIT 5",
    ),
    (
        "name-prefix",
        r#"SELECT ?symbol ?name {
  ?symbol a :Symbol; :name ?name .
  FILTER(STRSTARTS(?name, "load"))
}
ORDER BY ?name"#,
    ),
    (
        "symbol-name",
        "SELECT ?symbol ?kind {\n  ?symbol a :Symbol; :name \"load_config\"; :kind ?kind\n} ORDER BY ?symbol",
    ),
    (
        "full-text",
        r#"SELECT ?symbol ?name ?source {
  SERVICE :search {
    ?hit :query "load_config"; :target "symbol";
         :symbol ?symbol; :source ?source; :index ?index .
    ?symbol :name ?name
  }
}
ORDER BY ?index
LIMIT 3"#,
    ),
    (
        "regex",
        r#"SELECT ?path ?start ?end ?source {
  SERVICE :search {
    ?hit :pattern "tokio::[A-Za-z_]+"; :target "file";
         :include '["source"]'^^rdf:JSON;
         :path ?path; :start ?start; :end ?end; :source ?source .
  }
}
ORDER BY ?path ?start"#,
    ),
    (
        "edge-provider",
        r#"ASK {
  ?symbol a :Symbol; :name "load_config"; :calls ?target .
  ?edge a :Edge; :from ?symbol; :to ?target; :kinds :calls; :provider "static" .
}"#,
    ),
    (
        "physical-usages",
        r#"SELECT ?unit ?start ?end {
  ?symbol a :Symbol; :name "load_config"; :usages ?usage .
  ?usage :range [ :unit ?unit; :start ?start; :end ?end ] .
}
ORDER BY ?unit ?start"#,
    ),
    (
        "references",
        r#"SELECT ?caller {
  ?symbol a :Symbol; :name "load_config" .
  ?caller :references ?symbol .
}
ORDER BY ?caller"#,
    ),
    (
        "calls",
        r#"SELECT ?callee {
  ?symbol a :Symbol; :name "load_config" .
  ?symbol :calls/:calls ?callee .
}
ORDER BY ?callee"#,
    ),
    (
        "binary-calls",
        r#"SELECT ?caller ?callee {
  ?caller a :Symbol; :name "main"; :calls ?callee .
  ?callee :name "load_default_config" .
}
ORDER BY ?caller ?callee"#,
    ),
    (
        "transitive-references",
        r#"SELECT DISTINCT ?caller {
  ?symbol a :Symbol; :name "parse_config" .
  ?symbol ^:references+ ?caller .
}
ORDER BY ?caller"#,
    ),
    (
        "changes",
        r#"SELECT ?symbol ?kind {
  SERVICE :search {
    ?hit :change '{"from": {"revision": "baseline"},"to": {"revision": "HEAD"}}'^^rdf:JSON;
         :symbol ?symbol; :change ?change .
    ?change :kind ?kind .
  }
}
ORDER BY ?symbol ?kind"#,
    ),
    (
        "commits",
        r#"SELECT ?message ?revision {
  SERVICE :search {
    ?hit :target "commit"; :query "configuration"; :hit ?record .
    ?record :commit ?commit .
    ?commit :message ?message; :revision ?revision .
  }
}
ORDER BY ?message ?revision"#,
    ),
];

fn carries_warnings(value: &Value) -> bool {
    match value {
        Value::Object(fields) => fields.iter().any(|(name, field)| {
            // The `edges` answer serves the warnings of standard library targets; each counts
            // them.
            let served = field.as_array().is_some_and(|warnings| {
                warnings
                    .iter()
                    .all(|warning| warning.get("targets").is_some())
            });
            (name == "warnings" && !served) || carries_warnings(field)
        }),
        Value::Array(items) => items.iter().any(carries_warnings),
        _ => false,
    }
}

fn check_capture(text: &str, answer: &Value) {
    assert!(
        !carries_warnings(answer),
        "MCP capture carries warnings: {answer}"
    );
    assert!(
        !text
            .lines()
            .any(|line| line.trim_start().starts_with("warning | ")),
        "MCP capture carries a warning line: {text}"
    );
}

fn check_search_examples(examples: &Map<String, Value>) -> TestResult<()> {
    let selected = &examples["select-symbols"];
    let table = selected["text"].as_str().ok_or("search text")?;
    let mut lines = table.lines();
    assert_eq!(lines.next(), Some("rows 1-5 of 5 | page 1/1"), "{table}");
    assert_eq!(
        lines.next(),
        Some("context: worktree=. (main worktree)"),
        "{table}"
    );
    assert_eq!(lines.next(), Some(""), "{table}");
    let header = lines.next().ok_or("search table header")?;
    assert_eq!(
        header.split('|').map(str::trim).collect::<Vec<_>>(),
        ["", "?symbol", "?name", ""],
        "{table}"
    );
    let divider = lines.next().ok_or("search table divider")?;
    let divider_cells: Vec<_> = divider
        .trim_matches('|')
        .split('|')
        .map(str::trim)
        .collect();
    assert_eq!(divider_cells.len(), 2, "{table}");
    assert!(
        divider_cells
            .iter()
            .all(|cell| cell.len() >= 3 && cell.bytes().all(|byte| byte == b'-')),
        "{table}"
    );
    let rows: Vec<_> = lines.collect();
    assert_eq!(rows.len(), 5, "{table}");
    assert!(
        rows.iter()
            .any(|row| row.contains("<rift://symbol/rust/example_project/config#Config>")),
        "{table}"
    );
    assert!(
        rows.iter()
            .all(|row| row.starts_with("| ") && row.ends_with(" |")),
        "{table}"
    );

    let boolean = &examples["edge-provider"];
    assert_eq!(
        boolean["text"]
            .as_str()
            .and_then(|text| text.lines().next()),
        Some("row 1 | page 1/1"),
        "{boolean}"
    );

    let commits = &examples["commits"];
    let commit_rows = workspace_client::query::rows(&commits["json"])?;
    let commit_text = commits["text"].as_str().ok_or("commit search text")?;
    let text_rows: Vec<_> = commit_text.lines().skip(5).collect();
    assert!(!commit_rows.is_empty(), "{commits}");
    assert_eq!(commit_rows.len(), text_rows.len(), "{commits}");
    for (binding, row) in commit_rows.iter().zip(text_rows) {
        let revision = workspace_client::query::literal(binding, "revision")?;
        assert!(
            matches!(revision.len(), 40 | 64)
                && revision.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "{commits}"
        );
        let revision_cell = row
            .rsplit('|')
            .nth(1)
            .map(str::trim)
            .ok_or("commit revision cell")?;
        assert_eq!(revision_cell, format!("\"{}\"", &revision[..8]), "{row}");
    }

    let callers = |name: &str| -> TestResult<Vec<String>> {
        workspace_client::query::rows(&examples[name]["json"])?
            .iter()
            .map(|row| workspace_client::query::iri(row, "caller").map(str::to_owned))
            .collect()
    };
    let (direct, transitive) = (callers("references")?, callers("transitive-references")?);
    assert_eq!(direct.len(), 1, "{direct:?}");
    assert!(transitive.len() > direct.len(), "{transitive:?}");

    check_binary_call_example(&examples["binary-calls"])?;

    let changes = &examples["changes"];
    let change_text = changes["text"].as_str().ok_or("changes text")?;
    assert!(
        change_text.lines().skip(2).all(|row| row.len() < 120),
        "{change_text}"
    );
    assert_eq!(
        workspace_client::query::rows(&changes["json"])?.len(),
        1,
        "{changes}"
    );

    let prefixed = &examples["name-prefix"];
    let names = workspace_client::query::rows(&prefixed["json"])?
        .iter()
        .map(|row| workspace_client::query::literal(row, "name"))
        .collect::<TestResult<Vec<_>>>()?;
    assert_eq!(names, ["load_config", "load_default_config"], "{prefixed}");
    Ok(())
}

fn check_binary_call_example(example: &Value) -> TestResult {
    let rows = workspace_client::query::rows(&example["json"])?;
    assert_eq!(rows.len(), 1, "{example}");
    assert_eq!(
        workspace_client::query::iri(&rows[0], "caller")?,
        "rift://symbol/rust/example_project#main",
        "{example}"
    );
    assert_eq!(
        workspace_client::query::iri(&rows[0], "callee")?,
        "rift://symbol/rust/example_project/config#load_default_config",
        "{example}"
    );
    Ok(())
}

/// The answer an example declares in the test.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Expect {
    #[default]
    Answer,
    Empty,
    Error(ErrorCode),
}

struct Example {
    name: &'static str,
    tool: &'static str,
    arguments: Value,
    expect: Expect,
}

impl Example {
    fn new(name: &'static str, tool: &'static str, arguments: Value) -> Self {
        Self {
            name,
            tool,
            arguments,
            expect: Expect::Answer,
        }
    }

    fn symbols(name: &'static str, arguments: Value) -> Self {
        Self::new(name, "symbols", arguments)
    }

    fn expect(mut self, expect: Expect) -> Self {
        self.expect = expect;
        self
    }

    async fn capture(
        self,
        client: &RunningService<RoleClient, ()>,
    ) -> TestResult<(&'static str, Value)> {
        let mut answer = capture_tool(client, self.tool, self.arguments).await?;
        answer["_expect"] = serde_json::to_value(self.expect)?;
        Ok((self.name, answer))
    }
}

/// Maximum calls for one question, including the first.
const TEMPORARY_ATTEMPTS: usize = 5;
/// The pause before the capture asks such a question again.
const TEMPORARY_DELAY: Duration = Duration::from_millis(500);

/// Asks again while the server answers that it is temporarily unavailable, as that answer tells
/// an agent to do. Every other refusal is the answer at once, and the temporary one is the
/// answer after the last attempt.
async fn call_when_available(
    client: &RunningService<RoleClient, ()>,
    tool: &'static str,
    arguments: &Value,
) -> TestResult<CallToolResult> {
    let request = tool_request(tool, arguments);
    for _attempt in 1..TEMPORARY_ATTEMPTS {
        let response = client.call_tool(request.clone()).await?;
        if response.is_error != Some(true) {
            return Ok(response);
        }
        let failure = workspace_client::tool_failure(&response)?;
        if failure.code != ErrorCode::TemporarilyUnavailable
            || failure.retry != RetryDirective::SameRequest
        {
            return Ok(response);
        }
        tokio::time::sleep(TEMPORARY_DELAY).await;
    }
    Ok(client.call_tool(request).await?)
}

/// Captures the text and structured answer. Check before removing client metadata.
async fn capture_tool(
    client: &RunningService<RoleClient, ()>,
    tool: &'static str,
    arguments: Value,
) -> TestResult<Value> {
    let response = call_when_available(client, tool, &arguments).await?;
    let text = response
        .content
        .first()
        .and_then(rmcp::model::ContentBlock::as_text)
        .ok_or("tool response is missing its compact text")?
        .text
        .as_str();
    let error = if response.is_error == Some(true) {
        Some(workspace_client::tool_failure(&response)?.code)
    } else {
        None
    };
    let mut answer = match &response.structured_content {
        Some(answer) => answer.clone(),
        None => serde_json::to_value(&response)?,
    };
    check_capture(text, &answer);
    if let Some(fields) = answer.as_object_mut() {
        fields.remove("_meta");
        fields.remove("view");
    }
    Ok(
        json!({ "tool": tool, "arguments": arguments, "text": text, "json": answer, "_error": error }),
    )
}

struct ExampleSchemas {
    tools: BTreeMap<String, (jsonschema::Validator, jsonschema::Validator)>,
}

impl ExampleSchemas {
    fn published() -> TestResult<Self> {
        let mut tools = BTreeMap::new();
        for tool in rift_mcp::schema::tool_listing() {
            let input = Value::Object(tool.input_schema.as_ref().clone());
            let output = Value::Object(
                tool.output_schema
                    .as_ref()
                    .ok_or_else(|| format!("tool {} has no output schema", tool.name))?
                    .as_ref()
                    .clone(),
            );
            tools.insert(
                tool.name.to_string(),
                (
                    jsonschema::validator_for(&input)?,
                    jsonschema::validator_for(&output)?,
                ),
            );
        }
        Ok(Self { tools })
    }

    fn check(&self, example: &Value, expect: Expect, error: Option<ErrorCode>) -> Vec<String> {
        let mut failures = Vec::new();
        if let Expect::Error(code) = expect
            && !caller_error(code)
        {
            failures.push(format!(
                "invalid expected error\n\t{} cannot be declared as an expected error.",
                error_name(code)
            ));
        }
        match (expect, error) {
            (Expect::Error(wanted), Some(actual)) if wanted == actual => {}
            (Expect::Error(wanted), actual) => failures.push(error_failure(example, Some(wanted), actual)),
            (_, Some(actual)) => failures.push(error_failure(example, None, Some(actual))),
            (Expect::Answer, None) if !has_answer(&example["json"]) => failures.push(
                "empty answer\n\texpected: at least one row, source, edge, flow or byte. Declare Expect::Empty for an empty answer.".to_owned()),
            (Expect::Empty, None) if has_answer(&example["json"]) => failures.push(
                "unexpected answer\n\texpected: no row, source, edge, flow or byte, as Expect::Empty declares.".to_owned()),
            _ => {}
        }
        if let Some(tool) = example["tool"].as_str() {
            if let Some((input, output)) = self.tools.get(tool) {
                // An invalid_request example may deliberately violate the input schema.
                if expect != Expect::Error(ErrorCode::InvalidRequest) {
                    schema_failures(input, &example["arguments"], "input", &mut failures);
                }
                // Tool errors have text content and no structured answer schema.
                if error.is_none() {
                    schema_failures(output, &example["json"], "output", &mut failures);
                }
            } else {
                failures.push(format!("tool has no published schema: {tool}"));
            }
        }
        failures.extend(check_answer_content(example));
        failures
    }
}

fn caller_error(code: ErrorCode) -> bool {
    matches!(
        code,
        ErrorCode::InvalidRequest | ErrorCode::ResourceNotFound | ErrorCode::LimitExceeded
    )
}

fn error_name(code: ErrorCode) -> String {
    serde_json::to_value(code)
        .expect("serialize error code")
        .as_str()
        .expect("error code string")
        .to_owned()
}

fn error_failure(
    example: &Value,
    expected: Option<ErrorCode>,
    actual: Option<ErrorCode>,
) -> String {
    let answer = match actual {
        Some(code) => format!(
            "{} - {}",
            error_name(code),
            example["text"]
                .as_str()
                .unwrap_or_default()
                .lines()
                .skip(1)
                .map(str::trim)
                .collect::<Vec<_>>()
                .join(" ")
        ),
        None => example["text"].as_str().unwrap_or_default().to_owned(),
    };
    let expected = expected.map_or_else(|| "an answer".to_owned(), error_name);
    let reason = if actual.is_none() {
        "expected error"
    } else {
        "unexpected error"
    };
    let mut failure = format!(
        "{reason}\n\trequest:  {}\n\tanswer:   {answer}\n\texpected: {expected}\n\tFix the tool or the request.",
        example["arguments"]
    );
    if let Some(code) = actual.filter(|code| !caller_error(*code)) {
        failure.push(' ');
        failure.push_str(&error_name(code));
        failure.push_str(" cannot be declared as an expected error.");
    }
    failure
}

fn schema_failures(
    validator: &jsonschema::Validator,
    instance: &Value,
    plane: &str,
    failures: &mut Vec<String>,
) {
    for error in validator.iter_errors(instance) {
        failures.push(format!(
            "{plane} schema mismatch\n\t{}: {error}",
            error.instance_path()
        ));
    }
}

/// Count result entries, never a symbol wrapper or a closest match.
fn has_answer(answer: &Value) -> bool {
    let nonempty = |value: &Value| value.as_array().is_some_and(|items| !items.is_empty());
    nonempty(&answer["answer"]["bindings"])
        || nonempty(&answer["answer"]["triples"])
        || answer["answer"]["value"].is_boolean()
        || nonempty(&answer["flows"])
        || nonempty(&answer["changes"])
        || answer["symbols"].as_array().is_some_and(|symbols| {
            symbols.iter().any(|symbol| {
                nonempty(&symbol["sources"])
                    || nonempty(&symbol["edges"]["in"]["items"])
                    || nonempty(&symbol["edges"]["out"]["items"])
            })
        })
        || answer["contents"].as_array().is_some_and(|contents| {
            contents.iter().any(|content| {
                content["text"]
                    .as_str()
                    .is_some_and(|text| !text.is_empty())
                    || content["blob"]
                        .as_str()
                        .is_some_and(|blob| !blob.is_empty())
            })
        })
        || nonempty(&answer["worktrees"])
}

fn check_examples(capture: &mut Value) -> TestResult {
    let schemas = ExampleSchemas::published()?;
    let used = used_examples(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/content"))?;
    let mut failures = Vec::new();
    let mut total = 0;
    let mut check = |name: &str, example: &mut Value| -> TestResult {
        total += 1;
        let fields = example.as_object_mut().ok_or("docs example object")?;
        let expect = fields
            .remove("_expect")
            .map(serde_json::from_value)
            .transpose()?
            .unwrap_or_default();
        let error = fields
            .remove("_error")
            .map(serde_json::from_value::<Option<ErrorCode>>)
            .transpose()?
            .flatten();
        let address_failures = fields.remove("_address_failures").unwrap_or(json!([]));
        let mut issues = schemas.check(example, expect, error);
        issues.extend(serde_json::from_value::<Vec<String>>(address_failures)?);
        if !used.contains(name) {
            issues.push("example is not used by a page".to_owned());
        }
        if !issues.is_empty() {
            failures.push(format!(
                "docs example {name} failed: {}",
                issues.join("\n\t")
            ));
        }
        Ok(())
    };
    check("map", &mut capture["map"])?;
    for (name, example) in capture["queries"]
        .as_object_mut()
        .ok_or("docs example queries")?
    {
        check(name, example)?;
    }
    if failures.is_empty() {
        return Ok(());
    }
    Err(format!(
        "{}\n\n{} of {total} examples failed. Run `just generate` to repeat this check.",
        failures.join("\n\n"),
        failures.len()
    )
    .into())
}

/// Checks both answer forms, including nested flow steps and map entries.
fn check_answer_content(example: &Value) -> Vec<String> {
    fn visit(value: &Value, failures: &mut BTreeSet<String>) {
        match value {
            Value::Object(fields) => {
                for (key, value) in fields {
                    check_text(key, failures);
                    if key == "symbol" && value.as_str().is_some_and(|text| text.starts_with("_:"))
                    {
                        failures.insert("symbol has no address".to_owned());
                    }
                    visit(value, failures);
                }
                // Search projection uses a symbol suffix for an addressless hit and an
                // address prefix for a registry-qualified hit. Neither prints an address.
                if fields.get("type").and_then(Value::as_str) == Some("blank_node")
                    && fields
                        .get("value")
                        .and_then(Value::as_str)
                        .is_some_and(|label| {
                            label.ends_with("_6_73796d626f6c_")
                                || label.split('_').nth(1).is_some_and(|part| {
                                    part.starts_with("726966743a2f2f73796d626f6c2f")
                                })
                        })
                {
                    failures.insert("symbol has no address".to_owned());
                }
            }
            Value::Array(values) => values.iter().for_each(|value| visit(value, failures)),
            Value::String(text) => check_text(text, failures),
            _ => {}
        }
    }
    fn check_text(text: &str, failures: &mut BTreeSet<String>) {
        for word in text.split(|character: char| !character.is_ascii_alphabetic()) {
            if matches!(word, "unresolved" | "unavailable") {
                failures.insert(format!("answer contains {word}"));
            }
        }
        if text.contains(">=0") {
            failures.insert("answer contains >=0".to_owned());
        }
    }
    let mut failures = BTreeSet::new();
    visit(&example["json"], &mut failures);
    visit(&example["text"], &mut failures);
    // Text labels are shortened, so inspect their column as well as the full JSON key.
    let mut symbol_columns = Vec::new();
    for line in example["text"].as_str().unwrap_or_default().lines() {
        let cells: Vec<_> = line.split('|').map(str::trim).collect();
        if cells.iter().any(|cell| cell.starts_with('?')) {
            symbol_columns = cells
                .iter()
                .enumerate()
                .filter_map(|(index, cell)| {
                    matches!(*cell, "?symbol" | "?caller" | "?callee" | "?from" | "?to")
                        .then_some(index)
                })
                .collect();
        } else if symbol_columns
            .iter()
            .any(|&index| cells.get(index).is_some_and(|cell| cell.starts_with("_:")))
        {
            failures.insert("symbol has no address".to_owned());
        }
    }
    failures.into_iter().collect()
}

fn page_examples(page: &str) -> BTreeSet<String> {
    let mut body = String::new();
    let mut fence = None;
    for line in page.lines() {
        let line = line.trim_start();
        if line.starts_with("```") || line.starts_with("~~~") {
            let marker = &line[..3];
            if fence == Some(marker) {
                fence = None;
            } else if fence.is_none() {
                fence = Some(marker);
            }
        } else if fence.is_none() {
            body.push_str(line);
            body.push('\n');
        }
    }
    for (open, close) in [("{/*", "*/}"), ("<!--", "-->")] {
        while let Some(start) = body.find(open) {
            let end = body[start..]
                .find(close)
                .map_or(body.len(), |end| start + end + close.len());
            body.replace_range(start..end, "");
        }
    }
    let mut used = BTreeSet::new();
    for tag in body
        .split('<')
        .skip(1)
        .filter_map(|tail| tail.split_once('>').map(|(tag, _)| tag))
    {
        if tag.strip_prefix("WorkspaceMapExample").is_some_and(|tail| {
            tail.is_empty() || tail.starts_with(char::is_whitespace) || tail.starts_with('/')
        }) {
            used.insert("map".to_owned());
        }
        if let Some(tail) = tag
            .strip_prefix("ReadExample")
            .filter(|tail| tail.starts_with(char::is_whitespace))
            && let Some((_, name)) = tail.split_once("name")
            && let Some(name) = name.trim_start().strip_prefix('=')
        {
            let name = name.trim_start();
            if let Some(quote @ ('"' | '\'')) = name.chars().next()
                && let Some((name, _)) = name[1..].split_once(quote)
            {
                used.insert(name.to_owned());
            }
        }
    }
    used
}

fn used_examples(directory: &Path) -> TestResult<BTreeSet<String>> {
    let mut used = BTreeSet::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            used.extend(used_examples(&path)?);
        } else if matches!(
            path.extension().and_then(|value| value.to_str()),
            Some("mdx" | "md")
        ) {
            used.extend(page_examples(&fs::read_to_string(path)?));
        }
    }
    Ok(used)
}

fn answer_addresses(example: &Value) -> BTreeSet<String> {
    fn collect(value: &Value, addresses: &mut BTreeSet<String>) {
        match value {
            Value::Object(fields) => fields.values().for_each(|value| collect(value, addresses)),
            Value::Array(values) => values.iter().for_each(|value| collect(value, addresses)),
            Value::String(text) => {
                for (offset, _) in text.match_indices("rift://") {
                    let address = text[offset..]
                        .split(|character: char| {
                            character.is_whitespace()
                                || matches!(character, '<' | '>' | '"' | '`' | '|')
                        })
                        .next()
                        .unwrap_or_default();
                    if address.starts_with("rift://symbol/")
                        || address.starts_with("rift://source?")
                    {
                        addresses.insert(address.to_owned());
                    }
                }
            }
            _ => {}
        }
    }
    // A declared refusal carries schema examples in its error text. Those describe
    // valid requests; address checks apply to the results of accepted requests.
    if let Ok(Expect::Error(expected)) = serde_json::from_value(example["_expect"].clone())
        && serde_json::from_value::<Option<ErrorCode>>(example["_error"].clone()).ok()
            == Some(Some(expected))
    {
        return BTreeSet::new();
    }
    let mut addresses = BTreeSet::new();
    collect(&example["text"], &mut addresses);
    collect(&example["json"], &mut addresses);
    // An explicitly empty symbols example illustrates a missing address. Its closest
    // matches, and every other address in that answer, still have to resolve.
    if example["_expect"] == json!("empty")
        && let Some(symbols) = example["json"]["symbols"].as_array()
    {
        for symbol in symbols {
            if symbol["sources"].as_array().is_some_and(Vec::is_empty)
                && let Some(address) = symbol["symbol"].as_str()
            {
                addresses.remove(address);
            }
        }
    }
    addresses
}

fn symbol_address_failure(address: &str, answer: &Value, text: &str) -> Option<String> {
    if answer.is_null() && !text.is_empty() {
        return Some(format!("symbols refused {address}\n{text}"));
    }
    let entry = answer["symbols"]
        .as_array()
        .and_then(|symbols| symbols.iter().find(|entry| entry["symbol"] == address));
    if entry.is_some_and(|entry| {
        entry["sources"].as_array().is_some_and(|sources| {
            sources.iter().any(|source| {
                source["source"]
                    .as_str()
                    .is_some_and(|source| SourceAddress::parse(source).is_ok())
            })
        })
    }) {
        return None;
    }
    if let Some(entry) = entry
        && let Ok(library) = serde_json::from_value::<rift_protocol::symbol_read::SymbolLibrary>(
            entry["library"].clone(),
        )
        && !library.name.is_empty()
        && library
            .version
            .as_ref()
            .is_some_and(|version| !version.is_empty() && version != ">=0")
        && text
            .lines()
            .any(|line| line == format!("{address} belongs to the standard library, {library}."))
        && text.contains(
            "Rift does not read that library here, so it cannot check whether the symbol exists.",
        )
    {
        return None;
    }
    Some(format!(
        "address does not resolve\n\t{address}: no source, and no dependency is named with its version"
    ))
}

async fn check_addresses(
    client: &RunningService<RoleClient, ()>,
    example: &mut Value,
    package_contexts: &[Value],
) -> TestResult {
    let mut failures = Vec::new();
    for address in answer_addresses(example) {
        if address.starts_with("rift://symbol/") {
            // An all-scope search can return both project and package addresses.
            // Read the project's context first, then the releases selected by the search.
            let contexts = std::iter::once(example["arguments"].get("context"))
                .chain(package_contexts.iter().map(Some));
            let mut refusal = None;
            let mut failure = None;
            for context in contexts {
                let mut arguments = json!({"symbol": address});
                if let Some(context) = context {
                    arguments["context"] = context.clone();
                }
                let response = call_when_available(client, "symbols", &arguments).await?;
                let text = response
                    .content
                    .first()
                    .and_then(rmcp::model::ContentBlock::as_text)
                    .map_or("", |content| content.text.as_str());
                let answer = response.structured_content.as_ref().unwrap_or(&Value::Null);
                failure = symbol_address_failure(&address, answer, text);
                if response.is_error == Some(true) && refusal.is_none() {
                    refusal.clone_from(&failure);
                }
                if failure.is_none() {
                    break;
                }
            }
            if let Some(failure) = failure {
                failures.push(refusal.unwrap_or(failure));
            }
        } else {
            match client
                .read_resource(ReadResourceRequestParams::new(address.clone()))
                .await
            {
                Ok(response)
                    if response.contents.iter().any(|content| match content {
                        rmcp::model::ResourceContents::TextResourceContents { text, .. } => {
                            !text.is_empty()
                        }
                        rmcp::model::ResourceContents::BlobResourceContents { blob, .. } => {
                            !blob.is_empty()
                        }
                        _ => false,
                    }) => {}
                response => failures.push(format!(
                    "address does not resolve\n\t{address}: {response:?}"
                )),
            }
        }
    }
    example["_address_failures"] = json!(failures);
    Ok(())
}

async fn capture_query(
    client: &RunningService<RoleClient, ()>,
    arguments: Value,
) -> TestResult<Value> {
    // Capture the final refusal too when population cannot settle.
    let _ = query_after_population(client, &serde_json::from_value(arguments.clone())?).await;
    let example = capture_tool(client, "search", arguments).await?;
    Ok(example)
}

async fn capture_resource(client: &RunningService<RoleClient, ()>, uri: &str) -> TestResult<Value> {
    let response = client
        .read_resource(ReadResourceRequestParams::new(uri.to_owned()))
        .await?;
    let text = resource_text(&response, uri)?;
    let answer = resource_json(&response, uri)?;
    check_capture(text, &answer);
    Ok(json!({
        "arguments": { "uri": uri },
        "text": text,
        "json": answer,
    }))
}

/// A separate workspace keeps the loopback endpoint out of the illustrated project.
async fn capture_routed_examples(examples: &mut Map<String, Value>) -> TestResult<()> {
    let global = GlobalFixture::start_with(FixtureOptions {
        ..FixtureOptions::default()
    })
    .await?;
    // The loopback port changes on each capture. Keep configuration bytes out of the tree revision.
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\n\
         [languages.rust]\nstdlib = false\n\n[source]\nexclude = [\"rift.toml\"]\n",
        global.endpoint
    );
    let (_directory, client, server) = served_workspace(
        &[
            (
                "Cargo.toml",
                "[package]\nname = 'docs-example'\nversion = '0.1.0'\n[lib]\npath = 'lib.rs'\n[dependencies]\ndemo = '1.0.0'\n",
            ),
            (
                "lib.rs",
                "pub fn beacon() {}\n\n\
                 #[cfg(unix)]\npub fn data_dir() -> &'static str { \"/var/lib/demo\" }\n\n\
                 #[cfg(windows)]\npub fn data_dir() -> &'static str { \"C:/ProgramData/demo\" }\n",
            ),
        ],
        Some(configuration),
    )
    .await?;
    let local = captured_seed(&client, "beacon", "lib.rs").await?;
    let (manager, package, version) = global_api::COLLECTED;
    let package_contexts = [json!(format!("package=pkg:{manager}/{package}@{version}"))];
    for &(name, query) in PACKAGE_QUERIES {
        let mut example = capture_query(&client, json!({ "query": query })).await?;
        check_addresses(&client, &mut example, &package_contexts).await?;
        examples.insert(name.to_owned(), example);
    }
    capture_missing_examples(&client, &local, examples).await?;
    capture_paged_examples(&client, examples).await?;
    for example in examples
        .values_mut()
        .filter(|example| example.get("_address_failures").is_none())
    {
        check_addresses(&client, example, &[]).await?;
    }
    client.cancel().await?;
    server.await?;
    Ok(())
}

async fn capture_paged_examples(
    client: &RunningService<RoleClient, ()>,
    examples: &mut Map<String, Value>,
) -> TestResult<()> {
    let id = captured_seed(client, "data_dir", "lib.rs").await?;
    let request = symbol_request(&id)?;
    let address = request["symbol"].as_str().ok_or("public symbol address")?;
    let all = capture_tool(client, "symbols", request.clone()).await?;
    let first = capture_tool(
        client,
        "symbols",
        json!({"symbol": address, "page": 1, "max_results": 1}),
    )
    .await?;
    let next = capture_tool(
        client,
        "symbols",
        json!({"symbol": address, "page": 2, "max_results": 1}),
    )
    .await?;
    for (name, example) in [
        ("multi-declaration-full", all),
        ("multi-declaration-first", first),
        ("multi-declaration-next", next),
    ] {
        examples.insert(name.to_owned(), example);
    }
    Ok(())
}

async fn capture_missing_examples(
    client: &RunningService<RoleClient, ()>,
    anchor: &str,
    examples: &mut Map<String, Value>,
) -> TestResult<()> {
    let identity = SymbolAddress::parse(anchor)?;
    let missing_id = identity
        .with_path(&identity.path().with_declarations(vec!["beacn".to_owned()]))?
        .as_str()
        .to_owned();
    let (_, missing) = Example::symbols("missing-symbol", symbol_request(&missing_id)?)
        .expect(Expect::Empty)
        .capture(client)
        .await?;
    examples.insert("missing-symbol".to_owned(), missing);
    Ok(())
}

async fn capture_local_search_examples(
    client: &RunningService<RoleClient, ()>,
    queries: &mut Map<String, Value>,
) -> TestResult<()> {
    for &(name, query) in QUERIES {
        queries.insert(
            name.to_owned(),
            capture_query(client, json!({ "query": query })).await?,
        );
    }
    let providers = capture_query(
        client,
        json!({
            "query": "SELECT ?edge { ?symbol a :Symbol; :name 'load_config'; :calls ?target . ?edge a :Edge; :from ?symbol; :to ?target; :kinds :calls } ORDER BY ?target",
            "include": ["providers"],
        }),
    )
    .await?;
    queries.insert("edge-provider-set".to_owned(), providers);
    Ok(())
}

async fn capture_local_symbol_examples(
    client: &RunningService<RoleClient, ()>,
    queries: &mut Map<String, Value>,
) -> TestResult<()> {
    let symbol = captured_seed(client, "load_config", "src/config.rs").await?;
    settled_edges::settled_edges(client, &local_edges_request(&symbol)?).await?;
    for example in [
        Example::symbols("local-symbol", symbol_request(&symbol)?),
        Example::new("local-edges", "edges", local_edges_request(&symbol)?),
        Example::symbols(
            "local-symbol-selection",
            json!({"symbol": symbol_request(&symbol)?["symbol"], "include": ["edges"]}),
        ),
        Example::symbols("malformed-symbol", json!({"symbol": "load_config"}))
            .expect(Expect::Error(ErrorCode::InvalidRequest)),
        Example::new(
            "change",
            "change",
            json!({"from": "revision=baseline", "to": "revision=HEAD"}),
        ),
    ] {
        let (name, example) = example.capture(client).await?;
        queries.insert(name.to_owned(), example);
    }
    let local = &queries["local-symbol"]["json"]["symbols"][0];
    let Some(uri) = local["sources"][0]["source"].as_str().map(str::to_owned) else {
        let map = capture_resource(client, MAP_URI).await?;
        check_examples(&mut json!({"map": map, "queries": queries}))?;
        return Err("source URI".into());
    };
    let response = client
        .read_resource(ReadResourceRequestParams::new(uri.clone()))
        .await?;
    let [rmcp::model::ResourceContents::TextResourceContents { text, .. }] =
        response.contents.as_slice()
    else {
        return Err("source resource text".into());
    };
    queries.insert(
        "source-bytes".to_owned(),
        json!({"arguments":{"uri":uri},"text":text,"json":response}),
    );
    let syntax = capture_query(client, json!({"query": format!("SELECT ?index ?kind ?source {{ ?element a :SyntaxElement; :of <{symbol}>; :index ?index; :kind ?kind; :source ?source }} ORDER BY ?index")})).await?;
    queries.insert("source-syntax".to_owned(), syntax);
    capture_flows_example(client, &symbol, queries).await?;
    capture_standard_library_flow(client, &symbol, queries).await
}

const READ_TO_STRING: &str = "rift://symbol/rust/std/fs#read_to_string";

/// Captures the flow from `load_default_config` into the standard library.
async fn capture_standard_library_flow(
    client: &RunningService<RoleClient, ()>,
    symbol: &str,
    queries: &mut Map<String, Value>,
) -> TestResult<()> {
    let config = symbol
        .strip_suffix("#load_config")
        .ok_or("load_config identity")?;
    let target = symbol_request(READ_TO_STRING)?["symbol"].clone();
    let from = symbol_request(&format!("{config}#load_default_config"))?["symbol"].clone();
    let flow = capture_tool(client, "flows", json!({"from": from, "to": target})).await?;
    let flows = flow["json"]["flows"].as_array().ok_or("stdlib flows")?;
    assert_eq!(flows.len(), 1, "{flow}");
    let steps = flows[0]["steps"].as_array().ok_or("stdlib flow steps")?;
    assert_eq!(steps.len(), 3, "{flow}");
    assert_eq!(steps[2]["symbol"], target, "{flow}");
    assert_eq!(steps[2]["release"], "stdlib/rust@1.98.1", "{flow}");
    queries.insert("stdlib-flow".to_owned(), flow);
    let request = json!({
        "symbol": target,
        "include": ["documentation", "edges", "preview"],
    });
    let read = capture_tool(client, "symbols", request).await?;
    let sources = read["json"]["symbols"][0]["sources"]
        .as_array()
        .ok_or("stdlib symbol sources")?;
    assert_eq!(sources.len(), 1, "{read}");
    let text = read["text"].as_str().ok_or("stdlib symbol text")?;
    assert!(
        text.contains("path=std/src/fs.rs") && text.contains("revision=1.98.1"),
        "{read}"
    );
    assert!(text.contains("Reads the entire contents"), "{read}");
    assert!(
        text.contains("preview:") && text.contains("pub fn read_to_string"),
        "{read}"
    );
    assert!(
        text.contains("rift://symbol/rust/example_project/config#load_config"),
        "{read}"
    );
    queries.insert("stdlib-symbol".to_owned(), read);
    Ok(())
}

/// Captures the edges of `load_config` on a project whose global index is off: the standard
/// library rows keep their address and carry no source, and the answer warns once.
async fn capture_global_off_example(
    symbol: &str,
    queries: &mut Map<String, Value>,
) -> TestResult<()> {
    let files: Vec<_> = FIXTURE
        .iter()
        .map(|&(path, _, source)| (path, source))
        .collect();
    let (directory, client, server) = served_prepared_workspace(&files, None, |workspace| {
        fs::write(
            workspace.join("rift.toml"),
            format!(
                "{FIXTURE_CONFIGURATION}\n[global]\nenabled = false\n\n\
                 [source]\nexclude = [\"rift.toml\"]\n"
            ),
        )
        .expect("write the global-off configuration");
        init(workspace);
        commit_all_at(
            workspace,
            "Add workspace configuration reader",
            "2024-01-02T00:00:00Z",
        );
    })
    .await?;
    let example = capture_tool(&client, "edges", local_edges_request(symbol)?).await?;
    let text = example["text"].as_str().ok_or("global-off edges text")?;
    assert!(
        text.contains("global_access_disabled: 3 standard library targets have no source"),
        "{example}"
    );
    let out = example["json"]["symbols"][0]["edges"]["out"]["items"]
        .as_array()
        .ok_or("global-off out edges")?;
    for target in [
        READ_TO_STRING,
        "rift://symbol/rust/core/result#Result",
        "rift://symbol/rust/std/path#Path",
    ] {
        let row = out
            .iter()
            .find(|item| item["symbol"] == target)
            .ok_or("global-off standard library row")?;
        assert!(
            row.get("path").is_none() && row.get("release").is_none(),
            "{example}"
        );
    }
    let mut example = example;
    check_addresses(&client, &mut example, &[]).await?;
    queries.insert("global-off-edges".to_owned(), example);
    client.cancel().await?;
    server.await?;
    drop(directory);
    Ok(())
}

/// Captures the flow from `load_default_config` through `load_config` to `parse_config`.
async fn capture_flows_example(
    client: &RunningService<RoleClient, ()>,
    symbol: &str,
    queries: &mut Map<String, Value>,
) -> TestResult<()> {
    let config = symbol
        .strip_suffix("#load_config")
        .ok_or("load_config identity")?;
    let address = |name: &str| -> TestResult<Value> {
        Ok(crate::workspace_client::symbol_request(&format!("{config}#{name}"))?["symbol"].clone())
    };
    let (from, to) = (address("load_default_config")?, address("parse_config")?);
    let example = capture_tool(client, "flows", json!({"from": from, "to": to})).await?;
    queries.insert("flows".to_owned(), example);
    Ok(())
}

fn check_other_examples(queries: &Map<String, Value>) -> TestResult {
    let missing = &queries["missing-symbol"];
    assert_eq!(
        missing["json"]["symbols"][0]["sources"],
        json!([]),
        "{missing}"
    );
    assert!(
        missing["json"]["symbols"][0]["closest"].is_array(),
        "{missing}"
    );
    let all = &queries["multi-declaration-full"];
    let next = &queries["multi-declaration-next"];
    let address = next["arguments"]["symbol"]
        .as_str()
        .ok_or("paged symbol address")?;
    assert_eq!(
        all["json"]["symbols"][0]["sources"]
            .as_array()
            .map(Vec::len),
        Some(2),
        "{all}"
    );
    assert_eq!(next["json"]["symbols"][0]["page"], 2, "{next}");
    let mut lines = next["text"].as_str().ok_or("paged symbol text")?.lines();
    assert_eq!(lines.next(), Some(address), "{next}");
    assert_eq!(
        lines.next(),
        Some("context: worktree=. (main worktree)"),
        "{next}"
    );
    assert_eq!(lines.next(), Some(""), "{next}");
    assert_eq!(
        lines.next().map(str::trim),
        Some("sources (2/2):"),
        "{next}"
    );
    let providers = &queries["edge-provider-set"];
    assert!(
        workspace_client::query::rows(&providers["json"])?
            .iter()
            .any(|row| row["edge"]["providers"] == json!(["static"])),
        "{providers}"
    );
    assert!(
        providers["text"]
            .as_str()
            .is_some_and(|text| text.lines().skip(4).any(|row| row.starts_with("| _:"))),
        "{providers}"
    );
    let collected = workspace_client::symbol_request(&global_api::collected_identity(
        SymbolFixture::Valid,
        "beacon",
    ))?;
    let collected = collected["symbol"]
        .as_str()
        .ok_or("collected symbol address")?;
    let local = "rift://symbol/rust/docs_example#beacon";
    for &(name, _) in PACKAGE_QUERIES {
        let example = &queries[name];
        let rows = workspace_client::query::rows(&example["json"])?;
        assert!(
            rows.iter().any(|row| {
                workspace_client::query::iri(row, "id").ok() == Some(collected)
                    && workspace_client::query::literal(row, "registry").ok() == Some("crates.io")
            }),
            "{name} must return the collected package symbol: {example}"
        );
        if name == "pinned-package" {
            assert!(
                rows.iter()
                    .any(|row| workspace_client::query::iri(row, "id").ok() == Some(local)),
                "the all-scope example must include the local symbol: {example}"
            );
        }
    }
    let example = &queries["flows"];
    let from = example["arguments"]["from"].clone();
    let to = example["arguments"]["to"].clone();
    let through = queries["local-symbol"]["arguments"]["symbol"].clone();
    assert_eq!(
        example["json"]["flows"],
        json!([{"steps": [
            {"symbol": from, "path": "src/config.rs", "line": 17},
            {"symbol": through, "kind": "calls", "path": "src/config.rs", "line": 11},
            {"symbol": to, "kind": "calls", "path": "src/config.rs", "line": 21}
        ]}]),
        "{example}"
    );
    Ok(())
}

fn check_local_symbol_examples(symbol: &str, queries: &Map<String, Value>) -> TestResult<()> {
    let local = &queries["local-symbol"];
    let local_text = local["text"].as_str().ok_or("local symbol text")?;
    let local_json = &local["json"]["symbols"][0];
    let address = symbol_request(symbol)?["symbol"]
        .as_str()
        .ok_or("public address")?
        .to_owned();
    assert_eq!(local_text.lines().next(), Some(address.as_str()), "{local}");
    assert!(
        local_text.contains("sources (1/1):\n")
            && local_text.contains("rift://source?")
            && local_text.contains("Loads the workspace configuration")
            && local_text.contains("  edges:\n")
            && local_text.contains("  preview:\n"),
        "{local}"
    );
    let source = &local_json["sources"][0];
    assert_eq!(source["kind"], "function", "{local}");
    assert_eq!(source["visibility"], "pub", "{local}");
    assert_eq!(
        source["source"], queries["source-bytes"]["arguments"]["uri"],
        "{local}"
    );
    assert_eq!(
        source["documentation"], "Loads the workspace configuration from `rift.toml`.",
        "{local}"
    );
    assert_eq!(source["edges"]["in"]["total"], 2, "{local}");
    assert_eq!(source["edges"]["out"]["total"], 6, "{local}");
    assert_eq!(
        source["edges"]["out"]["items"].as_array().map(Vec::len),
        Some(5),
        "{local}"
    );
    assert!(
        source["preview"]
            .as_str()
            .is_some_and(|preview| preview.starts_with("pub fn load_config")),
        "{local}"
    );
    assert_eq!(source["lines"], 4, "{local}");
    check_local_edges(&address, &queries["local-edges"])?;
    let projected = &queries["local-symbol-selection"];
    let projected_json = &projected["json"]["symbols"][0];
    let projected_source = &projected_json["sources"][0];
    assert!(
        projected_source.get("documentation").is_none(),
        "{projected}"
    );
    assert!(projected_source.get("preview").is_none(), "{projected}");
    assert!(projected_source["edges"].is_object(), "{projected}");
    assert_eq!(projected_source["source"], source["source"], "{projected}");
    let source_example = &queries["source-bytes"];
    let text = source_example["text"].as_str().ok_or("source text")?;
    assert!(text.contains("pub fn load_config"), "{source_example}");
    assert_eq!(
        source_example["json"]["contents"].as_array().map(Vec::len),
        Some(1)
    );
    assert_eq!(
        source_example["json"]["contents"][0]["uri"],
        source["source"]
    );
    assert!(!text.contains("code:"));
    assert!(!text.contains("visibility_modifier"), "{source_example}");
    let syntax = queries["source-syntax"]["json"]["answer"]["bindings"]
        .as_array()
        .ok_or("source syntax rows")?;
    assert!(!syntax.is_empty());
    assert_eq!(syntax[0]["index"]["value"], "0");
    assert_eq!(syntax[0]["source"]["value"], text);
    let change = &queries["change"]["json"]["changes"];
    assert_eq!(change.as_array().map(Vec::len), Some(1), "{change}");
    assert_eq!(change[0]["kind"], "modified", "{change}");
    assert_eq!(change[0]["symbol"], address, "{change}");
    let invalid = &queries["malformed-symbol"];
    let invalid_text = invalid["text"].as_str().ok_or("invalid request text")?;
    assert_eq!(
        invalid_text.lines().next(),
        Some("error - invalid request"),
        "{invalid}"
    );
    assert!(!invalid_text.contains("retry "), "{invalid}");
    assert!(
        invalid_text.lines().all(|line| !line.starts_with('\t')),
        "{invalid}"
    );
    Ok(())
}

/// The edges request of the docs example: both directions of `symbol`, with their providers.
fn local_edges_request(symbol: &str) -> TestResult<Value> {
    Ok(json!({"symbol": symbol_request(symbol)?["symbol"], "include": ["providers"]}))
}

/// Checks the edges of `load_config`: two incoming edges and six outgoing edges, each named by
/// its other symbol, found by the static analysis and written on a line, listed in the text.
fn check_local_edges(address: &str, example: &Value) -> TestResult<()> {
    let listing = example["text"].as_str().ok_or("local edges text")?;
    assert_eq!(listing.lines().next(), Some(address), "{example}");
    let edges = &example["json"]["symbols"][0]["edges"];
    let incoming = [
        (
            "calls",
            "rift://symbol/rust/example_project/config#load_default_config",
        ),
        ("contains", "rift://symbol/rust/example_project/config"),
    ];
    let outgoing = [
        (
            "calls",
            "rift://symbol/rust/example_project/config#parse_config",
        ),
        ("calls", "rift://symbol/rust/std/fs#read_to_string"),
        (
            "has_type",
            "rift://symbol/rust/example_project/config#Config",
        ),
        (
            "has_type",
            "rift://symbol/rust/example_project/error#ConfigError",
        ),
        ("has_type", "rift://symbol/rust/core/result#Result"),
        ("has_type", "rift://symbol/rust/std/path#Path"),
    ];
    for (target, path, line) in [
        (
            "rift://symbol/rust/std/fs#read_to_string",
            "std/src/fs.rs",
            382,
        ),
        (
            "rift://symbol/rust/core/result#Result",
            "core/src/result.rs",
            557,
        ),
        ("rift://symbol/rust/std/path#Path", "std/src/path.rs", 2356),
    ] {
        let row = edges["out"]["items"]
            .as_array()
            .and_then(|items| items.iter().find(|item| item["symbol"] == target))
            .ok_or("standard library row")?;
        assert_eq!(
            (
                row["path"].as_str(),
                row["line"].as_u64(),
                row["release"].as_str()
            ),
            (Some(path), Some(line), Some("stdlib/rust@1.98.1")),
            "{example}"
        );
    }
    for (direction, expected) in [("in", &incoming[..]), ("out", &outgoing[..])] {
        let items = edges[direction]["items"].as_array().ok_or("edge items")?;
        assert_eq!(edges[direction]["total"], expected.len(), "{example}");
        assert_eq!(items.len(), expected.len(), "{example}");
        let order = items
            .iter()
            .map(|item| (item["kind"].as_str(), item["symbol"].as_str()))
            .collect::<Vec<_>>();
        let wanted = expected
            .iter()
            .map(|(kind, other)| (Some(*kind), Some(*other)))
            .collect::<Vec<_>>();
        assert_eq!(order, wanted, "{direction} order: {example}");
        for (kind, other) in expected {
            assert!(
                items.iter().any(|item| item["kind"] == *kind
                    && item["symbol"] == *other
                    && item["providers"] == json!(["static"])
                    && item["at"].as_array().is_some_and(|at| !at.is_empty()
                        && at
                            .iter()
                            .all(|at| at["source"].is_string() && at["line"].is_u64()))),
                "{direction} {kind} {other}: {example}"
            );
            assert!(
                listing
                    .lines()
                    .any(|line| line.trim_start().starts_with(kind)
                        && line.contains(&format!("| {other}"))
                        && line.contains("| at src/config.rs:")
                        && line.ends_with("| found by static")),
                "{direction} {kind} {other}: {listing}"
            );
        }
    }
    let ranges = [("in", 0, "#478-513"), ("out", 0, "#334-359")];
    for (direction, index, range) in ranges {
        let source = edges[direction]["items"][index]["at"][0]["source"]
            .as_str()
            .ok_or("occurrence source")?;
        assert!(source.ends_with(range), "{direction}: {example}");
    }
    Ok(())
}

/// The rows of the search examples the pages print, in their order: the example, the columns
/// compared, and the values of each row in those columns.
const SEARCH_ROWS: &[(&str, &[&str], &[&str])] = &[
    (
        "select-symbols",
        &["symbol", "name"],
        &[
            "rift://symbol/rust/example_project/config#Config | Config",
            "rift://symbol/rust/example_project/error#ConfigError | ConfigError",
            "rift://symbol/markdown/README.md#Example%20project | Example project",
            "rift://symbol/toml/rust-toolchain.toml#toolchain%20%3E%20channel | channel",
            "rift://symbol/toml/rust-toolchain.toml#toolchain%20%3E%20components | components",
        ],
    ),
    (
        "symbol-name",
        &["symbol", "kind"],
        &["rift://symbol/rust/example_project/config#load_config | function"],
    ),
    (
        "full-text",
        &["symbol", "name"],
        &[
            "rift://symbol/rust/example_project/config#load_config | load_config",
            "rift://symbol/rust/example_project/config#load_default_config | load_default_config",
            "rift://symbol/rust/example_project#main | main",
        ],
    ),
    (
        "regex",
        &["path", "start", "end", "source"],
        &["src/main.rs | 158 | 172 |     let runtime = tokio::runtime::Runtime::new()?;"],
    ),
    (
        "physical-usages",
        &["unit", "start", "end"],
        &["rift://source?namespace=local&path=src/config.rs | 478 | 513"],
    ),
    (
        "references",
        &["caller"],
        &["rift://symbol/rust/example_project/config#load_default_config"],
    ),
    (
        "calls",
        &["callee"],
        &[
            "rift://symbol/rust/core/result#Result/Err",
            "rift://symbol/rust/core/result#Result/Ok",
            "rift://symbol/rust/example_project/config#Config",
        ],
    ),
    (
        "transitive-references",
        &["caller"],
        &[
            "rift://symbol/rust/example_project#main",
            "rift://symbol/rust/example_project/config#load_config",
            "rift://symbol/rust/example_project/config#load_default_config",
        ],
    ),
    (
        "changes",
        &["symbol", "kind"],
        &["rift://symbol/rust/example_project/config#load_config | modified"],
    ),
    (
        "package-scope",
        &["id", "registry", "name"],
        &[
            "rift://symbol/rust/demo#beacon | crates.io | beacon",
            "rift://symbol/rust/demo#helper_beacon | crates.io | helper_beacon",
        ],
    ),
    (
        "pinned-package",
        &["id", "registry", "name"],
        &[
            "rift://symbol/rust/docs_example#beacon |  | beacon",
            "rift://symbol/rust/demo#beacon | crates.io | beacon",
            "rift://symbol/rust/demo#helper_beacon | crates.io | helper_beacon",
        ],
    ),
];

/// Checks the rows of the search examples in both answer forms.
fn check_search_rows(queries: &Map<String, Value>) -> TestResult {
    for &(name, columns, expected) in SEARCH_ROWS {
        let example = &queries[name];
        let rows: Vec<_> = workspace_client::query::rows(&example["json"])?
            .iter()
            .map(|row| {
                let cells = columns
                    .iter()
                    .map(|&column| row[column]["value"].as_str().unwrap_or_default());
                cells.collect::<Vec<_>>().join(" | ")
            })
            .collect();
        assert_eq!(rows, expected, "{name}: {example}");
        // The table follows the row count, the context, an empty line, the header and a divider.
        let text = example["text"].as_str().ok_or("search text")?;
        let lines: Vec<_> = text.lines().skip(5).collect();
        assert_eq!(lines.len(), expected.len(), "{name}: {text}");
        for (line, row) in lines.iter().zip(expected) {
            let first = row.split(" | ").next().unwrap_or_default();
            assert!(line.contains(first), "{name}: {text}");
        }
    }
    Ok(())
}

/// Checks what the map says about the example project.
fn check_map_example(map: &Value) -> TestResult {
    let answer = &map["json"];
    let languages: Vec<_> = answer["languages"]
        .as_array()
        .ok_or("map languages")?
        .iter()
        .filter(|language| language["files"] != 0)
        .map(|language| json!([language["language"], language["files"], language["symbols"]]))
        .collect();
    assert_eq!(
        languages,
        [
            json!(["markdown", 1, 1]),
            json!(["rust", 4, 11]),
            json!(["toml", 2, 11])
        ],
        "{map}"
    );
    let hubs = answer["hubs"].as_array().ok_or("map hubs")?;
    // The crate root is a module alongside the config and error modules.
    assert!(
        hubs.iter().any(|hub| {
            hub["symbol"] == "rift://symbol/rust/example_project" && hub["kind"] == "module"
        }),
        "{map}"
    );
    let referenced: Vec<_> = hubs
        .iter()
        .take(3)
        .map(|hub| json!([hub["symbol"], hub["references"]]))
        .collect();
    assert_eq!(
        referenced,
        [
            json!(["rift://symbol/rust/example_project/error#ConfigError", 6]),
            json!(["rift://symbol/rust/example_project/config#Config", 5]),
            json!(["rift://symbol/rust/example_project/error", 4])
        ],
        "{map}"
    );
    let text = map["text"].as_str().ok_or("map text")?;
    for section in [
        "\trust: 4 files | 11 symbols\n",
        "directories:\n\tsrc | 4 files\n",
        "entry points:\n\trift://symbol/rust/example_project#main\n",
        "documentation:\n\tREADME.md\n",
        "\ttokio (cargo) | Version requirement: ^1.53.1 | Cargo.toml\n",
        "\trust (stdlib) | Version: 1.98.1 | rust-toolchain.toml\n",
        "rustup component add --toolchain 1.98.1 rust-analyzer\n",
        "rift config set languages.rust.lsp.package_manager cargo\n",
    ] {
        assert!(text.contains(section), "{section}: {text}");
    }
    Ok(())
}

/// Checks the answers whose content no other check names, so a changed answer fails the
/// capture.
fn check_fixed_answers(capture: &Value) -> TestResult {
    check_map_example(&capture["map"])?;
    let queries = capture["queries"]
        .as_object()
        .ok_or("docs example queries")?;
    check_search_rows(queries)?;
    let messages = workspace_client::query::rows(&queries["commits"]["json"])?
        .iter()
        .map(|row| workspace_client::query::literal(row, "message"))
        .collect::<TestResult<Vec<_>>>()?;
    assert_eq!(
        messages,
        [
            "Add workspace configuration reader\n",
            "Document configuration loading\n"
        ]
    );
    // The library root is also a candidate. Its shorter address wins
    // the tie with data_dir after the close match for beacon.
    assert_eq!(
        queries["missing-symbol"]["json"]["symbols"][0]["closest"],
        json!([
            "rift://symbol/rust/docs_example#beacon",
            "rift://symbol/rust/docs_example"
        ])
    );
    let [all, first, next] = ["full", "first", "next"].map(|page| {
        let answer = &queries[&format!("multi-declaration-{page}")]["json"];
        answer["symbols"][0]["sources"].clone()
    });
    assert_eq!(all, json!([first[0], next[0]]));
    assert_eq!(
        all[0]["source"],
        "rift://source?namespace=local&path=lib.rs#33-86"
    );
    assert_eq!(
        all[1]["source"],
        "rift://source?namespace=local&path=lib.rs#104-163"
    );
    assert_eq!(queries["source-syntax"]["json"]["total"], 31);
    Ok(())
}

/// Writes map worktree folders as the example project in both resource contents.
fn normalize_map_worktrees(map: &mut Value) -> TestResult<()> {
    let mut text = map["text"].as_str().ok_or("map text")?.to_owned();
    for worktree in map["json"]["worktrees"]
        .as_array_mut()
        .ok_or("map worktrees")?
    {
        let folder = worktree["folder"].as_str().ok_or("map worktree folder")?;
        text = text.replace(&format!(" | {folder} | "), " | /work/example-project | ");
        worktree["folder"] = json!("/work/example-project");
    }
    map["text"] = json!(text);
    Ok(())
}

/// Writes the folder of every answer context as the example project, since each capture
/// serves a temporary folder.
fn normalize_context_worktrees(value: &mut Value) {
    match value {
        Value::Object(object) => {
            let answer_context = object
                .get("value")
                .and_then(Value::as_str)
                .is_some_and(|context| context.starts_with("worktree="))
                && object.get("worktree").is_some_and(Value::is_string);
            if answer_context {
                object.insert("worktree".to_owned(), json!("/work/example-project"));
            }
            object.values_mut().for_each(normalize_context_worktrees);
        }
        Value::Array(values) => values.iter_mut().for_each(normalize_context_worktrees),
        _ => {}
    }
}

/// The protocol's `is_tree_revision` grammar is exactly `<origin>.<serial>`:
/// a 16-character hex store identity and a decimal publication counter, with no
/// content digest. Normalize these transient fields while keeping stores distinct,
/// equal revisions equal, and serial order within each store intact. Commits,
/// releases, and all fixture content remain exact.
fn normalize_tree_revisions(value: &mut Value) {
    let mut stores: Vec<(String, Vec<u64>)> = Vec::new();
    visit_revisions(value, &mut |revision| {
        if let Some((origin, serial)) = tree_revision_parts(revision) {
            if let Some((_, serials)) = stores.iter_mut().find(|(known, _)| known == origin) {
                serials.push(serial);
            } else {
                stores.push((origin.to_owned(), vec![serial]));
            }
        }
    });
    for (_, serials) in &mut stores {
        serials.sort_unstable();
        serials.dedup();
    }
    visit_revisions(value, &mut |revision| {
        if let Some((origin, serial)) = tree_revision_parts(revision) {
            let (store, (_, serials)) = stores
                .iter()
                .enumerate()
                .find(|(_, (known, _))| known == origin)
                .expect("collected store");
            let rank = serials.binary_search(&serial).expect("collected serial");
            *revision = format!("{:016x}.{rank}", store + 1);
        }
    });
}

fn tree_revision_parts(revision: &str) -> Option<(&str, u64)> {
    Revision::tree(revision).ok()?;
    let (origin, serial) = revision.split_once('.')?;
    Some((origin, serial.parse().ok()?))
}

fn visit_revisions(value: &mut Value, visit: &mut impl FnMut(&mut String)) {
    match value {
        Value::Object(fields) => {
            if let Some(Value::String(revision)) = fields.get_mut("revision") {
                visit(revision);
            }
            for value in fields.values_mut() {
                visit_revisions(value, visit);
            }
        }
        Value::Array(items) => {
            for value in items {
                visit_revisions(value, visit);
            }
        }
        _ => {}
    }
}

fn check_generated_capture(artifact: &Path, generated: &str) -> TestResult {
    let previous = fs::read_to_string(artifact).map_err(|error| {
        format!(
            "cannot read docs example capture {}: {error}. Run cargo xtask docs-examples generate",
            artifact.display()
        )
    })?;
    if previous != generated {
        return Err("docs example capture differs. Run cargo xtask docs-examples generate".into());
    }
    Ok(())
}

fn search_checker_example(answer: &Value) -> Value {
    json!({
        "tool": "search",
        "arguments": {"query": "SELECT ?symbol { ?symbol a :Symbol }"},
        "text": "rows",
        "json": {"answer": answer}
    })
}

#[test]
fn docs_checker_rejects_read_conditions_in_both_answer_forms() {
    for word in ["unresolved", "unavailable"] {
        for example in [
            json!({"text": format!("out 1/1:\n  calls | {word}: target")}),
            json!({"json": {"flows": [{"steps": [{"state": word}]}]}}),
            json!({"json": {"symbols": [{word: []}]}}),
        ] {
            assert!(
                check_answer_content(&example)
                    .iter()
                    .any(|issue| issue == &format!("answer contains {word}")),
                "{example}"
            );
        }
    }
    assert!(check_answer_content(&json!({"arguments": {"query": "unresolved unavailable"}, "text": "sources (1/1):", "json": {"sources": []}})).is_empty());
}

#[test]
fn docs_checker_rejects_internal_version_requirements() {
    for example in [
        json!({"text": "rust stdlib Version requirement: >=0"}),
        json!({"json": {"packages": [{"name": "rust", "version": ">=0"}]}}),
    ] {
        assert!(
            check_answer_content(&example)
                .iter()
                .any(|issue| issue == "answer contains >=0")
        );
    }
    assert!(
        check_answer_content(&json!({"text": "Version: 1.98.0", "json": {"version": "~1.98"}}))
            .is_empty()
    );
}

#[test]
fn docs_checker_requires_symbol_addresses_and_accepts_structural_nodes() {
    for example in [
        json!({"text": "| ?symbol | ?name |\n| --- | --- |\n| _:b50_... | main |"}),
        json!({"json": {"flows": [{"steps": [{"symbol": "_:b50_..."}]}]}}),
        json!({"json": {"answer": {"bindings": [{"arbitrary": {"type": "blank_node", "value": "b50_616263_6_73796d626f6c_"}}]}}}),
        json!({"json": {"answer": {"bindings": [{"arbitrary": {"type": "blank_node", "value": "b24_726966743a2f2f73796d626f6c2f727573742f64656d6f2366_9_6372617465732e696f_"}}]}}}),
    ] {
        assert!(
            check_answer_content(&example)
                .iter()
                .any(|issue| issue == "symbol has no address"),
            "{example}"
        );
    }
    let structural = json!({
        "text": "| ?edge |\n| --- |\n| _:b4_65646765... |",
        "json": {"answer": {"bindings": [{"edge": {"type": "blank_node", "value": "b4_65646765_1_61_"}, "element": {"type": "blank_node", "value": "b1_61_1_30_"}}]}}
    });
    assert!(check_answer_content(&structural).is_empty());
}

#[test]
fn docs_checker_finds_page_uses_including_nested_pages() -> TestResult {
    let directory = tempfile::tempdir()?;
    fs::create_dir(directory.path().join("developer"))?;
    fs::write(
        directory.path().join("mcp.mdx"),
        "<ReadExample name=\"symbols\" />\n<WorkspaceMapExample />",
    )?;
    fs::write(
        directory.path().join("developer/errors.mdx"),
        "<ReadExample\n name = 'error'\n />",
    )?;
    fs::write(
        directory.path().join("ignored.tsx"),
        "<ReadExample name=\"component\" />",
    )?;
    let used = used_examples(directory.path())?;
    assert_eq!(
        used,
        BTreeSet::from(["symbols".to_owned(), "error".to_owned(), "map".to_owned()])
    );
    let comments = "{/* <ReadExample name=\"comment\" /> */}\n<!-- <WorkspaceMapExample /> -->\n```mdx\n<ReadExample name=\"fence\" />\n```\n<ReadExampleOther name=\"other\" />";
    assert!(page_examples(comments).is_empty());
    let mut capture = json!({"map": {"json": {"worktrees": [{}]}}, "queries": {"unused": search_checker_example(&json!({"result": "boolean", "value": true}))}});
    assert!(
        check_examples(&mut capture)
            .expect_err("unused example")
            .to_string()
            .contains("docs example unused failed: example is not used by a page")
    );
    Ok(())
}

#[test]
fn docs_checker_collects_every_answer_address() {
    let project = "rift://symbol/rust/example_project/config#load_config";
    let dependency = "rift://symbol/rust/core/result#Result/Ok";
    let source = "rift://source?namespace=local&path=src/config.rs#218-361";
    let mut example = json!({
        "arguments": {"symbol": "rift://symbol/rust/example_project#request_only"},
        "text": format!("{project}\n  {source} :\n| <{dependency}> |"),
        "json": {"flows": [{"steps": [{"symbol": project}]}]}
    });
    assert_eq!(
        answer_addresses(&example),
        BTreeSet::from([project.to_owned(), dependency.to_owned(), source.to_owned()])
    );
    example["_expect"] = json!("empty");
    example["json"] =
        json!({"symbols": [{"symbol": project, "sources": [], "closest": [dependency]}]});
    assert_eq!(
        answer_addresses(&example),
        BTreeSet::from([dependency.to_owned(), source.to_owned()])
    );
    example["_expect"] = json!("answer");
    assert!(answer_addresses(&example).contains(project));
    example["_expect"] = json!({"error": "invalid_request"});
    example["_error"] = json!("invalid_request");
    assert!(answer_addresses(&example).is_empty());
    example["_error"] = json!("resource_not_found");
    assert!(answer_addresses(&example).contains(project));
}

#[test]
fn docs_checker_reports_address_and_content_failures_together() {
    let address = "rift://symbol/rust/example_project#absent";
    let failure =
        symbol_address_failure(address, &json!({"symbols": []}), "").expect("missing source");
    let mut example = search_checker_example(&json!({"result": "boolean", "value": true}));
    example["text"] = json!("unresolved unavailable >=0\n| ?symbol |\n| _:b50_... |");
    example["_address_failures"] = json!([failure]);
    let mut capture =
        json!({"map": {"json": {"worktrees": [{}]}}, "queries": {"select-symbols": example}});
    let failure = check_examples(&mut capture)
        .expect_err("failed answer checks")
        .to_string();
    for reason in [
        "answer contains unresolved",
        "answer contains unavailable",
        "answer contains >=0",
        "symbol has no address",
        "address does not resolve",
        address,
    ] {
        assert!(failure.contains(reason), "{failure}");
    }
    assert!(
        failure.ends_with("1 of 2 examples failed. Run `just generate` to repeat this check."),
        "{failure}"
    );
}

#[test]
fn docs_checker_reports_the_symbols_refusal() {
    let address = "rift://symbol/rust/example_project#current";
    let refusal = "temporarily_unavailable\nThe read timed out.";
    let failure = symbol_address_failure(address, &Value::Null, refusal).expect("refused");
    assert!(
        failure.contains(address) && failure.contains(refusal),
        "{failure}"
    );
}

/// A server that refuses its first `refused` calls with `code` and answers every later one.
#[derive(Clone)]
struct RefusingServer {
    code: ErrorCode,
    retry: RetryDirective,
    refused: usize,
    calls: Arc<AtomicUsize>,
}

impl rmcp::ServerHandler for RefusingServer {
    fn call_tool(
        &self,
        _request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<CallToolResponse, rmcp::ErrorData>> {
        let answer = if self.calls.fetch_add(1, Ordering::SeqCst) < self.refused {
            json!({
                "content": [{"type": "text", "text": "error - refused\ncannot complete edges now"}],
                "isError": true,
                "_meta": {"rift/error": {
                    "code": self.code,
                    "retry": self.retry,
                }},
            })
        } else {
            json!({
                "content": [{"type": "text", "text": "edges:"}],
                "structuredContent": {"symbols": []},
            })
        };
        let answer: CallToolResult = serde_json::from_value(answer).expect("tool answer");
        std::future::ready(Ok(answer.into()))
    }
}

#[tokio::test(start_paused = true)]
async fn docs_capture_asks_again_only_after_a_temporary_refusal() -> TestResult {
    use ErrorCode::{InternalError, StorageFailure, TemporarilyUnavailable};
    use RetryDirective::{OperatorAction, SameRequest};
    for (code, retry, refused, asked, error) in [
        (TemporarilyUnavailable, SameRequest, 2, 3, None),
        (
            TemporarilyUnavailable,
            OperatorAction,
            1,
            1,
            Some(TemporarilyUnavailable),
        ),
        (
            TemporarilyUnavailable,
            SameRequest,
            usize::MAX,
            5,
            Some(TemporarilyUnavailable),
        ),
        (StorageFailure, SameRequest, 1, 1, Some(StorageFailure)),
        (InternalError, SameRequest, 1, 1, Some(InternalError)),
    ] {
        let calls = Arc::new(AtomicUsize::new(0));
        let handler = RefusingServer {
            code,
            retry,
            refused,
            calls: Arc::clone(&calls),
        };
        let (server_transport, client_transport) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(async move {
            let service = handler.serve(server_transport).await.expect("server");
            service.waiting().await.expect("server must stop cleanly");
        });
        let client = ().serve(client_transport).await?;
        let example = capture_tool(&client, "edges", json!({})).await?;
        assert_eq!(example["_error"], json!(error), "{code:?}: {example}");
        assert_eq!(calls.load(Ordering::SeqCst), asked, "{code:?}");
        client.cancel().await?;
        server.await?;
    }
    Ok(())
}

#[test]
fn docs_checker_requires_a_source_or_a_named_dependency_version() {
    let address = "rift://symbol/rust/core/result#Result/Ok";
    let mut answer = json!({"symbols": [{"symbol": address, "sources": []}]});
    assert!(symbol_address_failure(address, &answer, "").is_some());
    assert!(symbol_address_failure(address, &Value::Null, "error").is_some());
    answer["symbols"][0]["sources"] = json!([{}]);
    assert!(symbol_address_failure(address, &answer, "").is_some());
    answer["symbols"][0]["sources"] = json!([{"source": "invalid"}]);
    assert!(symbol_address_failure(address, &answer, "").is_some());
    answer["symbols"][0]["sources"] =
        json!([{"source": "rift://source?namespace=local&path=src/lib.rs#0-1"}]);
    assert!(symbol_address_failure(address, &answer, "").is_none());
    answer["symbols"][0]["sources"] = json!([]);
    answer["symbols"][0]["library"] = json!({"name": "rust", "version": "1.98.0"});
    let text = format!(
        "{address} belongs to the standard library, rust 1.98.0.\ncontext: worktree=. (main worktree)\n\nRift does not read that library here, so it cannot check whether the symbol exists.\n"
    );
    assert!(symbol_address_failure(address, &answer, &text).is_none());
    for text in [
        String::new(),
        text.replace("1.98.0", "1.97.0"),
        text.replace("Rift does not read", "Rift reads"),
    ] {
        assert!(symbol_address_failure(address, &answer, &text).is_some());
    }
    for library in [
        json!({"name": "rust"}),
        json!({"name": "rust", "version": ">=0"}),
        json!({"name": "", "version": "1.98.0"}),
    ] {
        answer["symbols"][0]["library"] = library;
        assert!(symbol_address_failure(address, &answer, &text).is_some());
    }
}

#[tokio::test]
async fn docs_checker_reads_package_query_addresses() -> TestResult {
    let mut examples = Map::new();
    Box::pin(capture_routed_examples(&mut examples)).await?;
    for &(name, _) in PACKAGE_QUERIES {
        assert_eq!(
            examples[name]["_address_failures"],
            json!([]),
            "{name}: {}",
            examples[name]
        );
    }
    Ok(())
}

#[tokio::test]
async fn docs_checker_reads_project_dependency_and_source_addresses() -> TestResult {
    let files: Vec<_> = FIXTURE
        .iter()
        .map(|&(path, _, source)| (path, source))
        .collect();
    let (_directory, client, server) = served_workspace(&files, None).await?;
    let address = captured_seed(&client, "load_config", "src/config.rs").await?;
    let mut example = capture_tool(&client, "symbols", symbol_request(&address)?).await?;
    check_addresses(&client, &mut example, &[]).await?;
    assert_eq!(example["_address_failures"], json!([]), "{example}");
    example = json!({"text": "rift://symbol/rust/core/result#Result/Ok"});
    check_addresses(&client, &mut example, &[]).await?;
    assert_eq!(example["_address_failures"], json!([]), "{example}");
    example = json!({"text": "rift://symbol/rust/example_project#absent\nrift://source?namespace=local&path=absent.rs#0-1"});
    check_addresses(&client, &mut example, &[]).await?;
    assert_eq!(
        example["_address_failures"].as_array().map(Vec::len),
        Some(2),
        "{example}"
    );
    client.cancel().await?;
    server.await?;
    Ok(())
}

#[test]
fn docs_checker_accepts_only_the_declared_error() -> TestResult {
    let schemas = ExampleSchemas::published()?;
    let example = search_checker_example(&json!({"result": "boolean", "value": false}));
    assert!(schemas.check(&example, Expect::Answer, None).is_empty());
    for code in [
        ErrorCode::InvalidRequest,
        ErrorCode::ResourceNotFound,
        ErrorCode::LimitExceeded,
    ] {
        assert!(
            schemas
                .check(&example, Expect::Error(code), Some(code))
                .is_empty()
        );
        assert!(
            schemas
                .check(&example, Expect::Answer, Some(code))
                .iter()
                .any(|issue| issue.starts_with("unexpected error"))
        );
        assert!(
            schemas
                .check(&example, Expect::Empty, Some(code))
                .iter()
                .any(|issue| issue.starts_with("unexpected error"))
        );
        assert!(
            schemas
                .check(&example, Expect::Error(code), None)
                .iter()
                .any(|issue| issue.starts_with("expected error"))
        );
    }
    let issues = schemas.check(
        &example,
        Expect::Error(ErrorCode::InvalidRequest),
        Some(ErrorCode::ResourceNotFound),
    );
    assert!(issues[0].contains("expected: invalid_request"));
    assert!(issues[0].contains("answer:   resource_not_found"));
    Ok(())
}

#[test]
fn docs_checker_rejects_declared_server_errors() -> TestResult {
    use strum::VariantArray;
    let schemas = ExampleSchemas::published()?;
    let example = search_checker_example(&json!({"result": "boolean", "value": true}));
    for &code in ErrorCode::VARIANTS {
        let issues = schemas.check(&example, Expect::Error(code), Some(code));
        if matches!(
            code,
            ErrorCode::InvalidRequest | ErrorCode::ResourceNotFound | ErrorCode::LimitExceeded
        ) {
            assert!(issues.is_empty(), "{code:?}: {issues:?}");
        } else {
            assert!(
                issues
                    .iter()
                    .any(|issue| issue.contains("cannot be declared as an expected error")),
                "{code:?}: {issues:?}"
            );
        }
    }
    Ok(())
}

#[test]
fn docs_checker_requires_entries_unless_declared_empty() -> TestResult {
    let schemas = ExampleSchemas::published()?;
    let example = search_checker_example(
        &json!({"result": "bindings", "variables": ["symbol"], "bindings": []}),
    );
    assert!(
        schemas
            .check(&example, Expect::Answer, None)
            .iter()
            .any(|issue| issue.starts_with("empty answer"))
    );
    assert!(schemas.check(&example, Expect::Empty, None).is_empty());
    let answered = search_checker_example(&json!({"result": "boolean", "value": true}));
    assert!(
        schemas
            .check(&answered, Expect::Empty, None)
            .iter()
            .any(|issue| issue.starts_with("unexpected answer"))
    );
    for answer in [
        json!({"answer": {"result": "bindings", "bindings": [{}]}}),
        json!({"answer": {"result": "graph", "triples": [{}]}}),
        json!({"answer": {"result": "boolean", "value": false}}),
        json!({"symbols": [{"sources": [{"source": "rift://source?namespace=local&path=src/lib.rs#0-1"}]}]}),
        json!({"symbols": [{"edges": {"in": {"items": [{}]}, "out": {"items": []}}}]}),
        json!({"symbols": [{"edges": {"in": {"items": []}, "out": {"items": [{}]}}}]}),
        json!({"flows": [{"steps": [{}]}]}),
        json!({"changes": [{}]}),
        json!({"contents": [{"text": "x"}]}),
        json!({"contents": [{"blob": "eA=="}]}),
        json!({"worktrees": [{}]}),
    ] {
        assert!(has_answer(&answer), "{answer}");
    }
    for answer in [
        json!({"symbols": [{"sources": [], "closest": ["rift://symbol/rust/docs_example#beacon"]}]}),
        json!({"symbols": [{"edges": {"in": {"total": 2, "items": []}, "out": {"total": 3, "items": []}}}]}),
        json!({"flows": []}),
        json!({"changes": []}),
        json!({"contents": [{"text": ""}]}),
        json!({"contents": [{"blob": ""}]}),
        json!({"worktrees": []}),
    ] {
        assert!(!has_answer(&answer), "{answer}");
    }
    Ok(())
}

#[test]
fn docs_checker_validates_published_input_and_output_schemas() -> TestResult {
    let schemas = ExampleSchemas::published()?;
    let mut example = search_checker_example(&json!({"result": "boolean", "value": true}));
    example["arguments"]["page"] = json!(0);
    assert!(
        schemas
            .check(&example, Expect::Answer, None)
            .iter()
            .any(|issue| issue.starts_with("input schema mismatch"))
    );
    example["arguments"] = json!({});
    assert!(
        schemas
            .check(&example, Expect::Empty, None)
            .iter()
            .any(|issue| issue.starts_with("input schema mismatch"))
    );
    // The malformed-symbol example documents an input the schema rejects.
    assert!(
        schemas
            .check(
                &example,
                Expect::Error(ErrorCode::InvalidRequest),
                Some(ErrorCode::InvalidRequest)
            )
            .is_empty()
    );
    assert!(
        schemas
            .check(
                &example,
                Expect::Error(ErrorCode::ResourceNotFound),
                Some(ErrorCode::ResourceNotFound)
            )
            .iter()
            .any(|issue| issue.starts_with("input schema mismatch"))
    );
    example["arguments"] = json!({"query": "ASK {}"});
    example["json"] = json!({"answer": {"result": "boolean", "value": "true"}});
    assert!(
        schemas
            .check(&example, Expect::Empty, None)
            .iter()
            .any(|issue| issue.starts_with("output schema mismatch"))
    );
    example["tool"] = json!("missing-tool");
    assert!(
        schemas
            .check(&example, Expect::Empty, None)
            .iter()
            .any(|issue| issue.contains("no published schema"))
    );
    Ok(())
}

#[test]
fn docs_checker_rejects_v0_0_126_edges_error() {
    for (expect, reason) in [
        (Expect::Answer, "unexpected error"),
        (
            Expect::Error(ErrorCode::TemporarilyUnavailable),
            "invalid expected error",
        ),
    ] {
        let mut capture = json!({
            "map": {"json": {"worktrees": [{}]}},
            "queries": {
                "edges": {
                    "tool": "edges",
                    "arguments": {"symbol": "rift://symbol/rust/example_project/config#load_config"},
                    "text": "error - temporarily unavailable\nworkspace index is unavailable during edges: detail no_results_found\n",
                    "json": {"isError": true},
                    "_error": "temporarily_unavailable",
                    "_expect": expect
                }
            }
        });
        let failure = check_examples(&mut capture)
            .expect_err("the v0.0.126 edges error must fail the docs check")
            .to_string();
        assert!(
            failure.starts_with(&format!("docs example edges failed: {reason}\n")),
            "{failure}"
        );
        assert!(
            failure.contains("temporarily_unavailable cannot be declared as an expected error"),
            "{failure}"
        );
        assert!(
            failure.ends_with("1 of 2 examples failed. Run `just generate` to repeat this check."),
            "{failure}"
        );
    }
}

#[test]
fn docs_checker_reports_the_request_answer_and_failed_example_count() {
    let arguments = json!({"symbol": "rift://symbol/rust/example_project/config#load_config"});
    let mut capture = json!({
        "map": {"json": {"worktrees": [{}]}},
        "queries": {
            "edges": {
                "tool": "edges", "arguments": arguments,
                "text": "error - temporarily unavailable\nworkspace index is unavailable during edges: detail no_results_found\n",
                "json": {"isError": true}, "_error": "temporarily_unavailable"
            },
            "empty": search_checker_example(&json!({"result": "bindings", "variables": [], "bindings": []}))
        }
    });
    let failure = check_examples(&mut capture)
        .expect_err("failed examples")
        .to_string();
    let expected = concat!(
        "docs example edges failed: unexpected error\n",
        "\trequest:  {\"symbol\":\"rift://symbol/rust/example_project/config#load_config\"}\n",
        "\tanswer:   temporarily_unavailable - workspace index is unavailable during edges: detail no_results_found\n",
        "\texpected: an answer\n",
        "\tFix the tool or the request. temporarily_unavailable cannot be declared as an expected error."
    );
    assert!(failure.starts_with(expected), "{failure}");
    assert!(
        failure.contains("docs example empty failed: empty answer"),
        "{failure}"
    );
    assert!(
        failure.ends_with("2 of 3 examples failed. Run `just generate` to repeat this check."),
        "{failure}"
    );
}

#[test]
fn tree_revision_normalization_preserves_content() {
    let capture = |first: &str, second: &str| {
        let mut value = json!({
            "map": {"revision": first},
            "queries": [
                {"revision": first, "source": "pub fn example() {}"},
                {"arguments": {"revision": second},
                 "json": {"revision": second}},
                {"revision": "HEAD"},
                {"revision": "pkg:cargo/demo@1.0.0"},
                {"revision": "invalid"},
                {"revision": {"type": "literal", "value": first}}
            ]
        });
        normalize_tree_revisions(&mut value);
        value
    };
    let first = capture("0123456789abcdef.100", "fedcba9876543210.200");
    let mut second = capture("1111111111111111.300", "2222222222222222.400");
    // A literal named revision is content, even if it looks like a tree token.
    assert_ne!(first["queries"][5], second["queries"][5]);
    second["queries"][5] = first["queries"][5].clone();
    assert_eq!(first, second);
    assert_eq!(first["map"]["revision"], "0000000000000001.0");
    assert_eq!(first["queries"][0]["revision"], "0000000000000001.0");
    assert_eq!(
        first["queries"][1]["arguments"]["revision"],
        "0000000000000002.0"
    );
    assert_eq!(
        first["queries"][1]["arguments"],
        first["queries"][1]["json"]
    );
    assert_eq!(first["queries"][2]["revision"], "HEAD");
    assert_eq!(first["queries"][3]["revision"], "pkg:cargo/demo@1.0.0");
    assert_eq!(first["queries"][4]["revision"], "invalid");
    second["queries"][0]["source"] = json!("pub fn changed() {}");
    assert_ne!(first, second);
}

#[test]
fn tree_revision_normalization_preserves_commit_and_release_revisions() {
    for revision in [
        "0123456789abcdef0123456789abcdef01234567",
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        "0123456789abcdef0123456789abcdef01234567",
        "cargo/demo@1.0.0",
        "pkg:cargo/demo@1.0.0",
    ] {
        assert!(Revision::tree(revision).is_err());
        let mut value = json!({"revision": revision});
        normalize_tree_revisions(&mut value);
        assert_eq!(value["revision"], revision);
    }
}

#[test]
fn capture_check_rejects_swapped_tree_publication_order() -> TestResult {
    let capture = |newer: u64, older: u64| {
        let mut value = json!([
            {"revision": format!("0123456789abcdef.{newer}")},
            {"revision": format!("0123456789abcdef.{older}")},
        ]);
        normalize_tree_revisions(&mut value);
        serde_json::to_string_pretty(&value).expect("serialize revisions")
    };
    let directory = tempfile::tempdir()?;
    let artifact = directory.path().join("examples.json");
    fs::write(&artifact, capture(200, 100))?;
    check_generated_capture(&artifact, &capture(400, 300))?;
    check_generated_capture(&artifact, &capture(10, 9))?;
    assert!(check_generated_capture(&artifact, &capture(300, 400)).is_err());
    Ok(())
}

#[test]
fn capture_check_requires_the_generated_file_and_exact_content() -> TestResult {
    let directory = tempfile::tempdir()?;
    let artifact = directory.path().join("examples.json");
    let error = check_generated_capture(&artifact, "captured content\n")
        .expect_err("a missing capture must fail check mode");
    assert!(
        error
            .to_string()
            .contains("Run cargo xtask docs-examples generate")
    );
    assert!(!artifact.exists());
    fs::write(&artifact, "captured content\n")?;
    check_generated_capture(&artifact, "captured content\n")?;
    assert!(check_generated_capture(&artifact, "changed content\n").is_err());
    Ok(())
}

#[tokio::test]
async fn docs_map_example_uses_the_example_project_folder() -> TestResult {
    let (_directory, client, server) =
        served_prepared_workspace(&[("lib.rs", "pub fn beacon() {}\n")], None, |workspace| {
            init(workspace);
            commit_all_at(workspace, "Add source", "2024-01-01T00:00:00Z");
        })
        .await?;
    let mut map = capture_resource(&client, MAP_URI).await?;
    normalize_map_worktrees(&mut map)?;
    let text = map["text"].as_str().ok_or("map text")?;
    assert!(text.contains("worktrees (1/1 indexed):\n"), "{text}");
    let head = map["json"]["worktrees"][0]["head"]
        .as_str()
        .ok_or("worktree HEAD")?;
    assert!(
        text.contains(&format!(
            "  context: worktree=. | /work/example-project | main | HEAD {} | indexed\n",
            &head[..8],
        )),
        "{text}"
    );
    assert_eq!(
        map["json"]["worktrees"][0]["folder"],
        "/work/example-project"
    );
    assert_eq!(map["json"]["worktrees"][0]["state"]["state"], "indexed");
    client.cancel().await?;
    server.await?;
    Ok(())
}

/// Serves the docs fixture and checks the edges example outside the ignored capture, so the
/// fast test tier fails when the edges answer of the docs example changes.
#[tokio::test]
async fn docs_edges_example_answers_both_directions() -> TestResult {
    let global = GlobalFixture::start_with(FixtureOptions {
        computed_standard_library: true,
        ..FixtureOptions::default()
    })
    .await?;
    let files: Vec<_> = FIXTURE
        .iter()
        .map(|&(path, _, source)| (path, source))
        .collect();
    let (directory, client, server) = served_prepared_workspace(&files, None, |workspace| {
        fs::write(workspace.join("rift.toml"), FIXTURE_CONFIGURATION)
            .expect("write the canonical fixture configuration");
        init(workspace);
        commit_all_at(workspace, "Add the docs example", "2024-01-01T00:00:00Z");
        fs::write(
            workspace.join("rift.toml"),
            served_configuration(&global.endpoint),
        )
        .expect("write the served fixture configuration");
    })
    .await?;
    let symbol = captured_seed(&client, "load_config", "src/config.rs").await?;
    let address = symbol_request(&symbol)?["symbol"]
        .as_str()
        .ok_or("public address")?
        .to_owned();
    settled_edges::settled_edges(&client, &local_edges_request(&symbol)?).await?;
    let example = capture_tool(&client, "edges", local_edges_request(&symbol)?).await?;
    check_local_edges(&address, &example)?;
    let requests = global.requests().await;
    assert!(
        requests.iter().any(|request| {
            request.uri.ends_with("/symbols")
                && request.body.as_ref().is_some_and(|body| {
                    body["revision"] == "pkg:stdlib/rust@1.98.1"
                        && body.to_string().contains("/rust/std/fs#read_to_string")
                })
        }),
        "the served docs fixture must read the pinned standard library from its fake: {requests:?}"
    );
    client.cancel().await?;
    server.await?;
    drop(directory);
    Ok(())
}

#[tokio::test]
#[ignore = "run with cargo xtask docs-examples"]
async fn capture_docs_examples() -> TestResult {
    let mode = std::env::var("RIFT_DOCS_EXAMPLES")?;
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let artifact = root.join("docs/src/components/workspace-examples.generated.json");
    let global = GlobalFixture::start_with(FixtureOptions {
        computed_standard_library: true,
        ..FixtureOptions::default()
    })
    .await?;
    let files: Vec<_> = FIXTURE
        .iter()
        .map(|&(path, _, source)| (path, source))
        .collect();
    let (directory, client, server) = served_prepared_workspace(&files, None, |workspace| {
        fs::write(workspace.join("rift.toml"), FIXTURE_CONFIGURATION)
            .expect("write the canonical fixture configuration");
        init(workspace);
        let config = workspace.join("src/config.rs");
        let source = fs::read_to_string(&config).expect("read fixture source");
        fs::write(
            &config,
            source.replace("Loads the workspace", "Reads the workspace"),
        )
        .expect("write baseline");
        commit_all_at(
            workspace,
            "Add workspace configuration reader",
            "2024-01-01T00:00:00Z",
        );
        git(workspace, &["branch", "baseline"]);
        fs::write(&config, source).expect("restore the current fixture source");
        commit_all_at(
            workspace,
            "Document configuration loading",
            "2024-01-02T00:00:00Z",
        );
        fs::write(
            workspace.join("rift.toml"),
            served_configuration(&global.endpoint),
        )
        .expect("write the served fixture configuration");
    })
    .await?;

    let mut queries = Map::new();
    capture_local_search_examples(&client, &mut queries).await?;
    capture_local_symbol_examples(&client, &mut queries).await?;
    let load_config = captured_seed(&client, "load_config", "src/config.rs").await?;

    let mut map = capture_resource(&client, MAP_URI).await?;
    normalize_map_worktrees(&mut map)?;

    check_addresses(&client, &mut map, &[]).await?;
    for example in queries.values_mut() {
        check_addresses(&client, example, &[]).await?;
    }

    client.cancel().await?;
    server.await?;
    capture_global_off_example(&load_config, &mut queries).await?;
    Box::pin(capture_routed_examples(&mut queries)).await?;
    let files: Vec<_> = FIXTURE
        .iter()
        .map(|&(path, language, code)| {
            json!({
                "path": path, "language": language, "excerpt": false, "code": code,
            })
        })
        .collect();
    let mut capture = json!({ "map": map, "queries": queries, "files": files });
    check_examples(&mut capture)?;
    let queries = capture["queries"]
        .as_object()
        .ok_or("docs example queries")?;
    check_search_examples(queries)?;
    check_other_examples(queries)?;
    let symbol = queries["local-symbol"]["json"]["symbols"][0]["symbol"]
        .as_str()
        .ok_or("local symbol address")?;
    check_local_symbol_examples(symbol, queries)?;
    check_fixed_answers(&capture)?;
    normalize_tree_revisions(&mut capture);
    normalize_context_worktrees(&mut capture);
    let generated = serde_json::to_string_pretty(&capture)? + "\n";
    assert!(
        !generated
            .chars()
            .any(|character| matches!(u32::from(character), 0x00B7 | 0x2013 | 0x2014)),
        "a docs capture uses a non-ASCII separator"
    );
    match mode.as_str() {
        "generate" => fs::write(&artifact, generated)?,
        "check" => check_generated_capture(&artifact, &generated)?,
        _ => return Err("expected RIFT_DOCS_EXAMPLES=generate or check".into()),
    }
    drop(directory);
    Ok(())
}

/// Runs the capture with a compiler that names an empty sysroot, without changing the
/// installed toolchain or the environment of other tests.
#[cfg(unix)]
#[test]
fn docs_capture_without_rust_src_reports_the_install_command() -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;
    use std::process::Command;

    let directory = tempfile::tempdir()?;
    let sysroot = directory.path().join("sysroot");
    fs::create_dir(&sysroot)?;
    let rustc = directory.path().join("rustc");
    fs::write(
        &rustc,
        format!(
            "#!/bin/sh\n\
             case \"$*\" in\n\
             --version) printf '%s\\n' 'rustc {}' ;;\n\
             '--print sysroot') printf '%s\\n' \"$RIFT_TEST_SYSROOT\" ;;\n\
             *) exit 1 ;;\n\
             esac\n",
            global_api::rust_runtime::VERSION,
        ),
    )?;
    fs::set_permissions(&rustc, fs::Permissions::from_mode(0o755))?;
    let inherited = std::env::var_os("PATH").ok_or("the test process has a PATH")?;
    let paths =
        std::iter::once(directory.path().to_path_buf()).chain(std::env::split_paths(&inherited));
    let output = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "capture_docs_examples",
            "--ignored",
            "--nocapture",
        ])
        .env("PATH", std::env::join_paths(paths)?)
        .env("RIFT_TEST_SYSROOT", &sysroot)
        .env("RIFT_DOCS_EXAMPLES", "check")
        .output()?;
    let printed = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(!output.status.success(), "{printed}");
    assert!(
        printed.contains("rust-src file std/src/lib.rs is missing from"),
        "{printed}"
    );
    assert!(
        printed.contains(&sysroot.display().to_string()),
        "{printed}"
    );
    assert!(
        printed.contains(&format!(
            "run rustup toolchain install {} --profile minimal --component rust-src",
            global_api::rust_runtime::VERSION,
        )),
        "{printed}"
    );
    Ok(())
}

#[cfg(test)]
use rift_server::serve_python_engine;
#[cfg(test)]
#[path = "../../rift-server/tests/internal_python_engine.rs"]
mod internal_python_engine;
