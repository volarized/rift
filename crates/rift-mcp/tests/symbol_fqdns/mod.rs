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
        let request = workspace_client::symbol_source_request(&id, path)
            .map_err(|error| format!("{path} ({id}): {error}"))?;
        let logical = request["fqdn"].clone();
        let symbol = call_retrying_acceptance(&client, tool_request("symbols", &request)).await?;
        let candidate = &symbol["symbols"][0]["candidates"][0];
        assert_eq!(candidate["symbol"]["name"], name, "{symbol}");
        assert_eq!(candidate["symbol"]["fqdn"], logical, "{symbol}");
        assert_eq!(
            candidate["sources"].as_array().map(Vec::len),
            Some(1),
            "{symbol}"
        );
        let elements =
            workspace_client::syntax_rows(&client, &id, symbol["revision"].as_str()).await?;
        assert!(
            elements.iter().any(|element| element["source"]["value"]
                .as_str()
                .is_some_and(|text| source.contains(text) && text.contains(name))),
            "{elements:?}"
        );
    }
    client.cancel().await?;
    task.await?;
    let (_directory, client, task) = served_workspace(
        &[(
            "pkg/bad.py",
            "def valid_beacon():\n    pass\ndef broken(: pass\n",
        )],
        None,
    )
    .await?;
    let id = captured_seed(&client, "valid_beacon", "pkg/bad.py").await?;
    let request = workspace_client::symbol_source_request(&id, "pkg/bad.py")?;
    let answer = call_retrying_acceptance(&client, tool_request("symbols", &request)).await?;
    assert_eq!(
        answer["symbols"][0]["outcome"], "unavailable",
        "a malformed source cannot establish the candidate set: {answer}"
    );
    client.cancel().await?;
    task.await?;
    Ok(())
}
