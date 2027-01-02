//! JavaScript and TypeScript values static resolution proves through modules, receivers,
//! returned calls and written types, and the sites it refuses to resolve.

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
fn chains_through_modules_and_fields_keep_their_members() {
    let inner = "export function fetch() {}";
    let barrel = "export * as inner from './inner';";
    let main = "import * as api from './barrel';
        class Bus { pulse() {} } class Other { pulse() {} }
        class Declared { private bus; constructor() { this.bus = new Bus(); }
        dotted() { this.bus.pulse(); } asked() { this.bus?.pulse(); } }
        class Later { bus = new Bus(); swap() { this.bus = new Other(); }
        later() { return this.bus.pulse( ); } laterAsked() { return this.bus?.pulse( ); } }
        api.inner.fetch();";
    let result = resolution(
        "typescript",
        &[
            ("main.ts", main),
            ("barrel.ts", barrel),
            ("inner.ts", inner),
        ],
        &[],
    );
    let found = written(&result, "main.ts", main);
    for (call, expected) in [
        (
            "api.inner.fetch()",
            Some("rift://symbol/typescript/inner#fetch"),
        ),
        (
            "this.bus.pulse()",
            Some("rift://symbol/typescript/main#Bus/pulse"),
        ),
        (
            "this.bus?.pulse()",
            Some("rift://symbol/typescript/main#Bus/pulse"),
        ),
        ("this.bus.pulse( )", None),
        ("this.bus?.pulse( )", None),
    ] {
        assert_eq!(
            call_target(&found, call).as_deref(),
            expected,
            "{call}: {found:?}"
        );
    }
}

#[test]
fn members_of_module_exports_keep_their_calls() {
    let source = "module.exports.run = function run() {}; module.exports.run();";
    let result = resolution("javascript", &[("main.cjs", source)], &[]);
    let found = written(&result, "main.cjs", source);
    assert!(
        call_target(&found, "module.exports.run()").is_some(),
        "{found:?}"
    );
}

#[test]
fn members_assigned_to_a_shared_instance_come_before_those_of_its_class() {
    let owner = "class App { go() {} } const app = new App();
        app.extra = function () {}; module.exports = app;";
    let main = "const app = require('./owner.cjs'); app.extra(); app.go();";
    let result = resolution(
        "javascript",
        &[("main.cjs", main), ("owner.cjs", owner)],
        &[],
    );
    let found = written(&result, "main.cjs", main);
    for call in ["app.extra()", "app.go()"] {
        assert!(call_target(&found, call).is_some(), "{call}: {found:?}");
    }
}

#[test]
fn a_written_type_without_a_class_hides_the_class_of_the_value() {
    for (written, expected) in [("", true), (": any", false), (": unknown", false)] {
        let source = format!(
            "class K {{ go() {{}} }}
            function run(k: K) {{ const next{written} = k; const last = next; last.go(); }}"
        );
        let result = resolution("typescript", &[("main.ts", &source)], &[]);
        let found = written_calls(&result, &source);
        assert_eq!(found, usize::from(expected), "{source}");
    }
}

/// How many `last.go()` calls of `main.ts` have a target.
fn written_calls(result: &StaticResolution, source: &str) -> usize {
    let found = written(result, "main.ts", source);
    usize::from(call_target(&found, "last.go()").is_some())
}

#[test]
fn a_call_of_an_async_function_has_no_member_of_its_result() {
    for (prefix, call) in [("async ", "made"), ("", "made"), ("async ", "taken")] {
        let source = format!(
            "{prefix}function make() {{ return {{ go() {{}} }}; }}
            const made = make(); made.go(); const {{ go: taken }} = make(); taken();"
        );
        let result = resolution("javascript", &[("main.mjs", &source)], &[]);
        let found = written(&result, "main.mjs", &source);
        let text = if call == "made" {
            "made.go()"
        } else {
            "taken()"
        };
        assert_eq!(
            call_target(&found, text).is_some(),
            prefix.is_empty(),
            "{source}: {found:?}"
        );
    }
}

#[test]
fn a_type_parameter_of_an_awaited_call_names_no_class() {
    let source = "class Base { go() {} } class One extends Base { go() {} }
        declare function load<T extends Base>(): Promise<T>;
        async function run() { (await load<One>()).go(); }";
    let result = resolution("typescript", &[("main.ts", source)], &[]);
    let found = written(&result, "main.ts", source);
    assert_eq!(
        call_target(&found, "(await load<One>()).go()"),
        None,
        "{found:?}"
    );
}

#[test]
fn a_type_parameter_of_a_destructured_member_names_no_class() {
    let source = "class Base { go() {} } class One extends Base { go() {} }
        class Bag<T extends Base> { item!: T; plain!: One; }
        function run(bag: Bag<One>) { const { item, plain } = bag; item.go(); plain.go(); }";
    let result = resolution("typescript", &[("main.ts", source)], &[]);
    let found = written(&result, "main.ts", source);
    assert_eq!(call_target(&found, "item.go()"), None, "{found:?}");
    assert_eq!(
        call_target(&found, "plain.go()").as_deref(),
        Some("rift://symbol/typescript/main#One/go"),
        "{found:?}"
    );
}

#[test]
fn a_member_assigned_to_a_made_instance_comes_before_those_of_its_class() {
    let source = "class App { go() {} } function create() { return new App(); }
        const app = create(); app.extra = function () {}; app.extra(); app.go();";
    let result = resolution("javascript", &[("main.mjs", source)], &[]);
    let found = written(&result, "main.mjs", source);
    for call in ["app.extra()", "app.go()"] {
        assert!(call_target(&found, call).is_some(), "{call}: {found:?}");
    }
}

#[test]
fn a_type_parameter_of_an_element_takes_the_type_written_for_it_behind_a_member_or_call() {
    for receiver in ["bag.items[0]", "all<One>()[0]", "own[0]"] {
        let source = format!(
            "class Base {{ go() {{}} }} class One extends Base {{ go() {{}} }}
            class Bag<T extends Base> {{ items: T[] = []; }}
            declare function all<T extends Base>(): T[];
            function run(bag: Bag<One>, own: One[]) {{ {receiver}.go(); }}"
        );
        let result = resolution("typescript", &[("main.ts", &source)], &[]);
        let found = written(&result, "main.ts", &source);
        let call = format!("{receiver}.go()");
        assert_eq!(
            call_target(&found, &call).as_deref(),
            Some("rift://symbol/typescript/main#One/go"),
            "{call}: {found:?}"
        );
    }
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
    );
    let run = "rift://symbol/javascript/tasks#run";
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
fn a_type_written_for_a_field_comes_before_the_class_its_value_constructs() {
    const DECLARED: &str = "class Base { pulse() {} } class Bus extends Base { pulse() {} }
        class Other { pulse() {} } interface Shape { pulse(): void }
        interface Holder { bus: Bus; loose: any } type Both = Bus | Other;
        interface Special extends Bus {} export { Bus };
        type Top = unknown; type K = 'loose'; type Key = 'bus';
        type Loose = any; type Pulsing = { pulse(): void };
        class Overriding extends Bus { pulse() {} }
        class Rail extends Base { pulse() {} } declare function mix<T>(base: T): T;
        interface ViaOmit extends Omit<Bus, 'extra'> {} class ViaCall extends mix(Bus) {}
        type BusLike = Bus & { size?: number }; interface ViaAlias extends BusLike {}
        interface Mid extends Bus {} interface Mid { size?: number }
        interface ViaMerged extends Mid {} class Near {} interface Near extends Bus {}";
    for (typed, expected) in [
        ("", Some("Bus")),
        ("!: any", None),
        ("?: unknown", None),
        (": Bus | any", None),
        (": Bus | Loose", None),
        (": Holder['loose']", None),
        (": Holder[K]", None),
        (": Holder[Key]", Some("Bus")),
        (": Bus & Top", Some("Bus")),
        (": Bus | Top", None),
        (": Bus & Loose", None),
        (" /* note */ : any", None),
        (": Pulsing | Other", Some("Pulsing")),
        (": Overriding | Other", Some("Overriding")),
        (": Rail | Other", Some("Rail")),
        (": { pulse(): void }", None),
        (": () => Bus | Other", None),
        (": string | Other", None),
        (": \"none\" | Shape", None),
        (": Shape | Other", None),
        (": Bus | Other", Some("Bus")),
        (": Other | (Bus & { extra?: number })", Some("Bus")),
        (": Base | Other", Some("Base")),
        // A type that is not understood leaves the class of the value.
        (": Holder[\"bus\"]", Some("Bus")),
        (": import(\"./main\").Bus", Some("Bus")),
        (": Readonly<Bus> | Other", Some("Bus")),
        (": Both | Shape", Some("Bus")),
        (": Bus & unknown", Some("Bus")),
        (": typeof Bus.prototype", Some("Bus")),
        (": { [K in keyof Bus]: Bus[K] }", Some("Bus")),
        (": Special | Other", Some("Bus")),
        (": Base | Rail", Some("Base")),
        // A base that is not understood can be the class.
        (": ViaOmit | Other", Some("Bus")),
        (": ViaCall | Other", Some("Bus")),
        (": ViaAlias | Other", Some("Bus")),
        (": ViaMerged | Other", Some("Bus")),
        (": Near | Other", Some("Bus")),
        (": Bus /* first */ | Other", Some("Bus")),
    ] {
        for source in [
            format!("bus{typed} = new Bus();"),
            format!("bus{typed}; constructor() {{ this.bus = new Bus(); }}"),
        ] {
            let source = format!(
                "{DECLARED}
                class Later {{ {source}
                run() {{ const b = this.bus; b.pulse(); this.bus.pulse(); }} }}"
            );
            let result = resolution("typescript", &[("main.ts", &source)], &[]);
            let found = written(&result, "main.ts", &source);
            let expected =
                expected.map(|class| format!("rift://symbol/typescript/main#{class}/pulse"));
            for call in ["b.pulse()", "this.bus.pulse()"] {
                assert_eq!(call_target(&found, call), expected, "{call}: {source}");
            }
        }
    }
}

#[test]
fn a_field_typed_with_a_merged_class_keeps_the_members_of_the_class() {
    let source = "class Bus { pulse() {} } interface Bus { size?: number }
        class Other { pulse() {} }
        class Later { bus: Bus | Other = new Bus(); run() { this.bus.pulse(); } }";
    let result = resolution("typescript", &[("main.ts", source)], &[]);
    let found = written(&result, "main.ts", source);
    assert_eq!(
        call_target(&found, "this.bus.pulse()").as_deref(),
        Some("rift://symbol/typescript/main#Bus/pulse")
    );
}

#[test]
fn a_base_that_comes_or_goes_reaches_the_fields_typed_with_the_interface() {
    let main = "import { Bus } from './bus'; import { Near } from './near';
        class Other { pulse() {} }
        class Later { bus: Near | Other = new Bus(); run() { this.bus.pulse(); } }";
    let bus = "export class Bus { pulse() {} }";
    let plain = "import { Bus } from './bus'; export interface Near {}";
    let based = "import { Bus } from './bus'; export interface Near extends Bus {}";
    let mut previous = None;
    for (near, expected) in [
        (plain, None),
        (based, Some("rift://symbol/typescript/bus#Bus/pulse")),
        (plain, None),
    ] {
        let sources = [("main.ts", main), ("bus.ts", bus), ("near.ts", near)];
        let parsed = super::parse_sources(&sources);
        let (result, replay) = super::compare_replayed(&sources, &parsed, previous.as_deref());
        previous = replay;
        let found = written(&result, "main.ts", main);
        let call = call_target(&found, "this.bus.pulse()");
        assert_eq!(call.as_deref(), expected, "{near}");
    }
}

#[test]
fn a_member_written_through_a_copied_name_has_no_class() {
    for body in [
        "function run(k: K) { const a1 = k; a1.go = other; a1.go(); }",
        "function run(k: K) { const a0 = k; const a1 = a0; a0.go = other; a1.go(); }",
        "function run(k: K) { const a1 = (k); a1.go = other; a1.go(); }",
        "function run(k: K) { const a0 = (k); const a1 = a0; a0.go = other; (a1!).go(); }",
    ] {
        let calls = [
            chained_calls(body, "a1.go()"),
            chained_calls(body, "(a1!).go()"),
        ];
        assert_eq!(calls.concat(), Vec::<String>::new(), "{body}");
        let kept = body.replace(".go = other", ".stay = other");
        let calls = [
            chained_calls(&kept, "a1.go()"),
            chained_calls(&kept, "(a1!).go()"),
        ];
        assert_eq!(
            calls.concat(),
            ["rift://symbol/typescript/main#K/go"],
            "{kept}"
        );
    }
}

#[test]
fn a_local_name_takes_a_member_by_the_rules_of_the_member_itself() {
    for (language, path) in [("javascript", "main.mjs"), ("typescript", "main.ts")] {
        for (swap, expected) in [
            ("", true),
            ("swap() { this.bus = new Other(); }", false),
            ("swap() { this.bus = other(); }", false),
        ] {
            let source = format!(
                "class Bus {{ pulse() {{}} }} class Other {{ pulse() {{}} }}
                class Later {{ constructor() {{ this.bus = new Bus(); }} {swap}
                run() {{ const b = this.bus; b.pulse(); this.bus.pulse(); }} }}
                function free() {{ const later = new Later(); const b = later.bus; b.pulse( ); }}"
            );
            let result = resolution(language, &[(path, &source)], &[]);
            let found = written(&result, path, &source);
            for call in ["b.pulse()", "this.bus.pulse()", "b.pulse( )"] {
                assert_eq!(
                    call_target(&found, call).is_some(),
                    expected,
                    "{call}: {source}"
                );
            }
        }
    }
}

#[test]
fn a_type_parameter_of_a_member_names_its_constraint_only_inside_the_class() {
    let source = "class Base { go() {} } class One extends Base { go() {} }
        class Bag<T extends Base> { item!: T; plain!: One;
        own() { const mine = this.item; mine.go(); } }
        function run(bag: Bag<One>) { const x = bag.item; x.go();
        const y = bag.plain; y.go(); }";
    let result = resolution("typescript", &[("main.ts", source)], &[]);
    let found = written(&result, "main.ts", source);
    for (call, expected) in [
        ("mine.go()", Some("rift://symbol/typescript/main#Base/go")),
        ("x.go()", Some("rift://symbol/typescript/main#One/go")),
        ("y.go()", Some("rift://symbol/typescript/main#One/go")),
    ] {
        assert_eq!(
            call_target(&found, call).as_deref(),
            expected,
            "{call}: {found:?}"
        );
    }
}

#[test]
fn a_repeated_member_of_an_asserted_literal_comes_before_the_asserted_type() {
    let source = "interface Api { one(): void; other(): void }
        export const api = { one() {}, ...wrap(() => { const one = 1; return {}; }) } as Api;
        api.one(); api.other();";
    let result = resolution("typescript", &[("main.ts", source)], &[]);
    let found = written(&result, "main.ts", source);
    for (call, expected) in [
        ("api.one()", "rift://symbol/typescript/main#api/one"),
        ("api.other()", "rift://symbol/typescript/main#Api/other"),
    ] {
        assert_eq!(
            call_target(&found, call).as_deref(),
            Some(expected),
            "{call}: {found:?}"
        );
    }
}

#[test]
fn a_javascript_name_of_a_pattern_or_loop_that_is_written_again_has_no_class() {
    for (body, expected) in [
        ("let { k } = p; k.go();", true),
        ("let { k } = p; k = other(); k.go();", false),
        ("const { k } = p; k.go = other; k.go();", false),
        ("for (let k of ks) k.go();", true),
        ("for (let k of ks) { k = other(); k.go(); }", false),
    ] {
        let source = format!(
            "class K {{ go() {{}} }}
            class P {{ constructor() {{ /** @type {{K}} */ this.k = null; }} }}
            /** @param {{P}} p @param {{K[]}} ks */
            function run(p, ks) {{ {body} }}"
        );
        let result = resolution("javascript", &[("main.mjs", &source)], &[]);
        let found = written(&result, "main.mjs", &source);
        assert_eq!(
            call_target(&found, "k.go()").is_some(),
            expected,
            "{body}: {found:?}"
        );
    }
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
    );
    let found = written(&result, "main.mjs", source);
    assert_eq!(
        call_target(&found, "task.run()").as_deref(),
        Some("rift://symbol/javascript/task#Task/run"),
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
    );
    let found = written(&result, "main.mjs", source);
    assert!(
        found.iter().any(|(text, role, target)| {
            *text == "Thing"
                && *role == ReferenceRole::Type
                && target == "rift://symbol/javascript/types#Thing"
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
    );
    let found = written(&result, "main.cjs", source);
    assert!(
        found.iter().any(|(text, role, target)| {
            *text == "Thing"
                && *role == ReferenceRole::Type
                && target == "rift://symbol/javascript/types#Thing"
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
    let result = resolution("javascript", &[("main.mjs", source)], &[]);
    let found = written(&result, "main.mjs", source);
    assert_eq!(
        call_target(&found, "new Task().run()").as_deref(),
        Some("rift://symbol/javascript/main#Task/run"),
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
    let result = resolution("javascript", &[("main.mjs", source)], &[]);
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
    let result = resolution("javascript", &[("main.mjs", source)], &[]);
    let found = written(&result, "main.mjs", source);
    assert!(call_target(&found, "api.run()").is_some(), "{found:?}");
    assert_eq!(call_target(&found, "api.missing()"), None, "{found:?}");
    assert_eq!(call_target(&found, "api.given()"), None, "{found:?}");
}

#[test]
fn commonjs_literal_members_need_a_pair_and_closed_require_uses() {
    let library = "module.exports = { run: function () {}, arrow: () => {}, go() {} };\n";
    let closed = "const lib = require('./lib.cjs');\nfunction use() { lib.run(); lib.arrow(); }\n";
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
        ["rift://symbol/javascript/lib#default/run"]
    );
    assert_eq!(
        reads("closed.cjs", closed, "lib.arrow"),
        ["rift://symbol/javascript/lib#default/arrow"]
    );
    // A method definition is not a settled pair a new literal member can name.
    assert_eq!(reads("method.cjs", method, "lib.go"), Vec::<String>::new());
    // Another use of `require` can acquire and change the same module value.
    assert_eq!(reads("open.cjs", open, "lib.run"), Vec::<String>::new());
}

#[test]
fn commonjs_calls_to_another_literal_member_can_replace_the_selected_property() {
    let source = "const lib = require('./lib.cjs');\nfunction use() { lib.run(); lib.arrow(); }\n";
    for (body, stable) in [("return 1;", true), ("this.arrow = () => {};", false)] {
        let library = format!(
            "module.exports = {{ run: function () {{ {body} }}, arrow: () => {{}}, go() {{}} }};"
        );
        let result = resolution(
            "javascript",
            &[("main.cjs", source), ("lib.cjs", &library)],
            &[],
        );
        let found = written(&result, "main.cjs", source);
        for property in ["lib.run", "lib.arrow"] {
            assert_eq!(
                found
                    .iter()
                    .any(|(name, role, _)| *name == property && *role == ReferenceRole::Read),
                stable,
                "{library}: {found:?}"
            );
        }
    }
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
    let result = resolution("typescript", &[("main.ts", source)], &[]);
    let found = written(&result, "main.ts", source);
    let run = "rift://symbol/typescript/main#Task/run";
    assert_eq!(
        call_target(&found, "item.run()").as_deref(),
        Some(run),
        "{found:?}"
    );
    assert_eq!(call_target(&found, "missing.run()"), None, "{found:?}");
    assert_eq!(call_target(&found, "changed()"), None, "{found:?}");
    assert_eq!(
        call_target(&found, "kept()").as_deref(),
        Some("rift://symbol/typescript/main#kept"),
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
    let result = resolution("javascript", &[("main.mjs", source)], &[]);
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
    let result = resolution("typescript", &[("main.ts", source)], &[]);
    let found = written(&result, "main.ts", source);
    assert_eq!(call_target(&found, "new Mixed().run()"), None, "{found:?}");
    assert_eq!(
        call_target(&found, "super.run()").as_deref(),
        Some("rift://symbol/typescript/main#Base/run"),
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
    let result = resolution("typescript", &[("main.ts", &source)], &[]);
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
        ["rift://symbol/javascript/sub"],
        "{found:?}"
    );
    assert!(
        !reads("ns.run").contains(&"rift://symbol/javascript/lib"),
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
    );
    // An ES module binds no `require`, so it exports no required value again.
    let found = written(&result, "main.mjs", main);
    assert_eq!(call_target(&found, "lib.run()"), None, "{found:?}");
    let found = written(&result, "consumer.cjs", consumer);
    assert!(
        call_target(&found, "forwarded.name()").is_some_and(|target| target.contains("/inner#")),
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
    let result = resolution("javascript", &[("main.js", source)], &[]);
    let found = written(&result, "main.js", source);
    assert_eq!(
        call_target(&found, "new Task().run()").as_deref(),
        Some("rift://symbol/javascript/main#Task/run"),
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
    let result = resolution("javascript", &[("main.js", source)], &[]);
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
    );
    let found = written(&result, "consumer.cjs", consumer);
    assert!(
        call_target(&found, "run()").is_some_and(|target| target.ends_with("lib#run")),
        "{found:?}"
    );
    assert_eq!(call_target(&found, "add()"), None, "{found:?}");
}

#[test]
fn javascript_jsdoc_declarations_bind_in_their_declaration_scope() {
    let source = "/** @template T @param {T} x */\nfunction identity(x) {}\n/** @typedef {{ value: string }} Foo */\n/** @callback Handler */\n/** @param {Foo} x @param {Handler} h */\nfunction use(x,h) {}";
    let result = resolution("javascript", &[("main.js", source)], &[]);
    assert_eq!(
        result.omitted.get(&rift_protocol::read::EdgeKind::HasType),
        None
    );
    let values = "function Foo() {}\n/** @typedef {{ value: string }} Foo */\n/** @callback Handler */\nfunction Handler() {}\nfunction run() { Foo(); Handler(); }";
    let result = resolution("javascript", &[("main.js", values)], &[]);
    let found = written(&result, "main.js", values);
    assert_eq!(
        call_target(&found, "Foo()").as_deref(),
        Some("rift://symbol/javascript/main#Foo")
    );
    assert_eq!(
        call_target(&found, "Handler()").as_deref(),
        Some("rift://symbol/javascript/main#Handler")
    );
    let scoped = resolution(
        "javascript",
        &[(
            "main.js",
            "/** @template T @param {T} x */\nfunction identity(x) { /** @param {T} value */ function inside(value) {} }\n/** @param {T} x */\nfunction outside(x) {}",
        )],
        &[],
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
        let result = resolution("javascript", &[("main.js", source)], &[]);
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
    let result = resolution("javascript", &[("main.js", source)], &[]);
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
        let result = resolution("javascript", &[("main.js", &source)], &[]);
        assert_eq!(result.unresolved_sites, 1, "{source}");
        assert_eq!(
            result.omitted.get(&rift_protocol::read::EdgeKind::HasType),
            Some(&1),
            "{source}"
        );
    }
}

/// What a function without a name in an object literal declares is no member of the literal,
/// though it has the same qualified name.
#[test]
fn object_members_are_told_from_the_names_of_a_function_inside_the_literal() {
    let use_site = "import { api } from './api.mjs';\nexport function run() { api.one(); }\n";
    for (literal, expected) in [
        (
            "{ one() {}, ...wrap(() => { const one = 1; return {}; }) }",
            true,
        ),
        (
            "{ one() {}, ...wrap(() => { return { one() {} }; }) }",
            true,
        ),
        // Only the function inside gives the name, twice.
        (
            "{ ...wrap(() => { const one = 1; return { one() {} }; }) }",
            false,
        ),
        (
            "{ one() {}, one() {}, ...wrap(() => { const one = 1; return {}; }) }",
            false,
        ),
    ] {
        let api = format!("export const api = {literal};\n");
        let result = resolution(
            "javascript",
            &[("api.mjs", &api), ("use.mjs", use_site)],
            &[],
        );
        let found = written(&result, "use.mjs", use_site);
        let target = expected.then_some("rift://symbol/javascript/api#api/one");
        assert_eq!(
            call_target(&found, "api.one()").as_deref(),
            target,
            "{literal}: {found:?}"
        );
    }
}

/// An object that a function only passes on is not what `new` on the function gives.
#[test]
fn constructed_functions_have_the_methods_of_the_literal_they_return() {
    for (body, expected) in [
        ("return { go() {} };", true),
        ("return (ready ? { go() {} } : { stay() {} });", true),
        ("this.go = function () {};", true),
        ("let made; made = { go() {} }; return made;", true),
        ("return Object.freeze({ go() {} });", true),
        ("Object.assign(this, { go() {} });", true),
        (
            "const mix = (from) => Object.assign(this, from); mix({ go() {} });",
            true,
        ),
        ("later({ go() {} });", false),
        ("if (ready) return; later({ go() {} },);", false),
        ("Object.assign(this, later({ go() {} }));", true),
        ("const x = later({ go() {} }); return { ...x };", true),
        ("return { ...wrap({ go() {} }) };", true),
        ("return { stay: () => ({ go() {} }) };", false),
    ] {
        let source = format!(
            "function f() {{ {body} }}\n\
             export function run() {{ const made = new f(); made.go(); }}\n"
        );
        let result = resolution("javascript", &[("main.mjs", &source)], &[]);
        let found = written(&result, "main.mjs", &source);
        assert_eq!(
            call_target(&found, "made.go()").is_some(),
            expected,
            "{body}: {found:?}"
        );
    }
}

const CHAINED: &str = "class K {\n  a(): K { return this; }\n  go(): void {}\n}\n\
     class L { go(): void {} }\n";

/// The calls written as `text`, with their targets.
fn chained_calls(body: &str, text: &str) -> Vec<String> {
    let source = format!("{CHAINED}{body}\n");
    let result = resolution("typescript", &[("main.ts", &source)], &[]);
    let found = written(&result, "main.ts", &source);
    found
        .into_iter()
        .filter(|(written, role, _)| *written == text && *role == ReferenceRole::Call)
        .map(|(_, _, target)| target)
        .collect()
}

#[test]
fn a_copied_variable_has_the_members_of_the_value_it_copies() {
    const GO: &str = "rift://symbol/typescript/main#K/go";
    for body in [
        "function run() { const a0 = new K(); const a1 = a0; a1.go(); }",
        "function run(k: K) { const a0 = k; const a1 = a0; a1.go(); }",
        "function run(k: K) { const a0 = k.a(); const a1 = a0; a1.go(); }",
        "function run(k: K) { let a1 = k; a1.go(); }",
        "const a0 = new K(); function run() { const a1 = a0; a1.go(); }",
        // A name written again keeps the type of its initializer.
        "function run(k: K) { let a1 = k; a1 = a1.a(); a1.go(); }",
        "function run() { let a1 = new K(); a1 = a1.a(); a1.go(); }",
        "function run(k: K) { let a1 = k.a(); a1 = a1.a(); a1.go(); }",
    ] {
        assert_eq!(chained_calls(body, "a1.go()"), [GO], "{body}");
    }
    // A method written directly on the copy names the assignment itself.
    let assigned = "function run(k: K) { const a1 = k; a1.go = () => {}; a1.go(); }";
    assert_eq!(
        chained_calls(assigned, "a1.go()"),
        ["rift://symbol/typescript/main#run/a1/go"]
    );
    for body in [
        // The name it copies gets another method.
        "function run(k: K) { const a0 = k; const a1 = a0; a0.go = () => {}; a1.go(); }",
        // The name it copies is another one there.
        "function run(k: K) { { const k = other(); const a1 = k; a1.go(); } }",
        "function run(k: K) { const a1 = k || other(); a1.go(); }",
        "function run() { const a1 = a1; a1.go(); }",
        // The written type decides, also one that names no declaration.
        "function run(k: K) { const a1: any = k; a1.go(); }",
        "function run(k: K) { const a1: { go(): void } = k; a1.go(); }",
        "function run(k: K) { const a1: K | L = k; a1.go(); }",
        "function run(k: K) { const a1: any = k.a(); a1.go(); }",
    ] {
        assert_eq!(
            chained_calls(body, "a1.go()"),
            Vec::<String>::new(),
            "{body}"
        );
    }
    let bound = "class M { go(): void {} run() { const self = this; later(() => self.go()); } }";
    assert_eq!(
        chained_calls(bound, "self.go()"),
        ["rift://symbol/typescript/main#M/go"]
    );
}

/// A JavaScript variable has no written type, so one that is written again can hold anything.
#[test]
fn a_javascript_copy_that_is_written_again_has_no_members() {
    for (body, expected) in [
        ("const a1 = a0;", true),
        ("let a1 = a0;", true),
        ("let a1 = a0; a1 = other();", false),
    ] {
        let source = format!(
            "class K {{ go() {{}} }}\nfunction run() {{ const a0 = new K(); {body} a1.go(); }}\n"
        );
        let result = resolution("javascript", &[("main.mjs", &source)], &[]);
        let found = written(&result, "main.mjs", &source);
        assert_eq!(
            call_target(&found, "a1.go()").is_some(),
            expected,
            "{body}: {found:?}"
        );
    }
}

#[test]
fn a_call_gives_the_class_that_every_return_constructs() {
    for (method, expected) in [
        ("b() { return new L(); }", true),
        ("b() { if (ready) return new L(); return new L(); }", true),
        ("b() { return (new L()); }", true),
        ("b() { return later(() => 1), new L(); }", false),
        ("b() { if (ready) return new K(); return new L(); }", false),
        ("b() { if (ready) return; return new L(); }", true),
        ("b() { if (ready) return null; return new L(); }", true),
        ("b() { if (ready) return ready; return new L(); }", false),
        ("async b() { return new L(); }", false),
        ("*b() { return new L(); }", false),
        ("b(): Other { return new L(); }", false),
        ("b(): L[] { return new L(); }", false),
        ("b(n: number): Other; b() { return new L(); }", false),
    ] {
        let body = format!(
            "class N {{ {method} }}\n\
             function run() {{ const n = new N(); const a1 = n.b(); a1.go(); n.b().go(); }}"
        );
        for call in ["a1.go()", "n.b().go()"] {
            let found = chained_calls(&body, call);
            let target = expected.then_some("rift://symbol/typescript/main#L/go");
            assert_eq!(found.first().map(String::as_str), target, "{call}: {body}");
        }
    }
    for function in [
        "function make() { return new L(); }",
        "const make = () => new L();",
        "const make = function () { return new L(); };",
    ] {
        let body = format!("{function}\nfunction run() {{ make().go(); }}");
        assert_eq!(
            chained_calls(&body, "make().go()"),
            ["rift://symbol/typescript/main#L/go"],
            "{body}"
        );
    }
}

#[test]
fn typescript_optional_and_asserted_receivers_keep_their_members() {
    let source = "export class K { go() {} }
        export class C { constructor(public k: K, public maybe?: K) {}
        question() { this.k?.go(); } bang() { this.maybe!.go(); }
        paren() { (this.k).go(); } }
        export function run(k?: K) { k?.go(); }
";
    let result = resolution("typescript", &[("main.ts", source)], &[]);
    let found = written(&result, "main.ts", source);
    for call in [
        "this.k?.go()",
        "this.maybe!.go()",
        "(this.k).go()",
        "k?.go()",
    ] {
        assert_eq!(
            call_target(&found, call).as_deref(),
            Some("rift://symbol/typescript/main#K/go"),
            "{call}: {found:?}"
        );
    }
}

#[test]
fn assertions_do_not_hide_member_writes() {
    let source = "const a = { b() {} }; a!.b = replacement; a.b();";
    let result = resolution("typescript", &[("main.ts", source)], &[]);
    let found = written(&result, "main.ts", source);
    assert_eq!(call_target(&found, "a.b()"), None, "{found:?}");
}

#[test]
fn imported_instances_take_the_type_of_their_own_binding() {
    for (language, extension, declaration, expected) in [
        ("typescript", "ts", "export const shared = new K();", true),
        ("javascript", "mjs", "export const shared = new K();", true),
        (
            "javascript",
            "mjs",
            "export let shared = new K(); shared = other;",
            false,
        ),
        (
            "typescript",
            "ts",
            "export const shared: Missing = new K();",
            false,
        ),
        (
            "typescript",
            "ts",
            "export const shared: any = new K();",
            false,
        ),
        (
            "typescript",
            "ts",
            "export const shared: K | Missing = new K();",
            false,
        ),
        (
            "typescript",
            "ts",
            "export const shared: { go(): void } = new K();",
            false,
        ),
    ] {
        let owner = format!("export class K {{ go() {{}} }} {declaration}");
        let source = format!(
            "import {{ shared }} from './owner.{extension}'; function run() {{ shared.go(); }}"
        );
        let path = format!("main.{extension}");
        let result = resolution(
            language,
            &[
                (path.as_str(), source.as_str()),
                (&format!("owner.{extension}"), owner.as_str()),
            ],
            &[],
        );
        let found = written(&result, &path, &source);
        assert_eq!(
            call_target(&found, "shared.go()").is_some(),
            expected,
            "{declaration}: {found:?}"
        );
    }
}

#[test]
fn awaited_results_require_a_builtin_promise_and_a_non_thenable_class() {
    for (extra, function, expected) in [
        (
            "",
            "async function make(): Promise<K> { return new K(); }",
            true,
        ),
        ("", "async function make() { return new K(); }", true),
        ("", "function make(): Promise<K> { return pending; }", true),
        (
            "interface Promise<T> {}",
            "function make(): Promise<K> { return pending; }",
            false,
        ),
        (
            "interface Promise<T> {}",
            "async function make() { return new K(); }",
            false,
        ),
        (
            "",
            "async function make() { return new K(); return new L(); }",
            false,
        ),
    ] {
        let source = format!(
            "class K {{ go() {{}} }} class L {{ go() {{}} }} {extra} {function}
            async function run() {{ const k = await make(); k.go(); (await make()).go(); }}"
        );
        let result = resolution("typescript", &[("main.ts", &source)], &[]);
        let found = written(&result, "main.ts", &source);
        for call in ["k.go()", "(await make()).go()"] {
            assert_eq!(
                call_target(&found, call).is_some(),
                expected,
                "{source}: {found:?}"
            );
        }
    }
    let source =
        "class K { go() {} then() {} } async function make(): Promise<K> { return new K(); }
        async function run() { (await make()).go(); }";
    let result = resolution("typescript", &[("main.ts", source)], &[]);
    assert_eq!(
        call_target(&written(&result, "main.ts", source), "(await make()).go()"),
        None
    );
}

#[test]
fn assertions_and_satisfies_select_the_value_class() {
    let source = "class K { go() {} } interface P { go(): void }
        function run(x: unknown) { (x as K).go(); const k = new K() satisfies P; k.go(); }";
    let result = resolution("typescript", &[("main.ts", source)], &[]);
    let found = written(&result, "main.ts", source);
    for call in ["(x as K).go()", "k.go()"] {
        assert_eq!(
            call_target(&found, call).as_deref(),
            Some("rift://symbol/typescript/main#K/go"),
            "{call}: {found:?}"
        );
    }
}

#[test]
fn value_selections_require_the_same_class_on_both_sides() {
    for (value, expected) in [
        ("ready ? k : new K()", true),
        ("k ?? new K()", true),
        ("k || new K()", true),
        ("null ?? new K()", true),
        ("ready ? undefined : new K()", true),
        ("ready ? k : new L()", false),
        ("k ?? new L()", false),
        ("k || new L()", false),
        ("ready ? k : new Derived()", false),
        ("k ?? new Derived()", false),
        ("k || new Derived()", false),
    ] {
        let source = format!("class K {{ go() {{}} }} class L {{ go() {{}} }} class Derived extends K {{}}
            function run(ready: boolean, k: K | null) {{ const selected = {value}; selected.go(); }}");
        let result = resolution("typescript", &[("main.ts", &source)], &[]);
        let found = written(&result, "main.ts", &source);
        assert_eq!(
            call_target(&found, "selected.go()").is_some(),
            expected,
            "{value}: {found:?}"
        );
    }
}

#[test]
fn object_patterns_select_only_plain_property_entries() {
    for (body, expected) in [
        ("function run({ k }: P) { k.go(); }", true),
        ("function run({ k }: { k: K }) { k.go(); }", true),
        ("function run(p: P) { const { k } = p; k.go(); }", true),
        (
            "function run(p: P) { const { k: renamed } = p; renamed.go(); }",
            true,
        ),
        (
            "function run(p: P) { const { k = new K() } = p; k.go(); }",
            false,
        ),
        ("function run({ k = new K() }: P) { k.go(); }", false),
        (
            "function run(p: P) { const { ['k']: k } = p; k.go(); }",
            false,
        ),
        ("function run(p: K) { const { ...k } = p; k.go(); }", false),
    ] {
        let source = format!("class K {{ go() {{}} }} interface P {{ k: K }} {body}");
        let result = resolution("typescript", &[("main.ts", &source)], &[]);
        let found = written(&result, "main.ts", &source);
        let call = if body.contains("renamed.go") {
            "renamed.go()"
        } else {
            "k.go()"
        };
        assert_eq!(
            call_target(&found, call).is_some(),
            expected,
            "{body}: {found:?}"
        );
    }
}

#[test]
fn elements_follow_arrays_and_builtin_map_values() {
    for (extra, body, expected) in [
        (
            "",
            "function run(ks: K[]) { for (const k of ks) k.go(); }",
            true,
        ),
        ("", "function run(ks: K[]) { ks[0].go(); }", true),
        ("", "function run(ks: Array<K>) { ks[0].go(); }", true),
        (
            "",
            "function run(m: Map<string, K>) { m.get('a')!.go(); }",
            true,
        ),
        (
            "interface Array<T> {}",
            "function run(ks: Array<K>) { ks[0].go(); }",
            false,
        ),
        (
            "interface Map<A, B> {}",
            "function run(m: Map<string, K>) { m.get('a')!.go(); }",
            false,
        ),
        (
            "",
            "function run(ks: K[], key: string) { ks[key].go(); }",
            false,
        ),
    ] {
        let source = format!("class K {{ go() {{}} }} {extra} {body}");
        let result = resolution("typescript", &[("main.ts", &source)], &[]);
        let found = written(&result, "main.ts", &source);
        let calls: Vec<_> = found
            .iter()
            .filter(|(text, role, _)| *role == ReferenceRole::Call && text.ends_with(".go()"))
            .collect();
        assert_eq!(!calls.is_empty(), expected, "{source}: {found:?}");
    }
}

#[test]
fn callable_aliases_may_end_at_an_imported_function() {
    for (language, extension) in [("typescript", "ts"), ("javascript", "mjs")] {
        for (binding, expected) in [
            ("const f = free;", true),
            ("const first = free; const f = first;", true),
            ("let f = free; f = other;", false),
        ] {
            let source = format!(
                "import {{ free }} from './owner.{extension}';
                export function run() {{ {binding} f(); }}"
            );
            let path = format!("main.{extension}");
            let owner = format!("owner.{extension}");
            let result = resolution(
                language,
                &[
                    (path.as_str(), source.as_str()),
                    (owner.as_str(), "export function free() {}"),
                ],
                &[],
            );
            let found = written(&result, &path, &source);
            let target = format!("rift://symbol/{language}/owner#free");
            assert_eq!(
                call_target(&found, "f()").as_deref(),
                expected.then_some(target.as_str()),
                "{binding}: {found:?}"
            );
        }
    }
}
