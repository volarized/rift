//! Additional source languages reach workspace reads with original source bytes.

#[path = "symbol_fqdns/mod.rs"]
mod symbol_fqdns;
use crate::workspace_client;

use serde_json::{Value, json};
use workspace_client::{
    TestResult, call_retrying_acceptance, search_after_population, served_relative_workspace,
    tool_request,
};

type Client = rmcp::service::RunningService<rmcp::RoleClient, ()>;

struct SourceCase {
    path: &'static str,
    text: &'static str,
    language: &'static str,
    symbol: Option<&'static str>,
}

const SOURCE_CASES: &[SourceCase] = &[
    SourceCase {
        path: "plain.html",
        text: "<!-- 灯 --><main><script>function html_beacon() { return 1; }</script></main>",
        language: "html",
        symbol: Some("html_beacon"),
    },
    SourceCase {
        path: "plain.css",
        text: "/* 灯 */ .css_beacon { --color: blue; color: var(--color); }",
        language: "css",
        symbol: Some(".css_beacon"),
    },
    SourceCase {
        path: "panel.vue",
        text: "<template><main>灯</main></template><script lang=\"ts\">export function vue_beacon(): number { return 1; }</script>",
        language: "vue",
        symbol: Some("vue_beacon"),
    },
    SourceCase {
        path: "panel.svelte",
        text: "<script lang=\"ts\">export function svelte_beacon(): number { return 1; }</script><main>灯</main>",
        language: "svelte",
        symbol: Some("svelte_beacon"),
    },
    SourceCase {
        path: "client.c",
        text: "/* 灯 */ int c_beacon(void) { return 1; }",
        language: "c",
        symbol: Some("c_beacon"),
    },
    SourceCase {
        path: "default.h",
        text: "/* 灯 */ int header_beacon(void);",
        language: "c",
        symbol: Some("header_beacon"),
    },
    SourceCase {
        path: "client.cpp",
        text: "// 灯\nnamespace client { class CppBeacon {}; }",
        language: "cpp",
        symbol: Some("CppBeacon"),
    },
    SourceCase {
        path: "client.hpp",
        text: "// 灯\nclass HeaderBeacon {};",
        language: "cpp",
        symbol: Some("HeaderBeacon"),
    },
    SourceCase {
        path: "override.h",
        text: "// 灯\nnamespace client { class OverrideBeacon {}; }",
        language: "cpp",
        symbol: Some("OverrideBeacon"),
    },
    SourceCase {
        path: "client.pyx",
        text: "# 灯\ninclude \"base.pxi\"\ncdef class CythonBeacon:\n    cpdef int open(self):\n        return 1\n",
        language: "cython",
        symbol: Some("CythonBeacon"),
    },
    SourceCase {
        path: "client.pxd",
        text: "# 灯\ncdef int cython_beacon(int port)\n",
        language: "cython",
        symbol: Some("cython_beacon"),
    },
    SourceCase {
        path: "base.pxi",
        text: "# 灯\ncdef int cython_port = 8080\n",
        language: "cython",
        symbol: Some("cython_port"),
    },
    SourceCase {
        path: "settings.jsonc",
        text: "// 灯 beacon\n{\"port\":8080}",
        language: "jsonc",
        symbol: None,
    },
    SourceCase {
        path: "component.html",
        text: "@if (ready) { <main>灯 {{ angular_beacon | uppercase }}</main> }",
        language: "html:angular",
        symbol: None,
    },
];

const CONFIGURATION: &str = "\
[languages.c]\nexclude = [\"override.h\"]\n\
[languages.cpp]\ninclude = [\"**/*.cpp\", \"**/*.hpp\", \"override.h\"]\n\
[languages.html]\nexclude = [\"component.html\"]\n\
[languages.\"html:angular\"]\ninclude = [\"component.html\"]\n";

#[tokio::test]
async fn workspace_discovers_native_web_and_explicit_template_languages() -> TestResult {
    let mut files: Vec<_> = SOURCE_CASES
        .iter()
        .map(|case| (case.path, case.text))
        .collect();
    files.push(("unknown.beacon", "unsupported_beacon 灯"));
    let (_directory, client, server_task) =
        served_relative_workspace(&files, Some(CONFIGURATION.to_owned())).await?;
    for case in SOURCE_CASES {
        assert_workspace_search(&client, case).await?;
        if let Some(name) = case.symbol {
            assert_workspace_symbol(&client, case, name).await?;
        }
    }
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

async fn assert_workspace_search(client: &Client, case: &SourceCase) -> TestResult {
    let output = search_after_population(
        client,
        &json!({
            "pattern":"灯", "target":"file", "paths":{"include":[case.path]},
            "include":{"source": true},
        }),
    )
    .await?;
    let hits = output["results"].as_array().ok_or("search results")?;
    let hit = hits
        .iter()
        .find(|hit| hit["path"] == case.path)
        .ok_or_else(|| format!("{} missing from search: {output}", case.path))?;
    assert!(
        hit["source"]
            .as_str()
            .is_some_and(|source| source.contains('灯'))
    );
    Ok(())
}

async fn assert_workspace_symbol(client: &Client, case: &SourceCase, name: &str) -> TestResult {
    let output = search_after_population(
        client,
        &json!({
            "query":name, "target":"symbol", "paths":{"include":[case.path]},
            "include":{"source": true},
        }),
    )
    .await?;
    let results = output["results"]
        .as_array()
        .ok_or("symbol search results")?;
    let matching = results
        .iter()
        .filter(|hit| hit["path"] == case.path && hit["hit"]["symbol"]["name"] == name)
        .collect::<Vec<_>>();
    assert_eq!(matching.len(), 1, "{name} physical declaration: {output}");
    let hit = matching[0];
    let symbol = &hit["hit"]["symbol"];
    assert!(
        symbol["fqdn"].is_null(),
        "fixture has no captured namespace context: {hit}"
    );
    assert_eq!(symbol["language"], case.language, "{hit}");
    if case.path == "default.h" {
        assert_eq!(symbol["kind"], "function", "C function prototype: {hit}");
    }
    let start = usize::try_from(hit["range"]["start"].as_u64().ok_or("range start")?)?;
    let end = usize::try_from(hit["range"]["end"].as_u64().ok_or("range end")?)?;
    assert_eq!(hit["source"], Value::from(&case.text[start..end]));
    let search = search_after_population(
        client,
        &json!({
            "query":name, "target":"symbol", "paths":{"include":[case.path]},
        }),
    )
    .await?;
    let results = search["results"]
        .as_array()
        .ok_or("symbol search results")?;
    assert!(
        results.iter().any(|result| {
            result["path"] == case.path
                && result["hit"]["symbol"]["name"] == name
                && result["hit"]["symbol"]["fqdn"] == symbol["fqdn"]
                && result["range"] == hit["range"]
        }),
        "{name} declaration missing from search: {search}"
    );
    Ok(())
}

#[tokio::test]
async fn syntax_elements_match_candidate_source_pages_and_refuse_another_selector() -> TestResult {
    use workspace_client::served_workspace;

    let (_directory, client, task) = served_workspace(
        &[
            (
                "package.json",
                r#"{"name":"beacon","version":"1.0.0","main":"index.js","types":"index.d.ts"}"#,
            ),
            ("index.js", "export function open(path) {}\n"),
            (
                "index.d.ts",
                concat!(
                    "export declare function open(path: string): void;\n",
                    "export declare function open(path: number): void;\n",
                    "export declare function open(path: boolean): void;\n",
                    "export declare function open(path: bigint): void;\n",
                    "export declare function open(path: symbol): void;\n",
                ),
            ),
        ],
        None,
    )
    .await?;
    let id = "rift://symbol/local/~/javascript/beacon#open";
    let symbol = workspace_client::symbol_request(id)?["fqdn"].clone();
    let read = call_retrying_acceptance(
        &client,
        tool_request("symbols", &json!({"fqdn":symbol,"max_results":4})),
    )
    .await?;
    let revision = &read["revision"];
    let first = &read["symbols"][0];
    let next = call_retrying_acceptance(
        &client,
        tool_request(
            "symbols",
            &json!({"fqdn":symbol, "page":2, "max_results":4, "revision":revision}),
        ),
    )
    .await?;
    let next = &next["symbols"][0];
    assert_eq!(
        first["pagination"],
        json!({"page":1,"pages":2,"max_results":4,"total":6}),
        "{first}"
    );
    assert_eq!(
        next["pagination"],
        json!({"page":2,"pages":2,"max_results":4,"total":6}),
        "{next}"
    );
    assert_eq!(
        (
            first["candidates"].as_array().map(Vec::len),
            next["candidates"].as_array().map(Vec::len)
        ),
        (Some(1), Some(1)),
        "one candidate continues over both source pages"
    );
    assert_eq!(
        first["candidates"][0]["symbol"],
        next["candidates"][0]["symbol"]
    );
    let syntax = workspace_client::syntax_rows(&client, id, revision.as_str()).await?;
    let (head, tail) = (
        syntax_source_spans(&first["candidates"][0], &syntax)?,
        syntax_source_spans(&next["candidates"][0], &syntax)?,
    );
    assert_eq!((head.len(), tail.len()), (4, 2));
    let contributions = head.into_iter().chain(tail).collect::<Vec<_>>();
    assert!(
        contributions.windows(2).all(|pair| pair[0] < pair[1]),
        "source pages continue without overlap: {contributions:?}"
    );
    assert_eq!(
        contributions
            .first()
            .map(|(unit, start)| (unit.as_str(), *start)),
        Some(("index.d.ts", "export declare ".len() as u64))
    );
    assert_eq!(
        contributions.last().map(|(unit, _)| unit.as_str()),
        Some("index.js")
    );
    let refused = client
        .call_tool(tool_request(
            "symbols",
            &json!({"fqdn":symbol, "max_results":4,"revision":revision, "syntax":true}),
        ))
        .await?;
    assert_eq!(refused.is_error, Some(true), "{refused:?}");
    let refused = client
        .call_tool(tool_request(
            "symbols",
            &json!({"path":"index.js", "position":17, "max_results":4,"revision":revision}),
        ))
        .await?;
    assert_eq!(refused.is_error, Some(true), "{refused:?}");
    client.cancel().await?;
    task.await?;
    Ok(())
}

/// The path and start of each source of `candidate`, each matched to the syntax root that
/// starts and ends at its range.
fn syntax_source_spans(candidate: &Value, syntax: &[Value]) -> TestResult<Vec<(String, u64)>> {
    candidate["sources"]
        .as_array()
        .ok_or("candidate sources")?
        .iter()
        .map(|source| {
            let uri = rift_protocol::identity::SourceAddress::parse(
                source["uri"].as_str().ok_or("source address")?,
            )?;
            let rift_protocol::identity::SourceTarget::Path(path) = uri.target() else {
                return Err("a file source".into());
            };
            let range = uri.range().ok_or("source range")?;
            let root = syntax
                .iter()
                .find(|row| {
                    row["index"]["value"] == "0"
                        && row["unit"]["value"]
                            .as_str()
                            .and_then(|unit| {
                                rift_protocol::identity::SourceAddress::parse(unit).ok()
                            })
                            .is_some_and(|unit| unit.local_path() == Some(path.as_str()))
                        && row["start"]["value"]
                            .as_str()
                            .and_then(|value| value.parse::<u64>().ok())
                            == Some(range.start)
                })
                .ok_or("each source retains its syntax root")?;
            assert_eq!(
                root["end"]["value"]
                    .as_str()
                    .and_then(|value| value.parse::<u64>().ok()),
                Some(range.end)
            );
            Ok((path.clone(), range.start))
        })
        .collect()
}
