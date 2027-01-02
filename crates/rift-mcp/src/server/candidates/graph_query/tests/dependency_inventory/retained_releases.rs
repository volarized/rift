use super::*;

#[cfg(unix)]
#[tokio::test]
async fn both_releases_of_one_printed_address_remain_selectable() -> TestResult {
    let directory = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    two_release_workspace(&root, cache.path(), "enabled=false")?;
    let server = RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    let target = "rift://symbol/rust/serde_json/value#Value";
    let callers = ["rift://symbol/rust/old#keep", "rift://symbol/rust/new#keep"];
    let printed = server
        .read_edges(serde_json::from_value(
            json!({"fqdn":callers,"direction":"out"}),
        )?)
        .await?
        .0;
    let mut sources = Vec::new();
    for caller in callers {
        let source = printed
            .symbols
            .iter()
            .filter(|symbol| symbol.fqdn.as_str() == caller)
            .flat_map(|symbol| &symbol.candidates)
            .flat_map(|candidate| &candidate.edges)
            .filter(|edge| edge.to.as_str() == target)
            .flat_map(|edge| &edge.entries)
            .find_map(|entry| entry.target_source.clone())
            .ok_or("target source")?;
        sources.push(source);
    }
    assert_ne!(sources[0], sources[1]);
    let all = server
        .read_symbols(serde_json::from_value(json!({"fqdn": target}))?)
        .await?
        .0;
    assert_eq!(all.symbols[0].pagination.total, 2, "{all:#?}");
    for (number, source) in sources.iter().enumerate() {
        let selected = server
            .read_symbols(serde_json::from_value(
                json!({"fqdn": target,"source":source}),
            )?)
            .await?
            .0;
        assert_eq!(selected.symbols[0].pagination.total, 1, "{selected:#?}");
        let incoming = server
            .read_edges(serde_json::from_value(
                json!({"fqdn":target,"source":source,"direction":"in"}),
            )?)
            .await?
            .0;
        let text = serde_json::to_string(&incoming)?;
        assert!(text.contains(callers[number]), "{incoming:#?}");
        assert!(!text.contains(callers[1 - number]), "{incoming:#?}");
        let params = serde_json::from_value(json!({"source": source}))?;
        let text = server.read_sources(&params, (None, false), &root).await?;
        assert!(serde_json::to_string(&text)?.contains("Value"));
    }
    server.engine_pool().await.shutdown().await;
    Ok(())
}
