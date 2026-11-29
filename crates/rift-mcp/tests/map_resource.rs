//! `rift://map` end to end: the workspace orientation snapshot an agent reads to get its
//! bearings.
//!
//! The server routes a resource read by its URI family, so a suite that called the map
//! handler directly would leave that routing unproven. This one drives a live rmcp client,
//! the way an agent does.

mod hermetic_search;
// `workspace_client` carries the shared served-workspace scaffolding; this binary reads
// resources rather than calling tools, so it uses one entry point.
#[allow(dead_code)]
mod workspace_client;

use rmcp::model::{ErrorCode, ReadResourceRequestParams};
use serde_json::{Value, json};
use workspace_client::{TestResult, resource_json, resource_text, served_workspace};

/// Reads one resource URI through the client and returns its JSON body.
async fn resource_body(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    uri: &str,
) -> TestResult<Value> {
    let answer = client
        .read_resource(ReadResourceRequestParams::new(uri.to_owned()))
        .await?;
    resource_json(&answer, uri)
}

/// A map read answers compact text and JSON for the requested URI.
#[tokio::test]
async fn the_map_resource_answers_compact_text_then_json() -> TestResult {
    let (_directory, client, server_task) =
        served_workspace(&[("lib.rs", "pub fn beacon() {}\n")], None).await?;

    let answer = client
        .read_resource(ReadResourceRequestParams::new("rift://map".to_owned()))
        .await?;
    assert_eq!(answer.contents.len(), 2, "{:?}", answer.contents);
    let rmcp::model::ResourceContents::TextResourceContents {
        uri,
        mime_type,
        text,
        ..
    } = &answer.contents[0]
    else {
        return Err("compact map content".into());
    };
    assert_eq!(uri, "rift://map");
    assert_eq!(mime_type.as_deref(), Some("text/plain"));
    assert!(text.contains("\trust: 1 file | 1 symbol\n"), "{text}");
    let body = resource_json(&answer, "rift://map")?;
    assert!(body.is_object(), "{body}");

    client.cancel().await?;
    server_task.await?;
    Ok(())
}

#[tokio::test]
async fn the_map_resource_answers_revision_languages_modules_and_entry_points() -> TestResult {
    let (_directory, client, server_task) = served_workspace(
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[lib]\npath = \"src/lib.rs\"\n",
            ),
            (
                "src/lib.rs",
                "pub fn beacon() {}\nfn main() { beacon(); }\n",
            ),
            ("docs/guide.md", "# Guide\n"),
        ],
        None,
    )
    .await?;

    let body = resource_body(&client, "rift://map").await?;

    assert_eq!(body["revision"].as_str().map(str::len), Some(8), "{body:#}");

    let languages = body["languages"]
        .as_array()
        .ok_or("map languages are an array")?;
    let rust = languages
        .iter()
        .find(|language| language["language"] == "rust")
        .ok_or("the rust entry is reported")?;
    assert_eq!(rust["files"], Value::from(1), "{rust}");
    assert_eq!(rust["symbols"], Value::from(2), "{rust}");

    let modules = body["modules"]
        .as_array()
        .ok_or("map modules are an array")?;
    let src = modules
        .iter()
        .find(|module| module["path"] == "src")
        .ok_or("the src module is reported")?;
    assert_eq!(src["files"], Value::from(1), "{src}");
    assert_eq!(src["symbols"], Value::from(2), "{src}");
    assert!(
        modules.iter().all(|module| module["path"] != "src/lib.rs"),
        "modules name directories, not files: {body:#}"
    );

    let main = rift_protocol::identity::SymbolIdentity::new(
        rift_protocol::identity::SymbolOwner::Local,
        rift_protocol::read::Language::from_identity_segment("rust")?,
        rift_protocol::identity::SymbolPath::declaration(vec!["probe".into()], vec!["main".into()]),
    )?
    .wire_identity();
    assert_eq!(body["entry_points"], serde_json::json!([main]), "{body:#}");
    assert_eq!(
        body["docs"],
        serde_json::json!(["docs/guide.md"]),
        "{body:#}"
    );
    assert!(body.get("pagination").is_none());

    client.cancel().await?;
    server_task.await?;
    Ok(())
}

#[tokio::test]
async fn an_unknown_query_string_on_the_map_uri_is_refused() -> TestResult {
    let (_directory, client, server_task) =
        served_workspace(&[("lib.rs", "pub fn beacon() {}\n")], None).await?;

    let error = client
        .read_resource(ReadResourceRequestParams::new(
            "rift://map?page=0".to_owned(),
        ))
        .await
        .expect_err("a query string on rift://map names no resource");
    assert!(error.to_string().contains("rift://map?page=0"), "{error}");

    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// A lockfile pinning `serde` beside a manifest declaring it, which the static dependency
/// context reads as one exact package.
const LOCK_WITH_SERDE: &str = "\
# This file is automatically @generated by Cargo.
# It is not intended for manual editing.
version = 4

[[package]]
name = \"probe\"
version = \"0.1.0\"
dependencies = [
 \"serde\",
]

[[package]]
name = \"serde\"
version = \"1.0.228\"
source = \"registry+https://github.com/rust-lang/crates.io-index\"
checksum = \"9a8e94ea7f378bd32cbbd37198a4a91436180c5bb472411e48b5ec2e2124ae9e\"
";

/// The same lockfile after a second direct dependency was pinned. The manifest still names
/// only `serde`, and the static dependency context lists both pinned packages.
const LOCK_WITH_SERDE_AND_ITOA: &str = "\
# This file is automatically @generated by Cargo.
# It is not intended for manual editing.
version = 4

[[package]]
name = \"itoa\"
version = \"1.0.15\"
source = \"registry+https://github.com/rust-lang/crates.io-index\"
checksum = \"4a5f13b858c8d314ee3e8f639011f7ccefe71f97f96e50151fb991f267928e2c\"

[[package]]
name = \"probe\"
version = \"0.1.0\"
dependencies = [
 \"itoa\",
 \"serde\",
]

[[package]]
name = \"serde\"
version = \"1.0.228\"
source = \"registry+https://github.com/rust-lang/crates.io-index\"
checksum = \"9a8e94ea7f378bd32cbbd37198a4a91436180c5bb472411e48b5ec2e2124ae9e\"
";

/// `packages` lists what the static dependency context reports, and follows the
/// lockfile: rewriting `Cargo.lock` under the server reads the context again on the next
/// publication, which the tool call after the write waits for.
#[tokio::test]
async fn the_map_lists_context_packages_and_follows_the_lockfile() -> TestResult {
    let (directory, client, server_task) = served_workspace(
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
                 [dependencies]\nserde = \"1.0.228\"\n",
            ),
            ("Cargo.lock", LOCK_WITH_SERDE),
            ("src/lib.rs", "pub fn beacon() {}\n"),
        ],
        None,
    )
    .await?;

    let body = resource_body(&client, "rift://map").await?;
    assert_eq!(
        body["packages"],
        serde_json::json!([
            {
                "manager": "cargo",
                "name": "serde",
                "registry": "crates.io",
                "version": "1.0.228",
                "availability": "canonical"
            },
            {
                "manager": "stdlib",
                "name": "rust",
                "requirement": ">=0",
                "availability": "canonical"
            }
        ]),
        "the Rust source names its standard library beside the lockfile's packages: {body:#}"
    );

    std::fs::write(
        directory.path().join("Cargo.lock"),
        LOCK_WITH_SERDE_AND_ITOA,
    )?;
    // A tool call captures the tree and waits for the publication that indexes it; the
    // map is computed for that same publication.
    let request = workspace_client::tool_request(
        "search_retrieval",
        &serde_json::json!({ "query": "beacon", "target": "symbol" }),
    );
    let lookup = client.call_tool(request).await?;
    assert_ne!(lookup.is_error, Some(true), "{lookup:#?}");

    let body = resource_body(&client, "rift://map").await?;
    let names: Vec<&str> = body["packages"]
        .as_array()
        .ok_or("map packages are an array")?
        .iter()
        .filter(|package| package["availability"] == "canonical")
        .filter_map(|package| package["name"].as_str())
        .collect();
    assert_eq!(
        names,
        ["itoa", "serde", "rust"],
        "map={body:#}; lookup={lookup:#?}; lockfile={:?}",
        std::fs::read_to_string(directory.path().join("Cargo.lock"))?
    );

    client.cancel().await?;
    server_task.abort();
    Ok(())
}

#[tokio::test]
async fn only_map_is_listed_and_previous_workspace_uris_are_refused() -> TestResult {
    let (_directory, client, server_task) =
        served_workspace(&[("lib.rs", "pub fn beacon() {}\n")], None).await?;
    let listed = client.list_all_resources().await?;
    assert_eq!(
        listed
            .iter()
            .map(|resource| resource.uri.as_str())
            .collect::<Vec<_>>(),
        ["rift://map"]
    );
    assert!(client.list_all_resource_templates().await?.is_empty());

    for uri in [
        "rift://workspace",
        "rift://workspace?page=2&max_results=10",
        "rift://workspace/local@docs",
    ] {
        let refused = client
            .read_resource(ReadResourceRequestParams::new(uri))
            .await
            .expect_err("unpublished URI");
        let rmcp::ServiceError::McpError(error) = refused else {
            return Err(format!("{uri}: expected MCP error: {refused:?}").into());
        };
        assert_eq!(error.code, ErrorCode::RESOURCE_NOT_FOUND, "{uri}");
    }

    client.cancel().await?;
    server_task.await?;
    Ok(())
}

#[tokio::test]
async fn map_answers_both_formats_with_totals_and_effective_settings() -> TestResult {
    let configuration = "[languages.rust]\ninclude = [\"src/**/*.rs\"]\nexclude = [\"src/generated/**\"]\n\
        [languages.rust.lsp]\ncommand = \"rust-analyzer\"\n";
    let (_directory, client, server_task) = served_workspace(
        &[
            ("src/lib.rs", "pub fn beacon() {}\n"),
            ("src/generated/skip.rs", "pub fn ignored() {}\n"),
            ("notes.txt", "beacon\n"),
        ],
        Some(configuration.to_owned()),
    )
    .await?;

    let uri = "rift://map";
    let answer = client
        .read_resource(ReadResourceRequestParams::new(uri))
        .await?;
    assert_eq!(answer.contents.len(), 2);
    let compact = resource_text(&answer, uri)?;
    let body = resource_json(&answer, uri)?;
    assert_eq!(
        body["configuration_revision"].as_str().map(str::len),
        Some(8)
    );
    assert_eq!(body["revision"].as_str().map(str::len), Some(8));
    let languages = body["languages"]
        .as_array()
        .ok_or("map reports indexed and unused languages")?;
    let indexed = |value: &Value| {
        value["files"].as_u64().is_some_and(|count| count > 0)
            || value["symbols"].as_u64().is_some_and(|count| count > 0)
    };
    let order = |value: &Value| (!indexed(value), value["language"].to_string());
    assert!(languages.is_sorted_by_key(order), "{languages:?}");
    let rust = languages
        .iter()
        .find(|language| language["language"] == "rust")
        .ok_or("the configured Rust entry is reported")?;
    assert_eq!(
        rust,
        &json!({
            "language": "rust", "files": 1, "symbols": 1, "enabled": true, "syntax": true,
            "execution": false, "include": ["src/**/*.rs"], "exclude": ["src/generated/**"],
            "lsp": {"process": "rust", "state": "stopped"}
        })
    );
    assert!(compact.starts_with("workspace map\n"), "{compact}");
    assert!(
        compact.contains(concat!(
            "\trust: 1 file | 1 symbol\n",
            "\t\tinclude: src/**/*.rs\n",
            "\t\texclude: src/generated/**\n",
        )),
        "{compact}"
    );
    assert!(compact.contains("\t\tlsp: rust | stopped\n"), "{compact}");
    let unused_names = languages
        .iter()
        .filter(|language| !indexed(language))
        .filter_map(|language| language["language"].as_str())
        .collect::<Vec<_>>();
    assert!(!unused_names.is_empty());
    assert!(compact.contains(&format!(
        "\tunused, but can be configured: [{}]\n",
        unused_names.join(", ")
    )));
    assert!(!compact.contains("source"), "{compact}");
    assert!(body.get("source").is_none(), "{body}");
    assert!(body.get("pagination").is_none(), "{body}");

    client.cancel().await?;
    server_task.await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn cached_map_refuses_after_root_is_removed() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = directory.path().join("workspace");
    std::fs::create_dir(&workspace)?;
    std::fs::write(workspace.join("lib.rs"), "pub fn beacon() {}\n")?;
    std::fs::write(
        workspace.join("rift.toml"),
        hermetic_search::HERMETIC_TABLES,
    )?;
    let (client, server_task) = workspace_client::served_root(&workspace).await?;
    // Remove the served path atomically while the server may still write files.
    std::fs::rename(&workspace, directory.path().join("removed"))?;

    let refused = client
        .read_resource(ReadResourceRequestParams::new("rift://map"))
        .await
        .expect_err("a removed workspace root must refuse cached resource reads");
    let rmcp::ServiceError::McpError(error) = refused else {
        return Err(format!("expected an MCP error: {refused}").into());
    };
    assert_eq!(
        error.data.as_ref().and_then(|data| data.get("code")),
        Some(&json!("resource_not_found")),
        "{error:?}"
    );

    client.cancel().await?;
    server_task.await?;
    Ok(())
}
