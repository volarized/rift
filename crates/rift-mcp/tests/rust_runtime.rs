//! A slice of the Rust standard library, analyzed from rust-src as the global index would
//! publish it. Real environments read the standard library from the global index; only the
//! docs capture computes this slice, to fill its fake global index.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Command,
};

use rift_analysis::{ExactPackageInput, ExactPackageLimits, PackageAnalyzer, PackageSource};
use rift_core::{ContributionOrigin, ProjectPath, SourceKind, SourceLocation};
use rift_protocol::{
    identity::{SymbolAddress, SymbolNamespace},
    index::{PackagePublication, PackageSymbol},
    read::RuntimeIdentity,
    revision::Revision,
};

/// The Rust release whose rust-src lines the docs answers name.
pub(crate) const VERSION: &str = "1.98.1";

/// The files of the slice, relative to rust-src's `library/` folder.
const FILES: [&str; 5] = [
    "std/src/lib.rs",
    "std/src/fs.rs",
    "std/src/path.rs",
    "core/src/lib.rs",
    "core/src/result.rs",
];

/// The crate manifests that name `std` and `core`, read as context only.
const MANIFESTS: [&str; 2] = ["std/Cargo.toml", "core/Cargo.toml"];

/// The grammar kind of an `impl` block, which declares a facet of a type, not the type.
const IMPL_ITEM: &str = "impl_item";

/// The runtime namespace every address of the slice belongs to.
pub(crate) fn namespace() -> SymbolNamespace {
    SymbolNamespace::Runtime {
        runtime: "rust".into(),
    }
}

/// Analyzes the slice under `library`, rust-src's `library/` folder, as the standard library
/// of the Rust `release`.
pub(crate) fn publication(library: &Path, release: &str) -> PackagePublication {
    let namespace = namespace();
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Stdlib {
            runtime: Some(RuntimeIdentity {
                runtime: "rust".into(),
                version: release.into(),
            }),
        }),
        SourceKind::Authored,
    )
    .expect("Rust standard library origin");
    let language = rift_syntax::ShippedLanguage::Rust.language();
    let read = |names: &[&str]| {
        names
            .iter()
            .map(|name| {
                let text = std::fs::read_to_string(library.join(name))
                    .unwrap_or_else(|error| panic!("rust-src file {name}: {error}"));
                (ProjectPath::new(*name).expect("rust-src path"), text)
            })
            .collect::<Vec<_>>()
    };
    let (files, manifests) = (read(&FILES), read(&MANIFESTS));
    let (files, manifests) = (sources(&files), sources(&manifests));
    let input = ExactPackageInput::new(
        &namespace,
        &language,
        &origin,
        &files,
        ExactPackageLimits::new(64, 64 << 20),
    )
    .expect("Rust standard library input")
    .with_framework_context(&manifests, &[])
    .expect("Rust standard library manifests");
    PackageAnalyzer::analyze(input, 1)
        .expect("Rust standard library analysis")
        .publication()
        .clone()
}

fn sources(read: &[(ProjectPath, String)]) -> Vec<PackageSource<'_>> {
    read.iter()
        .map(|(path, text)| PackageSource::new(path, text))
        .collect()
}

/// Each address's primary declaration: the first that is not an `impl` block, so the struct,
/// enum, function or module item. An address declared only by `impl` blocks keeps its first.
pub(crate) fn primary_declarations(
    publication: &PackagePublication,
) -> BTreeMap<&SymbolAddress, &PackageSymbol> {
    let mut primary = BTreeMap::<&SymbolAddress, &PackageSymbol>::new();
    for declaration in &publication.declarations {
        let item = declaration.syntax_element_kind.as_deref() != Some(IMPL_ITEM);
        primary
            .entry(&declaration.symbol)
            .and_modify(|chosen| {
                if item && chosen.syntax_element_kind.as_deref() == Some(IMPL_ITEM) {
                    *chosen = declaration;
                }
            })
            .or_insert(declaration);
    }
    primary
}

/// rust-src's `library/` folder and the exact release pinned by the docs project.
pub(crate) fn toolchain() -> (PathBuf, String) {
    let project = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/docs-example");
    let install =
        format!("rustup toolchain install {VERSION} --profile minimal --component rust-src");
    let rustc = |arguments: &[&str]| {
        let output = Command::new("rustc")
            .args(arguments)
            .current_dir(&project)
            // Cargo sets this for its own toolchain; the docs project owns this pin.
            .env_remove("RUSTUP_TOOLCHAIN")
            .env("RUSTUP_AUTO_INSTALL", "0")
            .output()
            .unwrap_or_else(|error| panic!("rustc {arguments:?}: {error}; run {install}"));
        assert!(
            output.status.success(),
            "rustc {arguments:?} failed in {}: {}; run {install}",
            project.display(),
            String::from_utf8_lossy(&output.stderr).trim(),
        );
        String::from_utf8(output.stdout)
            .expect("rustc prints UTF-8")
            .trim()
            .to_owned()
    };
    let version = rustc(&["--version"]);
    let release = version
        .split_whitespace()
        .nth(1)
        .unwrap_or_else(|| panic!("rustc --version printed {version:?}"))
        .to_owned();
    assert_eq!(
        release, VERSION,
        "rustc --version printed {version:?}; the docs project requires {VERSION}; run {install}"
    );
    let library =
        PathBuf::from(rustc(&["--print", "sysroot"])).join("lib/rustlib/src/rust/library");
    for file in FILES.into_iter().chain(MANIFESTS) {
        assert!(
            library.join(file).is_file(),
            "rust-src file {file} is missing from {}; run {install}",
            library.display()
        );
    }
    (library, release)
}

#[test]
fn slice_publishes_std_and_core_at_the_release() {
    let (library, release) = toolchain();
    let publication = publication(&library, &release);
    assert_eq!(publication.units.len(), FILES.len());
    for file in FILES {
        let unit = publication
            .units
            .iter()
            .find(|unit| unit.path.0 == file)
            .unwrap_or_else(|| panic!("{file} has no source unit"));
        assert!(unit.source_complete, "{file} source is complete");
    }
    assert_eq!(
        publication.revision,
        Revision::release(&namespace(), VERSION).expect("Rust release revision")
    );
    let primary = primary_declarations(&publication);
    let declared = |address: &str| {
        let address = SymbolAddress::parse(address).expect("standard library address");
        let declaration = primary
            .get(&address)
            .unwrap_or_else(|| panic!("{address} has no declaration"));
        (
            declaration.unit.to_string(),
            declaration.line,
            declaration.syntax_element_kind.clone().unwrap_or_default(),
        )
    };
    let unit = |path: &str| format!("rift://source?namespace=stdlib&runtime=rust&path={path}");
    for (address, path, line, kind) in [
        (
            "rift://symbol/rust/std/fs",
            "std/src/lib.rs",
            628,
            "mod_item",
        ),
        (
            "rift://symbol/rust/std/fs#read_to_string",
            "std/src/fs.rs",
            382,
            "function_item",
        ),
        (
            "rift://symbol/rust/std/fs#read_to_string/inner",
            "std/src/fs.rs",
            383,
            "function_item",
        ),
        (
            "rift://symbol/rust/std/path#Path",
            "std/src/path.rs",
            2356,
            "struct_item",
        ),
        (
            "rift://symbol/rust/core/result#Result",
            "core/src/result.rs",
            557,
            "enum_item",
        ),
    ] {
        assert_eq!(
            declared(address),
            (unit(path), line, kind.to_owned()),
            "{address}"
        );
    }
    let read_to_string = SymbolAddress::parse("rift://symbol/rust/std/fs#read_to_string")
        .expect("standard library address");
    let range = &primary[&read_to_string].range;
    assert_eq!((range.start, range.end), (14024, 14496));
}

#[test]
fn slice_publication_bytes_are_identical_across_runs() {
    let (library, release) = toolchain();
    let analyze = || {
        serde_json::to_vec(&publication(&library, &release))
            .expect("Rust standard library publication bytes")
    };
    let first = analyze();
    let second = analyze();
    assert!(
        first == second,
        "Rust standard library publication bytes differ"
    );
}
