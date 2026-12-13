use super::*;
use rift_core::{SourceVisibility, TextFileInclusion};
use rift_index::WorkspaceIndexLimits;
use rift_protocol::configuration::HistoryConfiguration;
use rift_protocol::read::{SymbolFqdn, SymbolInclude};
use rift_protocol::revision::Revision;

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

fn request(id: SymbolFqdn) -> ExactSymbolParams {
    ExactSymbolParams {
        fqdn: id,
        registry: None,
        include: SymbolInclude {
            documentation: true,
            ..SymbolInclude::default()
        },
        revision: None,
        max_results: 1,
        page: 1,
    }
}

#[test]
fn current_singleton_reads_its_revision_without_initializing_the_directory() -> TestResult {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("index.ts");
    std::fs::write(&path, "export function known(x: number) { return x; }\n")?;
    let held = build(directory.path())?;
    let id = SymbolFqdn::parse("rift://symbol/local/~/typescript/@file/index.ts#known")?;
    let key = rift_protocol::identity::SymbolFqdn::parse(id.as_str())?;
    let mut params = request(id);
    params.include = SymbolInclude::default();

    let first = held.exact_current_symbol(&params)?;
    assert!(matches!(first, ExactSymbolResult::Found { .. }));
    assert!(held.index.exact_relative_singleton(&key).is_some());
    assert_eq!(first, held.exact_symbol(&params, true)?);
    assert!(held.index.exact_relative_singleton(&key).is_none());
    assert_eq!(first, held.exact_current_symbol(&params)?);

    std::fs::write(&path, "\nexport function known(x: number) { return x; }\n")?;
    let cold = build(directory.path())?;
    let changes =
        rift_index::PathChanges::between(&held.workspace_digests(), &cold.workspace_digests());
    let current = held.rebuilt(&changes)?;
    let fresh = current.exact_current_symbol(&params)?;
    assert_ne!(first, fresh);
    assert_eq!(
        unrevised(&fresh),
        unrevised(&cold.exact_symbol(&params, true)?)
    );
    assert!(current.index.exact_relative_singleton(&key).is_some());
    assert_eq!(first, held.exact_current_symbol(&params)?);

    params.revision = Some(held.served_revision()?);
    assert_eq!(
        current
            .exact_current_symbol(&params)
            .expect_err("the old tree is not served")
            .slug(),
        errors::server::read_revision_unserved::SLUG
    );
    assert!(current.index.exact_relative_singleton(&key).is_some());
    params.revision = Some(current.served_revision()?);
    assert_eq!(fresh, current.exact_current_symbol(&params)?);
    assert!(current.index.exact_relative_singleton(&key).is_none());
    Ok(())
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
fn current_exact_symbol_falls_back_for_docs_continuations_and_unavailable_identity() -> TestResult {
    let directory = tempfile::tempdir()?;
    std::fs::write(
        directory.path().join("index.ts"),
        "export function known() { return 1; }\n",
    )?;
    std::fs::write(directory.path().join("unavailable.ts"), b"\0binary")?;
    std::fs::write(
        directory.path().join("guide.md"),
        "Use [known](rift://symbol/local/~/typescript/@file/index.ts#known).\n",
    )?;
    let id = SymbolFqdn::parse("rift://symbol/local/~/typescript/@file/index.ts#known")?;
    let key = rift_protocol::identity::SymbolFqdn::parse(id.as_str())?;

    let with_docs = build(directory.path())?;
    let mut params = request(id.clone());
    let result = with_docs.exact_current_symbol(&params)?;
    let ExactSymbolResult::Found {
        documentation: Some(documentation),
        ..
    } = &result
    else {
        return Err("documentation must reach the ordinary owner".into());
    };
    assert_eq!(documentation.references.len(), 1);
    assert_eq!(result, with_docs.exact_symbol(&params, true)?);
    assert!(with_docs.index.exact_relative_singleton(&key).is_none());

    let mcp = build(directory.path())?;
    assert_eq!(
        unrevised(&mcp.exact_symbol_in_publication(&params, true, true)?),
        unrevised(&result)
    );
    assert!(mcp.index.exact_relative_singleton(&key).is_some());

    let continued = build(directory.path())?;
    params.include = SymbolInclude::default();
    params.page = 2;
    let result = continued.exact_current_symbol(&params)?;
    let ExactSymbolResult::Found { declarations, .. } = &result else {
        return Err("an established empty continuation is still found".into());
    };
    assert!(declarations.is_empty());
    assert_eq!(result, continued.exact_symbol(&params, true)?);
    assert!(continued.index.exact_relative_singleton(&key).is_none());

    let unavailable = build(directory.path())?;
    params.fqdn =
        SymbolFqdn::parse("rift://symbol/local/~/typescript/@file/unavailable.ts#unknown")?;
    params.page = 1;
    assert!(matches!(
        unavailable.exact_current_symbol(&params)?,
        ExactSymbolResult::Unavailable {
            reason: SymbolUnavailableReason::InsufficientCoverage,
            ..
        }
    ));
    Ok(())
}

#[test]
fn exact_hit_after_edit_matches_cold_pages_without_building_lexical_units() -> TestResult {
    let directory = tempfile::tempdir()?;
    let previous = service(directory.path(), true)?;
    let mut params = request(open_identity(&previous)?);
    std::fs::write(
        directory.path().join("index.d.ts"),
        OVERLOADS.replace("First overload", "Edited overload"),
    )?;
    let cold = build(directory.path())?;
    let changes =
        rift_index::PathChanges::between(&previous.workspace_digests(), &cold.workspace_digests());
    assert_eq!(changes.len(), 1);
    let edited = previous.rebuilt(&changes)?;
    let mut cold_params = params.clone();
    params.revision = Some(edited.served_revision()?);
    cold_params.revision = Some(cold.served_revision()?);
    let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
        .capture("trace")
        .install()?;
    for page in 1..=4 {
        params.page = page;
        cold_params.page = page;
        let answer = edited.exact_symbol(&params, true)?;
        assert!(matches!(answer, ExactSymbolResult::Found { .. }));
        assert_eq!(
            unrevised(&answer),
            unrevised(&cold.exact_symbol(&cold_params, true)?)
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
fn declaration_pages_continue_at_the_revision_they_were_read_at() -> TestResult {
    let directory = tempfile::tempdir()?;
    let service = service(directory.path(), true)?;
    let id = open_identity(&service)?;
    let served = service.served_revision()?;
    let mut params = request(id.clone());
    let mut starts = Vec::new();
    for page in 1..=4 {
        params.page = page;
        params.revision = Some(served.clone());
        let ExactSymbolResult::Found {
            symbol,
            revision,
            declarations,
            pagination,
            documentation,
            ..
        } = service.exact_symbol(&params, true)?
        else {
            return Err("an established symbol is found".into());
        };
        assert_eq!(revision, served);
        assert_eq!(symbol.signatures.len(), 3);
        assert_eq!(pagination, rift_protocol::read::Pagination::new(page, 1, 3));
        assert_eq!(declarations.len(), usize::from(page <= 3));
        assert!(documentation.is_some());
        starts.extend(
            declarations
                .iter()
                .map(|declaration| (declaration.path.clone(), declaration.range.start)),
        );
    }
    starts.sort();
    starts.dedup();
    assert_eq!(starts.len(), 3, "each page answers another declaration");

    let mut first = request(id);
    first.revision = Some(served);
    std::fs::write(
        directory.path().join("index.d.ts"),
        OVERLOADS.replace("First", "1st"),
    )?;
    let moved = build(directory.path())?;
    let refused = moved
        .exact_symbol(&first, true)
        .expect_err("another tree refuses");
    assert_eq!(refused.slug(), errors::server::read_revision_unserved::SLUG);
    Ok(())
}

#[test]
fn a_tree_revision_the_service_no_longer_serves_refuses() -> TestResult {
    let directory = tempfile::tempdir()?;
    let service = service(directory.path(), true)?;
    let mut params = request(open_identity(&service)?);
    params.revision = Some(service.served_revision()?);
    assert!(matches!(
        service.exact_symbol(&params, true)?,
        ExactSymbolResult::Found { .. }
    ));
    params.revision = Some(Revision::tree("0000000000000000.1")?);
    let refused = service
        .exact_symbol(&params, true)
        .expect_err("another tree is not served");
    assert_eq!(refused.slug(), errors::server::read_revision_unserved::SLUG);
    Ok(())
}

#[test]
fn a_miss_needs_complete_identity_coverage() -> TestResult {
    for metadata in [true, false] {
        let directory = tempfile::tempdir()?;
        let service = service(directory.path(), metadata)?;
        let params = request(SymbolFqdn::parse(
            "rift://symbol/local/~/javascript/beacon#missing",
        )?);
        let result = service.exact_symbol(&params, true)?;
        if metadata {
            assert!(matches!(result, ExactSymbolResult::Missing { .. }));
        } else {
            assert!(matches!(
                result,
                ExactSymbolResult::Unavailable {
                    reason: SymbolUnavailableReason::InsufficientCoverage,
                    ..
                }
            ));
        }
    }
    Ok(())
}

#[test]
fn an_unready_publication_answers_index_preparing() -> TestResult {
    let directory = tempfile::tempdir()?;
    let service = service(directory.path(), true)?;
    let params = request(open_identity(&service)?);
    assert!(matches!(
        service.exact_symbol(&params, false)?,
        ExactSymbolResult::Unavailable {
            reason: SymbolUnavailableReason::IndexPreparing,
            revision: None,
            ..
        }
    ));
    Ok(())
}

#[test]
fn a_symbol_past_the_public_name_bound_answers_unavailable_with_its_warning() -> TestResult {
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
    let answer = service.exact_symbol(
        &request(SymbolFqdn::parse(&(identity)).expect("canonical symbol FQDN")),
        true,
    )?;
    let ExactSymbolResult::Unavailable {
        reason, warnings, ..
    } = answer
    else {
        return Err(format!("a name past the bound is not served: {answer:?}").into());
    };
    assert_eq!(reason, SymbolUnavailableReason::InsufficientCoverage);
    assert!(
        warnings
            .iter()
            .any(|warning| matches!(warning, ReadWarning::ObjectUnavailable { .. })),
        "{warnings:?}"
    );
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

fn rust_miss(service: &ReadService) -> TestResult<ExactSymbolResult> {
    let params = request(SymbolFqdn::parse(
        "rift://symbol/local/~/rust/beacon/config#load_confg",
    )?);
    Ok(service.exact_symbol(&params, true)?)
}

// Declarations in binary targets carry no identity; they used to mark Rust coverage
// incomplete and turn every exact miss in such a package into `InsufficientCoverage`.
#[test]
fn a_rust_miss_beside_binary_targets_answers_missing_with_alternatives() -> TestResult {
    let directory = tempfile::tempdir()?;
    rust_package(directory.path(), "pub mod config;\n")?;
    let service = build(directory.path())?;
    let ExactSymbolResult::Missing {
        symbol_not_found, ..
    } = rust_miss(&service)?
    else {
        return Err("an absent library identity is a definite miss".into());
    };
    assert!(
        symbol_not_found
            .alternatives
            .iter()
            .any(|alternative| alternative.fqdn.as_str()
                == "rift://symbol/local/~/rust/beacon/config#load_config"),
        "{symbol_not_found:?}"
    );
    Ok(())
}

#[test]
fn a_rust_miss_with_a_library_file_that_failed_analysis_stays_unavailable() -> TestResult {
    let directory = tempfile::tempdir()?;
    rust_package(directory.path(), "pub mod config;\npub fn broken( {}\n")?;
    let service = build(directory.path())?;
    assert!(matches!(
        rust_miss(&service)?,
        ExactSymbolResult::Unavailable {
            reason: SymbolUnavailableReason::InsufficientCoverage,
            ..
        }
    ));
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
    let ExactSymbolResult::Missing {
        symbol_not_found, ..
    } = result
    else {
        return Err(format!("a miss in a whole package is definite: {result:?}").into());
    };
    assert_eq!(
        symbol_not_found
            .alternatives
            .iter()
            .map(|alternative| alternative.fqdn.as_str())
            .collect::<Vec<_>>(),
        vec![
            "rift://symbol/local/~/rust/beacon/config#load_config",
            "rift://symbol/local/~/rust/beacon/config",
        ]
    );
    Ok(())
}

// The broken package itself cannot establish absence.
#[test]
fn a_rust_miss_inside_the_broken_package_stays_unavailable() -> TestResult {
    let directory = tempfile::tempdir()?;
    rust_package_beside_a_broken_package(directory.path())?;
    let service = build(directory.path())?;
    let params = request(SymbolFqdn::parse(
        "rift://symbol/local/~/rust/other#missing",
    )?);
    let result = service.exact_symbol(&params, true)?;
    assert_eq!(
        result,
        ExactSymbolResult::Unavailable {
            fqdn: SymbolFqdn::parse("rift://symbol/local/~/rust/other#missing")?,
            revision: None,
            reason: SymbolUnavailableReason::InsufficientCoverage,
            warnings: Vec::new(),
        }
    );
    Ok(())
}

#[test]
fn a_non_local_rust_miss_beside_a_broken_package_stays_unavailable() -> TestResult {
    let directory = tempfile::tempdir()?;
    rust_package_beside_a_broken_package(directory.path())?;
    let service = build(directory.path())?;
    let params = request(SymbolFqdn::parse(
        "rift://symbol/cargo/beacon/~/rust/beacon/config#load_confg",
    )?);
    let result = service.exact_symbol(&params, true)?;
    assert_eq!(
        result,
        ExactSymbolResult::Unavailable {
            fqdn: SymbolFqdn::parse("rift://symbol/cargo/beacon/~/rust/beacon/config#load_confg")?,
            revision: None,
            reason: SymbolUnavailableReason::InsufficientCoverage,
            warnings: Vec::new(),
        }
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
    let result = rust_miss(&service)?;
    assert_eq!(
        result,
        ExactSymbolResult::Unavailable {
            fqdn: SymbolFqdn::parse("rift://symbol/local/~/rust/beacon/config#load_confg")?,
            revision: None,
            reason: SymbolUnavailableReason::InsufficientCoverage,
            warnings: Vec::new(),
        }
    );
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
    assert!(matches!(
        rust_miss(&service)?,
        ExactSymbolResult::Unavailable {
            reason: SymbolUnavailableReason::InsufficientCoverage,
            ..
        }
    ));
    Ok(())
}

#[test]
fn a_rust_file_no_target_reaches_leaves_a_definite_miss_with_alternatives() -> TestResult {
    let directory = tempfile::tempdir()?;
    rust_package(directory.path(), "pub mod config;\n")?;
    std::fs::write(
        directory.path().join("src/orphan.rs"),
        "pub fn unreached() {}\n",
    )?;
    let service = build(directory.path())?;
    let ExactSymbolResult::Missing {
        symbol_not_found, ..
    } = rust_miss(&service)?
    else {
        return Err("an unreached Rust file leaves a definite library miss".into());
    };
    assert!(
        symbol_not_found
            .alternatives
            .iter()
            .any(|alternative| alternative.fqdn.as_str()
                == "rift://symbol/local/~/rust/beacon/config#load_config"),
        "{symbol_not_found:?}"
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
    let params = request(SymbolFqdn::parse(
        "rift://symbol/local/~/rust/beacon/config#load_config",
    )?);
    assert!(matches!(
        service.exact_symbol(&params, true)?,
        ExactSymbolResult::Found { .. }
    ));
    assert!(matches!(
        rust_miss(&service)?,
        ExactSymbolResult::Missing { .. }
    ));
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
    let params = request(SymbolFqdn::parse("rift://symbol/local/~/rust/beacon#main")?);
    let result = service.exact_symbol(&params, true)?;
    let ExactSymbolResult::Missing {
        symbol_not_found, ..
    } = result
    else {
        return Err(format!("a miss in a closed package is definite: {result:?}").into());
    };
    assert!(
        symbol_not_found
            .alternatives
            .iter()
            .any(|alternative| alternative.fqdn.as_str()
                == "rift://symbol/local/~/rust/beacon/config#load_config"),
        "{symbol_not_found:?}"
    );
    Ok(())
}

// The open package's unreached file may hold one of its library items.
#[test]
fn a_rust_miss_inside_an_open_package_stays_unavailable() -> TestResult {
    let directory = tempfile::tempdir()?;
    rust_package_beside_an_open_package(directory.path())?;
    let service = build(directory.path())?;
    let params = request(SymbolFqdn::parse(
        "rift://symbol/local/~/rust/other#missing",
    )?);
    assert_eq!(
        service.exact_symbol(&params, true)?,
        ExactSymbolResult::Unavailable {
            fqdn: SymbolFqdn::parse("rift://symbol/local/~/rust/other#missing")?,
            revision: None,
            reason: SymbolUnavailableReason::InsufficientCoverage,
            warnings: Vec::new(),
        }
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
    let fqdn = "rift://symbol/local/~/rust/beacon#main";
    assert_eq!(
        service.exact_symbol(&request(SymbolFqdn::parse(fqdn)?), true)?,
        ExactSymbolResult::Unavailable {
            fqdn: SymbolFqdn::parse(fqdn)?,
            revision: None,
            reason: SymbolUnavailableReason::InsufficientCoverage,
            warnings: Vec::new(),
        }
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
    assert_eq!(
        service.exact_symbol(&request(SymbolFqdn::parse(fqdn)?), true)?,
        ExactSymbolResult::Unavailable {
            fqdn: SymbolFqdn::parse(fqdn)?,
            revision: None,
            reason: SymbolUnavailableReason::InsufficientCoverage,
            warnings: Vec::new(),
        }
    );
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
    let params = request(SymbolFqdn::parse("rift://symbol/local/~/rust/beacon#main")?);
    let result = service.exact_symbol(&params, true)?;
    assert!(
        matches!(result, ExactSymbolResult::Missing { .. }),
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
    let params = request(SymbolFqdn::parse(
        "rift://symbol/local/~/rust/binary#absent",
    )?);
    let result = service.exact_symbol(&params, true)?;
    assert!(
        matches!(result, ExactSymbolResult::Missing { .. }),
        "a binary-only package stays closed: {result:?}"
    );
    Ok(())
}

#[test]
fn candidates_group_typescript_overloads_and_keep_source_metadata() -> TestResult {
    use rift_protocol::symbol_read::{SymbolCandidatesParams, SymbolCandidatesResult};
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
    } = service.symbol_candidates(&request, true)?
    else {
        return Err("established overload candidate".into());
    };
    assert_eq!(pagination.total, 1);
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
    } = service.symbol_candidates(&request, true)?
    else {
        return Err("source-selected overload candidate".into());
    };
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].sources, vec![candidates[0].sources[0].clone()]);
    Ok(())
}

#[test]
fn candidates_keep_extensionless_addresses_independent_and_distinguish_absence() -> TestResult {
    use rift_protocol::symbol_read::{SymbolCandidatesParams, SymbolCandidatesResult};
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
        service.symbol_candidates(&request, true)?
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
        matches!(service.symbol_candidates(&request,true)?,SymbolCandidatesResult::Candidates {candidates,..} if candidates.is_empty())
    );
    assert!(matches!(
        service.symbol_candidates(&request, false)?,
        SymbolCandidatesResult::Unavailable {
            reason: SymbolUnavailableReason::IndexPreparing,
            ..
        }
    ));
    Ok(())
}

#[test]
fn candidates_merge_interfaces_with_functions_but_keep_aliases_independent() -> TestResult {
    use rift_protocol::symbol_read::{SymbolCandidatesParams, SymbolCandidatesResult};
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
            service.symbol_candidates(&request, true)?
        else {
            return Err("established TypeScript candidates".into());
        };
        assert_eq!(candidates.len(), expected, "{name}");
    }
    Ok(())
}

#[test]
fn candidates_merge_typescript_namespaces_and_keep_independent_values() -> TestResult {
    use rift_protocol::symbol_read::{SymbolCandidatesParams, SymbolCandidatesResult};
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
            service.symbol_candidates(&request, true)?
        else {
            return Err("TypeScript candidates".into());
        };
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
    use rift_provider::{
        DirectFactAdapter, OccurrenceSelection, PublicationCoverage, PublicationLimits,
    };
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
        .symbol_candidates(&symbol.fqdn)?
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
    let adapter = DirectFactAdapter::new(
        rift_core::ProviderId::new("syntax")?,
        rift_core::ProviderRevision::new(7)?,
        PublicationCoverage::Workspace,
        PublicationLimits::default(),
    );
    let publication = adapter
        .publish_occurrences(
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
fn admitted_occurrences_read_original_records_through_selected_index_candidates() -> TestResult {
    let directory = tempfile::tempdir()?;
    std::fs::write(directory.path().join("index.ts"), OCCURRENCE_BODY)?;
    let service = build(directory.path())?;
    let (publication, request, context, record, identity) = admitted_occurrence_fixture(&service)?;
    let answer = service
        .occurrence_read(&publication, &context, &request, true)?
        .map_err(|error| format!("{error:?}"))?;
    assert_eq!(answer.candidates.len(), 1);
    assert_eq!(answer.candidates[0].identity, identity);
    assert_eq!(answer.candidates[0].records, [record]);
    assert_eq!(answer.candidates[0].portable.len(), 1);
    assert!(matches!(
        service.occurrence_read(&publication, &context, &request, false)?,
        Err(SymbolUnavailableReason::IndexPreparing)
    ));
    std::fs::write(
        directory.path().join("index.ts"),
        OCCURRENCE_BODY.replace("open();", "null();"),
    )?;
    let changed = build(directory.path())?;
    assert!(matches!(
        changed.occurrence_read(&publication, &context, &request, true)?,
        Err(SymbolUnavailableReason::CorruptPublication)
    ));
    assert!(
        service
            .occurrence_read(&publication, &context, &request, true)?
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
        .symbol_candidates(&target.fqdn)?
        .in_local_context(context)
        .map_err(|error| format!("{error:?}"))?;
    let members = catalog
        .selected_contributions(&target)
        .map_err(|error| format!("{error:?}"))?;
    let provider = rift_core::ProviderId::new(rift_syntax::SYNTAX_PROVIDER_ID)?;
    let revision = service
        .index
        .normalized_graph()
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
        Ok(service.occurrence_read(&publication, &context, &request, true)?)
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
        &service.workspace_digests(),
        &cold_service.workspace_digests(),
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

/// Publication bounds count only the calls a selected candidate owns or receives, so calls
/// of a neighbour in the same file never refuse an empty adjacency.
#[test]
fn edge_bounds_follow_candidate_and_direction_selection() -> TestResult {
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
    let service = ReadService::build(
        directory.path(),
        WorkspaceIndexLimits::default().with_edges(2)?,
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
        HistoryConfiguration::default(),
    )?;
    let context = LocalContext::capture(
        SourceAddress::parse(
            "rift://source?namespace=local&project=app&worktree=main&path=index.ts",
        )?,
        ResolverInputs::default(),
    )
    .map_err(|error| format!("{error:?}"))?;
    let read = |name: &str, direction| -> TestResult<SymbolEdgesResult> {
        let request: SymbolCandidatesParams = serde_json::from_value(serde_json::json!({
            "fqdn": format!("rift://symbol/typescript/index#{name}")
        }))?;
        Ok(service.symbol_edges_in_context(
            &request,
            &[direction],
            EdgesInclude::default(),
            true,
            &context,
            &rift_index::ProviderClaims::default(),
        )?)
    };
    for direction in [TraversalDirection::In, TraversalDirection::Out] {
        let SymbolEdgesResult::Candidates { candidates, .. } = read("lonely", direction)? else {
            return Err(format!("lonely {direction:?} answers its candidate").into());
        };
        assert!(
            candidates
                .iter()
                .all(|candidate| candidate.edges.is_empty())
        );
    }
    assert!(matches!(
        read("busy", TraversalDirection::Out)?,
        SymbolEdgesResult::Unavailable {
            reason: SymbolUnavailableReason::ResultBound,
            ..
        }
    ));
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
            .occurrence_read(&publication, &context, &selection, true)?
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
    let second =
        rift_protocol::identity::SymbolFqdn::parse(&first.as_str().replace("#first", "#second"))?;
    let claim = |to| engine_call(&owner, to, &call.key);
    let claims = rift_index::ProviderClaims {
        rows: vec![claim(first.clone())?, claim(second)?],
        coverage: BTreeMap::from([(EdgeProvider::Engine, true)]),
    };
    let both = read(&claims)?;
    assert!(both.complete);
    let candidate = &both.candidates[0];
    let engine = |row: &&rift_protocol::occurrence::StoredOccurrence| {
        row.provider == EdgeProvider::Engine && row.key == call.key
    };
    assert_eq!(candidate.records.iter().filter(engine).count(), 2);
    let calls = candidate
        .portable
        .iter()
        .filter(|portable| portable.kind == EdgeKind::Calls)
        .collect::<Vec<_>>();
    assert_eq!(calls.len(), 2, "{calls:?}");
    let agreeing = calls
        .iter()
        .find(|portable| portable.target.candidate.owner == first)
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
        .find(|portable| portable.target.candidate.owner != first)
        .ok_or("conflicting claim")?;
    assert_eq!(disputed.records.len(), 1);
    assert!(engine(&&candidate.records[disputed.records[0]]));
    Ok(())
}

/// A language engine call claim from `from` to `to` at the range `key` of `index.ts`.
fn engine_call(
    from: &SymbolFqdn,
    to: SymbolFqdn,
    key: &str,
) -> TestResult<rift_protocol::index::StoredEdge> {
    use rift_protocol::read::{
        EdgeDerivation, EdgeKind, EdgeProvider, ExactKind, Extensions, SourceUnitId,
        SourceUnitSpan, TextRange,
    };
    let (start, end) = key.split_once('-').ok_or("range key")?;
    let unit = rift_core::SourceUnitId::for_project(&rift_core::ProjectPath::new("index.ts")?)?;
    Ok(rift_protocol::index::StoredEdge {
        from: from.clone(),
        kind: ExactKind("calls".to_owned()),
        kinds: vec![EdgeKind::Calls],
        to,
        occurrence: Some(SourceUnitSpan {
            unit: SourceUnitId(unit.to_string()),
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

fn flow_request(name: &str) -> TestResult<rift_protocol::symbol_read::SymbolCandidatesParams> {
    Ok(serde_json::from_value(serde_json::json!({
        "fqdn": format!("rift://symbol/typescript/index#{name}")
    }))?)
}

/// The member names of each flow `walk` found, step by step.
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

/// Walks every call flow between two symbols of `index.ts` in `direction`.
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
    };
    let limits = FlowWalkLimits {
        steps_max: 8,
        flows_max: 4,
        visits_max: 64,
        extensions_max: 256,
    };
    let filter = FlowFilter {
        direction,
        kinds: std::collections::BTreeSet::from([rift_protocol::read::EdgeKind::Calls]),
    };
    Ok(traversal::walk(starts, &end, evidence, limits, &filter)
        .map_err(|reason| format!("{reason:?}"))?)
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
        rows: vec![engine_call(
            &SymbolFqdn::parse("rift://symbol/local/~/typescript/@file/index.ts#extra")?,
            SymbolFqdn::parse("rift://symbol/local/~/typescript/@file/index.ts#leaf")?,
            &format!("{call}-{}", call + 8),
        )?],
        coverage: std::collections::BTreeMap::new(),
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
