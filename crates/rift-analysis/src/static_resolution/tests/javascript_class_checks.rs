//! The members read where an `instanceof` check found the class of a value.

use super::{StaticResolution, resolution, source_of, target};
use rift_core::ReferenceRole;

const CLASSES: &str = "class Base { pulse(): void {} } class Bus extends Base { pulse(): void {} }
    class Rail extends Bus { pulse() {} } class Other { pulse() {} }
    declare function mix<T>(base: T): T; class Near extends mix(Rail) { pulse(): void {} }
    interface Shape { pulse(): void } class Fits implements Shape { pulse(): void {} }
    class Untyped implements Shape { pulse() {} }
    declare function made(): any; declare function later(run: () => void): void;\n";

/// The owners of `pulse` that the calls in `body` name, in source order.
fn owners(body: &str) -> Vec<String> {
    let source = format!("{CLASSES}{body}");
    owners_in(
        &resolution("typescript", &[("main.ts", &source)], &[]),
        &source,
    )
}

/// The same for the calls of a whole `source` that `result` resolves.
fn owners_in(result: &StaticResolution, source: &str) -> Vec<String> {
    let mut found = result
        .occurrences
        .iter()
        .filter(|occurrence| occurrence.role == ReferenceRole::Call)
        .filter(|occurrence| source_of(occurrence, source).ends_with("pulse()"))
        .map(|occurrence| (occurrence.binding.range().start(), target(occurrence)))
        .filter_map(|(start, target)| {
            let owner = target.strip_prefix("rift://symbol/typescript/main#")?;
            Some((start, owner.strip_suffix("/pulse")?.to_owned()))
        })
        .collect::<Vec<_>>();
    found.sort_unstable();
    found.into_iter().map(|(_, owner)| owner).collect()
}

/// Uses of a checked name, each with the owner of the member it calls.
const CHECKED_NAMES: [(&str, Option<&str>); 30] = [
    (
        "function f(x: any) { if (x instanceof Bus) x.pulse(); }",
        Some("Bus"),
    ),
    (
        "function f(x: unknown) { if (x instanceof Bus) { x.pulse(); } }",
        Some("Bus"),
    ),
    (
        "function f(x: unknown) { if (!(x instanceof Bus)) return; x.pulse(); }",
        Some("Bus"),
    ),
    (
        "function f(x: unknown) { if (!(x instanceof Bus)) { throw x; } x.pulse(); }",
        Some("Bus"),
    ),
    (
        "function f(x: unknown) { if (x instanceof Bus) {} else return; x.pulse(); }",
        Some("Bus"),
    ),
    (
        "function f(x: any) { if (!(x instanceof Bus)) {} else x.pulse(); }",
        Some("Bus"),
    ),
    (
        "function f(x: any) { x instanceof Bus && x.pulse(); }",
        Some("Bus"),
    ),
    (
        "function f(x: any) { if (made() && x instanceof Bus && made()) x.pulse(); }",
        Some("Bus"),
    ),
    (
        "function f(x: any) { if (!(x instanceof Bus) || made()) return; x.pulse(); }",
        Some("Bus"),
    ),
    (
        "function f(x: any) { return x instanceof Bus ? x.pulse() : 0; }",
        Some("Bus"),
    ),
    (
        "function f(x: any) { while (x instanceof Bus) x.pulse(); }",
        Some("Bus"),
    ),
    (
        "function f(y: Base[]) { for (const x of y) { if (!(x instanceof Bus)) continue; x.pulse(); } }",
        Some("Bus"),
    ),
    (
        "function f(x: any) { if (x instanceof Bus) { while (made()) x.pulse(); x = 1; } }",
        Some("Bus"),
    ),
    (
        "function f(x: any) { if (x instanceof Base && x instanceof Bus) x.pulse(); }",
        Some("Bus"),
    ),
    (
        "function f(x: any) { if (x instanceof Bus) { const y = x; y.pulse(); } }",
        Some("Bus"),
    ),
    (
        "function f(x: any) { const y = x; if (y instanceof Bus) y.pulse(); }",
        Some("Bus"),
    ),
    (
        "function f(x: any) { if (x instanceof Bus) later(() => x.pulse()); }",
        Some("Bus"),
    ),
    (
        "try {} catch (x) { if (x instanceof Bus) x.pulse(); }",
        Some("Bus"),
    ),
    (
        "const x: unknown = made(); if (!(x instanceof Bus)) throw 0; x.pulse();",
        Some("Bus"),
    ),
    (
        "function f(x: any) { if (x instanceof Bus) {} else x.pulse(); }",
        None,
    ),
    (
        "function f(x: any) { if (x instanceof Bus) {} x.pulse(); }",
        None,
    ),
    (
        "function f(x: any) { if (made() || x instanceof Bus) x.pulse(); }",
        None,
    ),
    (
        "function f(x: any) { return x instanceof Bus ? 0 : x.pulse(); }",
        None,
    ),
    (
        "function f(x: any) { if (x instanceof Bus) { x = made(); x.pulse(); } }",
        None,
    ),
    (
        "function f(x: any) { if (x instanceof Bus) { [x] = [1]; x.pulse(); } }",
        None,
    ),
    (
        "function f(x: any) { if (x instanceof Bus) { while (made()) { x.pulse(); x = 1; } } }",
        None,
    ),
    (
        "function f(x: any) { if (x instanceof Bus) later(() => x.pulse()); x = 1; }",
        None,
    ),
    (
        "function f(x: any) { if (x instanceof Bus) { const g = (x: any) => x.pulse(); } }",
        None,
    ),
    (
        "function f(x: any) { if (x instanceof Bus) { function g() { x.pulse(); } } }",
        None,
    ),
    (
        "let x: any = made(); if (!(x instanceof Bus)) throw 0; x = made(); x.pulse();",
        None,
    ),
];

#[test]
fn a_checked_name_has_the_members_of_the_class_where_the_check_holds() {
    for (body, expected) in CHECKED_NAMES {
        assert_eq!(owners(body), Vec::from_iter(expected), "{body}");
    }
}

#[test]
fn a_checked_member_has_the_members_of_the_class_where_the_check_holds() {
    for (body, expected) in [
        (
            "if (this.bus instanceof Bus) this.bus.pulse();",
            Some("Bus"),
        ),
        (
            "if (this.bus instanceof Bus) this.bus!.pulse();",
            Some("Bus"),
        ),
        (
            "if (!(this.bus instanceof Bus)) return; this.bus.pulse();",
            Some("Bus"),
        ),
        (
            "if (this.bus instanceof Bus) { this.bus.pulse(); this.bus = made(); }",
            Some("Bus"),
        ),
        (
            "const x = this.bus; if (x instanceof Bus) x.pulse();",
            Some("Bus"),
        ),
        (
            "const { next } = this; if (this.next.bus instanceof Bus) this.next.bus.pulse();",
            Some("Bus"),
        ),
        (
            "if (this.bus instanceof Bus) { this.bus = made(); this.bus.pulse(); }",
            None,
        ),
        (
            "if (this.bus instanceof Bus) { this['bus'] = made(); this.bus.pulse(); }",
            None,
        ),
        (
            "if (this.bus instanceof Bus && (this.bus = made())) this.bus.pulse();",
            None,
        ),
        (
            "if (this.next.bus instanceof Bus) { this.next = made(); this.next.bus.pulse(); }",
            None,
        ),
        (
            "if (this.next.bus instanceof Bus) { this.next!.bus = made(); this.next.bus.pulse(); }",
            None,
        ),
        (
            "if (this.bus instanceof Bus) later(() => this.bus.pulse());",
            None,
        ),
        (
            "if (this.bus instanceof Bus) {} else this.bus.pulse();",
            None,
        ),
    ] {
        for written in [
            "any = new Bus()",
            "unknown = new Bus()",
            "Shape | Other = new Bus()",
        ] {
            let body =
                format!("class Later {{ bus: {written}; next: Later = this; run() {{ {body} }} }}");
            assert_eq!(owners(&body), Vec::from_iter(expected), "{body}");
        }
    }
    let joined = "class Later { bus: Bus & { a: number } = new Bus();
        run() { if (this.bus instanceof Rail) this.bus.pulse(); } }";
    assert_eq!(owners(joined), ["Bus"]);
}

#[test]
fn a_check_keeps_the_part_of_the_written_type_below_the_class() {
    for (written, class, expected) in [
        ("Shape | Other", "Bus", Some("Bus")),
        ("Shape | Other", "Base", Some("Base")),
        ("Shape", "Fits", Some("Fits")),
        ("Shape", "Untyped", Some("Shape")),
        ("Rail | Other", "Bus", Some("Rail")),
        ("Rail | Other", "Base", Some("Rail")),
        ("Base", "Bus", Some("Bus")),
        ("Bus", "Base", Some("Bus")),
        ("Bus | null", "Rail", Some("Rail")),
        ("object", "Bus", Some("Bus")),
        ("Near", "Bus", Some("Near")),
    ] {
        let body = format!("function f(x: {written}) {{ if (x instanceof {class}) x.pulse(); }}");
        assert_eq!(owners(&body), Vec::from_iter(expected), "{body}");
    }
}

#[test]
fn a_check_compares_the_members_of_types_that_do_not_extend_each_other() {
    let types = "class Small { pulse(): void {} } class Big { pulse(): void {} size(): void {} }
        interface BigShape { pulse(): void; size(): void }
        interface Store { pulse(): void; close?(): void }
        class Memory implements Store { pulse(): void {} }
        interface Closing { pulse(): void; close(): void }
        class MayClose { pulse(): void {} close?(): void }
        interface MayOpen { pulse(): void; close?(): void; open?(): void }
        class Closed { pulse(): void {} close(): void {} }
        class Disk implements Store { pulse(): void {} own(): void {} }
        class Locked { pulse(): void {} private key = 1 }
        class Key { pulse(): void {} #size: number = 1 }
        class Lock { pulse(): void {} #size: number = 1 }
        class Left extends Locked { pulse(): void {} }
        class Right extends Locked { pulse(): void {} }
        interface Box<T> { pulse(): T } class Pack<T> { pulse(): T { return made(); } }
        class Failure extends Error { pulse(): void {} }
        interface Handler { (): void; pulse(): void }
        interface Maker { new (): Small; pulse(): void }
        interface Named { pulse(): string } class Loose implements Named { pulse(): any {} }
        interface Count { pulse(): number } class Bare { pulse() {} }
        class Text { pulse(): string { return ''; } }
        interface Crate { pulse(): void } class Sack<T> { pulse(): void {} }
        interface Keyed { pulse(): void; [key: string]: unknown }
        class Reader { get pulse(): number { return 1; } }
        namespace Inner { interface Result { size: number; more: number }
            export interface Gives { pulse(): Result } }
        interface Result { size: number } class Takes { pulse(): Result { return made(); } }
        class Told { pulse(): void {} toString(): string { return ''; } }
        interface AnyShape { pulse(): any } class AnyClass { pulse(): any {} }
        interface Area { area(): number }
        class Circle { area() { return 1; } pulse(): void {} }\n";
    let checked = |name: &str, written: &str, class: &str| {
        format!("function f({name}: {written}) {{ if (x instanceof {class}) x.pulse(); }}")
    };
    for (body, expected) in [
        (checked("x", "Big", "Small"), "Big"),
        (checked("x", "BigShape", "Small"), "BigShape"),
        (checked("x", "Big", "Failure"), "Big"),
        (checked("x", "Big | Memory", "Small"), "Small"),
        (checked("x", "Big | Store", "Closed"), "Closed"),
        (checked("x", "Store", "Memory"), "Store"),
        (checked("x", "Store", "Disk"), "Disk"),
        (checked("x", "Closing", "MayClose"), "Closing"),
        (checked("x", "MayOpen", "Closed"), "Closed"),
        (checked("x", "| Store", "Memory"), "Store"),
        // A string is no value of the class.
        (checked("x", "Store | string", "Memory"), "Memory"),
        (checked("x", "Locked", "Small"), "Locked"),
        (checked("x", "Small", "Locked"), "Locked"),
        (checked("x", "Key", "Lock"), "Key"),
        (checked("x", "Left", "Right"), "Right"),
        // Each `T` is a type parameter of its own.
        (checked("x", "Box<string>", "Pack"), "Box"),
        (checked("x", "Crate", "Sack"), "Sack"),
        // Every value has a `toString`.
        (checked("x", "Store", "Told"), "Store"),
        (checked("x", "Crate", "Told"), "Told"),
        // The written type has no `pulse`, so the class is the only one that can have it.
        (checked("x", "Area", "Circle"), "Circle"),
        (checked("x", "Area | null", "Circle"), "Circle"),
        // `null` counts in strict mode only.
        (checked("x", "Store | null", "Memory"), "Store"),
        (checked("x?", "Store", "Memory"), "Store"),
        // A class has no value that can be called or constructed or that has every key.
        (checked("x", "Handler", "Small"), "Handler"),
        (checked("x", "Maker", "Small"), "Maker"),
        (checked("x", "Keyed", "Small"), "Keyed"),
        // The types of `pulse` differ, or the class states none.
        (checked("x", "Named", "Loose"), "Named"),
        (checked("x", "Count", "Bare"), "Count"),
        (checked("x", "Count", "Text"), "Count"),
        (checked("x", "Count", "Reader"), "Count"),
        (checked("x", "AnyShape", "AnyClass"), "AnyClass"),
    ] {
        assert_eq!(owners(&format!("{types}{body}")), [expected], "{body}");
    }
    let made = "class Later { bus = new Big();
        run() { if (this.bus instanceof Small) this.bus.pulse(); } }";
    assert_eq!(owners(&format!("{types}{made}")), ["Big"]);
    // The written type has the members of the class, so the class adds none.
    for (written, class) in [
        ("Big | Locked", "Small"),
        ("Store | MayOpen", "Told"),
        ("{ pulse(): void; size: number }", "Small"),
        ("Inner.Gives", "Takes"),
    ] {
        let body = checked("x", written, class);
        let found = owners(&format!("{types}{body}"));
        assert!(!found.contains(&class.to_owned()), "{body}");
    }
}

#[test]
fn an_asserted_value_has_the_members_of_the_written_class() {
    for body in [
        "function f(x: unknown) { (x as Bus).pulse(); }",
        "function f(x: unknown) { (<Bus>x).pulse(); }",
        "class Later { bus: unknown = new Bus(); run() { (this.bus as Bus).pulse(); } }",
        "class Later { bus: Shape | Other = new Bus(); run() { (<Bus>this.bus).pulse(); } }",
        "const x = new Bus() satisfies Shape; x.pulse();",
    ] {
        assert_eq!(owners(body), ["Bus"], "{body}");
    }
    let other = "function f(x: any) { if (x instanceof Bus) (x as Other).pulse(); }";
    assert_eq!(owners(other), ["Other"]);
}

#[test]
fn a_base_that_comes_or_goes_reaches_the_checked_names() {
    let main = "import { Bus } from './bus'; import { Rail } from './rail';
        class Other { pulse(): void {} }
        function f(x: Rail | Other) { if (x instanceof Bus) x.pulse(); }";
    let bus = "export class Bus { pulse(): void {} }";
    let apart = "import { Bus } from './bus'; export class Rail { pulse(): void {} }";
    let below = "import { Bus } from './bus'; export class Rail extends Bus { pulse(): void {} }";
    let mut previous = None;
    for (rail, expected) in [
        (apart, "rift://symbol/typescript/bus#Bus/pulse"),
        (below, "rift://symbol/typescript/rail#Rail/pulse"),
        (apart, "rift://symbol/typescript/bus#Bus/pulse"),
    ] {
        let sources = [("main.ts", main), ("bus.ts", bus), ("rail.ts", rail)];
        let parsed = super::parse_sources(&sources);
        let (result, replay) = super::compare_replayed(&sources, &parsed, previous.as_deref());
        previous = replay;
        let calls = result
            .occurrences
            .iter()
            .filter(|occurrence| occurrence.role == ReferenceRole::Call)
            .map(target)
            .collect::<Vec<_>>();
        assert_eq!(calls, [expected], "{rail}");
    }
}

#[test]
fn a_member_that_comes_or_goes_reaches_the_checked_names() {
    let main = "import { Memory } from './memory'; import { Store } from './store';
        function f(x: Store) { if (x instanceof Memory) x.pulse(); }";
    let memory = "export class Memory { pulse(): void {} }";
    let (store, class) = (
        "rift://symbol/typescript/store#Store/pulse",
        "rift://symbol/typescript/memory#Memory/pulse",
    );
    let mut previous = None;
    for (written, expected) in [
        ("export interface Store { pulse(): void }", class),
        (
            "export interface Store { pulse(): void; close?(): void }",
            store,
        ),
        ("export interface Store { pulse(): void }", class),
        ("export interface Store { pulse(): number }", store),
        ("export interface Store { pulse(): void }", class),
        ("export interface Store { pulse(): void; (): void }", store),
        (
            "export interface Store { pulse(): void; close(): void }",
            store,
        ),
    ] {
        let sources = [
            ("main.ts", main),
            ("memory.ts", memory),
            ("store.ts", written),
        ];
        let parsed = super::parse_sources(&sources);
        let (result, replay) = super::compare_replayed(&sources, &parsed, previous.as_deref());
        previous = replay;
        let calls = result
            .occurrences
            .iter()
            .filter(|occurrence| occurrence.role == ReferenceRole::Call)
            .map(target)
            .collect::<Vec<_>>();
        assert_eq!(calls, [expected], "{written}");
    }
}

#[test]
fn a_check_leaves_the_members_that_every_value_has_to_the_written_type() {
    for (more, expected) in [("", true), ("; more(): void", false)] {
        let source = format!(
            "interface Area {{ area(): number{more} }}
            class Round {{ area(): number {{ return 1; }} toString(): string {{ return ''; }} }}
            function f(x: Area) {{ if (x instanceof Round) x.toString(); }}"
        );
        let result = resolution("typescript", &[("main.ts", &source)], &[]);
        let is_found = result.occurrences.iter().any(|occurrence| {
            occurrence.role == ReferenceRole::Call
                && target(occurrence).ends_with("#Round/toString")
        });
        assert_eq!(is_found, expected, "{source}");
    }
}

#[test]
fn a_check_finds_the_constructed_class_when_the_written_type_does_not_settle_it() {
    for written in [
        "Shape | Other",
        "string | Other",
        "'none' | Shape",
        "Shape | Other | null",
        "{ pulse(): void }",
        "Shape & Other",
    ] {
        for class in ["Rail", "Bus"] {
            let used = format!("if (this.bus instanceof {class}) this.bus.pulse();");
            let copied = format!("const x = this.bus; if (x instanceof {class}) x.pulse();");
            for fields in [
                format!("bus: {written} = new Rail(); run() {{ {used} }}"),
                format!("bus: {written} = new Rail(); run() {{ {copied} }}"),
                format!(
                    "bus: {written}; constructor() {{ this.bus = new Rail(); }} run() {{ {used} }}"
                ),
            ] {
                let body = format!("class Later {{ {fields} }}");
                assert_eq!(owners(&body), [class], "{body}");
            }
        }
    }
    // The second check keeps the class that the first one found.
    let twice = "class Later { bus: Shape | Other = new Rail();
        run() { if (this.bus instanceof Rail && this.bus instanceof Bus) this.bus.pulse(); } }";
    assert_eq!(owners(twice), ["Rail"]);
}

#[test]
fn a_check_compares_the_declarations_that_the_types_of_members_name() {
    let main = "import { Memory } from './memory'; import { Store } from './inner/store';
        function f(x: Store) { if (x instanceof Memory) x.pulse(1); }";
    let results = "export interface Result { size: number }";
    let others = "export interface Result { size: number; more: number }";
    let (store, class) = (
        "rift://symbol/typescript/inner/store#Store/pulse",
        "rift://symbol/typescript/memory#Memory/pulse",
    );
    let shared = "Promise<Result>";
    let mut previous = None;
    for (first, written, expected) in [
        ("import { Result } from '../result';", shared, class),
        ("import { Result } from './result';", shared, store),
        ("import { Result } from '../result';", shared, class),
        (
            "interface Result { size: number; more: number }",
            shared,
            store,
        ),
        ("import { Result } from 'elsewhere';", shared, store),
        (
            "import { Result } from '../result'; interface Promise<T> { value: T }",
            shared,
            store,
        ),
        ("const limit = 1;", "typeof limit", store),
        ("", "import('./result').Result", store),
        (
            "import { Result } from './result';",
            "1 extends 1 ? Result : never",
            store,
        ),
    ] {
        let memory = format!(
            "import {{ Result }} from './result'; const limit = '';
            export class Memory {{ pulse(size: number): {written} {{ throw size; }} }}"
        );
        let source = format!("{first} export interface Store {{ pulse(size: number): {written} }}");
        let sources = [
            ("main.ts", main),
            ("memory.ts", memory.as_str()),
            ("result.ts", results),
            ("inner/result.ts", others),
            ("inner/store.ts", source.as_str()),
        ];
        let parsed = super::parse_sources(&sources);
        let (result, replay) = super::compare_replayed(&sources, &parsed, previous.as_deref());
        previous = replay;
        let calls = result
            .occurrences
            .iter()
            .filter(|occurrence| occurrence.role == ReferenceRole::Call)
            .map(target)
            .collect::<Vec<_>>();
        assert_eq!(calls, [expected], "{first} {written}");
    }
}

#[test]
fn a_check_at_the_top_level_holds_to_the_end_of_an_edited_file() {
    let value = "const x: unknown = made();\n";
    let check = "if (!(x instanceof Bus)) throw 0;\n";
    let edits: [([&str; 3], &[&str]); 6] = [
        (["", check, ""], &[]),
        (["", check, "x.pulse();"], &["Bus"]),
        (
            ["", check, "made();\nx.pulse();\nx.pulse();\n"],
            &["Bus", "Bus"],
        ),
        (["made();\n", check, "x.pulse();\n"], &["Bus"]),
        (["x.pulse();\n", check, ""], &[]),
        (["", "", "x.pulse();\n"], &[]),
    ];
    let mut previous = None;
    for (behind, expected) in edits {
        let source = format!("{CLASSES}{value}{}", behind.concat());
        let sources = [("main.ts", source.as_str())];
        let parsed = super::parse_sources(&sources);
        let (result, replay) = super::compare_replayed(&sources, &parsed, previous.as_deref());
        previous = replay;
        assert_eq!(owners_in(&result, &source), expected, "{behind:?}");
    }
    let later = "const y: any = made(); if (!(y instanceof Bus)) throw 1; y.pulse();
        const g = () => y.pulse(); function h() { y.pulse(); }";
    assert_eq!(owners(later), ["Bus", "Bus"]);
}

#[test]
fn plain_declaration_parameters_narrow_only_where_the_check_holds() {
    for (language, extension) in [("javascript", "js"), ("typescript", "ts")] {
        let source = "class Failure { report() {} }
            function branch(error) { if (error instanceof Failure) error.report(); else error.report(); error.report(); }
            function early(error) { if (!(error instanceof Failure)) return; error.report(); }
            function and(error) { error instanceof Failure && error.report(); }
            class Handler { handle(error) { if (error instanceof Failure) error.report(); } }
            function replaced(error) { if (error instanceof Failure) { error = 0; error.report(); } }
            function outside(error) { if (error instanceof Failure) {} error.report(); }
            take(error => { if (error instanceof Failure) error.report(); });
            take(function named(error) { if (error instanceof Failure) error.report(); });
            const callback = error => { if (error instanceof Failure) error.report(); };
            const object = { handle(error) { if (error instanceof Failure) error.report(); } };
            function defaulted(error = 1) { if (error instanceof Failure) error.report(); }
            function around() { take(error => { if (error instanceof Failure) error.report(); });
                return { handle(error) { if (error instanceof Failure) error.report(); } }; }";
        let path = format!("main.{extension}");
        let result = resolution(
            language,
            &[(&path, source)],
            &[(
                "tsconfig.json",
                r#"{"compilerOptions":{"noImplicitAny":true}}"#,
            )],
        );
        let found = super::calls(&result, &path)
            .filter(|edge| target(edge).ends_with("#Failure/report"))
            .map(|edge| edge.edge_from.as_ref().expect("caller").to_string())
            .collect::<Vec<_>>();
        assert_eq!(found.len(), 4, "{language}: {found:?}");
        for (from, owner) in found
            .iter()
            .zip(["#branch", "#early", "#and", "#Handler/handle"])
        {
            assert!(from.ends_with(owner), "{from}");
        }
    }
}

#[test]
fn documented_parameters_keep_their_types_after_edits() {
    let mut previous: Option<std::sync::Arc<crate::static_resolution::StaticReplay>> = None;
    for (comment, check, expected) in [
        ("", "if (error instanceof Failure) error.report();", 1),
        (
            "/** @param {number} error */",
            "if (error instanceof Failure) error.report();",
            0,
        ),
        (
            "/** @param {Array.<number>} error */",
            "if (error instanceof Failure) error.report();",
            0,
        ),
        (
            "/** @type {(error: number) => void} */",
            "if (error instanceof Failure) error.report();",
            0,
        ),
        (
            "/** @param {{ other: number }} error */",
            "if (error instanceof Failure) error.report();",
            0,
        ),
        (
            "",
            "if (!(error instanceof Failure)) return; error.report();",
            1,
        ),
        ("", "if (error instanceof Failure) {} error.report();", 0),
    ] {
        let source = format!(
            "import {{ Failure }} from './failure.js'; {comment}
export function handle(error) {{ {check} }}"
        );
        let sources = [
            ("failure.js", "export class Failure { report() {} }"),
            ("main.js", source.as_str()),
        ];
        let parsed = super::parse_sources(&sources);
        let mut cold = super::resolution_from_parsed(
            "javascript",
            &sources,
            &[],
            &parsed,
            &super::resolve_unshared,
        );
        let mut warm = super::resolution_from_parsed(
            "javascript",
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
        let found = super::calls(&warm, "main.js")
            .filter(|edge| target(edge).ends_with("#Failure/report"))
            .count();
        assert_eq!(found, expected, "{comment} {check}");
    }
}
