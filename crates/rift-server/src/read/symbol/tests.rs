use super::*;
use rift_core::{SourceVisibility, TextFileInclusion};
use rift_error::errors;
use rift_index::WorkspaceIndexLimits;
use rift_protocol::configuration::HistoryConfiguration;
use rift_protocol::mcp_edges::SymbolEdgesResult;
use rift_protocol::read::SymbolAddress;
use rift_protocol::revision::Revision;
use rift_protocol::symbol_read::{SymbolCandidatesParams, SymbolCandidatesResult};

mod manifests;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const OVERLOADS: &str = "/** First overload. */\nexport declare function open(path: string): void;\n/** Second overload. */\nexport declare function open(path: number): void;\n";

/// A JavaScript package whose `open` has three declarations, and the service over it.
fn service(directory: &std::path::Path, metadata: bool) -> TestResult<ReadService> {
    if metadata {
        std::fs::write(
            directory.join("package.json"),
            r#"{"name":"beacon","version":"1.0.0","main":"index.js","types":"index.d.ts"}"#,
        )?;
    }
    std::fs::write(
        directory.join("index.js"),
        "/** Implementation. */\nexport function open(path) {}\n",
    )?;
    std::fs::write(directory.join("index.d.ts"), OVERLOADS)?;
    build(directory)
}

fn build(directory: &std::path::Path) -> TestResult<ReadService> {
    Ok(ReadService::build(
        directory,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
        HistoryConfiguration::default(),
    )?)
}

#[test]
fn flow_context_revision_failure_names_the_context_source() -> TestResult {
    use rift_protocol::context::{LocalContext, ResolverInputs};
    use rift_protocol::mcp_flows::FlowsToolParams;
    let directory = tempfile::tempdir()?;
    let mut service = service(directory.path(), true)?;
    let served = "1f2080e4".repeat(5);
    let selected = "038ba410".repeat(5);
    service.revision = Some(rift_protocol::read::RevisionId(served.clone()));
    let source = rift_protocol::identity::SourceAddress::parse(&format!(
        "rift://source?namespace=local&project=local&worktree=local&revision={selected}&path=index.js"
    ))?;
    let context = LocalContext::capture(source.clone(), ResolverInputs::default())
        .map_err(|reason| format!("context: {reason:?}"))?;
    let params: FlowsToolParams = serde_json::from_value(serde_json::json!({
        "from": "rift://symbol/javascript/beacon#open",
        "to": "rift://symbol/javascript/beacon#open"
    }))?;
    let error = service
        .flows_in_context(
            &params,
            &context,
            &rift_index::ProviderClaims::default(),
            |record| record,
            None,
        )
        .expect_err("context belongs to another revision");
    assert_eq!(error.slug(), errors::server::read_invalid::SLUG);
    let message = error.to_string();
    assert!(message.contains(source.as_str()), "{message}");
    assert!(message.contains(&selected), "{message}");
    assert!(message.contains(&served), "{message}");
    Ok(())
}

fn open_identity(service: &ReadService) -> TestResult<SymbolAddress> {
    let matched = service.index.symbols("open")?[0];
    let identity = service
        .index
        .assembled_symbol(matched)?
        .identity()
        .ok_or("canonical identity")?
        .as_str()
        .to_owned();
    Ok(SymbolAddress::parse(&(identity)).expect("canonical symbol FQDN"))
}

fn presence(service: &ReadService, fqdn: &str) -> TestResult<SymbolPresence> {
    Ok(service.symbol_presence(&SymbolAddress::parse(fqdn)?, None)?)
}

fn open_candidates(revision: Option<Revision>) -> TestResult<SymbolCandidatesParams> {
    let mut request: SymbolCandidatesParams = serde_json::from_value(serde_json::json!({
        "fqdn": "rift://symbol/javascript/beacon#open",
        "include": ["signatures", "documentation"],
        "max_results": 1,
    }))?;
    request.revision = revision;
    Ok(request)
}

fn source_pages(
    reads: &ReadService,
    id: &SymbolAddress,
    page: u64,
    max_results: u64,
    revision: Option<Revision>,
) -> TestResult<Vec<rift_protocol::source_bytes::SourceRead>> {
    let request = SymbolCandidatesParams {
        fqdn: id.clone(),
        page,
        max_results,
        revision,
        source: None,
        binding: None,
        include: std::collections::BTreeSet::default(),
    };
    let SymbolCandidatesResult { candidates, .. } =
        reads.symbol_candidates(&request, &reads.local_context()?)?;
    let mut sources = Vec::new();
    for source in candidates
        .into_iter()
        .flat_map(|candidate| candidate.sources)
    {
        let path = crate::read::source_bytes::publication_path(&source.uri)?;
        sources.extend(reads.publication_sources(
            &path,
            std::iter::once(source.uri.range().cloned().ok_or("candidate range")?),
        )?);
    }
    Ok(sources)
}

#[test]
fn file_declarations_match_the_full_declaration_directory() -> TestResult {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("index.ts");
    let source = r#"
        import { mkdirSync, rmSync } from "node:fs";
        const root = import.meta.dir + "/suite";
        rmSync(root, { recursive: true, force: true });
        mkdirSync(root, { recursive: true });
        export function known() { return 1; }
        export function nearby() { return known(); }
    "#;
    std::fs::write(&path, source)?;
    let reads = build(directory.path())?;
    let id = SymbolAddress::parse("rift://symbol/typescript/index#known")?;
    let direct = source_pages(&reads, &id, 1, 1, None)?;
    assert!(!direct.is_empty(), "known declaration has a source");
    let pinned = source_pages(&reads, &id, 1, 1, Some(reads.served_revision()?))?;
    assert_eq!(direct, pinned);

    std::fs::write(&path, source.replace("return 1", "return 2"))?;
    let cold = build(directory.path())?;
    let changes =
        rift_index::PathChanges::between(&reads.workspace_states(), &cold.workspace_states());
    let current = reads.rebuilt(&changes)?;
    let fresh = source_pages(&current, &id, 1, 1, None)?;
    assert_ne!(fresh, direct);
    let rebuilt = source_pages(&cold, &id, 1, 1, Some(cold.served_revision()?))?;
    assert_eq!(fresh, rebuilt);
    Ok(())
}

#[test]
fn candidate_pages_after_edit_match_cold_pages_without_building_lexical_units() -> TestResult {
    let directory = tempfile::tempdir()?;
    let previous = service(directory.path(), true)?;
    std::fs::write(
        directory.path().join("index.d.ts"),
        OVERLOADS.replace("First overload", "Edited overload"),
    )?;
    let cold = build(directory.path())?;
    let changes =
        rift_index::PathChanges::between(&previous.workspace_states(), &cold.workspace_states());
    assert_eq!(changes.len(), 1);
    let edited = previous.rebuilt(&changes)?;
    let mut params = open_candidates(Some(edited.served_revision()?))?;
    let mut cold_params = open_candidates(Some(cold.served_revision()?))?;
    let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
        .capture("trace")
        .install()?;
    for page in 1..=2 {
        params.page = page;
        cold_params.page = page;
        let answer = edited.symbol_candidates(&params, &edited.local_context()?)?;
        assert!(matches!(answer, SymbolCandidatesResult { .. }));
        assert_eq!(
            answer,
            cold.symbol_candidates(&cold_params, &cold.local_context()?)?
        );
    }
    assert!(
        drain
            .queued_records()
            .iter()
            .all(|record| record.operation() != "index.lexical_units")
    );
    assert!(!edited.index_documents().is_empty());
    drop(recorder);
    assert!(
        drain
            .queued_records()
            .iter()
            .any(|record| record.operation() == "index.lexical_units")
    );
    Ok(())
}

#[test]
fn a_tree_revision_the_service_no_longer_serves_refuses() -> TestResult {
    let directory = tempfile::tempdir()?;
    let service = service(directory.path(), true)?;
    let served = service.served_revision()?;
    assert!(matches!(
        service.symbol_candidates(
            &open_candidates(Some(served.clone()))?,
            &service.local_context()?
        )?,
        SymbolCandidatesResult { .. }
    ));
    let id = open_identity(&service)?;
    assert_eq!(
        service.symbol_presence(&id, Some(&served))?,
        SymbolPresence::Found(served)
    );
    let other = Revision::tree("0000000000000000.1")?;
    let refused = service
        .symbol_candidates(
            &open_candidates(Some(other.clone()))?,
            &service.local_context()?,
        )
        .expect_err("another tree is not served");
    assert_eq!(refused.slug(), errors::server::read_revision_unserved::SLUG);
    let refused = service
        .symbol_presence(&id, Some(&other))
        .expect_err("another tree is not served");
    assert_eq!(refused.slug(), errors::server::read_revision_unserved::SLUG);
    Ok(())
}

#[test]
fn a_miss_needs_complete_identity_coverage() -> TestResult {
    for metadata in [true, false] {
        let directory = tempfile::tempdir()?;
        let service = service(directory.path(), metadata)?;
        let result = presence(&service, "rift://symbol/javascript/beacon#missing")?;
        if metadata {
            assert!(matches!(result, SymbolPresence::Missing(_)));
        } else {
            assert_eq!(result, insufficient());
        }
    }
    Ok(())
}

fn insufficient() -> SymbolPresence {
    SymbolPresence::Unavailable(SymbolUnavailableReason::NoResultsFound)
}

#[test]
fn a_symbol_with_a_long_name_is_found() -> TestResult {
    let directory = tempfile::tempdir()?;
    let name = "x".repeat(4097);
    std::fs::write(
        directory.path().join("package.json"),
        r#"{"name":"beacon","version":"1.0.0","main":"index.js"}"#,
    )?;
    std::fs::write(
        directory.path().join("index.js"),
        format!("export function {name}() {{}}\n"),
    )?;
    let service = build(directory.path())?;
    let matched = service.index.symbols(&name)?[0];
    let assembled = service.index.assembled_symbol(matched)?;
    let identity = assembled
        .identity()
        .ok_or("the long declaration has an established identity")?
        .as_str()
        .to_owned();
    assert!(matches!(
        presence(&service, &identity)?,
        SymbolPresence::Found(_)
    ));
    Ok(())
}

/// A Cargo package `beacon` whose library declares `config`, beside every kind of target
/// a library namespace never reaches: a binary with its own module, a second binary, an
/// example, an integration test, a benchmark, a build script, and a `[[bin]]` at a
/// manifest-named path.
fn rust_package(directory: &std::path::Path, library: &str) -> TestResult {
    let write = |path: &str, text: &str| -> TestResult {
        let path = directory.join(path);
        std::fs::create_dir_all(path.parent().ok_or("parent")?)?;
        std::fs::write(path, text)?;
        Ok(())
    };
    write(
        "Cargo.toml",
        "[package]\nname = 'beacon'\nversion = '0.1.0'\nedition = '2024'\n\n[[bin]]\nname = 'tool'\npath = 'tools/tool.rs'\n",
    )?;
    write("src/lib.rs", library)?;
    write("src/config.rs", "pub fn load_config() {}\n")?;
    write("src/main.rs", "mod cli;\n\nfn main() {}\n")?;
    write("src/cli.rs", "pub fn parse_arguments() {}\n")?;
    write("src/bin/other.rs", "fn main() {}\n")?;
    write("examples/demo/main.rs", "fn main() {}\n")?;
    write("tests/round_trip.rs", "#[test]\nfn round_trip() {}\n")?;
    write("benches/load.rs", "fn main() {}\n")?;
    write("build.rs", "fn main() {}\n")?;
    write("tools/tool.rs", "fn main() {}\n")?;
    Ok(())
}

fn rust_miss(service: &ReadService) -> TestResult<SymbolPresence> {
    presence(service, "rift://symbol/rust/beacon/config#load_confg")
}

// Declarations in binaries, examples, integration tests and benchmarks take the crate
// name Cargo gives to their target.
#[test]
fn declarations_of_other_targets_take_their_crate_names() -> TestResult {
    let directory = tempfile::tempdir()?;
    rust_package(directory.path(), "pub mod config;\n")?;
    let service = build(directory.path())?;
    for address in [
        "rift://symbol/rust/beacon#main",
        "rift://symbol/rust/beacon/cli#parse_arguments",
        "rift://symbol/rust/other#main",
        "rift://symbol/rust/tool#main",
        "rift://symbol/rust/demo#main",
        "rift://symbol/rust/round_trip#round_trip",
        "rift://symbol/rust/load#main",
    ] {
        let result = presence(&service, address)?;
        assert!(
            matches!(result, SymbolPresence::Found(_)),
            "{address}: {result:?}"
        );
    }
    Ok(())
}

// An exact miss in a package with binary targets answers missing.
#[test]
fn a_rust_miss_beside_binary_targets_answers_missing() -> TestResult {
    let directory = tempfile::tempdir()?;
    rust_package(directory.path(), "pub mod config;\n")?;
    let service = build(directory.path())?;
    let result = rust_miss(&service)?;
    assert!(
        matches!(result, SymbolPresence::Missing(_)),
        "an absent library identity is a definite miss: {result:?}"
    );
    Ok(())
}

#[test]
fn a_rust_miss_with_a_library_file_that_failed_analysis_stays_unavailable() -> TestResult {
    let directory = tempfile::tempdir()?;
    rust_package(directory.path(), "pub mod config;\npub fn broken( {}\n")?;
    let service = build(directory.path())?;
    assert_eq!(rust_miss(&service)?, insufficient());
    Ok(())
}

/// The `beacon` package beside a package `other` whose library root failed analysis.
fn rust_package_beside_a_broken_package(directory: &std::path::Path) -> TestResult {
    rust_package(directory, "pub mod config;\n")?;
    std::fs::create_dir_all(directory.join("other/src"))?;
    std::fs::write(
        directory.join("other/Cargo.toml"),
        "[package]\nname = 'other'\nversion = '0.1.0'\nedition = '2024'\n",
    )?;
    std::fs::write(directory.join("other/src/lib.rs"), "pub fn broken( {}\n")?;
    Ok(())
}

// A file that failed analysis in another package leaves this package's coverage whole: an
// exact miss here is a definite miss, not a refusal.
#[test]
fn a_rust_miss_beside_a_broken_package_answers_missing() -> TestResult {
    let directory = tempfile::tempdir()?;
    rust_package_beside_a_broken_package(directory.path())?;
    let service = build(directory.path())?;
    let result = rust_miss(&service)?;
    assert!(
        matches!(result, SymbolPresence::Missing(_)),
        "a miss in a whole package is definite: {result:?}"
    );
    Ok(())
}

// The broken package itself cannot establish absence.
#[test]
fn a_rust_miss_inside_the_broken_package_stays_unavailable() -> TestResult {
    let directory = tempfile::tempdir()?;
    rust_package_beside_a_broken_package(directory.path())?;
    let service = build(directory.path())?;
    assert_eq!(
        presence(&service, "rift://symbol/rust/other#missing")?,
        insufficient()
    );
    Ok(())
}

// The broken package leaves the Rust candidates undecided. A read of an address without a
// declaration still answers: no candidate and the closest addresses, or no syntax rows.
#[test]
fn reads_of_a_rust_miss_beside_a_broken_package_answer() -> TestResult {
    use rift_search::sparql::{
        GraphDataset, GraphLimits, QueryCancellation, SymbolSelection, SyntaxSelection,
    };
    let directory = tempfile::tempdir()?;
    rust_package_beside_a_broken_package(directory.path())?;
    let service = build(directory.path())?;
    let absent = "rift://symbol/rust/beacon/config#load_confg";
    let request: SymbolCandidatesParams =
        serde_json::from_value(serde_json::json!({ "fqdn": absent }))?;
    let mut missing = service.symbol_candidates(&request, &service.local_context()?)?;
    assert!(missing.candidates.is_empty(), "{missing:?}");
    assert_eq!(
        missing.closest.first().map(SymbolAddress::as_str),
        Some("rift://symbol/rust/beacon/config#load_config"),
        "{missing:?}"
    );
    missing.closest.clear();
    let held = service.held_symbol_candidates(&request, &service.local_context()?)?;
    assert_eq!(held, missing, "the closest symbols alone are left out");
    let mut dataset = GraphDataset::builder(GraphLimits::default());
    service.local_search_view_input()?.project_syntax_elements(
        &service,
        SyntaxSelection {
            unit: None,
            symbols: SymbolSelection::Identified(absent),
            source: false,
        },
        &mut dataset,
        &QueryCancellation::new(),
        std::time::Instant::now() + std::time::Duration::from_secs(60),
    )?;
    assert_eq!(dataset.build().triple_count(), 0);
    Ok(())
}

// The absence of an address in the broken package stays open. A graph read of the address
// still answers, without a row.
#[test]
fn graph_reads_of_a_rust_miss_inside_the_broken_package_have_no_rows() -> TestResult {
    use rift_search::sparql::{
        GraphDataset, GraphLimits, QueryCancellation, SymbolSelection, SyntaxSelection,
    };
    let directory = tempfile::tempdir()?;
    rust_package_beside_a_broken_package(directory.path())?;
    let service = build(directory.path())?;
    let input = service.local_search_view_input()?;
    let absent = SymbolSelection::Identified("rift://symbol/rust/other#missing");
    let cancellation = QueryCancellation::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let mut dataset = GraphDataset::builder(GraphLimits::default());
    input.project_symbols(&service, absent, &mut dataset, &cancellation, deadline)?;
    let syntax = SyntaxSelection {
        unit: None,
        symbols: absent,
        source: false,
    };
    input.project_syntax_elements(&service, syntax, &mut dataset, &cancellation, deadline)?;
    assert_eq!(dataset.build().triple_count(), 0);
    Ok(())
}

// A broken Rust file no package reaches cannot be charged to one package, so it keeps every
// Rust miss unavailable.
#[test]
fn a_broken_rust_file_under_no_manifest_keeps_every_rust_miss_unavailable() -> TestResult {
    let directory = tempfile::tempdir()?;
    rust_package(directory.path(), "pub mod config;\n")?;
    std::fs::create_dir_all(directory.path().join("stray"))?;
    std::fs::write(
        directory.path().join("stray/broken.rs"),
        "pub fn broken( {}\n",
    )?;
    let service = build(directory.path())?;
    assert_eq!(rust_miss(&service)?, insufficient());
    Ok(())
}

// A module file whose declaring library file failed analysis is reached by no library
// namespace. The binary declares that same library file, so the binary does not reach the
// module either: its declarations may be library items.
#[test]
fn a_rust_miss_with_a_module_its_library_parent_hides_stays_unavailable() -> TestResult {
    let directory = tempfile::tempdir()?;
    rust_package(directory.path(), "pub mod config;\npub mod nested;\n")?;
    std::fs::write(
        directory.path().join("src/main.rs"),
        "mod cli;\nmod nested;\n\nfn main() {}\n",
    )?;
    std::fs::write(
        directory.path().join("src/nested.rs"),
        "pub mod inner;\npub fn broken( {}\n",
    )?;
    std::fs::create_dir_all(directory.path().join("src/nested"))?;
    std::fs::write(
        directory.path().join("src/nested/inner.rs"),
        "pub fn hidden() {}\n",
    )?;
    let service = build(directory.path())?;
    assert_eq!(rust_miss(&service)?, insufficient());
    Ok(())
}

#[test]
fn a_rust_file_no_target_reaches_leaves_a_definite_miss() -> TestResult {
    let directory = tempfile::tempdir()?;
    rust_package(directory.path(), "pub mod config;\n")?;
    std::fs::write(
        directory.path().join("src/orphan.rs"),
        "pub fn unreached() {}\n",
    )?;
    let service = build(directory.path())?;
    let result = rust_miss(&service)?;
    assert!(
        matches!(result, SymbolPresence::Missing(_)),
        "an unreached Rust file leaves a definite library miss: {result:?}"
    );
    Ok(())
}

// A module both the library and a binary declare is a library module: its declarations
// keep their library identities, and the binary does not hide them.
#[test]
fn a_module_a_library_and_a_binary_share_keeps_its_library_identity() -> TestResult {
    let directory = tempfile::tempdir()?;
    rust_package(directory.path(), "pub mod config;\n")?;
    std::fs::write(
        directory.path().join("src/main.rs"),
        "mod cli;\nmod config;\n\nfn main() {}\n",
    )?;
    let service = build(directory.path())?;
    assert!(matches!(
        presence(&service, "rift://symbol/rust/beacon/config#load_config")?,
        SymbolPresence::Found(_)
    ));
    assert!(matches!(rust_miss(&service)?, SymbolPresence::Missing(_)));
    Ok(())
}

/// The `beacon` package with a valid file no target reaches, beside a nested package `other`
/// whose library walk is open: it declares a module whose file is absent, and holds a valid
/// file no target reaches.
fn rust_package_beside_an_open_package(directory: &std::path::Path) -> TestResult {
    rust_package(directory, "pub mod config;\n")?;
    let write = |path: &str, text: &str| -> TestResult {
        let path = directory.join(path);
        std::fs::create_dir_all(path.parent().ok_or("parent")?)?;
        std::fs::write(path, text)?;
        Ok(())
    };
    write("tests/fixtures/valid.rs", "pub fn answer() -> u8 { 42 }\n")?;
    write(
        "other/Cargo.toml",
        "[package]\nname = 'other'\nversion = '0.1.0'\nedition = '2024'\n",
    )?;
    write("other/src/lib.rs", "pub mod absent;\n")?;
    write("other/src/stray.rs", "pub fn stray() {}\n")?;
    Ok(())
}

// Cargo closes each package's targets over its own module tree. A file no target of
// `beacon` reaches cannot hold a `beacon` library item while `beacon`'s own walk is closed,
// whatever another package leaves open.
#[test]
fn a_rust_miss_beside_an_open_package_answers_missing() -> TestResult {
    let directory = tempfile::tempdir()?;
    rust_package_beside_an_open_package(directory.path())?;
    let service = build(directory.path())?;
    let result = presence(&service, "rift://symbol/rust/beacon#absent")?;
    assert!(
        matches!(result, SymbolPresence::Missing(_)),
        "a miss in a closed package is definite: {result:?}"
    );
    Ok(())
}

// The open package's unreached file may hold one of its library items.
#[test]
fn a_rust_miss_inside_an_open_package_stays_unavailable() -> TestResult {
    let directory = tempfile::tempdir()?;
    rust_package_beside_an_open_package(directory.path())?;
    let service = build(directory.path())?;
    assert_eq!(
        presence(&service, "rift://symbol/rust/other#missing")?,
        insufficient()
    );
    Ok(())
}

// A file under no package cannot be charged to one, so while a walk is open it keeps every
// Rust miss unavailable.
#[test]
fn an_unreached_file_under_no_package_with_an_open_walk_keeps_rust_misses_unavailable() -> TestResult
{
    let directory = tempfile::tempdir()?;
    rust_package_beside_an_open_package(&directory.path().join("beacon"))?;
    std::fs::create_dir_all(directory.path().join("stray"))?;
    std::fs::write(
        directory.path().join("stray/valid.rs"),
        "pub fn answer() -> u8 { 42 }\n",
    )?;
    let service = build(directory.path())?;
    assert_eq!(
        presence(&service, "rift://symbol/rust/beacon#absent")?,
        insufficient()
    );
    Ok(())
}

/// The `beacon` package beside nested packages whose library no walk covers: two packages
/// that share the library name `dup`, and a package `ghost` whose library root is absent.
fn rust_package_beside_unwalked_libraries(directory: &std::path::Path) -> TestResult {
    rust_package(directory, "pub mod config;\n")?;
    let write = |path: &str, text: &str| -> TestResult {
        let path = directory.join(path);
        std::fs::create_dir_all(path.parent().ok_or("parent")?)?;
        std::fs::write(path, text)?;
        Ok(())
    };
    for package in ["dup1", "dup2"] {
        write(
            &format!("{package}/Cargo.toml"),
            "[package]\nname = 'dup'\nversion = '0.1.0'\nedition = '2024'\n",
        )?;
        write(&format!("{package}/src/lib.rs"), "pub fn present() {}\n")?;
    }
    write(
        "ghost/Cargo.toml",
        "[package]\nname = 'ghost'\nversion = '0.1.0'\nedition = '2024'\n\n[lib]\npath = 'src/absent.rs'\n",
    )?;
    write("ghost/src/present.rs", "pub fn present() {}\n")?;
    Ok(())
}

fn assert_insufficient(service: &ReadService, fqdn: &str) -> TestResult {
    assert_eq!(presence(service, fqdn)?, insufficient());
    Ok(())
}

// Two packages declare the library `dup`, so neither library is walked: their items carry
// no identity and a read of one cannot claim a complete miss.
#[test]
fn a_rust_miss_in_a_library_name_two_packages_share_stays_unavailable() -> TestResult {
    let directory = tempfile::tempdir()?;
    rust_package_beside_unwalked_libraries(directory.path())?;
    let service = build(directory.path())?;
    assert_insufficient(&service, "rift://symbol/rust/dup#present")?;
    let result = presence(&service, "rift://symbol/rust/beacon#absent")?;
    assert!(
        matches!(result, SymbolPresence::Missing(_)),
        "a miss in a walked closed package is definite: {result:?}"
    );
    Ok(())
}

// A library root the index does not hold is never walked: the package's other files may
// be its library modules.
#[test]
fn a_rust_miss_in_a_package_whose_library_root_is_absent_stays_unavailable() -> TestResult {
    let directory = tempfile::tempdir()?;
    rust_package_beside_unwalked_libraries(directory.path())?;
    let service = build(directory.path())?;
    assert_insufficient(&service, "rift://symbol/rust/ghost#present")
}

// Cargo infers a library from a root that exists on disk, captured or not. A gitignored
// inferred root still makes a library no walk covers; a binary-only package whose inferred
// root is verified absent has none, and stays closed.
#[test]
fn a_rust_miss_in_a_package_whose_inferred_library_root_is_ignored_stays_unavailable() -> TestResult
{
    let directory = tempfile::tempdir()?;
    rust_package(directory.path(), "pub mod config;\n")?;
    let write = |path: &str, text: &str| -> TestResult {
        let path = directory.path().join(path);
        std::fs::create_dir_all(path.parent().ok_or("parent")?)?;
        std::fs::write(path, text)?;
        Ok(())
    };
    write(
        "hidden/Cargo.toml",
        "[package]\nname = 'hidden'\nversion = '0.1.0'\nedition = '2024'\n",
    )?;
    write("hidden/.gitignore", "src/lib.rs\n")?;
    write("hidden/src/lib.rs", "pub mod item;\n")?;
    write("hidden/src/item.rs", "pub fn present() {}\n")?;
    write(
        "binary/Cargo.toml",
        "[package]\nname = 'binary'\nversion = '0.1.0'\nedition = '2024'\n",
    )?;
    write("binary/src/main.rs", "fn main() {}\n")?;
    write("binary/src/extra.rs", "pub fn extra() {}\n")?;
    let service = build(directory.path())?;
    assert_insufficient(&service, "rift://symbol/rust/hidden/item#absent")?;
    assert_insufficient(&service, "rift://symbol/rust/hidden#absent")?;
    let result = presence(&service, "rift://symbol/rust/binary#absent")?;
    assert!(
        matches!(result, SymbolPresence::Missing(_)),
        "a binary-only package stays closed: {result:?}"
    );
    Ok(())
}

#[test]
fn candidates_group_typescript_overloads_and_keep_source_metadata() -> TestResult {
    let directory = tempfile::tempdir()?;
    std::fs::write(
        directory.path().join("index.ts"),
        "/** Text. */\nexport function open(value: string): string;\n/** Number. */\nexport function open(value: number): string;\nexport function open(value: unknown): string { return String(value); }\n",
    )?;
    let service = build(directory.path())?;
    let mut request: SymbolCandidatesParams = serde_json::from_value(serde_json::json!({
        "fqdn":"rift://symbol/typescript/index#open", "include":["signatures","documentation"]
    }))?;
    let SymbolCandidatesResult {
        candidates,
        pagination,
        ..
    } = service.symbol_candidates(&request, &service.local_context()?)?;
    assert_eq!(pagination.total, 3, "the page counts sources");
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].sources.len(), 3);
    assert!(
        candidates[0]
            .sources
            .iter()
            .all(|source| !source.signatures.is_empty())
    );
    assert_eq!(
        candidates[0]
            .sources
            .iter()
            .map(|source| source.documentation.len())
            .sum::<usize>(),
        2
    );
    request.source = Some(candidates[0].sources[0].uri.clone());
    let SymbolCandidatesResult {
        candidates: selected,
        ..
    } = service.symbol_candidates(&request, &service.local_context()?)?;
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].sources, vec![candidates[0].sources[0].clone()]);
    Ok(())
}

/// Many symbols of one file are placed as each alone, from one scan of the file.
#[test]
fn symbols_of_one_file_are_placed_from_one_scan() -> TestResult {
    let directory = tempfile::tempdir()?;
    let text = (0..20)
        .map(|index| format!("export function f{index}() {{\n  return {index};\n}}\n"))
        .collect::<Vec<_>>()
        .concat();
    std::fs::write(directory.path().join("index.ts"), text)?;
    std::fs::write(directory.path().join("other.ts"), "\nexport class A {}\n")?;
    let service = build(directory.path())?;
    let context = service.local_context()?;
    let mut requests = Vec::<SymbolCandidatesParams>::new();
    for name in (0..20)
        .map(|index| format!("index#f{index}"))
        .chain(["other#A".to_owned()])
    {
        let fqdn = format!("rift://symbol/typescript/{name}");
        requests.push(serde_json::from_value(serde_json::json!({ "fqdn": fqdn }))?);
    }
    let scanned = || crate::file_lines::SCANNED_TEXTS.get();
    let before = scanned();
    let mut together = Vec::new();
    for request in &requests {
        together.push(service.held_symbol_candidates(request, &context)?);
    }
    service.place_sources(&mut together);
    assert_eq!(scanned() - before, 2, "one scan for each file");
    assert_eq!(together[3].candidates[0].sources[0].line, Some(10));
    assert_eq!(together[20].candidates[0].sources[0].line, Some(2));
    for (request, placed) in requests.iter().zip(&together) {
        assert_eq!(*placed, service.symbol_candidates(request, &context)?);
    }
    Ok(())
}

// The project reads no publication of the Rust standard library, so a standard library
// address answers the library and its version instead of an empty result.
#[test]
fn a_standard_library_address_answers_its_library_not_an_empty_result() -> TestResult {
    let directory = tempfile::tempdir()?;
    rust_package(
        directory.path(),
        "pub mod config;\n\npub fn load() -> core::result::Result<(), ()> { Ok(()) }\n",
    )?;
    std::fs::write(
        directory.path().join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"1.98.0\"\n",
    )?;
    let service = build(directory.path())?;
    let read = |address: &str| -> TestResult<SymbolCandidatesResult> {
        let request: SymbolCandidatesParams =
            serde_json::from_value(serde_json::json!({ "fqdn": address }))?;
        Ok(service.symbol_candidates(&request, &service.local_context()?)?)
    };
    let standard = read("rift://symbol/rust/core/result#Result")?;
    assert!(standard.candidates.is_empty(), "{standard:?}");
    assert_eq!(
        standard.library,
        Some(rift_protocol::symbol_read::SymbolLibrary {
            name: "rust".to_owned(),
            version: Some("1.98.0".to_owned()),
        })
    );
    assert!(standard.closest.is_empty(), "{standard:?}");
    let missing = read("rift://symbol/rust/beacon/config#load_confg")?;
    assert!(missing.candidates.is_empty(), "{missing:?}");
    assert_eq!(missing.library, None);
    assert_eq!(
        missing
            .closest
            .iter()
            .map(SymbolAddress::as_str)
            .collect::<Vec<_>>(),
        [
            "rift://symbol/rust/beacon/config#load_config",
            "rift://symbol/rust/beacon/config",
        ],
        "{missing:?}"
    );
    let found = read("rift://symbol/rust/beacon#load")?;
    assert_eq!(found.candidates.len(), 1, "{found:?}");
    assert_eq!(found.library, None);
    assert!(found.closest.is_empty(), "{found:?}");
    Ok(())
}

#[test]
fn python_library_versions_recheck_both_project_marker_spellings() -> TestResult {
    for version in ["version", "version_info"] {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        std::fs::write(root.join("main.py"), "def main(): pass\n")?;
        std::fs::create_dir(root.join(".venv"))?;
        let marker = root.join(".venv/pyvenv.cfg");
        std::fs::write(&marker, format!("{version} = 3.11.4\n"))?;
        let service = build(root)?;
        let request = serde_json::from_value(serde_json::json!({
            "fqdn": "rift://symbol/python/json#loads"
        }))?;
        let read = || -> TestResult<Option<String>> {
            let answer = service.symbol_candidates(&request, &service.local_context()?)?;
            Ok(answer.library.ok_or("Python library")?.version)
        };
        assert_eq!(read()?.as_deref(), Some("3.11.4"));
        std::fs::write(&marker, format!("{version} = 3.12.1\n"))?;
        assert_eq!(read()?, None);
        std::fs::write(&marker, format!("{version} = 3.11.4\n"))?;
        assert_eq!(read()?.as_deref(), Some("3.11.4"));
    }
    Ok(())
}

#[test]
fn one_cancellable_marker_observation_per_missing_library_batch() -> TestResult {
    use crate::dependency::FILE_OPENS;
    use rift_protocol::configuration::ByteSize;

    let directory = tempfile::tempdir()?;
    let root = directory.path();
    std::fs::write(root.join("main.py"), "def main(): pass\n")?;
    std::fs::create_dir(root.join(".venv"))?;
    let marker = root.join(".venv/pyvenv.cfg");
    let pin = "implementation = CPython\nversion = 3.11.4\n";
    std::fs::write(&marker, pin)?;
    let mut service = build(root)?;
    service.dependency_configuration.collection.pin_size =
        ByteSize::from_bytes(u64::try_from(pin.len())?);
    let context = service.local_context()?;
    let mut answers = Vec::new();
    for name in ["loads", "dumps", "load", "dump"] {
        let request = serde_json::from_value(serde_json::json!({
            "fqdn": format!("rift://symbol/python/json#{name}")
        }))?;
        answers.push(service.held_symbol_candidates(&request, &context)?);
    }
    let before = FILE_OPENS.get();
    service.explain_missing(&mut answers)?;
    assert_eq!(FILE_OPENS.get() - before, 1);
    assert!(answers.iter().all(|answer| {
        answer
            .library
            .as_ref()
            .and_then(|library| library.version.as_deref())
            == Some("3.11.4")
    }));

    std::fs::write(&marker, format!("{pin}\n"))?;
    service.explain_missing(&mut answers)?;
    assert_eq!(FILE_OPENS.get() - before, 2);
    assert!(answers.iter().all(|answer| {
        answer
            .library
            .as_ref()
            .is_some_and(|library| library.version.is_none())
    }));
    let ended = service
        .explain_missing_cancellable(&mut answers, &|| true)
        .expect_err("cancelled library read");
    assert_eq!(ended.slug(), errors::server::read_cancelled::SLUG);
    assert_eq!(FILE_OPENS.get() - before, 2);
    Ok(())
}

// The edges of a library symbol are its uses in the project. Without a use the address names
// its library, and a misspelled address of the project the closest symbols.
#[test]
fn a_library_address_answers_the_edges_that_reach_it_from_the_project() -> TestResult {
    use rift_protocol::mcp_edges::EdgesInclude;
    use rift_protocol::read::TraversalDirection::{In, Out};

    let directory = tempfile::tempdir()?;
    rust_package(
        directory.path(),
        "pub mod config;\n\npub fn load_config() -> std::io::Result<String> { std::fs::read_to_string(\"a\") }\n",
    )?;
    let service = build(directory.path())?;
    let read = |address: &str, direction| -> TestResult<SymbolEdgesResult> {
        let request: SymbolCandidatesParams =
            serde_json::from_value(serde_json::json!({ "fqdn": address }))?;
        let context = service.local_context()?;
        let claims = rift_index::ProviderClaims::default();
        let (directions, include) = ([direction], EdgesInclude::default());
        let own = service.edge_publication(&request, &directions, &context, &claims, &|| false)?;
        let uses = service.undeclared_publication(&request, &[], &context, &claims, &|| false)?;
        let read = uses.unwrap_or(own);
        let mut read =
            service.every_published_edge(&read, &request, &directions, include, &context)?;
        service.explain_missing_edges(std::slice::from_mut(&mut read), &|| false)?;
        Ok(read)
    };
    let used = "rift://symbol/rust/std/fs#read_to_string";
    let incoming = read(used, In)?;
    let [library] = incoming.candidates.as_slice() else {
        return Err(format!("one list of uses: {incoming:?}").into());
    };
    assert!(library.sources.is_empty(), "{library:?}");
    let callers = library.edges.iter().map(|edge| {
        let from = edge.from_symbol.as_ref().map(SymbolAddress::as_str);
        (edge.kind.0.as_str(), from, edge.to.as_str())
    });
    let caller = Some("rift://symbol/rust/beacon#load_config");
    assert_eq!(callers.collect::<Vec<_>>(), [("calls", caller, used)]);
    let outgoing = read(used, Out)?;
    assert_eq!(outgoing.candidates.len(), 1, "{outgoing:?}");
    assert!(outgoing.candidates[0].edges.is_empty(), "{outgoing:?}");
    for direction in [In, Out] {
        let unused = read("rift://symbol/rust/std/fs#write", direction)?;
        assert_eq!(unused.pagination.total, 0, "{unused:?}");
        assert!(unused.library.is_some(), "{unused:?}");
        let missing = read("rift://symbol/rust/beacon#load_confg", direction)?;
        assert!(missing.library.is_none(), "{missing:?}");
        assert!(!missing.closest.is_empty(), "{missing:?}");
    }
    Ok(())
}

// A project that only uses a standard library symbol holds its uses: the caller is a use
// that `symbols` merges into the edges of the library source it reads from the global index.
#[test]
fn a_project_use_of_a_standard_library_symbol_names_its_caller() -> TestResult {
    let directory = tempfile::tempdir()?;
    rust_package(
        directory.path(),
        "pub mod config;\n\npub fn load_config() -> std::io::Result<String> { std::fs::read_to_string(\"a\") }\n",
    )?;
    let service = build(directory.path())?;
    let target = SymbolAddress::parse("rift://symbol/rust/std/fs#read_to_string")?;
    let error = service
        .project_uses_of(std::slice::from_ref(&target), &|| true)
        .expect_err("cancelled library-target reads refuse the answer");
    assert_eq!(
        error.slug(),
        rift_error::errors::server::read_cancelled::SLUG
    );
    let uses = service.project_uses_of(std::slice::from_ref(&target), &|| false)?;
    assert_eq!(
        uses.iter()
            .map(|used| (used.kind.as_ref().to_owned(), used.from.as_str().to_owned()))
            .collect::<Vec<_>>(),
        [(
            "calls".to_owned(),
            "rift://symbol/rust/beacon#load_config".to_owned()
        )]
    );
    let unused = SymbolAddress::parse("rift://symbol/rust/std/fs#write")?;
    assert!(service.project_uses_of(&[unused], &|| false)?.is_empty());
    // The defining address of a use is another address of the same symbol: a use that asked
    // `std` and a read that names `core` meet in one list.
    let defining = SymbolAddress::parse("rift://symbol/rust/core/fs#read_to_string")?;
    assert_eq!(
        service
            .project_uses_of(&[defining, target], &|| false)?
            .len(),
        1,
        "the asked address finds the caller"
    );
    Ok(())
}

#[test]
fn candidates_keep_extensionless_addresses_independent_and_distinguish_absence() -> TestResult {
    let directory = tempfile::tempdir()?;
    std::fs::write(
        directory.path().join("index.ts"),
        "export function open() {}\n",
    )?;
    std::fs::write(
        directory.path().join("index.tsx"),
        "export function open() { return <div/>; }\n",
    )?;
    let service = build(directory.path())?;
    let mut request: SymbolCandidatesParams =
        serde_json::from_value(serde_json::json!({"fqdn":"rift://symbol/typescript/index#open"}))?;
    let SymbolCandidatesResult { candidates, .. } =
        service.symbol_candidates(&request, &service.local_context()?)?;
    assert_eq!(candidates.len(), 2);
    assert_ne!(candidates[0].sources[0].uri, candidates[1].sources[0].uri);
    assert_eq!(
        candidates
            .iter()
            .map(|candidate| candidate.sources[0].language.identity_segment())
            .collect::<std::collections::BTreeSet<_>>(),
        std::collections::BTreeSet::from(["typescript".to_owned(), "typescript:tsx".to_owned()])
    );
    request.fqdn =
        rift_protocol::identity::SymbolAddress::parse("rift://symbol/typescript/index#absent")?;
    assert!(
        matches!(service.symbol_candidates(&request, &service.local_context()?)?,SymbolCandidatesResult {candidates,..} if candidates.is_empty())
    );
    Ok(())
}

#[test]
fn candidates_merge_interfaces_with_functions_but_keep_aliases_independent() -> TestResult {
    let directory = tempfile::tempdir()?;
    std::fs::write(
        directory.path().join("index.ts"),
        "export interface open { value: string }\nexport function open() {}\nexport type other = number;\nexport function other() {}\n",
    )?;
    let service = build(directory.path())?;
    for (name, expected) in [("open", 1), ("other", 2)] {
        let request: SymbolCandidatesParams = serde_json::from_value(
            serde_json::json!({"fqdn":format!("rift://symbol/typescript/index#{name}")}),
        )?;
        let SymbolCandidatesResult { candidates, .. } =
            service.symbol_candidates(&request, &service.local_context()?)?;
        assert_eq!(candidates.len(), expected, "{name}");
    }
    Ok(())
}

#[test]
fn candidates_merge_typescript_namespaces_and_keep_independent_values() -> TestResult {
    let directory = tempfile::tempdir()?;
    std::fs::write(
        directory.path().join("index.ts"),
        "export class Parser {}\nexport namespace Parser { export const value = 1; }\nexport enum Mode { One }\nexport namespace Mode { export const value = 1; }\nexport type Same = number;\nexport const Same = 1;\n",
    )?;
    let service = build(directory.path())?;
    for (name, expected) in [("Parser", 1), ("Mode", 1), ("Same", 2)] {
        let request: SymbolCandidatesParams = serde_json::from_value(
            serde_json::json!({"fqdn":format!("rift://symbol/typescript/index#{name}")}),
        )?;
        let SymbolCandidatesResult { candidates, .. } =
            service.symbol_candidates(&request, &service.local_context()?)?;
        assert_eq!(candidates.len(), expected, "{name}");
    }
    Ok(())
}

const OCCURRENCE_BODY: &str = "export function open() { open(); }\n";

fn admitted_occurrence_fixture(
    service: &ReadService,
) -> TestResult<(
    rift_provider::OccurrencePublication,
    rift_provider::OccurrenceSelection,
    rift_protocol::context::LocalContext,
    rift_protocol::occurrence::StoredOccurrence,
    rift_provider::SymbolCandidateIdentity,
)> {
    use rift_protocol::{
        context::{LocalContext, ResolverInputs},
        identity::SourceAddress,
        occurrence::{OccurrenceCandidate, OccurrenceOwner, OccurrenceTarget, StoredOccurrence},
        read::{EdgeDerivation, EdgeKind, EdgeProvider, ExactKind, TextRange, TraversalDirection},
        symbol_read::SymbolCandidatesParams,
    };
    use rift_provider::OccurrenceSelection;
    let start = u64::try_from(OCCURRENCE_BODY.find("open();").ok_or("call bytes")?)?;
    let context = LocalContext::capture(
        SourceAddress::parse(
            "rift://source?namespace=local&project=app&worktree=main&path=index.ts",
        )?,
        ResolverInputs::default(),
    )
    .map_err(|error| format!("{error:?}"))?;
    let symbol: SymbolCandidatesParams =
        serde_json::from_value(serde_json::json!({"fqdn":"rift://symbol/typescript/index#open"}))?;
    let catalog = service
        .index
        .symbol_candidates(&symbol)?
        .in_local_context(&context)
        .map_err(|error| format!("{error:?}"))?;
    let selected = catalog
        .selected_contributions(&symbol)
        .map_err(|error| format!("{error:?}"))?;
    let contribution = selected.first().ok_or("selected candidate")?;
    let identity = contribution.identity().clone();
    let record = StoredOccurrence {
        source: contribution.source().uri.with_range(TextRange {
            start,
            end: start + 6,
        })?,
        key: "open:25".to_owned(),
        owner: Some(OccurrenceOwner::from(*contribution)),
        target: OccurrenceTarget {
            revision: None,
            candidate: OccurrenceCandidate::from(contribution.identity()),
            symbol: contribution.address().clone(),
            source: Some(contribution.source().uri.clone()),
            scope: None,
        },
        kind: ExactKind("calls".to_owned()),
        kinds: vec![EdgeKind::Calls],
        provider: EdgeProvider::Static,
        provider_revision: 7,
        producer: None,
        derivation: EdgeDerivation::Resolution,
        confidence: None,
    };
    let publication = rift_provider::OccurrencePublication::new(
        vec![record.clone()],
        std::collections::BTreeMap::from([(EdgeProvider::Static, true)]),
        context.clone(),
        service
            .index
            .occurrence_evidence()
            .map_err(|error| format!("{error:?}"))?,
    )
    .map_err(|error| format!("{error:?}"))?;
    let request = OccurrenceSelection {
        symbol,
        direction: TraversalDirection::Out,
        providers: std::collections::BTreeSet::default(),
        kinds: std::collections::BTreeSet::default(),
    };
    Ok((publication, request, context, record, identity))
}

#[test]
fn the_two_ranges_of_an_edge_share_the_encoding_of_its_target() -> TestResult {
    use crate::read::{CandidateEdgeProjection, edges::ENCODINGS};
    use rift_protocol::read::{TextRange, TraversalDirection};
    let directory = tempfile::tempdir()?;
    std::fs::write(directory.path().join("index.ts"), OCCURRENCE_BODY)?;
    let service = build(directory.path())?;
    let (_, _, context, expression, _) = admitted_occurrence_fixture(&service)?;
    let mut callee = expression.clone();
    let start = expression.source.range().ok_or("expression")?.start;
    callee.source = expression.source.with_range(TextRange {
        start,
        end: start + 4,
    })?;
    let mut projection = CandidateEdgeProjection::new(Vec::new());
    ENCODINGS.set(0);
    projection
        .add_records(
            &expression.target.candidate,
            vec![expression.clone(), callee],
            &context,
            TraversalDirection::In,
            rift_protocol::mcp_edges::EdgesInclude::default(),
        )
        .map_err(|error| format!("{error:?}"))?;
    let answer = projection.finish(&expression.target.candidate.binding);
    assert_eq!(answer.edges.len(), 1);
    assert_eq!(answer.edges[0].entries.len(), 1);
    assert_eq!(
        answer.edges[0].entries[0].range.as_ref(),
        expression.source.range()
    );
    // One shared owner, one shared target and one entry key per range.
    assert_eq!(ENCODINGS.get(), 4);
    Ok(())
}

#[test]
fn admitted_occurrences_read_original_records_through_selected_index_candidates() -> TestResult {
    let directory = tempfile::tempdir()?;
    std::fs::write(directory.path().join("index.ts"), OCCURRENCE_BODY)?;
    let service = build(directory.path())?;
    let (publication, request, context, record, identity) = admitted_occurrence_fixture(&service)?;
    let answer = service
        .occurrence_read(&publication, &context, &request)?
        .map_err(|error| format!("{error:?}"))?;
    assert_eq!(answer.candidates.len(), 1);
    assert_eq!(answer.candidates[0].identity, identity);
    assert_eq!(answer.candidates[0].records, [record]);
    assert_eq!(answer.candidates[0].portable.len(), 1);
    std::fs::write(
        directory.path().join("index.ts"),
        OCCURRENCE_BODY.replace("open();", "null();"),
    )?;
    let changed = build(directory.path())?;
    assert!(matches!(
        changed.occurrence_read(&publication, &context, &request)?,
        Err(SymbolUnavailableReason::CorruptPublication)
    ));
    assert!(
        service
            .occurrence_read(&publication, &context, &request)?
            .is_ok()
    );
    Ok(())
}

fn assert_original_static_call(
    service: &ReadService,
    context: &rift_protocol::context::LocalContext,
    before: &rift_provider::OccurrenceRead,
    body: &str,
) -> TestResult {
    use rift_protocol::{
        occurrence::OccurrenceCandidate, read::EdgeProvider, symbol_read::SymbolCandidatesParams,
    };
    let target: SymbolCandidatesParams =
        serde_json::from_value(serde_json::json!({"fqdn":"rift://symbol/typescript/index#first"}))?;
    let catalog = service
        .index
        .symbol_candidates(&target)?
        .in_local_context(context)
        .map_err(|error| format!("{error:?}"))?;
    let members = catalog
        .selected_contributions(&target)
        .map_err(|error| format!("{error:?}"))?;
    let provider = rift_core::ProviderId::new(rift_syntax::SYNTAX_PROVIDER_ID)?;
    let revision = service
        .index
        .own_graph()
        .publications()
        .provider(&provider)
        .ok_or("syntax publication")?
        .revision();
    assert!(!before.candidates[0].records.is_empty());
    for row in &before.candidates[0].records {
        assert_eq!(
            row.target.candidate,
            OccurrenceCandidate::from(members[0].identity())
        );
        assert_eq!(row.target.source.as_ref(), Some(&members[0].source().uri));
        assert_eq!(
            row.owner.as_ref().map(|owner| &owner.candidate),
            Some(&OccurrenceCandidate::from(&before.candidates[0].identity))
        );
        assert_eq!(row.provider, EdgeProvider::Static);
        assert_eq!(row.provider_revision, revision.get());
        assert!(row.producer.is_none());
        assert!(row.confidence.is_none());
        let range = row.source.range().ok_or("source range")?;
        assert!(matches!(
            &body[usize::try_from(range.start)?..usize::try_from(range.end)?],
            "first" | "first()"
        ));
    }
    Ok(())
}

#[test]
fn normal_static_publication_follows_local_edits_without_graph_reconstruction() -> TestResult {
    use rift_protocol::{
        context::{LocalContext, ResolverInputs},
        identity::SourceAddress,
        read::{EdgeKind, EdgeProvider, TraversalDirection},
        symbol_read::SymbolCandidatesParams,
    };
    use std::collections::BTreeSet;
    let directory = tempfile::tempdir()?;
    let body = "export function first() {}\nexport function other() {}\nexport function caller() { first(); }\n";
    std::fs::write(directory.path().join("index.ts"), body)?;
    let context = LocalContext::capture(
        SourceAddress::parse(
            "rift://source?namespace=local&project=app&worktree=main&path=index.ts",
        )?,
        ResolverInputs::default(),
    )
    .map_err(|error| format!("{error:?}"))?;
    let symbol: SymbolCandidatesParams = serde_json::from_value(serde_json::json!({
        "fqdn": "rift://symbol/typescript/index#caller",
        "source": context.source(),
        "binding": {}
    }))?;
    let request = rift_provider::OccurrenceSelection {
        symbol,
        direction: TraversalDirection::Out,
        providers: BTreeSet::from([EdgeProvider::Static]),
        kinds: BTreeSet::from([EdgeKind::Calls]),
    };
    let prepare = || build(directory.path());
    let read = |service: &ReadService| -> TestResult<
        Result<rift_provider::OccurrenceRead, SymbolUnavailableReason>,
    > {
        let publication = match service
            .index
            .occurrence_publication(
                &context,
                &request.symbol,
                &[request.direction],
                &rift_index::ProviderClaims::default(),
            )
        {
            Ok(publication) => publication,
            Err(reason) => return Ok(Err(reason)),
        };
        Ok(service.occurrence_read(&publication, &context, &request)?)
    };
    let service = prepare()?;
    let before = read(&service)?.map_err(|error| format!("{error:?}"))?;
    assert!(before.complete);
    assert_eq!(before.candidates.len(), 1);
    assert_eq!(before.candidates[0].portable.len(), 1);
    assert_original_static_call(&service, &context, &before, body)?;
    std::fs::write(
        directory.path().join("index.ts"),
        body.replace("first();", "other();"),
    )?;
    let cold_service = prepare()?;
    let changes = rift_index::PathChanges::between(
        &service.workspace_states(),
        &cold_service.workspace_states(),
    );
    let rebuilt = service.rebuilt(&changes)?;
    let after = read(&rebuilt)?.map_err(|error| format!("{error:?}"))?;
    assert_eq!(after.candidates[0].portable.len(), 1);
    let cold = read(&cold_service)?.map_err(|error| format!("{error:?}"))?;
    assert_eq!(
        after.candidates[0].portable[0].target,
        cold.candidates[0].portable[0].target
    );
    assert_ne!(
        before.candidates[0].portable[0].target.candidate,
        after.candidates[0].portable[0].target.candidate
    );
    assert_eq!(
        read(&service)?
            .map_err(|error| format!("{error:?}"))?
            .candidates[0]
            .records,
        before.candidates[0].records
    );
    std::fs::write(
        directory.path().join("index.ts"),
        body.replace("first();", "missing();"),
    )?;
    let unresolved = read(&prepare()?)?;
    assert!(
        unresolved.as_ref().map_or(true, |read| !read.complete
            && read.candidates[0].records.is_empty()),
        "{unresolved:?}"
    );
    std::fs::write(
        directory.path().join("index.ts"),
        body.replace("first();", ""),
    )?;
    let empty = read(&prepare()?)?.map_err(|error| format!("{error:?}"))?;
    assert!(empty.complete);
    assert_eq!(empty.candidates.len(), 1);
    assert!(empty.candidates[0].records.is_empty());
    assert!(empty.candidates[0].portable.is_empty());
    Ok(())
}

/// A selected candidate lists every call it owns, and a neighbour without calls keeps its
/// empty adjacency in either direction.
#[test]
fn edges_follow_candidate_and_direction_selection_over_every_use() -> TestResult {
    use rift_protocol::{
        context::{LocalContext, ResolverInputs},
        identity::SourceAddress,
        mcp_edges::{EdgesInclude, SymbolEdgesResult},
        read::TraversalDirection,
        symbol_read::SymbolCandidatesParams,
    };
    let directory = tempfile::tempdir()?;
    std::fs::write(
        directory.path().join("index.ts"),
        "export function lonely() {}\nexport function first() {}\n\
         export function busy() { first(); first(); first(); }\n",
    )?;
    let service = build(directory.path())?;
    let context = LocalContext::capture(
        SourceAddress::parse(
            "rift://source?namespace=local&project=app&worktree=main&path=index.ts",
        )?,
        ResolverInputs::default(),
    )
    .map_err(|error| format!("{error:?}"))?;
    let read = |name: &str,
                direction,
                max_results,
                cursor: Option<&str>|
     -> TestResult<SymbolEdgesResult> {
        let request: SymbolCandidatesParams = serde_json::from_value(serde_json::json!({
            "fqdn": format!("rift://symbol/typescript/index#{name}"), "max_results": max_results
        }))?;
        let answer = service.symbol_edges_in_context(
            &request,
            &[direction],
            EdgesInclude::default(),
            cursor,
            &context,
            &rift_index::ProviderClaims::default(),
        )?;
        assert!(answer.is_valid_for_request(&request, &[direction]));
        Ok(answer)
    };
    for direction in [TraversalDirection::In, TraversalDirection::Out] {
        let SymbolEdgesResult { candidates, .. } = read("lonely", direction, 10, None)?;
        let kinds = candidates
            .iter()
            .flat_map(|candidate| &candidate.edges)
            .map(|edge| edge.kind.0.as_str())
            .collect::<Vec<_>>();
        let module: &[&str] = match direction {
            TraversalDirection::In => &["contains"],
            TraversalDirection::Out => &[],
        };
        assert_eq!(kinds, module, "only its module reaches an unused symbol");
    }
    let outgoing = TraversalDirection::Out;
    let SymbolEdgesResult { candidates, .. } = read("busy", outgoing, 10, None)?;
    let first_cursor = assert_ordered_edge_pages(&candidates, |limit, cursor| {
        read("busy", outgoing, limit, cursor)
    })?;
    reject_edge_cursors(&first_cursor, |limit, cursor| {
        read("busy", outgoing, limit, cursor)
    })?;
    Ok(())
}

/// The refusal of a cursor shows the start of a long cursor and of a long address.
#[test]
fn a_refused_edge_cursor_is_shown_in_part_when_it_is_long() -> TestResult {
    use rift_protocol::{
        context::{LocalContext, ResolverInputs},
        identity::SourceAddress,
        mcp_edges::EdgesInclude,
        read::TraversalDirection,
    };
    let name = "a".repeat(250);
    let directory = tempfile::tempdir()?;
    std::fs::write(
        directory.path().join("index.ts"),
        format!("export function {name}() {{}}\n"),
    )?;
    let service = build(directory.path())?;
    let context = LocalContext::capture(
        SourceAddress::parse(
            "rift://source?namespace=local&project=app&worktree=main&path=index.ts",
        )?,
        ResolverInputs::default(),
    )
    .map_err(|error| format!("{error:?}"))?;
    let symbol = format!("rift://symbol/typescript/index#{name}");
    let cursor = "c".repeat(100_000);
    let request: SymbolCandidatesParams =
        serde_json::from_value(serde_json::json!({"fqdn": symbol, "max_results": 1}))?;
    let error = service
        .symbol_edges_in_context(
            &request,
            &[TraversalDirection::In],
            EdgesInclude::default(),
            Some(&cursor),
            &context,
            &rift_index::ProviderClaims::default(),
        )
        .expect_err("invalid cursor");
    let shown = format!(
        "cursor {}... does not match the selected symbol {}... and publication",
        &cursor[..200],
        &symbol[..200]
    );
    assert!(error.message().contains(&shown), "{error}");
    Ok(())
}

/// A retargeted record is the one the edges read groups and serves.
#[test]
fn edges_serve_the_retargeted_records() -> TestResult {
    use rift_protocol::{
        context::{LocalContext, ResolverInputs},
        identity::{SourceAddress, SymbolAddress},
        mcp_edges::EdgesInclude,
        read::TraversalDirection,
        symbol_read::SymbolCandidatesParams,
    };
    let directory = tempfile::tempdir()?;
    std::fs::write(
        directory.path().join("index.ts"),
        "export function first() {}\nexport function caller() { first(); }\n",
    )?;
    let service = build(directory.path())?;
    let context = LocalContext::capture(
        SourceAddress::parse(
            "rift://source?namespace=local&project=app&worktree=main&path=index.ts",
        )?,
        ResolverInputs::default(),
    )
    .map_err(|error| format!("{error:?}"))?;
    let request: SymbolCandidatesParams = serde_json::from_value(serde_json::json!({
        "fqdn": "rift://symbol/typescript/index#caller"
    }))?;
    let first = SymbolAddress::parse("rift://symbol/typescript/index#first")?;
    let defined = SymbolAddress::parse("rift://symbol/typescript/index#defined")?;
    let answer = service.symbol_edges_retargeted(
        &request,
        &[TraversalDirection::Out],
        EdgesInclude::default(),
        None,
        &context,
        &rift_index::ProviderClaims::default(),
        |mut record| {
            if record.target.candidate.owner == first {
                record.target.candidate.owner = defined.clone();
                record.target.symbol = defined.clone();
            }
            record
        },
    )?;
    let calls = answer
        .candidates
        .iter()
        .flat_map(|candidate| &candidate.edges)
        .filter(|edge| edge.kind.0 == "calls")
        .map(|edge| edge.to.clone())
        .collect::<Vec<_>>();
    assert_eq!(calls, [defined]);
    Ok(())
}

/// One call without a resolved target leaves the edges of its language answered: the read
/// returns the edges it has, and the gap is one warning line in the log.
#[test]
fn edges_answer_beside_a_call_without_a_target() -> TestResult {
    use rift_protocol::{
        context::{LocalContext, ResolverInputs},
        identity::SourceAddress,
        mcp_edges::EdgesInclude,
        read::TraversalDirection,
    };
    let directory = tempfile::tempdir()?;
    std::fs::write(
        directory.path().join("index.ts"),
        "export function first() {}\nexport function caller() { first(); missing(); }\n",
    )?;
    let service = build(directory.path())?;
    let context = LocalContext::capture(
        SourceAddress::parse(
            "rift://source?namespace=local&project=app&worktree=main&path=index.ts",
        )?,
        ResolverInputs::default(),
    )
    .map_err(|error| format!("{error:?}"))?;
    let read = |name: &str,
                directions: &[TraversalDirection]|
     -> TestResult<(SymbolEdgesResult, Vec<String>)> {
        let request: SymbolCandidatesParams = serde_json::from_value(serde_json::json!({
            "fqdn": format!("rift://symbol/typescript/index#{name}")
        }))?;
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("warn")
            .install()?;
        let answer = service.symbol_edges_in_context(
            &request,
            directions,
            EdgesInclude::default(),
            None,
            &context,
            &rift_index::ProviderClaims::default(),
        );
        drop(recorder);
        let warnings = drain
            .queued_records()
            .into_iter()
            .filter(|record| record.operation() == "read.edges")
            .map(|record| record.message().to_owned())
            .collect();
        Ok((answer?, warnings))
    };
    let targets = |answer: &SymbolEdgesResult, kind: &str, incoming: bool| {
        answer
            .candidates
            .iter()
            .flat_map(|candidate| &candidate.edges)
            .filter(|edge| edge.kind.0 == kind)
            .map(|edge| {
                if incoming {
                    edge.from_symbol.as_ref().map(ToString::to_string)
                } else {
                    Some(edge.to.to_string())
                }
            })
            .collect::<Vec<_>>()
    };
    let (outgoing, warnings) = read("caller", &[TraversalDirection::Out])?;
    assert_eq!(
        targets(&outgoing, "calls", false),
        [Some("rift://symbol/typescript/index#first".to_owned())],
        "{outgoing:?}"
    );
    assert_eq!(
        warnings,
        ["analysis did not cover every edge kind of the read"]
    );
    let (incoming, warnings) = read("first", &[TraversalDirection::In])?;
    assert_eq!(
        targets(&incoming, "calls", true),
        [Some("rift://symbol/typescript/index#caller".to_owned())],
        "{incoming:?}"
    );
    assert_eq!(
        warnings,
        ["analysis did not cover every edge kind of the read"]
    );
    let (both, warnings) = read("caller", &[TraversalDirection::In, TraversalDirection::Out])?;
    assert_eq!(
        targets(&both, "calls", false),
        [Some("rift://symbol/typescript/index#first".to_owned())],
        "{both:?}"
    );
    assert_eq!(
        warnings,
        ["analysis did not cover every edge kind of the read"]
    );
    Ok(())
}

fn assert_ordered_edge_pages(
    candidates: &[rift_protocol::mcp_edges::CandidateEdges],
    read: impl Fn(u64, Option<&str>) -> TestResult<rift_protocol::mcp_edges::SymbolEdgesResult>,
) -> TestResult<String> {
    let flatten = |candidates: &[rift_protocol::mcp_edges::CandidateEdges]| {
        candidates[0]
            .edges
            .iter()
            .flat_map(|edge| {
                edge.entries
                    .iter()
                    .map(|entry| (edge.kind.clone(), edge.kinds.clone(), entry.clone()))
            })
            .collect::<Vec<_>>()
    };
    let full = flatten(candidates);
    let ranges = full
        .iter()
        .filter_map(|(_, _, entry)| entry.range.as_ref().map(|range| (range.start, range.end)))
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(ranges.len(), 3);
    let mut cursor = None;
    let mut first_cursor = None;
    let mut entries = Vec::new();
    for (index, range) in ranges.iter().enumerate() {
        let SymbolEdgesResult {
            candidates,
            next_cursor,
            ..
        } = read(1, cursor.as_deref())?;
        let page = flatten(&candidates);
        let expected = full
            .iter()
            .filter(|(_, _, entry)| {
                entry
                    .range
                    .as_ref()
                    .map(|range| (range.start, range.end))
                    .as_ref()
                    == Some(range)
            })
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(page, expected);
        assert!(page.iter().all(|entry| !entries.contains(entry)));
        entries.extend(page);
        assert_eq!(next_cursor.is_some(), index + 1 < ranges.len());
        first_cursor.get_or_insert_with(|| next_cursor.clone());
        cursor = next_cursor;
    }
    let key = |entry: &(
        rift_protocol::read::ExactKind,
        Vec<rift_protocol::read::EdgeKind>,
        rift_protocol::mcp_edges::EdgeEntry,
    )| serde_json::to_string(entry).expect("entry");
    assert_eq!(
        entries
            .iter()
            .map(key)
            .collect::<std::collections::BTreeSet<_>>(),
        full.iter().map(key).collect()
    );
    first_cursor.flatten().ok_or_else(|| "next cursor".into())
}

/// Invalid encodings, positions and changed selections cannot continue an edge page.
fn reject_edge_cursors(
    first_cursor: &str,
    read: impl Fn(u64, Option<&str>) -> TestResult<rift_protocol::mcp_edges::SymbolEdgesResult>,
) -> TestResult {
    let mut invalid = vec![
        String::new(),
        "not-a-cursor".to_owned(),
        data_encoding::BASE64URL_NOPAD.encode(b"[]"),
    ];
    let bytes = data_encoding::BASE64URL_NOPAD.decode(first_cursor.as_bytes())?;
    let mut invalid_offset: serde_json::Value = serde_json::from_slice(&bytes)?;
    for offset in [3, 4] {
        invalid_offset[3] = serde_json::json!(offset);
        invalid.push(data_encoding::BASE64URL_NOPAD.encode(&serde_json::to_vec(&invalid_offset)?));
    }
    let mut publication: serde_json::Value = serde_json::from_slice(&bytes)?;
    publication[2]["analyzer_revision"] = serde_json::json!("another-analysis");
    invalid.push(data_encoding::BASE64URL_NOPAD.encode(&serde_json::to_vec(&publication)?));
    for cursor in invalid {
        let error = read(1, Some(&cursor))
            .expect_err("invalid cursor")
            .downcast::<rift_error::RiftError>()?;
        assert_eq!(error.slug(), rift_error::errors::server::read_invalid::SLUG);
    }
    let error = read(2, Some(first_cursor))
        .expect_err("invalid cursor")
        .downcast::<rift_error::RiftError>()?;
    assert_eq!(error.slug(), rift_error::errors::server::read_invalid::SLUG);
    Ok(())
}

/// A language engine claim at the authored call site of a static use shares its physical key:
/// an agreeing target counts one portable use with both original records, and a conflicting
/// target stays a separate claim.
#[test]
fn engine_claims_compare_with_static_uses_at_one_call_site() -> TestResult {
    use rift_protocol::{
        context::{LocalContext, ResolverInputs},
        identity::SourceAddress,
        read::{EdgeKind, EdgeProvider, TraversalDirection},
        symbol_read::SymbolCandidatesParams,
    };
    use std::collections::{BTreeMap, BTreeSet};
    let directory = tempfile::tempdir()?;
    std::fs::write(
        directory.path().join("index.ts"),
        "export function first() {}\nexport function second() {}\n\
         export function busy() { first(); }\n",
    )?;
    let service = build(directory.path())?;
    let context = LocalContext::capture(
        SourceAddress::parse(
            "rift://source?namespace=local&project=app&worktree=main&path=index.ts",
        )?,
        ResolverInputs::default(),
    )
    .map_err(|error| format!("{error:?}"))?;
    let symbol: SymbolCandidatesParams = serde_json::from_value(serde_json::json!({
        "fqdn": "rift://symbol/typescript/index#busy",
        "source": context.source(),
        "binding": {}
    }))?;
    let selection = rift_provider::OccurrenceSelection {
        symbol: symbol.clone(),
        direction: TraversalDirection::Out,
        providers: BTreeSet::new(),
        kinds: BTreeSet::from([EdgeKind::Calls]),
    };
    let read = |claims: &rift_index::ProviderClaims| -> TestResult<rift_provider::OccurrenceRead> {
        let publication = service
            .index
            .occurrence_publication(&context, &symbol, &[TraversalDirection::Out], claims)
            .map_err(|reason| format!("{reason:?}"))?;
        Ok(service
            .occurrence_read(&publication, &context, &selection)?
            .map_err(|reason| format!("{reason:?}"))?)
    };
    let alone = read(&rift_index::ProviderClaims::default())?;
    let call = alone.candidates[0]
        .records
        .iter()
        .find(|row| row.kinds.contains(&EdgeKind::Calls))
        .ok_or("static call")?
        .clone();
    let owner = call
        .owner
        .as_ref()
        .ok_or("call owner")?
        .candidate
        .owner
        .clone();
    let first = call.target.candidate.owner.clone();
    let second = rift_protocol::identity::SymbolAddress::parse(
        &first.as_str().replace("#first", "#second"),
    )?;
    let claim = |to| engine_call(&owner, to, &call.key);
    let mut rows = vec![claim(first.clone())?, claim(second)?];
    for kind in [EdgeKind::Reads, EdgeKind::Writes] {
        let mut row = claim(first.clone())?;
        row.kind = rift_protocol::read::ExactKind(kind.as_ref().to_owned());
        row.kinds = vec![kind];
        rows.push(row);
    }
    let claims = rift_index::ProviderClaims {
        refusals: std::collections::BTreeSet::new(),
        rows,
        coverage: BTreeMap::from([(EdgeProvider::Engine, true)]),
        declared: Vec::new(),
    };
    let both = read(&claims)?;
    assert!(both.complete);
    assert_competing_engine_claims(&both.candidates[0], &first, &call.key)?;
    assert_engine_claim_projections(&service, &context, &symbol, &selection, &claims, &call)?;
    Ok(())
}

fn assert_engine_claim_projections(
    service: &ReadService,
    context: &rift_protocol::context::LocalContext,
    symbol: &rift_protocol::symbol_read::SymbolCandidatesParams,
    selection: &rift_provider::OccurrenceSelection,
    claims: &rift_index::ProviderClaims,
    call: &rift_protocol::occurrence::StoredOccurrence,
) -> TestResult {
    use rift_protocol::read::{EdgeKind, EdgeProvider, TraversalDirection};
    use std::collections::BTreeSet;
    let publication = service
        .index
        .occurrence_publication(context, symbol, &[TraversalDirection::Out], claims)
        .map_err(|reason| format!("{reason:?}"))?;
    let all = service
        .occurrence_read(
            &publication,
            context,
            &rift_provider::OccurrenceSelection {
                kinds: BTreeSet::new(),
                ..selection.clone()
            },
        )?
        .map_err(|reason| format!("{reason:?}"))?;
    for kind in [EdgeKind::Reads, EdgeKind::Writes, EdgeKind::Calls] {
        assert!(
            all.candidates[0]
                .records
                .iter()
                .any(|row| row.provider == EdgeProvider::Engine && row.kinds.contains(&kind)),
            "{kind:?}"
        );
    }
    let edges = service.symbol_edges_in_context(
        symbol,
        &[TraversalDirection::Out],
        rift_protocol::mcp_edges::EdgesInclude { providers: true },
        None,
        context,
        claims,
    )?;
    let rift_protocol::mcp_edges::SymbolEdgesResult { candidates, .. } = edges;
    assert!(
        candidates[0]
            .edges
            .iter()
            .any(|edge| edge.to == call.target.symbol
                && edge.kinds.contains(&EdgeKind::Calls)
                && edge.providers == BTreeSet::from([EdgeProvider::Static, EdgeProvider::Engine])),
        "{:?}",
        candidates[0].edges
    );
    Ok(())
}

fn assert_competing_engine_claims(
    candidate: &rift_provider::CandidateOccurrences,
    first: &SymbolAddress,
    key: &str,
) -> TestResult {
    use rift_protocol::read::{EdgeKind, EdgeProvider};
    use std::collections::BTreeSet;
    let engine = |row: &&rift_protocol::occurrence::StoredOccurrence| {
        row.provider == EdgeProvider::Engine && row.key == key
    };
    assert_eq!(candidate.records.iter().filter(engine).count(), 2);
    let calls = candidate
        .portable
        .iter()
        .filter(|portable| portable.kind == Some(EdgeKind::Calls))
        .collect::<Vec<_>>();
    assert_eq!(calls.len(), 2, "{calls:?}");
    let agreeing = calls
        .iter()
        .find(|portable| portable.target.candidate.owner == *first)
        .ok_or("agreeing use")?;
    let providers = agreeing
        .records
        .iter()
        .map(|index| candidate.records[*index].provider)
        .collect::<BTreeSet<_>>();
    assert_eq!(
        providers,
        BTreeSet::from([EdgeProvider::Static, EdgeProvider::Engine])
    );
    let disputed = calls
        .iter()
        .find(|portable| portable.target.candidate.owner != *first)
        .ok_or("conflicting claim")?;
    assert_eq!(disputed.records.len(), 1);
    assert!(engine(&&candidate.records[disputed.records[0]]));
    Ok(())
}

/// A compound assignment retains the read, write and call evidence.
#[test]
fn a_compound_assignment_keeps_reads_writes_and_calls() -> TestResult {
    use rift_protocol::{
        context::{LocalContext, ResolverInputs},
        identity::SourceAddress,
        read::{EdgeKind, EdgeProvider, TraversalDirection},
        symbol_read::SymbolCandidatesParams,
    };
    use std::collections::BTreeSet;
    let directory = tempfile::tempdir()?;
    std::fs::write(
        directory.path().join("index.ts"),
        "export let count = 0;\nexport function parse() { return 1; }\nexport function busy() { count += parse(); }\n",
    )?;
    let service = build(directory.path())?;
    let context = LocalContext::capture(
        SourceAddress::parse(
            "rift://source?namespace=local&project=app&worktree=main&path=index.ts",
        )?,
        ResolverInputs::default(),
    )
    .map_err(|error| format!("{error:?}"))?;
    let symbol: SymbolCandidatesParams = serde_json::from_value(serde_json::json!({
        "fqdn": "rift://symbol/typescript/index#busy",
        "source": context.source(),
        "binding": {}
    }))?;
    let selection = rift_provider::OccurrenceSelection {
        symbol: symbol.clone(),
        direction: TraversalDirection::Out,
        providers: BTreeSet::new(),
        kinds: BTreeSet::new(),
    };
    let publication = service
        .index
        .occurrence_publication(
            &context,
            &symbol,
            &[TraversalDirection::Out],
            &rift_index::ProviderClaims::default(),
        )
        .map_err(|reason| format!("{reason:?}"))?;
    let read = service
        .occurrence_read(&publication, &context, &selection)?
        .map_err(|reason| format!("{reason:?}"))?;
    let candidate = &read.candidates[0];
    let kinds = candidate
        .records
        .iter()
        .filter(|row| row.provider == EdgeProvider::Static)
        .flat_map(|row| row.kinds.iter().copied())
        .collect::<BTreeSet<_>>();
    assert!(
        kinds.is_superset(&BTreeSet::from([
            EdgeKind::Reads,
            EdgeKind::Writes,
            EdgeKind::Calls
        ])),
        "{kinds:?}"
    );
    Ok(())
}

#[test]
fn incoming_edges_keep_competing_claims_at_a_selected_use() -> TestResult {
    use rift_protocol::{
        context::{LocalContext, ResolverInputs},
        identity::SourceAddress,
        mcp_edges::{EdgesInclude, SymbolEdgesResult},
        read::{EdgeKind, EdgeProvider, TraversalDirection},
        symbol_read::SymbolCandidatesParams,
    };
    use std::collections::{BTreeMap, BTreeSet};
    let directory = tempfile::tempdir()?;
    std::fs::write(
        directory.path().join("index.ts"),
        "export function first() {}\nexport function second() {}\n\
         export function busy() { first(); first(); }\n",
    )?;
    let service = build(directory.path())?;
    let context = LocalContext::capture(
        SourceAddress::parse(
            "rift://source?namespace=local&project=app&worktree=main&path=index.ts",
        )?,
        ResolverInputs::default(),
    )
    .map_err(|error| format!("{error:?}"))?;
    let request: SymbolCandidatesParams = serde_json::from_value(
        serde_json::json!({"fqdn": "rift://symbol/typescript/index#first", "max_results": 1}),
    )?;
    let incoming = [TraversalDirection::In];
    let empty = rift_index::ProviderClaims::default();
    let publication = service
        .index
        .occurrence_publication(&context, &request, &incoming, &empty)
        .map_err(|reason| format!("{reason:?}"))?;
    let abandoned = service.index.occurrence_publication_cancellable(
        &context,
        &request,
        &incoming,
        &empty,
        &|| true,
    );
    assert!(matches!(
        abandoned,
        Err(rift_index::PublicationEnd::Cancelled)
    ));
    let selection = rift_provider::OccurrenceSelection {
        symbol: request.clone(),
        direction: TraversalDirection::In,
        providers: BTreeSet::new(),
        kinds: BTreeSet::from([EdgeKind::Calls]),
    };
    let static_only = service
        .occurrence_read(&publication, &context, &selection)?
        .map_err(|reason| format!("{reason:?}"))?;
    let call = &static_only.candidates[0].records[0];
    let owner = &call.owner.as_ref().ok_or("call owner")?.candidate.owner;
    let first = call.target.candidate.owner.as_str();
    let second = SymbolAddress::parse(&first.replace("#first", "#second"))?;
    let claims = rift_index::ProviderClaims {
        refusals: std::collections::BTreeSet::new(),
        rows: vec![engine_call(owner, second, &call.key)?],
        coverage: BTreeMap::from([(EdgeProvider::Engine, true)]),
        declared: Vec::new(),
    };
    let read = |cursor: Option<&str>| -> TestResult<SymbolEdgesResult> {
        let answer = service.symbol_edges_in_context(
            &request,
            &incoming,
            EdgesInclude::default(),
            cursor,
            &context,
            &claims,
        )?;
        assert!(answer.is_valid_for_request(&request, &incoming));
        Ok(answer)
    };
    assert_dispute_pages(read)
}

fn assert_dispute_pages(
    read: impl Fn(Option<&str>) -> TestResult<rift_protocol::mcp_edges::SymbolEdgesResult>,
) -> TestResult {
    use rift_protocol::mcp_edges::SymbolEdgesResult;
    // The module's `contains` edge pages before the calls.
    let mut page = read(None)?;
    while let SymbolEdgesResult {
        candidates,
        next_cursor: Some(next),
        ..
    } = &page
        && candidates[0]
            .edges
            .iter()
            .all(|edge| edge.kind.0 != "calls")
    {
        let next = next.clone();
        page = read(Some(&next))?;
    }
    let SymbolEdgesResult {
        candidates,
        next_cursor,
        ..
    } = page;
    let targets = candidates[0]
        .edges
        .iter()
        .filter(|edge| edge.kind.0 == "calls")
        .filter_map(|edge| edge.to.as_str().rsplit_once('#').map(|(_, name)| name))
        .collect::<Vec<_>>();
    assert_eq!(targets, ["first", "second"], "{candidates:#?}");
    let entries = candidates[0]
        .edges
        .iter()
        .filter(|edge| edge.kind.0 == "calls")
        .flat_map(|edge| &edge.entries)
        .collect::<Vec<_>>();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].range, entries[1].range);
    assert!(next_cursor.is_some());
    let SymbolEdgesResult {
        candidates,
        next_cursor,
        ..
    } = read(next_cursor.as_deref())?;
    assert!(next_cursor.is_none());
    assert!(
        candidates[0]
            .edges
            .iter()
            .flat_map(|edge| &edge.entries)
            .all(|entry| entry.range != entries[0].range)
    );

    Ok(())
}

/// An engine claim at a captured use becomes a record of that use, bound to the candidates
/// the claim names. A static claim stays with the captured records.
#[test]
fn claim_records_bind_engine_claims_at_their_use() -> TestResult {
    use rift_protocol::{identity::SymbolAddress, read::EdgeProvider};
    let directory = tempfile::tempdir()?;
    std::fs::write(
        directory.path().join("index.ts"),
        "export function first() {}\nexport function second() {}\n\
         export function busy() { first(); }\n",
    )?;
    let service = build(directory.path())?;
    let records = service
        .occurrence_records()?
        .map_err(|reason| format!("{reason:?}"))?;
    let call = records
        .iter()
        .find(|record| record.kind.0 == "calls")
        .ok_or("the captured call")?;
    let owner = &call.owner.as_ref().ok_or("call owner")?.candidate.owner;
    let first = call.target.candidate.owner.as_str();
    let second = SymbolAddress::parse(&first.replace("#first", "#second"))?;
    let claim = engine_call(owner, second.clone(), &call.key)?;
    let mut captured = claim.clone();
    captured.provider = EdgeProvider::Static;
    let settled = service
        .claim_records(&[claim, captured])?
        .map_err(|reason| format!("{reason:?}"))?;
    let [engine, unsettled] = settled.as_slice() else {
        return Err(format!("one list per claim: {settled:#?}").into());
    };
    assert!(unsettled.is_empty(), "{unsettled:#?}");
    let [record] = engine.as_slice() else {
        return Err(format!("one engine record: {engine:#?}").into());
    };
    assert_eq!(record.provider, EdgeProvider::Engine);
    assert_eq!(record.key, call.key);
    assert_eq!(record.target.candidate.owner, second);
    assert_eq!(
        record.owner.as_ref().map(|owner| &owner.candidate.owner),
        Some(owner)
    );
    Ok(())
}

/// A language engine call claim from `from` to `to` at the range `key` of `index.ts`.
fn engine_call(
    from: &SymbolAddress,
    to: SymbolAddress,
    key: &str,
) -> TestResult<rift_protocol::index::StoredEdge> {
    use rift_protocol::read::{
        EdgeDerivation, EdgeKind, EdgeProvider, ExactKind, Extensions, SourceUnitSpan, TextRange,
    };
    let (start, end) = key.split_once('-').ok_or("range key")?;
    Ok(rift_protocol::index::StoredEdge {
        from: from.clone(),
        kind: ExactKind("calls".to_owned()),
        kinds: vec![EdgeKind::Calls],
        to,
        occurrence: Some(SourceUnitSpan {
            unit: rift_protocol::identity::SourceAddress::local_file("index.ts")?,
            range: TextRange {
                start: start.parse()?,
                end: end.parse()?,
            },
        }),
        target_source: None,
        target_revision: None,
        provider: EdgeProvider::Engine,
        derivation: EdgeDerivation::Resolution,
        confidence: None,
        producer: None,
        extensions: Extensions::default(),
    })
}

/// A service over the Git state `selection` names in `root`.
fn state_service(
    root: &std::path::Path,
    selection: &crate::SourceStateSelection,
) -> TestResult<ReadService> {
    Ok(ReadService::at_source_state(
        (root, rift_protocol::identity::SymbolNamespace::Local),
        selection,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        (
            &TextFileInclusion::default(),
            &rift_core::LanguageFileSelections::default(),
        ),
        HistoryConfiguration::default(),
        (
            rift_index::WorkspaceContentCache::default(),
            rift_index::SnapshotDocumentation::LeftOut,
        ),
        (&|| false, &|| {}),
        &|_| Ok(()),
    )?)
}

/// The sources of every candidate `service` answers for `address` in its own context,
/// read again with each source selected; empty when it answers none.
fn state_sources(service: &ReadService, address: &str) -> TestResult<Vec<String>> {
    let context = service.local_context()?;
    let request: SymbolCandidatesParams =
        serde_json::from_value(serde_json::json!({ "fqdn": address }))?;
    let SymbolCandidatesResult { candidates, .. } =
        service.symbol_candidates(&request, &context)?;
    let mut sources = Vec::new();
    for source in candidates.iter().flat_map(|candidate| &candidate.sources) {
        let mut selected = request.clone();
        selected.source = Some(source.uri.clone());
        let SymbolCandidatesResult { candidates, .. } =
            service.symbol_candidates(&selected, &context)?;
        assert_eq!(candidates.len(), 1, "{}", source.uri);
        sources.push(source.uri.without_range().to_string());
    }
    Ok(sources)
}

fn selection(
    revision: Option<&str>,
    cached: bool,
    submodule: Option<&str>,
) -> crate::SourceStateSelection {
    crate::SourceStateSelection {
        revision: revision.map(|revision| rift_protocol::read::RevisionId(revision.to_owned())),
        cached,
        submodule: submodule.map(str::to_owned),
    }
}

#[test]
fn the_index_state_serves_staged_declarations_under_the_cached_selector() -> TestResult {
    use rift_history::fixture::{commit_all, git, init};
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    init(root);
    rust_package(root, "pub fn committed() {}\n")?;
    commit_all(root, "committed");
    let library = root.join("src/lib.rs");
    std::fs::write(&library, "pub fn committed() {}\npub fn staged() {}\n")?;
    git(root, &["add", "src/lib.rs"]);
    std::fs::write(
        &library,
        "pub fn committed() {}\npub fn staged() {}\npub fn working() {}\n",
    )?;
    let cached = state_service(root, &selection(None, true, None))?;
    assert_eq!(
        state_sources(&cached, "rift://symbol/rust/beacon#staged")?,
        ["rift://source?namespace=local&project=local&worktree=local&cached=true&path=src/lib.rs"]
    );
    assert_eq!(
        state_sources(&cached, "rift://symbol/rust/beacon#working")?,
        Vec::<String>::new()
    );
    let committed = state_service(root, &selection(Some("HEAD"), false, None))?;
    assert_eq!(
        state_sources(&committed, "rift://symbol/rust/beacon#staged")?,
        Vec::<String>::new()
    );
    assert_eq!(
        state_sources(&committed, "rift://symbol/rust/beacon#committed")?.len(),
        1
    );
    Ok(())
}

#[test]
fn a_submodule_serves_the_child_commit_its_state_records() -> TestResult {
    use rift_history::fixture::{commit_all, git, init};
    let origin = tempfile::tempdir()?;
    init(origin.path());
    std::fs::create_dir_all(origin.path().join("src"))?;
    std::fs::write(
        origin.path().join("Cargo.toml"),
        "[package]\nname = 'child'\nversion = '0.1.0'\nedition = '2024'\n",
    )?;
    std::fs::write(origin.path().join("src/lib.rs"), "pub fn recorded() {}\n")?;
    commit_all(origin.path(), "child initial");
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    init(root);
    let origin_path = origin.path().to_str().ok_or("fixture path")?;
    git(
        root,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            origin_path,
            "modules/child",
        ],
    );
    commit_all(root, "parent initial");
    let child = root.join("modules/child");
    std::fs::write(
        child.join("src/lib.rs"),
        "pub fn recorded() {}\npub fn checked_out() {}\n",
    )?;
    commit_all(&child, "child next");
    let submodule = Some("modules/child");
    let checkout = state_service(root, &selection(None, false, submodule))?;
    assert_eq!(
        state_sources(&checkout, "rift://symbol/rust/child#checked_out")?,
        [
            "rift://source?namespace=local&project=local&worktree=local&submodule=modules/child&path=src/lib.rs"
        ]
    );
    let recorded = state_service(root, &selection(Some("HEAD"), false, submodule))?;
    assert_eq!(
        state_sources(&recorded, "rift://symbol/rust/child#checked_out")?,
        Vec::<String>::new()
    );
    assert_eq!(
        state_sources(&recorded, "rift://symbol/rust/child#recorded")?.len(),
        1
    );
    assert!(
        recorded
            .local_context()?
            .source()
            .selector("revision")
            .is_some(),
        "the parent's commit names the recorded state"
    );
    for missing in ["modules", "absent"] {
        assert!(state_service(root, &selection(None, false, Some(missing))).is_err());
    }
    Ok(())
}

#[test]
fn a_static_call_preserves_distinct_claim_kinds() -> TestResult {
    use rift_protocol::{
        context::{LocalContext, ResolverInputs},
        identity::SourceAddress,
        read::{EdgeKind, EdgeProvider, TraversalDirection},
        symbol_read::SymbolCandidatesParams,
    };
    use std::collections::BTreeSet;
    let directory = tempfile::tempdir()?;
    std::fs::write(
        directory.path().join("index.ts"),
        "export function parse() {}\nexport function busy() { parse(); }\n",
    )?;
    let service = build(directory.path())?;
    let context = LocalContext::capture(
        SourceAddress::parse(
            "rift://source?namespace=local&project=app&worktree=main&path=index.ts",
        )?,
        ResolverInputs::default(),
    )
    .map_err(|error| format!("{error:?}"))?;
    let symbol: SymbolCandidatesParams = serde_json::from_value(serde_json::json!({
        "fqdn": "rift://symbol/typescript/index#busy",
        "source": context.source(),
        "binding": {}
    }))?;
    let selection = rift_provider::OccurrenceSelection {
        symbol: symbol.clone(),
        direction: TraversalDirection::Out,
        providers: BTreeSet::new(),
        kinds: BTreeSet::new(),
    };
    let publication = service
        .index
        .occurrence_publication(
            &context,
            &symbol,
            &[TraversalDirection::Out],
            &rift_index::ProviderClaims::default(),
        )
        .map_err(|reason| format!("{reason:?}"))?;
    let read = service
        .occurrence_read(&publication, &context, &selection)?
        .map_err(|reason| format!("{reason:?}"))?;
    let candidate = &read.candidates[0];
    let parse = candidate
        .portable
        .iter()
        .filter(|portable| portable.target.candidate.owner.as_str().ends_with("#parse"))
        .collect::<Vec<_>>();
    let kinds = parse
        .iter()
        .map(|portable| portable.kind)
        .collect::<BTreeSet<_>>();
    assert_eq!(
        kinds,
        BTreeSet::from([Some(EdgeKind::Calls), Some(EdgeKind::Reads)])
    );
    let claims = parse
        .iter()
        .flat_map(|portable| &portable.records)
        .map(|index| &candidate.records[*index])
        .filter(|row| row.provider == EdgeProvider::Static)
        .collect::<Vec<_>>();
    assert!(claims.iter().all(|row| row.key == claims[0].key));
    assert_eq!(
        claims
            .iter()
            .map(|row| row.kind.0.as_str())
            .collect::<BTreeSet<_>>(),
        BTreeSet::from(["calls", "reads"])
    );
    Ok(())
}

fn flow_request(name: &str) -> TestResult<rift_protocol::symbol_read::SymbolCandidatesParams> {
    Ok(serde_json::from_value(serde_json::json!({
        "fqdn": format!("rift://symbol/typescript/index#{name}")
    }))?)
}

fn flow_names(walk: &rift_provider::traversal::FlowWalk) -> Vec<Vec<String>> {
    walk.flows
        .iter()
        .map(|flow| {
            flow.iter()
                .map(|step| {
                    let member = &step.visit.candidate.member;
                    member.rsplit('/').next().unwrap_or(member).to_owned()
                })
                .collect()
        })
        .collect()
}

fn walk_between(
    evidence: &mut rift_index::OccurrenceFlowEvidence<'_>,
    (from, to): (&str, &str),
    direction: rift_protocol::read::TraversalDirection,
) -> TestResult<rift_provider::traversal::FlowWalk> {
    use rift_provider::traversal::{self, FlowEnd, FlowFilter, FlowWalkLimits};
    let starts = evidence
        .symbol_visits(&flow_request(from)?)
        .map_err(|reason| format!("{reason:?}"))?;
    let end = FlowEnd {
        candidates: evidence
            .symbol_visits(&flow_request(to)?)
            .map_err(|reason| format!("{reason:?}"))?
            .into_iter()
            .map(|visit| visit.candidate)
            .collect(),
        source: None,
        external: std::collections::BTreeSet::new(),
        by_name: false,
    };
    let limits = FlowWalkLimits {
        flows_max: 4,
        skip: 0,
    };
    let filter = FlowFilter {
        direction,
        kinds: std::collections::BTreeSet::from([rift_protocol::read::EdgeKind::Calls]),
    };
    Ok(
        traversal::walk(starts, &end, evidence, limits, &filter, None)
            .map_err(|reason| format!("{reason:?}"))?,
    )
}

#[test]
fn flow_evidence_walks_callers_and_engine_claims_both_ways() -> TestResult {
    use rift_index::OccurrenceFlowEvidence;
    use rift_protocol::{
        context::{LocalContext, ResolverInputs},
        identity::SourceAddress,
        read::TraversalDirection,
    };
    let directory = tempfile::tempdir()?;
    let body = "export function leaf() { return 1; }\nexport function mid() { return leaf(); }\nexport function top() { return mid(); }\nexport function extra() { return 2; }\n";
    std::fs::write(directory.path().join("index.ts"), body)?;
    let service = build(directory.path())?;
    let context = LocalContext::capture(
        SourceAddress::parse(
            "rift://source?namespace=local&project=app&worktree=main&path=index.ts",
        )?,
        ResolverInputs::default(),
    )
    .map_err(|error| format!("{error:?}"))?;
    let mut evidence = OccurrenceFlowEvidence::new(&service.index, &context)
        .map_err(|reason| format!("{reason:?}"))?;
    let callers = walk_between(&mut evidence, ("leaf", "top"), TraversalDirection::In)?;
    assert_eq!(
        flow_names(&callers),
        vec![vec!["leaf".to_owned(), "mid".to_owned(), "top".to_owned()]],
        "{callers:#?}"
    );
    let call = body.find("return 2").ok_or("extra body")?;
    let claims = rift_index::ProviderClaims {
        refusals: std::collections::BTreeSet::new(),
        rows: vec![engine_call(
            &SymbolAddress::parse("rift://symbol/typescript/index#extra")?,
            SymbolAddress::parse("rift://symbol/typescript/index#leaf")?,
            &format!("{call}-{}", call + 8),
        )?],
        coverage: std::collections::BTreeMap::new(),
        declared: Vec::new(),
    };
    let mut resolved = OccurrenceFlowEvidence::new(&service.index, &context)
        .and_then(|evidence| evidence.with_claims(&claims))
        .map_err(|reason| format!("{reason:?}"))?;
    let out = walk_between(&mut resolved, ("extra", "leaf"), TraversalDirection::Out)?;
    assert_eq!(
        flow_names(&out),
        vec![vec!["extra".to_owned(), "leaf".to_owned()]],
        "a language engine claim is walked like a static one: {out:#?}"
    );
    let back = walk_between(&mut resolved, ("leaf", "extra"), TraversalDirection::In)?;
    assert_eq!(
        flow_names(&back),
        vec![vec!["leaf".to_owned(), "extra".to_owned()]],
        "{back:#?}"
    );
    Ok(())
}

/// `index.ts` with a `main` that calls `leaf`, and a flow request from `main` to `to`.
fn main_calls_leaf(
    directory: &std::path::Path,
    to: &str,
) -> TestResult<(ReadService, rift_protocol::mcp_flows::FlowsToolParams)> {
    main_calls_leaf_after(directory, to, 0)
}

/// [`main_calls_leaf`] with `calls` further calls ahead of the returned one.
fn main_calls_leaf_after(
    directory: &std::path::Path,
    to: &str,
    calls: usize,
) -> TestResult<(ReadService, rift_protocol::mcp_flows::FlowsToolParams)> {
    let calls = "leaf(); ".repeat(calls);
    std::fs::write(
        directory.join("index.ts"),
        format!(
            "export function leaf() {{ return 1; }}\n\
             export function main() {{ {calls}return leaf(); }}\n"
        ),
    )?;
    let request = serde_json::from_value(serde_json::json!({
        "from": "rift://symbol/typescript/index#main",
        "to": to,
    }))?;
    Ok((build(directory)?, request))
}

#[test]
fn a_flow_to_a_project_symbol_builds_its_evidence_once() -> TestResult {
    use crate::read::flows::EVIDENCE_BUILDS;
    use rift_protocol::mcp_flows::FlowsToolResult;
    let directory = tempfile::tempdir()?;
    let leaf = "rift://symbol/typescript/index#leaf";
    let (service, request) = main_calls_leaf(directory.path(), leaf)?;
    let claims = rift_index::ProviderClaims::default();
    let before = EVIDENCE_BUILDS.get();
    let uses = service
        .flow_uses(&request, &claims, None)
        .map_err(|reason| format!("{reason:?}"))?;
    assert!(uses.is_empty(), "{uses:#?}");
    let context = service.local_context()?;
    let answer = service.flows_in_context(&request, &context, &claims, |record| record, None)?;
    let FlowsToolResult::Flows { flows, .. } = answer else {
        return Err(format!("both ends exist: {answer:#?}").into());
    };
    let flows = flows
        .iter()
        .map(|flow| {
            flow.steps
                .iter()
                .map(|step| {
                    let kind = step.kind.as_ref().map(|kind| kind.0.as_str());
                    (kind, step.symbol.as_str())
                })
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    // The call reads the name it calls, so it is a flow of each kind.
    let main = (None, "rift://symbol/typescript/index#main");
    let expected = ["calls", "reads"].map(|kind| vec![main, (Some(kind), leaf)]);
    assert_eq!(flows, expected);
    assert_eq!(EVIDENCE_BUILDS.get() - before, 1);
    Ok(())
}

/// Reading what a start with many uses reaches ends with the time of the request, before any
/// flow is listed.
#[test]
fn a_flow_read_whose_time_is_over_refuses() -> TestResult {
    let directory = tempfile::tempdir()?;
    let leaf = "rift://symbol/typescript/index#leaf";
    let (service, request) = main_calls_leaf_after(directory.path(), leaf, 1_100)?;
    let claims = rift_index::ProviderClaims::default();
    let over = Some(std::time::Instant::now());
    assert_eq!(
        service.flow_inputs(&request, &claims, over),
        Err(rift_protocol::symbol_read::SymbolUnavailableReason::ResultBound)
    );
    let context = service.local_context()?;
    let refusal = service
        .flows_in_context(&request, &context, &claims, |record| record, over)
        .expect_err("no time is left to read the uses of `main`");
    assert_eq!(refusal.slug(), errors::server::read_flows_bound::SLUG);
    Ok(())
}

/// A file with only a comment owns no use and declares nothing, so an import names its module
/// without a place.
#[test]
fn a_flow_ends_at_the_source_of_a_module_without_declarations() -> TestResult {
    use rift_protocol::mcp_flows::FlowsToolResult;
    let directory = tempfile::tempdir()?;
    let note = "// Loaded for its name.\n";
    std::fs::write(directory.path().join("notes.ts"), note)?;
    std::fs::write(directory.path().join("index.ts"), "import './notes';\n")?;
    let service = build(directory.path())?;
    let context = service.local_context()?;
    let flows = |to: &str| -> TestResult<_> {
        let request = serde_json::from_value(serde_json::json!({
            "from": "rift://symbol/typescript/index",
            "to": to,
        }))?;
        let claims = rift_index::ProviderClaims::default();
        let answer =
            service.flows_in_context(&request, &context, &claims, |record| record, None)?;
        let FlowsToolResult::Flows { flows, .. } = answer else {
            return Err(format!("both ends exist: {answer:#?}").into());
        };
        Ok(flows)
    };
    let by_address = flows("rift://symbol/typescript/notes")?;
    assert!(!by_address.is_empty(), "the import names the module");
    let source = format!(
        "rift://source?namespace=local&path=notes.ts#0-{}",
        note.len()
    );
    assert_eq!(flows(&source)?, by_address);
    Ok(())
}

/// Nothing tells the declaration of a library symbol here, so the call that names it is the
/// last step. A library symbol without a use has no flow, and a name that a module of the
/// project lacks is a missing symbol.
#[test]
fn a_flow_ends_at_the_library_symbol_a_call_names() -> TestResult {
    use rift_protocol::mcp_flows::FlowsToolResult;
    let directory = tempfile::tempdir()?;
    std::fs::write(
        directory.path().join("app.py"),
        "import json\nfrom local import gone\n\n\n\
         def load(text):\n    gone()\n    return json.dumps(text)\n\n\n\
         def main(text):\n    return load(text)\n",
    )?;
    std::fs::write(directory.path().join("local.py"), "def here():\n    pass\n")?;
    let service = build(directory.path())?;
    let context = service.local_context()?;
    let claims = rift_index::ProviderClaims::default();
    let flows = |to: &str| -> TestResult<Result<FlowsToolResult, RiftError>> {
        let request = serde_json::from_value(serde_json::json!({
            "from": "rift://symbol/python/app#main",
            "to": to,
        }))?;
        Ok(service.flows_in_context(&request, &context, &claims, |record| record, None))
    };
    let dumps = "rift://symbol/python/json#dumps";
    let FlowsToolResult::Flows { flows: found, .. } = flows(dumps)?? else {
        return Err("a call names the symbol".into());
    };
    let called = found.iter().find(|flow| {
        let mut kinds = flow.steps.iter().filter_map(|step| step.kind.as_ref());
        kinds.all(|kind| kind.0 == "calls")
    });
    let steps = &called.ok_or("a flow of calls")?.steps;
    assert_eq!(
        steps
            .iter()
            .map(|step| step.symbol.as_str())
            .collect::<Vec<_>>(),
        [
            "rift://symbol/python/app#main",
            "rift://symbol/python/app#load",
            dumps,
        ]
    );
    let last = steps.last().ok_or("the last step")?;
    assert!(last.path.is_none() && last.release.is_none(), "{last:?}");
    let FlowsToolResult::Flows { flows: unused, .. } = flows("rift://symbol/python/json#loads")??
    else {
        return Err("a library symbol without a use".into());
    };
    assert!(unused.is_empty(), "{unused:#?}");
    assert!(flows("rift://symbol/python/local#gone")?.is_err());
    Ok(())
}

#[test]
fn a_flow_to_a_symbol_outside_the_project_reads_the_uses_on_its_way() -> TestResult {
    use crate::read::flows::EVIDENCE_BUILDS;
    let directory = tempfile::tempdir()?;
    let outside = "rift://symbol/typescript/elsewhere#gone";
    let (service, request) = main_calls_leaf(directory.path(), outside)?;
    let before = EVIDENCE_BUILDS.get();
    let uses = service
        .flow_uses(&request, &rift_index::ProviderClaims::default(), None)
        .map_err(|reason| format!("{reason:?}"))?;
    let mut targets = uses
        .iter()
        .map(|used| (used.kind.0.as_str(), used.target.symbol.as_str()))
        .collect::<Vec<_>>();
    targets.sort_unstable();
    let leaf = "rift://symbol/typescript/index#leaf";
    assert_eq!(targets, [("calls", leaf), ("reads", leaf)]);
    assert_eq!(EVIDENCE_BUILDS.get() - before, 1);
    Ok(())
}

/// A use where providers disagree on a relation other than `calls` stops its branch but is no
/// ambiguous call: the answer names only the caller whose call has several possible targets.
#[test]
fn flows_name_only_callers_whose_calls_have_several_targets() -> TestResult {
    use rift_index::OccurrenceFlowEvidence;
    use rift_protocol::{
        context::{LocalContext, ResolverInputs},
        identity::SourceAddress,
        mcp_flows::{FlowsToolParams, FlowsToolResult, SeveralTargets},
        read::{EdgeKind, EdgeProvider, ExactKind, ReadWarning, TraversalDirection},
    };
    use rift_provider::traversal::FlowEvidence as _;
    let directory = tempfile::tempdir()?;
    std::fs::write(
        directory.path().join("index.ts"),
        "export function first() {}\nexport function second() {}\n\
         export function busy() { first(); }\nexport function other() { second(); }\n\
         export function main() { busy(); other(); }\nexport function unreached() {}\n",
    )?;
    let service = build(directory.path())?;
    let context = LocalContext::capture(
        SourceAddress::parse(
            "rift://source?namespace=local&project=app&worktree=main&path=index.ts",
        )?,
        ResolverInputs::default(),
    )
    .map_err(|error| format!("{error:?}"))?;
    let address =
        |name: &str| SymbolAddress::parse(&format!("rift://symbol/typescript/index#{name}"));
    let static_call = |owner: &str, target: &str| -> TestResult<String> {
        let mut evidence = OccurrenceFlowEvidence::new(&service.index, &context)
            .map_err(|reason| format!("{reason:?}"))?;
        let visit = evidence
            .symbol_visits(&flow_request(owner)?)
            .map_err(|reason| format!("{reason:?}"))?
            .into_iter()
            .next()
            .ok_or("owner visit")?;
        let target = address(target)?;
        Ok(evidence
            .claims(&visit, TraversalDirection::Out)
            .map_err(|reason| format!("{reason:?}"))?
            .records
            .into_iter()
            .find(|row| row.kinds.contains(&EdgeKind::Calls) && row.target.symbol == target)
            .ok_or("static call")?
            .key)
    };
    let mut read = engine_call(
        &address("other")?,
        address("first")?,
        &static_call("other", "second")?,
    )?;
    read.kind = ExactKind("reads".to_owned());
    read.kinds = vec![EdgeKind::Reads];
    let claims = rift_index::ProviderClaims {
        refusals: std::collections::BTreeSet::new(),
        rows: vec![
            engine_call(
                &address("busy")?,
                address("second")?,
                &static_call("busy", "first")?,
            )?,
            read,
        ],
        coverage: std::collections::BTreeMap::from([(EdgeProvider::Engine, true)]),
        declared: Vec::new(),
    };
    let request: FlowsToolParams = serde_json::from_value(serde_json::json!({
        "from": "rift://symbol/typescript/index#main",
        "to": "rift://symbol/typescript/index#unreached"
    }))?;
    let FlowsToolResult::Flows {
        total: Some(0),
        several_targets,
        warnings,
        ..
    } = service.flows_in_context(&request, &context, &claims, |record| record, None)?
    else {
        return Err("a flow to an unreached symbol".into());
    };
    assert_eq!(
        several_targets,
        vec![SeveralTargets {
            symbol: address("busy")?,
            calls: 1
        }]
    );
    assert!(
        warnings.iter().any(|warning| matches!(
            warning,
            ReadWarning::EdgeCoverageMissing { detail, .. } if detail.contains("2 stopped")
        )),
        "both uses stop their branch: {warnings:?}"
    );
    Ok(())
}

/// Callers whose calls have several possible targets are listed `max_results` at a time, in
/// address order; a page past the last caller lists none.
#[test]
fn flows_page_the_callers_whose_calls_have_several_targets() -> TestResult {
    use rift_index::OccurrenceFlowEvidence;
    use rift_protocol::{
        context::{LocalContext, ResolverInputs},
        identity::SourceAddress,
        mcp_flows::{FlowsToolParams, FlowsToolResult},
        read::{EdgeKind, EdgeProvider, TraversalDirection},
    };
    use rift_provider::traversal::FlowEvidence as _;
    const CALLERS: [&str; 3] = ["busy", "idle", "other"];

    let directory = tempfile::tempdir()?;
    let callers = CALLERS
        .map(|name| format!("export function {name}() {{ first(); }}\n"))
        .concat();
    std::fs::write(
        directory.path().join("index.ts"),
        format!(
            "export function first() {{}}\nexport function second() {{}}\n{callers}\
             export function main() {{ busy(); idle(); other(); }}\n\
             export function unreached() {{}}\n"
        ),
    )?;
    let service = build(directory.path())?;
    let context = LocalContext::capture(
        SourceAddress::parse(
            "rift://source?namespace=local&project=app&worktree=main&path=index.ts",
        )?,
        ResolverInputs::default(),
    )
    .map_err(|error| format!("{error:?}"))?;
    let address =
        |name: &str| SymbolAddress::parse(&format!("rift://symbol/typescript/index#{name}"));
    let mut rows = Vec::new();
    for caller in CALLERS {
        let mut evidence = OccurrenceFlowEvidence::new(&service.index, &context)
            .map_err(|reason| format!("{reason:?}"))?;
        let visit = evidence
            .symbol_visits(&flow_request(caller)?)
            .map_err(|reason| format!("{reason:?}"))?
            .into_iter()
            .next()
            .ok_or("caller visit")?;
        let first = address("first")?;
        let call = evidence
            .claims(&visit, TraversalDirection::Out)
            .map_err(|reason| format!("{reason:?}"))?
            .records
            .into_iter()
            .find(|row| row.kinds.contains(&EdgeKind::Calls) && row.target.symbol == first)
            .ok_or("static call")?;
        rows.push(engine_call(
            &address(caller)?,
            address("second")?,
            &call.key,
        )?);
    }
    let claims = rift_index::ProviderClaims {
        refusals: std::collections::BTreeSet::new(),
        rows,
        coverage: std::collections::BTreeMap::from([(EdgeProvider::Engine, true)]),
        declared: Vec::new(),
    };
    let read = |page: u64| -> TestResult<FlowsToolResult> {
        let request: FlowsToolParams = serde_json::from_value(serde_json::json!({
            "from": "rift://symbol/typescript/index#main",
            "to": "rift://symbol/typescript/index#unreached",
            "max_results": 2,
            "page": page
        }))?;
        Ok(service.flows_in_context(&request, &context, &claims, |record| record, None)?)
    };

    for (page, names) in [(1, &CALLERS[..2]), (2, &CALLERS[2..]), (3, &CALLERS[3..])] {
        let FlowsToolResult::Flows {
            total: Some(0),
            pages: Some(2),
            several_targets,
            ..
        } = read(page)?
        else {
            return Err(format!("page {page} of three callers, two to a page").into());
        };
        let listed = several_targets
            .into_iter()
            .map(|caller| caller.symbol)
            .collect::<Vec<_>>();
        let expected = names
            .iter()
            .map(|name| address(name))
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(listed, expected, "page {page}");
    }
    Ok(())
}

#[test]
fn captured_edges_keep_an_import_of_an_empty_module() -> TestResult {
    let directory = tempfile::tempdir()?;
    std::fs::write(directory.path().join("empty.py"), "")?;
    std::fs::write(directory.path().join("app.py"), "import empty\n")?;
    let service = build(directory.path())?;
    let edges = service.edges()?;
    let import = edges
        .edges()
        .find(|edge| edge.kind() == rift_protocol::read::EdgeKind::Imports)
        .ok_or("import edge")?
        .to_protocol();
    assert_eq!(import.from.as_str(), "rift://symbol/python/app");
    assert_eq!(import.to.as_str(), "rift://symbol/python/empty");
    let target = import.target_source.ok_or("target source")?;
    assert_eq!((target.range.start, target.range.end), (0, 0));
    Ok(())
}

#[test]
fn edges_at_an_address_are_those_of_the_whole_read() -> TestResult {
    use rift_protocol::read::TraversalDirection;

    let directory = tempfile::tempdir()?;
    file_module_and_release_sources(directory.path())?;
    let service = build(directory.path())?;
    let other = build(directory.path())?;
    let whole = other.edges()?;
    let form = |edges: Vec<&crate::CapturedEdge>| {
        edges
            .into_iter()
            .map(|edge| {
                (
                    edge.to_protocol(),
                    edge.target_owner(),
                    edge.static_callee(),
                )
            })
            .collect::<Vec<_>>()
    };
    let addresses = whole
        .edges()
        .flat_map(|edge| [edge.from().clone(), edge.to().clone()])
        .collect::<std::collections::BTreeSet<_>>();
    assert!(!addresses.is_empty());
    for address in &addresses {
        for (direction, expected) in [
            (TraversalDirection::Out, whole.outgoing(address)),
            (TraversalDirection::In, whole.incoming(address)),
        ] {
            let read = service.edges_at(address, direction)?;
            assert_eq!(form(read.list()), form(expected), "{address} {direction:?}");
        }
    }
    for edge in whole.edges() {
        let unit = edge.occurrence().unit();
        assert_eq!(
            service.unit_module(unit)?.as_ref(),
            whole.edge_module(unit),
            "{unit}"
        );
    }
    assert!(
        service.captured_edges.whole.get().is_none(),
        "a read at an address reads no other edge"
    );
    Ok(())
}

#[test]
fn facts_at_a_name_are_those_of_the_whole_read_and_no_others() -> TestResult {
    use std::collections::BTreeSet;

    let names = |name: &str| BTreeSet::from([name.to_owned()]);
    let encoded =
        |records: Vec<&rift_protocol::occurrence::StoredOccurrence>| -> TestResult<Vec<String>> {
            let mut rows = records
                .into_iter()
                .map(serde_json::to_string)
                .collect::<Result<Vec<_>, _>>()?;
            rows.sort();
            Ok(rows)
        };
    let loaded = |others: usize| -> TestResult<(usize, usize, usize)> {
        let directory = tempfile::tempdir()?;
        let write = |path: &str, text: &str| std::fs::write(directory.path().join(path), text);
        write("leaf.mjs", "export function leaf() { return leaf(); }\n")?;
        write(
            "app.mjs",
            "import { leaf } from './leaf.mjs';\nexport function run() { leaf(); }\nrun();\n",
        )?;
        for other in 0..others {
            write(
                &format!("other{other}.mjs"),
                &format!("export function other{other}() {{ return other{other}(); }}\n"),
            )?;
        }
        let service = build(directory.path())?;
        let missing = service.named_facts(&names("missing"))?.ok_or("no facts")?;
        assert!(missing.symbols.is_empty() && missing.records.is_empty());
        assert!(missing.ends.is_empty());
        let facts = service.named_facts(&names("leaf"))?.ok_or("facts")?;
        assert!(
            service.captured_edges.whole.get().is_none(),
            "a read at a name reads no other edge"
        );
        let whole = service
            .occurrence_records()?
            .map_err(|error| format!("{error:?}"))?;
        let near = whole.iter().filter(|record| {
            let owner = record.owner.iter().map(|owner| &owner.candidate.owner);
            owner
                .chain([&record.target.candidate.owner])
                .any(|address| facts.symbols.contains(address))
        });
        assert_eq!(
            encoded(facts.records.iter().collect())?,
            encoded(near.collect())?
        );
        assert!(facts.ends.iter().any(|end| end.as_str().ends_with("#run")));
        Ok((facts.symbols.len(), facts.ends.len(), facts.records.len()))
    };
    let few = loaded(2)?;
    // The file module and the function it exports both have the name `leaf`.
    assert_eq!(few, (2, 2, 6));
    assert_eq!(loaded(40)?, few);
    Ok(())
}

/// A query that names a symbol assembles the objects that can carry the name, whatever the
/// size of the project.
#[test]
fn a_name_assembles_the_objects_that_can_carry_it() -> TestResult {
    let read = |others: usize| -> TestResult<[usize; 3]> {
        let directory = tempfile::tempdir()?;
        std::fs::write(
            directory.path().join("leaf.mjs"),
            "export function leaf() { return leaf(); }\n",
        )?;
        for other in 0..others {
            std::fs::write(
                directory.path().join(format!("other{other}.mjs")),
                format!("export function other{other}() {{}}\n"),
            )?;
        }
        let service = build(directory.path())?;
        let mut counts = [0; 3];
        for (count, name) in counts.iter_mut().zip(["missing", "leaf", "leaf"]) {
            let names = std::collections::BTreeSet::from([name.to_owned()]);
            let before = rift_index::objects_assembled();
            service.named_facts(&names)?.ok_or("facts")?;
            *count = rift_index::objects_assembled() - before;
        }
        Ok(counts)
    };
    let few = read(2)?;
    assert_eq!(few[0], 0, "no declaration has the name");
    assert!(
        (1..=2).contains(&few[1]),
        "the function and its module: {few:?}"
    );
    assert_eq!(few[2], 0, "an object is assembled once");
    assert_eq!(read(40)?, few);
    Ok(())
}

#[test]
fn facts_at_a_name_leave_an_address_a_package_shares_to_the_whole_read() -> TestResult {
    let directory = tempfile::tempdir()?;
    for (path, text) in [
        (
            "package.json",
            r#"{"name":"fixture","version":"1.0.0","dependencies":{"lib":"1.0.0"}}"#,
        ),
        ("lib.mjs", "export function load() {}\n"),
        (
            "far.mjs",
            "import { load } from 'lib';\nexport function far() { load(); }\n",
        ),
    ] {
        std::fs::write(directory.path().join(path), text)?;
    }
    let service = build(directory.path())?;
    let names = std::collections::BTreeSet::from(["load".to_owned()]);
    assert!(service.named_facts(&names)?.is_none());
    Ok(())
}

#[test]
fn facts_at_a_name_find_a_value_its_declaration_file_names_otherwise() -> TestResult {
    let directory = tempfile::tempdir()?;
    for (path, text) in [
        (
            "package.json",
            r#"{"name":"beacon","version":"1.0.0","main":"index.mjs","types":"index.d.ts"}"#,
        ),
        ("index.mjs", "export const load = 1;\n"),
        (
            "index.d.ts",
            "declare const typed: number;\nexport { typed as load };\n",
        ),
    ] {
        std::fs::write(directory.path().join(path), text)?;
    }
    let service = build(directory.path())?;
    let address = SymbolAddress::parse("rift://symbol/javascript/beacon#load")?;
    let held = crate::read::canonical::symbol_contributions(&service, &address)?;
    let named = held
        .contributions()
        .map(|row| row.symbol().name.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(named, ["load", "typed"].into());
    // The two declarations are candidates of one address, so the whole read decides.
    for name in ["load", "typed"] {
        let asked = std::collections::BTreeSet::from([name.to_owned()]);
        assert!(service.named_facts(&asked)?.is_none(), "{name}");
    }
    Ok(())
}

fn assert_captured_release_revision(
    service: &ReadService,
    records: &[rift_protocol::occurrence::StoredOccurrence],
    release: &rift_protocol::occurrence::StoredOccurrence,
) -> TestResult {
    let version = service
        .dependency_context()
        .entries()
        .iter()
        .find(|entry| entry.manager == "stdlib" && entry.name == "rust")
        .and_then(|entry| entry.version.as_deref())
        .ok_or("selected Rust toolchain version")?;
    assert_eq!(
        release.target.revision.as_ref(),
        Some(&Revision::release(
            &rift_protocol::identity::SymbolNamespace::Runtime {
                runtime: "rust".to_owned()
            },
            version
        )?)
    );
    let captured = super::super::captured::CapturedEdges::new(service.index(), records)?;
    let captured_release = captured
        .edges()
        .find(|edge| edge.to() == &release.target.candidate.owner)
        .ok_or("captured release target")?;
    assert_eq!(
        captured_release.to_protocol().target_revision,
        release.target.revision
    );
    Ok(())
}

fn file_module_and_release_sources(directory: &std::path::Path) -> TestResult {
    std::fs::write(
        directory.join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"1.98.1\"\n",
    )?;
    std::fs::write(
        directory.join("entry.ts"),
        "export * as tools from './tools.js';",
    )?;
    std::fs::write(directory.join("tools.ts"), "export const value = 1;")?;
    std::fs::write(
        directory.join("user.ts"),
        "import * as bare from './bare.js';\nexport const held = bare;",
    )?;
    std::fs::write(directory.join("bare.ts"), "// Declares and uses nothing.\n")?;
    std::fs::write(
        directory.join("Cargo.toml"),
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )?;
    std::fs::create_dir(directory.join("src"))?;
    std::fs::write(
        directory.join("src/lib.rs"),
        "pub fn encode() -> Result<(), ()> { Ok(()) }\n",
    )?;
    Ok(())
}

#[test]
fn occurrence_records_bind_file_modules_and_release_targets() -> TestResult {
    let directory = tempfile::tempdir()?;
    file_module_and_release_sources(directory.path())?;
    let service = build(directory.path())?;
    let records = service
        .occurrence_records()?
        .map_err(|error| format!("{error:?}"))?;
    let ends = records
        .iter()
        .map(|record| {
            let owner = record
                .owner
                .as_ref()
                .map(|owner| owner.candidate.owner.as_str());
            (
                record.kind.0.as_str(),
                owner,
                record.target.candidate.owner.as_str(),
            )
        })
        .collect::<std::collections::BTreeSet<_>>();
    let entry = "rift://symbol/typescript/entry";
    let tools = "rift://symbol/typescript/tools";
    for expected in [
        ("imports", Some(entry), tools),
        (
            "aliases",
            Some("rift://symbol/typescript/entry#tools"),
            tools,
        ),
        (
            "contains",
            Some(tools),
            "rift://symbol/typescript/tools#value",
        ),
    ] {
        assert!(ends.contains(&expected), "{expected:?} in {ends:#?}");
    }
    let module = records
        .iter()
        .filter_map(|record| record.owner.as_ref())
        .find(|owner| owner.candidate.owner.as_str() == tools)
        .ok_or("module owner")?;
    assert_eq!(module.member, tools, "the module is its own member");
    assert_eq!(
        module.source.to_string(),
        "rift://source?namespace=local&project=local&worktree=local&path=tools.ts#0-23",
        "the file is the source of its module"
    );
    let bare = records
        .iter()
        .find(|record| record.target.candidate.owner.as_str().ends_with("/bare"))
        .ok_or_else(|| format!("an import of a module that owns no use in {ends:#?}"))?;
    assert_eq!(bare.kind.0, "imports");
    assert!(bare.target.source.is_none(), "the module has no member");
    let release = records
        .iter()
        .find(|record| record.target.candidate.provider == "global")
        .ok_or_else(|| format!("a release target in {ends:#?}"))?;
    assert!(
        release.target.source.is_none(),
        "no release publication is selected"
    );
    assert!(
        release
            .target
            .candidate
            .owner
            .as_str()
            .starts_with("rift://symbol/rust/")
    );
    assert_captured_release_revision(&service, &records, release)?;
    Ok(())
}

/// The service over `files`, built while each of `closed`, files among them or folders, has
/// `mode`.
#[cfg(unix)]
fn built_beside_closed(
    files: &[(&str, &str)],
    closed: &[&str],
    mode: u32,
) -> TestResult<(tempfile::TempDir, ReadService)> {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir()?;
    let root = directory.path();
    for (path, text) in files {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().ok_or("a folder")?)?;
        std::fs::write(path, text)?;
    }
    let mut open = Vec::new();
    for closed in closed {
        let closed = root.join(closed);
        open.push((closed.clone(), std::fs::metadata(&closed)?.permissions()));
        std::fs::set_permissions(closed, std::fs::Permissions::from_mode(mode))?;
    }
    let service = build(root);
    for (closed, permissions) in open {
        std::fs::set_permissions(closed, permissions)?;
    }
    Ok((directory, service?))
}

/// What `symbols` names as unreadable for `address`. `edges` and `flows` say the same, and none
/// of the three names a closest symbol beside it.
fn unreadable(service: &ReadService, address: &str) -> TestResult<Option<String>> {
    use rift_protocol::mcp_edges::EdgesInclude;
    use rift_protocol::read::TraversalDirection::In;

    let request: SymbolCandidatesParams =
        serde_json::from_value(serde_json::json!({ "fqdn": address }))?;
    let context = service.local_context()?;
    let read = service.symbol_candidates(&request, &context)?;
    assert!(read.is_valid_for_request(&request), "{read:?}");
    let place = read.unreadable.as_ref().map(ToString::to_string);
    assert!(place.is_none() || read.closest.is_empty(), "{read:?}");

    let claims = rift_index::ProviderClaims::default();
    let edges = service.symbol_edges_in_context(
        &request,
        &[In],
        EdgesInclude::default(),
        None,
        &context,
        &claims,
    )?;
    assert_eq!(edges.unreadable, read.unreadable);
    assert_eq!(edges.closest, read.closest);

    let params = serde_json::from_value(serde_json::json!({"from": address, "to": address}))?;
    let flows = service.flows_in_context(&params, &context, &claims, |record| record, None);
    let slugs = [
        errors::server::read_permission_denied::SLUG,
        errors::server::read_manifest_unreadable::SLUG,
    ];
    if let Some(place) = &place {
        let error = flows.err().ok_or("a refusal")?;
        let entry = read.unreadable.expect("unreadable entry");
        let expected = if entry.other_manifests.is_empty() {
            slugs[usize::from(entry.line.is_some())]
        } else {
            errors::server::read_manifest_ambiguous::SLUG
        };
        assert_eq!(error.slug(), expected);
        assert_eq!(error.message(), place);
    } else if let Err(error) = flows {
        assert!(!slugs.contains(&error.slug()), "{error}");
    }
    Ok(place)
}

/// Whether a symbol exists is not known in a file or folder that this process may not open, so
/// the answer names that one, also below a project's `src`.
#[cfg(unix)]
#[test]
fn an_address_in_a_closed_file_or_folder_names_it() -> TestResult {
    let own = ("app.py", "def inner_pkg(): pass\n");
    let project = ("pyproject.toml", "[project]\nname = 'demo'\n");
    let packed = ("src/pkg/inner.py", "def inner_pkg(): pass\n");
    let inner = ("pkg/inner.py", "def inner_pkg(): pass\n");
    let package = ("pkg/__init__.py", "def inner_pkg(): pass\n");
    let script = ("lib/a.ts", "export function inner() {}\n");
    let beside = ("lib.ts", "export function other() {}\n");
    let other = ("src/pkg/other.py", "def other(): pass\n");
    let python = "rift://symbol/python/pkg/inner#inner_pkg";
    let whole = "rift://symbol/python/pkg#inner_pkg";
    let typescript = "rift://symbol/typescript/lib/a#inner";
    for (files, closed, mode, address, named) in [
        (
            vec![own, inner],
            "pkg/inner.py",
            0o000,
            python,
            "file pkg/inner.py",
        ),
        (vec![own, inner], "pkg", 0o000, python, "folder pkg"),
        (vec![own, inner], "pkg", 0o444, python, "file pkg/inner.py"),
        (
            vec![own, package],
            "pkg/__init__.py",
            0o000,
            whole,
            "file pkg/__init__.py",
        ),
        (
            vec![own, project, packed],
            "src/pkg",
            0o000,
            python,
            "folder src/pkg",
        ),
        (
            vec![own, script],
            "lib/a.ts",
            0o000,
            typescript,
            "file lib/a.ts",
        ),
        (vec![own, script], "lib", 0o000, typescript, "folder lib"),
        // An open file beside the folder, or in one of the same package, does not hold the module.
        (vec![beside, script], "lib", 0o000, typescript, "folder lib"),
        (
            vec![own, project, inner, other],
            "pkg",
            0o000,
            python,
            "folder pkg",
        ),
    ] {
        let (_directory, service) = built_beside_closed(&files, &[closed], mode)?;
        let expected = format!("{named} cannot be opened: permission denied");
        assert_eq!(unreadable(&service, address)?, Some(expected), "{mode:o}");
    }
    Ok(())
}

/// A closed folder holds the modules below its path. The module at that path is one of a file
/// beside the folder, which is named when it is closed too.
#[cfg(unix)]
#[test]
fn a_closed_folder_does_not_hold_the_module_beside_it() -> TestResult {
    let address = "rift://symbol/typescript/lib#other";
    let script = ("lib/a.ts", "export function inner() {}\n");
    let beside = ("lib.ts", "export function other() {}\n");
    let open = ("app.ts", "export function other() {}\n");

    let files = [open, script, beside];
    let (_directory, service) = built_beside_closed(&files, &["lib", "lib.ts"], 0o000)?;
    let named = unreadable(&service, address)?;
    let expected = "file lib.ts cannot be opened: permission denied";
    assert_eq!(named.as_deref(), Some(expected));

    let (_directory, service) = built_beside_closed(&[open, script], &["lib"], 0o000)?;
    assert_eq!(unreadable(&service, address)?, None);
    let request = serde_json::from_value(serde_json::json!({ "fqdn": address }))?;
    let read = service.symbol_candidates(&request, &service.local_context()?)?;
    assert!(!read.closest.is_empty(), "{read:?}");
    Ok(())
}

/// An address that need not be in the closed place gets the answer it gets without one.
#[cfg(unix)]
#[test]
fn an_address_that_a_closed_place_may_not_hold_does_not_exist() -> TestResult {
    const LISTED: &str = "[build-system]\nrequires = ['setuptools==80.9.0']\n\
         build-backend = 'setuptools.build_meta'\n[tool.setuptools]\npackages = ['pkg']\n";
    let own = ("app.py", "def other(): pass\n");
    let inner = ("pkg/inner.py", "def inner_pkg(): pass\n");
    let stub = ("pkg/inner.pyi", "def other() -> None: ...\n");
    let packed = ("src/pkg/other.py", "def other(): pass\n");
    let project = ("pyproject.toml", "[project]\nname = 'demo'\n");
    let listed = ("pyproject.toml", LISTED);
    let ignored = (".gitignore", "pkg/\n");
    let library = ("json/inner.py", "def inner(): pass\n");
    let script = ("lib/a.ts", "export function inner() {}\n");
    let beside = ("lib.ts", "export function other() {}\n");
    let manifest = (
        "Cargo.toml",
        "[package]\nname = 'demo'\nversion = '1.0.0'\n",
    );
    let root = ("src/lib.rs", "pub mod inner;\npub fn other() {}\n");
    let module = ("src/inner.rs", "pub fn inner() {}\n");
    let python = "rift://symbol/python/pkg/inner#inner_pkg";
    for (files, closed, address) in [
        // Another module, another language, and a name that only begins like the folder.
        (
            vec![own, inner],
            "pkg/inner.py",
            "rift://symbol/python/pkg/innr#inner_pkg",
        ),
        (
            vec![own, inner],
            "pkg/inner.py",
            "rift://symbol/typescript/pkg/inner#inner_pkg",
        ),
        (
            vec![own, inner],
            "pkg",
            "rift://symbol/python/pkg_two/inner#inner_pkg",
        ),
        // An open file is a part of the same module.
        (vec![own, inner, stub], "pkg/inner.py", python),
        (
            vec![script, beside],
            "lib",
            "rift://symbol/typescript/lib#missing",
        ),
        // The folder adds nothing to the names of the modules in it.
        (vec![own, project, packed], "src", python),
        // The manifest selects the modules.
        (vec![own, listed, inner], "pkg/inner.py", python),
        // The rules hide the folder.
        (vec![own, ignored, inner], "pkg", python),
        // The address belongs to the standard library.
        (
            vec![own, library],
            "json",
            "rift://symbol/python/json/inner#inner",
        ),
        // The path of a Rust file does not tell its module.
        (
            vec![manifest, root, module],
            "src/inner.rs",
            "rift://symbol/rust/demo/inner#inner",
        ),
    ] {
        let (_directory, service) = built_beside_closed(&files, &[closed], 0o000)?;
        assert_eq!(unreadable(&service, address)?, None, "{closed}: {address}");
    }
    Ok(())
}

// One question can name many addresses the project does not hold. Their closest symbols come
// from one pass over the project and are those each address gets alone.
#[test]
fn missing_addresses_of_one_question_share_one_pass() -> TestResult {
    let directory = tempfile::tempdir()?;
    rust_package(directory.path(), "pub mod config;\n\npub fn load() {}\n")?;
    let service = build(directory.path())?;
    let context = service.local_context()?;
    let requests = [
        "rift://symbol/rust/beacon/config#load_confg",
        "rift://symbol/rust/beacon#load",
        "rift://symbol/rust/core/result#Result",
        "rift://symbol/rust/beacon/cli#parse_argument",
        "rift://symbol/rust/absent#load",
        "rift://symbol/typescript/index#load",
    ]
    .into_iter()
    .map(|address| serde_json::from_value(serde_json::json!({ "fqdn": address })))
    .collect::<Result<Vec<SymbolCandidatesParams>, _>>()?;
    let alone = requests
        .iter()
        .map(|request| service.symbol_candidates(request, &context))
        .collect::<Result<Vec<_>, _>>()?;
    let explained = alone
        .iter()
        .map(|read| (read.library.is_some(), !read.closest.is_empty()))
        .collect::<Vec<_>>();
    let (closest, found, library) = ((false, true), (false, false), (true, false));
    // No symbol of the project is written in the language of the last address.
    let nothing = (false, false);
    assert_eq!(
        explained,
        [closest, found, library, closest, closest, nothing]
    );
    let mut together = requests
        .iter()
        .map(|request| service.held_symbol_candidates(request, &context))
        .collect::<Result<Vec<_>, _>>()?;
    let before = CLOSEST_PASSES.get();
    service.explain_missing(&mut together)?;
    assert_eq!(CLOSEST_PASSES.get() - before, 1);
    service.place_sources(&mut together);
    assert_eq!(together, alone);
    Ok(())
}

// The edges of many addresses the project does not hold name the same symbols and libraries as
// `symbols` does, from one pass too.
#[test]
fn missing_addresses_of_one_edges_question_share_one_pass() -> TestResult {
    let directory = tempfile::tempdir()?;
    rust_package(directory.path(), "pub mod config;\n\npub fn load() {}\n")?;
    let service = build(directory.path())?;
    let context = service.local_context()?;
    let directions = [rift_protocol::read::TraversalDirection::In];
    let include = rift_protocol::mcp_edges::EdgesInclude::default();
    let claims = rift_index::ProviderClaims::default();
    let (mut edges, mut expected) = (Vec::new(), Vec::new());
    for address in [
        "rift://symbol/rust/beacon/config#load_confg",
        "rift://symbol/rust/core/result#Result",
        "rift://symbol/rust/beacon/cli#parse_argument",
        "rift://symbol/typescript/index#load",
    ] {
        let request: SymbolCandidatesParams =
            serde_json::from_value(serde_json::json!({ "fqdn": address }))?;
        let symbols = service.symbol_candidates(&request, &context)?;
        expected.push((symbols.closest, symbols.library));
        let held = service.edge_publication(&request, &directions, &context, &claims, &|| false)?;
        let read = service.every_published_edge(&held, &request, &directions, include, &context)?;
        edges.push(read);
    }
    let before = CLOSEST_PASSES.get();
    service.explain_missing_edges(&mut edges, &|| false)?;
    assert_eq!(CLOSEST_PASSES.get() - before, 1);
    let named = edges.into_iter().map(|read| (read.closest, read.library));
    assert_eq!(named.collect::<Vec<_>>(), expected);
    Ok(())
}

// Once nobody waits for the answer, the pass for closest names compares no further symbol.
#[test]
fn a_pass_for_closest_names_ends_when_nobody_waits_for_it() -> TestResult {
    let directory = tempfile::tempdir()?;
    rust_package(directory.path(), "pub fn load() {}\n")?;
    let service = build(directory.path())?;
    let missing: SymbolEdgesResult = serde_json::from_value(serde_json::json!({
        "fqdn": "rift://symbol/rust/beacon#laod",
        "candidates": [],
        "pagination": {"page": 1, "pages": 1, "max_results": 10, "total": 0},
    }))?;
    let explain = |cancelled: bool| {
        let (mut read, before) = ([missing.clone()], NAMES_NORMALIZED.get());
        let explained = service.explain_missing_edges(&mut read, &|| cancelled);
        (explained, NAMES_NORMALIZED.get() - before)
    };
    let (explained, compared) = explain(false);
    explained?;
    assert!(compared > 0);
    let (ended, compared) = explain(true);
    let ended = ended.expect_err("a pass nobody waits for");
    assert_eq!(ended.slug(), errors::server::read_cancelled::SLUG);
    assert_eq!(compared, 0);
    Ok(())
}

// A question whose addresses all exist, or name a library, needs no closest symbol.
#[test]
fn a_question_without_a_misspelled_address_looks_for_no_closest_symbol() -> TestResult {
    let directory = tempfile::tempdir()?;
    rust_package(directory.path(), "pub mod config;\n\npub fn load() {}\n")?;
    let service = build(directory.path())?;
    let context = service.local_context()?;
    let before = CLOSEST_PASSES.get();
    for address in [
        "rift://symbol/rust/beacon#load",
        "rift://symbol/rust/core/result#Result",
    ] {
        let request = serde_json::from_value(serde_json::json!({ "fqdn": address }))?;
        service.symbol_candidates(&request, &context)?;
    }
    assert_eq!(CLOSEST_PASSES.get() - before, 0);
    Ok(())
}

// Many addresses normalize the names of each symbol of their languages once, and each gets the
// symbols it gets alone.
#[test]
fn many_missing_addresses_normalize_each_name_once() -> TestResult {
    let parsed = |addresses: &[&str]| {
        let parsed = addresses.iter();
        let parsed = parsed.map(|address| SymbolAddress::parse(address));
        parsed.collect::<Result<Vec<_>, _>>()
    };
    let wanted = parsed(&[
        "rift://symbol/rust/beacon/config#load_confg",
        "rift://symbol/rust/beacon/config#Relay/opens",
        "rift://symbol/rust/absent#parse",
        "rift://symbol/typescript/index#loadCnfig",
    ])?;
    let names = parsed(&[
        "rift://symbol/rust/beacon/cli#parse_argument",
        "rift://symbol/rust/beacon/config#Relay",
        "rift://symbol/rust/beacon/config#Relay/open",
        "rift://symbol/rust/beacon/config#load_config",
        "rift://symbol/typescript/index#loadConfig",
        "rift://symbol/python/index#load_config",
    ])?;
    for scope in [ClosestScope::Language, ClosestScope::Module] {
        let alone = wanted
            .iter()
            .map(|symbol| closest_symbols(symbol, scope, names.iter()))
            .collect::<Vec<_>>();
        assert_eq!(alone[0][0], &names[3]);
        assert_eq!(alone[1][0], &names[2]);
        // No symbol stands in the module of this address.
        let elsewhere = (scope == ClosestScope::Language).then_some(&names[0]);
        assert_eq!(alone[2].first().copied(), elsewhere);
        assert_eq!(alone[3], [&names[4]]);
        let before = NAMES_NORMALIZED.get();
        assert_eq!(closest_to_each(&wanted, scope, names.iter()), alone);
        // No address is of the last language, and none names the module of the first symbol.
        let compared = match scope {
            ClosestScope::Language => 5,
            ClosestScope::Module => 4,
        };
        assert_eq!(NAMES_NORMALIZED.get() - before, compared);
    }
    Ok(())
}

#[test]
fn closest_names_keep_the_same_language_and_module() {
    let requested = SymbolAddress::parse("rift://symbol/rust/example_project/config#load_confg")
        .expect("symbol");
    let names = [
        "rift://symbol/typescript/example_project/config#load_confg",
        "rift://symbol/rust/example_project/other#load_confg",
        "rift://symbol/rust/example_project/config#parse_config",
        "rift://symbol/rust/example_project/config#load_config",
        "rift://symbol/rust/example_project/config#load_default_config",
    ]
    .map(|name| SymbolAddress::parse(name).expect("symbol"));
    let expected = vec![&names[3], &names[4]];
    for scope in [ClosestScope::Language, ClosestScope::Module] {
        assert_eq!(closest_symbols(&requested, scope, names.iter()), expected);
        assert_eq!(
            closest_symbols(&requested, scope, names.iter().rev()),
            expected
        );
    }
}

#[test]
fn a_misspelled_module_has_closest_names_in_the_language_alone() {
    let requested =
        SymbolAddress::parse("rift://symbol/rust/example_project/absent#load").expect("symbol");
    let names = ["rift://symbol/rust/example_project/config#load_config"]
        .map(|name| SymbolAddress::parse(name).expect("symbol"));
    assert_eq!(
        closest_symbols(&requested, ClosestScope::Language, names.iter()),
        [&names[0]]
    );
    assert!(closest_symbols(&requested, ClosestScope::Module, names.iter()).is_empty());
}

#[test]
fn a_misspelled_name_is_closest_to_its_neighbours() {
    let requested = SymbolAddress::parse("rift://symbol/rust/docs_example#beacn").expect("symbol");
    let names = [
        "rift://symbol/rust/docs_example#data_dir",
        "rift://symbol/rust/docs_example#beacon",
    ]
    .map(|name| SymbolAddress::parse(name).expect("symbol"));
    let expected = vec![&names[1], &names[0]];
    for scope in [ClosestScope::Language, ClosestScope::Module] {
        assert_eq!(closest_symbols(&requested, scope, names.iter()), expected);
    }
}

// Each source of a read names the line where it begins and the visibility it declares.
#[test]
fn candidate_sources_name_their_line_and_visibility() -> TestResult {
    let directory = tempfile::tempdir()?;
    rust_package(
        directory.path(),
        "pub mod config;\n\n/// Loads the configuration.\npub fn load() {}\n",
    )?;
    let service = build(directory.path())?;
    let request: SymbolCandidatesParams =
        serde_json::from_value(serde_json::json!({ "fqdn": "rift://symbol/rust/beacon#load" }))?;
    let SymbolCandidatesResult { candidates, .. } =
        service.symbol_candidates(&request, &service.local_context()?)?;
    let sources = candidates
        .iter()
        .flat_map(|candidate| &candidate.sources)
        .map(|source| (source.line, source.visibility.as_deref()))
        .collect::<Vec<_>>();
    assert_eq!(sources, [(Some(4), Some("pub"))], "{candidates:?}");
    Ok(())
}

/// The sources of `symbol` in a package with one file `index.ts` holding `body`.
fn symbol_sources(
    body: &str,
    symbol: &str,
) -> TestResult<Vec<rift_protocol::symbol_read::SymbolSource>> {
    let directory = tempfile::tempdir()?;
    std::fs::write(directory.path().join("index.ts"), body)?;
    let reads = build(directory.path())?;
    let request = SymbolCandidatesParams {
        fqdn: SymbolAddress::parse(symbol)?,
        page: 1,
        max_results: 10,
        revision: None,
        source: None,
        binding: None,
        include: std::collections::BTreeSet::default(),
    };
    let SymbolCandidatesResult { candidates, .. } =
        reads.symbol_candidates(&request, &reads.local_context()?)?;
    Ok(candidates
        .into_iter()
        .flat_map(|candidate| candidate.sources)
        .collect())
}

#[test]
fn a_preview_stops_after_100_lines_and_the_source_counts_them_all() -> TestResult {
    use std::fmt::Write as _;
    let mut body = String::from("export function long() {\n");
    for index in 0..149 {
        writeln!(body, "  const line{index} = {index};").expect("write");
    }
    body.push_str("}\n");
    let sources = symbol_sources(&body, "rift://symbol/typescript/index#long")?;
    let [source] = sources.as_slice() else {
        return Err(format!("one source: {sources:#?}").into());
    };
    assert_eq!(source.lines, Some(151));
    let preview = source.preview.as_deref().ok_or("preview")?;
    assert_eq!(preview.split('\n').count(), SYMBOL_PREVIEW_LINES);
    assert!(preview.starts_with("function long() {\n  const line0"));
    assert!(preview.ends_with("const line98 = 98;"), "{preview}");
    Ok(())
}

#[test]
fn a_short_preview_holds_the_whole_source() -> TestResult {
    let sources = symbol_sources(
        "export function short() {\n  return 1;\n}\n",
        "rift://symbol/typescript/index#short",
    )?;
    let [source] = sources.as_slice() else {
        return Err(format!("one source: {sources:#?}").into());
    };
    assert_eq!(source.lines, Some(3));
    assert_eq!(
        source.preview.as_deref(),
        Some("function short() {\n  return 1;\n}")
    );
    Ok(())
}

/// A read of all uses looks up the runtime of each target once, however many uses name it, and
/// ends between two targets when nobody waits for it any more.
#[test]
fn a_read_looks_up_the_runtime_of_each_target_once_and_ends_when_cancelled() -> TestResult {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const USES: usize = 50;
    let body = |edit: &str| {
        let uses = "  describe('runs');\n  local();\n".repeat(USES);
        format!(
            "import {{ describe }} from 'node:test';\nfunction local() {{}}\nexport function run() {{\n{uses}}}\n{edit}"
        )
    };
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("use.mjs");
    std::fs::write(&path, body(""))?;
    let previous = build(directory.path())?;
    std::fs::write(&path, body("export function added() {}\n"))?;
    let changes = rift_index::capture_changes(
        directory.path(),
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        previous.index(),
    )?
    .into_changes();
    let edited = previous.edited_cancellable(&changes, &|| false)?;
    assert!(edited.index().base().is_some(), "the edit lies over main");

    for service in [&previous, &edited] {
        let mut records = service
            .index
            .occurrence_records(&service.local_context()?)
            .map_err(|reason| format!("{reason:?}"))?;
        let mut named = BTreeMap::<SymbolAddress, usize>::new();
        for record in records
            .iter()
            .filter(|record| record.target.revision.is_none())
        {
            let target = record.target.candidate.owner.clone();
            *named.entry(target).or_default() += 1;
        }
        let describe = SymbolAddress::parse("rift://symbol/javascript/test#describe")?;
        assert!(named.get(&describe) >= Some(&USES), "{named:?}");
        assert!(named.len() > 1, "{named:?}");

        let asked = AtomicUsize::new(0);
        let owner_of = |target: &SymbolAddress| {
            asked.fetch_add(1, Ordering::Relaxed);
            service.index.external_target_owner(target)
        };
        let cancelled = || asked.load(Ordering::Relaxed) == 1;
        let ended = service.select_runtime_releases(&mut records.clone(), &owner_of, &cancelled);
        assert!(matches!(ended, Err(PublicationEnd::Cancelled)), "{ended:?}");
        assert_eq!(asked.load(Ordering::Relaxed), 1);

        asked.store(0, Ordering::Relaxed);
        service
            .select_runtime_releases(&mut records, &owner_of, &|| false)
            .map_err(|end| format!("{end:?}"))?;
        assert_eq!(asked.load(Ordering::Relaxed), named.len(), "{named:?}");
    }
    Ok(())
}

#[test]
fn rust_fields_and_methods_keep_their_own_kind_at_qualified_addresses() -> TestResult {
    let directory = tempfile::tempdir()?;
    rust_package(
        directory.path(),
        "pub struct View { head: u32 }\nimpl View { pub fn head(&self) -> u32 { self.head } }\n",
    )?;
    let service = build(directory.path())?;
    let bare = "rift://symbol/rust/beacon#View/head";
    let context = service.local_context()?;
    let request: SymbolCandidatesParams = serde_json::from_value(serde_json::json!({"fqdn":bare}))?;
    // The same spelling denotes two declarations. A caller must choose the namespace.
    let ambiguous = service
        .symbol_candidates(&request, &context)
        .expect_err("ambiguous address");
    assert!(ambiguous.detail().contains("ambiguous Rust address"));
    for (suffix, kind) in [("field", "field_declaration"), ("value", "function")] {
        let mut request: SymbolCandidatesParams =
            serde_json::from_value(serde_json::json!({"fqdn":format!("{bare}@{suffix}")}))?;
        let result = service.symbol_candidates(&request, &context)?;
        assert_eq!(result.candidates.len(), 1);
        let candidate = result
            .candidates
            .iter()
            .find(|candidate| candidate.symbol.kind.0 == kind)
            .ok_or(kind)?;
        assert_eq!(candidate.sources.len(), 1);
        request.source = Some(candidate.sources[0].uri.clone());
        let selected = service.symbol_candidates(&request, &context)?;
        assert_eq!(selected.candidates, std::slice::from_ref(candidate));
    }
    Ok(())
}

#[test]
fn a_rust_field_and_its_method_are_both_searchable() -> TestResult {
    use rift_search::sparql::{
        GraphAnswer, GraphDataset, GraphLimits, GraphQuery, QueryCancellation, SymbolSelection,
    };
    let directory = tempfile::tempdir()?;
    rust_package(
        directory.path(),
        "pub struct View { head: u32 }\nimpl View { pub fn head(&self) -> u32 { self.head } }\n",
    )?;
    let service = build(directory.path())?;
    let input = service.local_search_view_input()?;
    let cancellation = QueryCancellation::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let mut dataset = GraphDataset::builder(GraphLimits::default());
    input.project_symbols(
        &service,
        SymbolSelection::Named("head"),
        &mut dataset,
        &cancellation,
        deadline,
    )?;
    let dataset = dataset.build();
    for selection in [
        "",
        r#"; :kind "field_declaration""#,
        r#"; :kind "function""#,
    ] {
        let query = GraphQuery::parse(
            &format!(r#"SELECT DISTINCT ?s {{ ?s a :Symbol; :name "head" {selection} }}"#),
            dataset.limits(),
        )?;
        let Ok(GraphAnswer::Solutions(table)) = dataset.evaluate(&query, &cancellation)? else {
            panic!("expected a symbol");
        };
        // DISTINCT keeps both qualified addresses. Each kind selects exactly one.
        assert_eq!(
            table.rows.len(),
            if selection.is_empty() { 2 } else { 1 },
            "{selection}"
        );
    }
    Ok(())
}
