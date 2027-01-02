//! Literal property accesses share dotted access roles.

use super::{resolution, source_of, target};
use crate::static_resolution::StaticResolution;
use rift_core::ReferenceRole;

/// Each occurrence written in `path`, as its source text, its role and its target.
fn written<'source>(
    result: &StaticResolution,
    path: &str,
    source: &'source str,
) -> Vec<(&'source str, ReferenceRole, String)> {
    let unit = format!("rift://source?namespace=local&path={path}");
    result
        .occurrences
        .iter()
        .filter(|occurrence| occurrence.binding.unit().to_string() == unit)
        .map(|occurrence| {
            (
                source_of(occurrence, source),
                occurrence.role,
                target(occurrence).to_owned(),
            )
        })
        .collect()
}

/// The target of the one call written as `text`, if it resolved.
fn call_target(found: &[(&str, ReferenceRole, String)], text: &str) -> Option<String> {
    let mut calls = found
        .iter()
        .filter(|(written, role, _)| *written == text && *role == ReferenceRole::Call);
    let first = calls.next().map(|(_, _, target)| target.clone());
    assert!(calls.next().is_none(), "{text} resolved twice: {found:?}");
    first
}

#[test]
fn literal_bracket_keys_keep_dotted_read_and_write_roles() {
    for (language, path, parameter) in [
        ("javascript", "main.mjs", ""),
        ("typescript", "main.ts", ": Options"),
    ] {
        let interface = if language == "typescript" {
            "interface Options { 'dry-run': boolean; size: number; }"
        } else {
            ""
        };
        let source = format!(
            "{interface}
            const STATUS = {{ 404: 'gone' }};
            const options = {{ 'dry-run': false, size: 1 }};
            export function read() {{
                options['dry-run']; options?.['dry-run']; options.size;
                STATUS[404]; STATUS?.[404];
                options['dry-run'] = true; STATUS[404] = 'new';
            }}
            export function typed(value{parameter}) {{ value['dry-run']; }}"
        );
        let result = resolution(language, &[(path, &source)], &[]);
        let found = written(&result, path, &source);
        for (text, role, suffix) in [
            (
                "options['dry-run']",
                ReferenceRole::Read,
                "#options/dry-run",
            ),
            (
                "options?.['dry-run']",
                ReferenceRole::Read,
                "#options/dry-run",
            ),
            ("STATUS[404]", ReferenceRole::Read, "#STATUS/404"),
            ("STATUS?.[404]", ReferenceRole::Read, "#STATUS/404"),
            (
                "options['dry-run']",
                ReferenceRole::Write,
                "#options/dry-run",
            ),
            ("STATUS[404]", ReferenceRole::Write, "#STATUS/404"),
        ] {
            assert!(
                found.iter().any(|(site, kind, target)| *site == text
                    && *kind == role
                    && target.ends_with(suffix)),
                "{language} {text} {role:?}: {found:?}"
            );
        }
        if language == "typescript" {
            assert!(
                found
                    .iter()
                    .any(|(site, role, target)| *site == "value['dry-run']"
                        && *role == ReferenceRole::Read
                        && target.ends_with("#Options/dry-run")),
                "{found:?}"
            );
        }
    }
}

#[test]
fn dynamic_bracket_keys_keep_no_named_member_and_array_indices_keep_their_type() {
    for (language, path) in [("javascript", "main.mjs"), ("typescript", "main.ts")] {
        let items = if language == "typescript" {
            "const items: Item[] = [new Item()];"
        } else {
            "/** @type {Item[]} */ const items = [new Item()];"
        };
        let source = format!(
            "class Item {{ go() {{}} }}
            const options = {{ x: 1, run() {{}} }}; const key = 'x'; {items}
            export function read() {{ options[key]; options[`x${{key}}`]; options[key]();
                options['x\\x2eother']; items[0].go(); }}"
        );
        let result = resolution(language, &[(path, &source)], &[]);
        let found = written(&result, path, &source);
        assert_eq!(
            call_target(&found, "items[0].go()").as_deref(),
            Some(format!("rift://symbol/{language}/main#Item/go").as_str()),
            "{found:?}"
        );
        for text in [
            "options[key]",
            "options[`x${key}`]",
            "options[key]()",
            "options['x\\x2eother']",
        ] {
            assert!(!found.iter().any(|(site, _, _)| *site == text), "{found:?}");
        }
    }
}

#[test]
fn a_method_called_by_a_literal_key_is_the_method_called_with_a_dot() {
    for (language, path) in [("javascript", "main.mjs"), ("typescript", "main.ts")] {
        let source = "class Item { go() {} 'run-all'() {} }
            const jobs = { run() {}, 'dry-run'() {}, 404() {} }; const item = new Item();
            export function read() { jobs.run(); jobs['run'](); jobs?.['run']();
                jobs['dry-run'](); jobs[404](); item['go'](); item['run-all'](); }";
        let result = resolution(language, &[(path, source)], &[]);
        let found = written(&result, path, source);
        for (text, name) in [
            ("jobs.run()", "jobs/run"),
            ("jobs['run']()", "jobs/run"),
            ("jobs?.['run']()", "jobs/run"),
            ("jobs['dry-run']()", "jobs/dry-run"),
            ("jobs[404]()", "jobs/404"),
            ("item['go']()", "Item/go"),
            ("item['run-all']()", "Item/run-all"),
        ] {
            assert_eq!(
                call_target(&found, text).as_deref(),
                Some(format!("rift://symbol/{language}/main#{name}").as_str()),
                "{language} {text}: {found:?}"
            );
        }
        let callers = super::calls(&result, path)
            .filter(|call| !target(call).ends_with("#Item"))
            .map(|call| call.edge_from.as_ref().map(ToString::to_string))
            .collect::<Vec<_>>();
        let read = format!("rift://symbol/{language}/main#read");
        assert_eq!(callers, vec![Some(read); 7], "{language}");
    }
}

#[test]
fn literal_calls_use_the_same_narrowed_receiver_as_dot_calls() {
    let source = r#"class Base { pulse() {} } class Bus extends Base { pulse() {} }
        const x: Base = new Bus();
        if (x instanceof Bus) { x.pulse(); x['pulse'](); x['pu\x6cse'](); }
        x["pulse"]();"#;
    let result = resolution("typescript", &[("main.ts", source)], &[]);
    let found = written(&result, "main.ts", source);
    for site in ["x.pulse()", "x['pulse']()", r"x['pu\x6cse']()"] {
        assert_eq!(
            call_target(&found, site).as_deref(),
            Some("rift://symbol/typescript/main#Bus/pulse"),
            "{site}: {found:?}"
        );
    }
    assert_eq!(
        call_target(&found, r#"x["pulse"]()"#).as_deref(),
        Some("rift://symbol/typescript/main#Base/pulse"),
        "{found:?}"
    );
}

#[test]
fn member_writes_and_calls_share_decoded_keys() {
    for key in ["'404'", "0x194", r"'4\x304'"] {
        let source = format!(
            "const jobs = {{ 404() {{}}, '0x194'() {{}} }};
             function replacement() {{}}
             jobs[{key}] = replacement;
             export function run() {{ jobs[404](); jobs['0x194'](); }}"
        );
        let result = resolution("javascript", &[("main.mjs", &source)], &[]);
        let found = written(&result, "main.mjs", &source);
        assert!(
            call_target(&found, "jobs[404]()").is_none(),
            "{key}: {found:?}"
        );
        assert_eq!(
            call_target(&found, "jobs['0x194']()").as_deref(),
            Some("rift://symbol/javascript/main#jobs/0x194"),
            "{key}: {found:?}"
        );
    }
}

#[test]
fn bracket_key_edits_replace_only_the_written_target() {
    use super::{parse_sources, resolution_from_parsed, resolve_unshared};
    let mut previous: Option<std::sync::Arc<crate::static_resolution::StaticReplay>> = None;
    for key in ["left", "right", "left"] {
        let source = format!(
            "export const options = {{ left: 1, right: 2 }};
            export function read() {{ return options['{key}']; }}"
        );
        let sources = [("main.ts", source.as_str())];
        let parsed = parse_sources(&sources);
        let mut cold =
            resolution_from_parsed("typescript", &sources, &[], &parsed, &resolve_unshared);
        let mut warm = resolution_from_parsed(
            "typescript",
            &sources,
            &[],
            &parsed,
            &|graph, documents, namespace| {
                crate::static_resolution::resolve_reusing(
                    graph,
                    documents,
                    &[],
                    namespace,
                    previous.as_deref(),
                )
            },
        );
        previous = warm.replay.take();
        cold.replay = None;
        assert_eq!(format!("{warm:?}"), format!("{cold:?}"));
        let found = written(&warm, "main.ts", &source);
        assert!(
            found
                .iter()
                .any(|(site, role, target)| *site == format!("options['{key}']")
                    && *role == ReferenceRole::Read
                    && target.ends_with(&format!("#options/{key}"))),
            "{found:?}"
        );
    }
}

#[test]
fn bracket_keys_stay_distinct_through_the_next_member() {
    let source = r#"const o = { x: { y: { z: 1 } }, '"x"': 2, 'x.y': { z: 3 } };
        const a = { STATUS: { 0x194: 'number', '0x194': 'string' } };
        export function read() {
            o['x']; o['"x"']; o['x.y'].z; o.x.y.z;
            a.STATUS[0x194]; a.STATUS[404]; a.STATUS['0x194'];
        }"#;
    let result = resolution("typescript", &[("main.ts", source)], &[]);
    let found = written(&result, "main.ts", source);
    for (site, suffix) in [
        ("o['x']", "#o/x"),
        (r#"o['"x"']"#, "#o/%22x%22"),
        ("o['x.y'].z", "#o/x.y/z"),
        ("o.x.y.z", "#o/x/y/z"),
        ("a.STATUS[0x194]", "#a/STATUS/404"),
        ("a.STATUS[404]", "#a/STATUS/404"),
        ("a.STATUS['0x194']", "#a/STATUS/0x194"),
    ] {
        let targets = found
            .iter()
            .filter(|(text, role, _)| *text == site && *role == ReferenceRole::Read)
            .map(|(_, _, target)| target.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            targets,
            [format!("rift://symbol/typescript/main{suffix}")],
            "{site}: {found:?}"
        );
    }
}
