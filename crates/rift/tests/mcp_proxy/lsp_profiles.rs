//! CLI-created project profiles through the binary MCP proxy.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use crate::workspace_client::query;
use rift_protocol::identity::{SymbolAddress, SymbolNamespace};
use rift_protocol::query::{QueryLanguage, QueryParams};
use rift_protocol::symbol_read::SymbolCandidatesResult;
use serde_json::{Value, json};

use crate::harness::{
    StopOnDrop, TestResult, await_workspace_ready, laid_out_workspace, proxied_call, proxy_client,
    require_success, run_rift, within,
};

#[path = "../../../rift-mcp/tests/fake_engine/script.rs"]
mod scripted_engine;

const MAIN_SOURCE: &str = "pub fn beacon() -> u32 { 11 }\n";
const DOCS_SOURCE: &str = "pub fn beacon() -> u32 { 22 }\n";
const CALLER_SOURCE: &str = "use super::beacon;\npub fn caller() -> u32 {\n    beacon()\n}\n";
const MANIFEST: &str =
    "[package]\nname=\"profile_fixture\"\nversion=\"1.0.0\"\n[lib]\npath=\"lib.rs\"\n";

fn engine_script(root: &Path, logs: &Path, name: &str) -> TestResult<String> {
    let root = root.canonicalize()?;
    let caller_uri = format!("file://{}/caller.rs", root.display());
    let lib_uri = format!("file://{}/lib.rs", root.display());
    let cwd = logs.join(format!("{name}.cwd"));
    let requests = logs.join(format!("{name}.requests"));
    let progress = r#"frame '{"jsonrpc":"2.0","method":"$/progress","params":{"token":"fake/analysis","value":{"kind":"begin","title":"analysis"}}}'
frame '{"jsonrpc":"2.0","method":"$/progress","params":{"token":"fake/analysis","value":{"kind":"end"}}}'"#;
    // The existing responder owns framing and request dispatch. This fixture bounds
    // the bytes and frames it consumes, and records each selected project's requests.
    let script = scripted_engine::SCRIPTED_CALLS_ENGINE
        .replace("PROGRESS", progress)
        .replace("CALLEE_LINE", "0")
        .replace("CALLER_LINE", "2")
        .replace(
            r#"    *'"method":"textDocument/references"'*)"#,
            r#"    *'"method":"textDocument/references"'*)
      case "$uri:$body" in
        "$CALLEE_URI:"*'"position":{"line":0,"character":7}'*) ;;
        "$CALLEE_URI:"*'"position":{"line":1,"character":4}'*)
          frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":[{\"uri\":\"$uri\",\"range\":{\"start\":{\"line\":1,\"character\":4},\"end\":{\"line\":1,\"character\":10}}}]}"
          continue ;;
        "$CALLER_URI:"*'"position":{"line":1,"character":7}'*)
          frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":[{\"uri\":\"$uri\",\"range\":{\"start\":{\"line\":1,\"character\":7},\"end\":{\"line\":1,\"character\":13}}}]}"
          continue ;;
        *)
          frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":null}"
          continue ;;
      esac"#,
        )
        .replace(
            "while IFS= read -r header; do",
            "frames=0; bytes=0\nwhile IFS= read -r header; do",
        )
        .replace(
            "  body=$(dd bs=1 count=\"$length\" 2>/dev/null)",
            &format!(
                "  frames=$((frames + 1)); bytes=$((bytes + length))\n  [ \"$frames\" -le 32 ] && [ \"$bytes\" -le 16384 ] || exit 91\n  body=$(dd bs=1 count=\"$length\" 2>/dev/null)\n  printf '%s\\n' \"$body\" >> '{}'",
                requests.display()
            ),
        );
    Ok(format!(
        "pwd > '{}'\nCALLER_URI='{caller_uri}'\nCALLEE_URI='{lib_uri}'\n{script}",
        cwd.display()
    ))
}
/// Selects the engine with one `rift config set <property> <value>` command.
async fn configure_engine(root: &Path, profile: Option<&str>, script: &str) -> TestResult {
    let command: toml_edit::Array = ["sh", "-c", script].into_iter().collect();
    let lsp = format!(
        "{{ command = {command}, retry = {{ attempts = 3, delay = \"250ms\", delay_limit = \"2s\" }} }}"
    );
    let (property, value) = if profile.is_some() {
        (
            "profiles.docs",
            format!(
                "{{ root = \"docs\", source = {{ include = [\"Cargo.toml\", \"lib.rs\", \"caller.rs\"] }}, languages = {{ rust = {{ lsp = {lsp} }}, toml = {{ enabled = false }} }} }}"
            ),
        )
    } else {
        ("languages.rust.lsp", lsp)
    };
    let output = run_rift(root, &["config", "set", property, value.as_str()]).await?;
    require_success(&output, "configure profile engine")?;
    Ok(())
}

fn search() -> TestResult<Value> {
    let selected = |scope: &str| {
        format!(
            r#"{{ SERVICE <{}> {{ ?hit :query "beacon"; :target "symbol"; :scope "{scope}"; :paths '{{"include":["lib.rs"]}}'^^rdf:JSON; :order "path"; :include '["source"]'^^rdf:JSON; :symbol ?symbol; :source ?source; :path ?path . ?symbol :name ?name . }} BIND("{scope}" AS ?scope) }}"#,
            "urn:rift:vocabulary:search",
        )
    };
    Ok(serde_json::to_value(query::tool_params(&QueryParams {
        context: rift_protocol::identity::SymbolNamespace::Local,
        include: rift_protocol::query::QueryInclude::default(),
        query: format!(
            "PREFIX : <{}> PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> SELECT ?symbol ?source ?path ?name ?scope WHERE {{ {} UNION {} }} ORDER BY ?path ?symbol",
            rift_search::sparql::VOCABULARY_NAMESPACE,
            selected("local"),
            selected("local:docs"),
        ),
        language: QueryLanguage::Sparql,
        ..Default::default()
    })?)?)
}

#[derive(Debug)]
struct ProfileSymbol {
    id: SymbolAddress,
    source: String,
    context: SymbolNamespace,
}

fn hit(answer: &Value) -> TestResult<ProfileSymbol> {
    let rows = query::rows(answer)?;
    assert_eq!(rows.len(), 1, "one projected symbol: {answer}");
    Ok(ProfileSymbol {
        id: serde_json::from_value(json!(query::iri(&rows[0], "symbol")?))?,
        source: query::literal(&rows[0], "source")?.to_owned(),
        context: if query::literal(&rows[0], "source")? == DOCS_SOURCE.trim() {
            SymbolNamespace::ProfileLocal {
                name: "docs".into(),
            }
        } else {
            SymbolNamespace::Local
        },
    })
}

/// A `symbols` request for `id` in the profile `context` names.
fn profile_request(id: &str, context: &SymbolNamespace) -> Value {
    let mut request = json!({"symbol": id});
    if let SymbolNamespace::ProfileLocal { name } = context {
        request["context"] = json!(format!("profile={name}"));
    }
    request
}

async fn symbol_read(
    client: &rmcp::service::RunningService<rmcp::service::RoleClient, ()>,
    hit: &ProfileSymbol,
) -> TestResult<Value> {
    let request = profile_request(hit.id.as_str(), &hit.context);
    let answer = proxied_call(client, "symbols", &request).await?;
    let result: SymbolCandidatesResult = serde_json::from_value(answer.clone())?;
    let SymbolCandidatesResult {
        fqdn, candidates, ..
    } = result;
    assert_eq!(
        fqdn.as_str(),
        request["symbol"].as_str().ok_or("public address")?,
        "{answer}"
    );
    assert_eq!(candidates.len(), 1, "{answer}");
    assert_eq!(candidates[0].sources.len(), 1, "{answer}");
    let source = &candidates[0].sources[0].uri;
    assert_eq!(
        source.target(),
        &rift_protocol::identity::SourceTarget::Path("lib.rs".into()),
        "{answer}"
    );
    let root = syntax_root(client, hit.id.as_str(), &hit.context).await?;
    assert_eq!(query::literal(&root, "source")?, hit.source.as_str());
    Ok(answer)
}

/// The syntax root of `id` in the project or profile `context` selects.
async fn syntax_root(
    client: &rmcp::service::RunningService<rmcp::service::RoleClient, ()>,
    id: &str,
    context: &SymbolNamespace,
) -> TestResult<Value> {
    let request = QueryParams {
        context: context.clone(),
        query: format!(
            "SELECT ?index ?source {{ ?element a :SyntaxElement; :of <{id}>; :index ?index; :source ?source }}"
        ),
        ..Default::default()
    };
    let answer = proxied_call(
        client,
        "search",
        &serde_json::to_value(query::tool_params(&request)?)?,
    )
    .await?;
    query::rows(&answer)?
        .iter()
        .find(|row| row["index"]["value"] == "0")
        .cloned()
        .ok_or_else(|| format!("syntax root: {answer}").into())
}

async fn named_missing_read(
    client: &rmcp::service::RunningService<rmcp::service::RoleClient, ()>,
    hit: &ProfileSymbol,
) -> TestResult {
    let found = &hit.id;
    let identity = SymbolAddress::parse(found.as_str())?;
    let mut declarations = identity.path().declarations().to_vec();
    "beacpn".clone_into(declarations.last_mut().ok_or("symbol declaration absent")?);
    let missing = SymbolAddress::new(
        &identity.language(),
        &identity.path().with_declarations(declarations),
    )?;
    for _ in 0..2 {
        let arguments = profile_request(missing.as_str(), &hit.context);
        let response = within(
            "named missing symbol",
            client.call_tool(
                rmcp::model::CallToolRequestParams::new("symbols")
                    .with_arguments(serde_json::from_value(arguments)?),
            ),
        )
        .await??;
        assert_eq!(response.is_error, Some(false), "{response:?}");
        let answer = response
            .structured_content
            .as_ref()
            .ok_or("candidate result")?;
        assert_eq!(answer["symbols"][0]["fqdn"], missing.as_str());
        assert_eq!(answer["symbols"][0]["candidates"], json!([]));
    }
    Ok(())
}

async fn caller_read(
    client: &rmcp::service::RunningService<rmcp::service::RoleClient, ()>,
    hit: &ProfileSymbol,
    logs: &Path,
) -> TestResult {
    let seed = oxrdf::NamedNodeRef::new(hit.id.as_str())?;
    // Module imports also reference the symbol; select the calling function.
    let arguments = serde_json::to_value(query::tool_params(&QueryParams {
        context: hit.context.clone(),
        query: format!(
            "SELECT DISTINCT ?symbol {{ ?symbol :references {seed}; :kind 'function' }}"
        ),
        ..Default::default()
    })?)?;
    let answer = match proxied_call(client, "search", &arguments).await {
        Ok(answer) => answer,
        Err(error) => {
            let main_requests = fs::read_to_string(logs.join("main.requests"));
            let docs_requests = fs::read_to_string(logs.join("docs.requests"));
            return Err(format!("profile query failed: {error}; main requests: {main_requests:?}; docs requests: {docs_requests:?}").into());
        }
    };
    let rows = query::rows(&answer)?;
    assert_eq!(rows.len(), 1, "{answer}");
    let caller = query::iri(&rows[0], "symbol")?;
    let candidates =
        proxied_call(client, "symbols", &profile_request(caller, &hit.context)).await?;
    assert_eq!(
        candidates["candidates"]
            .as_array()
            .ok_or("caller candidates")?
            .len(),
        1
    );
    let root = syntax_root(client, caller, &hit.context).await?;
    assert_eq!(
        query::literal(&root, "source")?,
        "pub fn caller() -> u32 {\n    beacon()\n}"
    );
    assert_eq!(SymbolAddress::parse(caller)?.language(), hit.id.language());
    Ok(())
}

async fn require_engine_root(logs: &Path, name: &str, root: &Path) -> TestResult {
    let requests = logs.join(format!("{name}.requests"));
    let expected_uri = format!("file://{}", root.canonicalize()?.display());
    let root_field = format!("\"rootUri\":\"{expected_uri}\"");
    let recorded = super::wait_for(100, "profile engine initialization", || {
        fs::read_to_string(&requests)
            .ok()
            .filter(|text| text.contains(&root_field))
    })
    .await?;
    assert!(recorded.contains("workspaceFolders"), "{recorded}");
    let cwd = fs::read_to_string(logs.join(format!("{name}.cwd")))?;
    assert_eq!(Path::new(cwd.trim()).canonicalize()?, root.canonicalize()?);
    Ok(())
}

async fn require_profile_source_scope(
    client: &rmcp::service::RunningService<rmcp::service::RoleClient, ()>,
) -> TestResult {
    let arguments = serde_json::to_value(query::tool_params(&QueryParams {
        context: rift_protocol::identity::SymbolNamespace::Local,
        include: rift_protocol::query::QueryInclude::default(),
        query:
            "PREFIX : <urn:rift:vocabulary:> SELECT ?symbol { ?symbol a :Symbol; :language 'toml' }"
                .to_owned(),
        language: QueryLanguage::Sparql,
        ..Default::default()
    })?)?;
    let answer = proxied_call(client, "search", &arguments).await?;
    assert!(
        query::rows(&answer)?.is_empty(),
        "profile source includes only the configured Rust files: {answer}"
    );
    Ok(())
}

async fn require_profile_scope(
    client: &rmcp::service::RunningService<rmcp::service::RoleClient, ()>,
) -> TestResult {
    let arguments = query::retrieval(&serde_json::from_value(json!({
        "query":"beacon", "target":"symbol", "scope":"local:docs",
        "paths":{"include":["lib.rs"]}, "include":{"source": true},
    }))?)?;
    let scoped = proxied_call(
        client,
        "search",
        &serde_json::to_value(query::tool_params(&arguments)?)?,
    )
    .await?;
    assert!(
        hit(&scoped)?.id.as_str().starts_with("rift://symbol/"),
        "profile identities retain their owner: {scoped}"
    );
    require_profile_pattern(client).await?;
    let extra_arguments = query::retrieval(&serde_json::from_value(json!({
        "query":"beacon", "target":"symbol", "scope":"local@docs"
    }))?)?;
    let unregistered = within(
        "unregistered project scope",
        client.call_tool(
            rmcp::model::CallToolRequestParams::new("search").with_arguments(
                serde_json::from_value(serde_json::to_value(query::tool_params(
                    &extra_arguments,
                )?)?)?,
            ),
        ),
    )
    .await?;
    assert!(
        !unregistered
            .as_ref()
            .is_ok_and(|answer| answer.is_error != Some(true)),
        "a profile does not register a project: {unregistered:?}"
    );
    Ok(())
}

async fn require_profile_pattern(
    client: &rmcp::service::RunningService<rmcp::service::RoleClient, ()>,
) -> TestResult {
    let arguments = query::retrieval(&serde_json::from_value(json!({
        "pattern":"pub fn beacon", "target":"symbol", "scope":"local:docs",
        "paths":{"include":["lib.rs"]}, "include":{"source": true},
    }))?)?;
    let patterned = proxied_call(
        client,
        "search",
        &serde_json::to_value(query::tool_params(&arguments)?)?,
    )
    .await?;
    let symbol = hit(&patterned)?;
    assert_eq!(
        symbol.context,
        SymbolNamespace::ProfileLocal {
            name: "docs".into()
        }
    );
    symbol_read(client, &symbol).await?;
    Ok(())
}

/// A root-defined profile keeps one owner and one configured engine.
async fn require_original_profile_hit(
    client: &rmcp::service::RunningService<rmcp::service::RoleClient, ()>,
    hit: &ProfileSymbol,
    owners: &mut BTreeSet<&'static str>,
) -> TestResult {
    let id = &hit.id;
    SymbolAddress::parse(id.as_str())?;
    let expected = match &hit.context {
        SymbolNamespace::Local => {
            owners.insert("main");
            MAIN_SOURCE.trim()
        }
        SymbolNamespace::ProfileLocal { name } if name == "docs" => {
            owners.insert("docs");
            DOCS_SOURCE.trim()
        }
        owner => return Err(format!("unexpected profile owner: {owner:?}").into()),
    };
    assert_eq!(hit.source.as_str(), expected, "{hit:?}");
    symbol_read(client, hit).await?;
    if matches!(hit.context, SymbolNamespace::ProfileLocal { .. }) {
        named_missing_read(client, hit).await?;
    }
    Ok(())
}

#[tokio::test]
async fn cli_profiles_combine_search_preserve_views_and_select_each_project_engine() -> TestResult {
    let main_source = format!("{MAIN_SOURCE}mod caller;\n");
    let docs_source = format!("{DOCS_SOURCE}mod caller;\n");
    let directory = laid_out_workspace(
        &[
            ("Cargo.toml", MANIFEST),
            ("lib.rs", &main_source),
            ("caller.rs", CALLER_SOURCE),
            ("docs/Cargo.toml", MANIFEST),
            ("docs/lib.rs", &docs_source),
            ("docs/caller.rs", CALLER_SOURCE),
        ],
        "[source]\ninclude = [\"Cargo.toml\", \"lib.rs\", \"caller.rs\", \"docs/lib.rs\", \"docs/caller.rs\"]\n[search.text]\ninclude = [\"Cargo.toml\"]\n[languages.toml]\nenabled = false\n[search.query]\n[global]\nenabled = false\n",
    )?;
    let root = directory.path();
    let docs = root.join("docs");
    let logs = tempfile::tempdir()?;
    let main_script = engine_script(root, logs.path(), "main")?;
    let docs_script = engine_script(&docs, logs.path(), "docs")?;
    configure_engine(root, None, &main_script).await?;
    configure_engine(root, Some("docs"), &docs_script).await?;
    assert!(
        !docs.join("rift.toml").exists(),
        "profiles use the root configuration"
    );
    let configuration = rift_server::load_configuration(root)?;
    assert!(configuration.projects.is_empty());
    assert_eq!(configuration.profiles["docs"].root, "docs");
    let _main_stop = StopOnDrop::new(root);
    let _docs_stop = StopOnDrop::new(&docs);
    let client = proxy_client(root).await?;
    await_workspace_ready(&client).await?;
    let docs_client = proxy_client(&docs).await?;
    await_workspace_ready(&docs_client).await?;
    require_profile_source_scope(&docs_client).await?;
    docs_client.cancel().await?;
    require_profile_scope(&client).await?;
    let mut request = search()?;
    request["max_results"] = json!(1);
    let first = proxied_call(&client, "search", &request).await?;
    assert_eq!(first["pagination"]["pages"], 2, "{first}");
    let view = first["view"].clone();
    let _: rift_protocol::symbol_read::CapturedView = serde_json::from_value(view.clone())
        .map_err(|error| format!("merged search view absent or invalid: {error}; {first}"))?;
    request["page"] = json!(2);
    let second = proxied_call(&client, "search", &request).await?;
    let hits = [hit(&first)?, hit(&second)?];
    let mut owners = BTreeSet::new();
    for hit in &hits {
        require_original_profile_hit(&client, hit, &mut owners).await?;
        caller_read(&client, hit, logs.path()).await?;
    }
    assert_eq!(owners, BTreeSet::from(["main", "docs"]));
    require_engine_root(logs.path(), "main", root).await?;
    require_engine_root(logs.path(), "docs", &docs).await?;
    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn profile_engine_references_keep_original_declarations_and_callers() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let logs = tempfile::tempdir()?;
    let script = engine_script(&root, logs.path(), "references")?;
    let configuration = serde_json::from_value(json!({ "command": ["sh", "-c", script] }))?;
    let key = rift_server::LspProcessKey::named("rust");
    let pool = rift_server::EnginePool::new(
        &root,
        std::collections::BTreeMap::from([(key.clone(), configuration)]),
        std::collections::BTreeMap::from([("rust".to_owned(), key.clone())]),
    );
    let lib = format!("file://{}/lib.rs", root.display());
    let caller = format!("file://{}/caller.rs", root.display());
    let inputs = [
        (format!("file://{}/unknown.rs", root.display()), 0, 7),
        (lib.clone(), 1, 4),
        (caller.clone(), 1, 7),
        (lib.clone(), 0, 7),
    ];
    let deadline = tokio::time::Instant::now()
        + std::time::Duration::from_millis(
            rift_protocol::configuration::ServerConfiguration::default()
                .readiness_timeout
                .milliseconds(),
        );
    let answers = pool
        .engine_by_key(&key)
        .ok_or("configured Rust engine missing")?
        .request(
            |session| {
                let inputs = inputs.clone();
                Box::pin(async move {
                    let mut answers = Vec::new();
                    for (uri, line, character) in inputs {
                        let path = rift_core::ProjectPath::new(
                            uri.rsplit('/').next().expect("controlled file URI"),
                        )?;
                        let position = serde_json::from_value(json!({
                            "line": line, "character": character,
                        }))
                        .expect("controlled reference position");
                        answers.push(session.references(&path, position).await?);
                    }
                    Ok(answers)
                })
            },
            deadline,
        )
        .await;
    pool.shutdown().await;
    let answers = serde_json::to_value(answers?)?;
    let location = |uri: &str, line: u32, start: u32, end: u32| {
        json!({
            "uri": uri,
            "range": {
                "start": { "line": line, "character": start },
                "end": { "line": line, "character": end },
            },
        })
    };
    assert_eq!(
        answers,
        json!([
            [],
            [location(&lib, 1, 4, 10)],
            [location(&caller, 1, 7, 13)],
            [location(&lib, 0, 7, 13), location(&caller, 2, 4, 10)],
        ]),
    );
    Ok(())
}
