use std::fmt::Write as _;

use super::{
    PRIMARY_VISITED, ReferenceRole, StaticResolution, calls, resolution_by, source_of, target,
};
use crate::static_resolution::resolve_reusing;

fn once(sources: &[(&str, &str)]) -> StaticResolution {
    let run = |room| {
        PRIMARY_VISITED.set(0);
        let result = resolution_by(
            "rust",
            sources,
            &[(
                "Cargo.toml",
                "[package]\nname='fixture'\nversion='0.1.0'\n[features]\ndefault=['on']\non=[]\noff=[]\n",
            )],
            &|graph, documents, input| {
                let input = input.with_retained_bytes_max(room);
                resolve_reusing(graph, documents, &[], &input, None)
            },
        );
        assert_eq!(PRIMARY_VISITED.get(), sources.len(), "replay room {room:?}");
        result
    };
    let ordinary = run(None);
    let no_replay = run(Some(0));
    assert!(ordinary.occurrences.iter().eq(no_replay.occurrences.iter()));
    assert_eq!(ordinary.omitted, no_replay.omitted);
    assert_eq!(ordinary.unresolved_sites, no_replay.unresolved_sites);
    ordinary
}

#[test]
fn rust_conditional_visits_each_source_once() {
    for flags in [2, 3] {
        let modules = 1 << flags;
        let mut root = String::from("#[cfg(g)] pub fn leaf() {}\n");
        for mask in 0..modules {
            let mut gate = String::from("g");
            for bit in 0..flags {
                if mask & (1 << bit) == 0 {
                    write!(gate, ", not(x{bit})").expect("negative guard");
                } else {
                    write!(gate, ", x{bit}").expect("positive guard");
                }
            }
            writeln!(root, "#[cfg(all({gate}))] fn item{mask}() {{ leaf(); }}").expect("guard");
        }
        let paths = (0..modules)
            .map(|i| {
                writeln!(root, "mod other{i};").expect("module");
                format!("src/other{i}.rs")
            })
            .collect::<Vec<_>>();
        let mut sources = vec![("src/lib.rs", root.as_str())];
        sources.extend(
            paths
                .iter()
                .map(|path| (path.as_str(), "#[cfg(g)] fn local() { crate::leaf(); }")),
        );
        let result = once(&sources);
        assert_eq!(calls(&result, "src/lib.rs").count(), modules);
        for path in &paths {
            assert_eq!(calls(&result, path).count(), 1);
        }
    }
}

#[test]
fn rust_conditional_import_in_a_disabled_file_keeps_project_edges() {
    let root = r#"
        #[cfg(feature="off")] mod hidden;
        pub fn leaf() {}
        pub fn run() { leaf(); hidden::leaf(); }
    "#;
    let hidden = "pub use crate::leaf; pub fn run() { leaf(); }";
    let script = "function load() {} export function run() { load(); }";
    let result = once(&[
        ("src/lib.rs", root),
        ("src/hidden.rs", hidden),
        ("src/main.ts", script),
    ]);
    // The disabled module can use its binding, but cannot export it to this build.
    for (path, text, call) in [
        ("src/lib.rs", root, "leaf()"),
        ("src/hidden.rs", hidden, "leaf()"),
        ("src/main.ts", script, "load()"),
    ] {
        let found = calls(&result, path)
            .map(|row| source_of(row, text))
            .collect::<Vec<_>>();
        assert_eq!(found, [call], "{path}");
    }
}

#[test]
fn rust_conditional_feature_keeps_calls_in_normal_and_test_modules() {
    let root = "
        #[cfg(not(test))] mod normal;
        #[cfg(test)] mod checks;
        pub fn leaf() {}
        pub fn other() {}
    ";
    let normal = r#"
        #[cfg(any(test, feature="off"))] fn run() { crate::leaf(); }
        #[cfg(test)] fn check() { crate::other(); }
        #[cfg(all(test, feature="off"))] fn gated() { crate::other(); }
    "#;
    let checks = r#"
        #[cfg(any(not(test), feature="off"))] fn run() { crate::leaf(); }
        #[cfg(not(test))] fn ordinary() { crate::other(); }
        #[cfg(all(not(test), feature="off"))] fn gated() { crate::other(); }
    "#;
    let result = once(&[
        ("src/lib.rs", root),
        ("src/normal.rs", normal),
        ("src/checks.rs", checks),
    ]);
    for (path, text) in [("src/normal.rs", normal), ("src/checks.rs", checks)] {
        let found = calls(&result, path)
            .map(|row| (source_of(row, text), target(row)))
            .collect::<Vec<_>>();
        assert_eq!(
            found,
            [("crate::leaf()", "rift://symbol/rust/fixture#leaf")],
            "{path}"
        );
    }
}

#[test]
fn rust_conditional_gated_body_selects_its_physical_definition() {
    let source = "#[cfg(x)] fn f(){} #[cfg(y)] fn f(){} #[cfg(x)] fn gated(){f();} fn plain(){f()}";
    let result = once(&[("src/lib.rs", source)]);
    let found = calls(&result, "src/lib.rs").collect::<Vec<_>>();
    assert_eq!(found.len(), 1);
    let binding = found[0].target_binding.as_ref().expect("definition");
    assert!(binding.range().start() < source.find("cfg(y)").expect("alternative") as u64);
    assert_eq!(
        found[0].binding.range().start(),
        source.find("f();").expect("guarded call") as u64
    );
}

#[test]
fn rust_conditional_nested_bodies_reach_outer_items_and_fields() {
    let source = r#"
        #[cfg(feature="off")] mod hidden {
            pub struct Item { pub value: u8 }
            pub fn leaf() {}
            impl Item {
                pub fn get(&self) -> u8 { self.value }
            }
            #[cfg(other)] pub fn nested(value: Item) { leaf(); value.get(); }
        }
        fn outside() { hidden::leaf(); }
    "#;
    let result = once(&[("src/lib.rs", source)]);
    let mut found = calls(&result, "src/lib.rs")
        .map(|row| source_of(row, source))
        .collect::<Vec<_>>();
    found.sort_unstable();
    assert_eq!(found, ["leaf()", "value.get()"]);
    assert!(
        result
            .occurrences
            .iter()
            .any(|row| { row.role == ReferenceRole::Read && target(row).ends_with("#Item/value") })
    );
}

#[test]
fn rust_conditional_edit_reconsiders_a_cross_file_guard() {
    let sources = |api| {
        [
            ("src/lib.rs", "pub mod api; mod consumer;"),
            (
                "src/consumer.rs",
                "#[cfg(x)] fn run() { crate::api::leaf(); }",
            ),
            ("src/api.rs", api),
        ]
    };
    let same = sources("#[cfg(x)] pub fn leaf() {}");
    let other = sources("#[cfg(y)] pub fn leaf() {}");
    for (before, after, count) in [(&same, &other, 0), (&other, &same, 1)] {
        let _ = super::rust_read_values::after_an_edit(before, after, "crate::api::leaf()");
        assert_eq!(calls(&once(after), "src/consumer.rs").count(), count);
    }
}

#[test]
fn rust_conditional_configured_caller_keeps_the_selected_target() {
    let source = r#"
        #[cfg(feature="on")] pub fn active() {}
        #[cfg(not(feature="on"))] pub fn active() {}
        #[cfg(x)] pub fn other() {}
        #[cfg(not(x))] pub fn other() {}
        fn caller() { active(); other(); }
    "#;
    let result = once(&[("src/lib.rs", source)]);
    let found = calls(&result, "src/lib.rs").collect::<Vec<_>>();
    assert_eq!(found.len(), 1);
    assert_eq!(source_of(found[0], source), "active()");
    let declaration = found[0].target_binding.as_ref().expect("selected");
    assert!(declaration.range().start() < source.find("not(").expect("other build") as u64);
}

#[test]
fn rust_conditional_disabled_branch_uses_its_own_helper() {
    let source = r#"
        #[cfg(feature="on")] fn leaf() {}
        #[cfg(not(feature="on"))] fn leaf() {}
        #[cfg(not(feature="on"))] fn hidden() { leaf(); }
        fn selected() { leaf(); }
        #[cfg(feature="off")] fn undecided() { leaf(); }
    "#;
    let result = once(&[("src/lib.rs", source)]);
    let divider = source.find("not(").expect("other build") as u64;
    let selected = source.find("fn selected").expect("ordinary caller") as u64;
    let mut pairs = calls(&result, "src/lib.rs")
        .map(|call| {
            let target = call.target_binding.as_ref().expect("physical definition");
            (
                call.binding.range().start() > selected,
                target.range().start() < divider,
            )
        })
        .collect::<Vec<_>>();
    pairs.sort_unstable();
    assert_eq!(pairs, [(false, false), (true, true)]);
}

#[test]
fn rust_conditional_unrelated_callers_keep_the_same_missing_paths_without_replay() {
    use rift_protocol::read::EdgeKind;

    let mut root = String::from("pub fn helper() {}\n");
    for i in 0..10 {
        writeln!(root, "#[cfg(mode{i})] fn optional{i}() {{ helper(); }}").expect("guard");
    }
    let modules = (0..12)
        .map(|i| {
            writeln!(root, "mod other{i};").expect("module");
            let mut body = String::from("fn walk() { crate::helper();");
            for j in 0..64 {
                write!(body, "crate::absent{i}::missing{j}();").expect("missing path");
            }
            body.push('}');
            (format!("src/other{i}.rs"), body)
        })
        .collect::<Vec<_>>();
    let mut sources = vec![("src/lib.rs", root.as_str())];
    sources.extend(
        modules
            .iter()
            .map(|(path, body)| (path.as_str(), body.as_str())),
    );
    let result = once(&sources);
    assert_eq!(calls(&result, "src/lib.rs").count(), 10);
    for (path, _) in &modules {
        assert_eq!(calls(&result, path).count(), 1);
    }
    assert_eq!(result.omitted.get(&EdgeKind::Calls), Some(&(12 * 64)));
}
