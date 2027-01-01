//! Type edges and the references at the same written names.

use super::whole_pass_tests::{context, indexed};
use super::{EdgeKind, StoredOccurrence};

fn records(files: &[(&str, &str)]) -> Vec<StoredOccurrence> {
    let (index, _root) = indexed(files);
    index.occurrence_records(&context()).expect("occurrences")
}

fn has(rows: &[StoredOccurrence], from: &str, kind: EdgeKind, to: &str) -> bool {
    rows.iter().any(|row| {
        row.kinds.contains(&kind)
            && row
                .owner
                .as_ref()
                .is_some_and(|owner| owner.symbol.as_str().ends_with(from))
            && row.target.symbol.as_str().ends_with(to)
    })
}

fn reference_only(rows: &[StoredOccurrence], from: &str, to: &str) {
    assert!(
        !has(rows, from, EdgeKind::HasType, to),
        "{from} hasType {to}"
    );
    assert!(
        has(rows, from, EdgeKind::References, to),
        "{from} references {to}"
    );
}

#[test]
fn rust_impl_names_keep_references_and_method_edges() {
    let rows = records(&[
        (
            "Cargo.toml",
            "[package]\nname = \"example\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (
            "src/lib.rs",
            r#"pub struct Item;
pub trait Read { fn read(&self); }
impl Read for Item { fn read(&self) { self.run(); } }
impl Item { pub fn run(&self) {} }
pub struct List<T>(pub T);
impl List<Item> { pub fn first(&self) -> &Item { &self.0 } }
pub struct Link { pub next: Option<Box<Link>> }
pub struct Chain(pub Option<Box<Chain>>);
impl Chain {}
impl Link { pub fn end() -> Link { Link { next: None } } }
#[cfg(test)]
mod tests {
    struct Local;
    impl Local { fn run(&self) {} }
}
#[path = "common.rs"]
pub mod left;
#[path = "common.rs"]
pub mod right;
"#,
        ),
        (
            "src/common.rs",
            "pub struct Shared; impl Shared { pub fn run(&self) {} }",
        ),
    ]);
    for name in [
        "#Item",
        "#List",
        "/tests#Local",
        "/left#Shared",
        "/right#Shared",
    ] {
        reference_only(&rows, name, name);
    }
    for (from, kind, to) in [
        ("#Item", EdgeKind::Implements, "#Read"),
        ("#Item/read", EdgeKind::Overrides, "#Read/read"),
        ("#Item/read", EdgeKind::Calls, "#Item/run"),
        ("#Item", EdgeKind::Contains, "#Item/run"),
        ("#List", EdgeKind::HasType, "#Item"),
        ("#List/first", EdgeKind::HasType, "#Item"),
        ("#Chain", EdgeKind::HasType, "#Chain"),
        ("#Link/next", EdgeKind::HasType, "#Link"),
        ("#Link/end", EdgeKind::HasType, "#Link"),
    ] {
        assert!(has(&rows, from, kind, to), "{from} {kind:?} {to}");
    }
}

#[test]
fn typescript_argument_casts_leave_the_signature_and_initializer_types() {
    let rows = records(&[(
        "main.ts",
        r"
export class Input {}
export class Result {}
export class Kept {}
export class Cast {}
export class Inner {}
export class Wrapped<T> { value!: T }
function send(x: unknown) {}
export function run(value: Input): Result {
    const held = value as Kept;
    send(value as Wrapped<Wrapped<Inner>>);
    send(<Cast>value);
    return new Result();
}
",
    )]);
    for target in ["#Wrapped", "#Inner", "#Cast"] {
        reference_only(&rows, "#run", target);
    }
    for target in ["#Input", "#Result"] {
        assert!(has(&rows, "#run", EdgeKind::HasType, target), "{target}");
    }
    assert!(has(&rows, "#run/held", EdgeKind::HasType, "#Kept"));
    assert!(has(&rows, "#run", EdgeKind::Calls, "#send"));
}

#[test]
fn javascript_argument_casts_leave_documented_types() {
    let rows = records(&[(
        "main.mjs",
        r"
export class Result {}
export class Cast {}
export class Stored {}
function send(x) {}
/** @returns {Result} */
export function run(value) {
    const held = /** @type {Stored} */ (value);
    send(/** @type {Cast} */ (value));
    return new Result();
}
",
    )]);
    reference_only(&rows, "#run", "#Cast");
    assert!(has(&rows, "#run/held", EdgeKind::HasType, "#Stored"));
    assert!(has(&rows, "#run", EdgeKind::HasType, "#Result"));
}

#[test]
fn parameter_defaults_take_the_type_of_the_whole_cast() {
    let rows = records(&[(
        "main.ts",
        r"
class Input {}
function run(v: unknown, x = v as Input) {}
function wrapped(v: unknown, x = ((v as Input))) {}
function nested(v: unknown, x = convert(v as Input)) {}
",
    )]);
    for name in ["#run", "#wrapped"] {
        assert!(has(&rows, name, EdgeKind::HasType, "#Input"), "{name}");
    }
    reference_only(&rows, "#nested", "#Input");
}

#[test]
fn initializer_calls_keep_argument_casts_on_the_argument() {
    let rows = records(&[(
        "main.ts",
        r"
class Input {}
class Out {}
declare const raw: unknown;
function convert(value: Input): Out { return new Out(); }
const x = convert(raw as Input);
class Box { field = convert(raw as Input); held = (raw as Input); }
",
    )]);
    let js = records(&[(
        "main.mjs",
        r"
class Input {}
class Out {}
function convert(value) { return new Out(); }
const x = convert(/** @type {Input} */ (raw));
",
    )]);
    reference_only(&rows, "#x", "#Input");
    reference_only(&rows, "#Box/field", "#Input");
    assert!(has(&rows, "#Box/held", EdgeKind::HasType, "#Input"));
    reference_only(&js, "#x", "#Input");
}

#[test]
fn decorator_arguments_refer_to_the_cast_type() {
    let rows = records(&[(
        "main.ts",
        "class Options {}\n@decorate(raw as Options) class View {}",
    )]);
    reference_only(&rows, "#View", "#Options");
}

#[test]
fn satisfies_constraints_are_references() {
    let rows = records(&[(
        "main.ts",
        "class Input { n = 1 } function run(){ send({n:1} as const satisfies Input) }",
    )]);
    reference_only(&rows, "#run", "#Input");
}

#[test]
fn comments_before_cast_types_keep_the_reference() {
    let rows = records(&[(
        "main.ts",
        r"
class Input {}
function run(v: unknown) { send(v as /*why*/ Input); }
function angle(v: unknown) { send(</*why*/ Input>v); }
",
    )]);
    for name in ["#run", "#angle"] {
        reference_only(&rows, name, "#Input");
    }
}

#[test]
fn jsdoc_cast_before_a_member_access_refers_to_the_receiver_type() {
    let rows = records(&[(
        "main.mjs",
        "class Input { n=1 } function run(v){ send(/** @type {Input} */ (v).n) }",
    )]);
    reference_only(&rows, "#run", "#Input");
}
