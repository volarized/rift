//! The bytes `rift mcp` writes to stdout, read as an agent reads them.
//!
//! An rmcp client reads every answer into typed results first, so a field the
//! proxy drops on the way from the workspace server can pass unseen through it.
//! These cases speak to the real binary over its own pipes ([`RawProxy`]) and
//! assert on each answer line as `rift mcp` wrote it.

use crate::harness;

use std::collections::HashMap;

use harness::{FailureWindow, RawProxy, StopOnDrop, TestResult, raw_proxy, workspace};
use serde_json::{Value, json};

/// Most attempts one tool call spends on a refusal while the workspace prepares.
const PREPARING_ATTEMPTS_MAX: u64 = 8;

/// The request `_meta` of revision 2026-07-28: every request names its version and the
/// client's capabilities, and no `initialize` comes first.
fn request_meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {},
        "io.modelcontextprotocol/clientInfo": {"name": "agent-a", "version": "0.0.0"},
    })
}

/// `params` with the request `_meta` of revision 2026-07-28 added.
fn with_meta(mut params: Value) -> Value {
    params["_meta"] = request_meta();
    params
}

fn assert_server_info(method: &str, result: &Value) {
    assert_eq!(
        result["_meta"]["io.modelcontextprotocol/serverInfo"],
        json!({"name": "rift", "version": env!("CARGO_PKG_VERSION")}),
        "{method} carries serverInfo: {result}"
    );
}

/// The result of `answer`, which must carry `resultType: "complete"` and serverInfo.
fn complete_result<'a>(method: &str, answer: &'a Value) -> TestResult<&'a Value> {
    let Some(result) = answer.get("result") else {
        return Err(format!("{method} answered no result: {answer}").into());
    };
    if result["resultType"] != "complete" {
        return Err(format!("{method} result has no resultType \"complete\": {answer}").into());
    }
    assert_server_info(method, result);
    Ok(result)
}

/// A `search` call until the workspace answers it, each answer checked by `check`.
async fn search(
    proxy: &mut RawProxy,
    first_id: u64,
    params: impl Fn() -> Value,
    check: impl Fn(&Value) -> TestResult<&Value>,
) -> TestResult<Value> {
    for id in first_id..first_id + PREPARING_ATTEMPTS_MAX {
        let answer = proxy.request(id, "tools/call", params()).await?;
        let result = check(&answer)?;
        if result["isError"] != true {
            return Ok(result.clone());
        }
    }
    Err("search kept refusing while the workspace prepared".into())
}

/// Asserts that `result` carries the instructions `rift mcp` builds for the project at
/// `root`: they name the folder and point to `rift://map` first.
fn assert_instructions(method: &str, result: &Value, root: &std::path::Path) -> TestResult {
    let root = root.canonicalize()?;
    let Some(instructions) = result["instructions"].as_str() else {
        return Err(format!("{method} answered no instructions: {result}").into());
    };
    assert!(
        instructions.starts_with(&format!(
            "Rift provides codebase information for {}. ",
            root.display()
        )),
        "{method} instructions name the project folder: {instructions}"
    );
    assert!(
        instructions.contains("Read the `rift://map` resource first"),
        "{method} instructions point to rift://map: {instructions}"
    );
    Ok(())
}

fn search_arguments() -> Value {
    json!({"name": "search", "arguments": {"query": "ASK { ?subject a :Symbol }"}})
}

/// A client on revision 2026-07-28 finds `resultType` and serverInfo on every result.
#[tokio::test]
async fn every_result_on_stdout_carries_its_result_type() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = FailureWindow::begin(root);
    let mut proxy = raw_proxy(root)?;

    let discovered = proxy
        .request(1, "server/discover", with_meta(json!({})))
        .await?;
    let discovered = complete_result("server/discover", &discovered)?;
    // The first answer, before any tool call, already carries the full instructions.
    assert_instructions("server/discover", discovered, root)?;
    assert_eq!(discovered["ttlMs"], 3_600_000, "{discovered}");
    assert_eq!(discovered["cacheScope"], "private", "{discovered}");
    assert!(
        discovered["supportedVersions"]
            .as_array()
            .is_some_and(|versions| versions.contains(&json!("2026-07-28"))),
        "server/discover names 2026-07-28: {discovered}"
    );

    let tools = proxy.request(2, "tools/list", with_meta(json!({}))).await?;
    let tools = complete_result("tools/list", &tools)?;
    assert!(
        tools["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|tool| tool["name"] == "search")),
        "tools/list names search: {tools}"
    );
    assert_eq!(tools["ttlMs"], 3_600_000, "{tools}");
    // The proxy forwards the tool listing's cache hints from the workspace server.
    assert_eq!(
        tools["cacheScope"], "public",
        "tools/list keeps the server's cache hints: {tools}"
    );

    search(
        &mut proxy,
        3,
        || with_meta(search_arguments()),
        |answer| complete_result("tools/call", answer),
    )
    .await?;

    let resources = proxy
        .request(20, "resources/list", with_meta(json!({})))
        .await?;
    let resources = complete_result("resources/list", &resources)?;
    let Some(uri) = resources["resources"]
        .as_array()
        .and_then(|resources| resources.first())
        .and_then(|resource| resource["uri"].as_str())
    else {
        return Err(format!("resources/list names no resource: {resources}").into());
    };
    let read = proxy
        .request(21, "resources/read", with_meta(json!({"uri": uri})))
        .await?;
    let read = complete_result("resources/read", &read)?;
    assert!(
        read["contents"]
            .as_array()
            .is_some_and(|contents| !contents.is_empty()),
        "resources/read of {uri} has contents: {read}"
    );

    let templates = proxy
        .request(22, "resources/templates/list", with_meta(json!({})))
        .await?;
    complete_result("resources/templates/list", &templates)?;

    let skills = proxy
        .request(23, "skills/list", with_meta(json!({})))
        .await?;
    let skills = complete_result("skills/list", &skills)?;
    let uri = skills["skills"]
        .as_array()
        .and_then(|skills| skills.first())
        .and_then(|skill| skill["uri"].as_str())
        .ok_or("skills/list names no skill")?;
    let skill = proxy
        .request(24, "skills/get", with_meta(json!({"uri": uri})))
        .await?;
    complete_result("skills/get", &skill)?;

    proxy.close().await?;
    failure_window.passed();
    Ok(())
}

/// Checks the full response against the method's definition, including its result.
fn validate_answer(
    validators: &HashMap<&str, jsonschema::Validator>,
    definition: &str,
    answer: &Value,
) -> TestResult {
    let validator = &validators[definition];
    let errors: Vec<String> = validator
        .iter_errors(answer)
        .map(|error| format!("{}: {error}", error.instance_path()))
        .collect();
    assert!(
        errors.is_empty(),
        "{definition}: {}\nanswer: {answer}",
        errors.join("\n")
    );

    // Prove that the schema rejects the field loss this stdio test guards against.
    if answer.get("result").is_some() {
        let mut missing_result_type = answer.clone();
        missing_result_type["result"]
            .as_object_mut()
            .ok_or("the response result must be an object")?
            .remove("resultType");
        assert!(
            !validator.is_valid(&missing_result_type),
            "{definition} must require resultType: {missing_result_type}"
        );
    }
    Ok(())
}

/// Every core answer on stdout conforms to the revision's own JSON schema.
// Skills are an extension outside the revision schema, checked in the first test.
#[tokio::test]
async fn every_answer_on_stdout_validates_against_the_revision_schema() -> TestResult {
    let mut schema: Value =
        serde_json::from_str(include_str!("fixtures/mcp-2026-07-28.schema.json"))?;
    let mut validators = HashMap::new();
    for definition in [
        "DiscoverResultResponse",
        "ListToolsResultResponse",
        "CallToolResultResponse",
        "ListResourcesResultResponse",
        "ReadResourceResultResponse",
        "ListResourceTemplatesResultResponse",
        "JSONRPCErrorResponse",
    ] {
        schema["$ref"] = json!(format!("#/$defs/{definition}"));
        validators.insert(
            definition,
            jsonschema::options()
                .should_validate_formats(true)
                .build(&schema)?,
        );
    }
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = FailureWindow::begin(root);
    let mut proxy = raw_proxy(root)?;

    for (id, method, definition) in [
        (1, "server/discover", "DiscoverResultResponse"),
        (2, "tools/list", "ListToolsResultResponse"),
    ] {
        let answer = proxy.request(id, method, with_meta(json!({}))).await?;
        validate_answer(&validators, definition, &answer)?;
    }

    search(
        &mut proxy,
        3,
        || with_meta(search_arguments()),
        |answer| {
            validate_answer(&validators, "CallToolResultResponse", answer)?;
            Ok(&answer["result"])
        },
    )
    .await?;

    let resources = proxy
        .request(20, "resources/list", with_meta(json!({})))
        .await?;
    validate_answer(&validators, "ListResourcesResultResponse", &resources)?;
    let uri = resources["result"]["resources"]
        .as_array()
        .and_then(|resources| resources.first())
        .and_then(|resource| resource["uri"].as_str())
        .ok_or("resources/list names no resource")?;
    let read = proxy
        .request(21, "resources/read", with_meta(json!({"uri": uri})))
        .await?;
    validate_answer(&validators, "ReadResourceResultResponse", &read)?;

    let templates = proxy
        .request(22, "resources/templates/list", with_meta(json!({})))
        .await?;
    validate_answer(
        &validators,
        "ListResourceTemplatesResultResponse",
        &templates,
    )?;

    let error = proxy
        .request(
            23,
            "tools/call",
            with_meta(json!({"name": "no_such_tool", "arguments": {}})),
        )
        .await?;
    validate_answer(&validators, "JSONRPCErrorResponse", &error)?;
    assert_eq!(error["error"]["code"], -32602, "{error}");

    proxy.close().await?;
    failure_window.passed();
    Ok(())
}

/// A client that opens with the older `initialize` handshake still connects, and its
/// tool calls reach the workspace server.
#[tokio::test]
async fn a_client_that_opens_with_initialize_still_connects() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = FailureWindow::begin(root);
    let mut proxy = raw_proxy(root)?;

    let initialized = proxy
        .request(
            1,
            "initialize",
            json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "codex-1", "version": "0.0.0"},
            }),
        )
        .await?;
    let Some(initialized) = initialized.get("result") else {
        return Err(format!("initialize answered no result: {initialized}").into());
    };
    assert_server_info("initialize", initialized);
    assert_instructions("initialize", initialized, root)?;
    assert_eq!(
        initialized["protocolVersion"], "2025-11-25",
        "{initialized}"
    );
    proxy
        .send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        .await?;

    let tools = proxy.request(2, "tools/list", json!({})).await?;
    assert_server_info("tools/list", &tools["result"]);
    assert!(
        tools["result"]["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|tool| tool["name"] == "search")),
        "tools/list names search: {tools}"
    );
    search(&mut proxy, 3, search_arguments, |answer| {
        let result = answer
            .get("result")
            .ok_or_else(|| format!("tools/call answered no result: {answer}"))?;
        assert_server_info("tools/call", result);
        Ok(result)
    })
    .await?;

    proxy.close().await?;
    failure_window.passed();
    Ok(())
}
