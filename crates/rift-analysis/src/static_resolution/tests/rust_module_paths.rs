//! The declarations that calls and reads reach through the modules of a crate.

use super::{resolution, source_of, target};
use rift_core::ReferenceRole;
use std::fmt::Write as _;

const MANIFEST: (&str, &str) = (
    "Cargo.toml",
    "[package]\nname='fixture'\nversion='0.1.0'\nedition='2021'\n",
);

/// The local targets of the occurrences of `role` written as `site` in the file at `path`.
fn targets(
    sources: &[(&str, &str)],
    (path, role, site): (&str, ReferenceRole, &str),
) -> Vec<String> {
    let mut files = sources.iter();
    let source = files.find(|(candidate, _)| *candidate == path);
    let source = source.expect("fixture file").1;
    resolution("rust", sources, &[MANIFEST])
        .occurrences
        .iter()
        .filter(|occurrence| {
            occurrence.role == role
                && occurrence.binding.unit().key().as_str() == path
                && source_of(occurrence, source) == site
        })
        .map(|occurrence| target(occurrence).to_owned())
        .collect()
}

#[test]
fn a_call_reaches_a_module_a_path_attribute_names_outside_its_folder() {
    let sources = [
        (
            "src/bin/other.rs",
            "#[path = \"../tool.rs\"] mod tool; fn main() { tool::one(); }",
        ),
        ("src/tool.rs", "pub fn one() -> i32 { 1 }"),
    ];
    assert_eq!(
        targets(
            &sources,
            ("src/bin/other.rs", ReferenceRole::Call, "tool::one()")
        ),
        ["rift://symbol/rust/other/tool#one"]
    );
}

#[test]
fn a_call_reaches_a_module_beside_a_file_a_path_attribute_names() {
    let sources = [
        (
            "src/lib.rs",
            "#[path = \"sub/odd.rs\"] mod renamed; pub fn run() { renamed::child::go(); }",
        ),
        ("src/sub/odd.rs", "pub mod child;"),
        ("src/sub/child.rs", "pub fn go() {}"),
    ];
    assert_eq!(
        targets(
            &sources,
            ("src/lib.rs", ReferenceRole::Call, "renamed::child::go()")
        ),
        ["rift://symbol/rust/fixture/renamed/child#go"]
    );
}

#[test]
fn calls_reach_and_leave_a_module_whose_lints_have_a_condition() {
    let sources = [
        (
            "src/lib.rs",
            "#[cfg_attr(not(test), expect(dead_code))] mod m1; pub fn run() { m1::outer(); }",
        ),
        ("src/m1.rs", "pub fn inner() {} pub fn outer() { inner(); }"),
    ];
    assert_eq!(
        targets(&sources, ("src/lib.rs", ReferenceRole::Call, "m1::outer()")),
        ["rift://symbol/rust/fixture/m1#outer"]
    );
    assert_eq!(
        targets(&sources, ("src/m1.rs", ReferenceRole::Call, "inner()")),
        ["rift://symbol/rust/fixture/m1#inner"]
    );
}

#[test]
fn calls_in_a_library_with_circular_modules_reach_its_other_modules() {
    // `lib.rs` declares itself, and `m2.rs` declares `m1.rs` again below it.
    let sources = [
        (
            "src/lib.rs",
            "mod lib; pub mod m1; pub fn run() { m1::outer(); }",
        ),
        (
            "src/m1.rs",
            "#[path = \"m2.rs\"] pub mod m2; pub fn outer() { m2::inner(); }",
        ),
        (
            "src/m2.rs",
            "#[path = \"m1.rs\"] pub mod again; pub fn inner() {}",
        ),
    ];
    for (path, site, expected) in [
        ("src/lib.rs", "m1::outer()", "m1#outer"),
        ("src/m1.rs", "m2::inner()", "m1/m2#inner"),
    ] {
        assert_eq!(
            targets(&sources, (path, ReferenceRole::Call, site)),
            [format!("rift://symbol/rust/fixture/{expected}")],
            "{path}"
        );
    }
}

/// The targets of the values `body` reads as `site` in a module that imports with globs.
fn glob_reads(body: &str, site: &str) -> Vec<String> {
    let source =
        format!("pub mod model; pub mod other;\npub mod user {{ use crate::model::*; {body} }}\n");
    let sources = [
        ("src/lib.rs", source.as_str()),
        (
            "src/model.rs",
            "pub const LIMIT: u8 = 3; pub static COUNT: u8 = 1; const HIDDEN: u8 = 2;\n\
             pub struct Unit; pub struct Pair(u8); pub fn make() -> u8 { 1 }\n\
             pub enum Kind { First, Second(u8) }\n",
        ),
        ("src/other.rs", "pub const LIMIT: u8 = 4;\n"),
    ];
    targets(&sources, ("src/lib.rs", ReferenceRole::Read, site))
}

#[test]
fn a_value_read_by_its_name_reaches_the_item_a_glob_imports() {
    for (body, site, expected) in [
        ("fn f(v: u8) -> bool { v > LIMIT }", "LIMIT", "model#LIMIT"),
        ("fn f() -> u8 { COUNT }", "COUNT", "model#COUNT"),
        ("fn f() { let u = Unit; }", "Unit", "model#Unit"),
        ("fn f() { let m = make; }", "make", "model#make"),
        (
            "fn f(v: u8) -> u8 { match v { LIMIT => 1, _ => 0 } }",
            "LIMIT",
            "model#LIMIT",
        ),
        (
            "fn f() { use crate::model::Kind::*; let k = First; }",
            "First",
            "model#Kind/First",
        ),
        (
            "const LIMIT: u8 = 9; fn f() -> u8 { LIMIT }",
            "LIMIT",
            "user#LIMIT",
        ),
        (
            "const OWN: u8 = 9; mod inner { use super::*; fn f() -> u8 { OWN } }",
            "OWN",
            "user#OWN",
        ),
        (
            "mod inner { use super::*; fn f() -> u8 { LIMIT } }",
            "LIMIT",
            "model#LIMIT",
        ),
    ] {
        assert_eq!(
            glob_reads(body, site),
            [format!("rift://symbol/rust/fixture/{expected}")],
            "{body}"
        );
    }
}

#[test]
fn a_name_a_glob_does_not_settle_reaches_no_item() {
    for (body, site) in [
        ("fn f() -> u8 { HIDDEN }", "HIDDEN"),
        ("fn f() { let p = Pair; }", "Pair"),
        ("fn f(LIMIT_: u8) -> u8 { LIMIT_ }", "LIMIT_"),
        ("use crate::other::*; fn f() -> u8 { LIMIT }", "LIMIT"),
        (
            "const OWN: u8 = 9; mod inner { fn f(v: u8) -> u8 { match v { OWN => 1 } } }",
            "OWN",
        ),
    ] {
        assert!(glob_reads(body, site).is_empty(), "{body}");
    }
}

#[test]
fn a_name_with_one_source_survives_repeated_unrelated_globs() {
    let reads = |others: usize| {
        let others = "use crate::other::*; ".repeat(others);
        glob_reads(&format!("{others}fn f() -> u8 {{ COUNT }}"), "COUNT")
    };
    // Only model declares COUNT, however often other is imported.
    for count in [63, 64] {
        assert_eq!(reads(count), ["rift://symbol/rust/fixture/model#COUNT"]);
    }
}

/// The targets of the calls to `site` in `src/f.rs`, whose module `b` has the source `bound`.
fn calls_through_b(bound: &str, caller: &str, site: &str) -> Vec<String> {
    let sources = [
        ("src/lib.rs", "pub mod a; pub mod b; pub mod c; pub mod f;"),
        (
            "src/a.rs",
            "pub fn go() -> u8 { 1 } fn own() {} pub mod low { pub fn deep() {} }\n\
             mod shut { pub fn deep() {} } pub struct Item; impl Item { pub fn new() {} }",
        ),
        ("src/b.rs", bound),
        ("src/c.rs", "pub use crate::b::a as again;"),
        ("src/f.rs", caller),
    ];
    targets(&sources, ("src/f.rs", ReferenceRole::Call, site))
}

#[test]
fn a_call_reaches_an_item_through_a_re_exported_module() {
    let bound = "pub use crate::a; pub use crate::a as inner;";
    for (caller, site, expected) in [
        ("use crate::b::a; fn f() { a::go(); }", "a::go()", "a#go"),
        (
            "use crate::b::inner; fn f() { inner::go(); }",
            "inner::go()",
            "a#go",
        ),
        (
            "use crate::c::again; fn f() { again::go(); }",
            "again::go()",
            "a#go",
        ),
        (
            "fn f() { crate::b::inner::go(); }",
            "crate::b::inner::go()",
            "a#go",
        ),
        ("use crate::b::a::go; fn f() { go(); }", "go()", "a#go"),
        ("use crate::b::a::*; fn f() { go(); }", "go()", "a#go"),
        (
            "use crate::b::a; fn f() { a::low::deep(); }",
            "a::low::deep()",
            "a/low#deep",
        ),
        (
            "use crate::b::a; fn f() { a::Item::new(); }",
            "a::Item::new()",
            "a#Item/new",
        ),
    ] {
        assert_eq!(
            calls_through_b(bound, caller, site),
            [format!("rift://symbol/rust/fixture/{expected}")],
            "{caller}"
        );
    }
}

#[test]
fn a_re_exported_module_shows_only_what_the_caller_can_see() {
    for (bound, caller, site) in [
        (
            "pub use crate::a;",
            "use crate::b::a; fn f() { a::own(); }",
            "a::own()",
        ),
        (
            "pub use crate::a;",
            "use crate::b::a; fn f() { a::shut::deep(); }",
            "a::shut::deep()",
        ),
        (
            "use crate::a;",
            "fn f() { crate::b::a::go(); }",
            "crate::b::a::go()",
        ),
        (
            "pub use crate::b::a;",
            "fn f() { crate::b::a::go(); }",
            "crate::b::a::go()",
        ),
        (
            "pub use self::a::x as a;",
            "fn f() { crate::b::a::go(); }",
            "crate::b::a::go()",
        ),
    ] {
        assert!(calls_through_b(bound, caller, site).is_empty(), "{caller}");
    }
}

#[test]
fn unrelated_module_globs_do_not_use_the_callers_limit() {
    let mut source = "pub const LIMIT: u8 = 1;".to_owned();
    for at in 0..65 {
        write!(
            source,
            "mod m{at} {{ use super::*; pub fn run() -> u8 {{ LIMIT }} }}"
        )
        .expect("text");
    }
    let found = super::resolution(
        "rust",
        &[("src/lib.rs", source.as_str())],
        &[(
            "Cargo.toml",
            "[package]\nname='fixture'\nversion='0.1.0'\nedition='2021'\n",
        )],
    );
    let reads = found
        .occurrences
        .iter()
        .filter(|row| row.role == ReferenceRole::Read && super::source_of(row, &source) == "LIMIT")
        .count();
    assert_eq!(reads, 65);
}

#[test]
fn a_binding_behind_a_private_module_cannot_hide_its_parent() {
    let sources = [
        ("src/lib.rs", "pub mod a; pub mod c; mod f;"),
        ("src/a.rs", "mod hidden { pub use crate::c as x; }"),
        ("src/c.rs", "pub fn go() {}"),
        ("src/f.rs", "pub fn run() { crate::a::hidden::x::go(); }"),
    ];
    assert!(
        targets(
            &sources,
            ("src/f.rs", ReferenceRole::Call, "crate::a::hidden::x::go()")
        )
        .is_empty()
    );
}

#[test]
fn exact_exports_reach_the_final_module_of_a_long_chain() {
    let mut owned = vec![("src/lib.rs".to_owned(), String::new())];
    for at in 0..34 {
        write!(owned[0].1, "pub mod m{at};").expect("text");
        let body = if at == 33 {
            "pub fn go() {}".to_owned()
        } else {
            format!("pub use crate::m{}::go;", at + 1)
        };
        owned.push((format!("src/m{at}.rs"), body));
    }
    owned[0].1.push_str("pub fn run() { m0::go(); }");
    let sources = owned
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect::<Vec<_>>();
    // Every intervening export names the same declaration in m33.
    assert_eq!(
        targets(&sources, ("src/lib.rs", ReferenceRole::Call, "m0::go()")),
        ["rift://symbol/rust/fixture/m33#go"]
    );
}

#[test]
fn exports_of_one_name_keep_their_separate_namespaces() {
    let source = "mod inner { pub struct Item { pub value: u8 } pub fn go() {} }
        pub use inner::Item as Same; pub use inner::go as Same; pub fn run() { Same(); }";
    assert_eq!(
        targets(
            &[("src/lib.rs", source)],
            ("src/lib.rs", ReferenceRole::Call, "Same()")
        ),
        ["rift://symbol/rust/fixture/inner#go"]
    );
}
