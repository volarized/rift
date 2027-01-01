use super::question::SourceChecks;
use super::*;
use crate::server::candidates::graph_query::tests::dependency_inventory::retained_targets;
use crate::server::{RiftMcp, StoreRead};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

#[tokio::test]
async fn full_records_evict_whole_targets_without_refusing_answers() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    retained_targets::workspace(&root, false)?;
    let server = RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    let target = "rift://symbol/python/greeting/core#greet";
    retained_targets::edges(&server, "rift://symbol/python/app#hello", "out").await?;
    let resolved = server
        .published_workspace(
            crate::server::wire::ErrorPhase::Read,
            server.request_deadline().await,
            StoreRead::Unread,
        )
        .await?;
    let request: SymbolCandidatesParams =
        serde_json::from_value(serde_json::json!({"fqdn":target}))?;
    let checked = resolved
        .published
        .engine_inventory
        .targets
        .select(&[request]);
    let record = Arc::clone(checked.records().next().ok_or("retained record")?);
    let unprinted = RetainedTargets::default();
    let offered = [Offered {
        record: Some(Arc::clone(&record)),
        claims: Vec::new(),
    }];
    unprinted.remember(&offered, &[]);
    let request: SymbolCandidatesParams =
        serde_json::from_value(serde_json::json!({"fqdn":target}))?;
    assert_eq!(unprinted.select(&[request]).records().count(), 0);
    unprinted.remember(&offered, &[(record.address.clone(), None)]);
    assert!(unprinted.release_oldest());
    assert!(!unprinted.release_oldest());
    unprinted.remember(&offered, &[(record.address.clone(), None)]);
    unprinted.bound(64);
    assert!(!unprinted.release_oldest());
    let mut entries = Entries::default();
    entries.insert(&record, &[], 0, 1, BYTES_MAX);
    assert_eq!(entries.count, 1);
    let mut next = (*record).clone();
    next.address = SymbolAddress::parse("rift://symbol/python/greeting/core#second")?;
    entries.insert(&Arc::new(next), &[], 0, 1, BYTES_MAX);
    assert_eq!(entries.count, 1);
    assert!(!entries.records.contains_key(&record.key()));
    assert!(entries.logged_bound);
    // Oversized optional material changes no answer and cannot overfill the store.
    entries.insert(&record, &[], 0, 1, 1);
    assert_eq!(entries.count, 1);
    // The answer of an older publication leaves the claims of a newer one.
    let mut entries = Entries::default();
    entries.insert(&record, &[], 2, RECORDS_MAX, BYTES_MAX);
    entries.insert(&record, &[], 1, RECORDS_MAX, BYTES_MAX);
    let held = entries.records.get(&record.key()).ok_or("held record")?;
    assert_eq!(held.publication, 2);
    let offered = [Offered {
        record: None,
        claims: Vec::new(),
    }];
    resolved
        .published
        .engine_inventory
        .targets
        .remember(&offered, &[(record.address.clone(), None)]);
    resolved
        .published
        .engine_inventory
        .targets
        .entries
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .bounds = Some((1, 1));
    let answer = retained_targets::edges(&server, "rift://symbol/python/app#hello", "out").await?;
    assert!(
        resolved
            .published
            .engine_inventory
            .targets
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .logged_bound
    );
    assert!(
        answer
            .symbols
            .iter()
            .any(|entry| !entry.candidates.is_empty())
    );
    server.engine_pool().await.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn physical_source_sets_are_checked_once_outside_the_store_lock() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let core = retained_targets::workspace(&root, false)?;
    let server = RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    retained_targets::edges(&server, "rift://symbol/python/app#hello", "out").await?;
    let resolved = server
        .published_workspace(
            crate::server::wire::ErrorPhase::Read,
            server.request_deadline().await,
            StoreRead::Unread,
        )
        .await?;
    let request: SymbolCandidatesParams = serde_json::from_value(
        serde_json::json!({"fqdn":"rift://symbol/python/greeting/core#greet"}),
    )?;
    let store = &resolved.published.engine_inventory.targets;
    let selected = store.select(std::slice::from_ref(&request));
    let checks = Arc::new(SourceChecks::default());
    let checked = Arc::clone(&checks);
    let count = server
        .lanes
        .read
        .run("check source set", move || {
            Ok(selected.current(&checked).records().count())
        })
        .await?;
    assert_eq!(count, 1);
    std::fs::write(core, "def changed(): pass\n")?;
    // The same question uses its first checked state; a new question sees the edit.
    let selected = store.select(std::slice::from_ref(&request));
    let count = server
        .lanes
        .read
        .run("reuse checked source set", move || {
            Ok(selected.current(&checks).records().count())
        })
        .await?;
    assert_eq!(count, 1);
    let selected = store.select(&[request]);
    let count = server
        .lanes
        .read
        .run("check source set again", move || {
            Ok(selected.current(&SourceChecks::default()).records().count())
        })
        .await?;
    assert_eq!(count, 0);
    server.engine_pool().await.shutdown().await;
    Ok(())
}

/// A claim can still name an installed target when its declaration cannot be selected.
#[tokio::test]
async fn symbols_keep_an_engine_only_use_without_a_readable_declaration() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    retained_targets::workspace(&root, false)?;
    let server =
        RiftMcp::build_settled_unwatched(&root, rift_index::WorkspaceIndexLimits::default())
            .await?;
    let caller = "rift://symbol/python/app#hello";
    let target = "rift://symbol/python/greeting/core#greet";
    retained_targets::edges(&server, caller, "out").await?;
    let published = Arc::clone(&server.published.read().await.current);
    let store = &published.engine_inventory.targets;
    let params: rift_protocol::mcp_symbol::SymbolsRequest =
        serde_json::from_value(serde_json::json!({"fqdn":target}))?;
    let address = &params.fqdn.as_slice()[0];
    assert!(
        published
            .reads
            .workspace_index()
            .static_usage_evidence(address)
            .next()
            .is_none()
    );
    let checked = store.select(&[params.candidate(address)]);
    let claims = checked.claims().rows;
    assert!(
        claims
            .iter()
            .any(|row| row.from.as_str() == caller && row.to == *address)
    );
    let mut record = (**checked.records().next().ok_or("retained record")?).clone();
    // Keep the checked files and claims, but leave no exact declaration range to reread.
    record.source = record.source.without_range();
    while store.release_oldest() {}
    store.remember(
        &[Offered {
            record: Some(Arc::new(record)),
            claims,
        }],
        &[(address.clone(), None)],
    );
    let answer = server.read_symbols(params).await?.0;
    let entry = &answer.symbols[0];
    assert!(entry.candidates.is_empty(), "{entry:?}");
    let library = entry.library.as_ref().ok_or("the retained package")?;
    assert_eq!(library.name, "greeting");
    assert_eq!(library.version.as_deref(), Some("1.0.0"));
    server.engine_pool().await.shutdown().await;
    Ok(())
}
