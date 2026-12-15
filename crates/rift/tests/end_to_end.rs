//! The v0.0.20 end-to-end lane: one case per defect the adversarial round
//! found, each driven through the real `rift` binary over stdio against a
//! real elected server and a real temp-directory workspace, asserting an
//! outcome a caller could observe - the bytes on disk, the exact refusal,
//! or the hits an answer carries.
//!
//! Every case reaches the shared harness in `harness.rs` - `laid_out_workspace`,
//! `proxy_client`, `proxied_call` - the same entry points `mcp_proxy.rs` uses.

use crate::harness;

use harness::{
    FailureWindow, StopOnDrop, TestResult, assigned_port_key, await_workspace_ready,
    laid_out_workspace, proxied_call, proxy_client, require_success, run_rift, within,
};
use serde_json::json;
use std::time::Duration;

/// Calls `search` until the expected content hit appears.
///
/// Workspace map readiness covers local file preparation. The lexical lane commits its
/// initial write behind that publication. The expected content hit proves that the
/// store has indexed the file.
///
/// # Errors
///
/// Returns an error if the store does not rank the answer after 60 polling delays and up
/// to 60 follow-up requests. The 50 ms delays total at most three seconds; request time
/// is additional. Each proxied call allows up to eight attempts, each with a 45-second
/// timeout.
async fn search_after_population(
    client: &rmcp::service::RunningService<rmcp::service::RoleClient, ()>,
    arguments: &serde_json::Value,
    expected_path: &str,
) -> TestResult<serde_json::Value> {
    const SEARCH_TIER_ATTEMPTS_MAX: usize = 60;
    const SEARCH_TIER_POLL: Duration = Duration::from_millis(50);

    let query = arguments["query"].as_str().unwrap_or("<missing query>");
    let mut answer = proxied_call(client, "search", arguments).await?;
    for _attempt in 0..SEARCH_TIER_ATTEMPTS_MAX {
        let bindings = answer["answer"]["bindings"].as_array();
        let found = bindings.is_some_and(|rows| {
            rows.iter().any(|row| {
                row["path"]["value"] == expected_path && row["matched_by"]["value"] == "content"
            })
        });
        if found || (bindings.is_none() && answer["reason"] != "index_preparing") {
            return Ok(answer);
        }
        tokio::time::sleep(SEARCH_TIER_POLL).await;
        answer = proxied_call(client, "search", arguments).await?;
    }
    Err(format!(
        "search did not return a content hit for {expected_path} from query {query}. Last answer: {answer:#}"
    )
    .into())
}

// Defect 7 - `TextFileInclusion::includes` matched `path.extension()`, which
// answers `None` for an extensionless path, so no `[search.text]` entry
// could ever reach `justfile`; a text-lane unit answered as no hit at all,
// so `docs/content/docs/index.mdx` never surfaced beside `README.md`.
//
/// Text-file retrieval keeps the original file target and content match through SELECT.
#[tokio::test]
async fn search_reaches_the_mdx_file_and_the_extensionless_justfile() -> TestResult {
    let directory = laid_out_workspace(
        &[
            (
                "README.md",
                "# Codebase Intelligence Layer\n\nThis is the readme.\n",
            ),
            (
                "docs/content/docs/index.mdx",
                "# Codebase Intelligence Layer\n\nSame phrase in mdx.\n",
            ),
            ("justfile", "build:\n\tcargo fmt --all --check\n"),
        ],
        &assigned_port_key()?,
    )?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = FailureWindow::begin(root);
    let client = proxy_client(root).await?;
    within("workspace preparation", await_workspace_ready(&client)).await??;
    for (query, path) in [
        (
            r#"SELECT ?path ?target ?matched_by {
          SERVICE :search {
            ?hit :query "Codebase Intelligence Layer"; :target "file";
              :path ?path; :hit ?record; :matched_by ?lane .
            ?record :target ?target . ?lane :value ?matched_by .
            FILTER(?matched_by = "content")
          }
        } LIMIT 50"#,
            "docs/content/docs/index.mdx",
        ),
        (
            r#"SELECT ?path ?target ?matched_by {
          SERVICE :search {
            ?hit :query "cargo fmt --all --check"; :path ?path;
              :hit ?record; :matched_by ?lane .
            ?record :target ?target . ?lane :value ?matched_by .
            FILTER(?matched_by = "content")
          }
        } LIMIT 50"#,
            "justfile",
        ),
    ] {
        let answer = search_after_population(&client, &json!({"query":query}), path).await?;
        let rift_protocol::query::QueryAnswer::Bindings { bindings, .. } =
            serde_json::from_value(answer["answer"].clone())?
        else {
            return Err("file retrieval must return SELECT bindings".into());
        };
        let hits = bindings
            .iter()
            .filter(|row| {
                matches!(row.get("path"),
            Some(rift_protocol::query::RdfTerm::Literal { value, .. }) if value == path)
            })
            .collect::<Vec<_>>();
        assert_eq!(
            hits.len(),
            1,
            "one original content hit for {path}: {answer}"
        );
        assert!(
            matches!(hits[0].get("target"), Some(rift_protocol::query::RdfTerm::Literal { value, .. }) if value == "file"),
            "text retrieval keeps file target: {answer}"
        );
        assert!(
            matches!(hits[0].get("matched_by"), Some(rift_protocol::query::RdfTerm::Literal { value, .. }) if value == "content"),
            "text retrieval keeps content match: {answer}"
        );
    }
    client.cancel().await?;
    let stopped = run_rift(root, &["server", "stop"]).await?;
    require_success(&stopped, "stop after the text-lane search")?;
    failure_window.passed();
    Ok(())
}

const DECLARATION_READS: &[(&str, &str, Option<&str>)] = &[
    (
        "rust/rift_live_fixture#Point/x",
        "field_declaration",
        Some("rust/rift_live_fixture#Point"),
    ),
    ("rust/rift_live_fixture#Bits", "union_item", None),
    (
        "rust/rift_live_fixture#Shape/Unit",
        "associated_type",
        Some("rust/rift_live_fixture#Shape"),
    ),
    (
        "rust/rift_live_fixture#a/inner",
        "function",
        Some("rust/rift_live_fixture#a"),
    ),
    (
        "rust/rift_live_fixture#b/inner",
        "function",
        Some("rust/rift_live_fixture#b"),
    ),
    ("rust/rift_live_fixture#Round", "export", None),
    (
        "javascript/main#outer/local",
        "variable",
        Some("javascript/main#outer"),
    ),
    (
        "javascript/main#obj/method",
        "method",
        Some("javascript/main#obj"),
    ),
    (
        "javascript/main#default/anon",
        "method",
        Some("javascript/main#default"),
    ),
    (
        "javascript/main#Widget/count",
        "property",
        Some("javascript/main#Widget"),
    ),
    ("javascript/main#major", "variable", Some("javascript/main")),
    ("javascript/main#mi", "variable", Some("javascript/main")),
    ("python/pkg", "module", None),
    ("python/pkg#Model", "export", None),
    ("python/pkg/models#A", "variable", Some("python/pkg/models")),
    ("python/pkg/models#B", "variable", Some("python/pkg/models")),
    (
        "python/pkg/models#Pair",
        "type_alias",
        Some("python/pkg/models"),
    ),
    (
        "python/pkg/models#FLAG",
        "variable",
        Some("python/pkg/models"),
    ),
    (
        "python/pkg/models#Model/save",
        "method",
        Some("python/pkg/models#Model"),
    ),
    (
        "python/pkg/models#Model/name",
        "variable",
        Some("python/pkg/models#Model"),
    ),
];

/// The served map once the dependency context is read. The prepared files are served
/// while the version probes run, and the map lists no packages until the context is known.
async fn known_map(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
) -> TestResult<serde_json::Value> {
    loop {
        let map = client
            .read_resource(rmcp::model::ReadResourceRequestParams::new("rift://map"))
            .await?;
        let map = harness::resource_json(&map, "rift://map")?;
        if map["packages"].is_array() {
            return Ok(map);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Declaration candidates retain their public import paths through the CLI.
///
/// The one served fixture here that keeps the shipped `[dependencies]` table, so each
/// native runner starts a server over its own `rustc`, Node.js, and Python.
#[tokio::test]
async fn declaration_members_bound_names_and_module_exports_are_addressable() -> TestResult {
    let directory = harness::bounded_workspace(
        &[
            ("Cargo.toml", harness::RUST_PROJECT_MANIFEST),
            (
                "lib.rs",
                "pub struct Point {\n    /// Horizontal.\n    pub x: i32,\n}\npub union Bits { pub i: u32 }\npub trait Shape { type Unit; fn area(&self); }\nimpl Shape for Point { type Unit = i32; fn area(&self) {} }\npub fn a() { fn inner() {} }\npub fn b() { fn inner() {} }\nmod shapes { pub struct Circle; }\npub use shapes::Circle as Round;\n",
            ),
            (
                "main.js",
                "export function outer() { const local = () => 1; }\nconst obj = { method() {} };\nexport default class { anon() {} }\nexport class Widget { count = 0; }\nexport const { major, minor: mi } = version;\n",
            ),
            (
                "pyproject.toml",
                "[build-system]\nrequires = ['pdm-backend']\nbuild-backend = 'pdm.backend'\n",
            ),
            (
                "pkg/__init__.py",
                "\"\"\"Package documentation.\"\"\"\nfrom .models import Model as Model\n",
            ),
            (
                "pkg/models.py",
                "A, B = 1, 2\ntype Pair = tuple[int, int]\nif True:\n    FLAG = 1\nclass Model:\n    def __init__(self):\n        self.name = 'x'\n    def save(self):\n        pass\n",
            ),
        ],
        "[global]\nenabled = false\n",
        &assigned_port_key()?,
    )?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = FailureWindow::begin(root);
    let client = proxy_client(root).await?;
    within("workspace preparation", await_workspace_ready(&client)).await??;
    let map = within(
        "the map with a known dependency context",
        known_map(&client),
    )
    .await??;
    // The server's probe ignores the toolchain cargo selected for this test run.
    let probed = std::process::Command::new("rustc")
        .arg("--version")
        .env_remove("RUSTUP_TOOLCHAIN")
        .current_dir(root)
        .output()?;
    let probed = String::from_utf8(probed.stdout)?;
    let version = probed.split_whitespace().nth(1).ok_or("rustc version")?;
    let rust = map["packages"]
        .as_array()
        .ok_or("the map lists packages")?
        .iter()
        .find(|entry| entry["manager"] == "stdlib" && entry["name"] == "rust")
        .ok_or_else(|| format!("the map names the Rust standard library: {map:#}"))?;
    assert_eq!(
        rust["version"], version,
        "the server probed this machine's own toolchain: {map:#}"
    );
    let context = rift_protocol::identity::SymbolNamespace::Local;
    for &(path, kind, container) in DECLARATION_READS {
        let id = format!("rift://symbol/{path}");
        let source_path = match path {
            value if value.starts_with("rust/") => "lib.rs",
            value if value.starts_with("javascript/") => "main.js",
            "python/pkg" | "python/pkg#Model" => "pkg/__init__.py",
            _ => "pkg/models.py",
        };
        let request = crate::workspace_client::symbol_source_request(&id, &context, source_path)?;
        let answer = proxied_call(&client, "symbols", &request).await?;
        let candidate = &answer["candidates"][0];
        assert_eq!(candidate["symbol"]["fqdn"], request["fqdn"], "{answer}");
        assert_eq!(candidate["symbol"]["kind"], kind, "{answer}");
        let expected = container.map(|path| format!("rift://symbol/{path}"));
        let enclosing = proxied_call(
            &client,
            "search",
            &json!({"query":format!("SELECT ?container {{ ?container :contains <{id}> }}")}),
        )
        .await?;
        let rows = crate::workspace_client::query::rows(&enclosing)?;
        let actual = rows
            .iter()
            .map(|row| crate::workspace_client::query::iri(row, "container"))
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(
            actual,
            expected.iter().map(String::as_str).collect::<Vec<_>>(),
            "{enclosing}"
        );
        if kind != "export" {
            assert_eq!(
                candidate["sources"].as_array().map(Vec::len),
                Some(1),
                "{answer}"
            );
        }
    }
    declaration_pages(&client).await?;
    client.cancel().await?;
    let stopped = run_rift(root, &["server", "stop"]).await?;
    require_success(&stopped, "stop after declaration reads")?;
    failure_window.passed();
    Ok(())
}

/// Newly collected declarations use the same paging contract for symbols and syntax queries.
async fn declaration_pages(
    client: &rmcp::service::RunningService<rmcp::service::RoleClient, ()>,
) -> TestResult {
    let id = "rift://symbol/rust/rift_live_fixture#Point/x";
    let mut request = crate::workspace_client::symbol_source_request(
        id,
        &rift_protocol::identity::SymbolNamespace::Local,
        "lib.rs",
    )?;
    request["max_results"] = json!(1);
    let symbol = harness::proxied_result(client, "symbols", &request)
        .await?
        .structured_content
        .ok_or("symbol candidate result")?;
    let selected = &symbol["symbols"][0];
    let revision = symbol["revision"].as_str().ok_or("symbol revision")?;
    assert_eq!(
        selected["pagination"],
        json!({"page":1,"pages":1,"max_results":1,"total":1})
    );
    assert!(
        selected["candidates"][0]["symbol"]["kinds"]
            .as_array()
            .ok_or("symbol kinds")?
            .contains(&json!("member"))
    );
    let query = format!(
        "SELECT ?kind {{ ?element a :SyntaxElement; :of <{id}>; :index 0; :kind ?kind }} ORDER BY ?kind"
    );
    let syntax_request = json!({"query":query,"revision":revision,"page":1,"max_results":1});
    let syntax = proxied_call(client, "search", &syntax_request).await?;
    assert_eq!(syntax["pagination"], selected["pagination"]);
    assert_eq!(syntax["revision"], revision);
    let rows = crate::workspace_client::query::rows(&syntax)?;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        crate::workspace_client::query::literal(&rows[0], "kind")?,
        "field_declaration"
    );
    for (tool, request, field) in [
        (
            "symbols",
            {
                request["revision"] = json!(revision);
                request["page"] = json!(2);
                request
            },
            "candidates",
        ),
        (
            "search",
            json!({"query":query,"revision":revision,"page":2,"max_results":1}),
            "bindings",
        ),
    ] {
        let answer = harness::proxied_result(client, tool, &request)
            .await?
            .structured_content
            .ok_or("paged structured result")?;
        let selected = if tool == "symbols" {
            &answer["symbols"][0]
        } else {
            &answer
        };
        let rows = if tool == "search" {
            &selected["answer"][field]
        } else {
            &selected[field]
        };
        assert_eq!(rows, &json!([]), "{answer}");
        assert_eq!(
            selected["pagination"],
            json!({"page":2,"pages":1,"max_results":1,"total":1})
        );
        if tool == "search" {
            assert_eq!(answer["revision"], revision);
        }
    }

    Ok(())
}
