//! Rust local bindings in files with compiler attributes, standard derives and macro calls.

use rift_core::ProjectPath;
use rift_protocol::index::PackagePublication;
use rift_protocol::read::EdgeKind;
use rift_syntax::ShippedLanguage;

use super::fixture;
use crate::{
    ExactPackageInput, ExactPackageLimits, PackageAnalysis, PackageAnalyzer, PackageSource,
};

const ROOT: &str = "rift://symbol/rust/beacon";

fn analyze(files: &[(&str, &str)]) -> PackagePublication {
    analyze_files(files).into_parts().0
}

fn analyze_files(files: &[(&str, &str)]) -> PackageAnalysis {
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
    PackageAnalyzer::analyze(input, 1).expect("admitted Rust package")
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

#[test]
fn package_rust_test_module_glob_keeps_parent_locals_and_reads() {
    let source = format!("{CHOOSE}#[cfg(test)] mod tests {{ use super::*; #[test] fn t() {{}} }}");
    let result = analyze(&[("src/lib.rs", &source)]);
    assert_choose(&result, &source, &format!("{ROOT}#choose"));
    assert_eq!(locals(&result, &format!("{ROOT}/tests#t")), []);
    assert_eq!(reads(&result, &format!("{ROOT}/tests#t")), []);
}

#[test]
fn package_rust_nested_glob_restricts_only_its_own_module() {
    let source = format!(
        "{CHOOSE}mod values {{ pub const constant: () = (); }} mod outer {{ fn parent(p: u8) {{ let q = p; q; }} mod inner {{ use crate::values::*; fn guarded() {{ let constant = (); constant; }} mod child {{ fn clear(c: u8) {{ let d = c; d; }} }} }} mod sibling {{ fn clear(s: u8) {{ let t = s; t; }} }} }}"
    );
    let result = analyze(&[("src/lib.rs", &source)]);
    assert_choose(&result, &source, &format!("{ROOT}#choose"));
    for (module, function, parameter, local) in [
        ("outer", "parent", "p", "q"),
        ("outer/inner/child", "clear", "c", "d"),
        ("outer/sibling", "clear", "s", "t"),
    ] {
        let owner = format!("{ROOT}/{module}#{function}");
        let p = at(&source, &format!("{parameter}: u8"));
        let l = at(&source, &format!("{local} = {parameter}"));
        let rp = at(&source, &format!("= {parameter};")) + 2;
        let rl = at(&source, &format!("; {local};")) + 2;
        let parameter = format!("{owner}/{parameter}%23parameter0");
        let local = format!("{owner}/{local}%230");
        assert_eq!(
            locals(&result, &owner),
            [(p, p + 1, parameter.clone()), (l, l + 1, local.clone())]
        );
        assert_eq!(
            reads(&result, &owner),
            [(rp, rp + 1, parameter), (rl, rl + 1, local)]
        );
    }
    let owner = format!("{ROOT}/outer/inner#guarded");
    assert_eq!(locals(&result, &owner), []);
    // Glob-imported constants stay conservative: no local declaration or local read.
    assert_eq!(reads(&result, &owner), []);
}

#[test]
fn package_rust_root_glob_keeps_root_restriction() {
    let source = format!(
        "mod values {{ pub const constant: () = (); }} use crate::values::*; fn guarded() {{ let constant = (); constant; }} mod child {{ {CHOOSE} }}"
    );
    let result = analyze(&[("src/lib.rs", &source)]);
    let owner = format!("{ROOT}#guarded");
    assert_eq!(locals(&result, &owner), []);
    // Glob-imported constants stay conservative: no local declaration or local read.
    assert_eq!(reads(&result, &owner), []);
    assert_choose(&result, &source, &format!("{ROOT}/child#choose"));
}

#[test]
fn package_rust_tool_attributes_keep_exact_locals_and_reads() {
    for attribute in [
        "rustfmt::skip",
        "clippy::allow(dead_code)",
        "clippy::msrv = \"1.80.0\"",
        "rustdoc::missing_doc_code_examples",
        "diagnostic::on_unimplemented(message = \"missing\")",
        "miri::ignore",
        "rust_analyzer::skip",
        "rustfmt::nested::skip",
    ] {
        for source in [
            format!("#[{attribute}] fn table() {{}}\n{CHOOSE}"),
            format!("#[{attribute}]\n{CHOOSE}"),
            format!("#![{attribute}]\n{CHOOSE}"),
        ] {
            let result = analyze(&[("src/lib.rs", &source)]);
            assert_choose(&result, &source, &format!("{ROOT}#choose"));
        }
    }
}

#[test]
fn package_rust_conditional_tool_attributes_keep_exact_locals_and_reads() {
    for attribute in [
        "cfg_attr(test, rustfmt::skip)",
        "cfg_attr(test, clippy::msrv = \"1.80.0\", inline)",
        "cfg_attr(test, cfg_attr(unix, diagnostic::on_unimplemented(message = \"missing\")))",
    ] {
        let source = format!("#[{attribute}] fn table() {{}}\n{CHOOSE}");
        let result = analyze(&[("src/lib.rs", &source)]);
        assert_choose(&result, &source, &format!("{ROOT}#choose"));
    }
}

#[test]
fn package_rust_other_qualified_attributes_keep_expansion_restrictions() {
    for attribute in [
        "tokio::main",
        "serde::x",
        "custom::rustfmt::skip",
        "rustfmt_custom::skip",
        "cfg_attr(test, tokio::main)",
        "cfg_attr(test, rustfmt::skip, serde::x)",
        "cfg_attr(test, cfg_attr(unix, serde::x), clippy::allow(dead_code))",
    ] {
        let source = format!("#[{attribute}] fn table() {{}}\n{CHOOSE}");
        let result = analyze(&[("src/lib.rs", &source)]);
        assert_eq!(locals(&result, &format!("{ROOT}#choose")), [], "{source}");
        assert_eq!(reads(&result, &format!("{ROOT}#choose")), [], "{source}");
    }
}

#[test]
fn package_rust_pattern_macro_calls_keep_other_functions_exact() {
    let definition = "macro_rules! three {\n    () => {\n        3\n    };\n}\n";
    for function in [
        "pub fn m(v: u8) -> u8 {\n    match v {\n        three!() => 0,\n        other => other,\n    }\n}\n",
        "pub fn m(v: u8) -> u8 {\n    let three!() = v;\n    v\n}\n",
        "pub fn m(v: u8) -> u8 {\n    if let three!() = v { 0 } else { v }\n}\n",
    ] {
        let source = format!("{definition}{function}{CHOOSE}");
        let result = analyze(&[("src/lib.rs", &source)]);
        assert_choose(&result, &source, &format!("{ROOT}#choose"));
        assert_eq!(locals(&result, &format!("{ROOT}#m")), [], "{source}");
        assert_eq!(reads(&result, &format!("{ROOT}#m")), [], "{source}");
    }
}

#[test]
fn package_rust_parameter_pattern_macro_calls_keep_other_functions_exact() {
    let definition = "macro_rules! three { () => { 3 }; }\n";
    for function in [
        "pub fn m(three!(): u8) -> u8 { let a = 0; a }\n",
        "pub fn m(v: u8) -> u8 { (|three!(): u8| 0)(v) }\n",
    ] {
        let source = format!("{definition}{function}{CHOOSE}");
        let result = analyze(&[("src/lib.rs", &source)]);
        assert_choose(&result, &source, &format!("{ROOT}#choose"));
        assert_eq!(locals(&result, &format!("{ROOT}#m")), [], "{source}");
        assert_eq!(reads(&result, &format!("{ROOT}#m")), [], "{source}");
    }
}

#[test]
fn package_rust_pattern_macro_calls_in_methods_and_nested_functions_keep_other_functions_exact() {
    let definition = "macro_rules! three {\n    () => {\n        3\n    };\n}\n";
    for item in [
        "pub struct S;\nimpl S {\n    pub fn m(&self, v: u8) -> u8 {\n        match v {\n            three!() => 0,\n            other => other,\n        }\n    }\n}\n",
        "pub fn outer(v: u8) -> u8 {\n    fn m(v: u8) -> u8 {\n        let three!() = v;\n        v\n    }\n    m(v)\n}\n",
    ] {
        let source = format!("{definition}{item}{CHOOSE}");
        let result = analyze(&[("src/lib.rs", &source)]);
        assert_choose(&result, &source, &format!("{ROOT}#choose"));
    }
}

#[test]
fn package_rust_top_level_and_path_qualified_pattern_macro_calls_keep_file_restrictions() {
    let definition = "macro_rules! three {\n    () => {\n        3\n    };\n}\n";
    for item in [
        "pub const C: u8 = match 3 {\n    three!() => 0,\n    _ => 1,\n};\n",
        "pub const F: fn(u8) -> u8 = |three!(): u8| 0;\n",
    ] {
        let source = format!("{definition}{item}{CHOOSE}");
        let result = analyze(&[("src/lib.rs", &source)]);
        assert_eq!(locals(&result, &format!("{ROOT}#choose")), [], "{source}");
        assert_eq!(reads(&result, &format!("{ROOT}#choose")), [], "{source}");
    }

    // The full path now identifies this invocation inside m. It can affect the
    // patterns there, but it cannot introduce bindings into choose.
    let item = "pub fn m(v: u8) -> u8 {\n    match v {\n        other::three!() => 0,\n        x => x,\n    }\n}\n";
    let source = format!("{definition}{item}{CHOOSE}");
    let result = analyze(&[("src/lib.rs", &source)]);
    assert_choose(&result, &source, &format!("{ROOT}#choose"));
    assert_eq!(locals(&result, &format!("{ROOT}#m")), [], "{source}");
    assert_eq!(reads(&result, &format!("{ROOT}#m")), [], "{source}");
    assert!(!result.edges.iter().any(|edge| {
        edge.kinds == [EdgeKind::Calls] && edge.to.as_str() == format!("{ROOT}#three")
    }));
}

const TEST: &str = "#[test]\nfn t() {\n    let a = 1;\n    a;\n}\n";

#[test]
fn package_rust_shadowed_prelude_attributes_keep_expansion_restrictions() {
    for source in [
        format!("use test_log::test;\n{TEST}{CHOOSE}"),
        format!("{TEST}{CHOOSE}use test_log::test;\n"),
        format!("use test_log::{{test, other}};\n{TEST}{CHOOSE}"),
        format!("use a::{{b::{{test}}}};\n{TEST}{CHOOSE}"),
        format!("use custom::test::{{self}};\n{TEST}{CHOOSE}"),
        format!("fn f() {{ use a::{{b::{{test}}}}; }}\n{TEST}{CHOOSE}"),
        format!("fn f() {{ use custom::test::{{self}}; }}\n{TEST}{CHOOSE}"),
        format!("fn f() {{ use test_log::test; }}\n{TEST}{CHOOSE}"),
        format!("mod m {{ use a::{{b::{{test}}}}; }}\n{TEST}{CHOOSE}"),
        format!("mod m {{ use custom::test::{{self}}; }}\n{TEST}{CHOOSE}"),
        format!("mod m {{ use test_log::test; }}\n{TEST}{CHOOSE}"),
        format!("use ::test_log::test;\n{TEST}{CHOOSE}"),
        format!("use crate::checks::check as test;\n{TEST}{CHOOSE}"),
        format!("macro_rules! test {{\n    () => {{}};\n}}\n{TEST}{CHOOSE}"),
        format!(
            "macro_rules! derive {{\n    () => {{}};\n}}\n#[derive(Debug)] struct S;\n{TEST}{CHOOSE}"
        ),
        format!("use custom::Debug;\n#[derive(Clone, Debug)] struct S;\n{CHOOSE}"),
        format!("use custom::Clone;\n#[cfg_attr(test, derive(Clone))] struct S;\n{CHOOSE}"),
        format!("use custom::bench;\n#[bench]\n{CHOOSE}"),
        format!("use custom::global_allocator;\n#[global_allocator] static A: u8 = 0;\n{CHOOSE}"),
    ] {
        let result = analyze(&[("src/lib.rs", &source)]);
        for function in ["t", "choose"] {
            let owner = format!("{ROOT}#{function}");
            assert_eq!(locals(&result, &owner), [], "{source}");
            assert_eq!(reads(&result, &owner), [], "{source}");
        }
    }
}

#[test]
fn package_rust_standard_imports_of_prelude_names_keep_exact_locals_and_reads() {
    for imports in [
        "",
        "use std::fmt::Debug;\n",
        "use std::{fmt::{Debug}};\n",
        "use core::fmt::{Debug, Display};\n",
        "use ::std::hash::Hash as Hash;\n",
        "use alloc::fmt::Debug;\n",
        "use test_log::other;\nuse custom::Serialize;\n",
        "use test_log::test as log_test;\n",
        "use test_log::test as _;\n",
    ] {
        let source = format!("{imports}#[derive(Debug, Hash)] struct S;\n{TEST}{CHOOSE}");
        let result = analyze(&[("src/lib.rs", &source)]);
        assert_choose(&result, &source, &format!("{ROOT}#choose"));
        let owner = format!("{ROOT}#t");
        let a = at(&source, "a = 1");
        let read = at(&source, "    a;\n") + 4;
        let local = format!("{owner}/a%230");
        assert_eq!(
            locals(&result, &owner),
            [(a, a + 1, local.clone())],
            "{source}"
        );
        assert_eq!(
            reads(&result, &owner),
            [(read, read + 1, local)],
            "{source}"
        );
    }
}

#[test]
fn package_rust_external_globs_shadow_prelude_attributes() {
    for import in [
        "use custom::*;",
        "use ::custom::*;",
        "use custom::{*};",
        "use custom::{nested::{*}};",
    ] {
        for attribute in [
            "test",
            "bench",
            "global_allocator",
            "derive(Debug)",
            "cfg_attr(test, derive(Clone))",
        ] {
            let source = format!("{import}\nmod nested {{ #[{attribute}]\n{CHOOSE} }}");
            let result = analyze(&[("src/lib.rs", &source)]);
            let owner = format!("{ROOT}/nested#choose");
            assert_eq!(locals(&result, &owner), [], "{source}");
            assert_eq!(reads(&result, &owner), [], "{source}");
        }
    }
}

#[test]
fn package_rust_macro_use_extern_crates_shadow_prelude_attributes() {
    for import in [
        "#[macro_use] extern crate custom;",
        "#[macro_use(test)] extern crate custom;",
        "#[macro_use] #[allow(unused)] extern crate custom;",
    ] {
        for attribute in ["test", "bench", "global_allocator", "derive(Debug)"] {
            let source = format!("{import}\n#[{attribute}]\n{CHOOSE}");
            let result = analyze(&[("src/lib.rs", &source)]);
            let owner = format!("{ROOT}#choose");
            assert_eq!(locals(&result, &owner), [], "{source}");
            assert_eq!(reads(&result, &owner), [], "{source}");
        }
    }
}

#[test]
fn package_rust_standard_crate_aliases_shadow_prelude_attributes() {
    for alias in ["std", "core", "alloc"] {
        for import in [format!("use {alias}::*;"), format!("use {alias}::test;")] {
            let source = format!("extern crate custom as {alias};\n{import}\n#[test]\n{CHOOSE}");
            let result = analyze(&[("src/lib.rs", &source)]);
            let owner = format!("{ROOT}#choose");
            assert_eq!(locals(&result, &owner), [], "{source}");
            assert_eq!(reads(&result, &owner), [], "{source}");
        }
    }
}

#[test]
fn package_rust_macro_use_external_modules_shadow_prelude_attributes() {
    for import in [
        "#[macro_use] mod m;",
        "#[macro_use(test)] mod m;",
        "#[macro_use] #[allow(unused)] mod m;",
    ] {
        let source = format!("{import}\n#[test]\n{CHOOSE}");
        let result = analyze(&[("src/lib.rs", &source)]);
        let owner = format!("{ROOT}#choose");
        assert_eq!(locals(&result, &owner), [], "{source}");
        assert_eq!(reads(&result, &owner), [], "{source}");
    }
}

#[test]
fn package_rust_standard_and_local_globs_keep_prelude_attributes_exact() {
    for import in [
        "use std::*;",
        "use ::core::*;",
        "use alloc::*;",
        "use std::{fmt::{*}};",
        "use super::*;",
        "use self::*;",
        "use crate::*;",
        "use super::{nested::{*}};",
        "extern crate custom;",
        "extern crate std as core;",
        "#[macro_use] extern crate std;",
        "#[macro_use] extern crate core;",
        "#[macro_use] extern crate alloc;",
        "#[macro_use] mod m {}",
    ] {
        let source =
            format!("mod imports {{ {import} }}\n#[derive(Debug)] struct S;\n{TEST}{CHOOSE}");
        let result = analyze(&[("src/lib.rs", &source)]);
        assert_choose(&result, &source, &format!("{ROOT}#choose"));
        let owner = format!("{ROOT}#t");
        let a = at(&source, "a = 1");
        let read = at(&source, "    a;\n") + 4;
        let local = format!("{owner}/a%230");
        assert_eq!(
            locals(&result, &owner),
            [(a, a + 1, local.clone())],
            "{source}"
        );
        assert_eq!(
            reads(&result, &owner),
            [(read, read + 1, local)],
            "{source}"
        );
    }
}

/// Asserts that `choose` in `src/child.rs` publishes no locals and no reads.
fn assert_child_shadowed(files: &[(&str, &str)]) {
    let result = analyze(files);
    let owner = format!("{ROOT}/child#choose");
    assert_eq!(locals(&result, &owner), [], "{files:?}");
    assert_eq!(reads(&result, &owner), [], "{files:?}");
}

const CHILD_TEST: &str = "#[test]\npub fn choose(x: u8) -> u8 {\n    let y = x;\n    y\n}\n";

#[test]
fn package_rust_textual_macros_from_parent_files_shadow_prelude_attributes() {
    let definition = "macro_rules! test {\n    () => {};\n}\n";
    assert_child_shadowed(&[
        ("src/lib.rs", "#[macro_use]\nmod defs;\nmod child;\n"),
        ("src/defs.rs", definition),
        ("src/child.rs", CHILD_TEST),
    ]);
    assert_child_shadowed(&[
        ("src/lib.rs", &format!("{definition}mod child;\n")),
        ("src/child.rs", CHILD_TEST),
    ]);
}

#[test]
fn package_rust_child_file_globs_drop_locals_whatever_the_root_holds() {
    for root in [
        "mod child;\n",
        "use test_log::test;\nmod child;\n",
        "mod child;\n#[macro_export]\nmacro_rules! test {\n    () => {};\n}\n",
    ] {
        for glob in ["use super::*;\n", "use crate::*;\n"] {
            let child = format!("{glob}{CHILD_TEST}");
            assert_child_shadowed(&[("src/lib.rs", root), ("src/child.rs", &child)]);
        }
    }
}

#[test]
fn package_rust_conditional_macro_use_extern_crates_shadow_prelude_attributes() {
    let import = "#[cfg_attr(feature = \"x\", macro_use)] extern crate custom;\n";
    let source = format!("{import}#[test]\n{CHOOSE}");
    let result = analyze(&[("src/lib.rs", &source)]);
    let owner = format!("{ROOT}#choose");
    assert_eq!(locals(&result, &owner), [], "{source}");
    assert_eq!(reads(&result, &owner), [], "{source}");
    assert_child_shadowed(&[
        ("src/lib.rs", &format!("{import}mod child;\n")),
        ("src/child.rs", CHILD_TEST),
    ]);
}

#[test]
fn package_rust_crate_root_extern_crates_shadow_prelude_attributes_in_other_files() {
    assert_child_shadowed(&[
        (
            "src/lib.rs",
            "#[macro_use] extern crate custom;\nmod child;\n",
        ),
        ("src/child.rs", CHILD_TEST),
    ]);
    for alias in ["std", "core", "alloc"] {
        for import in [
            format!("use {alias}::*;\n"),
            format!("use {alias}::test;\n"),
        ] {
            let root = format!("extern crate custom as {alias};\nmod child;\n");
            let child = format!("{import}{CHILD_TEST}");
            assert_child_shadowed(&[("src/lib.rs", &root), ("src/child.rs", &child)]);
        }
    }
}

#[test]
fn package_rust_unshadowed_test_attributes_in_child_files_keep_exact_locals() {
    for root in [
        "mod child;\n",
        "use test_log::test;\nmod child;\n",
        "#[macro_use] extern crate std;\nextern crate custom;\nmod child;\n",
        "macro_rules! other {\n    () => {};\n}\nmod child;\n",
        "mod child;\nmacro_rules! test {\n    () => {};\n}\n",
        "mod outer {\n    #[macro_use] extern crate custom;\n}\nmod child;\n",
    ] {
        let result = analyze(&[("src/lib.rs", root), ("src/child.rs", CHILD_TEST)]);
        assert_choose(&result, CHILD_TEST, &format!("{ROOT}/child#choose"));
    }
}

const TEST_MACRO: &str = "macro_rules! test {\n    () => {};\n}\n";

#[test]
fn package_rust_files_under_inline_modules_inherit_prelude_shadowing() {
    for root in [
        "#[macro_use] extern crate custom;\nmod outer {\n    mod child;\n}\n".to_owned(),
        format!("{TEST_MACRO}mod outer {{\n    mod child;\n}}\n"),
        format!("mod outer {{\n    {TEST_MACRO}    mod child;\n}}\n"),
        "mod outer {\n    #[macro_use]\n    mod defs;\n    mod child;\n}\n".to_owned(),
    ] {
        let result = analyze(&[
            ("src/lib.rs", &root),
            ("src/outer/defs.rs", TEST_MACRO),
            ("src/outer/child.rs", CHILD_TEST),
        ]);
        let owner = format!("{ROOT}/outer/child#choose");
        assert_eq!(locals(&result, &owner), [], "{root}");
        assert_eq!(reads(&result, &owner), [], "{root}");
    }
    let root = format!("mod outer {{\n    mod child;\n}}\n{TEST_MACRO}");
    let result = analyze(&[("src/lib.rs", &root), ("src/outer/child.rs", CHILD_TEST)]);
    assert_choose(&result, CHILD_TEST, &format!("{ROOT}/outer/child#choose"));
}

#[test]
fn package_rust_conditional_macro_use_modules_shadow_prelude_attributes() {
    let root = format!(
        "#[cfg_attr(feature = \"x\", macro_use)]\nmod defs;\n#[test]\n{CHOOSE}mod child;\n"
    );
    let result = analyze(&[
        ("src/lib.rs", &root),
        ("src/defs.rs", TEST_MACRO),
        ("src/child.rs", CHILD_TEST),
    ]);
    for owner in [format!("{ROOT}#choose"), format!("{ROOT}/child#choose")] {
        assert_eq!(locals(&result, &owner), [], "{owner}");
        assert_eq!(reads(&result, &owner), [], "{owner}");
    }
}

#[test]
fn package_rust_macro_use_modules_with_unproved_exports_shadow_prelude_attributes() {
    let unknown = format!("unknown_items! {{}}\n{TEST_MACRO}");
    assert_child_shadowed(&[
        ("src/lib.rs", "#[macro_use]\nmod defs;\nmod child;\n"),
        ("src/defs.rs", &unknown),
        ("src/child.rs", CHILD_TEST),
    ]);
    let inline = format!("#[macro_use]\nmod inner {{\n    {TEST_MACRO}}}\nmod child;\n");
    assert_child_shadowed(&[("src/lib.rs", &inline), ("src/child.rs", CHILD_TEST)]);
    let other = "#[macro_use]\nmod inner {\n    macro_rules! other {\n        () => {};\n    }\n}\nmod child;\n";
    let result = analyze(&[("src/lib.rs", other), ("src/child.rs", CHILD_TEST)]);
    assert_choose(&result, CHILD_TEST, &format!("{ROOT}/child#choose"));
}

/// Locals and reads of `function`, relative to its file: ranges from `offset`, symbols
/// below the function.
fn relative(
    publication: &PackagePublication,
    function: &str,
    offset: usize,
) -> [Vec<(u64, u64, String)>; 2] {
    let offset = u64::try_from(offset).expect("source offset");
    [locals(publication, function), reads(publication, function)].map(|rows| {
        rows.into_iter()
            .map(|(start, end, symbol)| {
                let symbol = symbol.strip_prefix(function).expect("owned symbol");
                (start - offset, end - offset, symbol.to_owned())
            })
            .collect()
    })
}

#[test]
fn package_rust_cross_file_shadowing_keeps_the_same_explicit_locals() {
    let body = "#[test]\npub fn choose(x: u8) -> u8 {\n    let z = x;\n    let mut y = z;\n    let mut y = y;\n    y\n}\n";
    let same = format!("{TEST_MACRO}{body}");
    let result = analyze(&[("src/lib.rs", &same)]);
    let expected = relative(&result, &format!("{ROOT}#choose"), TEST_MACRO.len());
    let first = at(body, "y = z");
    let second = at(body, "y = y");
    assert_eq!(
        expected,
        [
            vec![
                (first, first + 1, "/y%23explicit0".to_owned()),
                (second, second + 1, "/y%23explicit1".to_owned()),
            ],
            vec![],
        ]
    );
    let textual = format!("{TEST_MACRO}mod child;\n");
    for files in [
        vec![("src/lib.rs", textual.as_str()), ("src/child.rs", body)],
        vec![
            ("src/lib.rs", "#[macro_use]\nmod defs;\nmod child;\n"),
            ("src/defs.rs", TEST_MACRO),
            ("src/child.rs", body),
        ],
        vec![
            (
                "src/lib.rs",
                "#[macro_use] extern crate custom;\nmod child;\n",
            ),
            ("src/child.rs", body),
        ],
    ] {
        let result = analyze(&files);
        let owner = format!("{ROOT}/child#choose");
        assert_eq!(relative(&result, &owner, 0), expected, "{files:?}");
    }
}

#[test]
fn package_rust_shadowed_mutable_locals_shadow_lowercase_items() {
    let body = "#[test]\npub fn choose() {\n    let mut y = 1;\n    y;\n}\n";
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for item in ["const y: u8 = 0;", "static y: u8 = 0;", "struct y;"] {
        let child = format!("{item}\n{body}");
        let same = format!("{TEST_MACRO}{child}");
        let textual = format!("{TEST_MACRO}mod child;\n");
        for (files, module, offset) in [
            (
                vec![("src/lib.rs", same.as_str())],
                ROOT.to_owned(),
                TEST_MACRO.len(),
            ),
            (
                vec![
                    ("src/lib.rs", textual.as_str()),
                    ("src/child.rs", child.as_str()),
                ],
                format!("{ROOT}/child"),
                0,
            ),
            (
                vec![
                    ("src/lib.rs", "#[macro_use]\nmod defs;\nmod child;\n"),
                    ("src/defs.rs", TEST_MACRO),
                    ("src/child.rs", child.as_str()),
                ],
                format!("{ROOT}/child"),
                0,
            ),
            (
                vec![
                    (
                        "src/lib.rs",
                        "#[macro_use] extern crate custom;\nmod child;\n",
                    ),
                    ("src/child.rs", child.as_str()),
                ],
                format!("{ROOT}/child"),
                0,
            ),
        ] {
            let result = analyze(&files);
            let owner = format!("{module}#choose");
            let offset = u64::try_from(offset).expect("source offset");
            let rows = [locals(&result, &owner), reads(&result, &owner)].map(|rows| {
                rows.into_iter()
                    .map(|(start, end, symbol)| {
                        let symbol = symbol.strip_prefix(&module).expect("module symbol");
                        (start - offset, end - offset, symbol.to_owned())
                    })
                    .collect::<Vec<_>>()
            });
            actual.push((item, offset, rows));
            let declaration = at(&child, "y = 1");
            // The declaration shadows the item; it cannot also be a read of that item.
            expected.push((
                item,
                offset,
                [
                    vec![(
                        declaration,
                        declaration + 1,
                        "#choose/y%23explicit0".to_owned(),
                    )],
                    vec![],
                ],
            ));
        }
    }
    assert_eq!(actual, expected);
}

#[test]
fn package_rust_same_file_shadowing_restricts_only_the_attribute_scope() {
    let body = "pub fn outside(x: u8) -> u8 {\n    let mut m = x;\n    let p = m;\n    p\n}\nmod tests {\n    #[test]\n    fn t() {\n        let a = 1;\n        let mut b = a;\n        b;\n    }\n}\npub fn around(x: u8) -> u8 {\n    let before = x;\n    let mut w = before;\n    {\n        #[test]\n        fn probe() {}\n        let inside = w;\n        let seen = x;\n        let mut n = inside;\n        n;\n    }\n    let after = w;\n    after\n}\n";
    let functions = ["#outside", "/tests#t", "#around"];
    let textual = format!("{TEST_MACRO}mod child;\n");
    let cross = analyze(&[("src/lib.rs", textual.as_str()), ("src/child.rs", body)]);
    let expected =
        functions.map(|function| relative(&cross, &format!("{ROOT}/child{function}"), 0));
    let symbols = |rows: &[Vec<(u64, u64, String)>; 2]| {
        rows.clone()
            .map(|rows| rows.into_iter().map(|row| row.2).collect::<Vec<_>>())
    };
    assert_eq!(
        symbols(&expected[0]),
        [
            vec!["/x%23parameter0", "/m%230", "/p%230"],
            vec!["/x%23parameter0", "/m%230", "/p%230"],
        ]
        .map(|rows| rows.into_iter().map(str::to_owned).collect::<Vec<_>>())
    );
    assert_eq!(
        symbols(&expected[1]),
        [vec!["/b%23explicit0".to_owned()], vec![]]
    );
    assert_eq!(
        symbols(&expected[2]),
        [
            vec![
                "/x%23parameter0",
                "/before%230",
                "/w%230",
                "/probe",
                "/n%23explicit0",
                "/after%230",
            ],
            // Reads of `w` and `x` inside the block are unproved: an item the replaced
            // attribute adds there can take the name.
            vec!["/x%23parameter0", "/before%230", "/w%230", "/after%230"],
        ]
        .map(|rows| rows.into_iter().map(str::to_owned).collect::<Vec<_>>())
    );
    let same = format!("{TEST_MACRO}{body}");
    let result = analyze(&[("src/lib.rs", &same)]);
    let actual =
        functions.map(|function| relative(&result, &format!("{ROOT}{function}"), TEST_MACRO.len()));
    assert_eq!(actual, expected);
}

#[test]
fn package_rust_replaced_attribute_scopes_drop_unproved_item_uses() {
    let uses = "    c;\n    s;\n    helper;\n    helper();\n    Unit;\n    let _: Unit;\n";
    let body = format!(
        "const c: u8 = 0;\nstatic s: u8 = 0;\nfn helper() {{}}\nstruct Unit;\npub fn around() {{\n{uses}    {{\n        #[test]\n        fn probe() {{}}\n{uses}    }}\n{uses}}}\n"
    );
    let same = format!("{TEST_MACRO}{body}");
    let textual = format!("{TEST_MACRO}mod child;\n");
    for (files, module, offset) in [
        (
            vec![("src/lib.rs", same.as_str())],
            ROOT.to_owned(),
            TEST_MACRO.len(),
        ),
        (
            vec![
                ("src/lib.rs", textual.as_str()),
                ("src/child.rs", body.as_str()),
            ],
            format!("{ROOT}/child"),
            0,
        ),
        (
            vec![
                ("src/lib.rs", "#[macro_use]\nmod defs;\nmod child;\n"),
                ("src/defs.rs", TEST_MACRO),
                ("src/child.rs", body.as_str()),
            ],
            format!("{ROOT}/child"),
            0,
        ),
    ] {
        let result = analyze(&files);
        let starts = body
            .match_indices(uses)
            .map(|(start, _)| start + offset)
            .collect::<Vec<_>>();
        for (kind, target, token) in [
            (EdgeKind::Reads, "c", "c;"),
            (EdgeKind::Reads, "s", "s;"),
            (EdgeKind::Reads, "helper", "helper;"),
            (EdgeKind::Calls, "helper", "helper()"),
            (EdgeKind::Reads, "Unit", "Unit;"),
            (EdgeKind::HasType, "Unit", "Unit;\n"),
        ] {
            let token_offset = if kind == EdgeKind::HasType {
                uses.rfind(token).expect("type use")
            } else {
                uses.find(token).expect("value use")
            };
            let expected = [starts[0], starts[2]]
                .map(|start| u64::try_from(start + token_offset).expect("source offset"));
            let mut actual = result
                .edges
                .iter()
                .filter(|edge| {
                    edge.kinds == [kind] && edge.to.as_str() == format!("{module}#{target}")
                })
                .filter_map(|edge| edge.occurrence.as_ref().map(|site| site.range.start))
                .collect::<Vec<_>>();
            actual.sort_unstable();
            assert_eq!(actual, expected, "{module}: {kind:?} {target}");
        }
    }
}

/// How many `kind` edges of the publication reach `target`.
fn uses(publication: &PackagePublication, kind: EdgeKind, target: &str) -> usize {
    publication
        .edges
        .iter()
        .filter(|edge| edge.kinds == [kind] && edge.to.as_str() == target)
        .count()
}

#[test]
fn package_rust_replaced_block_scopes_keep_anchored_item_paths() {
    let body = "const c: u8 = 0;\nfn helper() {}\npub struct Unit;\npub fn around() {\n    {\n        #[test]\n        fn probe() {}\n        c;\n        helper();\n        let _: Unit;\n        crate::child::c;\n        self::helper();\n        let _: self::Unit;\n    }\n}\npub mod inner {\n    pub fn deep() {\n        {\n            #[test]\n            fn probe() {}\n            super::c;\n            super::helper();\n            let _: super::Unit;\n        }\n    }\n}\n";
    let textual = format!("{TEST_MACRO}mod child;\n");
    for (root, each) in [(textual.as_str(), 2), ("mod child;\n", 3)] {
        let result = analyze(&[("src/lib.rs", root), ("src/child.rs", body)]);
        for (kind, target) in [
            (EdgeKind::Reads, "c"),
            (EdgeKind::Calls, "helper"),
            (EdgeKind::HasType, "Unit"),
        ] {
            let target = format!("{ROOT}/child#{target}");
            assert_eq!(uses(&result, kind, &target), each, "{root}: {target}");
        }
    }
}

#[test]
fn package_rust_replaced_module_scopes_keep_item_uses() {
    let body = "const c: u8 = 0;\nfn helper() {}\npub struct Unit;\n#[derive(Debug)]\npub struct Derived;\npub fn f() {\n    c;\n    helper();\n    let _: Unit;\n}\n";
    for root in [
        "#[macro_use] extern crate custom;\nmod child;\n",
        "mod child;\n",
    ] {
        let result = analyze(&[("src/lib.rs", root), ("src/child.rs", body)]);
        for (kind, target) in [
            (EdgeKind::Reads, "c"),
            (EdgeKind::Calls, "helper"),
            (EdgeKind::HasType, "Unit"),
        ] {
            let target = format!("{ROOT}/child#{target}");
            assert_eq!(uses(&result, kind, &target), 1, "{root}: {target}");
        }
    }
}

#[test]
fn package_rust_shared_projections_keep_the_same_shadowed_explicit_locals() {
    let body = "#[test]\npub fn choose(x: u8) -> u8 {\n    let z = x;\n    let mut y = z;\n    let mut y = y;\n    y\n}\n";
    let primary = analyze(&[
        (
            "src/lib.rs",
            "#[macro_use] extern crate custom;\n#[path = \"shared.rs\"]\npub mod left;\n",
        ),
        ("src/shared.rs", body),
    ]);
    let expected = relative(&primary, &format!("{ROOT}/left#choose"), 0)[0].clone();
    let first = at(body, "y = z");
    let second = at(body, "y = y");
    assert_eq!(
        expected,
        [
            (first, first + 1, "/y%23explicit0".to_owned()),
            (second, second + 1, "/y%23explicit1".to_owned()),
        ]
    );
    let mut actual_rows = Vec::new();
    let mut expected_rows = Vec::new();
    for (prelude, definitions) in [
        ("#[macro_use] extern crate custom;\n", ""),
        (TEST_MACRO, ""),
        ("#[macro_use]\nmod defs;\n", TEST_MACRO),
    ] {
        let primary_root = format!("{prelude}#[path = \"shared.rs\"]\npub mod left;\n");
        let primary = analyze(&[
            ("src/lib.rs", &primary_root),
            ("src/defs.rs", definitions),
            ("src/shared.rs", body),
        ]);
        assert_eq!(
            relative(&primary, &format!("{ROOT}/left#choose"), 0)[0],
            expected,
            "{prelude}"
        );
        let shared_root = format!("{primary_root}#[path = \"shared.rs\"]\npub mod right;\n");
        let (_, files, _, _) = analyze_files(&[
            ("src/lib.rs", &shared_root),
            ("src/defs.rs", definitions),
            ("src/shared.rs", body),
        ])
        .into_parts();
        let shared = files
            .iter()
            .find(|file| file.file().path().as_str() == "src/shared.rs")
            .expect("shared source");
        assert_eq!(shared.shared_rust_placements.len(), 2);
        for placement in &shared.shared_rust_placements {
            let owner = format!("{}#choose", placement.module().expect("module owner"));
            let mut actual = shared
                .file()
                .syntax()
                .symbols()
                .iter()
                .filter(|symbol| symbol.is_rust_local_binding())
                .filter_map(|symbol| {
                    let identity = placement.logical_identity_for_symbol(symbol)?;
                    Some((
                        symbol.item_range.start,
                        symbol.item_range.end,
                        identity
                            .as_str()
                            .strip_prefix(&owner)
                            .expect("owned local")
                            .to_owned(),
                    ))
                })
                .collect::<Vec<_>>();
            actual.sort();
            actual_rows.push((prelude, owner.clone(), actual));
            expected_rows.push((prelude, owner, expected.clone()));
        }
    }
    assert_eq!(actual_rows, expected_rows);
}

#[test]
fn package_rust_outline_conditions_keep_internal_edges() {
    let body = r"
        pub trait Shape { fn area(&self); }
        pub struct Square;
        impl Shape for Square { fn area(&self) { leaf() } }
        pub fn leaf() {}
        pub fn run() { leaf() }
    ";
    for predicate in [
        "any()",
        "test",
        "debug_assertions",
        "doc",
        "loom",
        "not(loom)",
        "feature = \"extra\"",
    ] {
        let root =
            format!("#[cfg({predicate})] pub mod shapes; pub fn outside() {{ shapes::leaf(); }}");
        let publication = analyze(&[("src/lib.rs", &root), ("src/shapes.rs", body)]);
        for (kind, from, to) in [
            (EdgeKind::Contains, "/shapes", "/shapes#Square"),
            (EdgeKind::Contains, "/shapes#Square", "/shapes#Square/area"),
            (EdgeKind::Implements, "/shapes#Square", "/shapes#Shape"),
            (
                EdgeKind::Overrides,
                "/shapes#Square/area",
                "/shapes#Shape/area",
            ),
            (EdgeKind::Calls, "/shapes#Square/area", "/shapes#leaf"),
            (EdgeKind::Calls, "/shapes#run", "/shapes#leaf"),
        ] {
            assert!(
                publication
                    .edges
                    .iter()
                    .any(|edge| edge.kinds.contains(&kind)
                        && edge.from.as_str() == format!("{ROOT}{from}")
                        && edge.to.as_str() == format!("{ROOT}{to}")),
                "{predicate} {kind:?} {from} -> {to}"
            );
        }
        assert!(
            publication
                .edges
                .iter()
                .all(|edge| !edge.kinds.contains(&EdgeKind::Calls)
                    || !edge.from.as_str().ends_with("#outside"))
        );
    }
}
