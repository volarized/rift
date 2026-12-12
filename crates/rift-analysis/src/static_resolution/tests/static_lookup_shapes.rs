//! Lookup bounds and member contributions shared by every language's static pass.

use std::fmt::Write as _;

use super::{WORK_MAX, calls, resolution, source_of, target, target_path_ends_with};

#[test]
fn a_lexical_alias_chain_resolves_only_within_the_lookup_depth() {
    let mut source = String::from("function leaf() {}\nconst alias0 = leaf;\n");
    for index in 1..20 {
        writeln!(source, "const alias{index} = alias{};", index - 1)
            .expect("a string accepts formatted text");
    }
    source.push_str("export function run() { alias3(); alias19(); }\n");
    let result = resolution("javascript", &[("main.mjs", &source)], &[], WORK_MAX);
    let found = calls(&result, "main.mjs")
        .map(|call| (source_of(call, &source), call))
        .collect::<Vec<_>>();
    assert!(
        found
            .iter()
            .any(|(site, call)| *site == "alias3()" && target_path_ends_with(call, &["leaf"])),
        "{found:?}"
    );
    // Twenty aliases exceed the sixteen nested lookups one alias call may follow.
    assert!(
        !found.iter().any(|(site, _)| *site == "alias19()"),
        "{found:?}"
    );
}

#[test]
fn a_computed_member_write_with_a_nested_subscript_keeps_the_declared_method() {
    for (write, resolved) in [
        ("Widget.prototype[slots[names[0]]] = function () {};", true),
        ("Widget.prototype[\"render\"] = function () {};", false),
    ] {
        let source = format!(
            "export class Widget {{ render(): void {{}} }}\n\
             const names = [0];\nconst slots = [\"a\"];\n{write}\n\
             export function run(widget: Widget) {{ widget.render(); }}\n"
        );
        let result = resolution("typescript", &[("main.ts", &source)], &[], WORK_MAX);
        assert_eq!(
            calls(&result, "main.ts").any(|call| source_of(call, &source) == "widget.render()"
                && target_path_ends_with(call, &["Widget", "render"])),
            resolved,
            "{write}"
        );
    }
}

#[test]
fn a_name_bound_in_many_scopes_skips_a_later_binding_of_the_calling_scope() {
    let mut source = String::from("fn helper() -> u8 { 0 }\n");
    for index in 0..20 {
        writeln!(
            source,
            "fn bind{index}() -> u8 {{ let helper = {index}; helper }}"
        )
        .expect("a string accepts formatted text");
    }
    source
        .push_str("pub fn run() -> u8 { let first = helper(); let helper = 1; first + helper }\n");
    let result = resolution(
        "rust",
        &[("src/lib.rs", &source)],
        &[("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")],
        WORK_MAX,
    );
    assert!(!result.exhausted);
    let found = calls(&result, "src/lib.rs")
        .filter(|call| source_of(call, &source) == "helper()")
        .map(target)
        .collect::<Vec<_>>();
    // The `let` after the call is not yet bound there, so the module function answers.
    assert_eq!(found, ["rift://symbol/local/~/rust/fixture#helper"]);
}
