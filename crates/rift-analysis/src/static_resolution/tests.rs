#[test]
fn workspace_javascript_initializer_calls_keep_their_execution_owners() {
    let source = concat!(
        "function load() {}\n",
        "export const direct = load();\n",
        "export const object = { property: load() };\n",
        "load();\n",
        "export class Holder { field = load(); }\n",
        "export const later = () => load();\n",
    );
    for (language, path) in [("javascript", "main.mjs"), ("typescript", "main.ts")] {
        let result = resolution(language, &[(path, source)], &[], WORK_MAX);
        let mut found = calls(&result, path).collect::<Vec<_>>();
        found.sort_unstable_by_key(|edge| edge.binding.range().start());
        assert_eq!(found.len(), 5, "{language}: {found:?}");
        let sites = source.match_indices("load()").skip(1);
        for ((edge, (start, _)), suffix) in
            found
                .into_iter()
                .zip(sites)
                .zip(["", "", "", "#Holder/field", "#later"])
        {
            assert_eq!(
                edge.binding.range().start(),
                u64::try_from(start).expect("offset")
            );
            assert_eq!(source_of(edge, source), "load()");
            assert!(
                target_path_ends_with(edge, &["load"]),
                "{language}: {edge:?}"
            );
            let owner = edge.edge_from.as_ref().expect("caller");
            assert!(
                owner.as_str().ends_with(&format!("@file/{path}{suffix}")),
                "{language}: {owner}"
            );
        }
    }
}

const KEYOF_REMAINDER_DECLARATION: &str = concat!(
    "export interface Plain { safe: number; }\n",
    "export type Earlier = Plain[\"safe\"];\n",
    "export interface Routes { one: { response: number }; two: { response: string }; }\n",
    "export type Guard<R> = R extends keyof Routes ? Routes[R][\"response\"] : never;\n",
    "export type Result<R extends keyof Routes> = Routes[R][\"response\"];\n",
);

#[test]
fn keyof_member_expansion_spends_work_after_earlier_declaration_selectors() {
    let collect = |budget| {
        resolution_by(
            "typescript",
            &[("index.d.ts", KEYOF_REMAINDER_DECLARATION)],
            &[],
            WORK_MAX,
            &|graph, documents, namespace, work_max| {
                let mut indexing = super::Work::new(work_max);
                let index = super::Index::new(graph, (documents, &[]), namespace, &mut indexing)
                    .expect("complete test index");
                let mut work = super::Work::new(budget);
                let mut result = super::StaticResolution::default();
                let keyof = index.resolve_typescript_property_selectors(&mut work, &mut result);
                index.resolve_keyof_members(keyof, &mut work, &mut result);
                result.exhausted = work.exhausted;
                result
            },
        )
    };
    let full = collect(WORK_MAX);
    assert_eq!(full.typescript_keyof_member_start, Some(1));
    assert_eq!(full.typescript_conditional_keyof_member_start, Some(3));
    assert_eq!(full.occurrences.len(), 5);
    let first_budget = |row_count| {
        let mut lower = 0;
        let mut upper = WORK_MAX;
        while upper - lower > 1 {
            let middle = lower + (upper - lower) / 2;
            if collect(middle).occurrences.len() < row_count {
                lower = middle;
            } else {
                upper = middle;
            }
        }
        upper
    };
    let bounded = collect(first_budget(1));
    assert!(bounded.exhausted);
    assert_eq!(bounded.typescript_keyof_member_start, None);
    assert_eq!(bounded.occurrences.len(), 1);
    assert_eq!(
        target(&bounded.occurrences[0]),
        target(&full.occurrences[0])
    );
    assert_eq!(
        bounded.occurrences[0].binding.range(),
        full.occurrences[0].binding.range(),
    );
    let parameter_only = collect(first_budget(3));
    assert!(parameter_only.exhausted);
    assert_eq!(parameter_only.typescript_keyof_member_start, Some(1));
    assert_eq!(
        parameter_only.typescript_conditional_keyof_member_start,
        None
    );
    let edge = |row: &super::StaticOccurrence| (row.binding.range(), target(row).to_owned());
    assert_eq!(
        parameter_only
            .occurrences
            .iter()
            .map(edge)
            .collect::<Vec<_>>(),
        full.occurrences
            .range(0..3)
            .iter()
            .map(edge)
            .collect::<Vec<_>>(),
    );
}

#[test]
fn keyof_member_expansion_uses_only_remaining_edge_capacity() {
    resolution_by(
        "typescript",
        &[("index.d.ts", KEYOF_REMAINDER_DECLARATION)],
        &[],
        WORK_MAX,
        &|graph, documents, namespace, work_max| {
            let complete = || resolve(graph, documents, &[], namespace, work_max);
            let earlier_only = || {
                let mut resolution = complete();
                let start = resolution
                    .typescript_keyof_member_start
                    .take()
                    .expect("late members");
                resolution.typescript_conditional_keyof_member_start.take();
                resolution.occurrences.truncate_tail_at(start);
                resolution
            };
            let incumbent = crate::edge::EdgeStore::build_resolving(
                graph,
                std::collections::BTreeMap::new(),
                WORK_MAX,
                earlier_only,
            )
            .0;
            let budget = incumbent.edges().count();
            assert!(incumbent.edges().any(|edge| {
                edge.kind() == rift_protocol::read::EdgeKind::References
                    && edge.to().as_str().ends_with("#Plain/safe")
            }));
            let expanded = crate::edge::EdgeStore::build_resolving(
                graph,
                std::collections::BTreeMap::new(),
                budget,
                complete,
            )
            .0;
            assert_eq!(
                expanded.edges().collect::<Vec<_>>(),
                incumbent.edges().collect::<Vec<_>>()
            );
            assert_eq!(expanded.dropped_edges(), 4);
            let without_condition = || {
                let mut resolution = complete();
                let start = resolution
                    .typescript_conditional_keyof_member_start
                    .take()
                    .expect("conditional members");
                resolution.occurrences.truncate_tail_at(start);
                resolution
            };
            let parameters = crate::edge::EdgeStore::build_resolving(
                graph,
                std::collections::BTreeMap::new(),
                WORK_MAX,
                without_condition,
            )
            .0;
            let bounded = crate::edge::EdgeStore::build_resolving(
                graph,
                std::collections::BTreeMap::new(),
                parameters.edges().count(),
                complete,
            )
            .0;
            assert_eq!(
                bounded.edges().collect::<Vec<_>>(),
                parameters.edges().collect::<Vec<_>>(),
            );
            assert_eq!(bounded.dropped_edges(), 2);
            StaticResolution::default()
        },
    );
}

#[test]
fn test_typescript_export_overloads_keep_one_checked_callable() {
    let source = "function leaf() {} export function run(value: string): void; export function run(value: number): void; export function run(value: unknown) { leaf(); }";
    let document = syntax("jobs.ts", source);
    assert_eq!(
        document
            .facts()
            .symbols()
            .iter()
            .filter(|symbol| symbol.name == "run")
            .count(),
        3
    );
    let result = resolution(
        "typescript",
        &[
            (
                "main.ts",
                "import { run } from './jobs.js'; export function root() { run(1); }",
            ),
            ("jobs.ts", source),
        ],
        &[],
        WORK_MAX,
    );
    let imported = calls(&result, "main.ts").collect::<Vec<_>>();
    assert_eq!(imported.len(), 1, "{result:?}");
    assert!(target(imported[0]).ends_with("@file/jobs.ts#run"));
    assert!(
        imported[0]
            .edge_from
            .as_ref()
            .expect("caller")
            .as_str()
            .ends_with("@file/main.ts#root")
    );
    assert_eq!(calls(&result, "jobs.ts").count(), 1);
}

#[test]
fn test_ecmascript_exported_duplicate_bodies_stay_ambiguous() {
    for (language, main, jobs) in [
        ("javascript", "main.mjs", "jobs.mjs"),
        ("typescript", "main.ts", "jobs.ts"),
    ] {
        let source =
            format!("import {{ run }} from './{jobs}'; export function root() {{ run(); }}");
        let result = resolution(
            language,
            &[
                (main, &source),
                (jobs, "export function run() {} export function run() {}"),
            ],
            &[],
            WORK_MAX,
        );
        assert_eq!(calls(&result, main).count(), 0, "{language}: {result:?}");
        if language == "typescript" {
            let result = resolution(
                language,
                &[
                    (main, &source),
                    (
                        jobs,
                        "export function run() {} export function run(value: string): void; export function run() {}",
                    ),
                ],
                &[],
                WORK_MAX,
            );
            assert_eq!(calls(&result, main).count(), 0, "{result:?}");
        }
    }
}

#[test]
fn test_commonjs_local_object_members_resolve_only_stable_callables() {
    for (change, expected) in [
        ("", 2),
        ("object.run = other;", 1),
        ("object[key] = other;", 1),
        ("object = other;", 1),
        ("[object] = values;", 1),
        ("ob\\u006aect = other;", 1),
        ("object.r\\u0075n = other;", 1),
        ("object.run = function() {};", 1),
        ("function change(object) { object.run = other; }", 2),
        ("other.run = unknown;", 2),
    ] {
        for initializer in ["{}", "Object.create(null)"] {
            let source = format!(
                "function leaf() {{}} var object = {initializer}; object /* assignment */ . run = function() {{ leaf(); }}; {change} object /* call */ . run();"
            );
            for (language, path) in [("javascript", "main.cjs"), ("typescript", "main.cts")] {
                let result = resolution(language, &[(path, &source)], &[], WORK_MAX);
                assert_eq!(
                    calls(&result, path).count(),
                    expected,
                    "{language}: {source}: {result:?}"
                );
            }
        }
    }
}

#[test]
fn test_commonjs_local_object_members_resolve_only_their_receiver_binding() {
    for source in [
        "var res = {}; res.clear = function clear() { const opts = { expires: 1 }; return opts.expires; }; res.set = function() { const opts = {}; opts.expires = 2; return opts; }; module.exports = res;",
        "function root(receiver) { receiver.clear = function() { const opts = { expires: 1 }; return opts.expires; }; receiver.set = function() { const opts = {}; opts.expires = 2; }; }",
    ] {
        for (language, path) in [("javascript", "main.cjs"), ("typescript", "main.cts")] {
            let result = resolution(language, &[(path, source)], &[], WORK_MAX);
            let accesses = result
                .occurrences
                .iter()
                .filter(|edge| {
                    matches!(edge.role, ReferenceRole::Read | ReferenceRole::Write)
                        && target_path_ends_with(edge, &["expires"])
                })
                .collect::<Vec<_>>();
            assert_eq!(accesses.len(), 1, "{language}: {source}: {accesses:?}");
            assert_eq!(accesses[0].role, ReferenceRole::Read);
            assert_eq!(source_of(accesses[0], source), "opts.expires");
        }
    }
}

#[test]
fn test_commonjs_prototype_methods_supply_callers_and_containment() {
    let source = "function leaf() {} function View() {} View.prototype.render = function render() { leaf(); render(); }; function Other() {} Other.prototype.lookup = function() { leaf(); };";
    for (language, path) in [("javascript", "main.cjs"), ("typescript", "main.cts")] {
        let result = resolution(language, &[(path, source)], &[], WORK_MAX);
        let body_calls = calls(&result, path).collect::<Vec<_>>();
        assert_eq!(body_calls.len(), 3, "{language}: {result:?}");
        assert!(
            body_calls[0]
                .edge_from
                .as_ref()
                .expect("method caller")
                .as_str()
                .ends_with("#View/render")
        );
        assert!(target_path_ends_with(body_calls[1], &["View", "render"]));
        assert!(
            body_calls[2]
                .edge_from
                .as_ref()
                .expect("method caller")
                .as_str()
                .ends_with("#Other/lookup")
        );
        let contains = result
            .occurrences
            .iter()
            .filter(|edge| {
                edge.edge_kind == Some(rift_protocol::read::EdgeKind::Contains)
                    && target_path_ends_with(edge, &["View", "render"])
            })
            .collect::<Vec<_>>();
        assert_eq!(contains.len(), 1);
        assert!(
            contains[0]
                .edge_from
                .as_ref()
                .expect("constructor owner")
                .as_str()
                .ends_with("#View")
        );
    }
}

#[test]
fn test_commonjs_module_require_imports_keep_file_and_lexical_binding_facts() {
    let source = "var other = require('./other.cjs'); var path = require('node:path'); function use() { return other; } function usePath() { return path; } module.exports = other;";
    for (language, path, other) in [
        ("javascript", "main.cjs", "other.cjs"),
        ("typescript", "main.cts", "other.cts"),
    ] {
        let document = syntax(path, source);
        let facts = document.facts().static_facts().expect("static facts");
        let binding = facts
            .bindings()
            .iter()
            .find(|binding| {
                &source[usize::try_from(binding.name.start).expect("start")
                    ..usize::try_from(binding.name.end).expect("end")]
                    == "other"
            })
            .expect("local binding");
        assert!(matches!(
            binding.kind,
            rift_syntax::StaticBindingKind::JavaScriptRequire { export: None, .. }
        ));
        let result = resolution(
            language,
            &[
                (path, source),
                (other, "var app = { value: 1 }; module.exports = app;"),
            ],
            &[],
            WORK_MAX,
        );
        let imports = result
            .occurrences
            .iter()
            .filter(|edge| {
                edge.role == ReferenceRole::Import && edge.binding.unit().key().as_str() == path
            })
            .collect::<Vec<_>>();
        assert_eq!(imports.len(), 1, "{language}: {imports:?}");
        assert!(imports[0].target_binding.is_none(), "file import");
        assert!(target(imports[0]).contains("other."));
        assert!(
            result
                .occurrences
                .iter()
                .any(|edge| edge.role == ReferenceRole::Read
                    && target_path_ends_with(edge, &["path"])),
            "{language}: local external require binding"
        );
        assert_eq!(
            result
                .occurrences
                .iter()
                .filter(|edge| edge.role == ReferenceRole::Read
                    && target_path_ends_with(edge, &["other"]))
                .count(),
            2,
            "{language}"
        );
    }
}

#[test]
fn test_commonjs_module_require_imports_obey_package_default_and_module_syntax() {
    let require = "var other = require('./other.js'); function use() { return other; }";
    let metadata = [("package.json", r#"{"name":"fixture","version":"1.0.0"}"#)];
    for (prefix, expected) in [
        ("", 1),
        ("async function nested() { await task; }", 1),
        ("const nested = async () => { await task; };", 1),
        ("{ let module; }", 1),
        ("var module;", 1),
        ("void import('./side.js');", 1),
        ("export {};", 0),
        ("import './side.js';", 0),
        ("const url = import.meta.url;", 0),
        ("await task;", 0),
        ("for await (const item of items) {}", 0),
        ("const module = {};", 0),
        ("let __filename;", 0),
        ("class __dirname {}", 0),
        ("const { module } = wrapper;", 0),
    ] {
        let source = format!("{prefix}\n{require}");
        let result = resolution(
            "javascript",
            &[("main.js", &source), ("other.js", "module.exports = {};")],
            &metadata,
            WORK_MAX,
        );
        assert_eq!(
            result
                .occurrences
                .iter()
                .filter(|edge| edge.role == ReferenceRole::Import)
                .count(),
            expected,
            "{prefix}: {result:?}"
        );
    }
    for prefix in [
        "function use(require) {",
        "function use(require, require) {",
        "function use() { const require = loader;",
        "function use() { require = loader;",
    ] {
        let source = format!("{prefix} var other = require('./other.js'); return other; }}");
        let result = resolution(
            "javascript",
            &[("main.js", &source), ("other.js", "module.exports = {};")],
            &metadata,
            WORK_MAX,
        );
        assert!(
            !result
                .occurrences
                .iter()
                .any(|edge| edge.role == ReferenceRole::Import),
            "{prefix}"
        );
    }
}

#[test]
fn test_commonjs_module_require_imports_refuse_ambiguous_file_candidates() {
    for (language, path) in [("javascript", "main.cjs"), ("typescript", "main.cts")] {
        let result = resolution(
            language,
            &[
                (
                    path,
                    "var other = require('./other'); function use() { return other; }",
                ),
                ("other.js", "module.exports = {};"),
                ("other.ts", "module.exports = {};"),
            ],
            &[],
            WORK_MAX,
        );
        assert!(
            !result
                .occurrences
                .iter()
                .any(|edge| edge.role == ReferenceRole::Import)
        );
    }
}

#[test]
fn test_commonjs_function_assignments_resolve_export_and_local_names() {
    let source = "function leaf() {}\nexports.run = function(value) { leaf(); };\nexports.other = function inner() { inner(); leaf(); };\nmodule.exports.third = function named() { leaf(); };\nfunction hidden(exports) { exports.run(); }\ninner();";
    for (language, path, other) in [
        ("javascript", "main.cjs", "other.cjs"),
        ("typescript", "main.cts", "other.cts"),
    ] {
        let result = resolution(
            language,
            &[
                (path, source),
                (other, "module.exports = function(value) { return 1; };"),
            ],
            &[],
            WORK_MAX,
        );
        let pairs = calls(&result, path)
            .map(|call| {
                (
                    call.edge_from
                        .as_ref()
                        .map(|id| id.as_str().split_once('#').expect("caller declaration").1),
                    target(call).split_once('#').expect("callee declaration").1,
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            pairs,
            [
                (Some("run"), "leaf"),
                (Some("other"), "other"),
                (Some("other"), "leaf"),
                (Some("third"), "leaf")
            ],
            "{language}"
        );
    }
}

#[test]
fn test_commonjs_function_assignments_refuse_duplicate_and_shadowed_exports() {
    let source = "exports.run = function first() {};\nexports.run = function second() {};\nexports.guard = function() {};\nexports.run(); exports.guard();\nfunction shadow(exports) { exports.guard(); }";
    for (language, path) in [("javascript", "main.cjs"), ("typescript", "main.cts")] {
        let result = resolution(language, &[(path, source)], &[], WORK_MAX);
        let targets = calls(&result, path).map(target).collect::<Vec<_>>();
        assert_eq!(targets.len(), 1, "{language}: {targets:?}");
        assert!(targets[0].ends_with("#guard"));
    }
}

#[test]
fn test_commonjs_function_assignments_resolve_anonymous_module_values() {
    for (language, path, other) in [
        ("javascript", "main.cjs", "other.cjs"),
        ("typescript", "main.cts", "other.cts"),
    ] {
        let result = resolution(
            language,
            &[
                (path, "const run = require('./other.cjs'); run();"),
                (other, "module.exports = function(value) { return value; };"),
            ],
            &[],
            WORK_MAX,
        );
        let targets = calls(&result, path).map(target).collect::<Vec<_>>();
        assert_eq!(targets.len(), 1, "{language}: {targets:?}");
        assert!(targets[0].ends_with("#default"));
    }
}

#[test]
fn test_commonjs_function_assignments_do_not_name_inline_callbacks_as_outer_functions() {
    let source =
        "function leaf() {} function root() { unknown(function inner() { inner(); }); leaf(); }";
    for (language, path) in [("javascript", "main.cjs"), ("typescript", "main.cts")] {
        let result = resolution(language, &[(path, source)], &[], WORK_MAX);
        let targets = calls(&result, path).map(target).collect::<Vec<_>>();
        assert_eq!(targets.len(), 1, "{language}: {targets:?}");
        assert!(targets[0].ends_with("#leaf"));
    }
}

#[test]
fn test_commonjs_function_assignments_refuse_later_export_mutations() {
    for mutation in [
        "function change() { exports.run = replacement; }",
        "function change() { exports /* receiver */ . run = replacement; }",
        "function change(require) { exports.run = replacement; }",
        "function change() { module.exports.run = replacement; }",
        "function change() { module.exports = replacement; }",
        "function change() { exports[key] = replacement; }",
        "function change() { exports.run++; }",
        "function change() { exp\\u006frts.run = replacement; }",
        "function change() { exports.r\\u0075n = replacement; }",
    ] {
        let source = format!("exports.run = function() {{}}; {mutation} exports.run();");
        for (language, path) in [("javascript", "main.cjs"), ("typescript", "main.cts")] {
            let result = resolution(language, &[(path, &source)], &[], WORK_MAX);
            assert_eq!(calls(&result, path).count(), 0, "{language}: {mutation}");
        }
    }
    for mutation in [
        "function change(exports) { exports.run = replacement; }",
        "function change(module) { module.exports.run = replacement; }",
        "function change() { other.run = replacement; }",
        "function change() { exports.run.extra = replacement; }",
    ] {
        let source = format!("exports.run = function() {{}}; {mutation} exports.run();");
        for (language, path) in [("javascript", "main.cjs"), ("typescript", "main.cts")] {
            let result = resolution(language, &[(path, &source)], &[], WORK_MAX);
            assert_eq!(calls(&result, path).count(), 1, "{language}: {mutation}");
        }
    }
}

#[test]
fn test_ecmascript_member_comments_keep_authored_access_targets() {
    let source =
        "const options = { value: 1 }; function run() { return options /* receiver */ . value; }";
    for (language, path) in [("javascript", "main.cjs"), ("typescript", "main.cts")] {
        let result = resolution(language, &[(path, source)], &[], WORK_MAX);
        assert_eq!(
            result
                .occurrences
                .iter()
                .filter(|edge| edge.role == ReferenceRole::Read
                    && target_path_ends_with(edge, &["options", "value"]))
                .count(),
            1,
            "{language}"
        );
    }
}

#[test]
fn test_commonjs_function_assignments_distinguish_module_values_from_default_properties() {
    let source = "const whole = require('./other.cjs'); const member = require('./other.cjs').default; whole(); member();";
    for (language, path, other) in [
        ("javascript", "main.cjs", "other.cjs"),
        ("typescript", "main.cts", "other.cts"),
    ] {
        let result = resolution(
            language,
            &[
                (path, source),
                (other, "exports.default = function inner() {};"),
            ],
            &[],
            WORK_MAX,
        );
        let calls = calls(&result, path)
            .map(|edge| source_of(edge, source))
            .collect::<Vec<_>>();
        assert_eq!(calls, ["member()"], "{language}");
    }
}

#[test]
fn test_ecmascript_parameters_shadow_only_their_bound_names() {
    let source = "function leaf() {}\nfunction run(value) { leaf(); }\nfunction shadow(leaf) { leaf(); }\nfunction pattern({ leaf: renamed }, [other], ...rest) { leaf(); renamed(); other(); rest(); }\nfunction duplicate() { function leaf() {} function leaf() {} leaf(); }";
    for (language, path) in [("javascript", "main.js"), ("typescript", "main.ts")] {
        let document = syntax(path, source);
        assert!(
            document
                .facts()
                .static_facts()
                .expect("static facts")
                .unsupported_bindings()
                .is_empty()
        );
        let result = resolution(language, &[(path, source)], &[], WORK_MAX);
        let resolved = calls(&result, path).collect::<Vec<_>>();
        assert_eq!(resolved.len(), 2, "{language}: {resolved:?}");
        for call in resolved {
            assert!(target_path_ends_with(call, &["leaf"]));
            assert_eq!(source_of(call, source), "leaf()");
        }
    }
}

#[test]
fn test_typescript_declared_interface_calls_survive_unrelated_member_writes() {
    let source = "interface Task { run(): void; } function root(input: Task, other) { other.run = () => {}; input.run(); }";
    let result = resolution("typescript", &[("main.ts", source)], &[], WORK_MAX);
    assert_eq!(
        calls(&result, "main.ts").map(target).collect::<Vec<_>>(),
        ["rift://symbol/local/~/typescript/@file/main.ts#Task/run"]
    );
}

#[test]
fn test_typescript_overloaded_methods_keep_one_logical_call_target() {
    let source = "interface Task { run(value: string): void; run(value: number): void; } class Worker { run(value: string): void; run(value: number): void; run(value: string | number) {} } function root(input: Task) { input.run('a'); const worker = new Worker(); worker.run(1); }";
    let result = resolution("typescript", &[("main.ts", source)], &[], WORK_MAX);
    assert_eq!(
        calls(&result, "main.ts").map(target).collect::<Vec<_>>(),
        [
            "rift://symbol/local/~/typescript/@file/main.ts#Task/run",
            "rift://symbol/local/~/typescript/@file/main.ts#Worker",
            "rift://symbol/local/~/typescript/@file/main.ts#Worker/run"
        ]
    );
}

#[test]
fn test_typescript_duplicate_method_implementations_remain_unresolved() {
    let source = "class Task { run() {} run() {} } const input = new Task(); input.run();";
    let result = resolution("typescript", &[("main.ts", source)], &[], WORK_MAX);
    assert_eq!(
        calls(&result, "main.ts").map(target).collect::<Vec<_>>(),
        ["rift://symbol/local/~/typescript/@file/main.ts#Task"]
    );
}

#[test]
fn test_typescript_deferred_calls_resolve_later_lexical_bindings() {
    let source = "namespace Tasks { export const root = () => leaf(); export const leaf = () => {}; } leaf(); const leaf = () => {};";
    let result = resolution("typescript", &[("main.ts", source)], &[], WORK_MAX);
    let resolved = calls(&result, "main.ts").map(target).collect::<Vec<_>>();
    assert_eq!(
        resolved,
        ["rift://symbol/local/~/typescript/@file/main.ts#Tasks/leaf"]
    );
}

#[test]
fn test_typescript_deferred_callbacks_keep_immediate_shadowing() {
    let source = "function schedule(callback) {} function root() { schedule(() => leaf()); const leaf = () => {}; } function immediate() { leaf(); const leaf = () => {}; }";
    let result = resolution("typescript", &[("main.ts", source)], &[], WORK_MAX);
    let resolved = calls(&result, "main.ts")
        .filter(|call| target_path_ends_with(call, &["leaf"]))
        .map(target)
        .collect::<Vec<_>>();
    assert_eq!(
        resolved,
        ["rift://symbol/local/~/typescript/@file/main.ts#root/leaf"]
    );
}

#[test]
fn test_typescript_forward_class_types_keep_runtime_ordering() {
    let source = "interface Earlier { item: Later; } new Later(); class Later {}";
    let result = resolution("typescript", &[("main.ts", source)], &[], WORK_MAX);
    assert_eq!(
        result
            .occurrences
            .iter()
            .filter(
                |edge| edge.role == ReferenceRole::Type && target_path_ends_with(edge, &["Later"])
            )
            .count(),
        1
    );
    assert_eq!(calls(&result, "main.ts").count(), 0);
}

#[test]
fn test_typescript_lexical_accesses_preserve_shadowing_and_assignment_roles() {
    let source = "let value = 0; function root() { value = 1; value += 2; value++; } function shadow(value) { value++; }";
    let result = resolution("typescript", &[("main.ts", source)], &[], WORK_MAX);
    let count = |role| {
        result
            .occurrences
            .iter()
            .filter(|edge| edge.role == role && target_path_ends_with(edge, &["value"]))
            .count()
    };
    assert_eq!(count(ReferenceRole::Read), 2);
    assert_eq!(count(ReferenceRole::Write), 3);
}

#[test]
fn test_typescript_import_and_export_names_are_not_value_accesses() {
    let source = "import { leaf } from './leaf.js'; export { leaf }; leaf();";
    let result = resolution(
        "typescript",
        &[
            ("main.ts", source),
            ("leaf.ts", "export function leaf() {}"),
        ],
        &[],
        WORK_MAX,
    );
    assert_eq!(
        result
            .occurrences
            .iter()
            .filter(
                |edge| edge.role == ReferenceRole::Read && target_path_ends_with(edge, &["leaf"])
            )
            .count(),
        1
    );
}

#[test]
fn test_typescript_declared_receiver_types_resolve_imported_members() {
    let source = "import type { Box as Alias } from './types.js'; export function root(input: Alias<string>) { input.leaf(); return input.value; }";
    let types = "export interface Box<T> { leaf(): void; value: T; } export interface Other { leaf(): void; value: number; }";
    let result = resolution(
        "typescript",
        &[("main.ts", source), ("types.ts", types)],
        &[],
        WORK_MAX,
    );
    let resolved = calls(&result, "main.ts").map(target).collect::<Vec<_>>();
    assert_eq!(
        resolved,
        ["rift://symbol/local/~/typescript/@file/types.ts#Box/leaf"]
    );
    assert_eq!(
        result
            .occurrences
            .iter()
            .filter(|edge| edge.role == ReferenceRole::Read
                && target_path_ends_with(edge, &["Box", "value"]))
            .count(),
        1
    );
}

use rift_protocol::{identity::SymbolNamespace, read::Language};
use rift_syntax::ShippedLanguage;
use rift_syntax::{SyntaxDocument, SyntaxLimits, SyntaxSource, registry};

use std::fmt::Write as _;

use super::{ReferenceRole, StaticOccurrence, StaticResolution, StaticSource, resolve};
use crate::analyzer::module::{SelectedFile, prepare_context};
use crate::semantic::PlacedFacts;
use crate::{ExactPackageLimits, ModulePlacementInput, PackageSource, WorkspaceSemantics};
use rift_core::ProjectPath;
use rift_provider::NormalizedTarget;
use rift_syntax::DocumentPlacement;

const WORK_MAX: usize = 10_000;

mod budget_cuts;
mod external_owners;
mod javascript_values;
mod python_aliases;
mod python_ancestry;
mod python_callees;
mod python_class_rebinding;
mod python_conditional_methods;
mod python_decorators;
mod python_elements;
mod python_external_bases;
mod python_imports;
mod python_joins;
mod python_names;
mod python_optional;
mod python_overloads;
mod python_property_writes;
mod python_receivers;
mod python_scopes;
mod replay_artifacts;
mod replay_retention;
mod rust_source_shapes;
mod static_lookup_shapes;

#[test]
fn test_python_property_returns_resolve_instance_members_and_aliases() {
    let source = "class Item:\n    def read(self): pass\nclass Owner:\n    @property\n    def item(self) -> Item: return Item()\n    def use(self): return self.item.read()\nclass Child(Owner):\n    def use(self): return self.item.read()\ndef typed(owner: Owner):\n    owner.item.read()\n    alias = owner.item\n    alias.read()\ndef constructed(): return Owner().item.read()\n";
    let result = resolution("python", &[("main.py", source)], &[], WORK_MAX);
    let reads = calls(&result, "main.py")
        .filter(|edge| target(edge) == "rift://symbol/local/~/python/main#Item/read")
        .map(|edge| {
            (
                source_of(edge, source),
                edge.edge_from.as_ref().expect("caller").as_str(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        reads,
        [
            (
                "self.item.read()",
                "rift://symbol/local/~/python/main#Owner/use"
            ),
            (
                "self.item.read()",
                "rift://symbol/local/~/python/main#Child/use"
            ),
            (
                "owner.item.read()",
                "rift://symbol/local/~/python/main#typed"
            ),
            ("alias.read()", "rift://symbol/local/~/python/main#typed"),
            (
                "Owner().item.read()",
                "rift://symbol/local/~/python/main#constructed"
            ),
        ],
        "{result:?}"
    );
    assert!(
        result.occurrences.iter().any(|edge| {
            edge.role == ReferenceRole::Read
                && edge.edge_kind.is_none()
                && source_of(edge, source) == "self.item"
                && target(edge) == "rift://symbol/local/~/python/main#Owner/item"
        }),
        "{result:?}"
    );
    assert!(
        result.occurrences.iter().any(|edge| {
            edge.role == ReferenceRole::Type
                && source_of(edge, source) == "Item"
                && target(edge) == "rift://symbol/local/~/python/main#Item"
        }),
        "{result:?}"
    );
    assert!(!result.exhausted);
}

#[test]
fn test_python_property_returns_refuse_shadowing_in_decorated_classes() {
    let source = "class Item:\n    def read(self): pass\n@decorate\nclass Owner:\n    @property\n    def item(self) -> Item: pass\n    from missing import item\ndef use(owner: Owner): return owner.item.read()\n";
    let result = resolution("python", &[("main.py", source)], &[], WORK_MAX);
    assert!(
        calls(&result, "main.py")
            .all(|edge| target(edge) != "rift://symbol/local/~/python/main#Item/read"),
        "{result:?}"
    );
}

#[test]
fn test_python_property_returns_follow_imported_receiver_annotations() {
    let result = resolution(
        "python",
        &[
            (
                "models.py",
                "class Item:\n    def read(self): pass\nclass Owner:\n    @property\n    def item(self) -> Item: pass\n",
            ),
            (
                "main.py",
                "from models import Owner\ndef use(owner: Owner): return owner.item.read()\n",
            ),
        ],
        &[],
        WORK_MAX,
    );
    assert_eq!(
        calls(&result, "main.py").map(target).collect::<Vec<_>>(),
        ["rift://symbol/local/~/python/models#Item/read"],
        "{result:?}"
    );
}

#[test]
fn test_python_property_returns_refuse_descriptors_shadowing_and_ambiguity() {
    let prefix = "class Item:\n    def read(self): pass\nclass Other: pass\n";
    let cases = [
        "class Owner:\n    @property\n    def item(self) -> Item: pass\n    @classmethod\n    def use(cls): return cls.item.read()\ndef use():\n    Owner.item.read()\n    alias = Owner\n    alias.item.read()\n",
        "property = unknown\nclass Owner:\n    @property\n    def item(self) -> Item: pass\ndef use(owner: Owner): return owner.item.read()\n",
        "class Owner:\n    @other.property\n    def item(self) -> Item: pass\ndef use(owner: Owner): return owner.item.read()\n",
        "class Owner:\n    @property\n    @decorate\n    def item(self) -> Item: pass\ndef use(owner: Owner): return owner.item.read()\n",
        "class Owner:\n    @property\n    def item(self) -> Item | Other: pass\ndef use(owner: Owner): return owner.item.read()\n",
        "class Owner:\n    @property\n    def item(self) -> Item: pass\n    @property\n    def item(self) -> Other: pass\ndef use(owner: Owner): return owner.item.read()\n",
        "class Owner:\n    def item(self) -> Item: pass\ndef use(owner: Owner): return owner.item.read()\n",
        "class Owner:\n    @property\n    def item(self) -> Item: pass\ndef use(owner: Owner):\n    owner = unknown\n    return owner.item.read()\n",
        "def outer(property):\n    class Owner:\n        @property\n        def item(self) -> Item: pass\n    def use(owner: Owner): return owner.item.read()\n",
        "class Owner:\n    @property\n    def item(self) -> Item: pass\n    item = unknown\ndef use(owner: Owner): return owner.item.read()\n",
    ];
    for case in cases {
        let source = format!("{prefix}{case}");
        let result = resolution("python", &[("main.py", &source)], &[], WORK_MAX);
        assert!(
            calls(&result, "main.py")
                .all(|edge| { target(edge) != "rift://symbol/local/~/python/main#Item/read" }),
            "{source}\n{result:?}"
        );
        assert!(!result.exhausted);
    }
}

#[test]
fn test_python_wildcard_imports_keep_modules_and_resolve_exports() {
    let source = "from .leaf import *\ndef use(): return leaf()\n";
    let result = resolution(
        "python",
        &[
            ("pkg/__init__.py", source),
            ("pkg/leaf.py", "value = 1\ndef leaf(): pass\n"),
        ],
        &[],
        WORK_MAX,
    );
    let imports = result
        .occurrences
        .iter()
        .filter(|edge| edge.role == ReferenceRole::Import)
        .collect::<Vec<_>>();
    assert_eq!(imports.len(), 2, "{result:?}");
    assert_eq!(source_of(imports[0], source), "*");
    assert_eq!(source_of(imports[1], source), ".leaf");
    for import in imports {
        assert_eq!(target(import), "rift://symbol/local/~/python/pkg/leaf");
        assert_eq!(
            import
                .edge_from
                .as_ref()
                .map(rift_protocol::identity::SymbolFqdn::as_str),
            Some("rift://symbol/local/~/python/pkg")
        );
    }
    assert_eq!(
        calls(&result, "pkg/__init__.py")
            .map(target)
            .collect::<Vec<_>>(),
        ["rift://symbol/local/~/python/pkg/leaf#leaf"]
    );
}

#[test]
fn test_python_wildcard_imports_refuse_unknown_modules_and_read_the_selected_package() {
    let result = resolution(
        "python",
        &[
            ("main.py", "from missing import *\nfrom pkg.leaf import *\n"),
            ("pkg/leaf.py", "shadowed = 1\n"),
            ("pkg/leaf/__init__.py", "value = 2\n"),
        ],
        &[],
        WORK_MAX,
    );
    let imports = result
        .occurrences
        .iter()
        .filter(|edge| edge.role == ReferenceRole::Import)
        .map(target)
        .collect::<Vec<_>>();
    assert!(!imports.is_empty(), "{result:?}");
    assert!(
        imports.iter().all(
            |target| target.starts_with("rift://symbol/local/~/python/pkg/leaf")
                && !target.ends_with("#shadowed")
        ),
        "{imports:?}"
    );
}

#[test]
fn test_typescript_named_value_imports_keep_import_edges() {
    let result = resolution(
        "typescript",
        &[
            ("main.ts", "import { value } from './core.js';"),
            ("core.ts", "export const value = 1;"),
        ],
        &[],
        WORK_MAX,
    );
    assert_eq!(
        result
            .occurrences
            .iter()
            .filter(|edge| edge.role == ReferenceRole::Import
                && target_path_ends_with(edge, &["value"]))
            .count(),
        1
    );
}

#[test]
fn test_typescript_type_usage_excludes_same_named_value_functions() {
    let source = "function bigint() {} enum Task { Value } interface Value { count: bigint; value: Task.Value; }";
    let result = resolution("typescript", &[("main.ts", source)], &[], WORK_MAX);
    assert_eq!(
        result
            .occurrences
            .iter()
            .filter(
                |edge| edge.role == ReferenceRole::Type && target_path_ends_with(edge, &["bigint"])
            )
            .count(),
        0
    );
    assert_eq!(
        result
            .occurrences
            .iter()
            .filter(|edge| edge.role == ReferenceRole::Type
                && target_path_ends_with(edge, &["Task", "Value"]))
            .count(),
        1
    );
}

#[test]
fn test_typescript_base_members_exclude_locals_in_a_same_named_function() {
    let source = "interface Base {} const Base = () => { const run = () => {}; }; interface Derived extends Base { run(): void; }";
    let result = resolution("typescript", &[("main.ts", source)], &[], WORK_MAX);
    assert_eq!(
        result
            .occurrences
            .iter()
            .filter(|edge| edge.edge_kind == Some(rift_protocol::read::EdgeKind::Overrides))
            .count(),
        0
    );
}

#[test]
fn test_ecmascript_static_method_this_members_stay_off_instances() {
    let source = "class P { static init() { this.cb = () => 1; } run() { return this.cb(); } }";
    for (language, path) in [("javascript", "main.js"), ("typescript", "main.ts")] {
        let result = resolution(language, &[(path, source)], &[], WORK_MAX);
        assert_eq!(
            calls(&result, path)
                .filter(|call| target_path_ends_with(call, &["cb"]))
                .count(),
            0,
            "{language}"
        );
    }
}

#[test]
fn test_ecmascript_static_blocks_and_arrow_fields_declare_class_members() {
    for initializer in ["static { BODY }", "static init = () => { BODY };"] {
        let source = format!(
            "class P {{ {} run() {{ this.cb(); this.arrow(); }} }}
            P.cb(); P.arrow(); P.plain(); P.literal(); P.inner();",
            initializer.replace(
                "BODY",
                "this.cb = () => 1;
                (() => { this.arrow = () => 2; })();
                (function () { this.plain = () => 3; })();
                const object = { method() { this.literal = () => 4; } };
                class Inner { static { this.inner = () => 5; } }
                Inner.inner();",
            )
        );
        for (language, path) in [("javascript", "main.js"), ("typescript", "main.ts")] {
            let result = resolution(language, &[(path, &source)], &[], WORK_MAX);
            let found = calls(&result, path)
                .filter(|call| {
                    ["cb", "arrow", "plain", "literal", "inner"]
                        .iter()
                        .any(|name| target_path_ends_with(call, &[name]))
                })
                .map(|call| source_of(call, &source))
                .collect::<Vec<_>>();
            assert_eq!(
                found,
                ["Inner.inner()", "P.cb()", "P.arrow()"],
                "{language}: {initializer}"
            );
        }
    }
}

#[test]
fn test_typescript_static_blocks_and_nested_headers_keep_their_receivers() {
    let source = "class Base { static leaf() {} static make() { return Base; } static init() { class Nested extends this.make() {} } static { this.leaf(); } }";
    let result = resolution("typescript", &[("main.ts", source)], &[], WORK_MAX);
    assert_eq!(
        calls(&result, "main.ts")
            .map(|call| source_of(call, source))
            .collect::<Vec<_>>(),
        ["this.make()", "this.leaf()"]
    );
}

#[test]
fn test_typescript_callable_initializers_keep_the_outer_caller() {
    let source = "function leaf() {} function make() { return leaf; } export function root() { const run: () => void = make(); run(); }";
    let result = resolution("typescript", &[("main.ts", source)], &[], WORK_MAX);
    let calls = calls(&result, "main.ts").collect::<Vec<_>>();
    assert_eq!(calls.len(), 2);
    assert!(calls.iter().all(|call| call.edge_from.as_ref().is_some_and(
        |source| source.as_str() == "rift://symbol/local/~/typescript/@file/main.ts#root"
    )));
}

#[test]
fn test_typescript_anonymous_functions_do_not_keep_class_receivers() {
    let source = "function factory(callback) {} class Base { leaf() {} run() { factory(function () { this.leaf(); }); const arrow = () => this.leaf(); } }";
    let result = resolution("typescript", &[("main.ts", source)], &[], WORK_MAX);
    let calls = calls(&result, "main.ts")
        .filter(|call| target_path_ends_with(call, &["leaf"]))
        .collect::<Vec<_>>();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].callee_range.start,
        u64::try_from(source.rfind("this.leaf").expect("arrow receiver")).expect("source offset")
    );
}

#[test]
fn test_typescript_parse_errors_keep_calls_with_partial_coverage() {
    let source = "export function root() { leaf(); const = ; } function leaf() {}";
    let result = resolution("typescript", &[("main.ts", source)], &[], WORK_MAX);
    assert_eq!(calls(&result, "main.ts").count(), 1);
    assert!(
        result
            .edge_calls
            .values()
            .any(|coverage| !coverage.unavailable && !coverage.unresolved.is_empty())
    );
}

#[test]
fn test_typescript_object_functions_do_not_keep_class_receivers() {
    let source = "class Base { leaf() {} run() { const handlers = { task() { this.leaf(); }, assigned: function () { this.leaf(); }, arrow: () => this.leaf() }; } }";
    let result = resolution("typescript", &[("main.ts", source)], &[], WORK_MAX);
    let calls = calls(&result, "main.ts").collect::<Vec<_>>();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].callee_range.start,
        u64::try_from(source.rfind("this.leaf").expect("arrow receiver")).expect("source offset")
    );
}

#[test]
fn test_typescript_cts_require_keeps_commonjs_calls() {
    let source = "const core = require('./core.cjs'); export function root() { core.leaf(); }";
    let result = resolution(
        "typescript",
        &[
            ("main.cts", source),
            ("core.cts", "exports.leaf = function () {};"),
        ],
        &[],
        WORK_MAX,
    );
    assert_eq!(calls(&result, "main.cts").count(), 1);
}

#[test]
fn test_typescript_recursive_arrow_calls_keep_their_declaration() {
    let source = "const run = () => { run(); };";
    let result = resolution("typescript", &[("main.ts", source)], &[], WORK_MAX);
    assert_eq!(calls(&result, "main.ts").count(), 1);
}

#[test]
fn test_typescript_calls_use_the_enclosing_callable() {
    let source = "function leaf() {} export function root() { const value = leaf(); }";
    let result = resolution("typescript", &[("main.ts", source)], &[], WORK_MAX);
    let call = calls(&result, "main.ts").next().expect("call target");
    assert_eq!(
        call.edge_from
            .as_ref()
            .map(rift_protocol::identity::SymbolFqdn::as_str),
        Some("rift://symbol/local/~/typescript/@file/main.ts#root")
    );
}

#[test]
fn test_typescript_receiver_heritage_stays_unresolved_without_recursion() {
    let result = resolution(
        "typescript",
        &[("main.ts", "class Derived extends this.Base {}")],
        &[],
        256,
    );
    assert!(!result.exhausted);
    assert!(
        !result
            .occurrences
            .iter()
            .any(|edge| edge.edge_kind == Some(rift_protocol::read::EdgeKind::Extends))
    );
}

#[test]
fn test_typescript_loop_bindings_shadow_outer_calls() {
    let source = "function run() {} export function root(values) { for (const [name, run] of values) { run(); } run(); }";
    let result = resolution("typescript", &[("main.ts", source)], &[], WORK_MAX);
    assert_eq!(calls(&result, "main.ts").count(), 1);
}

#[test]
fn test_typescript_computed_assignments_keep_unrelated_facts() {
    let source = "interface Input {} class Base { run() {} } class Derived extends Base implements Input { run() {} } export function leaf() {} export function root(values, key) { values[key] = 1; leaf(); } let replaced = () => 1; [replaced] = values; export function stop() { replaced(); }";
    let result = resolution("typescript", &[("main.ts", source)], &[], WORK_MAX);
    assert_eq!(
        calls(&result, "main.ts")
            .map(|edge| source_of(edge, source))
            .collect::<Vec<_>>(),
        ["leaf()"]
    );
    for kind in [
        rift_protocol::read::EdgeKind::Extends,
        rift_protocol::read::EdgeKind::Implements,
        rift_protocol::read::EdgeKind::Overrides,
    ] {
        assert!(
            result
                .occurrences
                .iter()
                .any(|edge| edge.edge_kind == Some(kind)),
            "missing {kind:?}"
        );
    }
}

#[test]
fn ecmascript_extensionless_implementation_candidates_follow_typescript() {
    for (specifier, target, resolved) in [
        ("./leaf", "leaf.ts", true),
        ("./leaf", "leaf.tsx", true),
        ("./leaf", "leaf.js", true),
        ("./leaf", "leaf.jsx", true),
        ("./leaf/", "leaf/index.jsx", true),
        ("./leaf", "leaf.mts", false),
        ("./leaf", "leaf.cts", false),
        ("./leaf", "leaf.mjs", false),
        ("./leaf", "leaf.cjs", false),
        ("./leaf.mjs", "leaf.mts", true),
        ("./leaf.cjs", "leaf.cts", true),
    ] {
        let source =
            format!("import {{ leaf }} from '{specifier}'; export function root() {{ leaf(); }}");
        let result = resolution(
            "typescript",
            &[("main.ts", &source), (target, "export function leaf() {}")],
            &[],
            WORK_MAX,
        );
        assert_eq!(
            calls(&result, "main.ts").count(),
            usize::from(resolved),
            "{specifier} -> {target}"
        );
    }
}

#[test]
fn test_typescript_super_constructor_and_parenthesized_values_resolve() {
    let source = "import { jobs } from './index.js'; class Base {} export class Derived extends Base { constructor() { super(); } } const run = (() => 1); export function root() { run(); jobs /* name */ . leaf(); }";
    let result = resolution(
        "typescript",
        &[
            ("main.ts", source),
            ("index.ts", "export * as jobs from './jobs.js';"),
            ("jobs.ts", "export function leaf() {}"),
        ],
        &[],
        WORK_MAX,
    );
    assert_eq!(
        calls(&result, "main.ts")
            .map(|edge| source_of(edge, source))
            .collect::<Vec<_>>(),
        ["super()", "run()", "jobs /* name */ . leaf()"]
    );
}

#[test]
fn test_typescript_anonymous_default_functions_resolve_through_reexports() {
    let source = "import run from './index.js'; export function root() { run(); }";
    let result = resolution(
        "typescript",
        &[
            ("main.ts", source),
            ("index.ts", "export { default } from './job.js';"),
            ("job.ts", "export default function () { return 1; }"),
        ],
        &[],
        WORK_MAX,
    );
    assert_eq!(calls(&result, "main.ts").count(), 1);
}

#[test]
fn test_typescript_namespace_member_reads_name_the_module() {
    let source = "import * as core from './index.js'; export function root() { return core.jobs; }";
    let result = resolution(
        "typescript",
        &[
            ("main.ts", source),
            ("index.ts", "export * as jobs from './jobs.js';"),
            ("jobs.ts", "export function leaf() {}"),
        ],
        &[],
        WORK_MAX,
    );
    assert!(
        result
            .occurrences
            .iter()
            .any(|edge| edge.role == ReferenceRole::Read
                && target(edge) == "rift://symbol/local/~/typescript/@file/jobs.ts")
    );
}

#[test]
fn test_typescript_namespace_import_retains_an_empty_module() {
    let result = resolution(
        "typescript",
        &[
            (
                "main.ts",
                "import * as values from './empty.js'; export const value = 1;",
            ),
            ("empty.ts", ""),
        ],
        &[],
        WORK_MAX,
    );
    assert!(
        result
            .occurrences
            .iter()
            .any(|edge| edge.role == ReferenceRole::Import
                && target(edge) == "rift://symbol/local/~/typescript/@file/empty.ts")
    );
}

#[test]
fn test_typescript_export_namespaces_and_default_objects_resolve_calls() {
    let source = "import * as core from './index.js'; import value from './object.js'; export function root() { core.jobs.run(); value.run(); }";
    let result = resolution(
        "typescript",
        &[
            ("main.ts", source),
            ("index.ts", "export * as jobs from './jobs.js';"),
            (
                "jobs.ts",
                "export interface run {} export const run = () => 1;",
            ),
            ("object.ts", "export default { run: () => 1 };"),
        ],
        &[],
        WORK_MAX,
    );
    assert_eq!(
        calls(&result, "main.ts")
            .map(|edge| source_of(edge, source))
            .collect::<Vec<_>>(),
        ["core.jobs.run()", "value.run()"]
    );
}

#[test]
fn test_typescript_duplicate_exports_do_not_select_a_call_target() {
    let result = resolution(
        "typescript",
        &[
            (
                "main.ts",
                "import { run } from './index.js'; export function root() { run(); }",
            ),
            (
                "index.ts",
                "export { first as run, second as run } from './jobs.js';",
            ),
            (
                "jobs.ts",
                "export function first() {} export function second() {}",
            ),
        ],
        &[],
        WORK_MAX,
    );
    assert_eq!(calls(&result, "main.ts").count(), 0);
}

#[test]
fn test_typescript_static_calls_resolve_bases_constructors_and_export_stars() {
    // #761: all targets are declared in the selected source.
    let source = "import * as core from './index.js';\nimport Default from './base.js';\nclass Derived extends Default { run() { this.leaf(); super.leaf(); Derived.make(); } }\nexport function root() { core.leaf(); new Default(); new core.Base(); }";
    let result = resolution(
        "typescript",
        &[
            ("main.ts", source),
            ("index.ts", "export * from './base.js';"),
            (
                "base.ts",
                "export function leaf() {}\nexport default class Base { leaf() {} static make() {} }\nexport { Base };",
            ),
        ],
        &[],
        WORK_MAX,
    );
    let actual = calls(&result, "main.ts")
        .map(|edge| source_of(edge, source))
        .collect::<Vec<_>>();
    assert_eq!(
        actual,
        [
            "this.leaf()",
            "super.leaf()",
            "Derived.make()",
            "core.leaf()",
            "new Default()",
            "new core.Base()"
        ],
        "{result:?}"
    );
}

#[test]
fn test_typescript_value_members_do_not_override_type_members() {
    let source = "interface Base { value: string; run(): void } interface Derived extends Base {} const Derived = { value: 'a', run() {} };";
    let result = resolution("typescript", &[("main.ts", source)], &[], WORK_MAX);
    assert!(
        !result
            .occurrences
            .iter()
            .any(|edge| edge.edge_kind == Some(rift_protocol::read::EdgeKind::Overrides))
    );
}

#[test]
fn test_typescript_overrides_keep_type_and_value_declarations_separate() {
    let source = "interface Base { readonly value: string; run(): void } const Base = 1; interface Derived extends Base { readonly value: string; run(): void } const Derived = 1;";
    let result = resolution("typescript", &[("main.ts", source)], &[], WORK_MAX);
    assert_eq!(
        result
            .occurrences
            .iter()
            .filter(|edge| edge.edge_kind == Some(rift_protocol::read::EdgeKind::Overrides))
            .count(),
        2
    );
}

#[test]
fn test_typescript_static_members_keep_access_type_and_override_edges() {
    use rift_protocol::read::EdgeKind;

    // #762-#765: authored containment, access, override, and type facts.
    let source = "import * as config from './config.js';\ninterface Value {}\ninterface Task<T> {}\nclass Base { value: Value; run(input: Task<Value>): Value { return this.value; } }\nclass Derived extends Base { run(input: Task<Value>): Value { this.value = config.value; this.value++; return this.value; } }";
    let result = resolution(
        "typescript",
        &[
            ("main.ts", source),
            ("config.ts", "export const value = 1;"),
        ],
        &[],
        WORK_MAX,
    );
    for kind in [
        EdgeKind::Contains,
        EdgeKind::Reads,
        EdgeKind::Writes,
        EdgeKind::Overrides,
        EdgeKind::HasType,
        EdgeKind::Imports,
    ] {
        assert!(
            result
                .occurrences
                .iter()
                .any(|edge| edge.edge_kind == Some(kind)
                    || match kind {
                        EdgeKind::Reads => edge.role == ReferenceRole::Read,
                        EdgeKind::Writes => edge.role == ReferenceRole::Write,
                        EdgeKind::HasType =>
                            edge.role == ReferenceRole::Type && edge.edge_kind.is_none(),
                        EdgeKind::Imports => edge.role == ReferenceRole::Import,
                        _ => false,
                    }),
            "missing {kind:?}: {result:?}"
        );
    }
}

#[test]
fn test_typescript_generic_class_and_interface_heritage_resolves_in_each_dialect() {
    use rift_protocol::read::EdgeKind;

    // #754 and #755: class type arguments and interface headers keep their bases.
    let source = "export abstract class Base<T> {}\ninterface Value {}\ninterface Task<T> extends Value {}\nclass Derived extends Base<Value> implements Task<Value> {}";
    for extension in ["ts", "tsx", "mts", "cts"] {
        let path = format!("main.{extension}");
        let result = resolution("typescript", &[(path.as_str(), source)], &[], WORK_MAX);
        let edges = result
            .occurrences
            .iter()
            .filter_map(|edge| {
                let kind = edge.edge_kind?;
                matches!(kind, EdgeKind::Extends | EdgeKind::Implements)
                    .then_some((kind, target(edge).split_once('#')?.1))
            })
            .collect::<Vec<_>>();
        assert_eq!(
            edges,
            [
                (EdgeKind::Extends, "Value"),
                (EdgeKind::Extends, "Base"),
                (EdgeKind::Implements, "Task")
            ],
            "{extension}: {result:?}"
        );
    }
}

#[test]
fn test_edge_heritage_is_captured_for_each_language() {
    for (path, source, expected) in [
        ("app.js", "class Base {}\nclass Derived extends Base {}", 1),
        (
            "app.ts",
            "class Base {}\ninterface Task {}\nclass Derived extends Base implements Task {}",
            2,
        ),
        (
            "app.tsx",
            "class Base {}\ninterface Task {}\nclass Derived extends Base implements Task {}",
            2,
        ),
        ("app.py", "class Base: pass\nclass Derived(Base): pass\n", 1),
        (
            "lib.rs",
            "trait Task {}\nstruct Worker;\nimpl Task for Worker {}",
            1,
        ),
    ] {
        let parsed = syntax(path, source);
        let captured = parsed.facts().static_facts().expect("captured edge syntax");
        assert_eq!(captured.heritage_edges().len(), expected, "{path}");
    }
}

#[test]
fn test_edge_typescript_calls_follow_import_bindings_in_each_dialect() {
    for extension in ["ts", "tsx", "mts", "cts"] {
        let path = format!("app/main.{extension}");
        let source = "import { leaf as run } from '../lib/jobs';\nexport function root(): number { return run(); }\n";
        let result = resolution(
            "typescript",
            &[
                (path.as_str(), source),
                (
                    "lib/jobs.ts",
                    "export function leaf(): number { return 1; }",
                ),
            ],
            &[],
            WORK_MAX,
        );
        let edges = calls(&result, &path).collect::<Vec<_>>();
        assert_eq!(edges.len(), 1, "{extension}: {result:?}");
        assert_eq!(source_of(edges[0], source), "run()");
        assert_eq!(
            edges[0]
                .target_binding
                .as_ref()
                .expect("target declaration")
                .unit()
                .key()
                .as_str(),
            "lib/jobs.ts"
        );
    }
}

#[test]
fn test_edge_namespace_imports_resolve_calls_and_heritage() {
    let source = "import * as tasks from './jobs.ts';\nexport function root() { tasks.leaf(); }\nclass Derived extends tasks.Base {}";
    let result = resolution(
        "typescript",
        &[
            ("main.ts", source),
            ("jobs.ts", "export function leaf() {}\nexport class Base {}"),
        ],
        &[],
        WORK_MAX,
    );
    assert_eq!(calls(&result, "main.ts").count(), 1);
    assert!(
        result
            .occurrences
            .iter()
            .any(|edge| edge.edge_kind == Some(rift_protocol::read::EdgeKind::Extends))
    );
}

#[test]
fn test_edge_python_calls_follow_local_and_import_bindings() {
    let source = "from jobs import leaf as run\nimport jobs as tasks\ndef local(): return 1\ndef root():\n    return run() + tasks.leaf() + local()\n";
    let result = resolution(
        "python",
        &[("main.py", source), ("jobs.py", "def leaf(): return 1\n")],
        &[],
        WORK_MAX,
    );
    let edges = calls(&result, "main.py").collect::<Vec<_>>();
    let authored = edges
        .iter()
        .map(|edge| source_of(edge, source))
        .collect::<Vec<_>>();
    assert_eq!(authored, ["run()", "tasks.leaf()", "local()"]);
    assert_eq!(
        edges[0]
            .target_binding
            .as_ref()
            .expect("target declaration")
            .unit()
            .key()
            .as_str(),
        "jobs.py"
    );
}

#[test]
fn test_edge_python_imports_keep_relative_bindings_and_reject_dotted_module_shadows() {
    let result = resolution(
        "python",
        &[
            (
                "pkg/main.py",
                "from .jobs import leaf as run\ndef root(): return run()\n",
            ),
            ("pkg/jobs.py", "def leaf(): return 1\n"),
            (
                "other.py",
                "import pkg.jobs\ndef root(): return pkg.leaf()\n",
            ),
            ("stub.pyi", "def declared(): ...\n"),
        ],
        &[],
        WORK_MAX,
    );
    let resolved = calls(&result, "pkg/main.py").collect::<Vec<_>>();
    assert_eq!(resolved.len(), 1, "{result:?}");
    assert_eq!(
        resolved[0]
            .target_binding
            .as_ref()
            .expect("target declaration")
            .unit()
            .key()
            .as_str(),
        "pkg/jobs.py"
    );
    assert_eq!(calls(&result, "other.py").count(), 0);
}

fn syntax(path: &str, text: &str) -> SyntaxDocument {
    syntax_with_key(path, text, &crate::test_capture::digest(text))
}

fn syntax_with_key(path: &str, text: &str, key: &rift_core::FileKey) -> SyntaxDocument {
    let path = ProjectPath::new(path).expect("fixture path");
    let extension = path.as_str().rsplit_once('.').expect("fixture extension").1;
    let provider = registry::provider_for_extension(extension).expect("fixture provider");
    provider
        .analyze(
            SyntaxSource {
                path: &path,
                text,
                identity: Some(key),
            },
            SyntaxLimits::default(),
        )
        .expect("fixture syntax")
}

fn resolve_unshared(
    graph: &rift_provider::NormalizedGraph,
    documents: &[StaticSource<'_>],
    namespace: &ModulePlacementInput<'_>,
    work_max: usize,
) -> StaticResolution {
    resolve(graph, documents, &[], namespace, work_max)
}

fn resolution(
    language: &str,
    sources: &[(&str, &str)],
    metadata: &[(&str, &'static str)],
    work_max: usize,
) -> StaticResolution {
    resolution_by(language, sources, metadata, work_max, &resolve_unshared)
}

/// A static pass over one fixture: what [`resolve`] receives and answers.
type Pass<'pass> = &'pass dyn Fn(
    &rift_provider::NormalizedGraph,
    &[StaticSource<'_>],
    &ModulePlacementInput<'_>,
    usize,
) -> StaticResolution;

/// Resolves the fixture with `pass`.
fn resolution_by(
    language: &str,
    sources: &[(&str, &str)],
    metadata: &[(&str, &'static str)],
    work_max: usize,
    pass: Pass<'_>,
) -> StaticResolution {
    let parsed = parse_sources(sources);
    resolution_from_parsed(language, sources, metadata, work_max, &parsed, pass)
}

type ParsedSource = (ProjectPath, std::sync::Arc<rift_syntax::SyntaxFacts>);

fn parse_sources(sources: &[(&str, &str)]) -> Vec<ParsedSource> {
    let keys = sources
        .iter()
        .map(|(_, text)| crate::test_capture::digest(text))
        .collect::<Vec<_>>();
    parse_sources_with_keys(sources, &keys)
}

fn parse_sources_with_keys(
    sources: &[(&str, &str)],
    keys: &[rift_core::FileKey],
) -> Vec<ParsedSource> {
    assert_eq!(sources.len(), keys.len(), "every capture has a key");
    sources
        .iter()
        .zip(keys)
        .map(|((path, text), key)| {
            let document = syntax_with_key(path, text, key);
            (document.path().clone(), document.into_facts())
        })
        .collect()
}

fn resolution_from_parsed(
    language: &str,
    sources: &[(&str, &str)],
    metadata: &[(&str, &'static str)],
    work_max: usize,
    parsed: &[ParsedSource],
    pass: Pass<'_>,
) -> StaticResolution {
    resolution_with_contents(language, sources, metadata, work_max, parsed, &[], pass)
}

/// Resolves `parsed` as `resolution_from_parsed` does, with the replay content of each
/// document taken from `contents` at its index. A shared content must hold the source text
/// beside it, as a captured publication shares its text with the replay.
fn resolution_with_contents(
    language: &str,
    sources: &[(&str, &str)],
    metadata: &[(&str, &'static str)],
    work_max: usize,
    parsed: &[ParsedSource],
    contents: &[Option<&std::sync::Arc<String>>],
    pass: Pass<'_>,
) -> StaticResolution {
    let language = Language::from_identity_segment(language).expect("fixture language");
    let metadata_paths = metadata
        .iter()
        .map(|(path, _)| ProjectPath::new(*path).expect("fixture metadata path"))
        .collect::<Vec<_>>();
    let metadata_keys = metadata
        .iter()
        .map(|(_, text)| crate::test_capture::static_digest(text))
        .collect::<Vec<_>>();
    let context = metadata_paths
        .iter()
        .zip(metadata)
        .zip(&metadata_keys)
        .map(|((path, (_, text)), key)| PackageSource::new(path, text).with_identity(key))
        .collect::<Vec<_>>();
    let selected = parsed
        .iter()
        .zip(sources)
        .map(|((path, facts), (_, source))| SelectedFile {
            path,
            source,
            syntax: facts,
            identity: facts.source_identity().expect("captured fixture").clone(),
        })
        .collect::<Vec<_>>();
    let package_sources = selected
        .iter()
        .map(|source| {
            PackageSource::new(source.path, source.source).with_identity(&source.identity)
        })
        .collect::<Vec<_>>();
    let input = ModulePlacementInput::project(
        &SymbolNamespace::Local,
        &language,
        &package_sources,
        &context,
        &[],
        ExactPackageLimits::new(32, 32_768),
    )
    .expect("fixture namespace");
    let mut namespaces = prepare_context(&input, &selected);
    let mut placed = selected
        .iter()
        .map(|source| PlacedFacts {
            facts: source.syntax,
            path: source.path,
            placement: DocumentPlacement::project_path(source.path)
                .expect("fixture placement")
                .with_shared_identity_anchors(namespaces.anchors.remove(source.path.as_str()), None)
                .with_module(namespaces.rust_modules.remove(source.path.as_str()))
                .with_logical_declarations(
                    namespaces
                        .mappings
                        .remove(source.path.as_str())
                        .unwrap_or_default(),
                ),
        })
        .collect::<Vec<_>>();
    if ShippedLanguage::of(&language) == Some(ShippedLanguage::Rust) {
        let placements = placed
            .iter()
            .map(|placed| &placed.placement)
            .collect::<Vec<_>>();
        let mut aliases = crate::analyzer::module::placed_aliases(
            &input,
            &mut namespaces,
            &selected,
            &placements,
            None,
            || panic!("invalid fixture export"),
        )
        .expect("fixture aliases");
        for placed in &mut placed {
            placed.placement = placed
                .placement
                .clone()
                .with_aliases(aliases.remove(placed.path.as_str()).unwrap_or_default());
        }
    }
    let semantics = WorkspaceSemantics::build_facts_placed(&placed, 7, None)
        .expect("fixture graph")
        .semantics;
    let documents = placed
        .iter()
        .zip(&selected)
        .zip(parsed)
        .enumerate()
        .map(|(index, ((placed, source), (_, facts)))| StaticSource {
            path: source.path,
            source: source.source,
            facts: source.syntax,
            captured: None,
            replay_facts: Some(facts),
            replay_content: contents.get(index).copied().flatten(),
            replay_placement: None,
            placement: &placed.placement,
            identity: source.identity.clone(),
        })
        .collect::<Vec<_>>();
    pass(semantics.graph(), &documents, &input, work_max)
}

/// Resolves Rust sources whose replay content is the shared text beside each path, reusing
/// `previous`, as a captured publication resolves them.
fn resolve_rust_shared(
    texts: &[(&str, std::sync::Arc<String>)],
    parsed: &[ParsedSource],
    manifest: (&str, &'static str),
    previous: Option<&super::StaticReplay>,
) -> StaticResolution {
    let sources = texts
        .iter()
        .map(|(path, text)| (*path, text.as_str()))
        .collect::<Vec<_>>();
    let contents = texts.iter().map(|(_, text)| Some(text)).collect::<Vec<_>>();
    resolution_with_contents(
        "rust",
        &sources,
        &[manifest],
        WORK_MAX,
        parsed,
        &contents,
        &|graph, documents, namespace, work_max| {
            super::resolve_reusing(graph, documents, &[], namespace, work_max, previous)
        },
    )
}

fn calls<'source>(
    result: &'source StaticResolution,
    path: &'source str,
) -> impl Iterator<Item = &'source StaticOccurrence> {
    let unit = format!("rift://source?namespace=local&path={path}");
    result.occurrences.iter().filter(move |occurrence| {
        occurrence.role == ReferenceRole::Call && occurrence.binding.unit().to_string() == unit
    })
}

/// Every resolved occurrence as (label, source identity, target identity); the label is `call`
/// for calls, otherwise the edge kind or the role.
fn labelled(result: &StaticResolution) -> Vec<(String, String, String)> {
    result
        .occurrences
        .iter()
        .map(|occurrence| {
            let label = match (occurrence.role, occurrence.edge_kind) {
                (ReferenceRole::Call, _) => "call".to_owned(),
                (_, Some(kind)) => format!("{kind:?}"),
                (role, None) => format!("{role:?}"),
            };
            (
                label,
                occurrence
                    .edge_from
                    .as_ref()
                    .map(|from| from.as_str().to_owned())
                    .unwrap_or_default(),
                target(occurrence).to_owned(),
            )
        })
        .collect()
}

fn target(occurrence: &StaticOccurrence) -> &str {
    match &occurrence.target {
        NormalizedTarget::Symbol(symbol) => symbol.as_str(),
        NormalizedTarget::Contribution(reference) => reference.symbol().as_str(),
    }
}

fn target_path_ends_with(occurrence: &StaticOccurrence, suffix: &[&str]) -> bool {
    rift_protocol::identity::SymbolFqdn::parse(target(occurrence)).is_ok_and(|identity| {
        let path = identity.path();
        let path = path.as_components();
        path.len().checked_sub(suffix.len()).is_some_and(|start| {
            path[start..]
                .iter()
                .map(String::as_str)
                .eq(suffix.iter().copied())
        })
    })
}

fn source_of<'source>(occurrence: &StaticOccurrence, source: &'source str) -> &'source str {
    let range = occurrence.binding.range();
    let start = usize::try_from(range.start()).expect("fixture range start");
    let end = usize::try_from(range.end()).expect("fixture range end");
    &source[start..end]
}

#[test]
fn javascript_calls_follow_local_import_aliases_and_keep_each_occurrence() {
    let source = "import { launch as run } from './barrel.mjs';\n\
                  function caller() { run(); run(); { const run = 0; run(); } }";
    let sources = [
        ("app/main.mjs", source),
        (
            "app/barrel.mjs",
            "export { start as launch } from '../lib/jobs.mjs';",
        ),
        ("app/decoy.mjs", "export function launch() {}"),
        ("lib/jobs.mjs", "export function start() {}"),
    ];
    let parsed = parse_sources(&sources);
    let fixture_file_key_1 = parsed[0].1.source_identity().expect("captured file");
    let result = resolution_from_parsed(
        "javascript",
        &sources,
        &[],
        WORK_MAX,
        &parsed,
        &resolve_unshared,
    );
    assert_eq!(result.analyzed_sources, 4);
    assert_eq!(result.unavailable_sources, 0);
    assert_eq!(result.unresolved_sites, 1);
    assert!(!result.exhausted);
    let calls = calls(&result, "app/main.mjs").collect::<Vec<_>>();
    assert_eq!(calls.len(), 2);
    assert_ne!(calls[0].binding.range(), calls[1].binding.range());
    for call in calls {
        assert_eq!(source_of(call, source), "run()");
        assert_eq!(
            target(call),
            "rift://symbol/local/~/javascript/@file/lib/jobs.mjs#start"
        );
        assert_eq!(call.source_identity, fixture_file_key_1.clone());
    }
    assert!(result.occurrences.iter().any(|occurrence| {
        occurrence.role == ReferenceRole::Import && source_of(occurrence, source) == "run"
    }));
}

#[test]
fn javascript_default_import_and_local_class_method_keep_authored_targets() {
    let source = "import execute from './other.mjs';\n\
                  class Task { run() {} static wrong() {} }\n\
                  function caller() { const task = new Task(); task.run(); task.wrong(); execute(); }";
    let result = resolution(
        "javascript",
        &[
            ("main.mjs", source),
            ("other.mjs", "export default function external() {}"),
        ],
        &[],
        WORK_MAX,
    );
    let calls = calls(&result, "main.mjs")
        .map(|occurrence| (source_of(occurrence, source), target(occurrence)))
        .collect::<Vec<_>>();
    assert_eq!(
        calls,
        [
            (
                "new Task()",
                "rift://symbol/local/~/javascript/@file/main.mjs#Task"
            ),
            (
                "task.run()",
                "rift://symbol/local/~/javascript/@file/main.mjs#Task/run"
            ),
            (
                "execute()",
                "rift://symbol/local/~/javascript/@file/other.mjs#external"
            ),
        ]
    );
}

#[test]
fn javascript_rebinding_and_class_prototype_mutation_leave_calls_unresolved() {
    let source = "function original() {}\n\
                  function replacement() {}\n\
                  class Task { run() {} }\n\
                  original = replacement;\n\
                  Task.prototype.run = replacement;\n\
                  original(); const task = new Task(); task.run();";
    let result = resolution("javascript", &[("main.mjs", source)], &[], WORK_MAX);
    assert_eq!(
        calls(&result, "main.mjs")
            .map(|edge| source_of(edge, source))
            .collect::<Vec<_>>(),
        ["new Task()"]
    );
    assert_eq!(
        result
            .edge_calls
            .values()
            .map(|coverage| coverage.unresolved.len())
            .sum::<usize>(),
        2
    );
}

#[test]
fn javascript_module_level_occurrence_keeps_its_physical_target() {
    let source = "import { run } from './tasks.mjs'; run();";
    let tasks = "export function run() {}";
    let result = resolution(
        "javascript",
        &[("main.mjs", source), ("tasks.mjs", tasks)],
        &[],
        WORK_MAX,
    );
    let mut calls = calls(&result, "main.mjs");
    let call = calls.next().expect("module-level call");
    assert_eq!(source_of(call, source), "run()");
    assert_eq!(
        call.target_binding
            .as_ref()
            .expect("target declaration")
            .unit()
            .to_string(),
        "rift://source?namespace=local&path=tasks.mjs"
    );
    let range = call
        .target_binding
        .as_ref()
        .expect("target declaration")
        .range();
    let start = usize::try_from(range.start()).expect("fixture range start");
    let end = usize::try_from(range.end()).expect("fixture range end");
    assert_eq!(&tasks[start..end], "function run() {}");
    assert!(calls.next().is_none());
}

#[test]
fn javascript_literal_require_resolves_only_with_commonjs_mode_and_unshadowed_binding() {
    let source = "const run = require('./jobs.cjs').start;\n\
                  function caller() { run(); }\n\
                  function decoy(require) { const fake = require('./jobs.cjs').start; fake(); }";
    let result = resolution(
        "javascript",
        &[
            ("main.cjs", source),
            (
                "jobs.cjs",
                "function start() {}\nmodule.exports = { start };",
            ),
        ],
        &[],
        WORK_MAX,
    );
    let calls = calls(&result, "main.cjs")
        .map(|occurrence| (source_of(occurrence, source), target(occurrence)))
        .collect::<Vec<_>>();
    assert_eq!(
        calls,
        [(
            "run()",
            "rift://symbol/local/~/javascript/@file/jobs.cjs#start"
        )]
    );
}

#[test]
fn javascript_js_modules_follow_the_nearest_explicit_package_mode() {
    let source = "const run = require('../jobs.js').start; run();";
    let files = [
        ("common/main.js", source),
        ("esm/main.js", source),
        (
            "jobs.js",
            "function start() {}\nmodule.exports = { start };",
        ),
    ];
    let common = r#"{"type":"commonjs"}"#;
    let esm = r#"{"type":"module"}"#;
    let result = resolution(
        "javascript",
        &files,
        &[("package.json", common), ("esm/package.json", esm)],
        WORK_MAX,
    );
    assert_eq!(calls(&result, "common/main.js").count(), 1);
    assert_eq!(calls(&result, "esm/main.js").count(), 0);
    let missing = resolution("javascript", &files, &[], WORK_MAX);
    assert!(
        !missing
            .occurrences
            .iter()
            .any(|edge| edge.role == ReferenceRole::Call)
    );
}

#[test]
fn typescript_1738_json_module_imports_keep_the_written_file() {
    for options in [
        r#"{"moduleResolution":"NodeNext","resolveJsonModule":true}"#,
        r#"{"moduleResolution":"bundler","resolveJsonModule":true}"#,
    ] {
        let config = format!(r#"{{"compilerOptions":{options}}}"#);
        let source = "import data from './data.json'; export { default as data } from './data.json'; import('./data.json');";
        // Supply captured runtime facts at the JSON path to test lookup independently
        // of JSON syntax extraction, which does not supply ECMAScript static facts.
        let sources = [
            ("main.mts", source),
            ("data.json", "export default { value: 1 };"),
        ];
        let mut parsed = parse_sources(&[sources[0], ("data.js", sources[1].1)]);
        parsed[1].0 = ProjectPath::new("data.json").expect("JSON path");
        resolution_from_parsed(
            "typescript",
            &sources,
            &[
                ("package.json", r#"{"type":"module"}"#),
                ("tsconfig.json", Box::leak(config.into_boxed_str())),
            ],
            WORK_MAX,
            &parsed,
            &|graph, documents, namespace, work_max| {
                let mut work = super::Work::new(work_max);
                let index = super::Index::new(graph, (documents, &[]), namespace, &mut work)
                    .expect("index");
                let from = index.files.get("main.mts").expect("importer");
                let exports = super::javascript_exports::Exports {
                    files: &index.files,
                    modes: &index.javascript,
                    names: None,
                };
                let imported = exports
                    .imported(from, "./data.json", &mut work)
                    .expect("JSON export lookup");
                assert_eq!(imported.document.path.as_str(), "data.json", "{options}");
                for (start, _) in source.match_indices("'./data.json'") {
                    let range = rift_syntax::ByteRange {
                        start: u64::try_from(start + 1).expect("start"),
                        end: u64::try_from(start + "'./data.json'".len() - 1).expect("end"),
                    };
                    let imported = index
                        .javascript_specifier_file(
                            from,
                            range,
                            super::javascript::ImportKind::Static,
                            &mut work,
                        )
                        .expect("JSON module lookup");
                    assert_eq!(imported.document.path.as_str(), "data.json", "{options}");
                }
                resolve_unshared(graph, documents, namespace, work_max)
            },
        );
    }
}

/// A config that selects Node ESM file lookup for JavaScript importers too.
const NODENEXT_CONFIG: &str = r#"{"compilerOptions":{"module":"nodenext"}}"#;

const DYNAMIC_IMPORT_CONFIGS: [(Option<&str>, bool); 7] = [
    (Some(NODENEXT_CONFIG), true),
    (Some(r#"{"compilerOptions":{"module":"node16"}}"#), true),
    (Some(r#"{"compilerOptions":{"module":"node18"}}"#), true),
    (Some(r#"{"compilerOptions":{"module":"node20"}}"#), true),
    (
        Some(r#"{"compilerOptions":{"moduleResolution":"bundler"}}"#),
        false,
    ),
    (
        Some(r#"{"compilerOptions":{"moduleResolution":"node10"}}"#),
        false,
    ),
    (None, false),
];

#[test]
fn javascript_1738_esm_reexports_and_dynamic_imports_use_runtime_extensions() {
    let source = "export { run } from './tasks.js'; export { wrong } from './tasks'; import('./tasks'); import('./tasks.js'); import('./other.mjs'); import('./common.cjs'); export { typed } from './typed.ts'; import('./typed.ts'); import('./typed.tsx'); import('./typed.mts'); import('./typed.cts'); import('./typed.d.ts'); import('./typed.d.mts'); import('./typed.d.cts'); import('./jsx.jsx'); import data from './data.json'; export { default as data } from './data.json'; import('./data.json');";
    let sources = [
        ("main.js", source),
        (
            "consumer.js",
            "import { run, wrong, typed } from './main.js'; export function use() { run(); wrong(); typed(); }",
        ),
        (
            "tasks.js",
            "export function run() {} export function wrong() {}",
        ),
        ("other.mjs", "export const value = 1;"),
        ("common.cjs", "module.exports = {};"),
        ("typed.ts", "export function typed() {}"),
        ("typed.tsx", "export const value = 1;"),
        ("typed.mts", "export const value = 1;"),
        ("typed.cts", "export const value = 1;"),
        ("typed.d.ts", "export declare const value: number;"),
        ("typed.d.mts", "export declare const value: number;"),
        ("typed.d.cts", "export declare const value: number;"),
        ("jsx.jsx", "export const value = 1;"),
        ("data.json", "export default { value: 1 };"),
        ("tasks", "export function wrong() {}"),
        ("tasks/index.js", "export function wrong() {}"),
    ];
    let mut parsed = sources[..sources.len() - 2]
        .iter()
        .map(|&(path, text)| {
            let syntax_path = if path == "data.json" { "data.js" } else { path };
            let mut parsed = parse_sources(&[(syntax_path, text)]);
            parsed[0].0 = ProjectPath::new(path).expect("captured path");
            parsed.remove(0)
        })
        .collect::<Vec<_>>();
    let mut extensionless = parse_sources(&[("tasks.js", sources[sources.len() - 2].1)]);
    extensionless[0].0 = ProjectPath::new("tasks").expect("extensionless path");
    parsed.extend(extensionless);
    parsed.extend(parse_sources(&sources[sources.len() - 1..]));
    let result = resolution_from_parsed(
        "javascript",
        &sources,
        &[
            ("package.json", r#"{"type":"module"}"#),
            ("tsconfig.json", NODENEXT_CONFIG),
        ],
        WORK_MAX,
        &parsed,
        &resolve_unshared,
    );
    let mut imports = result
        .occurrences
        .iter()
        .filter(|edge| {
            edge.role == ReferenceRole::Import && edge.binding.unit().key().as_str() == "main.js"
        })
        .map(|edge| (source_of(edge, source), target(edge)))
        .collect::<Vec<_>>();
    imports.sort_unstable();
    // JSON imports keep their edges while import attributes are not recorded.
    assert_eq!(
        imports,
        [
            (
                "'./common.cjs'",
                "rift://symbol/local/~/javascript/@file/common.cjs"
            ),
            (
                "'./data.json'",
                "rift://symbol/local/~/javascript/@file/data.json"
            ),
            (
                "'./other.mjs'",
                "rift://symbol/local/~/javascript/@file/other.mjs"
            ),
            (
                "'./tasks.js'",
                "rift://symbol/local/~/javascript/@file/tasks.js"
            ),
            (
                "data",
                "rift://symbol/local/~/javascript/@file/data.json#default"
            ),
            (
                "export { default as data } from './data.json';",
                "rift://symbol/local/~/javascript/@file/data.json"
            ),
            (
                "export { run } from './tasks.js';",
                "rift://symbol/local/~/javascript/@file/tasks.js"
            ),
        ],
        "{:?}",
        labelled(&result)
    );
    let found = calls(&result, "consumer.js")
        .map(target)
        .collect::<Vec<_>>();
    assert_eq!(found.len(), 1, "{:?}", labelled(&result));
    assert!(found[0].ends_with("tasks.js#run"));
}

#[test]
fn javascript_dynamic_imports_from_commonjs_follow_configured_loader() {
    let source = concat!(
        "const loaded = import('./leaf.js'); import('./leaf'); import('./folder');\n",
        "function load() { return import(`./other.mjs`); }\n",
        "import(name); import('./' + name); import(`./${name}.js`);\n",
    );
    let sources = [
        ("main.cjs", source),
        ("control.mjs", "import('./leaf.js');"),
        ("leaf.js", "export const value = 1;"),
        ("folder/index.js", "export const value = 2;"),
        ("other.mjs", "export const value = 3;"),
    ];
    for (config, dynamic_esm) in DYNAMIC_IMPORT_CONFIGS {
        let metadata = config.map(|config| ("tsconfig.json", config));
        let result = resolution("javascript", &sources, metadata.as_slice(), WORK_MAX);
        let imports = result
            .occurrences
            .iter()
            .filter(|edge| edge.role == ReferenceRole::Import)
            .collect::<Vec<_>>();
        let mut found = imports
            .iter()
            .map(|edge| {
                let path = edge.binding.unit().key().as_str();
                let text = sources
                    .iter()
                    .find(|(from, _)| *from == path)
                    .expect("importing fixture source")
                    .1;
                (path, source_of(edge, text), target(edge))
            })
            .collect::<Vec<_>>();
        found.sort_unstable();
        let mut expected = vec![(
            "control.mjs",
            "'./leaf.js'",
            "rift://symbol/local/~/javascript/@file/leaf.js",
        )];
        if dynamic_esm {
            expected.extend([
                (
                    "main.cjs",
                    "'./leaf.js'",
                    "rift://symbol/local/~/javascript/@file/leaf.js",
                ),
                (
                    "main.cjs",
                    "`./other.mjs`",
                    "rift://symbol/local/~/javascript/@file/other.mjs",
                ),
            ]);
        }
        assert_eq!(found, expected, "{config:?}: {:?}", labelled(&result));
        for edge in imports {
            assert_eq!(
                edge.edge_from.as_ref().expect("importing file").as_str(),
                format!(
                    "rift://symbol/local/~/javascript/@file/{}",
                    edge.binding.unit().key().as_str()
                )
            );
        }
    }
}

#[test]
fn javascript_dynamic_imports_apply_static_package_and_workspace_importer_guards() {
    let source = "import('#leaf'); import('workspace-leaf');";
    for (language, importer) in [
        (rift_syntax::EcmaScriptLanguage::JavaScript, "main.cjs"),
        (rift_syntax::EcmaScriptLanguage::JavaScript, "main.js"),
        (rift_syntax::EcmaScriptLanguage::TypeScript, "main.cts"),
    ] {
        let sources = [
            (importer, source),
            ("control.mjs", "import('#leaf'); import('workspace-leaf');"),
            ("leaf.js", "export const value = 1;"),
            ("packages/leaf/index.mjs", "export const value = 2;"),
        ];
        for (config, dynamic_esm) in DYNAMIC_IMPORT_CONFIGS {
            let mut metadata = vec![
                (
                    "package.json",
                    r##"{"name":"fixture","version":"1.0.0","type":"commonjs","imports":{"#leaf":"./leaf.js"},"workspaces":["packages/*"],"dependencies":{"workspace-leaf":"workspace:*"}}"##,
                ),
                (
                    "packages/leaf/package.json",
                    r#"{"name":"workspace-leaf","version":"1.0.0","type":"module","exports":"./index.mjs"}"#,
                ),
            ];
            if let Some(config) = config {
                metadata.push(("tsconfig.json", config));
            }
            let result = resolution(language.as_str(), &sources, &metadata, WORK_MAX);
            let mut found = result
                .occurrences
                .iter()
                .filter(|edge| edge.role == ReferenceRole::Import)
                .map(|edge| {
                    let path = edge.binding.unit().key().as_str();
                    let text = sources
                        .iter()
                        .find(|(from, _)| *from == path)
                        .expect("importing fixture source")
                        .1;
                    (path, source_of(edge, text), target(edge))
                })
                .collect::<Vec<_>>();
            found.sort_unstable();
            let mut expected = vec![
                (
                    "control.mjs",
                    "'#leaf'",
                    "rift://symbol/local/~/javascript/@file/leaf.js",
                ),
                (
                    "control.mjs",
                    "'workspace-leaf'",
                    "rift://symbol/local/~/javascript/@file/packages/leaf/index.mjs",
                ),
            ];
            if language == rift_syntax::EcmaScriptLanguage::TypeScript || dynamic_esm {
                expected.push((
                    importer,
                    "'#leaf'",
                    "rift://symbol/local/~/javascript/@file/leaf.js",
                ));
            }
            if dynamic_esm {
                expected.push((
                    importer,
                    "'workspace-leaf'",
                    "rift://symbol/local/~/javascript/@file/packages/leaf/index.mjs",
                ));
            }
            assert_eq!(
                found,
                expected,
                "{importer}, {config:?}: {:?}",
                labelled(&result)
            );
        }
    }
}

#[test]
fn javascript_dynamic_imports_require_logical_module_identity() {
    let source = "import('./leaf.js'); import('./unplaced.js');";
    let sources = [
        ("main.mjs", source),
        ("leaf.js", "export const value = 1;"),
        ("unplaced.js", "export const value = 2;"),
    ];
    for config in [None, Some(NODENEXT_CONFIG)] {
        let metadata = config.map(|config| ("tsconfig.json", config));
        let result = resolution_by(
            "javascript",
            &sources,
            metadata.as_slice(),
            WORK_MAX,
            &|graph, documents, namespace, work_max| {
                let unplaced = DocumentPlacement::project_path(documents[2].path)
                    .expect("physical placement without a logical identity");
                let documents = [
                    StaticSource {
                        ..documents[0].clone()
                    },
                    StaticSource {
                        ..documents[1].clone()
                    },
                    StaticSource {
                        placement: &unplaced,
                        ..documents[2].clone()
                    },
                ];
                resolve_unshared(graph, &documents, namespace, work_max)
            },
        );
        let found = result
            .occurrences
            .iter()
            .filter(|edge| edge.role == ReferenceRole::Import)
            .map(|edge| (source_of(edge, source), target(edge)))
            .collect::<Vec<_>>();
        assert_eq!(
            found,
            [(
                "'./leaf.js'",
                "rift://symbol/local/~/javascript/@file/leaf.js"
            )],
            "{config:?}: {:?}",
            labelled(&result)
        );
    }
}

#[test]
fn javascript_dynamic_import_edges_cover_js_ts_jsx_and_tsx() {
    let source = "import('./leaf.js'); import(`./leaf.js`); import(name); import(`./${name}.js`);";
    for (language, path) in [
        ("javascript", "main.js"),
        ("javascript", "main.jsx"),
        ("typescript", "main.ts"),
        ("typescript", "main.tsx"),
    ] {
        let result = resolution(
            language,
            &[(path, source), ("leaf.js", "export const value = 1;")],
            &[("tsconfig.json", NODENEXT_CONFIG)],
            WORK_MAX,
        );
        let found = result
            .occurrences
            .iter()
            .filter(|edge| {
                edge.role == ReferenceRole::Import && edge.binding.unit().key().as_str() == path
            })
            .map(|edge| (source_of(edge, source), target(edge)))
            .collect::<Vec<_>>();
        assert_eq!(
            found,
            [
                (
                    "'./leaf.js'",
                    "rift://symbol/local/~/javascript/@file/leaf.js"
                ),
                (
                    "`./leaf.js`",
                    "rift://symbol/local/~/javascript/@file/leaf.js"
                ),
            ],
            "{path}: {:?}",
            labelled(&result)
        );
    }
}

#[test]
fn typescript_1738_esm_imports_and_reexports_keep_exact_runtime_files() {
    let source = "import { run } from './bridge.mjs'; export function use() { run(); }";
    let result = resolution(
        "typescript",
        &[
            ("main.mts", source),
            ("bridge.mts", "export { run } from './tasks.js';"),
            ("tasks.js", "export function run() {}"),
            ("tasks/index.ts", "export function run() {}"),
        ],
        &[
            ("tsconfig.json", r#"{"extends":"./base.json"}"#),
            (
                "base.json",
                "{ // inherited mode\n \"compilerOptions\": {\"moduleResolution\": \"nodenext\",}, }",
            ),
        ],
        WORK_MAX,
    );
    let found = calls(&result, "main.mts").collect::<Vec<_>>();
    assert_eq!(found.len(), 1, "{:?}", labelled(&result));
    assert!(target(found[0]).ends_with("tasks.js#run"));
}

#[test]
fn typescript_1738_importers_resolve_commonjs_extensionless_and_explicit_esm_files() {
    let common = "import { run } from './tasks'; export function use() { run(); }";
    let esm = "import { run } from './tasks.js'; export function use() { run(); }";
    let body = "export function run() {}";
    let sources = [
        ("main.cts", common),
        ("main.mts", esm),
        ("tasks", body),
        ("tasks.js", body),
    ];
    let mut parsed = parse_sources(&[
        ("main.cts", common),
        ("main.mts", esm),
        ("tasks.js", body),
        ("tasks.js", body),
    ]);
    parsed[2].0 = ProjectPath::new("tasks").expect("extensionless path");
    let result = resolution_from_parsed(
        "typescript",
        &sources,
        &[(
            "tsconfig.json",
            r#"{"compilerOptions":{"moduleResolution":"node16"}}"#,
        )],
        WORK_MAX,
        &parsed,
        &resolve_unshared,
    );
    for (from, expected) in [("main.cts", "tasks#run"), ("main.mts", "tasks.js#run")] {
        let found = calls(&result, from).map(target).collect::<Vec<_>>();
        assert_eq!(found.len(), 1, "{:?}", labelled(&result));
        assert!(found[0].ends_with(expected), "{found:?}");
    }
}

#[test]
fn javascript_1738_esm_uses_explicit_files_among_extensionless_imports() {
    let source = "import { run } from './tasks.js'; import { decoy } from './other'; export function use() { run(); decoy(); }";
    let sources = [
        ("main.js", source),
        ("tasks.js", "export function run() {}"),
        ("other", "export function decoy() {}"),
        ("other.js", "export function decoy() {}"),
        ("other/index.js", "export function decoy() {}"),
    ];
    let mut parsed = parse_sources(&[
        sources[0],
        sources[1],
        ("other.js", sources[2].1),
        sources[3],
        sources[4],
    ]);
    parsed[2].0 = ProjectPath::new("other").expect("extensionless path");
    // Node ESM file lookup applies to JavaScript under nodenext: `./other` names no file.
    let result = resolution_from_parsed(
        "javascript",
        &sources,
        &[
            ("package.json", r#"{"type":"module"}"#),
            ("tsconfig.json", NODENEXT_CONFIG),
        ],
        WORK_MAX,
        &parsed,
        &resolve_unshared,
    );
    let found = calls(&result, "main.js").map(target).collect::<Vec<_>>();
    assert_eq!(found.len(), 1, "{:?}", labelled(&result));
    assert!(found[0].ends_with("tasks.js#run"));
    // With no config, as in a bundler project, `./other` still probes extensions.
    for configs in [
        &[("package.json", r#"{"type":"module"}"#)][..],
        &[
            ("package.json", r#"{"type":"module"}"#),
            (
                "tsconfig.json",
                r#"{"compilerOptions":{"moduleResolution":"bundler"}}"#,
            ),
        ][..],
    ] {
        let probed = resolution(
            "javascript",
            &[sources[0], sources[1], sources[3]],
            configs,
            WORK_MAX,
        );
        let found = calls(&probed, "main.js").map(target).collect::<Vec<_>>();
        assert_eq!(found.len(), 2, "{configs:?}: {:?}", labelled(&probed));
        assert!(found.iter().any(|found| found.ends_with("tasks.js#run")));
        assert!(found.iter().any(|found| found.ends_with("other.js#decoy")));
    }
    let common = resolution(
        "javascript",
        &[
            ("main.cjs", "const run = require('./tasks').run; run();"),
            ("tasks.js", "function run() {} module.exports = {run};"),
        ],
        &[("package.json", r#"{"type":"commonjs"}"#)],
        WORK_MAX,
    );
    let found = calls(&common, "main.cjs").map(target).collect::<Vec<_>>();
    assert_eq!(found.len(), 1, "{:?}", labelled(&common));
    assert!(found[0].ends_with("tasks.js#run"));
}

#[test]
fn typescript_1738_esm_private_imports_substitute_the_written_extension() {
    let source = "import { run } from '#run'; export function use() { run(); }";
    let result = resolution(
        "typescript",
        &[
            ("main.mts", source),
            ("tasks.ts", "export function run() {}"),
            ("tasks/index.ts", "export function run() {}"),
        ],
        &[
            (
                "tsconfig.json",
                r#"{"compilerOptions":{"moduleResolution":"node16"}}"#,
            ),
            (
                "package.json",
                r##"{"name":"fixture","version":"1.0.0","type":"module","imports":{"#run":"./tasks.js"}}"##,
            ),
        ],
        WORK_MAX,
    );
    let found = calls(&result, "main.mts").collect::<Vec<_>>();
    assert_eq!(found.len(), 1, "{:?}", labelled(&result));
    assert!(target(found[0]).ends_with("tasks.ts#run"));
}

#[test]
fn javascript_1738_esm_reexports_keep_runtime_module_lookup() {
    let source = "import { run } from './bridge.js'; export function use() { run(); }";
    let result = resolution(
        "javascript",
        &[
            ("main.js", source),
            ("bridge.js", "export { run } from './tasks.js';"),
            ("tasks.js", "export function run() {}"),
        ],
        &[
            ("package.json", r#"{"type":"module"}"#),
            (
                "tsconfig.json",
                r#"{"compilerOptions":{"moduleResolution":"nodenext"}}"#,
            ),
        ],
        WORK_MAX,
    );
    let found = calls(&result, "main.js").collect::<Vec<_>>();
    assert_eq!(found.len(), 1, "{:?}", labelled(&result));
    assert!(target(found[0]).ends_with("tasks.js#run"));
}

#[test]
fn typescript_1738_relative_imports_use_the_compiler_and_importer_modes() {
    let source = "import { run } from './folder'; import { direct } from './file.mjs'; export function use() { run(); direct(); }";
    for (options, importer, package, expected_calls) in [
        (r#"{"moduleResolution":"node16"}"#, "main.d.ts", "module", 1),
        (
            r#"{"moduleResolution":"nodenext"}"#,
            "main.d.mts",
            "commonjs",
            1,
        ),
        (
            r#"{"moduleResolution":"node16"}"#,
            "main.mts",
            "commonjs",
            1,
        ),
        (r#"{"module":"nodenext"}"#, "main.ts", "module", 1),
        (
            r#"{"moduleResolution":"nodenext"}"#,
            "main.d.cts",
            "module",
            2,
        ),
        (
            r#"{"moduleResolution":"node16"}"#,
            "main.d.ts",
            "commonjs",
            2,
        ),
        (
            r#"{"moduleResolution":"bundler"}"#,
            "main.d.mts",
            "module",
            2,
        ),
        (
            r#"{"moduleResolution":"node10"}"#,
            "main.d.mts",
            "module",
            2,
        ),
    ] {
        let config = format!(r#"{{"compilerOptions":{options}}}"#);
        let manifest = format!(r#"{{"type":"{package}"}}"#);
        let result = resolution(
            "typescript",
            &[
                (importer, source),
                ("folder/main.d.ts", "export declare function run(): number;"),
                ("folder/main.ts", "export function run() { return 1; }"),
                (
                    "folder/index.d.ts",
                    "export declare function run(): number;",
                ),
                ("file.mts", "export function direct() { return 1; }"),
            ],
            &[
                ("tsconfig.json", Box::leak(config.into_boxed_str())),
                ("package.json", Box::leak(manifest.into_boxed_str())),
                (
                    "folder/package.json",
                    r#"{"type":"commonjs","types":"main.d.ts","main":"main.js"}"#,
                ),
            ],
            WORK_MAX,
        );
        assert_eq!(
            calls(&result, importer).count(),
            expected_calls,
            "{options}, {importer}, {package}: {:?}",
            labelled(&result)
        );
        assert!(calls(&result, importer).any(|edge| target(edge).ends_with("file.mts#direct")));
    }
}

#[test]
fn test_typescript_merged_type_alias_keeps_raw_property_containment() {
    let source = "declare namespace Config {
  namespace Options { export type Mode = 'strict'; }
  export type Options = {
    charset?: string;
    allowArbitraryExtensions?: boolean;
  };
  namespace Ambiguous { export type Yes = true; }
  namespace Ambiguous { export type No = false; }
  export type Ambiguous = { other?: string };
}
";
    let path = "main.d.ts";
    let result = resolution("typescript", &[(path, source)], &[], WORK_MAX);
    for (container, name, declaration) in [
        ("Options", "charset", "charset?: string"),
        (
            "Options",
            "allowArbitraryExtensions",
            "allowArbitraryExtensions?: boolean",
        ),
    ] {
        let child = format!("#Config/{container}/{name}");
        let expected_parent = format!("#Config/{container}");
        let mut matches = result.occurrences.iter().filter(|edge| {
            edge.edge_kind == Some(rift_protocol::read::EdgeKind::Contains)
                && target(edge).ends_with(&child)
        });
        let edge = matches.next().expect("stored containment occurrence");
        assert!(matches.next().is_none());
        assert!(
            edge.edge_from
                .as_ref()
                .expect("authored alias container")
                .as_str()
                .ends_with(&expected_parent)
        );
        assert_eq!(source_of(edge, source), name);
        let binding = edge
            .target_binding
            .as_ref()
            .expect("authored property binding");
        assert_eq!(binding.unit().key().as_str(), path);
        let start = usize::try_from(binding.range().start()).expect("property start");
        let end = usize::try_from(binding.range().end()).expect("property end");
        assert_eq!(&source[start..end], declaration);
    }

    for (suffix, name) in [
        ("#Config/Options/Mode", "Mode"),
        ("#Config/Ambiguous/other", "other"),
    ] {
        let edge = result
            .occurrences
            .iter()
            .find(|edge| {
                edge.edge_kind == Some(rift_protocol::read::EdgeKind::Contains)
                    && target(edge).ends_with(suffix)
                    && source_of(edge, source) == name
            })
            .expect("existing fallback containment");
        assert!(
            edge.edge_from
                .as_ref()
                .expect("file module")
                .as_str()
                .ends_with("main.d.ts")
        );
    }
}

#[test]
fn javascript_empty_analysis_completes_without_an_unresolved_site() {
    let result = resolution(
        "javascript",
        &[("empty.mjs", "export function idle() {}")],
        &[],
        WORK_MAX,
    );
    assert_eq!(result.occurrences.len(), 1);
    assert_eq!(
        result.occurrences[0].edge_kind,
        Some(rift_protocol::read::EdgeKind::Contains)
    );
    assert_eq!(result.analyzed_sources, 1);
    assert_eq!(result.unavailable_sources, 0);
    assert_eq!(result.unresolved_sites, 0);
    assert!(!result.exhausted);
}

/// Resolves the files one after another in path order, each with what is left of the pass
/// budget or its own share, whichever is less: the pass the join of separately resolved
/// files must equal.
fn resolved_in_one_pass(
    file_work: super::FileWork,
    graph: &rift_provider::NormalizedGraph,
    documents: &[StaticSource<'_>],
    input: &ModulePlacementInput<'_>,
    work_max: usize,
) -> StaticResolution {
    super::resolve_by(
        graph,
        (documents, &[]),
        input,
        work_max,
        |index, work, resolution| {
            for file in index.files.values() {
                if !work.charge() {
                    break;
                }
                let left = work.budget.remaining();
                let share = file_work.max(file);
                let apart = index.resolve_file_apart(file, left.min(share), &resolution.edge_calls);
                work.exhausted = apart.exhausted && left < share;
                let over_share = apart.exhausted && !work.exhausted;
                work.budget = rift_core::LoopBudget::new(left - apart.used);
                resolution.join(file, apart.resolution, over_share);
                if work.exhausted {
                    break;
                }
            }
        },
    )
}

/// Resolves the files across the pool with `file_work` as each file's share.
fn resolved_apart(
    file_work: super::FileWork,
    graph: &rift_provider::NormalizedGraph,
    documents: &[StaticSource<'_>],
    input: &ModulePlacementInput<'_>,
    work_max: usize,
) -> StaticResolution {
    super::resolve_by(
        graph,
        (documents, &[]),
        input,
        work_max,
        |index, work, resolution| index.resolve_files(file_work, work, resolution),
    )
}

const APART_SOURCES: [(&str, &str); 4] = [
    (
        "a.ts",
        "import { leaf } from './b.js'; export function root(input: Box) { leaf(); input.read(); eval('x'); } interface Box { read(): void; }",
    ),
    (
        "b.ts",
        "export function leaf() { helper(); helper(); } function helper() { const value = { count: 1 }; return value.count; }",
    ),
    (
        "c.ts",
        "import { root } from './a.js'; class Base { run() {} } class Derived extends Base { run() { root(undefined as never); this.run(); } }",
    ),
    ("d.ts", "function {"),
];

#[test]
fn files_resolved_apart_equal_one_pass_under_every_budget() {
    let parsed = parse_sources(&APART_SOURCES);
    let captured = super::FileWork::CAPTURED;
    let printed = |work_max, pass: Pass<'_>| {
        let result =
            resolution_from_parsed("typescript", &APART_SOURCES, &[], work_max, &parsed, pass);
        (result.exhausted, format!("{result:?}"))
    };
    let one_pass: Pass<'_> = &|graph, documents, input, work_max| {
        resolved_in_one_pass(captured, graph, documents, input, work_max)
    };
    let mut budgets = 0_usize;
    for work_max in 0..WORK_MAX {
        let (exhausted, expected) = printed(work_max, one_pass);
        assert_eq!(
            printed(work_max, &resolve_unshared).1,
            expected,
            "work_max={work_max}"
        );
        budgets += 1;
        if !exhausted {
            break;
        }
    }
    // The sweep covers a budget ending inside the index, inside each file, and none.
    assert!(budgets > APART_SOURCES.len(), "budgets={budgets}");
    let (exhausted, complete) = printed(WORK_MAX, one_pass);
    assert!(!exhausted);
    assert_eq!(printed(WORK_MAX, &resolve_unshared).1, complete);
    assert!(complete.contains("role: Call"), "{complete}");
}

fn resolve_replayed(
    sources: &[(&str, &str)],
    parsed: &[ParsedSource],
    work_max: usize,
    previous: Option<&super::StaticReplay>,
) -> StaticResolution {
    resolution_from_parsed(
        "typescript",
        sources,
        &[],
        work_max,
        parsed,
        &|graph, documents, namespace, work_max| {
            super::resolve_reusing(graph, documents, &[], namespace, work_max, previous)
        },
    )
}

/// Compare every output and coverage field without comparing the retained inputs.
fn compare_replayed(
    sources: &[(&str, &str)],
    parsed: &[ParsedSource],
    work_max: usize,
    previous: Option<&super::StaticReplay>,
) -> (
    StaticResolution,
    Option<std::sync::Arc<super::StaticReplay>>,
) {
    let cold = resolution_from_parsed(
        "typescript",
        sources,
        &[],
        work_max,
        parsed,
        &resolve_unshared,
    );
    let mut warm = resolve_replayed(sources, parsed, work_max, previous);
    let replay = warm.replay.take();
    assert_eq!(
        format!("{warm:?}"),
        format!("{cold:?}"),
        "work_max={work_max}"
    );
    (warm, replay)
}

#[test]
fn captured_static_replay_matches_the_bounded_pass() {
    let parsed = parse_sources(&APART_SOURCES);
    let complete = resolve_replayed(&APART_SOURCES, &parsed, WORK_MAX, None);
    let replay = complete.replay.as_deref().expect("retained primary passes");
    let mut reused = 0;
    for work_max in 0..WORK_MAX {
        let (result, first) = compare_replayed(&APART_SOURCES, &parsed, work_max, Some(replay));
        let (_, second) = compare_replayed(&APART_SOURCES, &parsed, work_max, first.as_deref());
        reused += second.as_deref().map_or(0, |replay| replay.reused);
        if !result.exhausted {
            break;
        }
    }
    assert!(reused > 0, "warm comparison must exercise replay");
}

#[test]
fn saturated_replay_resolves_an_unchanged_unretained_file_without_readmitting_it() {
    let parsed = parse_sources(&APART_SOURCES);
    let mut complete = resolve_replayed(&APART_SOURCES, &parsed, WORK_MAX, None);
    let held = complete.replay.as_mut().expect("retained primary passes");
    std::sync::Arc::get_mut(held)
        .expect("unpublished cache")
        .saturate_without("b.ts");

    let (_, next) = compare_replayed(&APART_SOURCES, &parsed, WORK_MAX, Some(held.as_ref()));
    assert!(!next.expect("warm pass keeps replay").holds_primary("b.ts"));
}

#[test]
fn shared_probe_admission_evicts_a_file_without_losing_the_remaining_proof() {
    const SOURCES: [(&str, &str); 4] = [
        ("a.ts", "import { leaf } from './leaf.js'; leaf();"),
        ("b.ts", "import { leaf } from './leaf.js'; leaf();"),
        ("c.ts", "import { leaf } from './leaf.js'; leaf();"),
        ("leaf.ts", "export function leaf() {}"),
    ];
    let parsed = parse_sources(&SOURCES);
    let full = resolve_replayed(&SOURCES, &parsed, WORK_MAX, None);
    let full_cache = full.replay.as_deref().expect("all fixture files fit");
    assert!(full_cache.shares_probe("b.ts", "c.ts"));
    let maximum = full_cache.limit_for_primary(&["b.ts", "c.ts"]);
    let run = |previous| {
        resolution_from_parsed(
            "typescript",
            &SOURCES,
            &[],
            WORK_MAX,
            &parsed,
            &|graph, documents, namespace, budget| {
                super::resolve_by(
                    graph,
                    (documents, &[]),
                    namespace,
                    budget,
                    |index, work, resolution| {
                        let mut replay =
                            super::replay::Replay::new(index, namespace, true, previous, None);
                        replay.set_retained_bytes_max(maximum);
                        index.resolve_files_using(
                            super::FileWork::CAPTURED,
                            work,
                            resolution,
                            Some(replay),
                        );
                    },
                )
            },
        )
    };
    let cold = resolution_from_parsed(
        "typescript",
        &SOURCES,
        &[],
        WORK_MAX,
        &parsed,
        &resolve_unshared,
    );
    let mut bounded = run(None);
    let prior = bounded.replay.take().expect("bounded cache");
    assert_eq!(format!("{bounded:?}"), format!("{cold:?}"));
    assert!(!prior.holds_primary("a.ts"));
    assert!(prior.holds_primary("b.ts"));
    assert!(prior.holds_primary("c.ts"));
    assert!(prior.shares_probe("b.ts", "c.ts"));
    assert_eq!(prior.reserved_ecmascript_files, 2);

    let mut warm = run(Some(&prior));
    let next = warm.replay.take().expect("next cache");
    assert_eq!(format!("{warm:?}"), format!("{cold:?}"));
    assert!(next.reused >= 2);
    assert!(next.shares_probe("b.ts", "c.ts"));
    assert!(prior.has_live_primary_rows("b.ts"));
    assert!(
        bounded
            .occurrences
            .shares_primary_at(&warm.occurrences, "b.ts")
    );
    drop(bounded);
    assert!(prior.has_live_primary_rows("b.ts"));
    drop(warm);
    assert!(!prior.has_live_primary_rows("b.ts"));
    let mut recreated = run(Some(&prior));
    let replay = recreated.replay.take().expect("fallback replay");
    assert_eq!(replay.reused, 0);
    assert!(replay.has_live_primary_rows("b.ts"));
    assert_eq!(format!("{recreated:?}"), format!("{cold:?}"));
}

#[test]
fn declined_file_memoizes_occurrence_targets_without_retaining_a_result() {
    const SOURCE: [(&str, &str); 1] = [(
        "main.ts",
        "function leaf() {} export function run() { leaf(); leaf(); leaf(); }",
    )];
    let parsed = parse_sources(&SOURCE);
    let mut initial = resolve_replayed(&SOURCE, &parsed, WORK_MAX, None);
    let held = initial.replay.as_mut().expect("retained file");
    std::sync::Arc::get_mut(held)
        .expect("unpublished cache")
        .saturate_without("main.ts");

    let (answer, replay) = compare_replayed(&SOURCE, &parsed, WORK_MAX, Some(held.as_ref()));
    assert_eq!(calls(&answer, SOURCE[0].0).count(), 3);
    let replay = replay.expect("current file resolution");
    assert!(!replay.holds_primary("main.ts"));
    assert!(replay.unrecorded_typescript_location_hits >= 2);
}

#[test]
fn captured_static_replay_invalidates_missing_and_ambiguous_module_files() {
    type Revision = (&'static [(&'static str, &'static str)], Option<u64>);
    const CALLER: (&str, &str) = (
        "main.ts",
        "import { leaf } from './leaf.js'; export function root() { leaf(); }",
    );
    const UNRELATED: (&str, &str) = (
        "other.ts",
        "function local() {} export function unrelated() { local(); }",
    );
    const LEAF: (&str, &str) = ("leaf.ts", "export function leaf() {}");
    const ALTERNATIVE: (&str, &str) = ("leaf.tsx", "export function leaf() {}");
    const MOVED: (&str, &str) = (
        "leaf.ts",
        "

export function leaf() {}",
    );
    let fixed = parse_sources(&[CALLER, UNRELATED]);
    let revisions: &[Revision] = &[
        (&[CALLER, UNRELATED], None),
        (&[CALLER, UNRELATED, LEAF], Some(7)),
        (&[CALLER, UNRELATED, LEAF, ALTERNATIVE], None),
        (&[CALLER, UNRELATED, MOVED], Some(9)),
        (&[CALLER, UNRELATED], None),
    ];
    let mut prior: Option<StaticResolution> = None;
    let leaf = parse_sources(&[LEAF]);
    for &(sources, expected) in revisions {
        let mut parsed = fixed.clone();
        for source in &sources[fixed.len()..] {
            if *source == LEAF {
                parsed.extend(leaf.iter().cloned());
            } else {
                parsed.extend(parse_sources(std::slice::from_ref(source)));
            }
        }
        let previous = prior.as_ref().and_then(|view| view.replay.as_deref());
        let (mut answer, next) = compare_replayed(sources, &parsed, WORK_MAX, previous);
        let local = calls(&answer, CALLER.0).collect::<Vec<_>>();
        let offset = local.first().map(|call| {
            let binding = call.target_binding.as_ref().expect("bound target");
            assert_eq!(binding.unit().key().as_str(), LEAF.0);
            binding.range().start()
        });
        assert_eq!(local.len(), usize::from(expected.is_some()));
        assert_eq!(offset, expected);
        if prior.is_some() {
            assert!(next.as_deref().expect("next primary passes").reused > 0);
        }
        answer.replay = next;
        prior = Some(answer);
    }
}

#[test]
fn captured_static_replay_follows_an_installed_package_entry_language() {
    const IMPORTER: (&str, &str) = (
        "src/app.ts",
        "import { run } from \"pkg\";\nexport function go() { run(); }\n",
    );
    const APP: (&str, &str) = (
        "package.json",
        "{\"name\":\"app\",\"dependencies\":{\"pkg\":\"^1\"}}",
    );
    let parsed = parse_sources(&[IMPORTER]);
    let mut previous: Option<std::sync::Arc<super::StaticReplay>> = None;
    // Only the installed manifest changes: the importer's source and syntax stay the same.
    for (entry, target) in [
        ("./entry.js", "rift://symbol/npm/pkg/~/javascript/pkg#run"),
        ("./entry.ts", "rift://symbol/npm/pkg/~/typescript/pkg#run"),
    ] {
        let manifest = format!("{{\"name\":\"pkg\",\"exports\":\"{entry}\"}}");
        let metadata = [
            APP,
            (
                "node_modules/pkg/package.json",
                Box::leak(manifest.into_boxed_str()),
            ),
        ];
        let cold = resolution_from_parsed(
            "typescript",
            &[IMPORTER],
            &metadata,
            WORK_MAX,
            &parsed,
            &resolve_unshared,
        );
        let mut warm = resolution_from_parsed(
            "typescript",
            &[IMPORTER],
            &metadata,
            WORK_MAX,
            &parsed,
            &|graph, documents, namespace, work_max| {
                super::resolve_reusing(
                    graph,
                    documents,
                    &[],
                    namespace,
                    work_max,
                    previous.as_deref(),
                )
            },
        );
        let replay = warm.replay.take();
        assert_eq!(format!("{warm:?}"), format!("{cold:?}"), "{entry}");
        assert!(
            warm.external
                .iter()
                .any(|occurrence| occurrence.target.as_str() == target),
            "{entry}: {:?}",
            warm.external
        );
        previous = replay;
    }
}

#[test]
fn captured_static_replay_rechecks_targets_in_the_new_provider_revision() {
    const SOURCES: [(&str, &str); 3] = [
        (
            "main.ts",
            "import { leaf } from './leaf.js'; export function run() { leaf(); }",
        ),
        ("leaf.ts", "export function leaf() {}"),
        ("other.ts", "export function other() {}"),
    ];
    let parsed = parse_sources(&SOURCES);
    let initial = resolve_replayed(&SOURCES, &parsed, WORK_MAX, None);
    let previous = initial.replay.as_deref().expect("retained primary passes");
    let initial = calls(&initial, SOURCES[0].0).next().expect("initial call");
    let original = target(initial).to_owned();
    let replacement = rift_protocol::identity::SymbolFqdn::parse(
        "rift://symbol/local/~/typescript/@file/leaf.ts#replacement",
    )
    .expect("replacement identity");
    resolution_from_parsed(
        "typescript",
        &SOURCES,
        &[],
        WORK_MAX,
        &parsed,
        &|_, documents, namespace, work_max| {
            // Normalize with a different target identity while the resolver sees the same
            // file facts and placement. This exercises the graph dependency independently.
            let placed = documents
                .iter()
                .map(|document| {
                    let mut placement = document.placement.clone();
                    if document.path.as_str() == SOURCES[1].0 {
                        placement =
                            placement.with_identity_anchors(std::collections::BTreeMap::from([(
                                "leaf".to_owned(),
                                replacement.clone(),
                            )]));
                    }
                    PlacedFacts {
                        facts: document.facts,
                        path: document.path,
                        placement,
                    }
                })
                .collect::<Vec<_>>();
            let graph = WorkspaceSemantics::build_facts_placed(&placed, 8, None)
                .expect("new provider")
                .semantics;
            let mut warm = super::resolve_reusing(
                graph.graph(),
                documents,
                &[],
                namespace,
                work_max,
                Some(previous),
            );
            let cold = resolve_unshared(graph.graph(), documents, namespace, work_max);
            let replay = warm.replay.take().expect("new primary passes");
            assert!(replay.reused > 0);
            assert_eq!(replay.carried_graph_reads, 0);

            assert_eq!(format!("{warm:?}"), format!("{cold:?}"));
            let current = calls(&warm, SOURCES[0].0).next().expect("current call");
            assert_ne!(target(current), original);
            assert_eq!(target(current), replacement.as_str());
            warm
        },
    );
}

#[test]
fn captured_replay_uses_only_exact_carried_graph_witnesses() {
    const SOURCES: [(&str, &str); 3] = [
        (
            "main.ts",
            "import { leaf } from './leaf.js'; export function run() { leaf(); }",
        ),
        ("leaf.ts", "export function leaf() {}"),
        (
            "other.ts",
            "function own() {} export function other() { own(); }",
        ),
    ];
    let parsed = parse_sources(&SOURCES);
    resolution_from_parsed(
        "typescript",
        &SOURCES,
        &[],
        WORK_MAX,
        &parsed,
        &|first_graph, documents, namespace, budget| {
            let first =
                super::resolve_reusing(first_graph, documents, &[], namespace, budget, None);
            let first_replay = first.replay.as_deref().expect("first replay");
            assert_eq!(calls(&first, SOURCES[0].0).count(), 1);
            let placed = |without_leaf: bool| {
                documents
                    .iter()
                    .filter(|document| !without_leaf || document.path.as_str() != SOURCES[1].0)
                    .map(|document| PlacedFacts {
                        facts: document.facts,
                        path: document.path,
                        placement: document.placement.clone(),
                    })
                    .collect::<Vec<_>>()
            };
            let graph = |revision, prior, without_leaf| {
                WorkspaceSemantics::build_facts_placed(&placed(without_leaf), revision, prior)
                    .expect("normalized graph")
                    .semantics
            };
            let check = |next: &rift_provider::NormalizedGraph,
                         previous: &super::StaticReplay,
                         uses_proof,
                         calls_expected| {
                let mut warm =
                    super::resolve_reusing(next, documents, &[], namespace, budget, Some(previous));
                let cold = resolve_unshared(next, documents, namespace, budget);
                let replay = warm.replay.take().expect("next replay");
                assert_eq!(replay.carried_graph_reads != 0, uses_proof);
                assert_eq!(calls(&warm, SOURCES[0].0).count(), calls_expected);
                assert_eq!(format!("{warm:?}"), format!("{cold:?}"));
                replay
            };
            let carried = graph(8, Some(first_graph), false);
            assert_eq!(carried.graph().group_work().0, "carried");
            let next = check(carried.graph(), first_replay, true, 1);
            assert!(next.shares_graph_reads(first_replay));

            // Equivalent rows in another allocation cannot prove the origin of a replay.
            let other = graph(7, None, false);
            let other_carried = graph(8, Some(other.graph()), false);
            assert_eq!(other_carried.graph().group_work().0, "carried");
            check(other_carried.graph(), first_replay, false, 1);

            // Change only normalized admission so source stamps alone would miss the change.
            let removed = graph(8, Some(first_graph), true);
            assert_eq!(removed.graph().group_work().0, "carried");
            let removed_replay = check(removed.graph(), first_replay, true, 0);
            assert!(!removed_replay.shares_graph_reads(first_replay));
            let added = graph(9, Some(removed.graph()), false);
            assert_eq!(added.graph().group_work().0, "carried");
            check(added.graph(), &removed_replay, true, 1);
            first
        },
    );
}

#[test]
fn small_graph_changes_keep_primary_admission_without_reusing_stale_files() {
    const SOURCES: [(&str, &str); 3] = [
        (
            "a.ts",
            "import { leaf } from './leaf.js'; export function runA() { leaf(); }",
        ),
        (
            "b.ts",
            "import { leaf } from './leaf.js'; export function runB() { leaf(); }",
        ),
        ("leaf.ts", "export function leaf() {}"),
    ];
    let parsed = parse_sources(&SOURCES);
    resolution_from_parsed(
        "typescript",
        &SOURCES,
        &[],
        WORK_MAX,
        &parsed,
        &|_, documents, namespace, budget| {
            let placed = |include_leaf| {
                documents
                    .iter()
                    .filter(|document| include_leaf || document.path.as_str() != SOURCES[2].0)
                    .map(|document| PlacedFacts {
                        facts: document.facts,
                        path: document.path,
                        placement: document.placement.clone(),
                    })
                    .collect::<Vec<_>>()
            };
            let mut last = StaticResolution::default();
            for had_leaf in [true, false] {
                let prior_graph =
                    WorkspaceSemantics::build_facts_placed(&placed(had_leaf), 7, None)
                        .expect("previous graph")
                        .semantics;
                let mut prior = super::resolve_reusing(
                    prior_graph.graph(),
                    documents,
                    &[],
                    namespace,
                    budget,
                    None,
                )
                .replay
                .expect("previous primary passes");
                let held = std::sync::Arc::get_mut(&mut prior).expect("unpublished replay");
                assert!(held.holds_primary("a.ts"));
                held.saturate_without("b.ts");

                let next = WorkspaceSemantics::build_facts_placed(
                    &placed(!had_leaf),
                    8,
                    Some(prior_graph.graph()),
                )
                .expect("updated graph")
                .semantics;
                let mut warm = super::resolve_reusing(
                    next.graph(),
                    documents,
                    &[],
                    namespace,
                    budget,
                    Some(&prior),
                );
                let cold = resolve_unshared(next.graph(), documents, namespace, budget);
                let replay = warm.replay.take().expect("updated primary passes");
                assert!(replay.holds_primary("a.ts"));
                assert!(!replay.holds_primary("b.ts"));
                assert_eq!(format!("{warm:?}"), format!("{cold:?}"));
                for (path, _) in &SOURCES[..2] {
                    assert_eq!(calls(&warm, path).count(), usize::from(!had_leaf));
                }
                last = warm;
            }
            last
        },
    );
}

#[test]
fn deferred_rust_passes_replay_while_their_reads_hold() {
    const RUST: [(&str, &str); 2] = [
        (
            "src/lib.rs",
            "mod leaf; macro_rules! twice { ($e:expr) => { $e; $e }; } \
             #[macro_export] macro_rules! shout { () => {}; } \
             pub fn root() { let local = 1; let _ = local; twice!(leaf::run()); }",
        ),
        (
            "src/leaf.rs",
            "use crate::shout; pub fn run() { let value = 2; let _ = value; shout!(); }",
        ),
    ];
    const BEFORE: (&str, &str) = ("other.ts", "export function before() {}");
    const AFTER: (&str, &str) = ("other.ts", "export function after() {}");
    const MANIFEST: (&str, &str) = (
        "Cargo.toml",
        "[package]\nname = 'replay'\nversion = '0.1.0'\n",
    );
    let rust = parse_sources(&RUST);
    // Budgets that end the pass inside the deferred passes, and one that does not.
    for budget in (0..600).step_by(3).chain([WORK_MAX]) {
        let mut previous: Option<std::sync::Arc<super::StaticReplay>> = None;
        for (step, other) in [BEFORE, AFTER, BEFORE].into_iter().enumerate() {
            let sources = [RUST[0], RUST[1], other];
            let mut parsed = rust.clone();
            parsed.extend(parse_sources(&[other]));
            let held = previous.clone();
            let mut warm = resolution_from_parsed(
                "rust",
                &sources,
                &[MANIFEST],
                budget,
                &parsed,
                &|graph, documents, namespace, work_max| {
                    super::resolve_reusing(
                        graph,
                        documents,
                        &[],
                        namespace,
                        work_max,
                        held.as_deref(),
                    )
                },
            );
            let cold = resolution_from_parsed(
                "rust",
                &sources,
                &[MANIFEST],
                budget,
                &parsed,
                &resolve_unshared,
            );
            let retained = warm.replay.take();
            assert_eq!(
                format!("{warm:?}"),
                format!("{cold:?}"),
                "step {step} under {budget}"
            );
            if budget == WORK_MAX && step > 0 {
                let retained = retained.as_deref().expect("retained Rust passes");
                // Paths in both files, then the textual macro call and the macro import.
                assert!(
                    retained.reused_rust_passes >= retained.reused_rust_paths + 2,
                    "step {step}: {} of {}",
                    retained.reused_rust_passes,
                    retained.reused_rust_paths
                );
            }
            previous = retained;
        }
    }
}

#[test]
fn captured_rust_replay_keeps_the_namespace_and_configuration_current() {
    const BASE: [(&str, &str); 2] = [
        ("src/lib.rs", "mod leaf; pub fn root() { leaf::run(); }"),
        (
            "src/leaf.rs",
            r#"#[cfg(feature = "enabled")] pub fn run() {}"#,
        ),
    ];
    const BEFORE: (&str, &str) = ("other.ts", "export function before() {}");
    const AFTER: (&str, &str) = ("other.ts", "export function after() {}");
    const OFF: (&str, &str) = (
        "Cargo.toml",
        "[package]\nname = 'replay'\nversion = '0.1.0'\n[features]\nenabled = []\n",
    );
    const ON: (&str, &str) = (
        "Cargo.toml",
        "[package]\nname = 'replay'\nversion = '0.1.0'\n[features]\ndefault = ['enabled']\nenabled = []\n",
    );
    let rust = parse_sources(&BASE);
    let mut previous: Option<StaticResolution> = None;
    for (other, manifest, reuse, declared) in [
        (BEFORE, OFF, 0, false),
        (AFTER, OFF, 2, false),
        (AFTER, ON, 0, true),
    ] {
        let sources = [BASE[0], BASE[1], other];
        let mut parsed = rust.clone();
        parsed.extend(parse_sources(&[other]));
        let mut warm = resolution_from_parsed(
            "rust",
            &sources,
            &[manifest],
            WORK_MAX,
            &parsed,
            &|graph, documents, namespace, work_max| {
                super::resolve_reusing(
                    graph,
                    documents,
                    &[],
                    namespace,
                    work_max,
                    previous.as_ref().and_then(|view| view.replay.as_deref()),
                )
            },
        );
        let cold = resolution_from_parsed(
            "rust",
            &sources,
            &[manifest],
            WORK_MAX,
            &parsed,
            &resolve_unshared,
        );
        let retained = warm.replay.take().expect("retained Rust passes");
        assert_eq!(format!("{warm:?}"), format!("{cold:?}"));
        assert_eq!(retained.reused_rust, reuse);
        let found = calls(&warm, BASE[0].0).any(|occurrence| {
            occurrence
                .target_binding
                .as_ref()
                .is_some_and(|binding| binding.unit().key().as_str() == BASE[1].0)
        });
        assert_eq!(found, declared);
        assert_eq!(retained.reused_rust_paths != 0, reuse != 0);
        assert_eq!(retained.reused_rust_imports, reuse != 0);
        warm.replay = Some(retained);
        previous = Some(warm);
    }

    let main = &rust[0].0;
    let cached = previous
        .as_ref()
        .and_then(|view| view.replay.as_deref())
        .expect("retained Rust context")
        .encode_path(main, None)
        .expect("portable Rust row");
    check_rust_replay_artifacts(&[BASE[0], BASE[1], AFTER], ON, OFF, main, &cached, &rust);
}

fn check_rust_replay_artifacts(
    sources: &[(&str, &str)],
    enabled: (&str, &'static str),
    disabled: (&str, &'static str),
    main: &ProjectPath,
    cached: &(std::sync::Arc<str>, Vec<u8>),
    held: &[ParsedSource],
) {
    let keys = held
        .iter()
        .map(|(_, facts)| facts.source_identity().expect("captured file").clone())
        .collect::<Vec<_>>();
    let mut parsed = parse_sources_with_keys(&sources[..held.len()], &keys);
    parsed.extend(parse_sources(&sources[held.len()..]));
    for (manifest, expected) in [(enabled, 1), (disabled, 0)] {
        let mut restored = resolution_from_parsed(
            "rust",
            sources,
            &[manifest],
            WORK_MAX,
            &parsed,
            &|graph, documents, namespace, budget| {
                super::resolve_reusing_with_artifacts(
                    graph,
                    documents,
                    &[],
                    namespace,
                    budget,
                    None,
                    &|path, context| {
                        (path == main && cached.0.as_ref() == context.as_ref())
                            .then(|| std::sync::Arc::from(cached.1.as_slice()))
                    },
                )
            },
        );
        let cold = resolution_from_parsed(
            "rust",
            sources,
            &[manifest],
            WORK_MAX,
            &parsed,
            &resolve_unshared,
        );
        assert_eq!(
            restored
                .replay
                .take()
                .expect("portable Rust results")
                .restored,
            expected
        );
        assert_eq!(format!("{restored:?}"), format!("{cold:?}"));
    }
}

#[test]
fn captured_rust_import_tables_keep_order_and_refuse_a_changed_source_set() {
    const LIB: (&str, &str) = (
        "src/lib.rs",
        "mod jobs; pub use crate::jobs::{self as tasks, *}; fn root() { leaf(); tasks::leaf(); }",
    );
    const JOBS: (&str, &str) = ("src/jobs.rs", "pub fn leaf() {}");
    const MANIFEST: [(&str, &str); 1] =
        [("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")];
    let before = [LIB, JOBS, ("other.ts", "export function before() {}")];
    let parsed = parse_sources(&before);
    let run = |sources: &[(&str, &str)], parsed: &[ParsedSource], budget, previous| {
        resolution_from_parsed(
            "rust",
            sources,
            &MANIFEST,
            budget,
            parsed,
            &|graph, documents, namespace, budget| {
                super::resolve_reusing(graph, documents, &[], namespace, budget, previous)
            },
        )
    };
    let initial = run(&before, &parsed, WORK_MAX, None);
    let previous = initial
        .replay
        .as_deref()
        .expect("initial Rust import tables");
    let after = [LIB, JOBS, ("other.ts", "export function after() {}")];
    let mut updated = parsed[..2].to_vec();
    updated.extend(parse_sources(&after[2..]));
    let check = |sources, parsed, budget| {
        let mut warm = run(sources, parsed, budget, Some(previous));
        let cold = resolution_from_parsed(
            "rust",
            sources,
            &MANIFEST,
            budget,
            parsed,
            &resolve_unshared,
        );
        let reused = warm
            .replay
            .take()
            .is_some_and(|replay| replay.reused_rust_imports);
        assert_eq!(format!("{warm:?}"), format!("{cold:?}"), "budget={budget}");
        (warm, reused)
    };
    let mut reused = false;
    for budget in 0..WORK_MAX {
        let (answer, carried) = check(&after, &updated, budget);
        reused |= carried;
        if !answer.exhausted {
            break;
        }
    }
    assert!(reused);
    let (answer, reused) = check(&after, &updated, WORK_MAX);
    assert!(reused);
    let calls_from_lib = |answer: &StaticResolution| {
        calls(answer, LIB.0)
            .map(|edge| source_of(edge, LIB.1))
            .collect::<Vec<_>>()
    };
    assert_eq!(calls_from_lib(&answer), ["leaf()", "tasks::leaf()"]);

    let (answer, reused) = check(&after[..1], &updated[..1], WORK_MAX);
    assert!(!reused);
    assert!(calls_from_lib(&answer).is_empty());
}

#[test]
fn captured_rust_member_preparation_matches_fresh_targets_under_each_budget() {
    const LIB: (&str, &str) = (
        "src/lib.rs",
        "mod stable; mod payload; use crate::payload::Handler as Alias; struct Runner { target: Alias }          impl Alias { fn fire(&self) {} } impl Runner { fn run(&self) { self.target.fire(); } }",
    );
    const PAYLOAD: (&str, &str) = ("src/payload.rs", "pub struct Handler;");
    const STABLE: (&str, &str) = ("src/stable.rs", "pub fn stable() {}");
    const MANIFEST: [(&str, &str); 1] =
        [("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")];
    let original = [
        LIB,
        PAYLOAD,
        STABLE,
        ("other.ts", "export function before() {}"),
    ];
    let parsed = parse_sources(&original);
    let run = |sources: &[(&str, &str)], parsed: &[ParsedSource], budget, previous| {
        resolution_from_parsed(
            "rust",
            sources,
            &MANIFEST,
            budget,
            parsed,
            &|graph, documents, namespace, budget| {
                super::resolve_reusing(graph, documents, &[], namespace, budget, previous)
            },
        )
    };
    let initial = run(&original, &parsed, WORK_MAX, None);
    let previous = initial
        .replay
        .as_deref()
        .expect("retained Rust preparation");
    let after = [
        LIB,
        PAYLOAD,
        STABLE,
        ("other.ts", "export function after() {}"),
    ];
    let mut updated = parsed[..3].to_vec();
    updated.extend(parse_sources(&after[3..]));
    let compare = |sources, parsed, budget| {
        let mut warm = run(sources, parsed, budget, Some(previous));
        let cold = resolution_from_parsed(
            "rust",
            sources,
            &MANIFEST,
            budget,
            parsed,
            &resolve_unshared,
        );
        let reused = warm.replay.take().map_or((false, 0), |replay| {
            (
                replay.reused_rust_member_types,
                replay.reused_rust_module_files,
            )
        });
        assert_eq!(format!("{warm:?}"), format!("{cold:?}"), "budget={budget}");
        (warm, reused)
    };
    let mut reused = false;
    for budget in 0..WORK_MAX {
        let (resolution, carried) = compare(&after, &updated, budget);
        reused |= carried.0;
        if !resolution.exhausted {
            break;
        }
    }
    assert!(reused);
    let (warm, carried) = compare(&after, &updated, WORK_MAX);
    assert_eq!(carried, (true, 3));
    assert!(calls(&warm, LIB.0).any(|call| source_of(call, LIB.1) == "self.target.fire()"));

    let changed = [
        LIB,
        ("src/payload.rs", "pub struct Other;"),
        STABLE,
        after[3],
    ];
    let mut changed_facts = updated.clone();
    changed_facts[1] = parse_sources(&changed[1..2]).pop().expect("new Rust facts");
    let (warm, carried) = compare(&changed, &changed_facts, WORK_MAX);
    assert_eq!(carried, (false, 1));
    assert!(calls(&warm, LIB.0).next().is_none());
}

#[test]
fn rust_module_emissions_recheck_placement_with_the_same_physical_syntax() {
    const FILES: [(&str, &str); 2] = [
        ("src/lib.rs", "mod child; fn root() { child::call(); }"),
        ("src/child.rs", "pub fn call() {}"),
    ];
    const MANIFEST: [(&str, &str); 1] =
        [("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")];
    let parsed = parse_sources(&FILES);
    let previous = resolution_from_parsed(
        "rust",
        &FILES,
        &MANIFEST,
        WORK_MAX,
        &parsed,
        &|graph, docs, namespace, budget| {
            super::resolve_reusing(graph, docs, &[], namespace, budget, None)
        },
    );
    resolution_from_parsed(
        "rust",
        &FILES,
        &MANIFEST,
        WORK_MAX,
        &parsed,
        &|graph, docs, namespace, budget| {
            let child = docs[1].placement.clone().with_module(Some(
                rift_protocol::identity::SymbolFqdn::parse(
                    "rift://symbol/local/~/rust/fixture/relocated",
                )
                .expect("new module"),
            ));
            let sources = [
                StaticSource { ..docs[0].clone() },
                StaticSource {
                    placement: &child,
                    ..docs[1].clone()
                },
            ];
            let mut current = super::resolve_reusing(
                graph,
                &sources,
                &[],
                namespace,
                budget,
                previous.replay.as_deref(),
            );
            let cold = resolve_unshared(graph, &sources, namespace, budget);
            let replay = current.replay.take().expect("per-file receipts");
            assert_eq!(replay.reused_rust_module_files, 1);
            assert_eq!(format!("{current:?}"), format!("{cold:?}"));
            current
        },
    );
}

#[test]
fn rust_module_emissions_recheck_manifest_conditions() {
    const FILES: [(&str, &str); 1] = [(
        "src/lib.rs",
        "#[cfg(feature = \"extra\")] fn conditional() {} fn run() { conditional(); }",
    )];
    const BEFORE: &str =
        "[package]\nname='fixture'\nversion='0.1.0'\n[features]\ndefault=['extra']\nextra=[]";
    const AFTER: &str = "[package]\nname='fixture'\nversion='0.1.0'\n[features]\nextra=[]";
    let parsed = parse_sources(&FILES);
    let run = |text, previous| {
        resolution_from_parsed(
            "rust",
            &FILES,
            &[("Cargo.toml", text)],
            WORK_MAX,
            &parsed,
            &|graph, docs, namespace, budget| {
                super::resolve_reusing(graph, docs, &[], namespace, budget, previous)
            },
        )
    };
    let initial = run(BEFORE, None);
    let mut current = run(AFTER, initial.replay.as_deref());
    let cold = resolution_from_parsed(
        "rust",
        &FILES,
        &[("Cargo.toml", AFTER)],
        WORK_MAX,
        &parsed,
        &resolve_unshared,
    );
    assert_eq!(
        current
            .replay
            .take()
            .expect("current replay")
            .reused_rust_module_files,
        0
    );
    assert_eq!(format!("{current:?}"), format!("{cold:?}"));
    assert_eq!(calls(&initial, FILES[0].0).count(), 1);
    assert_eq!(calls(&current, FILES[0].0).count(), 0);
}

#[test]
fn captured_rust_returns_rebind_current_factory_owner_and_preserve_work() {
    const LIB: (&str, &str) = (
        "src/lib.rs",
        "mod items; use crate::items::make; fn root() { let item = make(); item.read(); }",
    );
    const ITEMS: &str = "src/items.rs";
    const BEFORE: &str =
        "pub struct Item; impl Item { pub fn read(&self) {} } pub fn make() -> Item { Item }";
    const AFTER: &str =
        "pub struct Other; impl Other { pub fn read(&self) {} } pub fn make() -> Other { Other }";
    const MANIFEST: [(&str, &str); 1] =
        [("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")];
    let original = [
        LIB,
        (ITEMS, BEFORE),
        ("other.ts", "export function before() {}"),
    ];
    let parsed = parse_sources(&original);
    let run = |sources: &[(&str, &str)], parsed: &[ParsedSource], budget, previous| {
        resolution_from_parsed(
            "rust",
            sources,
            &MANIFEST,
            budget,
            parsed,
            &|graph, documents, namespace, budget| {
                super::resolve_reusing(graph, documents, &[], namespace, budget, previous)
            },
        )
    };
    let initial = run(&original, &parsed, WORK_MAX, None);
    let previous = initial
        .replay
        .as_deref()
        .expect("retained Rust return table");
    let edited = [
        LIB,
        (ITEMS, BEFORE),
        ("other.ts", "export function after() {}"),
    ];
    let mut updated = parsed[..2].to_vec();
    updated.extend(parse_sources(&edited[2..]));
    let compare = |sources, parsed, budget| {
        let mut warm = run(sources, parsed, budget, Some(previous));
        let cold = resolution_from_parsed(
            "rust",
            sources,
            &MANIFEST,
            budget,
            parsed,
            &resolve_unshared,
        );
        let reused = warm
            .replay
            .take()
            .is_some_and(|replay| replay.reused_rust_returns);
        assert_eq!(format!("{warm:?}"), format!("{cold:?}"), "budget={budget}");
        (warm, reused)
    };
    for budget in 0..WORK_MAX {
        let (answer, _) = compare(&edited, &updated, budget);
        if !answer.exhausted {
            break;
        }
    }
    let (warm, reused) = compare(&edited, &updated, WORK_MAX);
    assert!(reused);
    let receiver = |answer: &StaticResolution| {
        calls(answer, LIB.0)
            .find(|call| source_of(call, LIB.1) == "item.read()")
            .and_then(|call| match target(call) {
                "rift://symbol/local/~/rust/fixture/items#Item/read" => Some("Item"),
                "rift://symbol/local/~/rust/fixture/items#Other/read" => Some("Other"),
                _ => None,
            })
    };
    assert_eq!(receiver(&warm), Some("Item"));
    let changed = [LIB, (ITEMS, AFTER), edited[2]];
    let mut changed_facts = updated.clone();
    changed_facts[1] = parse_sources(&changed[1..2])
        .pop()
        .expect("updated factory");
    let (warm, reused) = compare(&changed, &changed_facts, WORK_MAX);
    assert!(!reused);
    assert_eq!(receiver(&warm), Some("Other"));
}

#[test]
fn captured_static_replay_follows_changed_file_identity_and_syntax() {
    const BEFORE: [(&str, &str); 1] = [(
        "main.ts",
        "function leaf() {} export function run() { leaf(); }",
    )];
    const AFTER: [(&str, &str); 1] = [(
        "main.ts",
        "function leaf() {} export function run() { noop(); }",
    )];
    let parsed = parse_sources(&BEFORE);
    let initial = resolve_replayed(&BEFORE, &parsed, WORK_MAX, None);
    assert_eq!(calls(&initial, "main.ts").count(), 1);
    let changed = parse_sources(&AFTER);
    let (updated, replay) = compare_replayed(&AFTER, &changed, WORK_MAX, initial.replay.as_deref());
    assert_eq!(calls(&updated, "main.ts").count(), 0);
    assert_eq!(replay.expect("updated source witness").reused, 0);
}

#[test]
fn captured_declaration_and_scope_tables_follow_their_syntax_and_budget() {
    use std::fmt::Write as _;

    let mut leaf = String::new();
    for suffix in 0..40 {
        writeln!(
            &mut leaf,
            "export function leaf{suffix}(value: number) {{ return value; }}"
        )
        .expect("fixture source");
    }
    let caller = "import { leaf39 } from './leaf.js'; export function run() { leaf39(1); }";
    let sources = [("run.ts", caller), ("leaf.ts", leaf.as_str())];
    let parsed = parse_sources(&sources);
    let initial = resolve_replayed(&sources, &parsed, WORK_MAX, None);
    let previous = initial
        .replay
        .as_deref()
        .expect("retained source lookup tables");

    for budget in [0, 2, 120, 750, WORK_MAX] {
        let (_, replay) = compare_replayed(&sources, &parsed, budget, Some(previous));
        if budget == WORK_MAX {
            let replay = replay.expect("retained lookup tables");
            assert_eq!(replay.reused_declarations, 1);
            assert_eq!(replay.reused_scopes, 1);
        }
    }

    let moved = format!("// the declaration ranges moved\n{leaf}");
    let sources = [("run.ts", caller), ("leaf.ts", moved.as_str())];
    let mut updated = parsed[..1].to_vec();
    updated.extend(parse_sources(&sources[1..]));
    let (answer, replay) = compare_replayed(&sources, &updated, WORK_MAX, Some(previous));
    let replay = replay.expect("new lookup tables");
    assert_eq!(replay.reused_declarations, 0);
    assert_eq!(replay.reused_scopes, 0);
    assert_eq!(calls(&answer, "run.ts").count(), 1);
}

#[test]
fn captured_static_replay_restores_checked_rows_after_restart() {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const BASE: [(&str, &str); 2] = [
        (
            "main.ts",
            "import { leaf } from './leaf.js'; export function root() { leaf(); }",
        ),
        (
            "other.ts",
            "function own() {} export function other() { own(); }",
        ),
    ];
    const LEAF: (&str, &str) = ("leaf.ts", "export function leaf() {}");
    let parsed = parse_sources(&BASE);
    let initial = resolve_replayed(&BASE, &parsed, WORK_MAX, None);
    let replay = initial.replay.expect("initial replay");
    assert!(replay.references_probe_target("other.ts"));
    let mut artifacts = BTreeMap::new();
    for (path, _) in &parsed {
        artifacts.insert(
            path.clone(),
            replay.encode_path(path, None).expect("checked row"),
        );
    }
    let lookups = AtomicUsize::new(0);
    let resolve = |sources: &[(&str, &str)],
                   parsed: &[ParsedSource],
                   previous: Option<&super::StaticReplay>,
                   artifacts: &BTreeMap<_, (Arc<str>, Vec<u8>)>| {
        resolve_artifact_fixture(sources, parsed, previous, artifacts, &lookups)
    };

    let (_, warmed) = resolve(&BASE, &parsed, Some(replay.as_ref()), &artifacts);
    assert_eq!(warmed.reused, BASE.len());
    assert!(warmed.references_probe_target("other.ts"));
    assert_eq!(lookups.load(Ordering::Relaxed), 0);

    drop(replay);
    let keys = parsed
        .iter()
        .map(|(_, facts)| facts.source_identity().expect("captured file").clone())
        .collect::<Vec<_>>();
    drop(parsed);
    let parsed = parse_sources_with_keys(&BASE, &keys);
    let (restored_view, cold_start) = resolve(&BASE, &parsed, None, &artifacts);
    assert_eq!(cold_start.restored, BASE.len());
    assert!(cold_start.references_probe_target("other.ts"));
    drop(restored_view);
    assert!(cold_start.encode_path(&parsed[1].0, None).is_none());

    let with_leaf = [BASE[0], BASE[1], LEAF];
    let mut added_keys = keys.clone();
    added_keys.push(crate::test_capture::digest(LEAF.1));
    let (current, replay) = resolve(
        &with_leaf,
        &parse_sources_with_keys(&with_leaf, &added_keys),
        None,
        &artifacts,
    );
    assert_eq!(replay.restored, 1, "the negative module lookup changed");
    assert_eq!(calls(&current, BASE[0].0).count(), 1);

    let main = &parsed[0].0;
    let mut corrupted = artifacts[main].1.clone();
    let last = corrupted.last_mut().expect("corrupt one byte");
    *last ^= 1;
    artifacts.insert(main.clone(), (Arc::clone(&artifacts[main].0), corrupted));
    let (_, replay) = resolve(&BASE, &parsed, None, &artifacts);
    assert_eq!(replay.restored, 1, "invalid JSON refuses the changed row");

    let wrong_file = artifacts[&parsed[1].0].clone();
    artifacts.insert(main.clone(), wrong_file);
    let (_, replay) = resolve(&BASE, &parsed, None, &artifacts);
    assert_eq!(
        replay.restored, 1,
        "a valid row cannot move to a different file"
    );
}

fn resolve_artifact_fixture(
    sources: &[(&str, &str)],
    parsed: &[ParsedSource],
    previous: Option<&super::StaticReplay>,
    artifacts: &std::collections::BTreeMap<ProjectPath, (std::sync::Arc<str>, Vec<u8>)>,
    lookups: &std::sync::atomic::AtomicUsize,
) -> (StaticResolution, std::sync::Arc<super::StaticReplay>) {
    use std::sync::{Arc, atomic::Ordering};
    let mut restored = resolution_from_parsed(
        "typescript",
        sources,
        &[],
        WORK_MAX,
        parsed,
        &|graph, documents, namespace, budget| {
            let answer = super::resolve_reusing_with_artifacts(
                graph,
                documents,
                &[],
                namespace,
                budget,
                previous,
                &|path, context| {
                    lookups.fetch_add(1, Ordering::Relaxed);
                    let (held, bytes) = artifacts.get(path)?;
                    (held.as_ref() == context.as_ref()).then(|| Arc::from(bytes.as_slice()))
                },
            );
            if previous.is_none() {
                assert_call_shares_current_identity(&answer, graph, "other.ts");
            }
            answer
        },
    );
    let cold = resolution_from_parsed(
        "typescript",
        sources,
        &[],
        WORK_MAX,
        parsed,
        &resolve_unshared,
    );
    let replay = restored.replay.take().expect("new replay");
    assert_eq!(format!("{restored:?}"), format!("{cold:?}"));
    (restored, replay)
}

fn assert_call_shares_current_identity(
    answer: &super::StaticResolution,
    graph: &rift_provider::NormalizedGraph,
    path: &str,
) {
    let occurrence = calls(answer, path).next().expect("established call");
    let rift_provider::NormalizedTarget::Symbol(target) = &occurrence.target else {
        panic!("call keeps its established declaration");
    };
    let current = graph
        .records()
        .iter()
        .filter_map(|record| record.identity())
        .find(|identity| *identity == target)
        .expect("target is present in the current graph");
    assert!(std::ptr::eq(current.as_str(), target.as_str()));
}

#[test]
fn a_name_bound_in_many_scopes_resolves_to_its_innermost_binding() {
    // More bindings of one name than a lookup reads in declaration order, in sibling and
    // nested scopes, so the lookup goes through the scopes around each read.
    let functions = 24;
    let mut source = String::from("const e = 0; e;\n");
    for function in 0..functions {
        writeln!(
            source,
            "function f{function}() {{ const e = {function}; e; function inner() {{ e; }} function own() {{ const e = 1; e; }} }}"
        )
        .expect("a string accepts formatted text");
    }
    let result = resolution("typescript", &[("main.ts", &source)], &[], 1_000_000);
    assert!(!result.exhausted);
    let reads = result
        .occurrences
        .iter()
        .filter(|edge| edge.role == ReferenceRole::Read)
        .map(|edge| {
            target(edge)
                .strip_prefix("rift://symbol/local/~/typescript/@file/main.ts#")
                .expect("local declaration")
        })
        .collect::<Vec<_>>();
    let mut expected = vec!["e".to_owned()];
    for function in 0..functions {
        expected.push(format!("f{function}/e"));
        expected.push(format!("f{function}/e"));
        expected.push(format!("f{function}/own/e"));
    }
    assert_eq!(reads, expected);
}

#[test]
fn many_conditional_items_leave_only_the_inactive_ones_out() {
    // More conditional items than a lookup reads in order: nested and sibling items.
    let mut source = String::from("fn leaf() {}\n");
    for item in 0..24 {
        writeln!(
            source,
            "#[cfg(feature=\"off\")] fn off{item}() {{ leaf(); }}\n#[cfg(feature=\"std\")] mod on{item} {{ pub fn call() {{ crate::leaf(); }} #[cfg(feature=\"off\")] pub fn skip() {{ crate::leaf(); }} }}"
        )
        .expect("a string accepts formatted text");
    }
    source.push_str("fn root() { leaf(); }\n");
    let manifest =
        "[package]\nname='fixture'\nversion='0.1.0'\n[features]\ndefault=['std']\nstd=[]\noff=[]\n";
    let result = resolution(
        "rust",
        &[("src/lib.rs", &source)],
        &[("Cargo.toml", manifest)],
        1_000_000,
    );
    assert!(!result.exhausted);
    let found = calls(&result, "src/lib.rs").collect::<Vec<_>>();
    // One call from each active module and one from `root`; none from an inactive item.
    assert_eq!(found.len(), 25);
    assert!(
        found
            .iter()
            .all(|call| target(call) == "rift://symbol/local/~/rust/fixture#leaf")
    );
}

#[test]
fn work_done_once_the_budget_ends_stays_inside_the_budget() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let files = (0..24)
        .map(|file| format!("f{file:02}.ts"))
        .collect::<Vec<_>>();
    let source = "function leaf() {} function root() { leaf(); leaf(); leaf(); }";
    let sources = files
        .iter()
        .map(|path| (path.as_str(), source))
        .collect::<Vec<_>>();
    let left = AtomicUsize::new(0);
    let performed = AtomicUsize::new(0);
    let measured = |work_max| {
        resolution_by(
            "typescript",
            &sources,
            &[],
            work_max,
            &|graph, documents, input, work_max| {
                super::resolve_by(
                    graph,
                    (documents, &[]),
                    input,
                    work_max,
                    |index, work, resolution| {
                        left.store(work.budget.remaining(), Ordering::Relaxed);
                        index.resolve_files(super::FileWork::CAPTURED, work, resolution);
                        performed.store(index.performed.load(Ordering::Relaxed), Ordering::Relaxed);
                    },
                )
            },
        )
    };
    let complete = measured(1_000_000);
    assert!(!complete.exhausted);
    assert_eq!(complete.analyzed_sources, files.len());
    let needed = performed.load(Ordering::Relaxed);
    let index = 1_000_000 - left.load(Ordering::Relaxed);
    // Budgets that end from inside the first file to inside the last.
    let mut cut_early = 0;
    for work_max in (index..index + needed).step_by(needed / 64 + 1) {
        let cut = measured(work_max);
        let left = left.load(Ordering::Relaxed);
        let performed = performed.load(Ordering::Relaxed);
        assert!(
            performed <= left,
            "work_max={work_max}, performed={performed}, left={left}"
        );
        if cut.exhausted && cut.analyzed_sources < files.len() / 4 {
            cut_early += 1;
            // The files after the cut start no pass: the work stays with the files joined.
            assert!(
                performed < needed / 2,
                "work_max={work_max}, performed={performed}, needed={needed}"
            );
        }
    }
    assert!(cut_early > 0);
}

#[test]
fn a_file_past_its_share_reports_its_unit_and_later_files_keep_their_facts() {
    let parsed = parse_sources(&APART_SOURCES);
    let complete = resolution_from_parsed(
        "typescript",
        &APART_SOURCES,
        &[],
        WORK_MAX,
        &parsed,
        &resolve_unshared,
    );
    assert!(!complete.exhausted);
    let unavailable = |result: &StaticResolution| {
        result
            .edge_calls
            .iter()
            .filter(|(_, coverage)| coverage.unavailable)
            .map(|(unit, _)| format!("{unit:?}"))
            .collect::<Vec<_>>()
    };
    let calls_in = |result: &StaticResolution, path| calls(result, path).count();
    let mut kept_later_files = false;
    // Every floor from none to one that holds each file: the join equals the pass in
    // order, the pass budget is never the bound, and what a file loses stays its own.
    for floor in 0..WORK_MAX {
        let file_work = super::FileWork {
            floor,
            per_element: 0,
        };
        let apart = resolution_from_parsed(
            "typescript",
            &APART_SOURCES,
            &[],
            WORK_MAX,
            &parsed,
            &|graph, documents, input, work_max| {
                resolved_apart(file_work, graph, documents, input, work_max)
            },
        );
        let one_pass = resolution_from_parsed(
            "typescript",
            &APART_SOURCES,
            &[],
            WORK_MAX,
            &parsed,
            &|graph, documents, input, work_max| {
                resolved_in_one_pass(file_work, graph, documents, input, work_max)
            },
        );
        assert_eq!(
            format!("{apart:?}"),
            format!("{one_pass:?}"),
            "floor={floor}"
        );
        assert!(!apart.exhausted, "floor={floor}");
        let over = unavailable(&apart);
        kept_later_files |= over.iter().any(|unit| unit.contains("a.ts"))
            && !over.iter().any(|unit| unit.contains("b.ts"))
            && calls_in(&apart, "b.ts") == calls_in(&complete, "b.ts")
            && calls_in(&apart, "b.ts") > 0;
        if unavailable(&apart) == unavailable(&complete) {
            assert_eq!(
                format!("{apart:?}"),
                format!("{complete:?}"),
                "floor={floor}"
            );
            break;
        }
    }
    assert!(kept_later_files);
}

#[test]
fn javascript_cycles_malformed_sources_and_work_exhaustion_remain_distinct() {
    let sources = [
        ("main.mjs", "import { start } from './cycle.mjs'; start();"),
        ("cycle.mjs", "export { start } from './cycle.mjs';"),
        ("bad.mjs", "function {"),
    ];
    let result = resolution("javascript", &sources, &[], WORK_MAX);
    assert!(
        !result
            .occurrences
            .iter()
            .any(|edge| edge.role == ReferenceRole::Call)
    );
    assert_eq!(result.analyzed_sources, 2);
    assert_eq!(result.unavailable_sources, 1);
    // The import, invocation, and callee read each remain unresolved.
    assert_eq!(result.unresolved_sites, 3);
    assert!(!result.exhausted);
    let exhausted = resolution("javascript", &sources, &[], 1);
    assert!(exhausted.exhausted);
    assert_eq!(exhausted.analyzed_sources, 0);
}

#[test]
fn rust_uses_admitted_module_paths_and_excludes_conditional_candidates() {
    let source = "mod tasks;\n\
                  use crate::tasks::run as start;\n\
                  struct Job;\n\
                  trait Other { fn wrong(&self); }\n\
                  impl Other for Job { fn wrong(&self) {} }\n\
                  impl Job { fn execute(&self) {} }\n\
                  #[cfg(test)] fn hidden() {}\n\
                  fn caller(job: Job) { start(); crate::tasks::run(); job.execute(); job.wrong(); hidden(); }";
    let result = resolution(
        "rust",
        &[("src/lib.rs", source), ("src/tasks.rs", "pub fn run() {}")],
        &[("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")],
        WORK_MAX,
    );
    let calls = calls(&result, "src/lib.rs")
        .map(|occurrence| (source_of(occurrence, source), target(occurrence)))
        .collect::<Vec<_>>();
    assert_eq!(
        calls,
        [
            ("start()", "rift://symbol/local/~/rust/fixture/tasks#run"),
            (
                "crate::tasks::run()",
                "rift://symbol/local/~/rust/fixture/tasks#run"
            ),
            (
                "job.execute()",
                "rift://symbol/local/~/rust/fixture#Job/execute"
            ),
            (
                "job.wrong()",
                "rift://symbol/local/~/rust/fixture#Job/wrong"
            ),
        ]
    );
    assert!(!result.exhausted);
}

#[test]
fn rust_qualified_calls_read_the_written_module_and_type_tokens() {
    let source = "pub mod definitions {\n\
        pub fn begin() {}\n\
        pub struct Wrapper<T>(pub T);\n\
        impl Wrapper<u8> { pub fn make() {} }\n\
        pub mod nested { pub fn from_parent() { super::begin(); } }\n\
    }\n\
    use crate::definitions as imported;\n\
    pub fn run() {\n\
        crate::definitions::begin();\n\
        self::definitions::begin();\n\
        imported::begin();\n\
        crate::definitions::Wrapper::<u8>::make();\n\
    }\n\
    pub fn unrelated<Wrapper>(value: u8) {\n\
        unknown_module::begin();\n\
        Wrapper::make();\n\
        value.to_string();\n\
    }\n\
    pub fn shadowed() {\n\
        struct imported;\n\
        impl imported { fn begin() {} }\n\
        imported::begin();\n\
    }";
    for source in [
        source.to_owned(),
        source.replace(
            "impl Wrapper<u8> { pub fn make() {} }",
            "impl Wrapper<u8> { pub fn make() {} } impl Wrapper<u16> { pub fn make() { panic!() } }",
        ),
    ] {
        let source = source.as_str();
        let result = resolution(
            "rust",
            &[("src/lib.rs", source)],
            &[("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")],
            WORK_MAX,
        );
        let read = result
            .occurrences
            .iter()
            .filter(|edge| edge.role == ReferenceRole::Read && edge.edge_kind.is_none())
            .map(|edge| (source_of(edge, source), target(edge)))
            .collect::<Vec<_>>();
        let module = "rift://symbol/local/~/rust/fixture/definitions";
        assert_eq!(
            read,
            [
                ("super", module),
                ("definitions", module),
                ("definitions", module),
                ("imported", module),
                ("definitions", module),
                (
                    "Wrapper",
                    "rift://symbol/local/~/rust/fixture/definitions#Wrapper"
                ),
            ]
        );
        let controls = u64::try_from(source.find("pub fn unrelated").expect("control boundary"))
            .expect("control offset");
        let leaf = "rift://symbol/local/~/rust/fixture/definitions#begin";
        assert_eq!(
            calls(&result, "src/lib.rs")
                .filter(|call| call.binding.range().start() < controls)
                .map(|call| (source_of(call, source), target(call)))
                .collect::<Vec<_>>(),
            [
                ("super::begin()", leaf),
                ("crate::definitions::begin()", leaf),
                ("self::definitions::begin()", leaf),
                ("imported::begin()", leaf),
                (
                    "crate::definitions::Wrapper::<u8>::make()",
                    "rift://symbol/local/~/rust/fixture/definitions#Wrapper/make"
                ),
            ],
        );
        let make = calls(&result, "src/lib.rs")
            .find(|call| source_of(call, source) == "crate::definitions::Wrapper::<u8>::make()")
            .expect("turbofish call");
        let binding = make.target_binding.as_ref().expect("selected method contribution");
        let range = binding.range();
        assert_eq!(
            &source[usize::try_from(range.start()).expect("start")
                ..usize::try_from(range.end()).expect("end")],
            "pub fn make() {}"
        );
        assert!(!result.ended);
    }
}

#[test]
fn rust_single_candidate_calls_resolve_where_no_generic_arguments_are_written() {
    // No site here writes generic arguments, so reading them fails; one candidate still resolves.
    let source = "pub struct Plain;\n\
        impl Plain { pub fn get(&self) {} pub fn make() -> Plain { Plain } }\n\
        pub struct Slot<T>(T);\n\
        impl Slot<u8> { pub fn written(&self) {} }\n\
        pub trait Show { fn show(&self); }\n\
        impl Show for Plain { fn show(&self) { self.get(); } }\n\
        pub fn read(plain: Plain) { plain.get(); Plain::make(); let slot = Slot(1u8); slot.written(); }\n";
    let result = resolution(
        "rust",
        &[("src/lib.rs", source)],
        &[("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")],
        WORK_MAX,
    );
    let symbol = "rift://symbol/local/~/rust/fixture";
    assert_eq!(
        calls(&result, "src/lib.rs")
            .map(|call| (source_of(call, source), target(call)))
            .collect::<Vec<_>>(),
        [
            ("self.get()", format!("{symbol}#Plain/get").as_str()),
            ("plain.get()", format!("{symbol}#Plain/get").as_str()),
            ("Plain::make()", format!("{symbol}#Plain/make").as_str()),
            ("Slot(1u8)", format!("{symbol}#Slot").as_str()),
            ("slot.written()", format!("{symbol}#Slot/written").as_str()),
        ]
    );
    assert!(!result.ended);
}

#[test]
fn rust_plain_let_names_matching_non_constant_imports_bind_without_omissions() {
    let source = "pub mod values {\n\
        pub const UNIT: () = ();\n\
        pub fn helper() -> u8 { 1 }\n\
        pub mod config {}\n\
    }\n\
    use values::helper;\n\
    use values::config;\n\
    use values::UNIT;\n\
    pub fn examine() -> u8 { let helper = 1; let config = 2; let UNIT = (); helper + config }";
    let result = resolution(
        "rust",
        &[("src/lib.rs", source)],
        &[("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")],
        WORK_MAX,
    );
    let read = result
        .occurrences
        .iter()
        .filter(|edge| edge.role == ReferenceRole::Read && edge.edge_kind.is_none())
        .map(|edge| (edge.binding.range().start(), target(edge)))
        .collect::<Vec<_>>();
    let unit = u64::try_from(source.find("UNIT = ()").expect("plain let")).expect("offset");
    let module = "rift://symbol/local/~/rust/fixture/values";
    assert_eq!(
        read,
        [
            (unit, "rift://symbol/local/~/rust/fixture/values#UNIT"),
            (
                u64::try_from(source.find("values::helper").expect("import")).expect("offset"),
                module
            ),
            (
                u64::try_from(source.find("values::config").expect("import")).expect("offset"),
                module
            ),
            (
                u64::try_from(source.find("values::UNIT").expect("import")).expect("offset"),
                module
            ),
        ],
    );
    assert_eq!(
        result.omitted.get(&rift_protocol::read::EdgeKind::Reads),
        None
    );
}

#[test]
fn rust_writes_value_path_terminal_reads_without_competing_call_facts() {
    let source = "pub mod values {\n\
        pub const MAX: u8 = 4;\n\
        pub static INITIAL: u8 = 2;\n\
        pub enum Choice { Plain, Wrapped(u8) }\n\
        pub struct Flag;\n\
        pub struct Signal(pub u8);\n\
        pub fn leaf() -> u8 { 1 }\n\
        pub fn constructors() { let _ = Signal; }\n\
    }\n\
    use crate::values::leaf as function;\n\
    pub fn examine(choice: values::Choice) -> u8 {\n\
        let _ = values::MAX;\n\
        let _ = values::INITIAL;\n\
        let _ = values::Choice::Plain;\n\
        let _ = values::Choice::Wrapped;\n\
        let _ = values::leaf;\n\
        let _ = values::leaf();\n\
        let _ = function;\n\
        let _ = values::Flag;\n\
        match choice {\n\
            values::Choice::Plain => 0,\n\
            values::Choice::Wrapped(value) => value,\n\
        }\n\
    }\n\
    pub fn shadowed(function: fn() -> u8) { let _ = function; }\n\
    pub fn through_glob() -> u8 { use values::*; MAX }";
    let result = resolution(
        "rust",
        &[("src/lib.rs", source)],
        &[("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")],
        WORK_MAX,
    );
    let read = result
        .occurrences
        .iter()
        .filter(|edge| {
            edge.role == ReferenceRole::Read
                && edge.edge_kind.is_none()
                && target(edge) != "rift://symbol/local/~/rust/fixture/values"
        })
        .map(|edge| {
            (
                source_of(edge, source),
                target(edge)
                    .strip_prefix("rift://symbol/local/~/rust/fixture/values#")
                    .expect("resolved authored value"),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        read,
        [
            ("Signal", "Signal"),
            ("MAX", "MAX"),
            ("INITIAL", "INITIAL"),
            ("Plain", "Choice/Plain"),
            ("Wrapped", "Choice/Wrapped"),
            ("leaf", "leaf"),
            ("function", "leaf"),
            ("Flag", "Flag"),
            ("Plain", "Choice/Plain"),
            ("Wrapped", "Choice/Wrapped"),
        ],
    );
    assert_eq!(
        calls(&result, "src/lib.rs")
            .map(|call| source_of(call, source))
            .collect::<Vec<_>>(),
        ["values::leaf()"],
    );
    assert_eq!(
        result.omitted.get(&rift_protocol::read::EdgeKind::Reads),
        Some(&1)
    );
    assert!(!result.ended);
}

#[test]
fn rust_value_reads_respect_local_item_block_scopes() {
    let source = r"
const RATE: u8 = 1;
static PULSE: u8 = 2;
struct Maker(pub u8);
struct Flag;
fn named() -> u8 { 1 }
mod keys { pub const OTHER: u8 = 3; }
use keys::OTHER as IMPORTED;
fn ordinary() -> u8 { let _ = RATE; PULSE }
fn bare_const() -> u8 { const RATE: u8 = 9; RATE }
fn bare_static() -> u8 { static PULSE: u8 = 9; PULSE }
fn via_import() -> u8 { const IMPORTED: u8 = 9; IMPORTED }
fn sibling() -> u8 { let _ = { const RATE: u8 = 9; RATE }; { RATE } }
fn qualified() -> u8 { const RATE: u8 = 9; crate::RATE }
fn imported() -> u8 { IMPORTED }
fn before_declaration() -> u8 { let result = RATE; const RATE: u8 = 9; result }
fn inner_import() -> u8 { const IMPORTED: u8 = 9; { use crate::keys::OTHER as IMPORTED; IMPORTED } }
fn inactive_item() -> u8 { #[cfg(any())] const RATE: u8 = 9; RATE }
fn local_tuple() { struct Maker(u16); let _ = Maker; }
fn local_unit() { struct Flag; let _ = Flag; }
fn module_constructors() { let _ = Maker; let _ = Flag; }
fn type_only() -> u8 { struct named { field: u16 } let f = named; f() }
fn function_shadow() -> u8 { fn named() -> u8 { 9 } let f = named; f() }
fn value_shadow(named: u8) -> u8 { let local = named; local }
";
    let result = resolution(
        "rust",
        &[("src/lib.rs", source)],
        &[("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")],
        WORK_MAX,
    );
    let seen = result
        .occurrences
        .iter()
        .take(
            result
                .rust_import_qualifier_start
                .unwrap_or(result.occurrences.len()),
        )
        .filter(|edge| edge.role == ReferenceRole::Read && edge.edge_kind.is_none())
        .map(|edge| {
            (
                edge.binding.range().start(),
                target(edge)
                    .strip_prefix("rift://symbol/local/~/rust/fixture")
                    .expect("package declaration"),
            )
        })
        .collect::<Vec<_>>();
    let position = |statement, token: &str| {
        let line = source
            .lines()
            .find(|line| line.starts_with(statement))
            .expect("fixture line");
        let start = source.find(line).expect("fixture line start");
        u64::try_from(start + line.rfind(token).expect("read token")).expect("fixture offset")
    };
    assert_eq!(
        seen,
        [
            (position("fn ordinary", "RATE"), "#RATE"),
            (position("fn ordinary", "PULSE"), "#PULSE"),
            (position("fn sibling", "RATE"), "#RATE"),
            (position("fn qualified", "RATE"), "#RATE"),
            (position("fn imported", "IMPORTED"), "/keys#OTHER"),
            (position("fn inner_import", "IMPORTED"), "/keys#OTHER"),
            (position("fn inactive_item", "RATE"), "#RATE"),
            (position("fn module_constructors", "Maker"), "#Maker"),
            (position("fn module_constructors", "Flag"), "#Flag"),
            (position("fn type_only", "named"), "#named"),
        ],
    );
}

#[test]
fn rust_value_reads_exclude_initializer_local_functions() {
    let source = r"
pub fn named() -> u8 { 1 }
pub const CHOICE: fn() -> u16 = {
    fn named() -> u16 { 9 }
    let constant = named;
    constant
};
pub static OTHER: fn() -> u32 = {
    fn named() -> u32 { 8 }
    let stored = named;
    stored
};
pub fn root_value() -> fn() -> u8 { let root = named; root }
pub mod inside {
    fn named() -> u64 { 4 }
    pub fn inline_value() -> fn() -> u64 { let inline = named; inline }
}
";
    let result = resolution(
        "rust",
        &[("src/lib.rs", source)],
        &[("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")],
        WORK_MAX,
    );
    let seen = result
        .occurrences
        .iter()
        .filter(|edge| edge.role == ReferenceRole::Read && edge.edge_kind.is_none())
        .map(|edge| (edge.binding.range().start(), target(edge)))
        .collect::<Vec<_>>();
    let position = |text: &str| {
        u64::try_from(
            source.find(text).expect("selected function binding") + text.len() - "named".len(),
        )
        .expect("fixture offset")
    };
    assert_eq!(
        seen,
        [
            (
                position("let root = named"),
                "rift://symbol/local/~/rust/fixture#named"
            ),
            (
                position("let inline = named"),
                "rift://symbol/local/~/rust/fixture/inside#named"
            ),
        ]
    );
}

#[test]
fn rust_root_macro_calls_keep_the_export_declaration_and_binding_guard() {
    let source = r#"
mod macros;
macro_rules! wire { () => { 1u8 }; }
macro_rules! wrap { ($value:expr) => { $value }; }
pub fn leaf() -> u8 { 2 }
pub fn read() -> u8 { leaf() + crate::wire!() }
pub fn direct() -> u8 { wire!() }
pub fn nested() -> u8 { wrap!(crate::wire!()) }
pub fn standard() -> usize { std::concat!("a", "b").len() }
pub fn disabled() -> u8 { crate::inactive!() }
pub fn private() -> u8 { crate::local!() }
"#;
    let definitions = r"
#[macro_export]
macro_rules! wire { () => { 3u8 }; }
#[cfg(any())]
#[macro_export]
macro_rules! inactive { () => { 4u8 }; }
macro_rules! local { () => { 5u8 }; }
";
    let result = resolution(
        "rust",
        &[("src/lib.rs", source), ("src/macros.rs", definitions)],
        &[("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")],
        WORK_MAX,
    );
    let observed = calls(&result, "src/lib.rs")
        .map(|edge| (source_of(edge, source), target(edge)))
        .collect::<Vec<_>>();
    assert_eq!(
        observed,
        [
            ("leaf()", "rift://symbol/local/~/rust/fixture#leaf"),
            (
                "crate::wire!()",
                "rift://symbol/local/~/rust/fixture/macros#wire"
            ),
            ("wire!()", "rift://symbol/local/~/rust/fixture#wire"),
            (
                "wrap!(crate::wire!())",
                "rift://symbol/local/~/rust/fixture#wrap",
            ),
        ]
    );
    let (supplemental, _) = result.supplemental_start.expect("deferred macro site");
    let row = result
        .occurrences
        .range(supplemental..result.occurrences.len())
        .iter()
        .find(|edge| edge.role == ReferenceRole::Call)
        .expect("supplemental macro call");
    assert_eq!(source_of(row, source), "crate::wire!()");
    let start =
        u64::try_from(source.find("crate::wire!()").expect("macro call")).expect("source offset");
    assert!(result.edge_calls.values().any(|coverage| {
        !coverage.unavailable && coverage.unresolved.iter().any(|range| range.start == start)
    }));
    assert!(!result.ended);
}

#[test]
fn rust_textual_macro_calls_respect_order_and_physical_sibling_scopes() {
    let source = r"
macro_rules! picked { () => { 1u8 }; }
pub const fn earlier() -> u8 { picked!() }
pub const fn scoped() -> u8 {
    let before = picked!();
    macro_rules! picked { () => { 2u8 }; }
    let inside = picked!();
    let nested = {
        macro_rules! picked { () => { 3u8 }; }
        picked!()
    };
    before + inside + nested + picked!()
}
pub const fn sibling() -> u8 { picked!() }
";
    let result = resolution(
        "rust",
        &[("src/lib.rs", source)],
        &[("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")],
        WORK_MAX,
    );
    let declaration = |literal| {
        u64::try_from(source.find(literal).expect("macro definition")).expect("macro byte offset")
    };
    let outer = declaration("macro_rules! picked { () => { 1u8");
    let inner = declaration("macro_rules! picked { () => { 2u8");
    let nested = declaration("macro_rules! picked { () => { 3u8");
    let observed = calls(&result, "src/lib.rs")
        .map(|call| {
            assert_eq!(source_of(call, source), "picked!()");
            call.target_binding
                .as_ref()
                .expect("physical macro")
                .range()
                .start()
        })
        .collect::<Vec<_>>();
    assert_eq!(observed, [outer, outer, inner, nested, inner, outer]);
    assert!(!result.ended);
}

#[test]
fn rust_textual_macro_calls_wait_for_later_proven_definitions_after_opacity() {
    let source = r"
macro_rules! selected { () => { 1u8 }; }
pub const fn before() -> u8 { selected!() }

macro_rules! install { () => { const OTHER: u8 = 9; }; }
install!();
pub const fn after_expansion() -> u8 { selected!() }

macro_rules! selected { () => { 2u8 }; }
pub const fn restored() -> u8 { selected!() }

#[macro_use]
mod brought_in { macro_rules! selected { () => { 7u8 }; } }
pub const fn after_module() -> u8 { selected!() }

macro_rules! selected { () => { 3u8 }; }
#[cfg(any())]
mod absent;
pub const fn after_inactive() -> u8 { selected!() }

mod file_backed;
pub const fn after_file() -> u8 { selected!() }

macro_rules! selected { () => { 4u8 }; }
pub const fn recovered() -> u8 { selected!() }
";
    let result = resolution(
        "rust",
        &[
            ("src/lib.rs", source),
            (
                "src/file_backed.rs",
                "#![macro_use]\nmacro_rules! selected { () => { 8u8 }; }",
            ),
        ],
        &[("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")],
        WORK_MAX,
    );
    let observed = calls(&result, "src/lib.rs")
        .filter(|call| source_of(call, source) == "selected!()")
        .map(|call| call.binding.range().start())
        .collect::<Vec<_>>();
    let site = |owner| {
        let start = source.find(owner).expect("authored function");
        let offset = source[start..].find("selected!()").expect("authored call");
        u64::try_from(start + offset).expect("call byte offset")
    };
    assert_eq!(
        observed,
        [
            site("fn before"),
            site("fn restored"),
            site("fn after_inactive"),
            site("fn recovered"),
        ]
    );
    assert!(!result.ended);
}

#[test]
fn rust_literal_and_pattern_field_labels_keep_physical_owners_and_roles() {
    let source = "pub struct Left { pub x: u8, pub y: u8 }\n\
        pub struct Right { pub x: u8, pub y: u8 }\n\
        pub enum State { Named { x: u8 } }\n\
        pub fn left(x: u8) -> Left { Left { x, y: 1 } }\n\
        pub fn right(x: u8) -> Right { Right { x: x, y: 1 } }\n\
        pub fn unpack(left: Left) -> u8 { let Left { x, y: other } = left; x + other }\n\
        pub fn state(x: u8) -> u8 {\n\
            let state = State::Named { x };\n\
            match state { State::Named { x: value } => value }\n\
        }\n\
        pub fn direct_left(left: Left) -> u8 { left.x }\n\
        pub fn direct_right(right: Right) -> u8 { right.x }";
    let result = resolution(
        "rust",
        &[("src/lib.rs", source)],
        &[("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")],
        WORK_MAX,
    );
    let accesses = |role| {
        result
            .occurrences
            .iter()
            .filter(|edge| {
                edge.role == role
                    && edge.edge_kind.is_none()
                    && (target_path_ends_with(edge, &["x"]) || target_path_ends_with(edge, &["y"]))
            })
            .map(|edge| {
                (
                    source_of(edge, source),
                    target(edge)
                        .strip_prefix("rift://symbol/local/~/rust/fixture#")
                        .expect("owned Rust field"),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        accesses(ReferenceRole::Write),
        [
            ("x", "Left/x"),
            ("y", "Left/y"),
            ("x", "Right/x"),
            ("y", "Right/y"),
            ("x", "State/Named/x"),
        ],
    );
    assert_eq!(
        accesses(ReferenceRole::Read),
        [
            ("left.x", "Left/x"),
            ("right.x", "Right/x"),
            ("x", "Left/x"),
            ("y", "Left/y"),
            ("x", "State/Named/x"),
        ],
    );
    assert_eq!(calls(&result, "src/lib.rs").count(), 3);
    assert!(!result.ended);
}

#[test]
fn rust_field_sites_keep_visible_owners_and_refuse_hidden_fields() {
    let source = r"
pub struct Target { pub item: u8 }
pub fn before() -> u8 { { struct Target { item: u16 } } let value = Target { item: 7 }; value.item }
pub fn after() -> u8 { let value = Target { item: 7 }; { struct Target { item: u16 } } value.item }
pub fn clear() -> u8 { let value = Target { item: 7 }; value.item }
pub fn qualified() -> u8 { struct Target { item: u16 } let value = crate::Target { item: 7 }; value.item }
pub fn in_block() -> u16 { struct Local { item: u16 } let value = Local { item: 7 }; value.item }
pub fn sibling_pattern(value: Target) -> u8 { { struct Target { item: u16 } } let Target { item } = value; item }
pub fn valid_pattern(value: Target) -> u8 { let Target { item } = value; item }
mod hidden { pub struct Target { item: u8 } }
pub fn private_pattern(value: hidden::Target) -> u8 { let hidden::Target { item } = value; item }
pub fn private_initializer() -> hidden::Target { hidden::Target { item: 7 } }
pub fn unavailable_pattern(value: foreign::Target) -> u8 { let foreign::Target { item } = value; item }
";
    let result = resolution(
        "rust",
        &[("src/lib.rs", source)],
        &[("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")],
        WORK_MAX,
    );
    let sites = result
        .occurrences
        .iter()
        .filter(|edge| edge.edge_kind.is_none() && source_of(edge, source) == "item")
        .map(|edge| {
            let physical = edge.target_binding.as_ref().expect("physical field");
            assert_eq!(physical.unit(), edge.binding.unit());
            let byte = |offset| usize::try_from(offset).expect("field offset");
            let range = physical.range();
            (
                edge.binding.range().start(),
                edge.role,
                target(edge)
                    .strip_prefix("rift://symbol/local/~/rust/fixture#")
                    .expect("package declaration"),
                &source[byte(range.start())..byte(range.end())],
            )
        })
        .collect::<Vec<_>>();
    let position = |statement| {
        let line = source
            .lines()
            .find(|line| line.starts_with(statement))
            .expect("fixture line");
        let start = source.find(line).expect("fixture line start");
        let field = line
            .find("{ item: 7 }")
            .or_else(|| line.find("{ item }"))
            .expect("field label");
        u64::try_from(start + field + 2).expect("fixture offset")
    };
    // A sibling block's type is invisible at the literal and pattern. Keep the
    // physical module field there and the physical local field inside its block.
    let module_field = |statement, role| (position(statement), role, "Target/item", "pub item: u8");
    assert_eq!(
        sites,
        [
            module_field("pub fn before", ReferenceRole::Write),
            module_field("pub fn after", ReferenceRole::Write),
            module_field("pub fn clear", ReferenceRole::Write),
            module_field("pub fn qualified", ReferenceRole::Write),
            (
                position("pub fn in_block"),
                ReferenceRole::Write,
                "in_block/Local/item",
                "item: u16"
            ),
            module_field("pub fn sibling_pattern", ReferenceRole::Read),
            module_field("pub fn valid_pattern", ReferenceRole::Read),
        ],
    );
    // The private-field literal is still withheld. Neither hidden nor unavailable
    // pattern contributes a read to the exact set above.
    assert_eq!(
        result.omitted.get(&rift_protocol::read::EdgeKind::Writes),
        Some(&1)
    );
}

#[test]
fn rust_shadowed_value_and_conditional_module_do_not_reach_decoys() {
    let source = "#[cfg(test)] mod tasks;\n\
                  fn run() {}\n\
                  fn caller(run: fn()) { run(); crate::tasks::run(); }";
    let result = resolution(
        "rust",
        &[("src/lib.rs", source), ("src/tasks.rs", "pub fn run() {}")],
        &[("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")],
        WORK_MAX,
    );
    assert_eq!(calls(&result, "src/lib.rs").count(), 0);
    assert_eq!(result.unresolved_sites, 2);
}

#[test]
fn test_python_static_receiver_depth_declines_without_blocking_later_reads() {
    let deep = ".again()".repeat(40);
    let source = format!(
        "class Value:\n    count: int\n    def again(self) -> 'Value': return self\ndef deep(value: Value): return value{deep}.count\ndef short(value: Value): return value.again().count\n"
    );
    let result = resolution("python", &[("main.py", &source)], &[], WORK_MAX * 100);
    let reads = result
        .occurrences
        .iter()
        .filter(|edge| {
            edge.role == ReferenceRole::Read
                && edge.edge_kind.is_none()
                && target(edge) == "rift://symbol/local/~/python/main#Value/count"
        })
        .collect::<Vec<_>>();
    assert_eq!(reads.len(), 1, "{result:?}");
    assert_eq!(
        reads[0]
            .edge_from
            .as_ref()
            .map(rift_protocol::identity::SymbolFqdn::as_str),
        Some("rift://symbol/local/~/python/main#short")
    );
    assert!(!result.exhausted, "{result:?}");
}

#[test]
fn test_python_static_inherited_fields_keep_assigned_receiver_types() {
    let source = "class Value:\n    count: int\nclass Base:\n    value: object\nclass Middle(Base):\n    def __init__(self): self.value = Value()\nclass Child(Middle):\n    def __init__(self): self.value = Value()\n    def read(self):\n        alias = self.value\n        return self.value.count + alias.count\nclass GrandChild(Child):\n    def read(self): return self.value.count\n";
    let result = resolution("python", &[("main.py", source)], &[], WORK_MAX);
    let reads = result
        .occurrences
        .iter()
        .filter(|edge| edge.role == ReferenceRole::Read && edge.edge_kind.is_none())
        .map(target)
        .collect::<Vec<_>>();
    assert!(
        reads.contains(&"rift://symbol/local/~/python/main#Base/value"),
        "{result:?}"
    );
    assert_eq!(
        reads
            .iter()
            .filter(|target| **target == "rift://symbol/local/~/python/main#Value/count")
            .count(),
        3,
        "{result:?}"
    );
}

#[test]
fn test_python_static_checked_receivers_reject_shadowing_and_rebinding() {
    let source = "class Value:\n    count: int\ndef valid(value):\n    if not isinstance(value, Value) or disabled:\n        return\n    value.count = 1\ndef changed(value):\n    if not isinstance(value, Value): return\n    value = unknown()\n    value.count = 1\ndef shadowed(value, isinstance):\n    if not isinstance(value, Value): return\n    value.count = 1\ndef nested(value):\n    if not isinstance(value, Value): return\n    def write(): value.count = 1\n";
    let result = resolution("python", &[("main.py", source)], &[], WORK_MAX);
    let writes = result
        .occurrences
        .iter()
        .filter(|edge| edge.role == ReferenceRole::Write)
        .map(target)
        .collect::<Vec<_>>();
    assert_eq!(
        writes,
        ["rift://symbol/local/~/python/main#Value/count"],
        "{result:?}"
    );
}

#[test]
fn test_python_static_alias_cycles_and_function_objects_remain_unresolved() {
    let source = "class Value:\n    count: int\ndef build() -> Value: return Value()\ndef root(value: Value):\n    alias = value\n    alias.count = 1\n    build.count = 2\n    cyclic = cyclic.item\n    cyclic.count = 3\n    first = second\n    second = first\n    first.count = 4\n";
    let result = resolution("python", &[("main.py", source)], &[], WORK_MAX);
    let writes = result
        .occurrences
        .iter()
        .filter(|edge| edge.role == ReferenceRole::Write)
        .map(target)
        .collect::<Vec<_>>();
    assert_eq!(
        writes,
        ["rift://symbol/local/~/python/main#Value/count"],
        "{result:?}"
    );
    assert!(!result.exhausted, "{result:?}");
}

#[test]
fn test_python_static_inherited_fields_keep_the_declared_base_target() {
    let source = "class Base:\n    value: int\nclass Child(Base):\n    def __init__(self): self.value = 1\n    def read(self): return self.value\n";
    let result = resolution("python", &[("main.py", source)], &[], WORK_MAX);
    let accesses = result
        .occurrences
        .iter()
        .filter(|edge| {
            edge.edge_kind.is_none()
                && matches!(edge.role, ReferenceRole::Read | ReferenceRole::Write)
        })
        .map(target)
        .collect::<Vec<_>>();
    assert_eq!(
        accesses, ["rift://symbol/local/~/python/main#Base/value"; 2],
        "{result:?}"
    );
}

#[test]
fn test_python_static_aliases_and_return_annotations_resolve_members() {
    let source = "class Value:\n    count: int\n    def run(self): pass\ndef build() -> Value | None: return None\ndef root():\n    first = build()\n    second = first\n    second.count = 1\n    second.run()\n    build().count = 2\n    return build().count\n";
    let result = resolution("python", &[("main.py", source)], &[], WORK_MAX);
    let writes = result
        .occurrences
        .iter()
        .filter(|edge| edge.role == ReferenceRole::Write)
        .map(target)
        .collect::<Vec<_>>();
    assert_eq!(
        writes, ["rift://symbol/local/~/python/main#Value/count"; 2],
        "{result:?}"
    );
    assert!(
        calls(&result, "main.py")
            .any(|edge| target(edge) == "rift://symbol/local/~/python/main#Value/run"),
        "{result:?}"
    );
}

#[test]
fn test_python_static_module_aliases_and_instance_class_attributes() {
    let result = resolution(
        "python",
        &[
            (
                "pkg/__init__.py",
                "count = 0\nclass Value:\n    count = 0\n",
            ),
            (
                "main.py",
                "import pkg\nmodule = pkg\ndef root():\n    module.count = 1\n    value = pkg.Value()\n    alias = value\n    return alias.count\ndef nested():\n    class Base:\n        count = 0\n    class Child(Base):\n        count = 1\n    value = Child()\n    return value.count\n",
            ),
        ],
        &[],
        WORK_MAX,
    );
    assert!(
        result
            .occurrences
            .iter()
            .any(|edge| edge.role == ReferenceRole::Write
                && target(edge) == "rift://symbol/local/~/python/pkg#count"),
        "{result:?}"
    );
    assert!(
        result
            .occurrences
            .iter()
            .any(|edge| edge.role == ReferenceRole::Read
                && edge.edge_kind.is_none()
                && target(edge) == "rift://symbol/local/~/python/pkg#Value/count"),
        "{result:?}"
    );
    assert!(
        result
            .occurrences
            .iter()
            .any(|edge| edge.role == ReferenceRole::Read
                && edge.edge_kind.is_none()
                && target(edge) == "rift://symbol/local/~/python/main#nested/Child/count"),
        "{result:?}"
    );
}

#[test]
fn test_python_static_imports_keep_submodules_and_captured_external_exports() {
    let result = resolution(
        "python",
        &[
            (
                "main.py",
                "from pkg import models\nfrom pkg.bridge import External\n",
            ),
            ("pkg/__init__.py", ""),
            ("pkg/models.py", "class Value: pass\n"),
            (
                "pkg/bridge.py",
                "from external import External as External\n",
            ),
        ],
        &[],
        WORK_MAX,
    );
    let imported = result
        .occurrences
        .iter()
        .filter(|edge| {
            edge.role == ReferenceRole::Import && edge.binding.unit().key().as_str() == "main.py"
        })
        .map(target)
        .collect::<Vec<_>>();
    assert_eq!(
        imported,
        [
            "rift://symbol/local/~/python/pkg/models",
            "rift://symbol/local/~/python/pkg/bridge",
            "rift://symbol/local/~/python/pkg"
        ],
        "{result:?}"
    );
}

#[test]
fn test_python_cross_module_aliases_reuse_the_class_terminal() {
    use std::cell::Cell;

    let work = [2, 12].map(|links| {
        let mut modules = vec![
            ("sample/__init__.py".to_owned(), String::new()),
            (
                "sample/stage_00.py".to_owned(),
                "class Entry:\n    def visit(self): pass\nAlias = Entry\n".to_owned(),
            ),
        ];
        for stage in 1..=links {
            let previous = stage - 1;
            modules.push((
                format!("sample/stage_{stage:02}.py"),
                format!(
                    "from .stage_{previous:02} import Alias as Previous\nAlias = Previous\ndef run():\n    value = Previous()\n    value.visit()\n"
                ),
            ));
        }
        let final_path = &modules.last().expect("last module").0;
        let sources = modules
            .iter()
            .map(|(path, source)| (path.as_str(), source.as_str()))
            .collect::<Vec<_>>();
        let used = Cell::new(0);
        let result = resolution_by(
            "python",
            &sources,
            &[],
            1_000_000,
            &|graph, documents, input, budget| {
                super::resolve_by(graph, (documents, &[]), input, budget, |index, work, resolution| {
                    const LOOKUP_WORK: usize = 4096;
                    let file = index.files.get(final_path.as_str()).expect("final module");
                    let call = file
                        .facts
                        .calls()
                        .iter()
                        .find(|call| file.text(call.callee_range) == Some("Previous"))
                        .expect("constructor call");
                    let mut probe = super::Work::new(LOOKUP_WORK);
                    let target = index
                        .edge_python_call(file, call, &mut probe)
                        .expect("constructor target");
                    assert_eq!(target.symbol.name, "Entry");
                    used.set(LOOKUP_WORK - probe.budget.remaining());
                    index.resolve_files(super::FileWork::CAPTURED, work, resolution);
                })
            },
        );
        assert!(!result.exhausted);
        if links == 2 {
            let fallback = resolution("python", &sources, &[], WORK_MAX);
            assert!(!fallback.exhausted);
            assert_eq!(labelled(&result), labelled(&fallback));
        }
        assert_eq!(
            calls(&result, final_path).map(target).collect::<Vec<_>>(),
            [
                "rift://symbol/local/~/python/sample/stage_00#Entry",
                "rift://symbol/local/~/python/sample/stage_00#Entry/visit",
            ],
            "{result:?}"
        );
        used.get()
    });
    assert!(work[0] > 0);
    assert!(work[1] <= 2 * work[0], "{work:?}");
}

#[test]
fn test_python_static_reexports_keep_module_import_owners() {
    let source = "from pkg import Value\n";
    let result = resolution(
        "python",
        &[
            ("pkg/__init__.py", "from .models import Value as Value\n"),
            ("pkg/models.py", "class Value: pass\n"),
            ("main.py", source),
        ],
        &[],
        WORK_MAX,
    );
    let imports = result
        .occurrences
        .iter()
        .filter(|edge| edge.role == ReferenceRole::Import)
        .collect::<Vec<_>>();
    assert_eq!(imports.len(), 4, "{result:?}");
    let written = imports
        .iter()
        .find(|edge| {
            edge.binding.unit().key().as_str() == "main.py"
                && target(edge) == "rift://symbol/local/~/python/pkg"
        })
        .expect("written package import");
    assert_eq!(source_of(written, source), "pkg");
    for (unit, owner) in [("main.py", "main"), ("pkg/__init__.py", "pkg")] {
        let edge = imports
            .iter()
            .find(|edge| {
                edge.binding.unit().key().as_str() == unit
                    && target(edge) == "rift://symbol/local/~/python/pkg/models#Value"
            })
            .expect("terminal value import");
        assert_eq!(
            edge.edge_from.as_ref().expect("import owner").as_str(),
            format!("rift://symbol/local/~/python/{owner}")
        );
    }
}

/// The aliases the fixture's Python re-exports establish, each with its defining target.
fn python_reexport_aliases(sources: &[(&str, &str)]) -> Vec<(String, String)> {
    let language = Language::from_identity_segment("python").expect("fixture language");
    let parsed = parse_sources(sources);
    let selected = parsed
        .iter()
        .zip(sources)
        .map(|((path, facts), (_, source))| SelectedFile {
            path,
            source,
            syntax: facts,
            identity: facts.source_identity().expect("captured file").clone(),
        })
        .collect::<Vec<_>>();
    let package_sources = selected
        .iter()
        .map(|source| {
            PackageSource::new(source.path, source.source).with_identity(&source.identity)
        })
        .collect::<Vec<_>>();
    let input = ModulePlacementInput::project(
        &SymbolNamespace::Local,
        &language,
        &package_sources,
        &[],
        &[],
        ExactPackageLimits::new(32, 32_768),
    )
    .expect("fixture namespace");
    let mut aliases = prepare_context(&input, &selected)
        .exports
        .iter()
        .map(|export| {
            (
                export.identity.as_str().to_owned(),
                export.target.as_str().to_owned(),
            )
        })
        .collect::<Vec<_>>();
    aliases.sort();
    aliases
}

/// A package that imports a name and lists it in a static `__all__` aliases the defining
/// declaration as the explicit `from m import X as X` does, whatever else reads the name. A
/// computed list, a later module-level binding or deletion of the name, a removed entry, a name
/// nothing binds, and an import that is not unconditional at module level alias nothing.
#[test]
fn test_python_static_all_reexports_alias_the_imported_declaration() {
    let defining = ("pkg/_client.py", "class Client: pass\n");
    let alias = (
        "rift://symbol/local/~/python/pkg#Client".to_owned(),
        "rift://symbol/local/~/python/pkg/_client#Client".to_owned(),
    );
    for (package, aliased) in [
        (
            "from ._client import Client\n__all__ = [\"Client\"]\n",
            true,
        ),
        ("from ._client import Client as Client\n", true),
        (
            "from ._client import Client\n__all__ = [\"Client\"]\n@Client\ndef run(): pass\n",
            true,
        ),
        (
            "from ._client import Client\n__all__ = [\"Client\"]\ntry:\n    pass\nexcept Client:\n    pass\n",
            true,
        ),
        (
            "from ._client import Client\n__all__ = [\"Client\"]\ndef f(Client): ...\n",
            true,
        ),
        (
            "from ._client import Client\n__all__ = []\n__all__ += [\"Client\"]\n",
            true,
        ),
        (
            "from ._other import *\nfrom ._client import Client\n__all__ = [\"Client\"]\n",
            true,
        ),
        (
            "from ._client import Client\n__all__ = [\"Client\"] + names()\n",
            false,
        ),
        (
            "from ._client import Client\n__all__ = [\"Client\"]\nClient = None\n",
            false,
        ),
        (
            "from ._client import Client\n__all__ = [\"Client\"]\ndef Client(): pass\n",
            false,
        ),
        (
            "from ._client import Client\n__all__ = [\"Client\"]\nclass Client: pass\n",
            false,
        ),
        (
            "from ._client import Client\n__all__ = [\"Client\"]\nfrom ._other import Client\n",
            false,
        ),
        (
            "from ._client import Client\n__all__ = [\"Client\"]\ndel Client\n",
            false,
        ),
        (
            "from ._client import Client\n__all__ = [\"Client\"]\n__all__.remove(\"Client\")\n",
            false,
        ),
        (
            "from ._client import Client\n__all__ = [\"Client\"]\ndef load():\n    global Client\n    Client = None\n",
            false,
        ),
        ("__all__ = [\"Client\"]\n", false),
        (
            "def load():\n    from ._client import Client\n__all__ = [\"Client\"]\n",
            false,
        ),
        (
            "class Holder:\n    from ._client import Client\n__all__ = [\"Client\"]\n",
            false,
        ),
        (
            "if flag:\n    from ._client import Client\n__all__ = [\"Client\"]\n",
            false,
        ),
        (
            "try:\n    from ._client import Client\nexcept ImportError:\n    pass\n__all__ = [\"Client\"]\n",
            false,
        ),
    ] {
        let aliases = python_reexport_aliases(&[("pkg/__init__.py", package), defining]);
        let expected = if aliased {
            vec![alias.clone()]
        } else {
            Vec::new()
        };
        assert_eq!(aliases, expected, "{package}");
    }
}

/// A listed import aliases at the module that lists it, a plain module as a package does, under
/// the name the import binds.
#[test]
fn test_python_static_all_reexports_alias_at_the_listing_module() {
    let defining = ("pkg/_client.py", "class Client: pass\n");
    let target = "rift://symbol/local/~/python/pkg/_client#Client".to_owned();
    let aliases = python_reexport_aliases(&[
        ("pkg/__init__.py", ""),
        (
            "pkg/api.py",
            "from ._client import Client\n__all__ = [\"Client\"]\n",
        ),
        defining,
    ]);
    assert_eq!(
        aliases,
        [(
            "rift://symbol/local/~/python/pkg/api#Client".to_owned(),
            target.clone(),
        )]
    );
    let aliases = python_reexport_aliases(&[
        (
            "pkg/__init__.py",
            "from ._client import Client as Public\n__all__ = [\"Public\"]\n",
        ),
        defining,
    ]);
    assert_eq!(
        aliases,
        [("rift://symbol/local/~/python/pkg#Public".to_owned(), target)]
    );
}

#[test]
fn test_python_static_super_calls_and_typed_parameters() {
    let source = "class Base:\n    def __init__(self): pass\n    def run(self): pass\nclass Child(Base):\n    def __init__(self): super().__init__()\n    @classmethod\n    def build(cls): return cls()\n    @staticmethod\n    def invoke(value: Base): value.run()\ndef root(value: 'Base'):\n    value.run()\n";
    let result = resolution("python", &[("main.py", source)], &[], WORK_MAX);
    assert_eq!(
        calls(&result, "main.py").map(target).collect::<Vec<_>>(),
        [
            "rift://symbol/local/~/python/main#Base/__init__",
            "rift://symbol/local/~/python/main#Child",
            "rift://symbol/local/~/python/main#Base/run",
            "rift://symbol/local/~/python/main#Base/run",
        ],
        "{result:?}"
    );
}

#[test]
fn test_python_static_annotations_keep_values_and_reject_ambiguous_receivers() {
    let source = "class Value:\n    count: int = 0\n    def run(self): pass\nclass Owner:\n    def __init__(self):\n        self.value: Value | None = None\n    def run(self):\n        self.value.run()\n        self.value.count += 1\ncurrent: Value\ndef root(value: Value | Owner, cyclic: cyclic):\n    value.run()\n    cyclic.run()\n    return current.count\n";
    let result = resolution("python", &[("main.py", source)], &[], WORK_MAX);
    assert_eq!(
        calls(&result, "main.py").map(target).collect::<Vec<_>>(),
        ["rift://symbol/local/~/python/main#Value/run"],
        "{result:?}"
    );
    let reads = result
        .occurrences
        .iter()
        .filter(|edge| edge.role == ReferenceRole::Read && edge.edge_kind.is_none())
        .map(target)
        .collect::<Vec<_>>();
    assert!(
        reads.contains(&"rift://symbol/local/~/python/main#Owner/value"),
        "{reads:?}"
    );
    assert_eq!(
        reads
            .iter()
            .filter(|target| **target == "rift://symbol/local/~/python/main#Value/count")
            .count(),
        2,
        "{reads:?}"
    );
}

#[test]
fn test_python_static_super_rejects_shadowed_and_static_calls() {
    let source = "class Base:\n    def run(self): pass\nclass Child(Base):\n    @staticmethod\n    def invalid(): super().run()\n    def shadowed(self, super): super().run()\n    def explicit(self): super(Child, self).run()\n    def rebound(self): self = None; super().run()\n    def valid(self): super( ).run()\n";
    let result = resolution("python", &[("main.py", source)], &[], WORK_MAX);
    assert_eq!(
        calls(&result, "main.py").map(target).collect::<Vec<_>>(),
        ["rift://symbol/local/~/python/main#Base/run"],
        "{result:?}"
    );
}

#[test]
fn test_python_static_module_chains_and_decorated_calls_keep_their_owners() {
    let source = "import pkg.handlers\nfrom pkg import leaf\nfirst = leaf()\nsecond = pkg.handlers.leaf()\nclass Owner:\n    value = leaf()\n";
    let result = resolution(
        "python",
        &[
            ("main.py", source),
            ("pkg/__init__.py", "from .handlers import leaf as leaf\n"),
            ("pkg/handlers.py", "@decorator\ndef leaf(): pass\n"),
        ],
        &[],
        WORK_MAX,
    );
    let calls = calls(&result, "main.py").collect::<Vec<_>>();
    assert_eq!(calls.len(), 3, "{result:?}");
    for (call, owner) in calls.into_iter().zip(["main", "main", "main#Owner"]) {
        assert_eq!(
            target(call),
            "rift://symbol/local/~/python/pkg/handlers#leaf"
        );
        assert_eq!(
            call.edge_from
                .as_ref()
                .map(rift_protocol::identity::SymbolFqdn::as_str),
            Some(format!("rift://symbol/local/~/python/{owner}").as_str())
        );
    }
}

#[test]
fn test_python_static_constructor_bindings_follow_named_members_only() {
    let source = "class Value:\n    def run(self): pass\nclass Owner:\n    def __init__(self): self.value = Value()\n    def run(self): self.value.run()\ndef factory(): return Value()\ndef root():\n    value.run()\n    value = Value()\n    value.run()\n    unknown = factory()\n    unknown.run()\n    first, second = Value()\n    first.run()\n    second.run()\n";
    let result = resolution("python", &[("main.py", source)], &[], WORK_MAX);
    let methods = calls(&result, "main.py")
        .filter(|call| target_path_ends_with(call, &["run"]))
        .map(target)
        .collect::<Vec<_>>();
    assert_eq!(
        methods,
        [
            "rift://symbol/local/~/python/main#Value/run",
            "rift://symbol/local/~/python/main#Value/run"
        ],
        "{result:?}"
    );
}

#[test]
fn test_python_calls_in_local_initializers_keep_the_enclosing_callable() {
    let source = "def leaf(): return 1\ndef root():\n    value: int = leaf()\n    def nested():\n        other = leaf()\n    return leaf()\n";
    let result = resolution("python", &[("main.py", source)], &[], WORK_MAX);
    let callers = calls(&result, "main.py")
        .map(|call| {
            call.edge_from
                .as_ref()
                .map(rift_protocol::identity::SymbolFqdn::as_str)
        })
        .collect::<Vec<_>>();
    assert_eq!(
        callers,
        [
            Some("rift://symbol/local/~/python/main#root"),
            Some("rift://symbol/local/~/python/main#root/nested"),
            Some("rift://symbol/local/~/python/main#root"),
        ]
    );
}

#[test]
fn test_python_static_calls_resolve_receivers_constructors_and_reexports() {
    let source = "from pkg import Derived\nimport pkg.models as models\ndef root():\n    Derived()\n    models.Derived()\n    Derived.create()\nclass Child(Derived):\n    def run(self):\n        self.base()\n        self.run()\n";
    let result = resolution(
        "python",
        &[
            ("main.py", source),
            (
                "pkg/__init__.py",
                "from .models import Derived as Derived\n",
            ),
            (
                "pkg/models.py",
                "class Base(External):\n    def base(self): pass\nclass Derived(Base):\n    @staticmethod\n    def create(): pass\n",
            ),
        ],
        &[],
        WORK_MAX,
    );
    assert_eq!(calls(&result, "main.py").count(), 5, "{result:?}");
}

#[test]
fn test_python_static_contains_accesses_overrides_and_type_usage() {
    use rift_protocol::read::EdgeKind;
    let source = "import models\nclass Base:\n    value: int = 0\n    def run(self): pass\nclass Child(Base):\n    def run(self, value: models.Value) -> models.Value:\n        self.value = value\n        self.value += 1\n        return models.current\n";
    let result = resolution(
        "python",
        &[
            ("main.py", source),
            ("models.py", "class Value: pass\ncurrent: Value\n"),
        ],
        &[],
        WORK_MAX,
    );
    for (kind, minimum) in [
        (EdgeKind::Contains, 7),
        (EdgeKind::Reads, 2),
        (EdgeKind::Writes, 2),
        (EdgeKind::Overrides, 1),
        (EdgeKind::HasType, 3),
        (EdgeKind::Imports, 1),
    ] {
        let count = result
            .occurrences
            .iter()
            .filter(|occurrence| {
                occurrence.edge_kind.unwrap_or(match occurrence.role {
                    ReferenceRole::Read => EdgeKind::Reads,
                    ReferenceRole::Write => EdgeKind::Writes,
                    ReferenceRole::Type => EdgeKind::HasType,
                    ReferenceRole::Import => EdgeKind::Imports,
                    _ => EdgeKind::References,
                }) == kind
            })
            .count();
        assert!(count >= minimum, "{kind:?}: {count}; {result:?}");
    }
}

#[test]
fn test_python_static_bindings_keep_lexical_scopes_and_class_order() {
    let source = "def leaf(): pass\ndef run():\n    first, second = (1, 2)\n    values = [leaf() for item in []]\n    leaf()\nclass Root:\n    def run(self): pass\nclass Left(Root): pass\nclass Right(Root):\n    def run(self): pass\nclass Child(Left, Right):\n    def run(  # type: ignore\n        self): self.run(); self.other()\n    def other(self): leaf()\n    @staticmethod\n    def static(self): self.run()\n";
    let result = resolution("python", &[("main.py", source)], &[], WORK_MAX);
    let targets = calls(&result, "main.py").map(target).collect::<Vec<_>>();
    assert_eq!(
        targets,
        [
            "rift://symbol/local/~/python/main#leaf",
            "rift://symbol/local/~/python/main#leaf",
            "rift://symbol/local/~/python/main#Child/run",
            "rift://symbol/local/~/python/main#Child/other",
            "rift://symbol/local/~/python/main#leaf",
        ],
        "{result:?}"
    );
    let overridden = result
        .occurrences
        .iter()
        .filter(|edge| edge.edge_kind == Some(rift_protocol::read::EdgeKind::Overrides))
        .map(target)
        .collect::<Vec<_>>();
    assert!(
        overridden.contains(&"rift://symbol/local/~/python/main#Right/run"),
        "{overridden:?}"
    );
}

#[test]
fn test_python_static_namespace_packages_and_forward_type_arguments() {
    let source = "import pkg.models\nfrom pkg import models\nclass Child(pkg.models.Base[models.Value]):\n    def run(self, value: list['pkg.models.Value']) -> 'models.Value': pass\n";
    let result = resolution(
        "python",
        &[
            ("main.py", source),
            ("pkg/models.py", "class Base: pass\nclass Value: pass\n"),
        ],
        &[],
        WORK_MAX,
    );
    let types = result
        .occurrences
        .iter()
        .filter(|edge| edge.role == ReferenceRole::Type && edge.edge_kind.is_none())
        .map(target)
        .collect::<Vec<_>>();
    assert_eq!(
        types
            .iter()
            .filter(|id| **id == "rift://symbol/local/~/python/pkg/models#Value")
            .count(),
        3,
        "{result:?}"
    );
    assert!(
        result
            .occurrences
            .iter()
            .any(|edge| edge.edge_kind == Some(rift_protocol::read::EdgeKind::Extends)),
        "{result:?}"
    );
}

#[test]
fn test_python_global_and_nonlocal_names_do_not_block_other_bindings() {
    let source = "from jobs import leaf\ndef root():\n    active = False\n    def finish():\n        nonlocal active\n        active = True\n        leaf()\n    def send():\n        nonlocal active\n        finish()\n    def global_call():\n        global leaf\n        leaf()\n";
    let result = resolution(
        "python",
        &[("main.py", source), ("jobs.py", "def leaf(): pass\n")],
        &[],
        WORK_MAX,
    );
    assert_eq!(calls(&result, "main.py").count(), 3, "{result:?}");
}

#[test]
fn test_python_static_incomplete_bases_keep_only_the_first_base_member() {
    let source = "class Root:\n    def inherited(self): pass\nclass Left(Root):\n    def own(self): pass\nclass Right(External): pass\nclass Child(Left, Right):\n    def run(self):\n        self.own()\n        self.inherited()\n";
    let result = resolution("python", &[("main.py", source)], &[], WORK_MAX);
    assert_eq!(
        calls(&result, "main.py").map(target).collect::<Vec<_>>(),
        ["rift://symbol/local/~/python/main#Left/own"]
    );
    assert!(!result.exhausted);
    let exhausted = resolution("python", &[("main.py", source)], &[], 1);
    assert!(exhausted.exhausted);
    assert!(exhausted.occurrences.is_empty());
}

#[test]
fn test_rust_grouped_imports_and_known_receivers_resolve_calls() {
    let source = "mod jobs; use crate::jobs::{Task, leaf as run}; fn root(task: &Task) { run(); Task::new(); task.execute(); }";
    let result = resolution(
        "rust",
        &[
            ("src/lib.rs", source),
            (
                "src/jobs.rs",
                "pub struct Task; pub fn leaf() {} impl Task { pub fn new() -> Self { Self } pub fn execute(&self) {} }",
            ),
        ],
        &[("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")],
        WORK_MAX,
    );
    let found = calls(&result, "src/lib.rs")
        .map(|edge| source_of(edge, source))
        .collect::<Vec<_>>();
    assert_eq!(
        found,
        ["run()", "Task::new()", "task.execute()"],
        "{result:?}"
    );
}

#[test]
fn test_rust_generic_impl_self_and_trait_calls_resolve() {
    let source = "trait Run { fn run(&self); } struct Task<T> { value: T } impl<T> Task<T> { fn new() {} fn execute(&self) { Self::new(); self.run(); } } impl<T> Run for Task<T> { fn run(&self) { self.execute(); } }";
    let result = resolution(
        "rust",
        &[("src/lib.rs", source)],
        &[("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")],
        WORK_MAX,
    );
    let found = calls(&result, "src/lib.rs")
        .map(|edge| source_of(edge, source))
        .collect::<Vec<_>>();
    assert_eq!(
        found,
        ["Self::new()", "self.run()", "self.execute()"],
        "{result:?}"
    );
}

#[test]
fn test_rust_reference_aliases_probe_their_defining_type() {
    let manifest = [("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")];
    for (prefix, alias_file, generic, alias, trait_call) in [
        (
            "mod types; use crate::types::Alias;",
            "pub type Alias = Vec<u8>;",
            "",
            "Alias",
            false,
        ),
        ("pub type Alias<T> = Vec<T>;", "", "<T>", "Alias<T>", false),
        (
            "mod types; use crate::types::Alias;",
            "use std::vec::Vec as List; pub type Alias<T> = List<T>;",
            "<T>",
            "Alias<T>",
            false,
        ),
        (
            "mod types; use crate::types::Alias;",
            "mod inner { pub type List<T> = Vec<T>; } pub type Alias<T> = inner::List<T>;",
            "<T>",
            "Alias<T>",
            false,
        ),
        (
            "mod types; use crate::types::Alias;",
            "pub struct Vec<T>(pub T); pub type Alias<T> = Vec<T>;",
            "<T>",
            "Alias<T>",
            true,
        ),
        ("pub type Alias<Vec> = Vec;", "", "<T>", "Alias<T>", true),
    ] {
        let source = format!(
            "{prefix}\npub trait Q {{ fn len(&self) -> usize; fn probe(self) -> usize; }}\nimpl{generic} Q for &{alias} {{ fn len(&self) -> usize {{ 99 }} fn probe(self) -> usize {{ self.len() }} }}\n"
        );
        let mut files = vec![("src/lib.rs", source.as_str())];
        if !alias_file.is_empty() {
            files.push(("src/types.rs", alias_file));
        }
        let result = resolution("rust", &files, &manifest, WORK_MAX);
        assert!(!result.exhausted, "{source}");
        assert_eq!(
            calls(&result, "src/lib.rs").any(|edge| source_of(edge, &source) == "self.len()"),
            trait_call,
            "{source}\n{alias_file}"
        );
        assert_eq!(
            result.occurrences.iter().any(|edge| {
                edge.role == ReferenceRole::Read && source_of(edge, &source) == "self.len"
            }),
            trait_call,
            "{source}\n{alias_file}"
        );
        let site = u64::try_from(source.find("self.len()").expect("call site")).expect("offset");
        assert_eq!(
            result.edge_calls.values().any(|coverage| {
                !coverage.unavailable && coverage.unresolved.iter().any(|range| range.start == site)
            }),
            !trait_call,
            "{source}\n{alias_file}"
        );
    }
}

#[test]
fn test_rust_enclosing_trait_calls_keep_the_implementation_binding() {
    let source = "pub mod t { pub trait A { fn make(value: u8) -> Self; fn wrap(value: u8) -> Self; } pub trait B { fn make(value: u8) -> Self; } }\npub struct Error;\nimpl t::A for Error { fn make(_: u8) -> Self { Error } fn wrap(value: u8) -> Self { Error::make(value) } }\nimpl t::B for Error { fn make(_: u8) -> Self { Error } }\nmod outside { use super::t::B; pub fn build() -> super::Error { super::Error::make(1) } }\n";
    let result = resolution(
        "rust",
        &[("src/lib.rs", source)],
        &[("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")],
        WORK_MAX,
    );
    let call = calls(&result, "src/lib.rs")
        .find(|call| source_of(call, source) == "Error::make(value)")
        .expect("call inside the trait implementation");
    let binding = call.target_binding.as_ref().expect("target declaration");
    let implementation = "impl t::A for Error { ";
    let declaration = "fn make(_: u8) -> Self { Error }";
    let start = source.find(implementation).expect("implementation") + implementation.len();
    let end = start + declaration.len();
    assert_eq!(&source[start..end], declaration);
    assert_eq!(
        binding.unit().to_string(),
        "rift://source?namespace=local&path=src/lib.rs"
    );
    assert_eq!(
        binding.range().start(),
        u64::try_from(start).expect("start")
    );
    assert_eq!(binding.range().end(), u64::try_from(end).expect("end"));
    assert_eq!(
        target(call),
        "rift://symbol/local/~/rust/fixture#Error/make"
    );
}

#[test]
fn test_rust_nested_use_groups_keep_module_aliases_and_globs() {
    for source in [
        "mod jobs; use crate::jobs::{self as tasks, *}; fn root() { leaf(); tasks::leaf(); }",
        "mod jobs; use jobs::{self as tasks, *}; fn root() { leaf(); tasks::leaf(); }",
    ] {
        let result = resolution(
            "rust",
            &[("src/lib.rs", source), ("src/jobs.rs", "pub fn leaf() {}")],
            &[("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")],
            WORK_MAX,
        );
        let found = calls(&result, "src/lib.rs")
            .map(|edge| source_of(edge, source))
            .collect::<Vec<_>>();
        assert_eq!(found, ["leaf()", "tasks::leaf()"], "{result:?}");
    }
}

#[test]
fn test_rust_tuple_bindings_keep_unrelated_calls() {
    let source = "fn leaf() {} fn root() { let (left, right) = (0, 1); leaf(); }";
    let result = resolution(
        "rust",
        &[("src/lib.rs", source)],
        &[("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")],
        WORK_MAX,
    );
    assert_eq!(calls(&result, "src/lib.rs").count(), 1, "{result:?}");
}

#[test]
fn test_typescript_declared_receiver_fields_follow_aliases_without_cycles() {
    let source = "interface Leaf { run(): void; value: number; } interface Outer { inner: Leaf; } type Alias = Outer; type Cycle = Cycle; function root(input: Alias, cycle: Cycle) { input.inner.run(); cycle.run(); return input.inner.value; }";
    let result = resolution("typescript", &[("main.ts", source)], &[], WORK_MAX);
    assert_eq!(
        calls(&result, "main.ts").map(target).collect::<Vec<_>>(),
        ["rift://symbol/local/~/typescript/@file/main.ts#Leaf/run"]
    );
    assert!(
        result
            .occurrences
            .iter()
            .any(|edge| edge.role == ReferenceRole::Read
                && target_path_ends_with(edge, &["Leaf", "value"]))
    );
}

#[test]
fn test_typescript_deferred_lookup_keeps_immediately_invoked_functions_unresolved() {
    let source = "(() => leaf())(); const leaf = () => {}; function deferred() { future(); } const future = () => {};";
    let result = resolution("typescript", &[("main.ts", source)], &[], WORK_MAX);
    assert_eq!(
        calls(&result, "main.ts").map(target).collect::<Vec<_>>(),
        ["rift://symbol/local/~/typescript/@file/main.ts#future"]
    );
}

#[test]
fn test_typescript_lexical_accesses_keep_patterns_and_loop_sources() {
    let source = "let value = 0; let other = []; function root({value: local = value}) { ({value} = other); for (const item of other) { value += item; } return {value}; }";
    let result = resolution("typescript", &[("main.ts", source)], &[], WORK_MAX);
    let count = |name: &str, role| {
        result
            .occurrences
            .iter()
            .filter(|edge| edge.role == role && target_path_ends_with(edge, &[name]))
            .count()
    };
    assert_eq!(count("value", ReferenceRole::Read), 3);
    assert_eq!(count("value", ReferenceRole::Write), 2);
    assert_eq!(count("other", ReferenceRole::Read), 2);
}

#[test]
fn test_typescript_declared_receiver_types_reject_qualified_alias_cycles() {
    let source = "type Broken = Broken.Member; function root(input: Broken) { input.run(); }";
    let result = resolution("typescript", &[("main.ts", source)], &[], 256);
    assert_eq!(calls(&result, "main.ts").count(), 0);
    assert!(!result.exhausted);
}

#[test]
fn test_typescript_deferred_lookup_keeps_decorator_calls_immediate() {
    let source = "class Box { @later() run() {} } const later = () => {}; function root(arg = future()) { later(); } const future = () => {};";
    let result = resolution("typescript", &[("main.ts", source)], &[], WORK_MAX);
    assert_eq!(
        calls(&result, "main.ts")
            .filter(|edge| target_path_ends_with(edge, &["later"]))
            .count(),
        1
    );
    assert_eq!(
        calls(&result, "main.ts")
            .filter(|edge| target_path_ends_with(edge, &["future"]))
            .count(),
        1
    );
}

#[test]
fn test_typescript_loop_assignment_records_writes_and_invalidates_calls() {
    let source = "let value = 0; const values = []; function leaf() {} function root() { for (value of values) {} for (leaf of values) { leaf(); } }";
    let result = resolution("typescript", &[("main.ts", source)], &[], WORK_MAX);
    assert_eq!(
        result
            .occurrences
            .iter()
            .filter(
                |edge| edge.role == ReferenceRole::Write && target_path_ends_with(edge, &["value"])
            )
            .count(),
        1
    );
    assert_eq!(
        calls(&result, "main.ts")
            .filter(|edge| target_path_ends_with(edge, &["leaf"]))
            .count(),
        0
    );
}

#[test]
fn test_typescript_declared_annotations_keep_partial_extraction() {
    for broken in [
        "type Broken = ;",
        "function bad(input: ) {}",
        "interface Broken { value: }",
    ] {
        let source = format!("{broken} function leaf() {{}} export function root() {{ leaf(); }}");
        let result = resolution("typescript", &[("main.ts", &source)], &[], WORK_MAX);
        assert_eq!(
            calls(&result, "main.ts")
                .filter(|edge| target_path_ends_with(edge, &["leaf"]))
                .count(),
            1,
            "{broken}"
        );
    }
}

#[test]
fn test_typescript_declared_receiver_types_allow_annotation_comments() {
    let source =
        "interface Box { run(): void; } function root(input: /* type */ Box) { input.run(); }";
    let result = resolution("typescript", &[("main.ts", source)], &[], WORK_MAX);
    assert_eq!(
        calls(&result, "main.ts").map(target).collect::<Vec<_>>(),
        ["rift://symbol/local/~/typescript/@file/main.ts#Box/run"]
    );
}

#[test]
fn test_typescript_qualified_annotation_names_are_not_value_accesses() {
    let source = "namespace Types { export interface Value {} } function root(input: Types.Value) { return input; }";
    let result = resolution("typescript", &[("main.ts", source)], &[], WORK_MAX);
    assert_eq!(
        result
            .occurrences
            .iter()
            .filter(
                |edge| edge.role == ReferenceRole::Read && target_path_ends_with(edge, &["Types"])
            )
            .count(),
        0
    );
    assert_eq!(
        result
            .occurrences
            .iter()
            .filter(|edge| edge.role == ReferenceRole::Type
                && target_path_ends_with(edge, &["Types", "Value"]))
            .count(),
        1
    );
}

#[test]
fn test_typescript_declaration_type_use_selects_the_physical_merged_alias() {
    let source = "export declare namespace Shape { export type Nested = { item?: Shape }; } export type Shape = { label: string }; declare namespace Types { export interface Member {} } export type Qualified = Types.Member;";
    let path = "main.d.ts";
    let result = resolution("typescript", &[(path, source)], &[], WORK_MAX);
    let reference_start = u64::try_from(source.find("?: Shape").expect("type reference") + 3)
        .expect("reference start");
    let mut occurrences = result.occurrences.iter().filter(|edge| {
        edge.role == ReferenceRole::Type && edge.binding.range().start() == reference_start
    });
    let edge = occurrences.next().expect("merged alias use");
    assert_eq!(source_of(edge, source), "Shape");
    assert_eq!(edge.binding.unit().key().as_str(), path);
    assert_eq!(
        target(edge),
        "rift://symbol/local/~/typescript/@file/main.d.ts#Shape"
    );
    let physical = edge.target_binding.as_ref().expect("physical alias");
    assert_eq!(physical.unit(), edge.binding.unit());
    let declaration = "type Shape = { label: string };";
    let alias_start =
        u64::try_from(source.find(declaration).expect("alias declaration")).expect("alias start");
    let alias_length = u64::try_from(declaration.len()).expect("alias length");
    assert_eq!(physical.range().start(), alias_start);
    assert_eq!(physical.range().end(), alias_start + alias_length);
    assert!(occurrences.next().is_none());
    assert!(result.occurrences.iter().any(|edge| {
        edge.role == ReferenceRole::Type
            && source_of(edge, source) == "Types.Member"
            && target_path_ends_with(edge, &["Types", "Member"])
    }));
}

#[test]
fn test_typescript_merged_alias_refuses_competing_and_wrong_space_bindings() {
    let fixtures = [
        "declare namespace Shape { export type Nested = { item?: Shape }; }",
        "export declare namespace Shape { export type Nested = { item?: Shape }; } export type Shape = number; export type Shape = string;",
        "export declare namespace Shape { export type Nested<Shape> = { item?: Shape }; } export type Shape = number;",
        "declare namespace Shape { export type Nested = { item?: Shape }; } export type Shape = number;",
        "declare namespace Shapes { export type Shape = number; } declare namespace Shape { export type Nested = { item?: Shape }; }",
    ];
    for path in ["main.d.ts", "main.ts"] {
        let logical = format!("rift://symbol/local/~/typescript/@file/{path}#Shape");
        for source in fixtures {
            let result = resolution("typescript", &[(path, source)], &[], WORK_MAX);
            assert!(
                !result.occurrences.iter().any(|edge| {
                    edge.role == ReferenceRole::Type
                        && source_of(edge, source) == "Shape"
                        && target(edge) == logical
                }),
                "{path} {source}: {result:?}"
            );
        }
    }
}

#[test]
fn test_typescript_source_type_use_selects_the_physical_merged_alias() {
    let source = "export namespace Result { export function make() {} }
export type Result<T> = { data: T };
export type One = Result<number>;
export type Runtime = typeof Result;
export type Shadow<Result> = Result;
export namespace Other { export type Result<T> = T; export type Two = Result<string>; }";
    let result = resolution("typescript", &[("main.ts", source)], &[], WORK_MAX);
    let logical = "rift://symbol/local/~/typescript/@file/main.ts#Result";
    let annotation = source.find("Result<number>").expect("type annotation");
    let mut alias_types = result
        .occurrences
        .iter()
        .filter(|edge| edge.role == ReferenceRole::Type && target(edge) == logical);
    let edge = alias_types.next().expect("merged type alias");
    assert!(alias_types.next().is_none());
    assert_eq!(source_of(edge, source), "Result");
    assert_eq!(
        edge.binding.range().start(),
        u64::try_from(annotation).expect("type start")
    );
    let physical = edge.target_binding.as_ref().expect("physical type alias");
    assert_eq!(physical.unit(), edge.binding.unit());
    let declaration = "type Result<T> = { data: T };";
    let alias_start = source.find(declaration).expect("type declaration");
    assert_eq!(
        physical.range().start(),
        u64::try_from(alias_start).expect("alias start")
    );
    assert_eq!(
        physical.range().end(),
        u64::try_from(alias_start + declaration.len()).expect("alias end")
    );
    assert!(result.occurrences.iter().any(|edge| {
        edge.role == ReferenceRole::Type
            && source_of(edge, source) == "Result"
            && target(edge).ends_with("@file/main.ts#Other/Result")
    }));
}

#[test]
fn test_rust_trait_default_and_explicit_bounds_keep_source_and_identity() {
    let source = "pub trait Count { fn remaining(&self) -> usize; fn get(&self) -> usize { self.remaining() } } pub fn generic<T: Count>(item: &T) -> usize { item.remaining() } pub fn bounded<T>(item: &T) -> usize where T: Count { item.remaining() }";
    let result = resolution(
        "rust",
        &[("src/lib.rs", source)],
        &[("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")],
        WORK_MAX,
    );
    let resolved = calls(&result, "src/lib.rs")
        .map(|edge| (source_of(edge, source), target(edge)))
        .collect::<Vec<_>>();
    assert_eq!(
        resolved,
        [
            (
                "self.remaining()",
                "rift://symbol/local/~/rust/fixture#Count/remaining"
            ),
            (
                "item.remaining()",
                "rift://symbol/local/~/rust/fixture#Count/remaining"
            ),
            (
                "item.remaining()",
                "rift://symbol/local/~/rust/fixture#Count/remaining"
            )
        ]
    );
}

#[test]
fn test_rust_bound_lookup_refuses_unknown_and_competing_traits() {
    let source = "trait Count { fn remaining(&self); } trait Other { fn remaining(&self); } trait Marker {} fn unique<T: Marker + Count>(item: &T) { item.remaining(); } fn competing<T: Count + Other>(item: &T) { item.remaining(); } fn unknown<T: Count + missing::Other>(item: &T) { item.remaining(); } fn higher<T: Count + for<'a> missing::Other<'a>>(item: &T) { item.remaining(); } fn shadow<T: Count>(item: &T) { let item = 1; item.remaining(); }";
    let result = resolution(
        "rust",
        &[("src/lib.rs", source)],
        &[("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")],
        WORK_MAX,
    );
    let resolved = calls(&result, "src/lib.rs").collect::<Vec<_>>();
    assert_eq!(resolved.len(), 1);
    assert_eq!(
        target(resolved[0]),
        "rift://symbol/local/~/rust/fixture#Count/remaining"
    );
    assert_eq!(
        resolved[0].binding.range().start(),
        u64::try_from(source.find("item.remaining()").expect("unique receiver")).expect("offset")
    );
}

#[test]
fn test_rust_default_feature_conditions_preserve_exact_call_source_and_target() {
    let source = "#[cfg(feature=\"std\")] fn leaf() {} #[cfg(feature=\"off\")] fn inactive() { leaf(); } fn root() { leaf(); } #[cfg(unknown)] fn mystery() {} fn uncertain() { mystery(); }";
    let manifest =
        "[package]\nname='fixture'\nversion='0.1.0'\n[features]\ndefault=['std']\nstd=[]\noff=[]\n";
    let result = resolution(
        "rust",
        &[("src/lib.rs", source)],
        &[("Cargo.toml", manifest)],
        WORK_MAX,
    );
    let found = calls(&result, "src/lib.rs").collect::<Vec<_>>();
    assert_eq!(found.len(), 1);
    assert_eq!(source_of(found[0], source), "leaf()");
    assert_eq!(target(found[0]), "rift://symbol/local/~/rust/fixture#leaf");
    assert_eq!(
        found[0].binding.range().start(),
        u64::try_from(source.rfind("leaf()").expect("active call")).expect("offset")
    );
}

#[test]
fn test_rust_pattern_field_attributes_control_just_the_field_binding() {
    let manifest = [("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")];
    for (condition, calls_leaf) in [("all()", false), ("any()", true)] {
        let source = format!(
            "pub fn cfg() {{}} pub fn leaf() {{}} pub struct Held {{ leaf: fn() }} pub fn run(held: Held) {{ let Held {{ #[cfg({condition})] leaf, .. }} = held; cfg(); leaf(); }}"
        );
        let result = resolution("rust", &[("src/lib.rs", &source)], &manifest, WORK_MAX);
        assert!(!result.exhausted, "{source}");
        let found = calls(&result, "src/lib.rs").map(target).collect::<Vec<_>>();
        assert_eq!(found.len(), 1 + usize::from(calls_leaf), "{source}");
        assert!(
            found.iter().any(|target| target.ends_with("/fixture#cfg")),
            "{source}"
        );
        assert_eq!(
            found.iter().any(|target| target.ends_with("/fixture#leaf")),
            calls_leaf,
            "{source}"
        );
    }
}

#[test]
fn test_rust_near_value_declarations_hide_outer_functions() {
    for (body, expected) in [
        ("pub fn run() { static leaf: fn() = other; leaf(); }", None),
        ("pub fn run() { const leaf: fn() = other; leaf(); }", None),
        (
            "pub fn run() { struct leaf(u8); leaf(1); }",
            Some("#run/leaf"),
        ),
        (
            "pub fn run() { unsafe extern \"C\" { fn leaf(); } unsafe { leaf() }; }",
            Some("#run/leaf"),
        ),
        (
            "pub enum E { leaf(u8) } pub fn run() { use E::*; leaf(1); }",
            Some("#E/leaf"),
        ),
        (
            "pub mod m { use super::*; pub static leaf: fn(u8) = |_| (); pub fn run() { leaf(1); } }",
            None,
        ),
        (
            "pub mod m { use super::*; pub struct leaf(pub u8); pub fn run() { leaf(1); } }",
            Some("/m#leaf"),
        ),
        (
            "pub mod m { use super::*; unsafe extern \"C\" { pub fn leaf(); } pub fn run() { unsafe { leaf() }; } }",
            Some("/m#leaf"),
        ),
        ("pub fn run() { fn leaf() {} leaf(); }", Some("#run/leaf")),
        (
            "pub fn run() { const leaf: fn() = other; crate::leaf(); }",
            Some("#leaf"),
        ),
        (
            "pub mod m { use super::*; pub fn run() { leaf(); } }",
            Some("#leaf"),
        ),
        (
            "pub fn run() { struct leaf { field: u8 } leaf(); }",
            Some("#leaf"),
        ),
        (
            "pub struct Item; impl Item { const leaf: fn() = other; pub fn run() { leaf(); } }",
            Some("#leaf"),
        ),
        (
            "pub enum E { leaf(u8) } use E::*; pub fn run() { leaf(); }",
            Some("#leaf"),
        ),
    ] {
        let source = format!("pub fn leaf() {{}}\npub fn other() {{}}\n{body}");
        let manifest = [("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")];
        let result = resolution("rust", &[("src/lib.rs", &source)], &manifest, WORK_MAX);
        assert!(!result.exhausted, "{body}");
        let expected = expected.map(|path| format!("rift://symbol/local/~/rust/fixture{path}"));
        let found = calls(&result, "src/lib.rs").map(target).collect::<Vec<_>>();
        assert_eq!(
            found,
            expected.as_deref().into_iter().collect::<Vec<_>>(),
            "{body}"
        );
    }
}

#[test]
fn test_rust_declarative_macro_bindings_have_statement_scope() {
    const BIND: &str = "macro_rules! bind { ($name:ident) => { let $name = other; }; }";
    const INSPECT: &str = "macro_rules! bind { ($name:ident) => { let local = $name; }; }";
    const CALL: &str = "/* call */ ";
    for body in [
        format!("{BIND} bind!(leaf); leaf();"),
        format!("{CALL}leaf(); {BIND} bind!(leaf); leaf();"),
        format!("{BIND} {{ bind!(leaf); leaf(); }} {CALL}leaf();"),
        format!("{BIND} bind!(leaf); {CALL}crate::leaf();"),
        format!("{BIND} bind!(other); {CALL}leaf();"),
        format!("{INSPECT} bind!(leaf); {CALL}leaf();"),
        format!("{BIND} {INSPECT} bind!(leaf); {CALL}leaf();"),
        format!("{INSPECT} #[cfg(any())] {BIND} bind!(leaf); {CALL}leaf();"),
    ] {
        let source = format!("pub fn leaf() {{}}\npub fn other() {{}}\npub fn run() {{ {body} }}");
        let manifest = [("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")];
        let result = resolution("rust", &[("src/lib.rs", &source)], &manifest, WORK_MAX);
        assert!(!result.exhausted, "{body}");
        let expected = source
            .find(CALL)
            .map(|marker| u64::try_from(marker + CALL.len()).expect("offset"));
        let found = calls(&result, "src/lib.rs").collect::<Vec<_>>();
        assert_eq!(found.len(), 1 + usize::from(expected.is_some()), "{body}");
        let ordinary = found
            .iter()
            .filter(|edge| target(edge).ends_with("/fixture#leaf"))
            .map(|edge| edge.callee_range.start)
            .collect::<Vec<_>>();
        assert_eq!(ordinary, expected.into_iter().collect::<Vec<_>>(), "{body}");

        let binding = found
            .into_iter()
            .find(|edge| target_path_ends_with(edge, &["fixture", "run", "bind"]))
            .expect("authored macro call");
        let invocation = if body.contains("bind!(other)") {
            "bind!(other)"
        } else {
            "bind!(leaf)"
        };
        let invocation_start = source.find(invocation).expect("macro invocation");
        assert_eq!(source_of(binding, &source), invocation, "{body}");
        assert_eq!(
            binding.binding.range().start(),
            u64::try_from(invocation_start).expect("invocation offset"),
            "{body}",
        );
        let definition_start = source
            .find(INSPECT)
            .or_else(|| source.find(BIND))
            .expect("active macro definition");
        assert_eq!(
            binding
                .target_binding
                .as_ref()
                .expect("macro target")
                .range()
                .start(),
            u64::try_from(definition_start).expect("definition offset"),
            "{body}",
        );
    }
}

#[test]
fn test_rust_unknown_import_does_not_establish_a_receiver_type() {
    let source =
        "mod known; #[cfg(unknown)] use crate::known::Item; fn root(item: &Item) { item.read(); }";
    let result = resolution(
        "rust",
        &[
            ("src/lib.rs", source),
            (
                "src/known.rs",
                "pub struct Item; impl Item { pub fn read(&self) {} }",
            ),
        ],
        &[("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")],
        WORK_MAX,
    );
    assert_eq!(calls(&result, "src/lib.rs").count(), 0);
}

#[test]
fn test_rust_reexport_chain_calls_keep_authored_trait_identity() {
    let source = "pub mod inner; pub use crate::inner::Count; pub fn root<T: Count>(item: &T) { item.read(); }";
    let result = resolution(
        "rust",
        &[
            ("src/lib.rs", source),
            (
                "src/inner/mod.rs",
                "mod traits; pub use self::traits::Count;",
            ),
            ("src/inner/traits.rs", "pub trait Count { fn read(&self); }"),
        ],
        &[("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")],
        WORK_MAX,
    );
    let found = calls(&result, "src/lib.rs").collect::<Vec<_>>();
    assert_eq!(found.len(), 1);
    assert_eq!(source_of(found[0], source), "item.read()");
    assert_eq!(
        target(found[0]),
        "rift://symbol/local/~/rust/fixture/inner/traits#Count/read"
    );
}

#[test]
fn test_rust_public_type_reexport_keeps_public_method_access() {
    let source = "pub mod inner; pub use crate::inner::Item; pub fn root() { Item::new(); }";
    let result = resolution(
        "rust",
        &[
            ("src/lib.rs", source),
            ("src/inner/mod.rs", "mod types; pub use self::types::Item;"),
            (
                "src/inner/types.rs",
                "pub struct Item; impl Item { pub fn new() -> Self { Self } }",
            ),
        ],
        &[("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")],
        WORK_MAX,
    );
    let found = calls(&result, "src/lib.rs").collect::<Vec<_>>();
    assert_eq!(found.len(), 1);
    assert_eq!(source_of(found[0], source), "Item::new()");
    assert_eq!(
        target(found[0]),
        "rift://symbol/local/~/rust/fixture/inner/types#Item/new"
    );
}

#[test]
fn test_rust_inactive_generic_bounds_do_not_change_outer_receivers() {
    let source = "trait Count { fn read(&self); } trait Other { fn read(&self); } fn root<T: Count>(item: &T) { #[cfg(any())] fn inactive<T: Other>(item: &T) {} fn T() -> OtherItem { loop {} } item.read(); } struct OtherItem; impl OtherItem { fn read(&self) {} }";
    let result = resolution(
        "rust",
        &[("src/lib.rs", source)],
        &[("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")],
        WORK_MAX,
    );
    assert_eq!(
        calls(&result, "src/lib.rs").map(target).collect::<Vec<_>>(),
        ["rift://symbol/local/~/rust/fixture#Count/read"]
    );
}

#[test]
fn test_rust_local_return_receiver_uses_the_factory_declaration_scope() {
    let source = "mod items; use crate::items::make; fn root() { let item = make(); item.read(); }";
    let result = resolution(
        "rust",
        &[
            ("src/lib.rs", source),
            (
                "src/items.rs",
                "pub struct Item; impl Item { pub fn read(&self) {} } pub fn make() -> Item { Item }",
            ),
        ],
        &[("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")],
        WORK_MAX,
    );
    let found = calls(&result, "src/lib.rs")
        .map(|edge| (source_of(edge, source), target(edge)))
        .collect::<Vec<_>>();
    assert_eq!(
        found,
        [
            ("make()", "rift://symbol/local/~/rust/fixture/items#make"),
            (
                "item.read()",
                "rift://symbol/local/~/rust/fixture/items#Item/read"
            )
        ]
    );
}

#[test]
fn test_rust_local_receiver_depth_refuses_without_exhausting_the_pass() {
    use std::fmt::Write as _;
    let mut source =
        "struct Item; impl Item { fn read(&self) {} } fn root(item: &Item) {".to_owned();
    for index in 0..80 {
        let previous = if index == 0 {
            "item".to_owned()
        } else {
            format!("value{}", index - 1)
        };
        write!(source, "let value{index} = {previous};").expect("fixture source");
    }
    source.push_str("value79.read(); }");
    let result = resolution(
        "rust",
        &[("src/lib.rs", &source)],
        &[("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")],
        WORK_MAX,
    );
    assert_eq!(calls(&result, "src/lib.rs").count(), 0);
    assert!(result.unresolved_sites > 0);
    assert!(!result.exhausted);
}

#[test]
fn test_rust_alias_of_a_bounded_receiver_keeps_its_type_parameter_scope() {
    let source = "trait Count { fn read(&self); } fn root<T: Count>(item: &T) { let alias = item; alias.read(); }";
    let result = resolution(
        "rust",
        &[("src/lib.rs", source)],
        &[("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")],
        WORK_MAX,
    );
    let found = calls(&result, "src/lib.rs").collect::<Vec<_>>();
    assert_eq!(found.len(), 1);
    assert_eq!(source_of(found[0], source), "alias.read()");
    assert_eq!(
        target(found[0]),
        "rift://symbol/local/~/rust/fixture#Count/read"
    );
}

#[test]
fn test_rust_unit_self_constructor_keeps_its_authored_owner() {
    let source =
        "struct Item; impl Item { fn read(&self) {} fn root() { let item = Self; item.read(); } }";
    let result = resolution(
        "rust",
        &[("src/lib.rs", source)],
        &[("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")],
        WORK_MAX,
    );
    let found = calls(&result, "src/lib.rs").collect::<Vec<_>>();
    assert_eq!(found.len(), 1);
    assert_eq!(source_of(found[0], source), "item.read()");
    assert_eq!(
        target(found[0]),
        "rift://symbol/local/~/rust/fixture#Item/read"
    );
}

#[test]
fn test_rust_non_trait_bound_does_not_supply_a_same_named_method() {
    let source =
        "struct Item; impl Item { fn read(&self) {} } fn root<T: Item>(item: &T) { item.read(); }";
    let result = resolution(
        "rust",
        &[("src/lib.rs", source)],
        &[("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")],
        WORK_MAX,
    );
    assert_eq!(calls(&result, "src/lib.rs").count(), 0);
}

#[test]
fn test_rust_crate_visible_nested_modules_keep_import_targets() {
    let source = "mod provider; mod consumer;";
    let consumer =
        "use crate::provider::nested::Count; fn root<T: Count>(item: &T) { item.read(); }";
    let result = resolution(
        "rust",
        &[
            ("src/lib.rs", source),
            (
                "src/provider.rs",
                "pub(crate) mod nested { pub(crate) trait Count { fn read(&self); } }",
            ),
            ("src/consumer.rs", consumer),
        ],
        &[("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")],
        WORK_MAX,
    );
    let found = calls(&result, "src/consumer.rs").collect::<Vec<_>>();
    assert_eq!(found.len(), 1);
    assert_eq!(source_of(found[0], consumer), "item.read()");
    assert_eq!(
        target(found[0]),
        "rift://symbol/local/~/rust/fixture/provider/nested#Count/read"
    );
}

#[test]
fn test_rust_field_and_method_names_keep_exact_access_targets() {
    let source = "struct Item { value: usize } impl Item { fn value(&self) -> usize { self.value } fn call(&self) { self.value(); } fn invalid(&self) { self.missing; } fn missing(&self) {} }";
    let result = resolution(
        "rust",
        &[("src/lib.rs", source)],
        &[("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")],
        WORK_MAX,
    );
    let reads = result
        .occurrences
        .iter()
        .filter(|edge| edge.role == ReferenceRole::Read && edge.edge_kind.is_none())
        .collect::<Vec<_>>();
    assert_eq!(reads.len(), 2);
    let field = reads
        .iter()
        .find(|edge| {
            source_of(edge, source) == "self.value"
                && edge.binding.range().start()
                    == u64::try_from(source.find("self.value }").expect("field access"))
                        .expect("offset")
        })
        .expect("field read");
    let target = field
        .target_binding
        .as_ref()
        .expect("target binding")
        .range();
    assert!(
        target.start()
            < u64::try_from(source.find("impl Item").expect("implementation")).expect("offset"),
        "field access must target the field declaration: {target:?}"
    );
    assert!(
        reads
            .iter()
            .any(|edge| source_of(edge, source) == "self.value"
                && edge.binding.range().start()
                    == u64::try_from(source.find("self.value();").expect("method call"))
                        .expect("offset"))
    );
}

mod external;

/// Reading the writes of one file's exported members costs in proportion to the file, and a
/// generated file leaves the budget of the others.
#[test]
fn export_member_writes_charge_the_budget_in_proportion_to_their_file() {
    use std::fmt::Write as _;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let generated = |exports: usize| {
        let mut source = String::new();
        for index in 0..exports {
            write!(
                source,
                "exports.n{index} = {{ a: 1 }};\nexports.n{index}.a = 2;\n"
            )
            .expect("generated source");
        }
        source
    };
    let main = "function leaf() {} function root() { leaf(); } module.exports = root;";
    let pass = |exports: usize, work_max: usize| {
        let generated = generated(exports);
        let used = AtomicUsize::new(0);
        let result = resolution_by(
            "javascript",
            &[("generated.cjs", generated.as_str()), ("main.cjs", main)],
            &[],
            work_max,
            &|graph, documents, input, work_max| {
                super::resolve_by(
                    graph,
                    (documents, &[]),
                    input,
                    work_max,
                    |index, work, resolution| {
                        used.store(work_max - work.budget.remaining(), Ordering::Relaxed);
                        index.resolve_files(super::FileWork::CAPTURED, work, resolution);
                    },
                )
            },
        );
        (used.load(Ordering::Relaxed), result)
    };
    let (small, _) = pass(100, 10_000_000);
    let (large, result) = pass(400, 10_000_000);
    assert!(small > 400, "each member and binding is charged: {small}");
    assert!(large < small * 6, "{large} is not in proportion to {small}");
    assert_eq!(calls(&result, "main.cjs").count(), 1);
    let (_, tight) = pass(400, large * 8);
    assert_eq!(calls(&tight, "main.cjs").count(), 1);
    assert!(!tight.edge_calls.is_empty());
}

#[test]
fn captured_ordinals_preserve_overloads_appended_aliases_and_negative_probes() {
    use super::{CapturedRows, ProjectSymbolOrdinals};
    use rift_protocol::identity::SymbolFqdn;
    use std::collections::BTreeMap;
    let mut text = concat!(
        "export declare function run(arg: string): string;\n",
        "export declare function run(arg: number): number;\n",
        "export declare function next(): void;\n"
    )
    .to_owned();
    for ordinal in 0..72 {
        writeln!(
            text,
            "export declare function typed{ordinal}(arg: string): void;"
        )
        .expect("source");
    }
    let path = ProjectPath::new("main.d.ts").expect("test path");
    let facts = syntax(path.as_str(), &text).into_facts();
    let first = facts
        .symbols()
        .iter()
        .find(|row| row.name == "run")
        .expect("first overload");
    let run = SymbolFqdn::parse("rift://symbol/local/~/typescript/@file/main.d.ts#run")
        .expect("run identity");
    let forward = SymbolFqdn::parse("rift://symbol/local/~/typescript/@file/main.d.ts#forward")
        .expect("alias identity");
    let base = DocumentPlacement::project_path(&path).expect("test placement");
    let target_identity =
        first.provider_address(&facts.language().identity_segment(), base.identity_path());
    let placement = base
        .with_identity_anchors(BTreeMap::from([("run".to_owned(), run)]))
        .with_aliases(vec![rift_syntax::PlacedAlias {
            name: "run".to_owned(),
            qualified_name: "run".to_owned(),
            identity: forward,
            target_identity,
            target_source: None,
            module_target: None,
            range: first.item_range,
            visibility: None,
        }]);
    let graph = || {
        WorkspaceSemantics::build_facts_placed(
            &[PlacedFacts {
                path: &path,
                facts: &facts,
                placement: placement.clone(),
            }],
            7,
            None,
        )
        .expect("test graph")
        .semantics
    };
    let accepted = graph();
    let fork = graph();
    let count = facts.primary_symbols_len();
    assert!(
        count < facts.symbols().len(),
        "overload parameter slots remain omitted"
    );
    let primary = ProjectSymbolOrdinals::project(&facts, count).expect("project symbols");
    assert!(facts.symbols().len() > 64);
    let rows = 0..count + 1;
    let exact = CapturedRows::bind(
        accepted.graph().publications(),
        &facts,
        &placement,
        &primary,
        rows.clone(),
    )
    .expect("whole block");
    assert!(
        CapturedRows::bind(
            accepted.graph().publications(),
            &facts,
            &placement,
            &primary,
            0..count
        )
        .is_none()
    );
    let source = StaticSource {
        path: &path,
        source: &text,
        facts: &facts,
        captured: Some(exact),
        placement: &placement,
        replay_facts: Some(&facts),
        replay_content: None,
        replay_placement: None,
        identity: facts.source_identity().expect("captured file").clone(),
    };
    assert_captured_ordinals(&source, &accepted, &fork, count);
    assert_captured_probes(&source, &accepted, &fork);
}

fn assert_captured_ordinals(
    source: &StaticSource<'_>,
    accepted: &WorkspaceSemantics,
    fork: &WorkspaceSemantics,
    count: usize,
) {
    let syntax = accepted
        .graph()
        .publications()
        .publications()
        .next()
        .expect("provider");
    let bindings = syntax
        .source_bindings(0..count + 1, source.placement.unit())
        .expect("bindings");
    let (_, alias, _) = bindings.at(count).expect("appended alias");
    let mut overloads = Vec::new();
    let mut saw_negative = false;
    for symbol in source.facts.symbols() {
        let target = super::Target {
            file: source,
            symbol,
        };
        let (key, bound) = super::syntax_lookup(
            accepted.graph(),
            syntax.provider(),
            syntax.revision(),
            target,
        )
        .expect("lookup");
        assert_eq!(
            bound,
            accepted
                .graph()
                .bound_record_position(&key, syntax.revision())
        );
        let (other, found) =
            super::syntax_lookup(fork.graph(), syntax.provider(), syntax.revision(), target)
                .expect("fork lookup");
        assert!(matches!(other, std::borrow::Cow::Owned(_)));
        assert_eq!(found, bound);
        assert_eq!(key, other);
        assert_ne!(&*key, alias);
        if symbol.is_package_binding() {
            assert!(bound.is_none());
            saw_negative = true;
        } else {
            assert!(matches!(key, std::borrow::Cow::Borrowed(_)));
            assert!(bound.is_some());
            if symbol.name == "run" {
                overloads.push(key.into_owned());
            }
        }
    }
    assert!(saw_negative);
    assert_eq!(overloads.len(), 2);
    assert_ne!(overloads[0], overloads[1]);
    let foreign = source.facts.symbols()[0].clone();
    let target = super::Target {
        file: source,
        symbol: &foreign,
    };
    assert!(
        source
            .captured
            .expect("captured block")
            .lookup(
                accepted.graph(),
                syntax.provider(),
                syntax.revision(),
                target
            )
            .is_none()
    );
    let other_revision = rift_core::ProviderRevision::new(19).expect("different revision");
    let wrong = super::syntax_lookup(
        accepted.graph(),
        syntax.provider(),
        other_revision,
        super::Target {
            file: source,
            symbol: &source.facts.symbols()[0],
        },
    )
    .expect("key fallback");
    assert!(matches!(wrong.0, std::borrow::Cow::Owned(_)) && wrong.1.is_none());
}

fn assert_captured_probes(
    source: &StaticSource<'_>,
    accepted: &WorkspaceSemantics,
    fork: &WorkspaceSemantics,
) {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(module_path!(), "::assert_captured_probes").to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let files = [PackageSource::new(source.path, source.source).with_identity(&fixture_file_key_1)];
    let language = source.facts.language().clone();
    let namespace = ModulePlacementInput::project(
        &SymbolNamespace::Local,
        &language,
        &files,
        &[],
        &[],
        ExactPackageLimits::new(16, 32_768),
    )
    .expect("fixture namespace");
    let read = |graph: &rift_provider::NormalizedGraph| {
        let sources = std::slice::from_ref(source);
        let index = super::Index::new(
            graph,
            (sources, &[]),
            &namespace,
            &mut super::Work::new(WORK_MAX),
        )
        .expect("static index");
        super::replay::recorded_source_targets(&index, source)
    };
    let direct = read(accepted.graph());
    assert!(direct.values().any(Option::is_some));
    assert!(direct.values().any(Option::is_none));
    assert_eq!(direct, read(fork.graph()));
}
