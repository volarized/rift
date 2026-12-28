use super::*;
use rift_protocol::read::{SourceAddress, SourceUnitSpan, TextRange};
use rift_search::sparql::GraphLimits;

/// Records an inventory read already holds before the tested admission.
const RECORDS_HELD: usize = 100;

#[test]
fn engine_inventory_propagates_readiness_failures() {
    let error = EngineCoverage::default()
        .admit(
            &mut InventoryRead::default(),
            Err(rift_error::errors::lsp::engine_analyzing()
                .attempts(1_u64)
                .error()),
        )
        .expect_err("engine readiness refusal");
    assert_eq!(
        error.slug(),
        rift_error::errors::lsp::engine_analyzing::SLUG
    );
}

#[tokio::test]
async fn a_seeded_walk_past_the_deadline_fails_with_engine_progress()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use std::time::Duration;

    use rift_search::sparql::GraphQuery;

    let directory = tempfile::tempdir()?;
    let root = directory.path();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='seeded_inventory'\nversion='0.1.0'\nedition='2024'\n[lib]\npath='lib.rs'\n",
    )?;
    std::fs::write(
        root.join("lib.rs"),
        "pub fn target() {}\npub fn caller() { target(); }\n",
    )?;
    crate::server::hermetic_workspace(
        root,
        "[global]\nenabled=false\n[languages.rust.lsp]\ncommand=['unlaunched-test-engine']\n",
    )?;
    let server = RiftMcp::build_settled(root, rift_index::WorkspaceIndexLimits::default()).await?;
    let published = Arc::clone(&server.published.read().await.current);
    let seed = crate::server::declared_fqdn(&published.reads, "caller")?;
    let budget = Duration::from_secs(1);
    let deadline = RequestDeadline::starting(budget);
    let resolved = ResolvedWorkspace::current(published, budget);
    let limits = GraphLimits::default();
    let captures = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = Arc::clone(&captures);
    server.force_capture(move |_| {
        observed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Err(coverage_failure())
    });

    let query = GraphQuery::parse(
        &format!("SELECT ?t {{ <{}> :calls ?t }}", seed.as_str()),
        &limits,
    )?;
    let selected = query.adjacency_selection().ok_or("seeded calls")?;
    let Err(error) = server
        .acquire_adjacency(
            &resolved,
            &selected,
            !query.is_exact(),
            deadline,
            &rift_protocol::identity::SymbolNamespace::Local,
        )
        .await
    else {
        return Err("the engine read deadline is spent".into());
    };
    assert_eq!(
        error.slug(),
        rift_error::errors::server::read_unavailable::SLUG
    );
    assert!(error.detail().contains("language engine"), "{error}");

    assert_eq!(captures.load(std::sync::atomic::Ordering::Relaxed), 0);
    Ok(())
}

fn references() -> (SymbolAddress, Vec<QueryOccurrence>) {
    let target =
        SymbolAddress::parse("rift://symbol/rust/test/target").expect("canonical symbol FQDN");
    let caller =
        SymbolAddress::parse("rift://symbol/rust/test/caller").expect("canonical symbol FQDN");
    let occurrences = [10, 30]
        .into_iter()
        .map(|start| QueryOccurrence {
            target_source: None,
            target_revision: None,
            target: target.clone(),
            enclosing: Some(caller.clone()),
            source: SourceUnitSpan {
                unit: SourceAddress::parse("rift://source?namespace=local&path=lib.rs")
                    .expect("source address"),
                range: TextRange {
                    start,
                    end: start + 6,
                },
            },
            kind: EdgeKind::References,
        })
        .collect();
    (target, occurrences)
}

#[test]
fn reference_pairs_charge_each_caller_once() {
    let (target, occurrences) = references();
    let mut read = InventoryRead {
        records: RECORDS_HELD - 1,
        ..InventoryRead::default()
    };
    read.admit_references(&target, occurrences);
    assert_eq!(
        read.outgoing_references
            .values()
            .map(Vec::len)
            .sum::<usize>(),
        read.local.len()
    );
    assert_eq!(read.local.len(), 1);
    assert_eq!(read.records, RECORDS_HELD);
}

#[test]
fn occurrence_reads_keep_each_reference_range() {
    let (target, occurrences) = references();
    let mut read = InventoryRead::default();
    read.admit_occurrences(&target, occurrences);
    let starts: Vec<_> = read
        .local
        .iter()
        .map(|occurrence| occurrence.source.range.start)
        .collect();
    assert_eq!(starts, vec![10, 30]);
    assert_eq!(
        read.outgoing_references
            .values()
            .map(Vec::len)
            .sum::<usize>(),
        read.local.len()
    );
    assert_eq!(read.records, 2);
}

#[cfg(unix)]
#[tokio::test]
async fn package_calls_keep_all_records_before_naming()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use crate::server::candidates::graph_query::tests::dependency_inventory::recorded_rust_workspace;
    let directory = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    recorded_rust_workspace(&root, cache.path(), false)?;
    let server = RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    let deadline = server.request_deadline().await;
    let resolved = server
        .published_workspace(
            crate::server::wire::ErrorPhase::Read,
            deadline,
            crate::server::StoreRead::Rows,
        )
        .await
        .map_err(|error| format!("{error:?}"))?;
    let engines = server.engine_pool_for(&resolved.published).await;
    let reads = &resolved.published.reads;
    let roots = rift_server::CalleeRoots::read(reads, &engines);
    let seed = SymbolAddress::parse("rift://symbol/rust/fixture#encode")?;
    let mut calls = Box::pin(rift_server::graph_calls(
        reads,
        &engines,
        &roots,
        &seed,
        TraversalDirection::Out,
        deadline.at(),
    ))
    .await?;
    assert_eq!(calls.packages.len(), 1);
    assert_eq!(calls.packages[0].1.len(), 1);
    calls.local.clear();
    calls.edges.clear();
    let mut read = InventoryRead {
        records: RECORDS_HELD - 2,
        ..Default::default()
    };
    read.admit_calls(&seed, calls.clone(), true);
    assert_eq!(read.records, RECORDS_HELD);
    read.admit_calls(&seed, calls.clone(), false);
    assert_eq!(read.records, RECORDS_HELD + 2);
    let (callee, occurrences) = calls.packages.pop().ok_or("package target")?;
    calls.name_package_call(
        &callee,
        SymbolAddress::parse("rift://symbol/rust/serde_json/ser#to_string")?,
        occurrences,
        (None, None),
    );
    assert_eq!(
        calls.record_count(),
        2,
        "naming keeps the same target and occurrence charge"
    );
    engines.shutdown().await;
    Ok(())
}

#[test]
fn repeated_reference_provider_records_survive_inventory_collection() {
    use rift_protocol::index::StoredEdge;
    use rift_protocol::read::{EdgeDerivation, EdgeProvider, ExactKind, Extensions};
    let (target, occurrences) = references();
    let edges = occurrences
        .iter()
        .map(|occurrence| StoredEdge {
            target_source: None,
            target_revision: None,
            from: occurrence.enclosing.clone().expect("caller"),
            to: target.clone(),
            kind: ExactKind("references".to_owned()),
            kinds: vec![EdgeKind::References],
            occurrence: Some(occurrence.source.clone()),
            provider: EdgeProvider::Lsp,
            derivation: EdgeDerivation::Resolution,
            confidence: None,
            producer: None,
            extensions: Extensions::default(),
        })
        .collect();
    let mut read = InventoryRead {
        records: RECORDS_HELD - 1,
        ..InventoryRead::default()
    };
    let answer = rift_server::EngineInventory {
        calls: Vec::new(),
        references: vec![(
            target,
            rift_server::GraphReferences {
                occurrences,
                edges,
                complete: true,
                edge_warnings: Vec::new(),
            },
        )],
        types: Vec::new(),
        heritage: Vec::new(),
        warnings: Vec::new(),
        packages: Vec::new(),
    };
    EngineCoverage::default()
        .admit(&mut read, Ok(Some(answer)))
        .expect("every provider record");
    assert_eq!(read.edge_facts.len(), 2);
    assert_eq!(read.local.len(), 1);
    assert_eq!(read.records, RECORDS_HELD + 2);
}

#[test]
fn incomplete_engine_answers_keep_their_facts_and_report_missing_kinds() {
    let (target, occurrences) = references();
    let mut read = InventoryRead::default();
    let mut coverage = EngineCoverage::default();
    coverage
        .admit(
            &mut read,
            Ok(Some(rift_server::EngineInventory {
                calls: vec![(
                    target.clone(),
                    rift_server::GraphCalls {
                        local: vec![(target.clone(), vec![occurrences[0].source.clone()])],
                        complete: false,
                        ..Default::default()
                    },
                )],
                references: vec![(
                    target.clone(),
                    rift_server::GraphReferences {
                        occurrences,
                        edges: Vec::new(),
                        complete: false,
                        edge_warnings: Vec::new(),
                    },
                )],
                types: Vec::new(),
                heritage: Vec::new(),
                warnings: Vec::new(),
                packages: Vec::new(),
            })),
        )
        .expect("engine facts");
    coverage.finish(&mut read);
    read.report_missing();
    assert_eq!(read.calls[&target].local.len(), 1);
    assert_eq!(read.local.len(), 1);
    assert!(read.partial);
    assert!(
        matches!(read.warnings.as_slice(), [ReadWarning::EdgeCoverageMissing { kinds, .. }]
        if kinds == &[EdgeKind::Calls, EdgeKind::References])
    );
}

/// The installed `to_string` of a new workspace, captured after each of `additions` was
/// appended to its file.
#[cfg(unix)]
async fn installed_captures(
    additions: &[&str],
) -> Result<Vec<Arc<super::super::InstalledTarget>>, Box<dyn std::error::Error + Send + Sync>> {
    use crate::server::candidates::graph_query::tests::dependency_inventory::{
        recorded_rust_package, recorded_rust_workspace,
    };

    let directory = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    recorded_rust_workspace(&root, cache.path(), false)?;
    let server = RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    let deadline = server.request_deadline().await;
    let resolved = server
        .published_workspace(
            crate::server::wire::ErrorPhase::Read,
            deadline,
            crate::server::StoreRead::Rows,
        )
        .await
        .map_err(|error| format!("{error:?}"))?;
    let engines = server.engine_pool_for(&resolved.published).await;
    let reads = &resolved.published.reads;
    let roots = rift_server::CalleeRoots::read(reads, &engines);
    let mut calls = Box::pin(rift_server::graph_calls(
        reads,
        &engines,
        &roots,
        &SymbolAddress::parse("rift://symbol/rust/fixture#encode")?,
        TraversalDirection::Out,
        deadline.at(),
    ))
    .await?;
    let (callee, _) = calls.packages.pop().ok_or("package target")?;
    let accepted = resolved
        .published
        .configuration
        .accepted_for_tool(crate::server::wire::ErrorPhase::Read)
        .map_err(|error| format!("{error:?}"))?;
    let file = recorded_rust_package(cache.path()).join("src/ser.rs");
    let mut captures = Vec::new();
    for addition in additions {
        let text = std::fs::read_to_string(&file)?;
        std::fs::write(&file, format!("{text}{addition}"))?;
        let target =
            super::super::InstalledTarget::capture(callee.clone(), &roots, &root, &accepted)?;
        captures.push(Arc::new(target));
    }
    server.engine_pool().await.shutdown().await;
    Ok(captures)
}

/// Two copies of a package with different files are no change: the walk keeps both edges. One
/// file that differs in two reads of a query ends its attempt once, and is kept as first read
/// after that.
#[cfg(unix)]
#[tokio::test]
async fn a_second_capture_of_a_package_symbol_keeps_the_walk()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use crate::server::{AttemptEnd, noting_moved_tree};

    let own = Box::pin(installed_captures(&["", "// edited\n"])).await?;
    let other = Box::pin(installed_captures(&["// another copy\n"])).await?;
    let [first, edited] = own.as_slice() else {
        return Err("two captures".into());
    };
    let read = |target: &Arc<super::super::InstalledTarget>| {
        let id = target.id()?.clone();
        Ok::<_, RiftError>(InventoryRead {
            installed: BTreeMap::from([(id, Arc::clone(target))]),
            ..Default::default()
        })
    };
    let in_time = Some(tokio::time::Instant::now() + std::time::Duration::from_secs(600));
    for (second, reread_until, ended) in [
        (&other[0], in_time, AttemptEnd::Answered),
        (edited, in_time, AttemptEnd::DependencyMoved),
        (edited, None, AttemptEnd::Answered),
    ] {
        let mut acquired = super::super::AcquiredAdjacency::default();
        acquired.admit_package_details(&read(first)?)?;
        let second = read(second)?;
        let (admitted, end) = noting_moved_tree(reread_until, async {
            acquired.admit_package_details(&second)
        })
        .await;
        assert_eq!(end, ended);
        assert_eq!(admitted.is_ok(), ended == AttemptEnd::Answered);
        assert!(Arc::ptr_eq(&acquired.installed[first.id()?], first));
    }
    Ok(())
}

/// The addresses `query` binds to its one variable, and how many reads prepared questions for
/// language servers.
async fn prepared_addresses(
    server: &RiftMcp,
    query: String,
) -> Result<(BTreeSet<String>, usize), Box<dyn std::error::Error + Send + Sync>> {
    use rift_protocol::query::{QueryAnswer, QueryParams, QueryReadResult, RdfTerm};

    let prepared = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let read = Box::pin(server.graph_query(QueryParams {
        context: rift_protocol::identity::SymbolNamespace::Local,
        query: query.clone(),
        ..Default::default()
    }));
    let result = ENGINE_PREPARATIONS
        .scope(Arc::clone(&prepared), read)
        .await
        .map_err(|error| format!("{query}: {error:?}"))?
        .0
        .result;
    let QueryReadResult::Results(result) = result else {
        return Err(format!("{query}: {result:?}").into());
    };
    let QueryAnswer::Bindings { bindings, .. } = result.answer else {
        return Err(format!("{query}: {:?}", result.answer).into());
    };
    let addresses = bindings
        .into_iter()
        .flat_map(std::collections::BTreeMap::into_values)
        .filter_map(|term| match term {
            RdfTerm::Iri { value } => Some(value),
            _ => None,
        })
        .collect();
    let prepared = prepared.load(std::sync::atomic::Ordering::Relaxed);
    Ok((addresses, prepared))
}

/// Without a language server for a file of the project, a question for the edges of one
/// address answers from the project's own edges alone.
#[tokio::test]
async fn edges_of_one_address_prepare_nothing_without_a_language_server()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // The second configuration names a server for a language the project has no file of.
    for configuration in [
        "[global]\nenabled=false\n",
        "[global]\nenabled=false\n[languages.rust.lsp]\ncommand=['unlaunched-test-engine']\n",
    ] {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        crate::server::hermetic_workspace(&root, configuration)?;
        std::fs::write(
            root.join("base.mjs"),
            "export class Base {}\nexport function target() {}\n",
        )?;
        std::fs::write(
            root.join("main.mjs"),
            "import { Base, target } from './base.mjs';\nexport class Child extends Base {}\nexport function caller() { target(); }\n",
        )?;
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        let published = Arc::clone(&server.published.read().await.current);
        let address = |name| crate::server::declared_fqdn(&published.reads, name);
        let (caller, target) = (address("caller")?, address("target")?);
        let (child, base) = (address("Child")?, address("Base")?);
        for (query, expected) in [
            (
                format!("SELECT ?o {{ <{}> :references ?o }}", caller.as_str()),
                &target,
            ),
            (
                format!("SELECT ?s {{ ?s :extends <{}> }}", base.as_str()),
                &child,
            ),
        ] {
            let (addresses, prepared) = prepared_addresses(&server, query.clone()).await?;
            assert!(
                addresses.contains(expected.as_str()),
                "{query}: {addresses:?}"
            );
            assert_eq!(prepared, 0, "{query} under {configuration}");
        }
    }
    Ok(())
}

/// The same question prepares its files where a language server serves them.
#[cfg(unix)]
#[tokio::test]
async fn edges_of_one_address_ask_a_language_server_of_the_project()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use crate::server::candidates::graph_query::tests::dependency_inventory::recorded_rust_workspace;

    let directory = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    recorded_rust_workspace(&root, cache.path(), false)?;
    let server = RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    let query = "SELECT ?o { <rift://symbol/rust/fixture#encode> :references ?o }".to_owned();
    let (addresses, prepared) = prepared_addresses(&server, query).await?;
    assert!(
        addresses.contains("rift://symbol/rust/fixture#local"),
        "{addresses:?}"
    );
    assert_eq!(prepared, 1);
    server.engine_pool().await.shutdown().await;
    Ok(())
}

/// A question refused while its preparation runs ends that preparation, and its worker place
/// serves the next question.
#[tokio::test]
async fn a_dropped_preparation_gives_its_worker_place_back()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use std::time::{Duration, Instant};

    use tokio_util::sync::CancellationToken;

    /// The longest a preparation nobody ends is held.
    const HELD_MAX: Duration = Duration::from_secs(20);

    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    crate::server::hermetic_workspace(
        &root,
        "[global]\nenabled=false\n[languages.javascript.lsp]\ncommand=['unlaunched-test-engine']\n",
    )?;
    std::fs::write(
        root.join("main.mjs"),
        "export function target() {}\nexport function caller() { target(); }\n",
    )?;
    let mut server =
        RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    server.lanes = crate::blocking::WorkerLanes::isolated(1, 60_000);
    let published = Arc::clone(&server.published.read().await.current);
    let resolved = ResolvedWorkspace::current(published, HELD_MAX);
    let engines = server.engine_pool_for(&resolved.published).await;
    let input = resolved.published.reads.local_search_view_input()?;
    let (seeds, _) = input.inventory_seeds()?;
    let inventory = InventorySelection {
        seeds: &seeds,
        facts: rift_server::EngineInventorySelection {
            calls: false,
            references: true,
            enclosing: true,
            occurrences: None,
            types: rift_search::sparql::TypeSelection::default(),
            batch_inputs: 1,
        },
    };

    let (sender, begun) = tokio::sync::oneshot::channel();
    let sender = std::sync::Mutex::new(Some(sender));
    let started: PreparationStarted = Arc::new(move |awaited: &CancellationToken| {
        let sender = sender
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(sender) = sender {
            let _ = sender.send(());
        }
        let late = Instant::now() + HELD_MAX;
        while !awaited.is_cancelled() && Instant::now() < late {
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    let end = tokio::time::Instant::now() + HELD_MAX;
    let read = Box::pin(server.read_engine_inventory(&resolved, &engines, &inventory, end));
    // The question ends here: the read that lost the race is dropped.
    tokio::select! {
        ended = PREPARATION_STARTED.scope(started, read) => {
            return Err(format!("the preparation is held: {ended:?}").into());
        }
        begun = begun => begun?,
    }

    let next = server.lanes.read.run("next question", || Ok(()));
    tokio::time::timeout(HELD_MAX / 2, next).await??;
    Ok(())
}

/// A read of edges past its deadline fails with what it was doing on a settled index, and with the
/// progress of the index while that is being built.
#[tokio::test]
async fn a_late_read_of_edges_names_what_it_was_doing()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use crate::blocking::Late;
    use rift_error::errors::server::{read_capacity_timeout, read_unavailable};

    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    crate::server::hermetic_workspace(&root, "[global]\nenabled=false\n")?;
    std::fs::write(root.join("main.mjs"), "export function caller() {}\n")?;
    let server = RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    // The map waits for the text index, whose progress is the reason until it is written.
    let output = crate::output::OutputPolicy::All;
    server.read_map("rift://map", output).await?;
    assert!(!server.index_status().await.indexing);

    let spent = RequestDeadline::starting(std::time::Duration::ZERO);
    for (late, slug, said) in [
        (
            Some(Late::Queued),
            read_capacity_timeout::SLUG,
            "waiting for a free worker",
        ),
        (
            Some(Late::Working),
            read_unavailable::SLUG,
            "reading the edges did not finish",
        ),
        (
            None,
            read_unavailable::SLUG,
            "reading the edges from the language server did not finish",
        ),
    ] {
        let error = server.edges_failure(spent, late).await;
        assert_eq!(error.slug(), slug, "{late:?}: {error}");
        assert!(error.detail().contains(said), "{late:?}: {error}");
    }

    server.publish_preparing_fixture().await?;
    assert!(server.index_status().await.indexing);
    for late in [Some(Late::Queued), Some(Late::Working), None] {
        let error = server.edges_failure(spent, late).await;
        assert_eq!(error.slug(), read_unavailable::SLUG, "{late:?}: {error}");
        assert!(
            error.detail().contains("the index is still"),
            "{late:?}: {error}"
        );
    }
    Ok(())
}
