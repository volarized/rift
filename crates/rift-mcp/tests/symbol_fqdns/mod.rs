//! Local declarations answer symbol reads with their original source.

use crate::workspace_client;
use crate::workspace_client::{
    TestResult, call_retrying_acceptance, captured_seed, served_workspace, tool_request,
};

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
        let elements = workspace_client::syntax_rows(&client, &id, None).await?;
        assert!(
            elements.iter().any(|element| element["source"]["value"]
                .as_str()
                .is_some_and(|text| source.contains(text) && text.contains(name))),
            "{elements:?}"
        );
        // Document keys are file-scoped and carry no public symbol address.
        if [".md", ".json", ".yaml", ".toml"]
            .iter()
            .any(|suffix| path.ends_with(suffix))
        {
            continue;
        }
        let request = workspace_client::symbol_request(&id)?;
        let read = call_retrying_acceptance(&client, tool_request("symbols", &request)).await?;
        let symbol = &read["symbols"][0];
        assert_eq!(symbol["fqdn"], request["fqdn"], "{symbol}");
        assert_eq!(symbol["pagination"]["total"], 1, "{symbol}");
        // The broken Python file leaves Python coverage incomplete: found Python
        // candidates still answer, marked that others may exist.
        let python = std::path::Path::new(path)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("py"));
        let coverage = if python {
            serde_json::json!("incomplete")
        } else {
            serde_json::Value::Null
        };
        assert_eq!(symbol["coverage"], coverage, "{symbol}");
        let candidate = &symbol["candidates"][0];
        assert_eq!(candidate["symbol"]["name"], name, "{symbol}");
        assert_eq!(candidate["symbol"]["fqdn"], request["fqdn"], "{symbol}");
        assert_eq!(
            candidate["sources"].as_array().map(Vec::len),
            Some(1),
            "{symbol}"
        );
    }
    client.cancel().await?;
    task.await?;
    Ok(())
}
