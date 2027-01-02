//! Written type arguments override constraints at member uses.
use super::{calls, resolution, target};

const CLASSES: &str = "export class Base { go() {} }\n\
    export class One extends Base { go() {} }\n\
    export class Two extends Base { go() {} }\n\
    export class Bag<T extends Base> { constructor(public item: T) {} inside() { this.item.go(); } }\n\
    export class Outer<T extends Base> { inner: Bag<T>; }";

#[test]
fn written_receiver_arguments_reach_members_through_optional_access() {
    for expression in ["bag.item.go()", "bag?.item?.go()", "(bag!.item).go()"] {
        let source = format!(
            "import {{ Bag, One }} from './k'; export function use(bag: Bag<One>) {{ {expression}; }}"
        );
        let result = resolution("typescript", &[("k.ts", CLASSES), ("use.ts", &source)], &[]);
        let found = calls(&result, "use.ts").map(target).collect::<Vec<_>>();
        assert_eq!(found, ["rift://symbol/typescript/k#One/go"], "{expression}");
        let inside = calls(&result, "k.ts").map(target).collect::<Vec<_>>();
        assert!(inside.contains(&"rift://symbol/typescript/k#Base/go"));
    }
}

#[test]
fn generic_receiver_argument_edits_equal_cold_answers() {
    use super::{parse_sources, resolution_from_parsed, resolve_unshared};
    let mut previous: Option<std::sync::Arc<crate::static_resolution::StaticReplay>> = None;
    for kind in ["One", "Two", "One"] {
        let source = format!(
            "import {{ Outer, One, Two }} from './k'; export function use(bag: Outer<{kind}>) {{ bag.inner.item.go(); }}"
        );
        let sources = [("k.ts", CLASSES), ("use.ts", source.as_str())];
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
        let found = calls(&warm, "use.ts").map(target).collect::<Vec<_>>();
        assert_eq!(found, [format!("rift://symbol/typescript/k#{kind}/go")]);
    }
}

const FUNCTIONS: &str = "export declare function pick<T extends Base>(): T;\n\
    export class List<T extends Base> { constructor(public items: T[]) {} }";

#[test]
fn written_call_arguments_and_array_callbacks_use_instantiated_types_after_edits() {
    use super::{parse_sources, resolution_from_parsed, resolve_unshared};
    let classes = format!("{CLASSES}\n{FUNCTIONS}");
    let mut previous: Option<std::sync::Arc<crate::static_resolution::StaticReplay>> = None;
    for kind in ["One", "Two", "One"] {
        let source = format!(
            "import {{ pick, List, One, Two }} from './k';\n\
            export function use(list: List<{kind}>) {{ const made = pick<{kind}>(); made.go();\n\
            pick<{kind}>().go(); list.items.forEach(item => item.go()); }}"
        );
        let sources = [("k.ts", classes.as_str()), ("use.ts", source.as_str())];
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
        let found = calls(&warm, "use.ts")
            .map(target)
            .filter(|target| target.ends_with("/go"))
            .collect::<Vec<_>>();
        assert_eq!(
            found,
            vec![format!("rift://symbol/typescript/k#{kind}/go"); 3]
        );
    }
}

#[test]
fn unproven_rest_inference_keeps_the_existing_bound_call_answer() {
    let classes =
        format!("{CLASSES}\nexport declare function from<T extends Base>(...values: T[]): T;");
    let result = resolution(
        "typescript",
        &[
            ("k.ts", &classes),
            (
                "use.ts",
                "import { from, Base, One } from './k'; export function use(base: Base, one: One) { const made = from(base, one); made.go(); }",
            ),
        ],
        &[],
    );
    let found = calls(&result, "use.ts")
        .map(target)
        .filter(|target| target.ends_with("/go"))
        .collect::<Vec<_>>();
    assert_eq!(found, ["rift://symbol/typescript/k#Base/go"]);
}

#[test]
fn a_call_without_value_arguments_keeps_its_constraint_or_written_default() {
    let classes = format!(
        "{CLASSES}\n{FUNCTIONS}\nexport declare function defaulted<T extends Base = One>(): T;\n\
        export declare function boxed<T extends Bag<Base> = Bag<One>>(): T;"
    );
    let result = resolution(
        "typescript",
        &[
            ("k.ts", &classes),
            (
                "use.ts",
                "import { pick, defaulted, boxed } from './k'; export function use() { const base = pick(); base.go(); const one = defaulted(); one.go(); const bag = boxed(); bag.item.go(); }",
            ),
        ],
        &[],
    );
    let found = calls(&result, "use.ts")
        .map(target)
        .filter(|target| target.ends_with("/go"))
        .collect::<Vec<_>>();
    assert_eq!(
        found,
        [
            "rift://symbol/typescript/k#Base/go",
            "rift://symbol/typescript/k#One/go",
            "rift://symbol/typescript/k#One/go"
        ]
    );
}

#[test]
fn a_single_bare_parameter_proves_its_argument_after_an_edit() {
    use super::{parse_sources, resolution_from_parsed, resolve_unshared};
    let classes =
        format!("{CLASSES}\nexport declare function identity<T extends Base>(value: T): T;");
    let mut previous: Option<std::sync::Arc<crate::static_resolution::StaticReplay>> = None;
    for kind in ["Base", "One", "Two", "Base"] {
        let source = format!(
            "import {{ identity, Base, One, Two }} from './k'; export function use(value: {kind}) {{ const result = identity(value); result.go(); }}"
        );
        let sources = [("k.ts", classes.as_str()), ("use.ts", source.as_str())];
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
        let found = calls(&warm, "use.ts")
            .map(target)
            .filter(|target| target.ends_with("/go"))
            .collect::<Vec<_>>();
        assert_eq!(found, [format!("rift://symbol/typescript/k#{kind}/go")]);
    }
}

#[test]
fn construct_signatures_and_competing_arguments_keep_the_common_class_after_edits() {
    use super::{parse_sources, resolution_from_parsed, resolve_unshared};
    let classes = format!(
        "{CLASSES}\nexport declare function choose<T extends Base>(kind: new () => T): T;\nexport declare function compete<T extends Base>(left: T, right: T): T;"
    );
    let mut previous: Option<std::sync::Arc<crate::static_resolution::StaticReplay>> = None;
    for kind in ["Base", "One", "Two", "Base"] {
        let source = format!(
            "import {{ choose, compete, Base, One, Two }} from './k'; export function use(base: Base, value: {kind}) {{ const picked = choose({kind}); picked.go(); choose({kind}).go(); const common = compete(base, value); common.go(); compete(base, value).go(); const same = compete(value, value); same.go(); }}"
        );
        let sources = [("k.ts", classes.as_str()), ("use.ts", source.as_str())];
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
        let found = calls(&warm, "use.ts")
            .map(target)
            .filter(|target| target.ends_with("/go"))
            .collect::<Vec<_>>();
        assert_eq!(
            found,
            [
                format!("rift://symbol/typescript/k#{kind}/go"),
                format!("rift://symbol/typescript/k#{kind}/go"),
                "rift://symbol/typescript/k#Base/go".to_owned(),
                "rift://symbol/typescript/k#Base/go".to_owned(),
                format!("rift://symbol/typescript/k#{kind}/go")
            ]
        );
    }
}

#[test]
fn generic_bases_substitute_in_the_declaring_file_after_argument_edits() {
    use super::{parse_sources, resolution_from_parsed, resolve_unshared};
    let classes = format!(
        "{CLASSES}\nexport class Pair<A extends Base, B extends Base> {{ first: A; second: B; }}"
    );
    let bases = "import { Bag, Base, One, Pair } from './k'; export class Child<X extends Base> extends Bag<X> {} export class Fixed extends Bag<One> {} export class Swap<X extends Base, Y extends Base> extends Pair<Y, X> {}";
    let mut previous: Option<std::sync::Arc<crate::static_resolution::StaticReplay>> = None;
    for kind in ["One", "Two", "One"] {
        let source = format!(
            "import {{ One, Two }} from './k'; import {{ Child, Fixed, Swap }} from './bases'; export function use(child: Child<{kind}>, fixed: Fixed, pair: Swap<One, {kind}>) {{ child.item.go(); fixed.item.go(); pair.first.go(); pair.second.go(); }}"
        );
        let sources = [
            ("k.ts", classes.as_str()),
            ("bases.ts", bases),
            ("use.ts", source.as_str()),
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
        let found = calls(&warm, "use.ts")
            .map(target)
            .filter(|target| target.ends_with("/go"))
            .collect::<Vec<_>>();
        assert_eq!(
            found,
            [
                format!("rift://symbol/typescript/k#{kind}/go"),
                "rift://symbol/typescript/k#One/go".to_owned(),
                format!("rift://symbol/typescript/k#{kind}/go"),
                "rift://symbol/typescript/k#One/go".to_owned()
            ]
        );
    }
}

#[test]
fn aliases_and_array_call_results_keep_written_arguments_after_edits() {
    use super::{parse_sources, resolution_from_parsed, resolve_unshared};
    let classes = format!(
        "{CLASSES}\nexport declare function array<T extends Base>(): T[]; export type Alias<T extends Base> = Bag<T>; export class Reader<T extends Base> {{ get(): T {{ throw 0; }} }}"
    );
    let mut previous: Option<std::sync::Arc<crate::static_resolution::StaticReplay>> = None;
    for kind in ["One", "Two", "One"] {
        let source = format!(
            "import {{ Bag, One, Two, Alias, Reader, array }} from './k'; export function use(bag: Alias<{kind}>, reader: Reader<{kind}>) {{ const copy = bag; const item = copy.item; item.go(); (bag as Bag<{kind}>).item.go(); array<{kind}>().forEach(item => item.go()); const items = array<{kind}>(); items[0].go(); reader.get().go(); }}"
        );
        let sources = [("k.ts", classes.as_str()), ("use.ts", source.as_str())];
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
        let found = calls(&warm, "use.ts")
            .map(target)
            .filter(|target| target.ends_with("/go"))
            .collect::<Vec<_>>();
        assert_eq!(
            found,
            vec![format!("rift://symbol/typescript/k#{kind}/go"); 5]
        );
    }
}

/// The type arguments of a local name and of a call are read in their own file alone.
#[test]
fn edited_type_arguments_in_a_body_equal_cold_answers() {
    use super::{parse_sources, resolution_from_parsed, resolve_unshared};
    let classes = format!("{CLASSES}\n{FUNCTIONS}");
    let reader = "import { made } from './shared'; made().item.go();";
    let mut previous: Option<std::sync::Arc<crate::static_resolution::StaticReplay>> = None;
    for kind in ["One", "Two", "One"] {
        let shared = format!(
            "import {{ pick, Bag, One, Two }} from './k'; export function made(): Bag<One> {{ const held: Bag<{kind}> = pick(); held.item.go(); const built = new Bag<{kind}>(pick()); built.item.go(); pick<{kind}>().go(); return new Bag<One>(pick()); }}"
        );
        let sources = [
            ("k.ts", classes.as_str()),
            ("shared.ts", shared.as_str()),
            ("use.ts", reader),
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
        for (path, expected) in [("shared.ts", vec![kind; 3]), ("use.ts", vec!["One"])] {
            let expected = expected
                .into_iter()
                .map(|kind| format!("rift://symbol/typescript/k#{kind}/go"))
                .collect::<Vec<_>>();
            let found = calls(&warm, path)
                .map(target)
                .filter(|target| target.ends_with("/go"))
                .collect::<Vec<_>>();
            assert_eq!(found, expected, "{path}");
        }
    }
}

/// An argument behind a function and the arguments of an asserted type reach other files.
#[test]
fn edited_arguments_of_an_exported_value_equal_cold_answers_in_other_files() {
    use super::{parse_sources, resolution_from_parsed, resolve_unshared};
    let classes = format!(
        "{CLASSES}\nexport type Run = () => number; export type Same<T extends Base> = T;\n\
        export declare function pair<T extends Base>(run: Run, item?: T): T;"
    );
    let reader = "import { box, same } from './shared'; box.go(); same.go();";
    let mut previous: Option<std::sync::Arc<crate::static_resolution::StaticReplay>> = None;
    for (item, kind) in [("", "Base"), (", one", "One"), ("", "Base")] {
        let shared = format!(
            "import {{ pair, Base, One, Two, Same }} from './k'; declare const one: One;\n\
            export const same = one as Base as Same<Two>; export const box = pair(() => 1{item});"
        );
        let sources = [
            ("k.ts", classes.as_str()),
            ("shared.ts", shared.as_str()),
            ("use.ts", reader),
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
        let found = calls(&warm, "use.ts").map(target).collect::<Vec<_>>();
        let expected = [kind, "Two"].map(|kind| format!("rift://symbol/typescript/k#{kind}/go"));
        assert_eq!(found, expected);
    }
}

#[test]
fn checks_and_arguments_without_one_class_keep_the_answers_of_the_constraint() {
    let source = "import { Bag, Base, One } from './k'; class Plain extends Base {} class Other extends Base {}\n\
        class Sub extends Bag<One> { extra() {} }\n\
        export function use(bag: Bag<One>, either: Bag<Plain | Other>) {\n\
        if (bag instanceof Sub) { bag.extra(); } either.item.go(); }";
    let result = resolution("typescript", &[("k.ts", CLASSES), ("use.ts", source)], &[]);
    let found = calls(&result, "use.ts").map(target).collect::<Vec<_>>();
    assert_eq!(
        found,
        [
            "rift://symbol/typescript/use#Sub/extra",
            "rift://symbol/typescript/k#Base/go"
        ]
    );
}

#[test]
fn a_parameter_that_holds_the_type_in_another_form_proves_no_argument() {
    let classes = format!(
        "{CLASSES}\nexport declare function other<T extends Base>(items: T[], value: T): T;\n\
        export declare function fill<T extends Base>(bag: Bag<T>, value: T): T;"
    );
    let source = "import { other, fill, Bag, Base } from './k';\n\
        class Wide extends Base { wide = 1; go() {} }\n\
        export function use(items: Base[], bag: Bag<Base>, one: Wide) {\n\
        const first = other(items, one); first.go(); const second = fill(bag, one); second.go(); }";
    let result = resolution("typescript", &[("k.ts", &classes), ("use.ts", source)], &[]);
    let found = calls(&result, "use.ts")
        .map(target)
        .filter(|target| target.ends_with("/go"))
        .collect::<Vec<_>>();
    assert_eq!(found, ["rift://symbol/typescript/k#Base/go"; 2]);
}

#[test]
fn generic_method_result_substitution_survives_argument_edits() {
    use super::{parse_sources, resolution_from_parsed, resolve_unshared};
    let classes = "export class One { go() {} } export class Two { go() {} }
        export class Box<T> { constructor(private value: T) {} get(): T { return this.value; } }";
    let mut previous: Option<std::sync::Arc<crate::static_resolution::StaticReplay>> = None;
    for kind in ["One", "Two", "One"] {
        let source = format!(
            "import {{ Box, One, Two }} from './k';
            export function use(box: Box<{kind}>) {{ box.get().go(); }}"
        );
        let sources = [("k.ts", classes), ("use.ts", source.as_str())];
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
        let mut found = calls(&warm, "use.ts").map(target).collect::<Vec<_>>();
        found.sort_unstable();
        let mut expected = vec![
            "rift://symbol/typescript/k#Box/get".to_owned(),
            format!("rift://symbol/typescript/k#{kind}/go"),
        ];
        expected.sort_unstable();
        assert_eq!(found, expected);
    }
}

#[test]
fn a_single_constructed_identity_argument_keeps_its_class_after_edits() {
    use super::{parse_sources, resolution_from_parsed, resolve_unshared};
    let classes = "export class One { one = 1; go() {} } export class Two { two = 2; go() {} }
        export function id<T>(value: T): T { return value; }";
    let mut previous: Option<std::sync::Arc<crate::static_resolution::StaticReplay>> = None;
    for kind in ["One", "Two", "One"] {
        let source = format!(
            "import {{ id, One, Two }} from './k';
            export function use() {{ id(new {kind}()).go(); }}"
        );
        let sources = [("k.ts", classes), ("use.ts", source.as_str())];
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
        let found = calls(&warm, "use.ts").map(target).collect::<Vec<_>>();
        assert!(
            found.contains(&format!("rift://symbol/typescript/k#{kind}/go").as_str()),
            "{found:?}"
        );
        assert!(
            found.contains(&"rift://symbol/typescript/k#id"),
            "{found:?}"
        );
    }
}

#[test]
fn constructed_arguments_do_not_guess_competing_or_constrained_types() {
    let source = "class Base { base = 0; go() {} } class One { one = 1; go() {} } class Two { two = 2; go() {} }
        declare function pair<T>(left: T, right: T): T;
        declare function constrained<T extends Base>(value: T): T;
        declare function unknown<T>(): T;
        export function use() { pair(new One(), new Two()).go();
            constrained(new One()).go(); unknown().go(); }";
    let result = resolution("typescript", &[("main.ts", source)], &[]);
    let found = calls(&result, "main.ts").map(target).collect::<Vec<_>>();
    assert!(
        found.iter().all(|target| !target.ends_with("/go")),
        "{found:?}"
    );
}

#[test]
fn written_constructed_arguments_keep_existing_constrained_inference() {
    let source = "class Base { go() {} } class One { run() {} }
        class Box<T> extends Base { constructor(private value: T) { super(); } go() {} }
        function id<T extends Base>(value: T): T { return value; }
        export function use(value: One) { id(new Box<One>(value)).go(); }";
    let result = resolution("typescript", &[("main.ts", source)], &[]);
    let found = calls(&result, "main.ts").map(target).collect::<Vec<_>>();
    assert!(
        found.contains(&"rift://symbol/typescript/main#Box/go"),
        "{found:?}"
    );
}

#[test]
fn constructor_arguments_infer_member_types_after_body_edits() {
    use super::{parse_sources, resolution_from_parsed, resolve_unshared};
    let mut previous: Option<std::sync::Arc<crate::static_resolution::StaticReplay>> = None;
    for kind in ["One", "Base", "Two", "One"] {
        let source = format!(
            "import {{ Bag, Base, One, Two }} from './k';
            export function use() {{ const bag = new Bag(new {kind}()); bag.item.go(); }}"
        );
        let sources = [("k.ts", CLASSES), ("use.ts", source.as_str())];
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
        let found = calls(&warm, "use.ts")
            .map(target)
            .filter(|target| target.ends_with("/go"))
            .collect::<Vec<_>>();
        assert_eq!(found, [format!("rift://symbol/typescript/k#{kind}/go")]);
    }
}

#[test]
fn constructor_edits_in_the_declaring_file_equal_cold_answers() {
    use super::{parse_sources, resolution_from_parsed, resolve_unshared};
    let using = "import { Bag, One } from './k';
        export function use() { const bag = new Bag(new One()); bag.item.go(); }";
    let mut previous: Option<std::sync::Arc<crate::static_resolution::StaticReplay>> = None;
    // The constraint, the type of the parameter, what `Middle` extends, and the called class.
    // The using file names neither `Middle` nor the constraint.
    for (constraint, parameter, middle, expected) in [
        ("Base", "T", "Base", Some("One")),
        ("Base", "T[]", "Base", None),
        ("Base", "T", "Base", Some("One")),
        ("Other", "T", "Base", None),
        ("Base", "T", "Base", Some("One")),
        ("Base", "T", "Other", None),
        ("Base", "T", "Base", Some("One")),
    ] {
        let declaring = format!(
            "export class Base {{ go() {{}} required() {{}} }}
            export class Other {{ go() {{}} different() {{}} }}
            export class Middle extends {middle} {{}}
            export class One extends Middle {{ go() {{}} }}
            export class Bag<T extends {constraint}> {{
                item: T; constructor(value: {parameter}) {{}}
            }}"
        );
        let sources = [("k.ts", declaring.as_str()), ("use.ts", using)];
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
        let found = calls(&warm, "use.ts")
            .map(target)
            .filter(|target| target.ends_with("/go"))
            .collect::<Vec<_>>();
        assert_eq!(
            found,
            expected
                .map(|name| format!("rift://symbol/typescript/k#{name}/go"))
                .into_iter()
                .collect::<Vec<_>>(),
            "{constraint} {parameter} {middle}"
        );
    }
}

#[test]
fn uncertain_constructor_arguments_do_not_call_the_constraint() {
    let source = "class Base { go() {} }
        class One extends Base { go() {} }
        class Two extends Base { go() {} }
        class Pair<T extends Base> { item: T; constructor(left: T, right: T) {} }
        class Wrapped<T extends Base> { item: T; constructor(values: T[]) {} }
        class Invalid<T extends Base> { item: T; constructor(value: T) {} }
        class Other { different() {} }
        export function pair() { const bag = new Pair(new One(), new Two()); bag.item.go(); }
        export function wrapped(values: One[]) { const bag = new Wrapped(values); bag.item.go(); }
        export function invalid() { const bag = new Invalid(new Other()); bag.item.go(); }";
    let result = resolution("typescript", &[("main.ts", source)], &[]);
    let found = calls(&result, "main.ts")
        .map(target)
        .filter(|target| target.ends_with("/go"))
        .collect::<Vec<_>>();
    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn written_constructor_arguments_and_plain_instances_keep_their_answers() {
    let source = format!("{CLASSES}
        export function written() {{ const bag = new Bag<Base>(new One()); bag.item.go(); }}
        export function plain() {{ const one = new One(); one.go(); }}
        export function same() {{ const one: One = new One(); const bag = new Bag(one); bag.item.go(); }}");
    let result = resolution("typescript", &[("main.ts", &source)], &[]);
    let found = calls(&result, "main.ts")
        .map(target)
        .filter(|target| target.ends_with("/go"))
        .collect::<Vec<_>>();
    // Bag.inside keeps the constraint, then written, plain and inferred receivers.
    assert_eq!(
        found,
        [
            "rift://symbol/typescript/main#Base/go",
            "rift://symbol/typescript/main#Base/go",
            "rift://symbol/typescript/main#One/go",
            "rift://symbol/typescript/main#One/go"
        ]
    );
}

#[test]
fn constructor_constraints_use_public_members_and_skip_unrelated_defaults() {
    for (declaration, expected) in [
        ("class Item { go() {} value: number; }", Some("Item")),
        ("class Item { go() {} value: string; }", None),
        ("class Item { go() {} }", None),
        ("class Item extends Missing { go() {} }", Some("Base")),
    ] {
        let source = format!(
            "class Base {{ go() {{}} value: number; }}
            {declaration}
            class Box<T extends Base> {{ constructor(public item: T, flag = false) {{}} }}
            export function use() {{ const box = new Box(new Item(), true); box.item.go(); }}"
        );
        let answer = resolution("typescript", &[("main.ts", &source)], &[]);
        let found = calls(&answer, "main.ts")
            .map(target)
            .filter(|site| site.ends_with("/go"))
            .collect::<Vec<_>>();
        assert_eq!(
            found,
            expected
                .map(|name| format!("rift://symbol/typescript/main#{name}/go"))
                .into_iter()
                .collect::<Vec<_>>(),
            "{declaration}"
        );
    }
}
