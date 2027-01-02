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

#[test]
fn an_inventory_walk_keeps_the_program_refusal() {
    use rift_error::errors::lsp;

    for error in [
        lsp::engine_program_absolute()
            .program("/work/example-project/server")
            .error(),
        lsp::engine_program_empty().error(),
    ] {
        let expected = error.to_string();
        let refusal = EngineCoverage::default()
            .admit(&mut InventoryRead::default(), Err(error))
            .expect_err("the configured server cannot start");
        assert_eq!(refusal.to_string(), expected);
    }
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
        let id = target.id().clone();
        InventoryRead {
            installed: BTreeMap::from([(id, Arc::clone(target))]),
            ..Default::default()
        }
    };
    let in_time = Some(RequestDeadline::starting(std::time::Duration::from_secs(
        600,
    )));
    for (second, reread_until, ended) in [
        (&other[0], in_time, AttemptEnd::Answered),
        (edited, in_time, AttemptEnd::DependencyMoved),
        (edited, None, AttemptEnd::Answered),
    ] {
        let mut acquired = super::super::AcquiredAdjacency::default();
        acquired.admit_package_details(&read(first))?;
        let second = read(second);
        let (admitted, end) = noting_moved_tree(reread_until, async {
            acquired.admit_package_details(&second)
        })
        .await;
        assert_eq!(end, ended);
        assert_eq!(admitted.is_ok(), ended == AttemptEnd::Answered);
        assert!(Arc::ptr_eq(&acquired.installed[first.id()], first));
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
    server.lanes = crate::blocking::WorkerLanes::isolated(1);
    let published = Arc::clone(&server.published.read().await.current);
    let resolved = ResolvedWorkspace::current(published, HELD_MAX);
    let engines = server.engine_pool_for(&resolved.published).await;
    let input = resolved.published.reads.local_search_view_input()?;
    let (seeds, _) = input.inventory_seeds()?;
    let inventory = InventorySelection {
        seeds: InventorySeeds::Declarations(&seeds),
        facts: rift_server::EngineInventorySelection {
            calls: false,
            references: true,
            reference_sites: rift_server::ReferenceSites::Uses,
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
    let read = Box::pin(server.read_engine_inventory(&resolved, &engines, &inventory, None, end));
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
    use rift_error::errors::server::read_unavailable;

    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    crate::server::hermetic_workspace(&root, "[global]\nenabled=false\n")?;
    std::fs::write(root.join("main.mjs"), "export function caller() {}\n")?;
    let server = RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    // The progress of the text index is the reason until it is written.
    server.search_index_ready().await?;
    assert!(!server.index_status().await.indexing);

    let spent = RequestDeadline::starting(std::time::Duration::ZERO);
    for (late, slug, said) in [
        (
            Some(Late::Queued),
            read_unavailable::SLUG,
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

/// The longest a read of the fixture language server may take.
#[cfg(unix)]
const SPELLED_READ_MAX: std::time::Duration = std::time::Duration::from_secs(60);

/// A project of `files` in `root`, whose language server knows each name by its spelling. The
/// server and `requests`, the list of the requests it gets, stand in `beside`.
#[cfg(unix)]
async fn spelled_workspace(
    (root, beside): (&std::path::Path, &std::path::Path),
    language: &str,
    files: &[(&str, &str)],
) -> Result<RiftMcp, Box<dyn std::error::Error + Send + Sync>> {
    write_spelled_workspace((root, beside), language, files)?;
    let limits = rift_index::WorkspaceIndexLimits::default();
    Ok(RiftMcp::build_settled(root, limits).await?)
}

#[cfg(unix)]
fn write_spelled_workspace(
    (root, beside): (&std::path::Path, &std::path::Path),
    language: &str,
    files: &[(&str, &str)],
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let script = beside.join("engine.py");
    std::fs::write(&script, include_str!("../../tests/spelling_fixture.py"))?;
    let requests = beside.join("requests");
    let command = serde_json::to_string(&[
        std::borrow::Cow::from("python3"),
        script.to_string_lossy(),
        root.to_string_lossy(),
        requests.to_string_lossy(),
    ])?;
    let configuration =
        format!("[global]\nenabled=false\n[languages.{language}.lsp]\ncommand={command}\n");
    crate::server::hermetic_workspace(root, &configuration)?;
    for (name, text) in files {
        std::fs::write(root.join(name), text)?;
    }
    Ok(())
}

#[cfg(unix)]
const SPELLED_MANIFEST: (&str, &str) = (
    "Cargo.toml",
    "[package]\nname='fixture'\nversion='0.1.0'\nedition='2024'\n[lib]\npath='lib.rs'\n",
);

/// A value, a field, a pattern, a macro and its argument, a format string, a renamed import, a
/// name another file exports again, a method of a trait, a function named by a keyword, an
/// `impl` header, a function in a function, two declarations of one address, and a use outside
/// every declaration of a file.
#[cfg(unix)]
const SPELLED_RUST: [(&str, &str); 4] = [
    SPELLED_MANIFEST,
    (
        "lib.rs",
        r#"mod base;
mod uses;
use base::{Shape, helper, renamed_one as other};
pub use base::helper as shown;
macro_rules! check {
    ($value:expr) => {
        $value
    };
}
pub const LIMIT: usize = 3;
pub struct Holder {
    pub amount: usize,
}
impl Holder {
    pub fn default() -> usize {
        1
    }
}
pub struct Square;
impl Shape for Square {
    fn area(&self) -> usize {
        LIMIT
    }
}
pub fn caller(holder: &Holder) -> usize {
    let Holder { amount } = holder;
    let chosen = helper;
    assert_eq!(holder.amount, *amount);
    println!("{LIMIT}");
    fn nested() -> usize {
        helper()
    }
    chosen() + other() + nested() + check!(Holder::default() + LIMIT)
}
pub fn measure(shape: &dyn Shape) -> usize {
    shape.area()
}
#[cfg(unix)]
pub fn split() -> usize {
    helper()
}
#[cfg(not(unix))]
pub fn split() -> usize {
    LIMIT
}
"#,
    ),
    (
        "base.rs",
        r"use crate::LIMIT;
pub trait Shape {
    fn area(&self) -> usize;
}
pub fn helper() -> usize {
    LIMIT
}
pub fn renamed_one() -> usize {
    1
}
",
    ),
    (
        "uses.rs",
        r"use crate::shown;
pub fn through() -> usize {
    shown()
}
",
    ),
];

/// The name of a module, whose first line declares a constant.
#[cfg(unix)]
const SPELLED_PYTHON: [(&str, &str); 2] = [
    (
        "base.py",
        "LIMIT = 1\n\n\ndef helper():\n    return LIMIT\n",
    ),
    (
        "main.py",
        "import base\n\n\ndef caller():\n    return base.helper()\n",
    ),
];

/// A quoted key, a number as a key, a property, a renamed import and a type in a comment.
#[cfg(unix)]
const SPELLED_TYPESCRIPT: [(&str, &str); 2] = [
    ("base.ts", "export function target() {}\n"),
    (
        "main.ts",
        r"import { target as other } from './base';
export interface Options {
  'dry-run': boolean;
  size: number;
}
export const STATUS = {
  404: 'gone',
};
/** Reads {@link Options}. */
export function read(options: Options) {
  other();
  STATUS[404];
  return options['dry-run'] ? options.size : 0;
}
",
    ),
];

/// The references read from the names written in one address are those the whole project
/// gives it, wherever the name stands.
#[cfg(unix)]
#[tokio::test]
async fn the_names_in_a_declaration_give_the_references_of_the_whole_read()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use rift_server::ReferenceSites;

    let rust = [
        ("#caller", "amount"),
        ("#caller", "default"),
        ("#caller", "#LIMIT"),
        ("#caller", "#helper"),
        ("#caller", "#renamed_one"),
        ("#split", "#helper"),
        ("#split", "#LIMIT"),
        ("#measure", "area"),
        ("#through", "#helper"),
        ("/base", "#LIMIT"),
    ];
    let typescript = [
        ("#read", "dry-run"),
        ("#read", "size"),
        ("#read", "404"),
        ("#read", "#target"),
        ("#read", "#Options"),
    ];
    let python = [("#caller", "#helper"), ("#helper", "#LIMIT")];
    for (language, files, expected) in [
        ("rust", &SPELLED_RUST[..], &rust[..]),
        ("python", &SPELLED_PYTHON[..], &python[..]),
        ("typescript", &SPELLED_TYPESCRIPT[..], &typescript[..]),
    ] {
        let (directory, beside) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let root = directory.path().canonicalize()?;
        let server = spelled_workspace((&root, beside.path()), language, files).await?;
        let published = Arc::clone(&server.published.read().await.current);
        let resolved = ResolvedWorkspace::current(published, std::time::Duration::ZERO);
        let engines = server.engine_pool_for(&resolved.published).await;
        let input = resolved.published.reads.local_search_view_input()?;
        let (declared, _) = input.inventory_seeds()?;
        let read = async |seeds: &[SymbolAddress], reference_sites| {
            let facts = rift_server::EngineInventorySelection {
                calls: false,
                references: true,
                reference_sites,
                enclosing: true,
                occurrences: None,
                types: rift_search::sparql::TypeSelection::default(),
                batch_inputs: 4,
            };
            let seeds = InventorySeeds::Declarations(seeds);
            let inventory = InventorySelection { seeds, facts };
            let end = tokio::time::Instant::now() + SPELLED_READ_MAX;
            Box::pin(server.read_engine_inventory(&resolved, &engines, &inventory, None, end)).await
        };
        let whole = read(&declared, ReferenceSites::Uses).await?;
        for (from, to) in expected {
            let named = |edge: &rift_protocol::index::StoredEdge| {
                edge.from.as_str().ends_with(from) && edge.to.as_str().contains(to)
            };
            assert!(
                whole.edge_facts.iter().any(named),
                "{from} {to}: {whole:#?}"
            );
        }
        let owners = whole.edge_facts.iter().map(|edge| edge.from.clone());
        let addresses: BTreeSet<_> = declared.iter().cloned().chain(owners).collect();
        for address in addresses {
            let one = read(std::slice::from_ref(&address), ReferenceSites::Names).await?;
            let rows = |read: &InventoryRead| -> BTreeSet<String> {
                let edges = read.edge_facts.iter();
                edges
                    .filter(|edge| edge.from == address)
                    .map(|edge| format!("{edge:?}"))
                    .collect()
            };
            assert_eq!(rows(&one), rows(&whole), "{}", address.as_str());
            assert!(!one.partial, "{:?}", one.warnings);
        }
        server.engine_pool().await.shutdown().await;
    }
    Ok(())
}

/// The edges of one function take as many questions to the language server in a larger
/// project as in a small one.
#[cfg(unix)]
#[tokio::test]
async fn the_edges_of_one_function_ask_nothing_about_the_rest_of_the_project()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use std::fmt::Write as _;

    use TraversalDirection::{In, Out};

    let mut asked = Vec::new();
    for count in [2, 40] {
        let (directory, beside) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let root = directory.path().canonicalize()?;
        let library = "mod others;\npub struct Held;\npub fn target() {}\n\
                       pub fn caller(_: &Held) {\n    target();\n}\n";
        let mut others = String::new();
        for other in 0..count {
            writeln!(others, "pub fn other_{other}(_: &crate::Held) {{}}")?;
        }
        let files = [
            SPELLED_MANIFEST,
            ("lib.rs", library),
            ("others.rs", others.as_str()),
        ];
        let server = spelled_workspace((&root, beside.path()), "rust", &files).await?;
        let published = Arc::clone(&server.published.read().await.current);
        let caller = crate::server::declared_fqdn(&published.reads, "caller")?;
        let resolved = ResolvedWorkspace::current(published, std::time::Duration::ZERO);
        let mut targets = BTreeSet::new();
        for (kind, direction) in [
            (EdgeKind::References, Out),
            (EdgeKind::Extends, In),
            (EdgeKind::Implements, In),
            (EdgeKind::HasType, In),
        ] {
            let end = tokio::time::Instant::now() + SPELLED_READ_MAX;
            let at = (&caller, direction);
            let read = server.inventory_for_kind(&resolved, kind, at, None, end);
            let read = Box::pin(read).await?;
            let edges = read.edges(&caller, kind, direction);
            targets.extend(edges.map(|edge| edge.to.as_str().to_owned()));
        }
        for target in ["#target", "#Held"] {
            let found = targets.iter().any(|one| one.ends_with(target));
            assert!(found, "{target}: {targets:?}");
        }
        server.engine_pool().await.shutdown().await;
        let requests = std::fs::read_to_string(beside.path().join("requests"))?;
        let questions = requests
            .lines()
            .filter(|one| one.starts_with("textDocument/"));
        asked.push(questions.count());
    }
    assert_eq!(asked[0], asked[1]);
    Ok(())
}

/// A field, a renamed import, the header of an `impl`, a variant, and a closure, whose type is
/// written nowhere.
#[cfg(unix)]
const TYPED_RUST: [(&str, &str); 3] = [
    SPELLED_MANIFEST,
    (
        "lib.rs",
        r"mod base;
use base::{Shape, Square as Quad};
pub struct Round;
impl Shape for Round {
    fn area(&self) -> usize {
        1
    }
}
pub struct Holder {
    pub held: Quad,
    pub count: usize,
}
impl Holder {
    pub fn new(held: Quad) -> Self {
        Holder { held, count: 1 }
    }
    pub fn untouched() {}
}
pub enum Mode {
    Fast,
}
pub fn caller() {
    let made = || Quad;
    made();
}
",
    ),
    (
        "base.rs",
        r"pub trait Shape {
    fn area(&self) -> usize;
}
pub struct Square;
pub fn plain(count: usize) -> usize {
    count
}
",
    ),
];

/// A base class, a return type, a member and a value of an inferred type.
#[cfg(unix)]
const TYPED_PYTHON: [(&str, &str); 2] = [
    ("base.py", "class Base:\n    pass\n"),
    (
        "main.py",
        "from base import Base as Root\n\n\nclass Child(Root):\n    held: Root = None\n\n\n\
         def make() -> Root:\n    return Root()\n\n\nmade = Root()\ncount = 1\n",
    ),
];

/// The same in TypeScript, for a class that its module exports by default and an interface.
#[cfg(unix)]
const TYPED_TYPESCRIPT: [(&str, &str); 2] = [
    (
        "base.ts",
        r"export interface Shape {
  size: number;
}
export default class Square implements Shape {
  size = 1;
}
",
    ),
    (
        "main.ts",
        r"import Quad, { type Shape as Form } from './base';
export class Box implements Form {
  size = 2;
  held: Quad = new Quad();
}
export function build(): Quad {
  return new Quad();
}
export const made = new Quad();
export const count = 1;
",
    ),
];

/// Types with a name that a macro gives them, one from a group of a `use`, and one that is a
/// keyword.
#[cfg(unix)]
const RENAMED_RUST: [(&str, &str); 3] = [
    SPELLED_MANIFEST,
    (
        "lib.rs",
        r"mod base;
use base::Mode::{self as Pace, Fast};
use base::r#type;
macro_rules! shown {
    ($name:ident) => {
        pub use crate::base::Square as $name;
    };
}
macro_rules! pasted {
    ($name:ident) => {
        paste! { pub use crate::base::{Round as [<$name One>], Oval as [<$name Two>]}; }
    };
}
macro_rules! given {
    ($($path:tt)*) => {
        pub use $($path)*;
    };
}
macro_rules! handed {
    ($name:ident) => {
        outside!($name);
    };
}
shown!(Tile);
pasted!(Pair);
given!(crate::base::Cube as Block);
outside!(Slab);
handed!(Plate);
//= Tile Square
//= PairTwo Oval
//= Block Cube
//= Floor Slab
//= Cover Plate
pub fn tiled(_: Tile) {}
pub fn paired(_: PairTwo) {}
pub fn blocked(_: Block) {}
pub fn floored(_: Floor) {}
pub fn covered(_: Cover) {}
pub fn paced(_: Pace) {}
pub fn raw(_: r#type) {}
pub fn plain(_: usize) {}
",
    ),
    (
        "base.rs",
        r"pub struct Square;
pub struct Round;
pub struct Oval;
pub struct Cube;
pub struct Slab;
pub struct Plate;
pub enum Mode {
    Fast,
}
pub struct r#type;
",
    ),
];

/// A type with another name, in a file whose comments look like items without an end.
#[cfg(unix)]
const UNREAD_RUST: [(&str, &str); 3] = [
    SPELLED_MANIFEST,
    (
        "lib.rs",
        r"mod base;
// use (use (use (use (use (use (use (use (use (use (use (use (use (use (use (use (
use base::Square as Tile;
pub fn tiled(_: Tile) {}
",
    ),
    ("base.rs", "pub struct Square;\n"),
];

/// Values whose type Java infers, in a file that does not name the type.
#[cfg(unix)]
const TYPED_JAVA: [(&str, &str); 3] = [
    ("Held.java", "class Held {\n    void area() {}\n}\n"),
    (
        "Maker.java",
        "class Maker {\n    Held kept;\n    static Held make() { return new Held(); }\n}\n",
    ),
    (
        "Use.java",
        r"class Use {
    void one() {
        var held = Maker.make();
    }
    void each() {
        for (var held : Maker.all()) {}
    }
    void all() {
        Maker.all().forEach(held -> held.area());
    }
}
",
    ),
];

/// The edges to a type, read from the declarations that name it or infer their type, are those
/// the whole project gives it.
#[cfg(unix)]
#[tokio::test]
async fn the_declarations_that_can_reach_a_type_give_the_edges_of_the_whole_read()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use EdgeKind::{Extends, HasType, Implements};

    let rust = [
        ("#Round", "#Shape", Implements),
        ("held", "#Square", HasType),
        ("new", "#Square", HasType),
        ("Fast", "#Mode", HasType),
        ("made", "#Square", HasType),
    ];
    let renamed = [
        ("#tiled", "#Square", HasType),
        ("#paired", "#Oval", HasType),
        ("#blocked", "#Cube", HasType),
        ("#floored", "#Slab", HasType),
        ("#covered", "#Plate", HasType),
        ("#paced", "#Mode", HasType),
        ("#raw", "type", HasType),
    ];
    let java = [
        ("make", "Held", HasType),
        ("kept", "Held", HasType),
        ("held", "Held", HasType),
    ];
    let python = [
        ("#Child", "base#", Extends),
        ("make", "base#", HasType),
        ("made", "base#", HasType),
    ];
    let typescript = [
        ("#Box", "base#", Implements),
        ("held", "base#", HasType),
        ("#build", "base#", HasType),
        ("#made", "base#", HasType),
    ];
    for (language, files, expected) in [
        ("rust", &TYPED_RUST[..], &rust[..]),
        ("rust", &RENAMED_RUST[..], &renamed[..]),
        ("rust", &UNREAD_RUST[..], &renamed[..1]),
        ("java", &TYPED_JAVA[..], &java[..]),
        ("python", &TYPED_PYTHON[..], &python[..]),
        ("typescript", &TYPED_TYPESCRIPT[..], &typescript[..]),
    ] {
        let (directory, beside) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let root = directory.path().canonicalize()?;
        let server = spelled_workspace((&root, beside.path()), language, files).await?;
        let published = Arc::clone(&server.published.read().await.current);
        let resolved = ResolvedWorkspace::current(published, std::time::Duration::ZERO);
        let engines = server.engine_pool_for(&resolved.published).await;
        let input = resolved.published.reads.local_search_view_input()?;
        let (declared, _) = input.inventory_seeds()?;
        let inventory = InventorySelection {
            seeds: InventorySeeds::Declarations(&declared),
            facts: rift_server::EngineInventorySelection {
                calls: false,
                references: false,
                reference_sites: rift_server::ReferenceSites::Uses,
                enclosing: false,
                occurrences: None,
                types: rift_search::sparql::TypeSelection {
                    definitions: true,
                    extends: true,
                    implements: true,
                },
                batch_inputs: 4,
            },
        };
        let end = tokio::time::Instant::now() + SPELLED_READ_MAX;
        let whole = server.read_engine_inventory(&resolved, &engines, &inventory, None, end);
        let whole = Box::pin(whole).await?;
        for (from, to, kind) in expected {
            let named = |edge: &rift_protocol::index::StoredEdge| {
                edge.from.as_str().ends_with(from)
                    && edge.to.as_str().contains(to)
                    && edge.kinds.contains(kind)
            };
            assert!(
                whole.edge_facts.iter().any(named),
                "{from} {kind:?} {to}: {whole:#?}"
            );
        }
        for address in &declared {
            let end = tokio::time::Instant::now() + SPELLED_READ_MAX;
            let at = (address, TraversalDirection::In);
            let one = Box::pin(server.inventory_of_types(&resolved, at, end)).await?;
            let rows = |read: &InventoryRead| -> BTreeSet<String> {
                let edges = read.edge_facts.iter();
                edges
                    .filter(|edge| edge.to == *address)
                    .map(|edge| format!("{edge:?}"))
                    .collect()
            };
            assert_eq!(rows(&one), rows(&whole), "{}", address.as_str());
            assert!(!one.partial, "{:?}", one.warnings);
        }
        server.engine_pool().await.shutdown().await;
    }
    Ok(())
}

/// The edges to a type are remembered until the project changes. In a language that infers
/// types the first question about a type also answers those about the others.
#[cfg(unix)]
#[tokio::test]
async fn a_second_question_about_a_type_asks_no_language_server_again()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    for (language, files, types) in [
        ("rust", &TYPED_RUST[..], &["Square"; 2][..]),
        (
            "typescript",
            &TYPED_TYPESCRIPT[..],
            &["Square", "Shape"][..],
        ),
    ] {
        let (directory, beside) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let root = directory.path().canonicalize()?;
        let server = spelled_workspace((&root, beside.path()), language, files).await?;
        let published = Arc::clone(&server.published.read().await.current);
        let resolved = ResolvedWorkspace::current(published, std::time::Duration::ZERO);
        let mut asked = Vec::new();
        for name in types {
            let address = crate::server::declared_fqdn(&resolved.published.reads, name)?;
            let end = tokio::time::Instant::now() + SPELLED_READ_MAX;
            let at = (&address, TraversalDirection::In);
            let read = Box::pin(server.inventory_of_types(&resolved, at, end)).await?;
            assert!(!read.edge_facts.is_empty(), "{name}");
            let requests = std::fs::read_to_string(beside.path().join("requests"))?;
            asked.push(requests.lines().count());
        }
        assert_eq!(asked[0], asked[1], "{language}");
        server.engine_pool().await.shutdown().await;
    }
    Ok(())
}

/// What the language server said is asked again once another package is installed, or a linked
/// one is built again: a type can depend on an installed file that no answer names.
#[cfg(unix)]
#[tokio::test]
async fn a_language_server_is_asked_again_after_a_package_was_installed()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use std::sync::atomic::{AtomicUsize, Ordering};

    // Each change is long over when the next question comes.
    let settle = |place: &std::path::Path, step: u64| {
        let over = std::time::Duration::from_secs(1_000_000_000 + step);
        std::fs::File::open(place)?.set_modified(std::time::SystemTime::UNIX_EPOCH + over)
    };
    let typescript = ("typescript", &TYPED_TYPESCRIPT, "Shape");
    let python = ("python", &TYPED_PYTHON, "Base");
    let environment = ".venv/lib/python3.13/site-packages";
    for ((language, files, name), folder, changes) in [
        (typescript, "node_modules/@types", ["first", "second"]),
        (typescript, "node_modules/linked", ["index.d.ts"; 2]),
        (
            python,
            environment,
            ["first-1.0.0.dist-info", "second-1.0.0.dist-info"],
        ),
    ] {
        let (directory, beside) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let root = directory.path().canonicalize()?;
        let installed = root.join(folder);
        let is_linked = folder.ends_with("linked");
        if is_linked {
            let package = beside.path().join("package");
            std::fs::create_dir(&package)?;
            std::fs::create_dir(root.join("node_modules"))?;
            std::os::unix::fs::symlink(package, &installed)?;
        } else {
            std::fs::create_dir_all(&installed)?;
        }
        for place in installed.ancestors().take_while(|place| *place != root) {
            settle(place, 0)?;
        }
        if language == "python" {
            let marker = root.join(".venv/pyvenv.cfg");
            std::fs::write(&marker, "version = 3.13.0\n")?;
            settle(&marker, 0)?;
        }
        let server = spelled_workspace((&root, beside.path()), language, files).await?;
        let published = Arc::clone(&server.published.read().await.current);
        let address = crate::server::declared_fqdn(&published.reads, name)?;
        for (step, change) in (1..).zip(changes) {
            let mut asked = Vec::new();
            for _ in 0..2 {
                let question = Arc::clone(&published);
                let question = ResolvedWorkspace::current(question, std::time::Duration::ZERO);
                let count = Arc::new(AtomicUsize::new(0));
                let at = (&address, TraversalDirection::In);
                let end = tokio::time::Instant::now() + SPELLED_READ_MAX;
                let read = Box::pin(server.inventory_of_types(&question, at, end));
                let read = FILES_ASKED.scope(Arc::clone(&count), read).await?;
                assert!(!read.edge_facts.is_empty(), "{folder}");
                asked.push(count.load(Ordering::Relaxed));
            }
            assert!(asked[0] > 0, "{folder}, before change {step}");
            assert_eq!(asked[1], 0, "{folder}, before change {step}");
            let changed = installed.join(change);
            if is_linked {
                std::fs::write(&changed, format!("export type Step = {step};\n"))?;
            } else {
                std::fs::create_dir(&changed)?;
            }
            settle(&changed, step)?;
            settle(&installed, step)?;
        }
        server.engine_pool().await.shutdown().await;
    }
    Ok(())
}

/// A question that ends before the language server has answered about each file leaves what it
/// learned to the next one, which asks about the other file alone and finds the same edges as
/// a question with enough time.
#[cfg(unix)]
#[tokio::test]
async fn a_question_goes_on_where_the_one_before_was_cut_off()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let [base, main] = TYPED_TYPESCRIPT;
    let last = "import { Shape } from './base';\nexport function last(): Shape {}\n";
    let files = [base, main, ("z.ts", last)];
    let mut answers = Vec::new();
    for is_cut_off in [false, true] {
        let (directory, beside) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let root = directory.path().canonicalize()?;
        write_spelled_workspace((&root, beside.path()), "typescript", &files)?;
        // The workspace files stay fixed while the language server answers in parts.
        let limits = rift_index::WorkspaceIndexLimits::default();
        let server = RiftMcp::build_settled_unwatched(&root, limits).await?;
        server.search_index_ready().await?;
        let published = Arc::clone(&server.published.read().await.current);
        let shape = crate::server::declared_fqdn(&published.reads, "Shape")?;
        let resolved = ResolvedWorkspace::current(published, std::time::Duration::ZERO);
        let at = (&shape, TraversalDirection::In);
        let begun = &resolved.published.engine_inventory.begun;
        let start = tokio::time::Instant::now();
        let refused = beside.path().join("requests.refused");
        if is_cut_off {
            std::fs::write(&refused, "z.ts")?;
            while begun.files() < files.len() - 1 {
                assert!(
                    start.elapsed() < SPELLED_READ_MAX,
                    "{} files",
                    begun.files()
                );
                let end = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
                // The question ends without an answer about the last file.
                let _ = Box::pin(server.inventory_of_types(&resolved, at, end)).await;
            }
            assert_eq!(begun.files(), files.len() - 1);
            std::fs::write(&refused, "no such file")?;
            // The refusal says that the same question goes on.
            let budget = start.elapsed();
            let late = RequestDeadline {
                at: start + budget,
                budget,
            };
            let error = server.edges_failure(late, None).await;
            assert!(error.detail().contains("goes on from there"), "{error}");
        }
        let asked = Arc::new(AtomicUsize::new(0));
        let end = tokio::time::Instant::now() + SPELLED_READ_MAX;
        let read = Box::pin(server.inventory_of_types(&resolved, at, end));
        let read = FILES_ASKED.scope(Arc::clone(&asked), read).await?;
        let mut edges: Vec<_> = read
            .edge_facts
            .iter()
            .map(|edge| format!("{} {:?} {}", edge.from, edge.kinds, edge.to))
            .collect();
        edges.sort();
        assert!(
            edges.iter().any(|edge| edge.contains("#last ")),
            "{edges:?}"
        );
        answers.push((edges, asked.load(Ordering::Relaxed)));
        assert_eq!(begun.files(), 0, "the whole answer is remembered");
        server.engine_pool().await.shutdown().await;
    }
    let (whole, resumed) = (&answers[0], &answers[1]);
    assert_eq!(resumed.0, whole.0);
    assert_eq!((whole.1, resumed.1), (files.len(), 1));
    Ok(())
}

/// The edges to one type take as many questions to the language server in a larger project as
/// in a small one, where the rest of the project does not name the type.
#[cfg(unix)]
#[tokio::test]
async fn the_edges_to_one_type_ask_nothing_about_the_rest_of_the_project()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use std::fmt::Write as _;

    let mut asked = Vec::new();
    for count in [2, 40] {
        let (directory, beside) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let root = directory.path().canonicalize()?;
        let library = "mod others;\npub struct Held;\npub fn caller(_: &Held) {}\n";
        // The `use` items of this file cannot be told.
        let mut others = format!("// {}\npub struct Free;\n", "use (".repeat(100));
        for other in 0..count {
            writeln!(others, "pub fn other_{other}(_: &Free) {{}}")?;
        }
        let files = [
            SPELLED_MANIFEST,
            ("lib.rs", library),
            ("others.rs", others.as_str()),
        ];
        let server = spelled_workspace((&root, beside.path()), "rust", &files).await?;
        let published = Arc::clone(&server.published.read().await.current);
        let held = crate::server::declared_fqdn(&published.reads, "Held")?;
        let resolved = ResolvedWorkspace::current(published, std::time::Duration::ZERO);
        let end = tokio::time::Instant::now() + SPELLED_READ_MAX;
        let at = (&held, TraversalDirection::In);
        let read = Box::pin(server.inventory_of_types(&resolved, at, end)).await?;
        let sources: Vec<_> = read
            .edges(&held, EdgeKind::HasType, TraversalDirection::In)
            .map(|edge| edge.from.as_str())
            .collect();
        assert!(
            matches!(sources[..], [one] if one.ends_with("#caller")),
            "{sources:?}"
        );
        server.engine_pool().await.shutdown().await;
        let requests = std::fs::read_to_string(beside.path().join("requests"))?;
        let questions = requests
            .lines()
            .filter(|one| one.starts_with("textDocument/"));
        asked.push(questions.count());
    }
    assert_eq!(asked[0], asked[1]);
    Ok(())
}

/// The global index answers and holds no such package: the installed sources name the target.
#[cfg(unix)]
#[tokio::test]
async fn a_package_the_index_does_not_hold_is_named_from_its_installed_sources()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::routing::{get, post};
    use serde_json::{Value, json};

    use crate::server::candidates::graph_query::tests;

    let mut stats = tests::graph_capabilities(&["cargo"], &[]);
    stats["capabilities"]["supported_features"] =
        json!(["search", "symbols", "declarations", "sources"]);
    let asked = Arc::new(AtomicUsize::new(0));
    let positions = Arc::clone(&asked);
    let index = axum::Router::new()
        .route(
            "/rift/v1/stats",
            get(move || async move { tests::json_response(&stats) }),
        )
        .route(
            "/rift/v1/sources",
            post(move |bytes: axum::body::Bytes| async move {
                let request: Value = serde_json::from_slice(&bytes).expect("declaration request");
                let missing: Vec<_> = request["positions"]
                    .as_array()
                    .expect("positions")
                    .iter()
                    .map(|position| json!({"outcome": "missing", "position": position}))
                    .collect();
                positions.fetch_add(missing.len(), Ordering::Relaxed);
                tests::json_response(&json!({ "results": missing }))
            }),
        );
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let global = format!(
        "endpoint='http://{}/rift'\nattempts=1",
        listener.local_addr()?
    );
    let service = tokio::spawn(async move { axum::serve(listener, index).await });

    let (directory, cache) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let root = directory.path().canonicalize()?;
    tests::dependency_inventory::two_release_workspace(&root, cache.path(), &global)?;
    let server = RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    let published = Arc::clone(&server.published.read().await.current);
    let resolved = ResolvedWorkspace::current(published, std::time::Duration::ZERO);
    let keep = SymbolAddress::parse("rift://symbol/rust/old#keep")?;
    let end = tokio::time::Instant::now() + SPELLED_READ_MAX;
    let at = (&keep, TraversalDirection::Out);
    let read =
        Box::pin(server.inventory_for_kind(&resolved, EdgeKind::HasType, at, None, end)).await?;
    let types: BTreeSet<_> = read
        .edges(&keep, EdgeKind::HasType, TraversalDirection::Out)
        .map(|edge| edge.to.as_str())
        .collect();
    assert!(asked.load(Ordering::Relaxed) > 0, "the index was asked");
    assert!(
        types.contains("rift://symbol/rust/serde_json/value#Value"),
        "{types:?}: {:?}",
        read.warnings
    );
    server.engine_pool().await.shutdown().await;
    service.abort();
    Ok(())
}

/// A question that needs the edges of the whole project while another one assembles them waits
/// for that result and holds no place. An assembly whose question has ended keeps its turn.
#[tokio::test]
async fn the_edges_of_the_project_are_assembled_by_one_question_at_a_time()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use std::time::Duration;

    const STEP_MAX: Duration = Duration::from_secs(60);
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    crate::server::hermetic_workspace(&root, "[global]\nenabled=false\n")?;
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='assembled'\nversion='0.1.0'\n[lib]\npath='lib.rs'\n",
    )?;
    std::fs::write(
        root.join("lib.rs"),
        "pub fn called() {}\npub fn caller() { called() }\n",
    )?;
    let limits = rift_index::WorkspaceIndexLimits::default();
    for ends_early in [false, true] {
        let mut server = RiftMcp::build_settled(&root, limits).await?;
        server.lanes = crate::blocking::WorkerLanes::isolated(1);
        let reads = Arc::clone(&server.published.read().await.current.reads);
        assert!(!reads.holds_edges());
        let question = {
            let (server, reads) = (server.clone(), Arc::clone(&reads));
            async move { server.assembled_edges(&reads).await }
        };
        if ends_early {
            // The thread of the lane is taken, so the assembly cannot end yet.
            let (release, held) = std::sync::mpsc::channel::<()>();
            server.lanes.read.rayon_pool.spawn(move || {
                let _ = held.recv_timeout(STEP_MAX);
            });
            let question = tokio::spawn(question);
            tokio::time::timeout(STEP_MAX, async {
                while !reads.holds_edges() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await?;
            question.abort();
            assert!(question.await.is_err(), "the question ended");
            let turn = reads.edge_assembly();
            assert!(turn.try_lock().is_err(), "its assembly goes on");
            release.send(())?;
            drop(tokio::time::timeout(STEP_MAX, turn.lock_owned()).await?);
        } else {
            let turn = reads.edge_assembly().lock_owned().await;
            let mut question = tokio::spawn(question);
            let early = tokio::time::timeout(Duration::from_millis(200), &mut question).await;
            assert!(early.is_err(), "it waits for the running assembly");
            assert_eq!(server.lanes.read.operations.available_permits(), 1);
            reads.edges()?;
            drop(turn);
            tokio::time::timeout(STEP_MAX, question).await???;
        }
        server.validation.cancellation.cancel();
    }
    Ok(())
}

#[test]
fn engine_inventory_refuses_a_failed_start_before_admitting_static_edges() {
    use rift_error::errors::lsp;

    for failure in [
        lsp::engine_program_absolute()
            .program("/work/example-project/server")
            .error(),
        lsp::engine_program_empty().error(),
        lsp::engine_launch_failed()
            .program("server")
            .reason("timed out writing initialized")
            .source(std::io::Error::other("write timed out"))
            .error(),
    ] {
        let expected = failure.to_string();
        let mut read = InventoryRead::default();
        let refused = EngineCoverage::default()
            .admit(&mut read, Err(failure))
            .expect_err("start failure");
        assert_eq!(refused.to_string(), expected);
    }
    let mut read = InventoryRead::default();
    let timeout = lsp::engine_timed_out()
        .method("textDocument/references")
        .timeout_ms(500_u64)
        .error();
    EngineCoverage::default()
        .admit(&mut read, Err(timeout))
        .expect("an exchange can leave partial edges");
    assert!(read.partial);
}
