//! Packages the analyzer's tests analyze: bytes in memory, placed under one fixed package
//! identity.

use rift_core::{ContributionOrigin, ProjectPath, SourceKind, SourceLocation};
use rift_protocol::index::PackagePublication;
use rift_protocol::read::{Language, PackageIdentity};
use rift_syntax::{ShippedLanguage, SyntaxLimits};

use super::{PackageAnalysis, PackageAnalyzer, RiftError};
use crate::{ExactPackageInput, ExactPackageLimits, PackageSource};

/// The package every fixture is analyzed as.
pub(super) fn identity() -> PackageIdentity {
    PackageIdentity {
        manager: "cargo".to_owned(),
        registry: "crates.io".to_owned(),
        name: "beacon".to_owned(),
        version: "1.0.0".to_owned(),
    }
}

#[test]
fn parsed_file_preserves_source_path_file_key_and_declarations() {
    let path = ProjectPath::new("src/lib.rs").expect("path");
    let text = "/// Opens a file.\npub fn café() {}\n";
    let namespace = identity().namespace().expect("fixture owner");
    let file = super::parsed_file(
        PackageSource::new(&path, text),
        &namespace,
        &language(ShippedLanguage::Rust),
        SyntaxLimits::default(),
    )
    .expect("supported source");
    assert_eq!(file.path(), &path);
    assert_eq!(file.source(), text);
    assert_eq!(
        file.file_key(),
        &PackageSource::new(&path, text).release_identity(&namespace, "")
    );
    assert!(!file.executable());
    assert_eq!(file.syntax().symbols().len(), 1);
    assert_eq!(file.syntax().symbols()[0].name, "café");
    assert_eq!(file.syntax().source_identity(), Some(file.file_key()));
}

#[test]
fn unavailable_syntax_keeps_local_profile_and_extra_error_labels_distinct() {
    use rift_protocol::identity::SymbolNamespace;
    let path = ProjectPath::new("source.unknown").expect("source path");
    let language = Language::from_identity_segment("unknown").expect("language identity");
    for (owner, expected) in [
        (SymbolNamespace::Local, "local"),
        (
            SymbolNamespace::NamedLocal {
                name: "docs".to_owned(),
            },
            "local@docs",
        ),
        (
            SymbolNamespace::ProfileLocal {
                name: "docs".to_owned(),
            },
            "local:docs",
        ),
        (
            SymbolNamespace::NamedProfileLocal {
                project: "docs".to_owned(),
                name: "docs".to_owned(),
            },
            "local@docs:docs",
        ),
        (
            SymbolNamespace::Runtime {
                runtime: "rust".to_owned(),
            },
            "stdlib/rust",
        ),
    ] {
        owner.validate().expect("valid owner");
        let error = super::parsed_file(
            PackageSource::new(&path, "source"),
            &owner,
            &language,
            SyntaxLimits::default(),
        )
        .expect_err("no syntax provider serves this language");
        assert_eq!(
            error.slug(),
            rift_error::errors::analysis::package_syntax_unavailable::SLUG
        );
        let context: std::collections::BTreeMap<_, _> = error.context().collect();
        assert_eq!(context.get("package").map(String::as_str), Some(expected));
        assert_eq!(
            context.get("path").map(String::as_str),
            Some("source.unknown")
        );
    }
}

pub(super) fn language(shipped: ShippedLanguage) -> Language {
    shipped.language()
}

/// The dependency origin every fixture's declarations carry.
pub(super) fn origin(package: &PackageIdentity) -> ContributionOrigin {
    ContributionOrigin::new(
        Some(SourceLocation::Dependency {
            package: package.clone(),
        }),
        SourceKind::Authored,
    )
    .expect("origin")
}

pub(super) fn package_analysis(
    shipped: ShippedLanguage,
    files: Vec<(&str, &str)>,
) -> PackageAnalysis {
    package_result(shipped, files, None).expect("the package analyzes")
}

/// One package of `files` in `shipped`, analyzed under `syntax` bounds when set.
pub(super) fn package_result(
    shipped: ShippedLanguage,
    files: Vec<(&str, &str)>,
    syntax: Option<SyntaxLimits>,
) -> Result<PackageAnalysis, RiftError> {
    package_result_with_metadata(shipped, files, syntax, None)
}

pub(super) fn package_result_with_metadata(
    shipped: ShippedLanguage,
    files: Vec<(&str, &str)>,
    syntax: Option<SyntaxLimits>,
    metadata: Option<(&str, &str)>,
) -> Result<PackageAnalysis, RiftError> {
    package_result_with_syntax(shipped, files, syntax, metadata, |_| None)
}

pub(super) fn package_result_with_syntax(
    shipped: ShippedLanguage,
    files: Vec<(&str, &str)>,
    syntax: Option<SyntaxLimits>,
    metadata: Option<(&str, &str)>,
    supplied: impl FnMut(&crate::PackageSyntaxSource<'_>) -> Option<crate::PackageSyntax>,
) -> Result<PackageAnalysis, RiftError> {
    package_result_observed(shipped, files, syntax, metadata, false, supplied)
}

/// The same, with every path the manifest requests observed as an archive of exactly `files`
/// would report it, when `observed` is set.
pub(super) fn package_result_observed(
    shipped: ShippedLanguage,
    files: Vec<(&str, &str)>,
    syntax: Option<SyntaxLimits>,
    metadata: Option<(&str, &str)>,
    observed: bool,
    supplied: impl FnMut(&crate::PackageSyntaxSource<'_>) -> Option<crate::PackageSyntax>,
) -> Result<PackageAnalysis, RiftError> {
    let mut captures = std::collections::BTreeMap::new();
    package_result_captured(
        shipped,
        files,
        syntax,
        metadata,
        observed,
        supplied,
        |text| {
            captures
                .entry((text.as_ptr() as usize, text.len()))
                .or_insert_with(|| crate::test_capture::captured_key(text))
                .clone()
        },
    )
}

fn package_result_captured(
    shipped: ShippedLanguage,
    files: Vec<(&str, &str)>,
    syntax: Option<SyntaxLimits>,
    metadata: Option<(&str, &str)>,
    observed: bool,
    supplied: impl FnMut(&crate::PackageSyntaxSource<'_>) -> Option<crate::PackageSyntax>,
    mut capture: impl FnMut(&str) -> rift_core::FileKey,
) -> Result<PackageAnalysis, RiftError> {
    let mut package = identity();
    match shipped {
        ShippedLanguage::JavaScript
        | ShippedLanguage::TypeScript
        | ShippedLanguage::TypeScriptTsx => {
            package.manager = "npm".to_owned();
            package.registry = "registry.npmjs.org".to_owned();
        }
        ShippedLanguage::Python => {
            package.manager = "pypi".to_owned();
            package.registry = "pypi.org".to_owned();
        }
        _ => {}
    }
    let owner = package.namespace().expect("fixture owner");
    let language = language(shipped);
    let origin = origin(&package);
    let files: Vec<(ProjectPath, &str)> = files
        .into_iter()
        .map(|(path, text)| (ProjectPath::new(path).expect("path"), text))
        .collect();
    let keys = files
        .iter()
        .map(|(_, text)| capture(text))
        .collect::<Vec<_>>();
    let sources: Vec<PackageSource<'_>> = files
        .iter()
        .zip(&keys)
        .map(|((path, text), key)| PackageSource::new(path, text).with_identity(key))
        .collect();
    let python_module = python_module(shipped, &files);
    let default_metadata = fixture_metadata(shipped, &files, python_module);
    let (metadata_name, metadata_text) = metadata.unwrap_or(default_metadata);
    let metadata_path = ProjectPath::new(metadata_name).expect("fixture metadata path");
    let metadata_key = crate::test_capture::captured_key(metadata_text);
    let metadata = [PackageSource::new(&metadata_path, metadata_text).with_identity(&metadata_key)];
    let context = if (shipped == ShippedLanguage::Rust
        || python_module.is_some()
        || metadata_name == "package.json")
        && !files.iter().any(|(path, _)| path.as_str() == metadata_name)
    {
        metadata.as_slice()
    } else {
        &[]
    };
    let states = observed.then(|| archive_states(metadata[0], &sources, syntax));
    let observed_paths = states.iter().flatten();
    let files_max = u32::try_from(files.len() + context.len() + observed_paths.clone().count())
        .expect("test file count");
    let bytes_max = files
        .iter()
        .map(|(_, text)| u64::try_from(text.len()).expect("test byte count"))
        .chain(
            context
                .iter()
                .map(|_| u64::try_from(metadata_text.len()).expect("metadata byte count")),
        )
        .chain(observed_paths.map(|(path, _)| u64::try_from(path.0.len()).expect("path bytes")))
        .sum();
    let roots = python_module
        .map(|module| {
            crate::PackageImportRoot::new(
                None,
                vec![module.to_owned()],
                if module == "mod" {
                    crate::PackageImportRootOrigin::PyModules
                } else {
                    crate::PackageImportRootOrigin::Flit
                },
            )
            .expect("captured fixture import root")
        })
        .into_iter()
        .collect::<Vec<_>>();
    let input = ExactPackageInput::new(
        &owner,
        &language,
        &origin,
        &sources,
        syntax.map_or(ExactPackageLimits::new(files_max, bytes_max), |limits| {
            ExactPackageLimits::new(files_max, bytes_max).with_syntax(limits)
        }),
    )
    .expect("bounded package input")
    .with_framework_context(context, &[])
    .expect("captured fixture package metadata")
    .with_import_roots(&roots)
    .expect("captured fixture Python module placement");
    let input = match &states {
        Some(states) => input.with_build_paths(states)?,
        None => input,
    };
    PackageAnalyzer::analyze_with_syntax(input, 1, supplied)
}

/// The module a Python fixture places its files under.
fn python_module(shipped: ShippedLanguage, files: &[(ProjectPath, &str)]) -> Option<&'static str> {
    if shipped != ShippedLanguage::Python {
        return None;
    }
    if files
        .iter()
        .any(|(path, _)| matches!(path.as_str(), "mod.py" | "mod.pyi"))
    {
        Some("mod")
    } else if files
        .iter()
        .any(|(path, _)| path.as_str().starts_with("pkg/"))
    {
        Some("pkg")
    } else {
        None
    }
}

/// Every path a manifest requests, as an archive of exactly `sources` reports it.
fn archive_states(
    metadata: PackageSource<'_>,
    sources: &[PackageSource<'_>],
    syntax: Option<SyntaxLimits>,
) -> std::collections::BTreeMap<rift_protocol::read::ProjectPath, Option<crate::ArchiveMemberKind>>
{
    crate::build_paths(metadata, sources, syntax.unwrap_or_default())
        .into_iter()
        .flatten()
        .map(|path| {
            let present = sources
                .iter()
                .any(|source| source.path().as_str() == path.0);
            (path, present.then_some(crate::ArchiveMemberKind::File))
        })
        .collect()
}

fn fixture_metadata(
    shipped: ShippedLanguage,
    files: &[(ProjectPath, &str)],
    python_module: Option<&str>,
) -> (&'static str, &'static str) {
    match python_module {
        Some("mod") => (
            "setup.py",
            "from setuptools import setup\nsetup(py_modules=[\"mod\"])\n",
        ),
        Some("pkg") => (
            "pyproject.toml",
            "[build-system]\nbuild-backend = \"flit_core.buildapi\"\n[tool.flit.module]\nname = \"pkg\"\n",
        ),
        _ if matches!(
            shipped,
            ShippedLanguage::JavaScript | ShippedLanguage::TypeScript
        ) && files.iter().any(|(path, _)| path.as_str() == "index.d.ts")
            && files.iter().any(|(path, _)| path.as_str() == "index.js") =>
        {
            (
                "package.json",
                "{\"name\":\"beacon\",\"version\":\"1.0.0\",\"types\":\"index.d.ts\",\"main\":\"index.js\"}",
            )
        }
        _ => (
            "Cargo.toml",
            "[package]\nname = \"beacon\"\nversion = \"1.0.0\"\n",
        ),
    }
}

/// One package of `files` in `shipped`, analyzed.
pub(super) fn analyzed(shipped: ShippedLanguage, files: Vec<(&str, &str)>) -> PackagePublication {
    package_analysis(shipped, files).publication().clone()
}

/// Analyzes immutable source snapshots with their retained stat captures.
pub(super) fn captured_analyzed(
    shipped: ShippedLanguage,
    files: Vec<(&str, &'static str)>,
) -> PackagePublication {
    captured_analysis(shipped, files, None)
        .expect("captured package")
        .publication()
        .clone()
}

pub(super) fn captured_analysis(
    shipped: ShippedLanguage,
    files: Vec<(&str, &'static str)>,
    metadata: Option<(&str, &str)>,
) -> Result<PackageAnalysis, RiftError> {
    let captures: std::collections::BTreeMap<_, _> = files
        .iter()
        .map(|(_, text)| {
            (
                (text.as_ptr() as usize, text.len()),
                crate::test_capture::static_key(text),
            )
        })
        .collect();
    package_result_captured(
        shipped,
        files,
        None,
        metadata,
        false,
        |_| None,
        |text| captures[&(text.as_ptr() as usize, text.len())].clone(),
    )
}
