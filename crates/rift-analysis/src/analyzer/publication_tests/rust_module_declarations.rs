//! Rust local bindings in files that declare out-of-line modules.

use rift_core::ProjectPath;
use rift_protocol::index::PackagePublication;
use rift_protocol::read::EdgeKind;
use rift_syntax::ShippedLanguage;

use super::fixture;
use crate::{ExactPackageInput, ExactPackageLimits, PackageAnalyzer, PackageSource};

const ROOT: &str = "rift://symbol/cargo/beacon/~/rust/beacon";

fn analyze(files: &[(&str, &str)]) -> PackagePublication {
    let package = fixture::identity();
    let owner = package.namespace().expect("package owner");
    let language = fixture::language(ShippedLanguage::Rust);
    let origin = fixture::origin(&package);
    let paths = files
        .iter()
        .map(|(path, _)| ProjectPath::new(*path).expect("source path"))
        .collect::<Vec<_>>();
    let sources = paths
        .iter()
        .zip(files)
        .map(|(path, (_, source))| PackageSource::new(path, source))
        .collect::<Vec<_>>();
    let manifest = ProjectPath::new("Cargo.toml").expect("manifest path");
    let metadata = [PackageSource::new(
        &manifest,
        "[package]\nname='beacon'\nversion='1.0.0'\n",
    )];
    let limits = ExactPackageLimits::new(8, 1 << 20);
    let input = ExactPackageInput::new(&owner, &language, &origin, &sources, limits)
        .expect("bounded package input")
        .with_framework_context(&metadata, &[])
        .expect("captured Cargo manifest");
    PackageAnalyzer::analyze(input, 1)
        .expect("admitted Rust package")
        .into_parts()
        .0
}

/// Local declarations of `function` as `(start, end, symbol)` rows.
fn locals(publication: &PackagePublication, function: &str) -> Vec<(u64, u64, String)> {
    let owner = format!("{function}/");
    let mut rows = publication
        .declarations
        .iter()
        .filter(|row| row.symbol.as_str().starts_with(&owner))
        .map(|row| (row.range.start, row.range.end, row.symbol.to_string()))
        .collect::<Vec<_>>();
    rows.sort();
    rows
}

/// Physical reads from `function` as `(start, end, target)` rows.
fn reads(publication: &PackagePublication, function: &str) -> Vec<(u64, u64, String)> {
    let mut rows = publication
        .edges
        .iter()
        .filter(|row| row.kinds == [EdgeKind::Reads] && row.from.as_str() == function)
        .map(|row| {
            let site = row.occurrence.as_ref().expect("physical read");
            (site.range.start, site.range.end, row.to.to_string())
        })
        .collect::<Vec<_>>();
    rows.sort();
    rows
}

fn at(source: &str, text: &str) -> u64 {
    u64::try_from(source.find(text).expect("source token")).expect("source offset")
}

const CHOOSE: &str = "pub fn choose(x: u8) -> u8 {\n    let y = x;\n    y\n}\n";

/// Asserts that `CHOOSE` in `source` publishes the parameter `x`, the local `y`
/// and the reads of both, owned by `function`.
fn assert_choose(publication: &PackagePublication, source: &str, function: &str) {
    let x = at(source, "x: u8");
    let y = at(source, "y = x");
    let parameter = format!("{function}/x%23parameter0");
    let local = format!("{function}/y%230");
    assert_eq!(
        locals(publication, function),
        [(x, x + 1, parameter.clone()), (y, y + 1, local.clone())],
        "{source}"
    );
    let read_x = at(source, "= x;") + 2;
    let read_y = at(source, "    y\n}") + 4;
    assert_eq!(
        reads(publication, function),
        [(read_x, read_x + 1, parameter), (read_y, read_y + 1, local)],
        "{source}"
    );
}

#[test]
fn package_rust_files_declaring_out_of_line_modules_publish_exact_locals_and_reads() {
    let root = format!("mod a;\npub mod nested;\n{CHOOSE}");
    let nested = format!("mod inner;\n{CHOOSE}");
    let result = analyze(&[
        ("src/lib.rs", &root),
        ("src/a.rs", "pub fn helper() {}\n"),
        ("src/nested/mod.rs", &nested),
        ("src/nested/inner.rs", "pub fn deep() {}\n"),
    ]);
    assert_choose(&result, &root, &format!("{ROOT}#choose"));
    assert_choose(&result, &nested, &format!("{ROOT}/nested#choose"));
}

#[test]
fn package_rust_module_declaration_forms_keep_exact_locals_and_reads() {
    for root in [
        format!("#[macro_use]\nmod a;\n{CHOOSE}"),
        format!("{CHOOSE}#[macro_use]\nmod a;\n"),
        format!("pub mod a;\n{CHOOSE}"),
        format!("#[path = \"a.rs\"]\nmod b;\n{CHOOSE}"),
        format!("#[cfg(test)]\nmod a;\n{CHOOSE}"),
        format!("mod a {{\n    pub fn helper() {{}}\n}}\n{CHOOSE}"),
        format!("#[macro_use]\nmod a {{\n    macro_rules! y {{ () => {{}} }}\n}}\n{CHOOSE}"),
    ] {
        let result = analyze(&[
            ("src/lib.rs", &root),
            (
                "src/a.rs",
                "macro_rules! y { () => {} }\npub fn helper() {}\n",
            ),
        ]);
        assert_choose(&result, &root, &format!("{ROOT}#choose"));
    }
}

#[test]
fn package_rust_module_declarations_keep_macro_expansion_restrictions() {
    // A textual macro call keeps its own function opaque.
    let root = format!(
        "#[macro_use]\nmod a;\npub fn call(v: u8) -> u8 {{\n    y!();\n    v\n}}\n{CHOOSE}"
    );
    let result = analyze(&[
        ("src/lib.rs", &root),
        ("src/a.rs", "macro_rules! y { () => {} }\n"),
    ]);
    assert_eq!(locals(&result, &format!("{ROOT}#call")), []);
    assert_eq!(reads(&result, &format!("{ROOT}#call")), []);
    assert_choose(&result, &root, &format!("{ROOT}#choose"));
    // An item macro or an attribute macro can write items into the file scope.
    for root in [
        format!("mod a;\ny! {{}}\n{CHOOSE}"),
        format!("#[expand]\nmod a;\n{CHOOSE}"),
    ] {
        let result = analyze(&[
            ("src/lib.rs", &root),
            ("src/a.rs", "macro_rules! y { () => {} }\n"),
        ]);
        assert_eq!(locals(&result, &format!("{ROOT}#choose")), [], "{root}");
        assert_eq!(reads(&result, &format!("{ROOT}#choose")), [], "{root}");
    }
}
