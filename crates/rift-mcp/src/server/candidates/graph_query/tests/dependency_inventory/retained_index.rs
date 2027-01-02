use super::*;
use crate::server::global_api::{EdgeFixture, FixtureOptions, GREETING_SOURCE, GlobalFixture};

/// The workspace of [`retained_targets::workspace`] with `source` as the installed file of the
/// release `index` holds. Returns the path of that file.
fn indexed_workspace(
    index: &GlobalFixture,
    root: &Path,
    source: &str,
) -> TestResult<std::path::PathBuf> {
    let core = retained_targets::workspace(root, false)?;
    std::fs::write(&core, source)?;
    crate::server::hermetic_workspace(
        root,
        &format!(
            "[source]\nexclude=['.venv/**']\n[languages.toml]\nenabled=false\n[languages.python]\nstdlib=false\n[languages.python.lsp]\nembedded='ty'\n[global]\nenabled=true\nendpoint='{}'\n",
            index.endpoint
        ),
    )?;
    Ok(core)
}

/// The source `printed` gives for its edge to `target`.
fn printed_source(
    printed: &rift_protocol::mcp_edges::EdgesResult,
    target: &str,
) -> TestResult<rift_protocol::read::SourceAddress> {
    let source = printed
        .symbols
        .iter()
        .flat_map(|symbol| &symbol.candidates)
        .flat_map(|candidate| &candidate.edges)
        .filter(|edge| edge.to.as_str() == target)
        .flat_map(|edge| &edge.entries)
        .find_map(|entry| entry.target_source.clone());
    Ok(source.ok_or("target source")?)
}

/// The source of a target the index named is never read from an installed file, which can hold
/// other text at the same place.
#[tokio::test]
async fn a_target_the_index_names_takes_no_text_of_an_installed_file() -> TestResult {
    let index = GlobalFixture::start_with(FixtureOptions::default()).await?;
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let edited = GREETING_SOURCE.replace("return name", "return NAME");
    indexed_workspace(&index, &root, &edited)?;
    let server = RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    let printed = retained_targets::edges(&server, "rift://symbol/python/app#hello", "out").await?;
    let source = printed_source(&printed, "rift://symbol/python/greeting/core#greet")?;
    let resolved = server
        .published_for_revisions(
            crate::server::wire::ErrorPhase::Read,
            server.request_deadline().await,
            crate::server::StoreRead::Unread,
        )
        .await?;
    let text = server.retained_source(&resolved, &source).await?;
    assert_eq!(text, None);
    server.engine_pool().await.shutdown().await;
    Ok(())
}

/// A target that the global index names, without an analysis of its installed file, answers the
/// next questions as one that the installed file names.
#[tokio::test]
async fn a_target_the_index_names_accepts_the_next_question() -> TestResult {
    let index = GlobalFixture::start_with(FixtureOptions::default()).await?;
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let core = indexed_workspace(&index, &root, GREETING_SOURCE)?;
    let server = RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    let caller = "rift://symbol/python/app#hello";
    let target = "rift://symbol/python/greeting/core#greet";
    let printed = retained_targets::edges(&server, caller, "out").await?;
    assert!(
        serde_json::to_string(&printed)?.contains(target),
        "{printed:#?}"
    );
    assert!(
        index
            .requests()
            .await
            .iter()
            .any(|request| request.path().ends_with("/sources"))
    );
    let document = reqwest::Url::from_file_path(core).map_err(|()| "core URI")?;
    assert_eq!(
        crate::server::candidates::graph_query::installed::runs::count(&root, document.as_str()),
        0,
        "the index names the target"
    );
    let incoming = retained_targets::edges(&server, target, "in").await?;
    assert!(
        serde_json::to_string(&incoming)?.contains(caller),
        "{incoming:#?}"
    );
    let both = retained_targets::tool_edges(&server, target).await?;
    assert!(both.closest.is_none(), "{both:#?}");
    let incoming = both.edges.incoming.as_ref().ok_or("incoming edges")?;
    assert!(
        incoming
            .items
            .iter()
            .any(|edge| edge.symbol.as_str() == caller),
        "{both:#?}"
    );
    let params = serde_json::from_value(json!({"fqdn": target}))?;
    let symbols = server.read_symbols(params).await?.0;
    assert_eq!(symbols.symbols[0].pagination.total, 1, "{symbols:#?}");
    std::fs::write(root.join("app.py"), "def hello():\n    return 'changed'\n")?;
    let after = retained_targets::tool_edges(&server, target).await?;
    assert!(after.closest.is_none(), "{after:#?}");
    server.engine_pool().await.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn an_answering_index_keeps_its_edges_and_symbol_metadata() -> TestResult {
    let index = GlobalFixture::start_with(FixtureOptions {
        edges: EdgeFixture::InstalledPython,
        withheld_features: &["declarations"],
        ..FixtureOptions::default()
    })
    .await?;
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    indexed_workspace(&index, &root, GREETING_SOURCE)?;
    let server = RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    let printed = retained_targets::edges(&server, "rift://symbol/python/app#hello", "out").await?;
    let target = "rift://symbol/python/greeting/core#greet";
    let source = printed_source(&printed, target)?;
    let outgoing = server
        .read_edges(serde_json::from_value(
            json!({"fqdn":target,"source":source,"direction":"out"}),
        )?)
        .await?
        .0;
    assert!(
        serde_json::to_string(&outgoing)?.contains("greeting/model#Greeting"),
        "{outgoing:#?}"
    );
    let incoming = server
        .read_edges(serde_json::from_value(
            json!({"fqdn":target,"source":source,"direction":"in"}),
        )?)
        .await?
        .0;
    let text = serde_json::to_string(&incoming)?;
    assert!(text.contains("greeting/model#Greeting"), "{incoming:#?}");
    assert!(text.contains("python/app#hello"), "{incoming:#?}");
    let symbol = server
        .read_symbols(serde_json::from_value(
            json!({"fqdn":target,"source":source}),
        )?)
        .await?
        .0;
    assert_eq!(symbol.symbols[0].pagination.total, 1, "{symbol:#?}");
    // The global candidate has no preview. The kept fallback projects one.
    assert!(
        symbol.symbols[0].candidates[0].sources[0].preview.is_none(),
        "{symbol:#?}"
    );
    assert!(
        index
            .requests()
            .await
            .iter()
            .any(|request| request.path().ends_with("/edges"))
    );
    let _ = server
        .read_flows(serde_json::from_value(json!({"from":source,"to":source}))?)
        .await?;
    assert!(
        index
            .requests()
            .await
            .iter()
            .any(|request| request.path().ends_with("/flows"))
    );
    server.engine_pool().await.shutdown().await;
    Ok(())
}
