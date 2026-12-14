//! JavaScript and TypeScript values static resolution proves through modules, receivers,
//! returned calls and written types, and the sites it refuses to resolve.

use super::{WORK_MAX, resolution, source_of, target};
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
fn javascript_imports_follow_the_extension_mode_of_their_file() {
    let source = "import { run } from './tasks.mjs';\nfunction go() { run(); }\n";
    let tasks = "export function run() {}\n";
    let result = resolution(
        "javascript",
        &[
            ("view.jsx", source),
            ("legacy.cjs", source),
            ("tasks.mjs", tasks),
        ],
        &[],
        WORK_MAX,
    );
    let run = "rift://symbol/local/~/javascript/@file/tasks.mjs#run";
    let view = written(&result, "view.jsx", source);
    assert_eq!(
        call_target(&view, "run()").as_deref(),
        Some(run),
        "{view:?}"
    );
    // A `.cjs` file runs as CommonJS, where an `import` declaration binds nothing.
    let legacy = written(&result, "legacy.cjs", source);
    assert_eq!(call_target(&legacy, "run()"), None, "{legacy:?}");
}

#[test]
fn javascript_documented_type_imports_name_types_and_never_values() {
    let source = "/** @typedef {import('./task.mjs').Task} Task */\n\
                  /** @param {Task} task */\n\
                  export function go(task) { task.run(); }\n\
                  export function make() { return Task(); }\n";
    let task = "export class Task { run() {} }\n";
    let result = resolution(
        "javascript",
        &[("main.mjs", source), ("task.mjs", task)],
        &[],
        WORK_MAX,
    );
    let found = written(&result, "main.mjs", source);
    assert_eq!(
        call_target(&found, "task.run()").as_deref(),
        Some("rift://symbol/local/~/javascript/@file/task.mjs#Task/run"),
        "{found:?}"
    );
    assert_eq!(call_target(&found, "Task()"), None, "{found:?}");
}

#[test]
fn javascript_jsdoc_import_types_resolve_to_the_exported_type() {
    let source = "/** @type {import('./types.mjs').Thing} */\nexport let value;\n";
    let result = resolution(
        "javascript",
        &[
            ("main.mjs", source),
            ("types.mjs", "export class Thing {}\n"),
        ],
        &[],
        WORK_MAX,
    );
    let found = written(&result, "main.mjs", source);
    assert!(
        found.iter().any(|(text, role, target)| {
            *text == "Thing"
                && *role == ReferenceRole::Type
                && target == "rift://symbol/local/~/javascript/@file/types.mjs#Thing"
        }),
        "{found:?}"
    );
}

#[test]
fn javascript_jsdoc_types_resolve_through_destructured_require_bindings() {
    let source = "const { Thing } = require('./types.cjs');\n/** @param {Thing} value */\nexports.use = function(value) {};\n";
    let result = resolution(
        "javascript",
        &[
            ("main.cjs", source),
            ("types.cjs", "exports.Thing = class Thing {};\n"),
        ],
        &[],
        WORK_MAX,
    );
    let found = written(&result, "main.cjs", source);
    assert!(
        found.iter().any(|(text, role, target)| {
            *text == "Thing"
                && *role == ReferenceRole::Type
                && target == "rift://symbol/local/~/javascript/@file/types.cjs#Thing"
        }),
        "{found:?}"
    );
}

#[test]
fn javascript_unbound_jsdoc_names_are_unresolved_type_sites() {
    let result = resolution(
        "javascript",
        &[(
            "main.js",
            "/** @param {Missing} value */\nfunction use(value) {}\n",
        )],
        &[],
        WORK_MAX,
    );
    assert_eq!(
        result.omitted.get(&rift_protocol::read::EdgeKind::HasType),
        Some(&1)
    );
    assert_eq!(result.unresolved_sites, 1);
}

#[test]
fn javascript_instances_of_unknown_classes_and_missing_members_stay_unresolved() {
    let source = "class Task { run() {} }\n\
                  function go() {\n\
                    new Task().run();\n\
                    new Task().absent();\n\
                    const lost = new Missing();\n\
                    lost.run();\n\
                  }\n";
    let result = resolution("javascript", &[("main.mjs", source)], &[], WORK_MAX);
    let found = written(&result, "main.mjs", source);
    assert_eq!(
        call_target(&found, "new Task().run()").as_deref(),
        Some("rift://symbol/local/~/javascript/@file/main.mjs#Task/run"),
        "{found:?}"
    );
    assert_eq!(
        call_target(&found, "new Task().absent()"),
        None,
        "{found:?}"
    );
    assert_eq!(call_target(&found, "lost.run()"), None, "{found:?}");
}

#[test]
fn javascript_members_of_assigned_call_results_need_one_settled_local() {
    let source = "function make() { return { run() {} }; }\n\
                  function settled() { let value; value = make(); value.run(); }\n\
                  function global() { stray = make(); stray.run(); }\n\
                  function shaped() { let held = () => 0; held = make(); held.run(); }\n";
    let result = resolution("javascript", &[("main.mjs", source)], &[], WORK_MAX);
    let found = written(&result, "main.mjs", source);
    assert!(
        call_target(&found, "value.run()").is_some_and(|target| target.contains("#make")),
        "{found:?}"
    );
    assert_eq!(call_target(&found, "stray.run()"), None, "{found:?}");
    assert_eq!(call_target(&found, "held.run()"), None, "{found:?}");
}

#[test]
fn javascript_shorthand_members_call_only_names_bound_to_functions() {
    let source = "function run() {}\n\
                  function bound() { const api = { run }; api.run(); }\n\
                  function unbound() { const api = { missing }; api.missing(); }\n\
                  function parameter(given) { const api = { given }; api.given(); }\n";
    let result = resolution("javascript", &[("main.mjs", source)], &[], WORK_MAX);
    let found = written(&result, "main.mjs", source);
    assert!(call_target(&found, "api.run()").is_some(), "{found:?}");
    assert_eq!(call_target(&found, "api.missing()"), None, "{found:?}");
    assert_eq!(call_target(&found, "api.given()"), None, "{found:?}");
}

#[test]
fn commonjs_literal_members_need_a_pair_and_closed_require_uses() {
    let library = "module.exports = { run: function () {}, go() {} };\n";
    let closed = "const lib = require('./lib.cjs');\nfunction use() { lib.run(); }\n";
    let method = "const lib = require('./lib.cjs');\nfunction use() { lib.go(); }\n";
    let open =
        "const lib = require('./lib.cjs');\nfunction use() { lib.run(); }\nconst load = require;\n";
    let result = resolution(
        "javascript",
        &[
            ("closed.cjs", closed),
            ("method.cjs", method),
            ("open.cjs", open),
            ("lib.cjs", library),
        ],
        &[],
        WORK_MAX,
    );
    let reads = |path: &str, source: &str, text: &str| {
        written(&result, path, source)
            .into_iter()
            .filter(|(written, role, _)| *written == text && *role == ReferenceRole::Read)
            .map(|(_, _, target)| target)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        reads("closed.cjs", closed, "lib.run"),
        ["rift://symbol/local/~/javascript/@file/lib.cjs#default/run"]
    );
    // A method definition is not a settled pair a new literal member can name.
    assert_eq!(reads("method.cjs", method, "lib.go"), Vec::<String>::new());
    // Another use of `require` can acquire and change the same module value.
    assert_eq!(reads("open.cjs", open, "lib.run"), Vec::<String>::new());
}

#[test]
fn typescript_destructured_and_returned_values_take_only_declared_types() {
    let source = "class Task { run() {} }\n\
                  class Box { item: Task = new Task(); }\n\
                  class Holder { items: Task[] = []; }\n\
                  type Handler = () => void;\n\
                  function make(): Box { return new Box(); }\n\
                  function handler(): Handler { return () => {}; }\n\
                  function other(): Handler { return () => {}; }\n\
                  function pair(): { item: Task } { return { item: new Task() }; }\n\
                  const kept = handler();\n\
                  kept();\n\
                  const shared = handler();\n\
                  function elsewhere() { let shared = 0; shared = 1; return shared; }\n\
                  shared();\n\
                  export function go(holder: Holder) {\n\
                    const { item } = make();\n\
                    item.run();\n\
                    const { missing } = make();\n\
                    missing.run();\n\
                    let changed = handler();\n\
                    changed = other();\n\
                    changed();\n\
                    holder.items.forEach((entry) => entry.run());\n\
                    unknown.forEach((entry) => entry.run());\n\
                    stray.items.forEach((entry) => entry.run());\n\
                    pair().run();\n\
                  }\n";
    let result = resolution("typescript", &[("main.ts", source)], &[], WORK_MAX);
    let found = written(&result, "main.ts", source);
    let run = "rift://symbol/local/~/typescript/@file/main.ts#Task/run";
    assert_eq!(
        call_target(&found, "item.run()").as_deref(),
        Some(run),
        "{found:?}"
    );
    assert_eq!(call_target(&found, "missing.run()"), None, "{found:?}");
    assert_eq!(call_target(&found, "changed()"), None, "{found:?}");
    assert_eq!(
        call_target(&found, "kept()").as_deref(),
        Some("rift://symbol/local/~/typescript/@file/main.ts#kept"),
        "{found:?}"
    );
    // A write of the same name anywhere in the file leaves the call result unknown.
    assert_eq!(call_target(&found, "shared()"), None, "{found:?}");
    assert_eq!(call_target(&found, "pair().run()"), None, "{found:?}");
    let entries = found
        .iter()
        .filter(|(text, role, _)| *text == "entry.run()" && *role == ReferenceRole::Call)
        .map(|(_, _, target)| target.as_str())
        .collect::<Vec<_>>();
    assert_eq!(entries, [run], "{found:?}");
}

#[test]
fn javascript_destructured_call_keys_read_only_undocumented_returned_literals() {
    let source = "function plain() { return { first: 1 }; }\n\
                  /** @returns {object} */\n\
                  function documented() { return { second: 2 }; }\n\
                  export function go() {\n\
                    const { first } = plain();\n\
                    const { second } = documented();\n\
                    return first + second;\n\
                  }\n";
    let result = resolution("javascript", &[("main.mjs", source)], &[], WORK_MAX);
    let found = written(&result, "main.mjs", source);
    let reads = |name: &str| {
        found
            .iter()
            .filter(|(text, role, _)| *text == name && *role == ReferenceRole::Read)
            .map(|(_, _, target)| target.clone())
            .collect::<Vec<_>>()
    };
    assert!(
        reads("first")
            .iter()
            .any(|target| target.ends_with("#plain/first")),
        "{found:?}"
    );
    assert!(
        !reads("second")
            .iter()
            .any(|target| target.ends_with("#documented/second")),
        "{found:?}"
    );
}

#[test]
fn typescript_class_members_refuse_mixed_kinds_and_keep_base_members() {
    let source = "class Base { run() {} }\n\
                  class Mixed { run() {} run = 1; }\n\
                  class Child extends Base { go() { super.run(); } }\n\
                  export function go() { new Mixed().run(); }\n";
    let result = resolution("typescript", &[("main.ts", source)], &[], WORK_MAX);
    let found = written(&result, "main.ts", source);
    assert_eq!(call_target(&found, "new Mixed().run()"), None, "{found:?}");
    assert_eq!(
        call_target(&found, "super.run()").as_deref(),
        Some("rift://symbol/local/~/typescript/@file/main.ts#Base/run"),
        "{found:?}"
    );
}

#[test]
fn typescript_type_parameter_constraints_resolve_through_every_level() {
    let deep = (0..40)
        .map(|index| format!("T{index} extends T{}", index + 1))
        .collect::<Vec<_>>()
        .join(", ");
    let source = format!(
        "class Task {{ run() {{}} }}\n\
         export function near<T extends Task>(value: T) {{ value.run(); }}\n\
         export function far<{deep}, T40 extends Task>(value: T0) {{ value.run(); }}\n"
    );
    let result = resolution("typescript", &[("main.ts", &source)], &[], WORK_MAX);
    let found = written(&result, "main.ts", &source);
    let targets = found
        .iter()
        .filter(|(text, role, _)| *text == "value.run()" && *role == ReferenceRole::Call)
        .count();
    assert_eq!(targets, 2, "{found:?}");
}

#[test]
fn javascript_namespace_member_reads_name_a_module_only_for_a_module_export() {
    let source =
        "import * as ns from './lib.mjs';\nexport function go() { return [ns.sub, ns.run]; }\n";
    let result = resolution(
        "javascript",
        &[
            ("main.mjs", source),
            (
                "lib.mjs",
                "export * as sub from './sub.mjs';\nexport function run() {}\n",
            ),
            ("sub.mjs", "export function inner() {}\n"),
        ],
        &[],
        WORK_MAX,
    );
    let found = written(&result, "main.mjs", source);
    let reads = |text: &str| {
        found
            .iter()
            .filter(|(written, role, _)| *written == text && *role == ReferenceRole::Read)
            .map(|(_, _, target)| target.as_str())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        reads("ns.sub"),
        ["rift://symbol/local/~/javascript/@file/sub.mjs"],
        "{found:?}"
    );
    assert!(
        !reads("ns.run").contains(&"rift://symbol/local/~/javascript/@file/lib.mjs"),
        "{found:?}"
    );
}

#[test]
fn javascript_exports_follow_only_values_their_module_can_bind() {
    let bridge = "const lib = require('./lib.cjs');\nexport { lib };\n";
    let getter = "const inner = require('./inner.cjs');\n\
                  const local = { name() {} };\n\
                  Object.defineProperty(exports, 'name', { get: function () { return inner.name; } });\n\
                  Object.defineProperty(exports, 'other', { get: function () { return local.name; } });\n";
    let main = "import { lib } from './bridge.mjs';\nexport function go() { lib.run(); }\n";
    let consumer = "const forwarded = require('./getter.cjs');\nfunction use() { forwarded.name(); forwarded.other(); }\n";
    let result = resolution(
        "javascript",
        &[
            ("main.mjs", main),
            ("bridge.mjs", bridge),
            ("consumer.cjs", consumer),
            ("getter.cjs", getter),
            ("inner.cjs", "exports.name = function name() {};\n"),
            ("lib.cjs", "exports.run = function run() {};\n"),
        ],
        &[],
        WORK_MAX,
    );
    // An ES module binds no `require`, so it exports no required value again.
    let found = written(&result, "main.mjs", main);
    assert_eq!(call_target(&found, "lib.run()"), None, "{found:?}");
    let found = written(&result, "consumer.cjs", consumer);
    assert!(
        call_target(&found, "forwarded.name()").is_some_and(|target| target.contains("inner.cjs")),
        "{found:?}"
    );
    assert_eq!(call_target(&found, "forwarded.other()"), None, "{found:?}");
}

#[test]
fn commonjs_writes_through_undeclared_exports_keep_declared_members() {
    let library = "const helpers = { add() {} };\n\
                   module.exports = { helpers };\n\
                   module.exports.other.add = function () {};\n\
                   module.loaded.flag = true;\n";
    let consumer = "const lib = require('./lib.cjs');\nfunction use() { lib.helpers.add(); }\n";
    let result = resolution(
        "javascript",
        &[("consumer.cjs", consumer), ("lib.cjs", library)],
        &[],
        WORK_MAX,
    );
    let found = written(&result, "consumer.cjs", consumer);
    assert!(
        call_target(&found, "lib.helpers.add()")
            .is_some_and(|target| target.ends_with("helpers/add")),
        "{found:?}"
    );
}

#[test]
fn javascript_member_writes_change_a_class_only_through_a_receiver_that_denotes_it() {
    let source = "class Task { run() {} }\n\
                  stray.run = null;\n\
                  function go() { new Task().run(); }\n";
    let result = resolution("javascript", &[("main.js", source)], &[], WORK_MAX);
    let found = written(&result, "main.js", source);
    assert_eq!(
        call_target(&found, "new Task().run()").as_deref(),
        Some("rift://symbol/local/~/javascript/@file/main.js#Task/run"),
        "{found:?}"
    );
}

#[test]
fn javascript_a_member_write_written_before_its_object_leaves_the_object_unknown() {
    let object = "const target = { run() {} };\n";
    let patch = "function patch() { target.other = null; }\n";
    let call = "function go() { target.run(); }\n";
    let after = format!("{object}{patch}{call}");
    let before = format!("{patch}{object}{call}");
    let result = resolution(
        "javascript",
        &[("after.js", &after), ("before.js", &before)],
        &[],
        WORK_MAX,
    );
    let found = written(&result, "after.js", &after);
    assert!(
        call_target(&found, "target.run()").is_some_and(|target| target.ends_with("#target/run")),
        "{found:?}"
    );
    // The write names `target` before its declaration binds it, so no binding is known.
    let found = written(&result, "before.js", &before);
    assert_eq!(call_target(&found, "target.run()"), None, "{found:?}");
}

#[test]
fn javascript_a_name_declared_twice_and_written_again_calls_nothing() {
    let source = "function kept() { var run = () => 0; run(); }\n\
                  function twice() { var run = () => 0; var run = () => 1; run = null; run(); }\n";
    let result = resolution("javascript", &[("main.js", source)], &[], WORK_MAX);
    let found = written(&result, "main.js", source);
    let calls = found
        .iter()
        .filter(|(text, role, _)| *text == "run()" && *role == ReferenceRole::Call)
        .count();
    assert_eq!(calls, 1, "{found:?}");
}

#[test]
fn commonjs_required_nested_members_resolve_no_literal_property() {
    let consumer = "const add = require('./lib.cjs').helpers.add;\nconst run = require('./lib.cjs').run;\nfunction use() { add(); run(); }\n";
    let result = resolution(
        "javascript",
        &[
            ("consumer.cjs", consumer),
            (
                "lib.cjs",
                "function run() {}\nmodule.exports = { run, helpers: { add() {} } };\n",
            ),
        ],
        &[],
        WORK_MAX,
    );
    let found = written(&result, "consumer.cjs", consumer);
    assert!(
        call_target(&found, "run()").is_some_and(|target| target.ends_with("lib.cjs#run")),
        "{found:?}"
    );
    assert_eq!(call_target(&found, "add()"), None, "{found:?}");
}

#[test]
fn javascript_jsdoc_declarations_bind_in_their_declaration_scope() {
    let source = "/** @template T @param {T} x */\nfunction identity(x) {}\n/** @typedef {{ value: string }} Foo */\n/** @callback Handler */\n/** @param {Foo} x @param {Handler} h */\nfunction use(x,h) {}";
    let result = resolution("javascript", &[("main.js", source)], &[], WORK_MAX);
    assert_eq!(
        result.omitted.get(&rift_protocol::read::EdgeKind::HasType),
        None
    );
    let values = "function Foo() {}\n/** @typedef {{ value: string }} Foo */\n/** @callback Handler */\nfunction Handler() {}\nfunction run() { Foo(); Handler(); }";
    let result = resolution("javascript", &[("main.js", values)], &[], WORK_MAX);
    let found = written(&result, "main.js", values);
    assert_eq!(
        call_target(&found, "Foo()").as_deref(),
        Some("rift://symbol/local/~/javascript/@file/main.js#Foo")
    );
    assert_eq!(
        call_target(&found, "Handler()").as_deref(),
        Some("rift://symbol/local/~/javascript/@file/main.js#Handler")
    );
    let scoped = resolution(
        "javascript",
        &[(
            "main.js",
            "/** @template T @param {T} x */\nfunction identity(x) { /** @param {T} value */ function inside(value) {} }\n/** @param {T} x */\nfunction outside(x) {}",
        )],
        &[],
        WORK_MAX,
    );
    assert_eq!(
        scoped.omitted.get(&rift_protocol::read::EdgeKind::HasType),
        Some(&1)
    );
    for source in [
        "/** @template [T=object] */ class Cache { /** @param {T} initial */ constructor(initial) {} }",
        "/** @template T */ class Cache { /** @param {T} initial */ constructor(initial) {} /** @returns {T} */ get() {} }",
        "/** @template T */ const identity = function(x) { /** @type {T} */ let inner; };",
    ] {
        let result = resolution("javascript", &[("main.js", source)], &[], WORK_MAX);
        assert_eq!(result.unresolved_sites, 0, "{source}");
        assert_eq!(
            result.omitted.get(&rift_protocol::read::EdgeKind::HasType),
            None,
            "{source}"
        );
    }
}

#[test]
fn javascript_jsdoc_unbound_type_names_are_counted() {
    let source = "/** @param {Object} a @param {Array<string>} b @param {Promise<string>} c @param {Error} d @param {Map<string, Date>} e */ function use(a,b,c,d,e) {}";
    let result = resolution("javascript", &[("main.js", source)], &[], WORK_MAX);
    assert_eq!(
        result.omitted.get(&rift_protocol::read::EdgeKind::HasType),
        Some(&6)
    );
}

#[test]
fn javascript_jsdoc_typedef_templates_bind_inside_their_own_comment() {
    for comment in [
        "/** @template T @typedef {{value: T}} Box */",
        "/** @template T\n * @callback Handle\n * @param {T} value\n * @returns {T}\n */",
    ] {
        let source = format!("{comment}\n/** @param {{T}} value */\nfunction next(value) {{}}");
        let result = resolution("javascript", &[("main.js", &source)], &[], WORK_MAX);
        assert_eq!(result.unresolved_sites, 1, "{source}");
        assert_eq!(
            result.omitted.get(&rift_protocol::read::EdgeKind::HasType),
            Some(&1),
            "{source}"
        );
    }
}
