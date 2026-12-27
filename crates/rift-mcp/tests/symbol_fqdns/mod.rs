//! Local declarations answer symbol reads with their original source.

use crate::workspace_client;
use crate::workspace_client::{
    TestResult, call_retrying_acceptance, captured_seed, served_workspace, tool_request,
};
use serde_json::json;

#[tokio::test]
async fn main_only_rust_symbols_answer_search_symbols_edges_and_flows() -> TestResult {
    let (_directory, client, task) = served_workspace(
        &[
            (
                "Cargo.toml",
                "[package]\nname='example-project'\nversion='0.1.0'\nedition='2024'\n",
            ),
            (
                "src/main.rs",
                "fn main() { print_root(); }\nfn print_root() {}\n",
            ),
        ],
        None,
    )
    .await?;
    let request = json!({
        "query": "SELECT ?symbol ?name { ?symbol a :Symbol; :name ?name } ORDER BY ?name",
    });
    // served_workspace waits for search readiness; keep the full response to check text.
    let search = client.call_tool(tool_request("search", &request)).await?;
    assert_eq!(search.is_error, Some(false), "{search:?}");
    let answer = search.structured_content.as_ref().ok_or("search answer")?;
    let rows = workspace_client::query::rows(answer)?;
    let symbols = rows
        .iter()
        .map(|row| {
            Ok((
                workspace_client::query::iri(row, "symbol")?,
                workspace_client::query::literal(row, "name")?,
            ))
        })
        .collect::<TestResult<Vec<_>>>()?;
    let main = "rift://symbol/rust/example_project#main";
    let print_root = "rift://symbol/rust/example_project#print_root";
    let text = search
        .content
        .first()
        .and_then(rmcp::model::ContentBlock::as_text)
        .ok_or("search text")?;
    for (address, name) in [(main, "main"), (print_root, "print_root")] {
        assert!(symbols.contains(&(address, name)), "{answer}");
        assert!(
            text.text.lines().any(|row| {
                row.contains(&format!("<{address}>")) && row.contains(&format!("\"{name}\""))
            }),
            "{}",
            text.text
        );
        let request = workspace_client::symbol_request(address)?;
        let symbol = call_retrying_acceptance(&client, tool_request("symbols", &request)).await?;
        assert_eq!(symbol["symbols"][0]["symbol"], address, "{symbol}");
        assert_eq!(symbol["symbols"][0]["name"], name, "{symbol}");
    }
    for (address, direction) in [(main, "out"), (print_root, "in")] {
        let request = json!({"symbol": address, "direction": direction});
        let edges = call_retrying_acceptance(&client, tool_request("edges", &request)).await?;
        assert_eq!(edges["symbols"][0]["symbol"], address, "{edges}");
        let entries = edges["symbols"][0]["edges"][direction]["items"]
            .as_array()
            .ok_or("symbol edges")?;
        let other = if direction == "out" { print_root } else { main };
        assert!(
            entries
                .iter()
                .any(|edge| edge["symbol"] == other && edge["kind"] == "calls"),
            "{edges}"
        );
    }
    let request = json!({"from": main, "to": print_root});
    let flows = call_retrying_acceptance(&client, tool_request("flows", &request)).await?;
    assert_eq!(
        flows["flows"],
        json!([{"steps": [
            {"symbol": main, "path": "src/main.rs", "line": 1},
            {"symbol": print_root, "kind": "calls", "path": "src/main.rs", "line": 2}
        ]}]),
        "{flows}"
    );
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn local_symbol_fqdns_answer_reads_for_each_language() -> TestResult {
    let cases = [
        (
            "main.ts",
            "export function typescript_beacon(): number { return 1; }",
            "typescript_beacon",
        ),
        (
            "main.tsx",
            "export function tsx_beacon() { return <main />; }",
            "tsx_beacon",
        ),
        (
            "main.js",
            "export function javascript_beacon() { return 1; }",
            "javascript_beacon",
        ),
        (
            "src/pkg/main.py",
            "def python_beacon():\n    return 1\n",
            "python_beacon",
        ),
        (
            "README.md",
            "# Markdown beacon\n\nText.\n",
            "Markdown beacon",
        ),
        ("settings.json", "{\"json_beacon\": 1}", "json_beacon"),
        ("settings.yaml", "yaml_beacon: 1\n", "yaml_beacon"),
        ("settings.toml", "toml_beacon = 1\n", "toml_beacon"),
        ("src/lib.rs", "pub fn rust_beacon() {}", "rust_beacon"),
    ];
    let mut files = cases
        .iter()
        .map(|(path, text, _)| (*path, *text))
        .collect::<Vec<_>>();
    files.push(("Cargo.toml", "[package]\nname='beacon'\nversion='1.0.0'\n"));
    files.push((
        "pyproject.toml",
        "[build-system]\nrequires=['hatchling']\nbuild-backend='hatchling.build'\n",
    ));
    let (_directory, client, task) = served_workspace(&files, None).await?;
    for (path, source, name) in cases {
        let id = captured_seed(&client, name, path).await?;
        let request = workspace_client::symbol_source_request(
            &id,
            &rift_protocol::identity::SymbolNamespace::Local,
            path,
        )
        .map_err(|error| format!("{path} ({id}): {error}"))?;
        let logical = request["symbol"].clone();
        let symbol = call_retrying_acceptance(&client, tool_request("symbols", &request))
            .await
            .map_err(|error| format!("{path} ({id}): {error}"))?;
        let entry = &symbol["symbols"][0];
        assert_eq!(entry["name"], name, "{symbol}");
        assert_eq!(entry["symbol"], logical, "{symbol}");
        assert_eq!(
            entry["sources"].as_array().map(Vec::len),
            Some(1),
            "{symbol}"
        );
        let elements = workspace_client::syntax_rows(&client, &id, None)
            .await
            .map_err(|error| format!("{path} syntax: {error}"))?;
        assert!(
            elements.iter().any(|element| element["source"]["value"]
                .as_str()
                .is_some_and(|text| source.contains(text) && text.contains(name))),
            "{elements:?}"
        );
    }
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn malformed_python_source_leaves_the_valid_declarations_readable() -> TestResult {
    let (_directory, client, task) = served_workspace(
        &[
            ("src/pkg/main.py", "def python_beacon():\n    return 1\n"),
            (
                "pkg/bad.py",
                "def valid_beacon():\n    pass\ndef broken(: pass\n",
            ),
            (
                "pyproject.toml",
                "[build-system]\nrequires=['hatchling']\nbuild-backend='hatchling.build'\n",
            ),
        ],
        None,
    )
    .await?;
    let path = "src/pkg/main.py";
    let id = captured_seed(&client, "python_beacon", path).await?;
    let request = workspace_client::symbol_source_request(
        &id,
        &rift_protocol::identity::SymbolNamespace::Local,
        path,
    )?;
    let symbol = call_retrying_acceptance(&client, tool_request("symbols", &request)).await?;
    let entry = &symbol["symbols"][0];
    assert_eq!(entry["name"], "python_beacon", "{symbol}");
    assert_eq!(entry["sources"][0]["path"], path, "{symbol}");
    let mut past_end = request.clone();
    past_end["page"] = serde_json::json!(2);
    let past_end = call_retrying_acceptance(&client, tool_request("symbols", &past_end)).await?;
    let entry = &past_end["symbols"][0];
    assert_eq!(entry["sources"], serde_json::json!([]), "{past_end}");
    assert_eq!(entry["page"], 2, "{past_end}");
    assert_eq!(entry["pages"], 1, "{past_end}");
    let elements = workspace_client::syntax_rows(&client, &id, None).await?;
    assert!(
        elements.iter().any(|element| element["source"]["value"]
            .as_str()
            .is_some_and(|text| text.contains("python_beacon"))),
        "{elements:?}"
    );
    let absent = id.replace("python_beacon", "python_becon");
    let mut request = workspace_client::symbol_request(&absent)?;
    let missing = client.call_tool(tool_request("symbols", &request)).await?;
    assert_eq!(missing.is_error, Some(false), "{missing:?}");
    let text = missing
        .content
        .first()
        .and_then(rmcp::model::ContentBlock::as_text)
        .ok_or("symbols text")?;
    let sentence = format!("{absent} does not exist. Closest:");
    assert!(text.text.starts_with(&sentence), "{}", text.text);
    assert!(text.text.lines().any(|line| line == id), "{}", text.text);
    request["symbol"] = json!([absent, id]);
    let both = call_retrying_acceptance(&client, tool_request("symbols", &request)).await?;
    assert_eq!(both["symbols"][0]["symbol"], absent, "{both}");
    assert_eq!(both["symbols"][0]["sources"], json!([]), "{both}");
    assert_eq!(both["symbols"][1]["name"], "python_beacon", "{both}");
    assert_eq!(both["symbols"][1]["sources"][0]["path"], path, "{both}");
    let query = rift_protocol::query::QueryParams {
        context: rift_protocol::identity::SymbolNamespace::Local,
        query: format!("SELECT ?element {{ ?element a :SyntaxElement; :of <{absent}> }}"),
        ..Default::default()
    };
    let rows = workspace_client::query_after_population(&client, &query).await?;
    assert_eq!(
        rows,
        json!({"outcome": "unavailable", "reason": "no_results_found"})
    );
    client.cancel().await?;
    task.await?;
    Ok(())
}
