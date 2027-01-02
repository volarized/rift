//! Calls through fixed import namespaces and their local bindings.
use super::{calls, parse_sources, resolution, resolution_from_parsed, resolve_unshared, target};

#[test]
fn fixed_import_namespaces_supply_only_unchanged_bindings() {
    for (language, extension) in [("typescript", "ts"), ("javascript", "js")] {
        let path = format!("main.{extension}");
        let module = format!("k.{extension}");
        let source = "export async function a() { const m = await import('./k.js'); m.free(); }
            export async function b() { const { free: run, default: main } = await import('./k.js'); run(); main(); }
            export function c() { return import('./k.js').then(m => m.free()); }
            export function d() { return import('./k.js').then(({ free: run }) => run()); }
            export async function e() { (await import('./k.js')).free(); }
            export async function f() { const { free } = await import(`./k.js`); free(); }
            export function g() { return import('./k.js').then(({ free }) => free()); }
            export async function h() { const m = await import('./k.js'); m.default(); }
            export async function computed(path) { const m = await import(path); m.free(); }
            export async function template(path) { const m = await import(`./${path}`); m.free(); }
            export async function written() { let m = await import('./k.js'); m = {}; m.free(); }
            export function unrelated(p) { return p.then(m => m.free()); }
            export function reassigned() { return import('./k.js').then(m => { m = {}; m.free(); }); }
            export function chained() { return import('./k.js').then(x => x).then(m => m.free()); }";
        let component = "export function free() {} export default function main() {}";
        let result = resolution(
            language,
            &[(&path, source), (&module, component)],
            &[("package.json", r#"{"type":"module"}"#)],
        );
        let found = calls(&result, &path)
            .filter(|edge| {
                let name = target(edge);
                name.ends_with("/k#free") || name.ends_with("/k#main")
            })
            .collect::<Vec<_>>();
        assert_eq!(found.len(), 9, "{language}: {found:?}");
        for (edge, owner) in found
            .iter()
            .zip(["a", "b", "b", "c", "d", "e", "f", "g", "h"])
        {
            assert!(
                edge.edge_from
                    .as_ref()
                    .expect("caller")
                    .as_str()
                    .ends_with(&format!("#{owner}")),
                "{edge:?}"
            );
        }
    }
}

#[test]
fn edited_import_exports_and_local_specifiers_equal_cold_answers() {
    let mut previous: Option<std::sync::Arc<crate::static_resolution::StaticReplay>> = None;
    for (module, suffix, imported) in [
        ("export function free() {}", "#free", "k"),
        (
            "function replacement() {} export { replacement as free };",
            "#replacement",
            "k",
        ),
        ("export function free() {}", "#free", "other"),
        ("export function free() {}", "#free", "k"),
    ] {
        let source = format!(
            "export async function a() {{ const m = await import('./{imported}.js'); m.free(); }}"
        );
        let sources = [
            ("k.ts", module),
            ("other.ts", module),
            ("main.ts", source.as_str()),
        ];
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
        let found = calls(&warm, "main.ts")
            .map(target)
            .filter(|name| name.ends_with(suffix))
            .collect::<Vec<_>>();
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].ends_with(&format!("/{imported}{suffix}")),
            "{found:?}"
        );
    }
}
