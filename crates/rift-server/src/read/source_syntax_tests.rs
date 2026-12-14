use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use crate::read::syntax_test::{SyntaxPage, read};
use rift_core::{LanguageFileSelections, SourceVisibility, TextFileInclusion};
use rift_error::errors;
use rift_index::WorkspaceIndexLimits;
use rift_protocol::configuration::HistoryConfiguration;
use rift_protocol::dependencies::{DependenciesConfiguration, DependencyResolution};
use rift_protocol::read::SymbolFqdn;

use crate::read::{ReadService, RiftError, symbol_fqdn};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// A Rust module holding a function and a constant nested in it, beside a free function.
const RUST_SOURCE: &str = "pub mod lamp {\n    pub fn light() -> u8 {\n        1 + 2\n    }\n\n    pub const GLOW: u8 = 3;\n}\n\npub fn dim(level: u8) -> u8 {\n    level / 2\n}\n";

fn service(root: &Path) -> Result<ReadService, RiftError> {
    service_with_limits(root, WorkspaceIndexLimits::default())
}

fn service_with_limits(
    root: &Path,
    limits: WorkspaceIndexLimits,
) -> Result<ReadService, RiftError> {
    ReadService::build_with_languages(
        root,
        limits,
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
        &LanguageFileSelections::default(),
        HistoryConfiguration::default(),
        DependenciesConfiguration {
            resolution: DependencyResolution::Static,
            ..DependenciesConfiguration::default()
        },
    )
}

fn rust_service() -> TestResult<(tempfile::TempDir, ReadService)> {
    let directory = tempfile::tempdir()?;
    fs::write(
        directory.path().join("Cargo.toml"),
        "[package]\nname = \"lamp\"\nversion = \"1.0.0\"\n",
    )?;
    fs::create_dir(directory.path().join("src"))?;
    fs::write(directory.path().join("src/lib.rs"), RUST_SOURCE)?;
    let service = service(directory.path())?;
    Ok((directory, service))
}

/// The canonical identity of the first declaration named `name`.
fn identity(service: &ReadService, name: &str) -> TestResult<SymbolFqdn> {
    let matched = *service
        .index()
        .symbols(name, service.index().limits().results_max().min(10))?
        .iter()
        .find(|matched| matched.symbol.name == name)
        .ok_or("fixture declares the name")?;
    Ok(symbol_fqdn(service.index(), matched)?.ok_or("established identity")?)
}

fn symbol_kinds(service: &ReadService, id: &SymbolFqdn) -> Result<SyntaxPage, RiftError> {
    read(service, id, 1, 10, None)
}

#[test]
fn each_contribution_carries_declaration_source_and_syntax_structure() -> TestResult {
    let (_directory, service) = rust_service()?;
    let id = identity(&service, "dim")?;
    let answer = symbol_kinds(&service, &id)?;
    assert_eq!(answer.fqdn, id);
    assert_eq!(answer.declarations.len(), 1);
    let declaration = &answer.declarations[0];
    assert_eq!(declaration.kind.0, "function_item");
    let range = &declaration.span.range;
    assert_eq!(
        declaration.source.text,
        RUST_SOURCE[usize::try_from(range.start)?..usize::try_from(range.end)?]
    );
    assert_eq!(declaration.source.span, declaration.span);
    assert!(
        declaration
            .source
            .span
            .unit
            .as_str()
            .ends_with("src/lib.rs")
    );
    assert!(
        declaration
            .syntax
            .iter()
            .any(|element| element.kind.0 == "binary_expression" && element.source == "level / 2")
    );
    for (index, element) in declaration.syntax.iter().enumerate() {
        assert_eq!(element.contribution.as_ref(), Some(&declaration.span));
        assert_eq!(element.index, index as u64);
        assert_eq!(
            element.source,
            RUST_SOURCE[usize::try_from(element.range.start)?..usize::try_from(element.range.end)?]
        );
        assert!(element.parent.is_none_or(|parent| parent < element.index));
    }
    Ok(())
}

#[test]
fn nested_declarations_keep_their_own_syntax_structure() -> TestResult {
    let (_directory, service) = rust_service()?;
    let module = symbol_kinds(&service, &identity(&service, "lamp")?)?;
    let function = symbol_kinds(&service, &identity(&service, "light")?)?;
    assert!(module.declarations[0].source.text.contains("pub fn light"));
    assert!(
        !module.declarations[0]
            .syntax
            .iter()
            .any(|element| element.kind.0 == "function_item")
    );
    assert_eq!(function.declarations[0].kind.0, "function_item");
    assert!(
        function.declarations[0]
            .syntax
            .iter()
            .any(|element| element.kind.0 == "binary_expression" && element.source == "1 + 2")
    );
    Ok(())
}

#[test]
fn declaration_pages_keep_every_syntax_tree() -> TestResult {
    let directory = tempfile::tempdir()?;
    fs::write(
        directory.path().join("Cargo.toml"),
        "[package]\nname = \"lamp\"\nversion = \"1.0.0\"\n",
    )?;
    fs::create_dir(directory.path().join("src"))?;
    let mut source = String::new();
    for value in 0..6 {
        writeln!(source, "pub fn tick() -> u8 {{ {value} }}")?;
    }
    fs::write(directory.path().join("src/lib.rs"), &source)?;
    let limits = WorkspaceIndexLimits::default().with_read_bounds(32, 4)?;
    let service = service_with_limits(directory.path(), limits)?;
    let id = identity(&service, "tick")?;
    let first = read(&service, &id, 1, 4, None)?;
    assert_eq!(first.declarations.len(), 4);
    let second = read(&service, &id, 2, 4, Some(first.revision.clone()))?;
    assert_eq!(second.declarations.len(), 2);
    assert_eq!(
        second.pagination,
        rift_protocol::read::Pagination::new(2, 4, 6)
    );
    assert_eq!(first.revision, second.revision);
    let mut listed = first
        .declarations
        .iter()
        .chain(&second.declarations)
        .collect::<Vec<_>>();
    listed.sort_by(|left, right| left.span.cmp(&right.span));
    assert!(listed.windows(2).all(|pair| pair[0].span < pair[1].span));
    for (value, declaration) in listed.into_iter().enumerate() {
        assert_eq!(declaration.syntax[0].index, 0);
        let range = usize::try_from(declaration.span.range.start)?
            ..usize::try_from(declaration.span.range.end)?;
        assert_eq!(&source[range], format!("pub fn tick() -> u8 {{ {value} }}"));
        assert!(
            declaration
                .syntax
                .iter()
                .all(|element| element.contribution.as_ref() == Some(&declaration.span))
        );
    }
    Ok(())
}

/// Complete syntax is refused before projection when repeated nested source crosses the byte bound.
#[test]
fn declaration_source_past_the_accepted_byte_bound_refuses() -> TestResult {
    let (directory, _) = rust_service()?;
    let source = format!(
        "pub fn lantern() {{ {} let value = \"{}\"; {} }}",
        "{".repeat(24),
        "x".repeat(65_536),
        "}".repeat(24),
    );
    fs::write(directory.path().join("src/lib.rs"), source)?;
    let service = service(directory.path())?;
    let id = identity(&service, "lantern")?;
    let error = read(&service, &id, 1, 10, None)
        .expect_err("nested syntax source exceeds the accepted byte bound");
    assert_eq!(error.slug(), errors::server::read_unavailable::SLUG);
    assert!(error.to_string().contains("source byte bound"));
    Ok(())
}

#[test]
fn selected_source_syntax_refuses_invalid_context_and_unavailable_ranges() -> TestResult {
    let (_directory, service) = rust_service()?;
    for value in [
        "rift://source?namespace=local&key=generated",
        "rift://source?namespace=local&path=src/lib.rs",
        "rift://source?namespace=local&project=other&path=src/lib.rs#0-1",
        "rift://source?namespace=local&path=missing.rs#0-1",
        "rift://source?namespace=local&path=src/lib.rs#0-1",
    ] {
        let source = rift_protocol::identity::SourceAddress::parse(value)?;
        assert!(
            service
                .selected_source_syntax(std::slice::from_ref(&source), &mut 1024)
                .is_err(),
            "{value}"
        );
    }
    Ok(())
}
