//! Capture the documentation fixtures through the live, in-process MCP surface.

#[allow(dead_code)]
mod global_api;
mod hermetic_search;
#[allow(dead_code)]
mod workspace_client;

use std::fs;
use std::path::Path;

use global_api::{FixtureOptions, GlobalFixture, SymbolFixture};
use rift_history::fixture::{commit_all_at, git, init};
use rift_protocol::identity::SymbolAddress;
use rift_protocol::revision::Revision;
use rmcp::{RoleClient, model::ReadResourceRequestParams, service::RunningService};
use serde_json::{Map, Value, json};
use workspace_client::{
    TestResult, captured_seed, query_after_population, resource_json, resource_text,
    served_prepared_workspace, served_workspace, symbol_request, tool_request,
};

const MAP_URI: &str = "rift://map";
const FIXTURE_CONFIGURATION: &str = include_str!("fixtures/docs-example/rift.toml");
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

/// Captures model-visible responses without client metadata or the process-local view.
async fn capture_tool(
    client: &RunningService<RoleClient, ()>,
    tool: &'static str,
    arguments: Value,
    expected_error: bool,
) -> TestResult<Value> {
    let response = client.call_tool(tool_request(tool, &arguments)).await?;
    let text = response
        .content
        .first()
        .and_then(rmcp::model::ContentBlock::as_text)
        .ok_or("tool response is missing its compact text")?
        .text
        .as_str();
    assert_eq!(
        response.is_error.unwrap_or(false),
        expected_error,
        "{tool} {arguments}: {text}"
    );
    let mut answer = match &response.structured_content {
        Some(answer) => answer.clone(),
        None => serde_json::to_value(&response)?,
    };
    check_capture(text, &answer);
    if let Some(fields) = answer.as_object_mut() {
        fields.remove("_meta");
        fields.remove("view");
    }
    if tool == "symbols" {
        assert!(answer.get("outcome").is_none(), "{answer}");
        if !expected_error {
            assert_eq!(
                answer["symbols"].as_array().map(Vec::len),
                Some(1),
                "one requested id answers one entry: {answer}"
            );
        }
    }
    Ok(json!({ "tool": tool, "arguments": arguments, "text": text, "json": answer }))
}

async fn capture_query(
    client: &RunningService<RoleClient, ()>,
    arguments: Value,
) -> TestResult<Value> {
    query_after_population(client, &serde_json::from_value(arguments.clone())?).await?;
    let example = capture_tool(client, "search", arguments, false).await?;
    assert!(example["json"].get("answer").is_some(), "{example}");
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
    // The loopback port changes on each capture. Keep configuration bytes out of the tree digest.
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\n\
         [languages.rust]\nstdlib = false\n\n[source]\nexclude = [\"rift.toml\"]\n",
        global.endpoint
    );
    let (directory, client, server) = served_workspace(
        &[
            (
                "Cargo.toml",
                "[package]\nname = 'docs-example'\nversion = '0.1.0'\n[lib]\npath = 'lib.rs'\n",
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
    let collected = workspace_client::symbol_request(&global_api::collected_identity(
        SymbolFixture::Valid,
        "beacon",
    ))?;
    let collected = collected["symbol"]
        .as_str()
        .ok_or("collected symbol address")?;
    let local = captured_seed(&client, "beacon", "lib.rs").await?;
    for &(name, query) in PACKAGE_QUERIES {
        let example = capture_query(&client, json!({ "query": query })).await?;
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
                    .any(|row| workspace_client::query::iri(row, "id").ok()
                        == Some(local.as_str())),
                "the all-scope example must include the local symbol: {example}"
            );
        }
        examples.insert(name.to_owned(), example);
    }
    capture_missing_examples(&client, &local, directory.path(), examples).await?;
    capture_paged_examples(&client, examples).await?;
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
    let all = capture_tool(client, "symbols", request.clone(), false).await?;
    assert_eq!(
        all["json"]["symbols"][0]["sources"]
            .as_array()
            .map(Vec::len),
        Some(2),
        "{all}"
    );
    let first = capture_tool(
        client,
        "symbols",
        json!({"symbol": address, "page": 1, "max_results": 1}),
        false,
    )
    .await?;
    let next = capture_tool(
        client,
        "symbols",
        json!({"symbol": address, "page": 2, "max_results": 1}),
        false,
    )
    .await?;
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
    workspace: &Path,
    examples: &mut Map<String, Value>,
) -> TestResult<()> {
    let identity = SymbolAddress::parse(anchor)?;
    let missing_id = identity
        .with_path(&identity.path().with_declarations(vec!["beacn".to_owned()]))?
        .as_str()
        .to_owned();
    let missing = capture_tool(client, "symbols", symbol_request(&missing_id)?, false).await?;
    assert_eq!(
        missing["json"]["symbols"][0]["sources"],
        json!([]),
        "{missing}"
    );
    assert!(
        missing["json"]["symbols"][0]["closest"].is_array(),
        "{missing}"
    );
    examples.insert("missing-symbol".to_owned(), missing);
    let mut unavailable = capture_tool(
        client,
        "symbols",
        json!({"symbol": symbol_request(anchor)?["symbol"], "context": "revision=main"}),
        true,
    )
    .await?;
    // The registered failure includes the canonical workspace path in its message.
    let workspace = fs::canonicalize(workspace)?;
    let workspace = workspace.to_string_lossy();
    let text = unavailable["text"].as_str().ok_or("unavailable text")?;
    assert!(text.contains(workspace.as_ref()), "{unavailable}");
    unavailable["text"] = json!(text.replace(workspace.as_ref(), "example-project"));
    unavailable["json"]["content"][0]["text"] = unavailable["text"].clone();
    examples.insert("revision-unavailable".to_owned(), unavailable);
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
    check_search_examples(queries)?;
    let providers = capture_query(
        client,
        json!({
            "query": "SELECT ?edge { ?symbol a :Symbol; :name 'load_config'; :calls ?target . ?edge a :Edge; :from ?symbol; :to ?target; :kinds :calls } ORDER BY ?target",
            "include": ["providers"],
        }),
    )
    .await?;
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
    queries.insert("edge-provider-set".to_owned(), providers);
    Ok(())
}

async fn capture_local_symbol_examples(
    client: &RunningService<RoleClient, ()>,
    queries: &mut Map<String, Value>,
) -> TestResult<()> {
    let symbol = captured_seed(client, "load_config", "src/config.rs").await?;
    for (name, tool, arguments, expected_error) in [
        ("local-symbol", "symbols", symbol_request(&symbol)?, false),
        ("local-edges", "edges", local_edges_request(&symbol)?, false),
        (
            "local-symbol-selection",
            "symbols",
            json!({"symbol": symbol_request(&symbol)?["symbol"], "include": ["edges"]}),
            false,
        ),
        (
            "malformed-symbol",
            "symbols",
            json!({"symbol": "load_config"}),
            true,
        ),
        (
            "change",
            "change",
            json!({"from": "revision=baseline", "to": "revision=HEAD"}),
            false,
        ),
    ] {
        let example = capture_tool(client, tool, arguments, expected_error).await?;
        queries.insert(name.to_owned(), example);
    }
    let local = &queries["local-symbol"]["json"]["symbols"][0];
    let uri = local["sources"][0]["source"]
        .as_str()
        .ok_or("candidate source URI")?
        .to_owned();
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
    check_local_symbol_examples(&symbol, queries)?;
    capture_flows_example(client, &symbol, queries).await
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
    let (from, through, to) = (
        address("load_default_config")?,
        address("load_config")?,
        address("parse_config")?,
    );
    let example = capture_tool(client, "flows", json!({"from": from, "to": to}), false).await?;
    assert_eq!(
        example["json"]["flows"],
        json!([{"steps": [
            {"symbol": from, "path": "src/config.rs", "line": 17},
            {"symbol": through, "kind": "calls", "path": "src/config.rs", "line": 11},
            {"symbol": to, "kind": "calls", "path": "src/config.rs", "line": 21}
        ]}]),
        "{example}"
    );
    queries.insert("flows".to_owned(), example);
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
    assert_eq!(change[0]["after"]["fqdn"], address, "{change}");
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
            "\tcontext: worktree=. | /work/example-project | main | HEAD {} | indexed\n",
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
    let files: Vec<_> = FIXTURE
        .iter()
        .map(|&(path, _, source)| (path, source))
        .collect();
    let (directory, client, server) = served_prepared_workspace(&files, None, |workspace| {
        fs::write(workspace.join("rift.toml"), FIXTURE_CONFIGURATION)
            .expect("write the canonical fixture configuration");
        init(workspace);
        commit_all_at(workspace, "Add the docs example", "2024-01-01T00:00:00Z");
    })
    .await?;
    let symbol = captured_seed(&client, "load_config", "src/config.rs").await?;
    let address = symbol_request(&symbol)?["symbol"]
        .as_str()
        .ok_or("public address")?
        .to_owned();
    let example = capture_tool(&client, "edges", local_edges_request(&symbol)?, false).await?;
    check_local_edges(&address, &example)?;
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
    })
    .await?;

    let mut queries = Map::new();
    capture_local_search_examples(&client, &mut queries).await?;
    capture_local_symbol_examples(&client, &mut queries).await?;

    let mut map = capture_resource(&client, MAP_URI).await?;
    normalize_map_worktrees(&mut map)?;

    client.cancel().await?;
    server.await?;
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
