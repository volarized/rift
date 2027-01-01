//! Conditions of project test declarations and their written parents.

use super::rust_read_values::{ROOT, after_an_edit};
use super::{resolution, source_of, target};
use rift_core::ReferenceRole;
use rift_protocol::read::EdgeKind;

const MANIFEST: (&str, &str) = (
    "Cargo.toml",
    "[package]\nname='fixture'\nversion='0.1.0'\nedition='2021'\n",
);

fn assert_contained(source: &str) {
    let result = resolution("rust", &[("src/lib.rs", source)], &[MANIFEST]);
    let contained = result
        .occurrences
        .iter()
        .filter(|row| {
            row.edge_kind == Some(EdgeKind::Contains)
                && target(row) == format!("{ROOT}/tests#works")
                && row
                    .edge_from
                    .as_ref()
                    .is_some_and(|from| from.as_str() == format!("{ROOT}/tests"))
        })
        .count();
    assert_eq!(contained, 1, "{source}");
}

#[test]
fn a_test_module_contains_its_items() {
    assert_contained("#[cfg(test)] mod tests { #[test] fn works() {} }");
}

#[test]
fn an_item_under_an_unknown_condition_is_contained() {
    assert_contained("#[cfg(unknown)] mod tests { fn works() {} }");
}

#[test]
fn an_edit_of_the_condition_keeps_the_containment() {
    let before = "#[cfg(test)] mod tests { fn works() {} }";
    let after = "#[cfg(unknown)] mod tests { fn works() {} }";
    let _ = after_an_edit(
        &[("src/lib.rs", before)],
        &[("src/lib.rs", after)],
        "works()",
    );
    assert_contained(before);
    assert_contained(after);
}

#[test]
fn conditional_containment_keeps_normal_calls_and_overrides() {
    let source = "pub trait Go { fn go(&self); } pub struct K;
        impl Go for K { fn go(&self) {} }
        #[cfg(not(test))] fn selected() {}
        #[cfg(test)] mod tests { fn works() {} }
        pub fn run(k: K) { selected(); k.go(); }";
    let result = resolution("rust", &[("src/lib.rs", source)], &[MANIFEST]);
    for (site, callee) in [("selected()", "selected"), ("k.go()", "K/go")] {
        let found = result
            .occurrences
            .iter()
            .filter(|row| row.role == ReferenceRole::Call && source_of(row, source) == site)
            .map(|row| target(row).to_owned())
            .collect::<Vec<_>>();
        assert_eq!(found, [format!("{ROOT}#{callee}")]);
    }
    assert!(result.occurrences.iter().any(|row| {
        row.edge_kind == Some(EdgeKind::Overrides) && target(row) == format!("{ROOT}#Go/go")
    }));
}

#[test]
fn the_reader_selects_imports_and_enclosing_conditions_in_one_build() {
    let source = "fn real() {} fn fake() {}
        #[cfg(not(test))] use crate::real as selected;
        #[cfg(test)] use crate::fake as selected;
        #[cfg(not(test))] fn normal() { selected(); }
        #[cfg(any(test, any()))] fn check() {
            selected();
            hidden();
        }
        #[cfg_attr(test, cfg(any()))] fn hidden() {}";
    let files = [("src/lib.rs", source)];
    let mut found = super::rust_read_values::calls_in(&files, "src/lib.rs", "selected()");
    found.sort();
    assert_eq!(found, [format!("{ROOT}#fake"), format!("{ROOT}#real")]);
    assert!(super::rust_read_values::calls_in(&files, "src/lib.rs", "hidden()").is_empty());
}

#[test]
fn a_test_module_file_reads_parent_items_and_its_own_children() {
    let files = [
        (
            "src/lib.rs",
            "fn common() {} #[cfg(test)] mod tests; fn normal() { tests::check(); }",
        ),
        (
            "src/tests.rs",
            "mod child; pub fn check() { super::common(); child::run(); }",
        ),
        ("src/tests/child.rs", "pub fn run() { crate::common(); }"),
    ];
    for (path, site, name) in [
        ("src/tests.rs", "super::common()", "#common"),
        ("src/tests.rs", "child::run()", "/tests/child#run"),
        ("src/tests/child.rs", "crate::common()", "#common"),
    ] {
        assert_eq!(
            super::rust_read_values::calls_in(&files, path, site),
            [format!("{ROOT}{name}")],
            "{site}"
        );
    }
    assert!(super::rust_read_values::calls_in(&files, "src/lib.rs", "tests::check()").is_empty());
}

#[test]
fn a_change_of_build_reconsiders_the_implementations_on_an_ordinary_type() {
    let before = "struct K; #[cfg(test)] impl K { fn check(&self) {} }
        #[cfg(test)] fn run(k: K) { k.check(); }";
    let after = before.replace("#[cfg(test)] fn run", "#[cfg(not(test))] fn run");
    assert_eq!(
        after_an_edit(
            &[("src/lib.rs", before)],
            &[("src/lib.rs", &after)],
            "k.check()"
        ),
        [vec![format!("{ROOT}#K/check")], vec![]]
    );
}

#[test]
fn a_test_uses_development_dependencies_as_ordinary_libraries() {
    let caller = "fn normal() { a::shared(); }
        #[cfg(test)] fn check() { a::shared(); a::only_test(); }";
    let files = [
        (
            "a/src/lib.rs",
            "pub fn shared() {} #[cfg(test)] pub fn only_test() {}",
        ),
        ("b/src/lib.rs", caller),
    ];
    let manifests = [
        ("Cargo.toml", "[workspace]\nmembers=['a','b']\n"),
        (
            "a/Cargo.toml",
            "[package]\nname='a'\nversion='0.1.0'\nedition='2021'\n",
        ),
        (
            "b/Cargo.toml",
            "[package]\nname='b'\nversion='0.1.0'\nedition='2021'\n[dev-dependencies]\na={path='../a'}\n",
        ),
    ];
    let result = resolution("rust", &files, &manifests);
    let calls = result
        .occurrences
        .iter()
        .filter(|row| {
            row.role == ReferenceRole::Call && row.binding.unit().key().as_str() == "b/src/lib.rs"
        })
        .map(|row| target(row).to_owned())
        .collect::<Vec<_>>();
    assert_eq!(calls, ["rift://symbol/rust/a#shared"]);
}

#[test]
fn only_an_override_in_the_callers_build_hides_a_default() {
    for (condition, normal, test) in [("not(test)", "K", "Go"), ("test", "Go", "K")] {
        let source = format!(
            "pub struct K; pub trait Go {{fn go(&self) {{}}}}
            impl Go for K {{ #[cfg({condition})] fn go(&self) {{}} }}
            #[cfg(not(test))] pub fn run(a: K) {{ a.go(); }} #[cfg(test)] fn check(b: K) {{ b.go(); }}"
        );
        for (site, owner) in [("a.go()", normal), ("b.go()", test)] {
            assert_eq!(
                super::rust_read_values::calls_in(&[("src/lib.rs", &source)], "src/lib.rs", site),
                [format!("{ROOT}#{owner}/go")],
                "{source} {site}"
            );
        }
    }
}

#[test]
fn a_test_imports_the_librarys_ordinary_trait_implementation() {
    let files = [
        (
            "a/src/lib.rs",
            "pub struct K;
            #[cfg(not(test))] pub trait Go { fn go(&self); }
            #[cfg(not(test))] impl Go for K { fn go(&self) {} }
            #[cfg(test)] pub trait Check { fn check(&self); }
            #[cfg(test)] impl Check for K { fn check(&self) {} }",
        ),
        (
            "b/src/lib.rs",
            "#[cfg(test)] fn run(k: a::K) { use a::{Go,Check}; k.go(); k.check(); }",
        ),
    ];
    let manifests = [
        ("Cargo.toml", "[workspace]\nmembers=['a','b']\n"),
        (
            "a/Cargo.toml",
            "[package]\nname='a'\nversion='0.1.0'\nedition='2021'\n",
        ),
        (
            "b/Cargo.toml",
            "[package]\nname='b'\nversion='0.1.0'\nedition='2021'\n[dependencies]\na={path='../a'}\n",
        ),
    ];
    let result = resolution("rust", &files, &manifests);
    let calls = result
        .occurrences
        .iter()
        .filter(|row| {
            row.role == ReferenceRole::Call && row.binding.unit().key().as_str() == "b/src/lib.rs"
        })
        .map(|row| target(row).to_owned())
        .collect::<Vec<_>>();
    assert_eq!(calls, ["rift://symbol/rust/a#K/go"]);
}

#[test]
fn each_module_file_is_read_only_in_the_build_that_places_it() {
    let root = r#"#[cfg(not(test))] #[path="a.rs"] mod selected;
 #[cfg(test)] #[path="b.rs"] mod selected;
 #[cfg(test)] fn check(){ selected::run(); selected::ordinary(); }
 #[cfg(not(test))] fn normal(){ selected::run(); selected::test_only(); }"#;
    let files = [
        ("src/lib.rs", root),
        ("src/a.rs", "pub fn run() {} pub fn ordinary() {}"),
        ("src/b.rs", "pub fn run() {} pub fn test_only() {}"),
    ];
    let result = resolution("rust", &files, &[MANIFEST]);
    let found = result
        .occurrences
        .iter()
        .filter(|row| row.role == ReferenceRole::Call)
        .map(|row| {
            (
                source_of(row, root),
                row.target_binding
                    .as_ref()
                    .expect("target declaration")
                    .unit()
                    .key()
                    .as_str(),
            )
        })
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        found,
        std::collections::BTreeSet::from([
            ("selected::run()", "src/a.rs"),
            ("selected::run()", "src/b.rs")
        ])
    );
}

#[test]
fn a_conditional_chain_can_place_a_test_module() {
    let root = "cfg_if::cfg_if! { if #[cfg(test)] { mod selected; } }
 #[cfg(test)] fn check(){selected::run();} fn normal(){selected::run();}";
    let files = [("src/lib.rs", root), ("src/selected.rs", "pub fn run() {}")];
    let manifest = format!("{}[dependencies]\ncfg-if='1'\n", MANIFEST.1);
    let result = resolution("rust", &files, &[("Cargo.toml", &manifest)]);
    let found = result
        .occurrences
        .iter()
        .filter(|row| row.role == ReferenceRole::Call && source_of(row, root) == "selected::run()")
        .collect::<Vec<_>>();
    assert_eq!(found.len(), 1);
    assert_eq!(target(found[0]), format!("{ROOT}/selected#run"));
    assert_eq!(
        found[0].binding.range().start(),
        root.find("selected::run()").expect("test call") as u64
    );
}

#[test]
fn one_call_reaches_both_builds_and_a_local_macro_cannot_add_a_route() {
    for shadow in [
        "",
        "mod cfg_if {macro_rules! nothing {($($t:tt)*)=>{}} pub(crate) use nothing as cfg_if;}",
    ] {
        let invocation = if shadow.is_empty() {
            ""
        } else {
            "cfg_if::cfg_if! { if #[cfg(test)] { mod selected; } }"
        };
        let root = format!(
            r#"{shadow}
        #[cfg(not(test))] mod selected;
        #[cfg(test)] #[path="b.rs"] mod selected;
        {invocation}
        fn both() {{ selected::run(); }}"#
        );
        let files = [
            ("src/lib.rs", root.as_str()),
            ("src/selected.rs", "pub fn run() {}"),
            ("src/b.rs", "pub fn run() {}"),
        ];
        let manifest = format!("{}[dependencies]\ncfg-if='1'\n", MANIFEST.1);
        let result = resolution("rust", &files, &[("Cargo.toml", &manifest)]);
        let mut targets = result
            .occurrences
            .iter()
            .filter(|row| {
                row.role == ReferenceRole::Call && source_of(row, &root) == "selected::run()"
            })
            .map(|row| {
                row.target_binding
                    .as_ref()
                    .expect("target")
                    .unit()
                    .key()
                    .as_str()
            })
            .collect::<Vec<_>>();
        targets.sort_unstable();
        assert_eq!(targets, ["src/b.rs", "src/selected.rs"], "{root}");
    }
}
