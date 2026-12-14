//! Capture the documentation fixtures through the live, in-process MCP surface.

#[allow(dead_code)]
mod global_api;
mod hermetic_search;
#[allow(dead_code)]
mod workspace_client;

use std::fs;
use std::path::Path;

use global_api::{FixtureOptions, GlobalFixture, NAMED_POSITIONS, SymbolFixture};
use rift_history::fixture::{commit_all_at, git, init};
use rift_protocol::identity::SymbolAddress;
use rift_protocol::revision::Revision;
use rmcp::{RoleClient, model::ReadResourceRequestParams, service::RunningService};
use serde_json::{Map, Value, json};
use workspace_client::{
    TestResult, captured_seed, query_after_population, resource_json, resource_text,
    served_prepared_workspace, served_workspace, tool_request,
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
        "transitive-references",
        r#"SELECT DISTINCT ?caller {
  ?symbol a :Symbol; :name "load_config" .
  ?symbol ^:references+ ?caller .
}
ORDER BY ?caller"#,
    ),
    (
        "changes",
        r#"SELECT ?symbol ?kind ?base_path ?head_path {
  SERVICE :search {
    ?hit :change '{"base":"baseline","head":"HEAD"}'^^rdf:JSON;
         :symbol ?symbol; :change ?change .
    ?change :kind ?kind .
    OPTIONAL { ?change :base_path ?base_path }
    OPTIONAL { ?change :head_path ?head_path }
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
        Value::Object(fields) => {
            fields.contains_key("warnings") || fields.values().any(carries_warnings)
        }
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
    let text_rows: Vec<_> = commit_text.lines().skip(4).collect();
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

    let prefixed = &examples["name-prefix"];
    let names = workspace_client::query::rows(&prefixed["json"])?
        .iter()
        .map(|row| workspace_client::query::literal(row, "name"))
        .collect::<TestResult<Vec<_>>>()?;
    assert_eq!(names, ["load_config", "load_default_config"], "{prefixed}");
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
        python_collection: true,
        query_narrowed: false,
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
    let collected = global_api::collected_identity(SymbolFixture::Valid, "beacon");
    let local = captured_seed(&client, "beacon", "lib.rs").await?;
    for &(name, query) in PACKAGE_QUERIES {
        let example = capture_query(&client, json!({ "query": query })).await?;
        let rows = workspace_client::query::rows(&example["json"])?;
        assert!(
            rows.iter().any(|row| {
                workspace_client::query::iri(row, "id").ok() == Some(collected.as_str())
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
    for (name, arguments) in [
        (
            "global-symbol-documentation",
            json!({
                "fqdn": collected,
                "context": {"kind":"package","manager":"cargo","registry":"crates.io","name":"demo"},
                "revision": "rift://revision/cargo/demo@1.0.0",
            }),
        ),
        (
            "global-symbol-history",
            json!({"fqdn": collected, "context": {"kind":"package","manager":"cargo","registry":"crates.io","name":"demo"}, "registry": "crates.io", "include": {"history":true}}),
        ),
        (
            "runtime-symbol",
            json!({
                "fqdn": global_api::named_identity(&NAMED_POSITIONS[0]),
                "context": global_api::named_owner(&NAMED_POSITIONS[0]),
                "revision": global_api::named_release(&NAMED_POSITIONS[0]),
            }),
        ),
    ] {
        let example = capture_tool(&client, "symbols", arguments, false).await?;
        assert_eq!(
            example["json"]["symbols"][0]["symbol"]["fqdn"], example["arguments"]["fqdn"],
            "{name}: {example}"
        );
        examples.insert(name.to_owned(), example);
    }
    assert!(
        examples["global-symbol-documentation"]["json"]["symbols"][0]["documentation"].is_object()
    );
    assert!(examples["global-symbol-history"]["json"]["symbols"][0]["history"]["edges"].is_array());
    let runtime = &examples["runtime-symbol"];
    assert!(
        runtime["text"]
            .as_str()
            .is_some_and(|text| text.lines().any(|line| line == "release: 3.12.3")),
        "{runtime}"
    );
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
    let all = capture_tool(client, "symbols", json!({"fqdn": id}), false).await?;
    assert_eq!(all["json"]["symbols"][0]["pagination"]["total"], 2, "{all}");
    let first = capture_tool(
        client,
        "symbols",
        json!({"fqdn": id, "page": 1, "max_results": 1}),
        false,
    )
    .await?;
    let revision = first["json"]["symbols"][0]["revision"]
        .as_str()
        .ok_or("page revision")?;
    let next = capture_tool(
        client,
        "symbols",
        json!({"fqdn": id, "page": 2, "max_results": 1, "revision": revision}),
        false,
    )
    .await?;
    assert_eq!(
        next["json"]["symbols"][0]["pagination"]["page"], 2,
        "{next}"
    );
    let mut lines = next["text"].as_str().ok_or("paged symbol text")?.lines();
    assert_eq!(lines.next(), Some(id.as_str()), "{next}");
    assert_eq!(
        lines.next().map(str::trim),
        Some("page 2/2, total 2 results"),
        "{next}"
    );
    assert!(lines.any(|line| line == "contribution:"), "{next}");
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
    let missing = capture_tool(client, "symbols", json!({"fqdn": missing_id}), false).await?;
    let missing_symbol = &missing["json"]["symbols"][0]["symbol_not_found"];
    let requested = missing["arguments"]["fqdn"]
        .as_str()
        .ok_or("missing symbol FQDN")?;
    let message = format!("Symbol {requested} not found.");
    assert_eq!(missing_symbol["fqdn"], requested, "{missing}");
    assert_eq!(missing_symbol["message"], message, "{missing}");
    let alternatives = missing_symbol["alternatives"]
        .as_array()
        .ok_or("close matches")?;
    assert!(alternatives.len() <= 3, "{missing}");
    assert!(
        alternatives
            .iter()
            .any(|candidate| candidate["fqdn"] == anchor),
        "{missing}"
    );
    let mut lines = missing["text"]
        .as_str()
        .ok_or("missing symbol text")?
        .lines();
    assert_eq!(lines.next(), Some(message.as_str()), "{missing}");
    assert_eq!(
        lines.next(),
        Some("Please check you're passing the symbol name correctly."),
        "{missing}"
    );
    assert_eq!(
        lines.next(),
        Some("Here are some closest matches:"),
        "{missing}"
    );
    let matched = format!("- {anchor}");
    assert!(lines.any(|line| line == matched), "{missing}");
    examples.insert("missing-symbol".to_owned(), missing);
    let mut unavailable = capture_tool(
        client,
        "symbols",
        json!({"fqdn": anchor, "revision": "rift://revision/git/main"}),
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
        ("local-symbol", "symbols", json!({"fqdn": symbol}), false),
        ("local-edges", "edges", json!({"fqdn": symbol}), false),
        (
            "local-symbol-selection",
            "symbols",
            json!({"fqdn": symbol, "exclude": ["source"]}),
            false,
        ),
        (
            "malformed-symbol",
            "symbols",
            json!({"fqdn": "load_config"}),
            true,
        ),
    ] {
        let example = capture_tool(client, tool, arguments, expected_error).await?;
        queries.insert(name.to_owned(), example);
    }
    let local = &queries["local-symbol"]["json"]["symbols"][0];
    let span = serde_json::from_value(local["declarations"][0]["source"]["span"].clone())?;
    let revision = serde_json::from_value(local["revision"].clone())?;
    let uri =
        rift_protocol::source_bytes::selected_source_address(&span, &revision, None)?.to_string();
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
    let from = format!("{config}#load_default_config");
    let to = format!("{config}#parse_config");
    let example = capture_tool(client, "flows", json!({"from": from, "to": to}), false).await?;
    assert_eq!(
        example["json"]["flows"],
        json!([{"steps": [
            {"symbol": from},
            {"symbol": symbol, "kind": "calls"},
            {"symbol": to, "kind": "calls"}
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
    assert_eq!(local_text.lines().next(), Some(symbol), "{local}");
    assert!(
        local_text.contains("contribution:\n")
            && local_text.contains("source:")
            && local_text.contains("doc:")
            && !local_text.lines().any(|line| line == "edges:"),
        "{local}"
    );
    assert!(local_json.get("edges").is_none(), "{local}");
    let source = &local_json["declarations"][0]["source"];
    assert!(source.is_object(), "{local}");
    assert_eq!(
        source["text"], queries["source-bytes"]["json"]["contents"][0]["text"],
        "{local}"
    );
    assert_eq!(
        local_json["symbol"]["documentation"][0]["text"],
        "Loads the workspace configuration from `rift.toml`.",
        "{local}"
    );
    let edges_example = &queries["local-edges"];
    let listing = edges_example["text"].as_str().ok_or("local edges text")?;
    assert_eq!(listing.lines().next(), Some(symbol), "{edges_example}");
    assert!(
        listing.lines().any(|line| line == "edges:")
            && listing.lines().any(|line| line.trim() == "in:")
            && listing.lines().any(|line| line.trim() == "out:"),
        "{edges_example}"
    );
    let edges = edges_example["json"]["symbols"][0]["edges"]
        .as_array()
        .ok_or("local symbol edges")?;
    for (direction, endpoint) in [("in", "load_default_config"), ("out", "parse_config")] {
        let id = format!("rift://symbol/rust/example_project/config#{endpoint}");
        assert!(
            edges.iter().any(|edge| {
                edge["direction"] == direction && edge["kind"] == "calls" && edge["symbol"] == id
            }),
            "{edges_example}"
        );
        let edge_text = format!("calls | {id}");
        assert!(
            listing.lines().any(|line| line.trim() == edge_text),
            "{edges_example}"
        );
    }
    let projected = &queries["local-symbol-selection"];
    let projected_json = &projected["json"]["symbols"][0];
    assert!(
        projected_json["declarations"][0].get("source").is_none(),
        "{projected}"
    );
    assert_eq!(
        projected_json["symbol"]["documentation"], local_json["symbol"]["documentation"],
        "{projected}"
    );
    let source_example = &queries["source-bytes"];
    let text = source_example["text"].as_str().ok_or("source text")?;
    assert_eq!(text, source["text"].as_str().ok_or("symbol source text")?);
    assert_eq!(
        source_example["json"]["contents"].as_array().map(Vec::len),
        Some(1)
    );
    assert_eq!(
        source_example["json"]["contents"][0]["uri"],
        "rift://source?namespace=local&path=src/config.rs#218-361"
    );
    assert!(!text.contains("code:"));
    assert!(
        listing.contains("contains | rift://symbol/rust/example_project/config"),
        "{edges_example}"
    );
    assert!(
        listing.contains("calls | rift://symbol/rust/example_project/config#parse_config"),
        "{edges_example}"
    );
    assert!(!text.contains("visibility_modifier"), "{source_example}");
    let syntax = queries["source-syntax"]["json"]["answer"]["bindings"]
        .as_array()
        .ok_or("source syntax rows")?;
    assert!(!syntax.is_empty());
    assert_eq!(syntax[0]["index"]["value"], "0");
    assert_eq!(syntax[0]["source"]["value"], source["text"]);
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
            let prefix = if revision.starts_with("rift://revision/tree/") {
                "rift://revision/tree/"
            } else {
                ""
            };
            *revision = format!("{prefix}{:016x}.{rank}", store + 1);
        }
    });
}

fn tree_revision_parts(revision: &str) -> Option<(&str, u64)> {
    let tree = revision
        .strip_prefix("rift://revision/tree/")
        .unwrap_or(revision);
    Revision::tree(tree).ok()?;
    let (origin, serial) = tree.split_once('.')?;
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
            "map": {"revision": first, "configuration_revision": "0123abcd"},
            "queries": [
                {"revision": format!("rift://revision/tree/{first}"), "source": "pub fn example() {}"},
                {"arguments": {"revision": format!("rift://revision/tree/{second}")},
                 "json": {"revision": format!("rift://revision/tree/{second}")}},
                {"revision": "rift://revision/git/HEAD"},
                {"revision": "rift://revision/cargo/demo@1.0.0"},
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
    assert_eq!(
        first["queries"][0]["revision"],
        "rift://revision/tree/0000000000000001.0"
    );
    assert_eq!(
        first["queries"][1]["arguments"]["revision"],
        "rift://revision/tree/0000000000000002.0"
    );
    assert_eq!(
        first["queries"][1]["arguments"],
        first["queries"][1]["json"]
    );
    assert_eq!(first["queries"][2]["revision"], "rift://revision/git/HEAD");
    assert_eq!(
        first["queries"][3]["revision"],
        "rift://revision/cargo/demo@1.0.0"
    );
    assert_eq!(first["queries"][4]["revision"], "invalid");
    second["queries"][0]["source"] = json!("pub fn changed() {}");
    assert_ne!(first, second);
}

#[test]
fn tree_revision_normalization_preserves_commit_and_release_revisions() {
    for revision in [
        "0123456789abcdef0123456789abcdef01234567",
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        "rift://revision/git/0123456789abcdef0123456789abcdef01234567",
        "cargo/demo@1.0.0",
        "rift://revision/cargo/demo@1.0.0",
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
            {"revision": format!("rift://revision/tree/0123456789abcdef.{newer}")},
            {"revision": format!("rift://revision/tree/0123456789abcdef.{older}")},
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

    let map = capture_resource(&client, MAP_URI).await?;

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
