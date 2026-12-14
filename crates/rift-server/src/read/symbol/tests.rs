use super::*;
use rift_core::{SourceVisibility, TextFileInclusion};
use rift_index::WorkspaceIndexLimits;
use rift_protocol::configuration::HistoryConfiguration;
use rift_protocol::read::SymbolFqdn;
use rift_protocol::revision::Revision;
use rift_protocol::symbol_read::{SymbolCandidatesParams, SymbolCandidatesResult};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// An answer without the revision it names, which two services over one tree name apart.
fn unrevised<T: serde::Serialize>(answer: &T) -> serde_json::Value {
    let mut value = serde_json::to_value(answer).expect("answer serializes");
    if let Some(object) = value.as_object_mut() {
        object.remove("revision");
    }
    value
}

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

fn open_identity(service: &ReadService) -> TestResult<SymbolFqdn> {
    let matched = service.index.symbols("open", 1)?[0];
    let identity = service
        .index
        .assembled_symbol(matched)?
        .identity()
        .ok_or("canonical identity")?
        .as_str()
        .to_owned();
    Ok(SymbolFqdn::parse(&(identity)).expect("canonical symbol FQDN"))
}

fn presence(service: &ReadService, fqdn: &str) -> TestResult<SymbolPresence> {
    Ok(service.symbol_presence(&SymbolFqdn::parse(fqdn)?, None)?)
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

#[test]
fn singleton_contributions_match_the_full_declaration_directory() -> TestResult {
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
    let id = SymbolFqdn::parse("rift://symbol/local/~/typescript/@file/index.ts#known")?;
    let key = rift_protocol::identity::SymbolFqdn::parse(id.as_str())?;
    let property = rift_protocol::identity::SymbolFqdn::parse(
        "rift://symbol/local/~/typescript/@file/index.ts#recursive",
    )?;
    assert!(
        reads
            .index
            .normalized_graph()
            .records()
            .iter()
            .any(|record| {
                record.identity() == Some(&property) && record.contributions().len() == 2
            })
    );
    assert!(reads.index.exact_relative_singleton(&property).is_none());
    let mut params = rift_protocol::read::SymbolSyntaxParams {
        fqdn: rift_protocol::symbol_read::SymbolFqdns::one(id),
        registry: None,
        revision: None,
        page: 1,
        max_results: 1,
    };
    let direct = reads.symbol_syntax(&params)?;
    assert!(reads.index.exact_relative_singleton(&key).is_some());
    params.revision = Some(reads.served_revision()?);
    assert_eq!(direct, reads.symbol_syntax(&params)?);
    assert!(reads.index.exact_relative_singleton(&key).is_none());

    std::fs::write(&path, source.replace("return 1", "return 2"))?;
    let cold = build(directory.path())?;
    let changes =
        rift_index::PathChanges::between(&reads.workspace_digests(), &cold.workspace_digests());
    let current = reads.rebuilt(&changes)?;
    params.revision = None;
    let fresh = current.symbol_syntax(&params)?;
    assert_ne!(fresh, direct);
    assert!(current.index.exact_relative_singleton(&key).is_some());
    params.revision = Some(cold.served_revision()?);
    assert_eq!(unrevised(&fresh), unrevised(&cold.symbol_syntax(&params)?));
    assert!(cold.index.exact_relative_singleton(&key).is_none());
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
        rift_index::PathChanges::between(&previous.workspace_digests(), &cold.workspace_digests());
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
        assert!(matches!(answer, SymbolCandidatesResult::Candidates { .. }));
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
        SymbolCandidatesResult::Candidates { .. }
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
        let result = presence(&service, "rift://symbol/local/~/javascript/beacon#missing")?;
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
fn a_symbol_past_the_public_name_bound_answers_unavailable() -> TestResult {
    let directory = tempfile::tempdir()?;
    let name = "x".repeat(rift_protocol::read::SYMBOL_NAME_CHARACTERS_MAX + 1);
    std::fs::write(
        directory.path().join("package.json"),
        r#"{"name":"beacon","version":"1.0.0","main":"index.js"}"#,
    )?;
    std::fs::write(
        directory.path().join("index.js"),
        format!("export function {name}() {{}}\n"),
    )?;
    let service = build(directory.path())?;
    let matched = service.index.symbols(&name, 1)?[0];
    let assembled = service.index.assembled_symbol(matched)?;
    let identity = assembled
        .identity()
        .ok_or("the long declaration has an established identity")?
        .as_str()
        .to_owned();
    assert_eq!(presence(&service, &identity)?, insufficient());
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
    presence(
        service,
        "rift://symbol/local/~/rust/beacon/config#load_confg",
    )
}

// Declarations in binary targets carry no identity; an exact miss in such a package
// still answers missing.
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
        presence(&service, "rift://symbol/local/~/rust/other#missing")?,
        insufficient()
    );
    Ok(())
}

#[test]
fn a_non_local_rust_miss_beside_a_broken_package_stays_unavailable() -> TestResult {
    let directory = tempfile::tempdir()?;
    rust_package_beside_a_broken_package(directory.path())?;
    let service = build(directory.path())?;
    assert_eq!(
        presence(
            &service,
            "rift://symbol/cargo/beacon/~/rust/beacon/config#load_confg"
        )?,
        insufficient()
    );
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
        presence(
            &service,
            "rift://symbol/local/~/rust/beacon/config#load_config"
        )?,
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
    let result = presence(&service, "rift://symbol/local/~/rust/beacon#main")?;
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
        presence(&service, "rift://symbol/local/~/rust/other#missing")?,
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
        presence(&service, "rift://symbol/local/~/rust/beacon#main")?,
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
    assert_insufficient(&service, "rift://symbol/local/~/rust/dup#present")?;
    let result = presence(&service, "rift://symbol/local/~/rust/beacon#main")?;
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
    assert_insufficient(&service, "rift://symbol/local/~/rust/ghost#present")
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
    assert_insufficient(&service, "rift://symbol/local/~/rust/hidden/item#absent")?;
    assert_insufficient(&service, "rift://symbol/local/~/rust/hidden#absent")?;
    let result = presence(&service, "rift://symbol/local/~/rust/binary#absent")?;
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
    let SymbolCandidatesResult::Candidates {
        candidates,
        pagination,
        ..
    } = service.symbol_candidates(&request, &service.local_context()?)?
    else {
        return Err("established overload candidate".into());
    };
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
    let SymbolCandidatesResult::Candidates {
        candidates: selected,
        ..
    } = service.symbol_candidates(&request, &service.local_context()?)?
    else {
        return Err("source-selected overload candidate".into());
    };
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].sources, vec![candidates[0].sources[0].clone()]);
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
    let SymbolCandidatesResult::Candidates { candidates, .. } =
        service.symbol_candidates(&request, &service.local_context()?)?
    else {
        return Err("independent candidates".into());
    };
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
        matches!(service.symbol_candidates(&request, &service.local_context()?)?,SymbolCandidatesResult::Candidates {candidates,..} if candidates.is_empty())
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
        let SymbolCandidatesResult::Candidates { candidates, .. } =
            service.symbol_candidates(&request, &service.local_context()?)?
        else {
            return Err("established TypeScript candidates".into());
        };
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
        let SymbolCandidatesResult::Candidates { candidates, .. } =
            service.symbol_candidates(&request, &service.local_context()?)?
        else {
            return Err("TypeScript candidates".into());
        };
        assert_eq!(candidates.len(), expected, "{name}");
    }
    Ok(())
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
        rift_index::WorkspaceContentCache::default(),
    )?)
}

/// The sources of every candidate `service` answers for `address` in its own context,
/// read again with each source selected; empty when it answers none.
fn state_sources(service: &ReadService, address: &str) -> TestResult<Vec<String>> {
    let context = service.local_context()?;
    let request: SymbolCandidatesParams =
        serde_json::from_value(serde_json::json!({ "fqdn": address }))?;
    let SymbolCandidatesResult::Candidates { candidates, .. } =
        service.symbol_candidates(&request, &context)?
    else {
        return Ok(Vec::new());
    };
    let mut sources = Vec::new();
    for source in candidates.iter().flat_map(|candidate| &candidate.sources) {
        let mut selected = request.clone();
        selected.source = Some(source.uri.clone());
        let SymbolCandidatesResult::Candidates { candidates, .. } =
            service.symbol_candidates(&selected, &context)?
        else {
            return Err(format!("{} does not select its own candidate", source.uri).into());
        };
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
