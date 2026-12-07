//! Rust local bindings in files with compiler attributes and standard derives.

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
fn package_rust_standard_derives_keep_exact_locals_and_reads() {
    for derives in [
        "Debug",
        "Clone",
        "Copy",
        "PartialEq",
        "Eq",
        "PartialOrd",
        "Ord",
        "Hash",
        "Default",
        "Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default,",
    ] {
        let source = format!("#[derive({derives})] struct S;\n{CHOOSE}");
        let result = analyze(&[("src/lib.rs", &source)]);
        assert_choose(&result, &source, &format!("{ROOT}#choose"));
    }
}

#[test]
fn package_rust_function_attributes_keep_exact_locals_and_reads() {
    for attribute in [
        "test",
        "bench",
        "naked",
        "inline",
        "inline(always)",
        "must_use",
        "cold",
        "track_caller",
        "ignore",
        "ignore = \"reason\"",
        "should_panic",
        "should_panic(expected = \"message\")",
    ] {
        let source = format!("#[{attribute}]\n{CHOOSE}");
        let result = analyze(&[("src/lib.rs", &source)]);
        assert_choose(&result, &source, &format!("{ROOT}#choose"));
    }
}

#[test]
fn package_rust_type_attributes_keep_exact_locals_and_reads() {
    for attribute in [
        "repr(C)",
        "repr(transparent)",
        "non_exhaustive",
        "automatically_derived",
    ] {
        let source = format!("#[{attribute}] struct S;\n{CHOOSE}");
        let result = analyze(&[("src/lib.rs", &source)]);
        assert_choose(&result, &source, &format!("{ROOT}#choose"));
    }
}

#[test]
fn package_rust_lint_and_documentation_attributes_keep_exact_locals_and_reads() {
    for attribute in [
        "allow(dead_code)",
        "warn(dead_code)",
        "deny(dead_code)",
        "forbid(dead_code)",
        "expect(dead_code)",
        "doc = \"documentation\"",
        "deprecated(note = \"reason\")",
    ] {
        let source = format!("#[{attribute}]\n{CHOOSE}");
        let result = analyze(&[("src/lib.rs", &source)]);
        assert_choose(&result, &source, &format!("{ROOT}#choose"));
    }
}

#[test]
fn package_rust_linking_attributes_keep_exact_locals_and_reads() {
    for item in [
        "#[no_mangle] pub static S: u8 = 0;",
        "#[export_name = \"s\"] pub static S: u8 = 0;",
        "#[link_section = \".data\"] pub static S: u8 = 0;",
        "#[used] static S: u8 = 0;",
        "#[unsafe(no_mangle)] pub static S: u8 = 0;",
        "#[unsafe(export_name = \"s\")] pub static S: u8 = 0;",
        "#[unsafe(link_section = \".data\")] pub static S: u8 = 0;",
    ] {
        let source = format!("{item}\n{CHOOSE}");
        let result = analyze(&[("src/lib.rs", &source)]);
        assert_choose(&result, &source, &format!("{ROOT}#choose"));
    }
}

#[test]
fn package_rust_conditional_builtin_attributes_keep_exact_locals_and_reads() {
    for attribute in [
        "cfg(test)",
        "cfg_attr(docsrs, doc(cfg(feature = \"x\")))",
        "cfg_attr(test, derive(Debug))",
        "cfg_attr(test, inline, must_use)",
        "cfg_attr(test, derive(/* standard */ Debug, Clone,), /* trailing */)",
        "cfg_attr(test, cfg_attr(unix, derive(Debug, Clone)), allow(dead_code))",
        "cfg_attr(test, cfg(any()), derive(Debug))",
    ] {
        let source = format!("#[{attribute}] struct S;\n{CHOOSE}");
        let result = analyze(&[("src/lib.rs", &source)]);
        assert_choose(&result, &source, &format!("{ROOT}#choose"));
    }
    for attribute in [
        "cfg_attr(unix, path = \"a.rs\")",
        "cfg_attr(test, macro_use)",
    ] {
        let source = format!("#[{attribute}] mod a;\n{CHOOSE}");
        let result = analyze(&[("src/lib.rs", &source), ("src/a.rs", "")]);
        assert_choose(&result, &source, &format!("{ROOT}#choose"));
    }
}

#[test]
fn package_rust_inline_module_builtin_attributes_keep_exact_locals_and_reads() {
    let source = format!("mod nested {{ #[derive(Debug)] struct S; #[inline] {CHOOSE} }}");
    let result = analyze(&[("src/lib.rs", &source)]);
    assert_choose(&result, &source, &format!("{ROOT}/nested#choose"));
}

#[test]
fn package_rust_mixed_builtin_attributes_and_test_module_keep_exact_locals_and_reads() {
    let source = format!(
        "#[derive(Debug, Clone, Default)]\n#[repr(C)] struct S;\n#[inline]\n#[must_use]\n{CHOOSE}#[cfg(test)] mod tests {{ #[test] fn t() {{}} }}"
    );
    let result = analyze(&[("src/lib.rs", &source)]);
    assert_choose(&result, &source, &format!("{ROOT}#choose"));
    // Normal Cargo publication excludes the cfg(test) module.
    assert_eq!(locals(&result, &format!("{ROOT}/tests#t")), []);
    assert_eq!(reads(&result, &format!("{ROOT}/tests#t")), []);
}

#[test]
fn package_rust_custom_attributes_and_derives_keep_expansion_restrictions() {
    for attribute in [
        "derive(Serialize)",
        "derive(Debug, Serialize)",
        "derive(custom::Debug)",
        "derive(Debug::Custom)",
        "cfg_attr(test, derive(custom::Debug))",
        "expand",
        "cfg_attr(test, expand)",
        "cfg_attr(test, derive(Debug, Serialize))",
        "cfg_attr(test, cfg_attr(unix, expand))",
        "cfg_attr(test, doc = \"safe\", expand)",
    ] {
        let source = format!("#[{attribute}] struct S;\n{CHOOSE}");
        let result = analyze(&[("src/lib.rs", &source)]);
        assert_eq!(locals(&result, &format!("{ROOT}#choose")), [], "{source}");
        assert_eq!(reads(&result, &format!("{ROOT}#choose")), [], "{source}");
    }
}
