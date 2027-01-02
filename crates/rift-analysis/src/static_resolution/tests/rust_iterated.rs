//! The types of closure parameters that take the items of a container.

use super::rust_read_values::{ROOT, after_an_edit, calls};

/// The targets of `item.go()` in `expression`, where `items` has the type `container`.
fn item_calls(items: &str, container: &str, expression: &str) -> Vec<String> {
    let body = format!("{items} pub fn run(items: {container}) {{ {expression}; }}");
    calls(&body, "item.go()")
}

#[test]
fn a_closure_takes_the_items_of_the_container_its_iterator_is_made_from() {
    let sets = "use std::collections::{BTreeSet, HashSet};";
    for container in [
        "Vec<K>",
        "&Vec<K>",
        "Vec<&K>",
        "std::vec::Vec<K>",
        "&[K]",
        "&mut [K]",
        "[K; 3]",
        "Option<K>",
        "HashSet<K>",
        "&BTreeSet<K>",
        "List",
    ] {
        let items = format!("{sets} type List = Vec<K>;");
        let found = item_calls(&items, container, "items.iter().for_each(|item| item.go())");
        assert_eq!(found, [format!("{ROOT}#K/go")], "{container}");
    }
}

#[test]
fn a_chain_is_followed_through_the_methods_that_keep_its_items() {
    for expression in [
        "items.iter_mut().for_each(|item| item.go())",
        "items.into_iter().for_each(|mut item| item.go())",
        "items.iter().any(|item| { item.go(); true })",
        "items.iter().all(|&item| { item.go(); true })",
        "items.iter().find(|item| { item.go(); true })",
        "items.iter().filter(|item| { item.go(); true })",
        "items.iter().map(|item| item.go())",
        "items.iter().rev().skip(1).take(2).filter(|k| true).for_each(|item| item.go())",
        "(&items).iter().for_each(|item| item.go())",
        "let held = items; let all = held.iter(); all.for_each(|item| item.go())",
    ] {
        let found = item_calls("", "Vec<K>", expression);
        assert_eq!(found, [format!("{ROOT}#K/go")], "{expression}");
    }
    let found = item_calls("", "Option<K>", "items.map(|item| item.go())");
    assert_eq!(found, [format!("{ROOT}#K/go")]);
    let body = "pub struct S { items: Vec<K> }\n\
                impl S { fn run(&self) { self.items.iter().for_each(|item| item.go()); } }";
    assert_eq!(calls(body, "item.go()"), [format!("{ROOT}#K/go")]);
    let body = "fn made() -> Vec<K> { loop {} }\n\
                pub fn run() { made().iter().for_each(|item| item.go()); }";
    assert_eq!(calls(body, "item.go()"), [format!("{ROOT}#K/go")]);
}

#[test]
fn a_closure_of_another_method_or_container_has_no_known_items() {
    let each = "items.iter().for_each(|item| item.go())";
    for (items, container, expression) in [
        // The items behind `map` are what its closure returns.
        (
            "",
            "Vec<K>",
            "items.iter().map(|k| J).for_each(|item| item.go())",
        ),
        (
            "",
            "Vec<K>",
            "items.iter().enumerate().for_each(|item| item.go())",
        ),
        ("", "Vec<K>", "items.for_each(|item| item.go())"),
        ("", "Vec<Option<K>>", each),
        ("", "std::rc::Rc<K>", each),
        ("pub struct Vec<T>(T);", "Vec<K>", each),
        ("use elsewhere::*;", "HashSet<K>", each),
        (
            "",
            "Vec<K>",
            "items.iter().for_each(|K { inner: item }| item.go())",
        ),
        // A trait of the project gives the method.
        (
            "pub trait Each { fn for_each(self); } impl<T> Each for T { fn for_each(self) {} }",
            "Vec<K>",
            each,
        ),
        (
            "mod own { pub trait Each { fn iter(&self); } impl<T> Each for T { fn iter(&self) {} } } use own::*;",
            "Vec<K>",
            each,
        ),
    ] {
        let found = item_calls(items, container, expression);
        assert!(found.is_empty(), "{items} {container} {expression}");
    }
}

#[test]
fn a_glob_of_a_module_gives_only_the_traits_that_module_names() {
    let own = "pub trait Each { fn for_each(self); } impl<T> Each for T { fn for_each(self) {} }";
    let taken = |imports: &str, glob: &str| {
        let library = format!(
            "mod own; {imports} pub struct K; impl K {{ pub fn go(&self) {{}} }}\n\
             mod tests {{ {glob} pub fn run(items: Vec<K>) {{\n\
             items.iter().for_each(|item| item.go()); }} }}"
        );
        let sources = [("src/lib.rs", library.as_str()), ("src/own.rs", own)];
        let [found, _] = after_an_edit(&sources, &sources, "item.go()");
        found.len()
    };
    assert_eq!(taken("", "use super::*;"), 1);
    assert_eq!(taken("use std::fmt::Debug;", "use super::*;"), 1);
    let through = "use super::K; use super::more::*;";
    assert_eq!(taken("mod more { pub use super::*; }", through), 1);
    for imports in ["use own::Each;", "use own::Each as _;", "use own::*;"] {
        assert_eq!(taken(imports, "use super::*;"), 0, "{imports}");
    }
    assert_eq!(taken("mod more { pub use super::own::Each; }", through), 0);
}

#[test]
fn a_glob_of_a_module_leaves_the_names_of_the_prelude_it_does_not_give() {
    let taken = |imports: &str| {
        let body = format!(
            "{imports} mod tests {{ use super::*; fn g() -> Option<K> {{ None }}\n\
             pub fn run() -> Option<()> {{ g()?.go(); None }} }}"
        );
        calls(&body, "g()?.go()").len()
    };
    assert_eq!([taken(""), taken("use std::fmt::Debug;")], [1, 1]);
    for imports in [
        "use elsewhere::Option;",
        "use elsewhere::Own as Option;",
        "use elsewhere::*;",
    ] {
        assert_eq!(taken(imports), 0, "{imports}");
    }
}

#[test]
fn invisible_methods_do_not_exhaust_the_visible_traits_of_an_iterator() {
    use std::fmt::Write as _;
    let mut traits = String::from("mod other {\n");
    for n in 0..80 {
        writeln!(
            traits,
            "pub trait Each{n} {{ fn for_each(self); }}
             impl<T> Each{n} for T {{ fn for_each(self) {{}} }}"
        )
        .expect("blanket trait");
    }
    traits.push_str("}\n");
    let chain = "items.iter().for_each(|item| item.go());";
    let expression = format!("{chain} {{ use other::Each0; {chain} }} {chain}");
    let found = item_calls(&traits, "Vec<K>", &expression);
    assert_eq!(found, [format!("{ROOT}#K/go"), format!("{ROOT}#K/go")]);
}

#[test]
fn iterator_replay_reads_only_the_methods_of_the_chain() {
    use super::{parse_sources, resolve_rust_shared};
    use crate::static_resolution::replay::{
        changed_rows::ChangedRows,
        lookups::{Key, TableName},
    };
    let body = "items.iter().for_each(|item| item.go());".repeat(12);
    let source = format!(
        "pub struct K; impl K {{ pub fn go(&self) {{}} }}
         pub fn run(items: Vec<K>) {{ {body} }}"
    );
    let parsed = parse_sources(&[("src/lib.rs", &source)]);
    let (_, result) = resolve_rust_shared(
        &[("src/lib.rs", std::sync::Arc::new(source))],
        &parsed,
        (
            "Cargo.toml",
            "[package]\nname='fixture'\nversion='0.1.0'\nedition='2021'\n",
        ),
        None,
    );
    assert_eq!(
        super::calls(&result, "src/lib.rs")
            .filter(|edge| super::target(edge).ends_with("#K/go"))
            .count(),
        12
    );
    let replay = result.replay.expect("iterator reader");
    let reached = |member: &str| {
        let mut rows = ChangedRows::default();
        let key = [member, "fixture", "fixture", "Each"].map(str::to_owned);
        rows.state_cells(
            TableName::AdditionalTraits,
            Key::Path(key.to_vec()),
            None,
            Some(Box::default()),
        );
        !replay.askers.of_rows(&rows, |_, _| None).is_empty()
    };
    assert!(reached("iter"));
    assert!(reached("for_each"));
    assert!(!reached("map"));
}

#[test]
fn changing_cfg_on_an_iterator_implementation_reopens_its_callers() {
    let library = "mod own; use own::Each; pub struct K; impl K { pub fn go(&self) {} }\n\
                   pub fn run(items: Vec<K>) { items.iter().for_each(|item| item.go()); }";
    let sources = |own| [("src/lib.rs", library), ("src/own.rs", own)];
    let [first, second] = after_an_edit(
        &sources(
            "pub trait Each { fn for_each(self); } #[cfg(test)] impl<T> Each for T { fn for_each(self) {} }",
        ),
        &sources(
            "pub trait Each { fn for_each(self); } impl<T> Each for T { fn for_each(self) {} }",
        ),
        "item.go()",
    );
    assert_eq!(first, [format!("{ROOT}#K/go")]);
    assert!(second.is_empty());
}

#[test]
fn a_method_added_to_a_trait_in_scope_asks_again_for_the_closures() {
    let library = "mod own; use own::Each; pub struct K; impl K { pub fn go(&self) {} }\n\
                   pub fn run(items: Vec<K>) { items.iter().for_each(|item| item.go()); }";
    let sources = |own| [("src/lib.rs", library), ("src/own.rs", own)];
    let [first, second] = after_an_edit(
        &sources("pub trait Each { fn each(self); } impl<T> Each for T { fn each(self) {} }"),
        &sources(
            "pub trait Each { fn each(self); fn for_each(self); } impl<T> Each for T { fn each(self) {} fn for_each(self) {} }",
        ),
        "item.go()",
    );
    assert_eq!(first, [format!("{ROOT}#K/go")]);
    assert!(second.is_empty());
}

#[test]
fn a_trait_in_scope_under_another_name_gives_its_methods() {
    let library = "mod own; mod names; use names::Other; pub struct K;\n\
                   impl K { pub fn go(&self) {} }\n\
                   pub fn run(items: Vec<K>) { items.iter().for_each(|item| item.go()); }";
    let names = "pub use crate::own::Each as Other;";
    let sources = |own| {
        [
            ("src/lib.rs", library),
            ("src/names.rs", names),
            ("src/own.rs", own),
        ]
    };
    let [first, second] = after_an_edit(
        &sources("pub trait Each { fn each(self); } impl<T> Each for T { fn each(self) {} }"),
        &sources(
            "pub trait Each { fn each(self); fn for_each(self); } impl<T> Each for T { fn each(self) {} fn for_each(self) {} }",
        ),
        "item.go()",
    );
    assert_eq!(first, [format!("{ROOT}#K/go")]);
    assert!(second.is_empty());
}

#[test]
fn a_sibling_or_inactive_trait_does_not_change_standard_iterator_items() {
    for items in [
        "mod other { pub trait Each { fn for_each(self); } }",
        "#[cfg(any())] pub trait Each { fn for_each(self); }",
        "pub trait Each { fn for_each(self); }",
    ] {
        assert_eq!(
            item_calls(items, "Vec<K>", "items.iter().for_each(|item| item.go())"),
            [format!("{ROOT}#K/go")]
        );
    }
}

#[test]
fn unknown_item_references_cannot_choose_between_value_and_reference_methods() {
    for (container, expression) in [
        ("Vec<K>", "items.iter().for_each(|item| item.go())"),
        ("Option<&K>", "items.map(|item| item.go())"),
    ] {
        let source = format!(
            "pub struct K; impl K {{ pub fn go(self) {{}} }}
            pub trait Read {{ fn go(self); }} impl Read for &K {{ fn go(self) {{}} }}
            pub fn run(items: {container}) {{ {expression}; }}"
        );
        let found = super::resolution(
            "rust",
            &[("src/lib.rs", source.as_str())],
            &[(
                "Cargo.toml",
                "[package]\nname='fixture'\nversion='0.1.0'\nedition='2021'\n",
            )],
        );
        let calls = found
            .occurrences
            .iter()
            .filter(|row| {
                row.role == rift_core::ReferenceRole::Call
                    && super::source_of(row, &source) == "item.go()"
            })
            .count();
        assert_eq!(calls, 0, "{source}");
    }
}
