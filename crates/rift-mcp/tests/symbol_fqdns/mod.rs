//! Local declarations answer symbol reads with their original source.

use crate::workspace_client;
use crate::workspace_client::{
    TestResult, call_retrying_acceptance, captured_seed, served_workspace, tool_request,
};
use serde_json::json;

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
        (
            "pkg/bad.py",
            "def valid_beacon():\n    pass\ndef broken(: pass\n",
            "valid_beacon",
        ),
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
        let symbol =
            call_retrying_acceptance(&client, tool_request("symbols", &json!({"fqdn": id})))
                .await?;
        let symbol = &symbol["symbols"][0];
        assert_eq!(symbol["symbol"]["name"], name, "{symbol}");
        assert_eq!(symbol["symbol"]["fqdn"], id, "{symbol}");
        let contributions =
            call_retrying_acceptance(&client, tool_request("symbols", &json!({"fqdn": id})))
                .await?;
        let contributions = &contributions["symbols"][0];
        assert_eq!(contributions["symbol"]["fqdn"], id, "{contributions}");
        assert_eq!(contributions["pagination"]["total"], 1, "{contributions}");
        let declarations = contributions["declarations"]
            .as_array()
            .ok_or("declarations")?;
        assert_eq!(declarations.len(), 1, "{contributions}");
        let elements =
            workspace_client::syntax_rows(&client, &id, contributions["revision"].as_str()).await?;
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
