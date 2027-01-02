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
    symbol: Option<(&'static str, &'static str)>,
}

const SOURCE_CASES: &[SourceCase] = &[
    SourceCase {
        path: "plain.html",
        text: "<!-- 灯 --><main><script>function html_beacon() { return 1; }</script></main>",
        language: "html",
        symbol: Some(("html_beacon", "html_beacon")),
    },
    SourceCase {
        path: "plain.css",
        text: "/* 灯 */ .css_beacon { --color: blue; color: var(--color); }",
        language: "css",
        symbol: Some((".css_beacon", ".css_beacon")),
    },
    SourceCase {
        path: "panel.vue",
        text: "<template><main>灯</main></template><script lang=\"ts\">export function vue_beacon(): number { return 1; }</script>",
        language: "vue",
        symbol: Some(("vue_beacon", "vue_beacon")),
    },
    SourceCase {
        path: "panel.svelte",
        text: "<script lang=\"ts\">export function svelte_beacon(): number { return 1; }</script><main>灯</main>",
        language: "svelte",
        symbol: Some(("svelte_beacon", "%3Cinstance%3E.svelte_beacon")),
    },
    SourceCase {
        path: "client.c",
        text: "/* 灯 */ int c_beacon(void) { return 1; }",
        language: "c",
        symbol: Some(("c_beacon", "c_beacon")),
    },
    SourceCase {
        path: "default.h",
        text: "/* 灯 */ int header_beacon(void);",
        language: "c",
        symbol: Some(("header_beacon", "header_beacon")),
    },
    SourceCase {
        path: "client.cpp",
        text: "// 灯\nnamespace client { class CppBeacon {}; }",
        language: "cpp",
        symbol: Some(("CppBeacon", "client/CppBeacon")),
    },
    SourceCase {
        path: "client.hpp",
        text: "// 灯\nclass HeaderBeacon {};",
        language: "cpp",
        symbol: Some(("HeaderBeacon", "HeaderBeacon")),
    },
    SourceCase {
        path: "override.h",
        text: "// 灯\nnamespace client { class OverrideBeacon {}; }",
        language: "cpp",
        symbol: Some(("OverrideBeacon", "client/OverrideBeacon")),
    },
    SourceCase {
        path: "client.pyx",
        text: "# 灯\ninclude \"base.pxi\"\ncdef class CythonBeacon:\n    cpdef int open(self):\n        return 1\n",
        language: "cython",
        symbol: Some(("CythonBeacon", "CythonBeacon")),
    },
    SourceCase {
        path: "client.pxd",
        text: "# 灯\ncdef int cython_beacon(int port)\n",
        language: "cython",
        symbol: Some(("cython_beacon", "cython_beacon")),
    },
    SourceCase {
        path: "base.pxi",
        text: "# 灯\ncdef int cython_port = 8080\n",
        language: "cython",
        symbol: Some(("cython_port", "cython_port")),
    },
    SourceCase {
        path: "settings.jsonc",
        text: "// 灯 beacon\n{\"port\":8080}",
        language: "jsonc",
        symbol: Some(("port", "port")),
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

/// A configured language without built-in syntax reports what the tools can read.
#[tokio::test]
async fn configured_go_reports_text_reads_and_map_counts() -> TestResult {
    use workspace_client::{await_workspace_ready, failed_call, resource_json, resource_text};
    let go = "package main\nfunc helper() {}\n";
    let (_directory, client, server) = served_relative_workspace(
        &[("main.go", go), ("leaf.go", go), ("main.py", "def helper():\n    return 1\n")],
        Some("[languages.go]\ninclude = ['**/*.go']\nlsp = 'gopls'\n[lsp.gopls]\ncommand = ['gopls']\n".to_owned()),
    ).await?;
    await_workspace_ready(&client).await?;
    let expected = "Rift reads go files as text only because no syntax provider is available for this language; use search for their text, or sources with the address of a file";
    let symbol = "rift://symbol/go/main.go#helper";
    let source = "rift://source?namespace=local&path=main.go";
    for (tool, arguments) in [
        ("symbols", json!({"symbol": symbol})),
        ("edges", json!({"symbol": symbol})),
        ("flows", json!({"from": symbol, "to": symbol})),
        ("flows", json!({"from": source, "to": source})),
    ] {
        let failure = failed_call(client.call_tool(tool_request(tool, &arguments)).await)?;
        assert_eq!(failure.message, expected, "{tool}: {failure:?}");
        assert_eq!(
            failure.code,
            rift_protocol::error::ErrorCode::CapabilityUnavailable
        );
    }
    let sources =
        call_retrying_acceptance(&client, tool_request("sources", &json!({"source": source})))
            .await?;
    assert_eq!(sources["sources"][0]["path"], "main.go");
    assert_eq!(sources["sources"][0]["text"], go.trim_end());
    let search = search_after_population(
        &client,
        &json!({
            "pattern": "helper", "target": "file", "paths": {"include": ["main.go"]}
        }),
    )
    .await?;
    assert_eq!(search["results"][0]["path"], "main.go", "{search}");
    let python = call_retrying_acceptance(
        &client,
        tool_request(
            "symbols",
            &json!({
                "symbol": "rift://symbol/python/main#helper"
            }),
        ),
    )
    .await?;
    assert_eq!(python["symbols"][0]["name"], "helper", "{python}");
    assert_eq!(
        python["symbols"][0]["sources"][0]["path"], "main.py",
        "{python}"
    );
    let map = client
        .read_resource(rmcp::model::ReadResourceRequestParams::new("rift://map"))
        .await?;
    let text = resource_text(&map, "rift://map")?;
    assert!(text.contains("go: 2 files | 0 symbols"), "{text}");
    assert!(text.contains(expected), "{text}");
    let body = resource_json(&map, "rift://map")?;
    let go = body["languages"]
        .as_array()
        .ok_or("languages")?
        .iter()
        .find(|entry| entry["language"] == "go")
        .ok_or("Go map entry")?;
    assert_eq!(go["files"], 2);
    client.cancel().await?;
    server.await?;
    Ok(())
}

/// An address of a text-only language takes no answer from the other addresses of its call.
#[tokio::test]
async fn text_only_address_keeps_the_other_answers_of_its_call() -> TestResult {
    let (_directory, client, server) = served_relative_workspace(
        &[
            ("main.go", "package main\nfunc helper() {}\n"),
            ("main.py", "def helper():\n    return 1\n"),
        ],
        Some("[languages.go]\ninclude = ['**/*.go']\n".to_owned()),
    )
    .await?;
    workspace_client::await_workspace_ready(&client).await?;
    let python = "rift://symbol/python/main#helper";
    let go = "rift://symbol/go/main.go#helper";
    for tool in ["symbols", "edges"] {
        let alone =
            call_retrying_acceptance(&client, tool_request(tool, &json!({"symbol": python})))
                .await?;
        assert!(alone["symbols"][0]["closest"].is_null(), "{tool}: {alone}");
        for (addresses, place) in [([python, go], 0), ([go, python], 1)] {
            let mixed = call_retrying_acceptance(
                &client,
                tool_request(tool, &json!({"symbol": addresses})),
            )
            .await?;
            assert_eq!(mixed["symbols"][place], alone["symbols"][0], "{tool}");
            assert_eq!(
                mixed["warnings"][0]["code"], "capability_unavailable",
                "{mixed}"
            );
            assert!(
                mixed["warnings"][0]["detail"]
                    .as_str()
                    .is_some_and(|text| text.contains("no syntax provider")),
                "{mixed}"
            );
            let missing = &mixed["symbols"][1 - place];
            assert_eq!(missing["symbol"], go, "{tool}: {mixed}");
            assert!(missing["closest"].is_array(), "{tool}: {mixed}");
        }
    }
    client.cancel().await?;
    server.await?;
    Ok(())
}

#[tokio::test]
async fn a_c_hit_joins_its_declaration_and_answers_edges() -> TestResult {
    let (_directory, client, task) = workspace_client::served_workspace(
        &[
            ("a.c", "int ctop(void) { return 1; }\n"),
            ("a.cpp", "int ctop() { return 2; }\n"),
        ],
        None,
    )
    .await?;
    let request = json!({
        "query": "SELECT ?s ?p { SERVICE :search { ?h :query 'ctop'; :target 'symbol'; :symbol ?s; :path ?p } ?s :name 'ctop' } ORDER BY ?p"
    });
    let answer = call_retrying_acceptance(&client, tool_request("search", &request)).await?;
    let rows = workspace_client::query::rows(&answer)?;
    assert_eq!(rows.len(), 2, "{answer}");
    for (row, path, address) in [
        (&rows[0], "a.c", "rift://symbol/c/a.c#ctop"),
        (&rows[1], "a.cpp", "rift://symbol/cpp/a.cpp#ctop"),
    ] {
        assert_eq!(workspace_client::query::literal(row, "p")?, path);
        assert_eq!(workspace_client::query::iri(row, "s")?, address);
        let request = json!({"symbol": address, "direction": "out"});
        let answer = call_retrying_acceptance(&client, tool_request("edges", &request)).await?;
        let entry = &answer["symbols"][0];
        assert_eq!(entry["symbol"], address, "{answer}");
        assert!(entry["closest"].is_null(), "{answer}");
        assert_eq!(entry["edges"]["out"]["items"], json!([]), "{answer}");
    }
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn distinct_c_names_and_html_ids_survive_ranked_search() -> TestResult {
    let (_directory, client, task) = workspace_client::served_workspace(
        &[
            ("client.c", "struct item { int value; }; int item;"),
            (
                "page.html",
                r#"<h1 id="first">One</h1><h1 id="second">Two</h1><h1 class="plain">Three</h1>"#,
            ),
        ],
        None,
    )
    .await?;
    for (path, name, addresses) in [
        (
            "client.c",
            "item",
            vec![
                Some("rift://symbol/c/client.c#item"),
                Some("rift://symbol/c/client.c#item%23tag"),
            ],
        ),
        (
            "page.html",
            "h1",
            vec![
                None,
                Some("rift://symbol/html/page.html#h1%23first"),
                Some("rift://symbol/html/page.html#h1%23second"),
            ],
        ),
        ("page.html", "class", vec![None]),
    ] {
        let answer = search_after_population(
            &client,
            &json!({
                "query": name, "target":"symbol", "paths":{"include":[path]}
            }),
        )
        .await?;
        let mut hits = answer["results"]
            .as_array()
            .ok_or("search results")?
            .iter()
            .map(|hit| &hit["hit"]["symbol"])
            .filter(|symbol| symbol["name"] == name)
            .map(|symbol| symbol["fqdn"].as_str())
            .collect::<Vec<_>>();
        hits.sort_unstable();
        assert_eq!(hits, addresses, "{answer}");
    }
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn repeated_selectors_and_qualified_definitions_keep_all_sources() -> TestResult {
    let (_directory, client, task) = workspace_client::served_workspace(&[
        ("client.cpp", "struct Widget { int beam(); };\nint Widget::beam() { return 1; }\nint beam() { return 2; }"),
        ("style.css", ".panel /* old */ .title {\n color: red;\n}\n.panel .title { color: blue; }\n.panel > .title { color: green; }"),
    ], None).await?;
    for (address, count) in [
        ("rift://symbol/cpp/client.cpp#Widget/beam", 2),
        ("rift://symbol/cpp/client.cpp#beam", 1),
        ("rift://symbol/css/style.css#.panel%20.title", 2),
        (
            "rift://symbol/css/style.css#.panel%20.title%20%3E%20color",
            2,
        ),
        ("rift://symbol/css/style.css#.panel%3E.title", 1),
    ] {
        let request = workspace_client::symbol_request(address)?;
        let read = call_retrying_acceptance(&client, tool_request("symbols", &request)).await?;
        let entry = &read["symbols"][0];
        assert_eq!(entry["symbol"], address, "{read}");
        assert_eq!(
            entry["sources"].as_array().map(Vec::len),
            Some(count),
            "{read}"
        );
    }
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn indexed_components_with_and_without_scripts_agree_across_reads() -> TestResult {
    let files = [
        ("ui/Panel.vue", "<template><p>Title</p></template>"),
        ("ui/Panel.svelte", "<p>Title</p>"),
        ("src/Panel.vue", "<script>function label() {}</script>"),
        ("src/Panel.svelte", "<script>function label() {}</script>"),
    ];
    let (_directory, client, task) = workspace_client::served_workspace(&files, None).await?;
    let request = json!({
        "query": "SELECT ?symbol ?name { ?symbol a :Symbol; :kind 'module'; :name ?name }"
    });
    let answer = call_retrying_acceptance(&client, tool_request("search", &request)).await?;
    let rows = workspace_client::query::rows(&answer)?;
    for ((path, text), language) in files.into_iter().zip(["vue", "svelte", "vue", "svelte"]) {
        let address = format!("rift://symbol/{language}/{path}");
        assert!(
            rows.iter().any(|row| {
                workspace_client::query::iri(row, "symbol").ok() == Some(address.as_str())
                    && workspace_client::query::literal(row, "name").ok() == Some(path)
            }),
            "{answer}"
        );
        let named = json!({
            "query": format!("SELECT ?symbol {{ ?symbol a :Symbol; :kind 'module'; :name '{path}' }}")
        });
        let named = call_retrying_acceptance(&client, tool_request("search", &named)).await?;
        let selected = workspace_client::query::rows(&named)?;
        assert_eq!(selected.len(), 1, "{named}");
        assert_eq!(
            workspace_client::query::iri(&selected[0], "symbol")?,
            address
        );

        let search = search_after_population(
            &client,
            &json!({
                "query": "Panel", "target":"symbol", "paths":{"include":[path]}
            }),
        )
        .await?;
        let results = search["results"].as_array().ok_or("component search")?;
        assert_eq!(results.len(), 1, "{search}");
        let symbol = &results[0]["hit"]["symbol"];
        assert_eq!(symbol["name"], path, "{search}");
        assert_eq!(symbol["fqdn"], address, "{search}");
        assert_eq!(symbol["kind"], "module", "{search}");
        let request = workspace_client::symbol_request(&address)?;
        let read = call_retrying_acceptance(&client, tool_request("symbols", &request)).await?;
        let entry = &read["symbols"][0];
        assert_eq!(entry["symbol"], address, "{read}");
        assert_eq!(entry["sources"].as_array().map(Vec::len), Some(1), "{read}");
        assert_eq!(entry["sources"][0]["path"], path, "{read}");
        let source = rift_protocol::identity::SourceAddress::parse(
            entry["sources"][0]["source"].as_str().ok_or("source")?,
        )?;
        let range = source.range().ok_or("component range")?;
        assert_eq!((range.start, range.end), (0, text.len() as u64));
    }
    client.cancel().await?;
    task.await?;
    Ok(())
}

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
        if let Some((name, member)) = case.symbol {
            assert_workspace_symbol(&client, case, name, member).await?;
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

async fn assert_workspace_symbol(
    client: &Client,
    case: &SourceCase,
    name: &str,
    member: &str,
) -> TestResult {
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
    let address = format!("rift://symbol/{}/{}#{member}", case.language, case.path);
    assert_eq!(symbol["fqdn"], address, "{hit}");
    let request = workspace_client::symbol_request(&address)?;
    let read = call_retrying_acceptance(client, tool_request("symbols", &request)).await?;
    let entry = &read["symbols"][0];
    assert_eq!(entry["symbol"], address, "{read}");
    assert_eq!(entry["name"], name, "{read}");
    assert_eq!(entry["sources"][0]["path"], case.path, "{read}");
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
async fn syntax_elements_match_symbol_source_pages_and_refuse_another_selector() -> TestResult {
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
    let id = "rift://symbol/javascript/beacon#open";
    let symbol = id;
    let read = call_retrying_acceptance(
        &client,
        tool_request("symbols", &json!({"symbol":symbol,"max_results":4})),
    )
    .await?;
    let first = &read["symbols"][0];
    let next = call_retrying_acceptance(
        &client,
        tool_request(
            "symbols",
            &json!({"symbol":symbol, "page":2, "max_results":4}),
        ),
    )
    .await?;
    let next = &next["symbols"][0];
    assert_eq!(
        (first["page"].as_u64(), first["pages"].as_u64()),
        (Some(1), Some(2)),
        "{first}"
    );
    assert_eq!(
        (next["page"].as_u64(), next["pages"].as_u64()),
        (Some(2), Some(2)),
        "{next}"
    );
    assert_eq!(first["name"], next["name"]);
    let syntax = workspace_client::syntax_rows(&client, symbol, None).await?;
    let (head, tail) = (
        syntax_source_spans(first, &syntax)?,
        syntax_source_spans(next, &syntax)?,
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
            &json!({"symbol":symbol, "max_results":4, "syntax":true}),
        ))
        .await?;
    assert_eq!(refused.is_error, Some(true), "{refused:?}");
    let refused = client
        .call_tool(tool_request(
            "symbols",
            &json!({"path":"index.js", "position":17, "max_results":4}),
        ))
        .await?;
    assert_eq!(refused.is_error, Some(true), "{refused:?}");
    client.cancel().await?;
    task.await?;
    Ok(())
}

/// The path and start of each source of `entry`, each matched to the syntax root that
/// starts and ends at its range.
fn syntax_source_spans(entry: &Value, syntax: &[Value]) -> TestResult<Vec<(String, u64)>> {
    entry["sources"]
        .as_array()
        .ok_or("entry sources")?
        .iter()
        .map(|source| {
            let uri = rift_protocol::identity::SourceAddress::parse(
                source["source"].as_str().ok_or("source address")?,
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
