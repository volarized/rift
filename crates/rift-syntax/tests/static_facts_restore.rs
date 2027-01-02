//! Static facts of each written source shape restore exactly from their stored parts.
//!
//! Restoring checks every recorded range against the original source, so each case writes
//! the shape that records one kind of fact and requires that fact to be present.

use std::collections::BTreeMap;

use rift_core::ProjectPath;
use rift_syntax::{
    ByteRange, DocumentPlacement, JavaScriptSyntaxProvider, PlacedAlias, ShippedLanguage,
    StaticBindingKind, StaticCommonJsExport, StaticFacts, StaticFactsParts, StaticFunctionContext,
    StaticRustOperand, SyntaxDocument, SyntaxExportKind, SyntaxFacts, SyntaxFactsParts,
    SyntaxLimits, SyntaxSource,
};

fn parsed(shipped: ShippedLanguage, text: &str) -> SyntaxDocument {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(module_path!(), "::parsed").to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let language = shipped.language();
    let provider =
        rift_syntax::registry::provider_for_language(&language).expect("shipped provider");
    provider
        .analyze(
            SyntaxSource {
                path: &ProjectPath::new("source").expect("fixture path"),
                text,
                identity: Some(&fixture_file_key_1),
            },
            SyntaxLimits::default(),
        )
        .expect("fixture parses")
}

fn parts(facts: &SyntaxFacts) -> SyntaxFactsParts {
    SyntaxFactsParts {
        origin: facts.origin(),
        places: facts.places().clone(),
        language: facts.language().clone(),
        symbols: facts.symbols().to_vec(),
        left_out_symbols: facts.left_out_symbols().to_vec(),
        has_errors: facts.has_errors(),
        variance_errors_only: facts.variance_errors_only(),
        left_out_declarations: facts.left_out_declaration_count(),
        markdown_facts: facts.markdown_facts().cloned(),
        export_bindings: facts.export_bindings().map(<[_]>::to_vec),
        macro_invocations: facts.macro_invocations().map(<[_]>::to_vec),
        scope: facts.scope().map(<[_]>::to_vec),
        static_facts: facts.static_facts().cloned(),
        source_identity: facts.source_identity().expect("source witness").clone(),
    }
}

/// Parses `text`, then requires the checked restore and the stored bytes to give back the
/// same facts.
fn restored(shipped: ShippedLanguage, text: &str) -> SyntaxDocument {
    let document = parsed(shipped, text);
    let restored = SyntaxFacts::from_parts(text, SyntaxLimits::default(), parts(document.facts()))
        .unwrap_or_else(|error| panic!("{shipped:?} restores {text:?}: {error}"));
    assert_eq!(&restored, document.facts(), "{shipped:?} {text:?}");
    let bytes = document.facts().encode().expect("captured bytes");
    let decoded = SyntaxFacts::decode(
        text,
        document
            .facts()
            .source_identity()
            .expect("captured file")
            .clone(),
        SyntaxLimits::default(),
        &bytes,
    )
    .unwrap_or_else(|error| panic!("{shipped:?} decodes {text:?}: {error}"));
    assert_eq!(&decoded, document.facts(), "{shipped:?} {text:?}");
    document
}

fn statics(document: &SyntaxDocument) -> &StaticFacts {
    document.facts().static_facts().expect("static facts")
}

#[test]
fn rust_pattern_paths_and_constructor_fields_restore() {
    let text = "struct K; enum E { A(K), B(K) } fn run(e: &E) {\n\
                match e { E::A(k) | E::B(k) => { k.own(); } } }";
    let document = restored(ShippedLanguage::Rust, text);
    let facts = statics(&document);
    let bindings = facts.bindings();
    let name = bindings
        .iter()
        .find(|binding| spelled(text, binding.name) == "k")
        .expect("canonical pattern binding")
        .name;
    let rows = facts.rust_pattern_bindings(name);
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row.steps.len() == 3));
    let constructor = document
        .facts()
        .symbols()
        .iter()
        .find(|symbol| symbol.name.as_str() == "A")
        .expect("variant declaration")
        .name_range
        .expect("variant name");
    assert_eq!(facts.rust_pattern_bindings(constructor).len(), 1);
}

fn spelled(text: &str, range: ByteRange) -> &str {
    &text[usize::try_from(range.start).expect("start")..usize::try_from(range.end).expect("end")]
}

/// Restores the facts of a fresh parse of `text` with `export` as their closed `CommonJS`
/// export, through both checked constructions.
fn restores_with_export(text: &str, export: Option<StaticCommonJsExport>) -> bool {
    let document = parsed(ShippedLanguage::JavaScript, text);
    let stored = serde_json::to_value(statics(&document)).expect("stored static facts");
    let mut static_parts: StaticFactsParts =
        serde_json::from_value(stored).expect("static facts parts");
    static_parts.commonjs_export = export;
    let Ok(facts) = StaticFacts::from_parts(text, SyntaxLimits::default(), static_parts) else {
        return false;
    };
    let mut restored = parts(document.facts());
    restored.static_facts = Some(facts);
    SyntaxFacts::from_parts(text, SyntaxLimits::default(), restored).is_ok()
}

/// A closed export of an object literal restores without a default binding, with comments
/// on either side of its `=`.
#[test]
fn jvm_chained_calls_restore_both_argument_lists_without_parsing() {
    for (language, source) in [
        (
            ShippedLanguage::Java,
            "class Use { void run() { a.b().c(1); } }",
        ),
        (
            ShippedLanguage::Kotlin,
            "class Use { fun run() { a.b().c(1) } }",
        ),
    ] {
        let document = restored(language, source);
        let facts = statics(&document);
        let inner = facts
            .calls()
            .iter()
            .find(|call| spelled(source, call.range) == "a.b()")
            .expect("inner call");
        let outer = facts
            .calls()
            .iter()
            .find(|call| spelled(source, call.range) == "a.b().c(1)")
            .expect("outer call");
        assert_eq!(facts.jvm_argument_count(inner.range), Some(0));
        assert_eq!(facts.jvm_argument_count(outer.range), Some(1));
    }
}

#[test]
fn exported_object_literals_restore_with_their_literal() {
    for (text, written) in [
        (
            "module.exports = { exist: checkExistence };\nfunction checkExistence() {}\n",
            "{ exist: checkExistence }",
        ),
        ("module.exports = { kDirect: 1 };\n", "{ kDirect: 1 }"),
        ("const kept = 1;\nmodule.exports = { kept };\n", "{ kept }"),
        (
            "module.exports = { run, other: later };\nfunction run() {}\nfunction later() {}\n",
            "{ run, other: later }",
        ),
        (
            "module.exports/* a = b */= // c = d\n{ kDirect: 1 };\n",
            "{ kDirect: 1 }",
        ),
    ] {
        let document = restored(ShippedLanguage::JavaScript, text);
        let export = statics(&document)
            .commonjs_export()
            .expect("checked export");
        let literal = export.literal.expect("exported literal");
        assert_eq!(spelled(text, literal), written, "{text:?}");
    }
}

/// A literal range that is no object literal at the assignment's right side is refused, as is
/// a closed export with neither a literal nor a default binding.
#[test]
fn exported_object_literal_ranges_are_checked_against_the_source() {
    let text = "module.exports = { exist: checkExistence };\nfunction checkExistence() {}\n";
    let document = parsed(ShippedLanguage::JavaScript, text);
    let export = statics(&document)
        .commonjs_export()
        .expect("checked export")
        .clone();
    let literal = export.literal.expect("exported literal");
    assert!(restores_with_export(text, Some(export.clone())));
    let at = |written: &str| {
        let start = u64::try_from(text.find(written).expect("written text")).expect("start");
        let length = u64::try_from(written.len()).expect("length");
        ByteRange {
            start,
            end: start + length,
        }
    };
    let beyond = u64::try_from(text.len() + 1).expect("source length");
    for range in [
        ByteRange {
            start: literal.start,
            end: literal.start,
        },
        ByteRange {
            start: literal.end,
            end: literal.start,
        },
        ByteRange {
            start: literal.start,
            end: beyond,
        },
        at("{}"),
        at("checkExistence"),
        at("exist: checkExistence"),
    ] {
        let forged = StaticCommonJsExport {
            literal: Some(range),
            ..export.clone()
        };
        assert!(!restores_with_export(text, Some(forged)), "{range:?}");
    }
    let without_binding = StaticCommonJsExport {
        literal: None,
        ..export
    };
    assert!(!restores_with_export(text, Some(without_binding)));
}

/// A literal range covering a conditional or binary right side is refused, though that side
/// starts and ends with an object literal.
#[test]
fn exported_object_literal_ranges_refuse_composite_right_sides() {
    for (text, right) in [
        ("module.exports = {a} ? b : {c};\n", "{a} ? b : {c}"),
        ("module.exports = {a} + {b};\n", "{a} + {b}"),
    ] {
        let at = |written: &str| {
            let start = u64::try_from(text.find(written).expect("written text")).expect("start");
            let length = u64::try_from(written.len()).expect("length");
            ByteRange {
                start,
                end: start + length,
            }
        };
        let export = StaticCommonJsExport {
            assignment: at(&format!("module.exports = {right}")),
            synchronized: false,
            initialized: Vec::new(),
            literal: Some(at(right)),
            anonymous_callable: None,
        };
        assert!(!restores_with_export(text, Some(export)), "{text:?}");
    }
}

/// A TypeScript file whose restored facts carry a closed export literal is refused, since the
/// parse writes that literal only for JavaScript.
#[test]
fn typescript_exported_object_literals_are_refused() {
    let text = "module.exports = { a };\n";
    let document = parsed(ShippedLanguage::TypeScript, text);
    assert!(
        statics(&document)
            .commonjs_export()
            .is_none_or(|export| export.literal.is_none())
    );
    let at = |written: &str| {
        let start = u64::try_from(text.find(written).expect("written text")).expect("start");
        let length = u64::try_from(written.len()).expect("length");
        ByteRange {
            start,
            end: start + length,
        }
    };
    let stored = serde_json::to_value(statics(&document)).expect("stored static facts");
    let mut static_parts: StaticFactsParts =
        serde_json::from_value(stored).expect("static facts parts");
    static_parts.commonjs_export = Some(StaticCommonJsExport {
        assignment: at("module.exports = { a }"),
        synchronized: false,
        initialized: Vec::new(),
        literal: Some(at("{ a }")),
        anonymous_callable: None,
    });
    let facts = StaticFacts::from_parts(text, SyntaxLimits::default(), static_parts)
        .expect("checked static facts");
    let mut restored = parts(document.facts());
    restored.static_facts = Some(facts);
    assert!(SyntaxFacts::from_parts(text, SyntaxLimits::default(), restored).is_err());
}

#[test]
fn an_anonymous_default_export_function_restores_with_its_callable() {
    let text = "module.exports = function () { return 1; };\n";
    let document = restored(ShippedLanguage::JavaScript, text);
    let export = statics(&document)
        .commonjs_export()
        .expect("checked export");
    let callable = export.anonymous_callable.expect("anonymous callable");
    assert_eq!(spelled(text, callable), "function () { return 1; }");
}

const RUST_ROWS: &str = "#[cfg(unix)]
fn gated() {}
struct Point { x: i32 }
impl Point {
    fn origin() -> Self { Self { x: 0 } }
}
fn run<T: Clone>(value: T, items: Vec<i32>) -> T {
    let point = Point { x: 1 };
    let Point { x } = point;
    Vec::push(&mut items.clone(), x);
    apply(|item: i32| item, 2);
    if let Some(first) = items.first() { drop(first); }
    while let Some(next) = None::<i32> { drop(next); }
    for item in items { drop(item); }
    match x { m!() => {}, _ => {} }
    let chosen = if x > 1 { &items } else { return value };
    let copy: T = value.clone();
    let less = &x < -x && point == 1;
    copy
}
type Pointer = fn(input: u8) -> u8;
";

#[test]
fn rust_rows_of_calls_fields_generics_and_conditions_restore() {
    let text = RUST_ROWS;
    let document = restored(ShippedLanguage::Rust, text);
    let facts = statics(&document);
    assert!(
        facts
            .conditional_items()
            .iter()
            .any(|item| spelled(text, item.attribute) == "#[cfg(unix)]")
    );
    assert!(
        facts
            .receiver_arguments()
            .iter()
            .any(|(_, argument)| spelled(text, *argument) == "&mut items.clone()")
    );
    let apply = facts
        .calls()
        .iter()
        .find(|call| spelled(text, call.callee_range) == "apply")
        .expect("call");
    let arguments = facts.rust_list(apply.range).expect("parsed arguments");
    assert_eq!(spelled(text, arguments[1]), "2");
    assert_eq!(arguments.len(), 2);
    assert!(facts.closure_calls().iter().any(|(call, arguments)| {
        spelled(text, *call) == "apply(|item: i32| item, 2)" && arguments.len() == 2
    }));
    let chosen = facts
        .bindings()
        .iter()
        .find_map(|binding| match binding.kind {
            StaticBindingKind::RustValue { initializer, .. }
                if spelled(text, binding.name) == "chosen" =>
            {
                Some(initializer)
            }
            _ => None,
        });
    let branches = facts
        .rust_branch_values(chosen.expect("a value read from its branches"))
        .expect("the branches with a value");
    assert_eq!(
        branches
            .iter()
            .map(|branch| spelled(text, *branch))
            .collect::<Vec<_>>(),
        ["&items"]
    );
    let operators = facts.rust_operators().iter();
    let operators = operators.map(|operator| {
        let [token, left] = [operator.token, operator.left].map(|range| spelled(text, range));
        (token, left, operator.right)
    });
    assert_eq!(
        operators.collect::<Vec<_>>(),
        [
            (">", "x", StaticRustOperand::Literal),
            (
                "<",
                "&x",
                StaticRustOperand::Value {
                    value: {
                        let start = text.find("-x").expect("negated operand") as u64;
                        ByteRange {
                            start,
                            end: start + 2,
                        }
                    }
                }
            ),
            ("-", "x", StaticRustOperand::Absent),
            ("==", "point", StaticRustOperand::Literal),
        ]
    );
    assert!(facts.rust_field_sites().iter().any(|site| {
        spelled(text, site.field) == "x"
            && site
                .literal
                .is_some_and(|literal| spelled(text, literal) == "Point { x: 1 }")
    }));
    assert!(!facts.rust_generic_references().is_empty());
}

#[test]
fn typescript_function_contexts_and_destructured_calls_restore() {
    let text = "type Make = (() => Thing);
type Pick = (input: Thing) => Thing;
const nested = () => () => 1;
function outer() { return (value: number) => value; }
const { a, ...rest } = make();
const { b: { c } } = make();
function shaped(): { a: Thing; m(): void } { return make(); }
run((): { a: Thing } => make());
let held: [Thing | Other] = make();
const handlers = ({ run: (x) => x });
(target as Api).handlers = ({ run: (x) => x });
const quoted = { \"run\": (x) => x };
";
    let document = restored(ShippedLanguage::TypeScript, text);
    let facts = statics(&document);
    assert!(
        facts
            .function_contexts()
            .iter()
            .any(|(_, context)| matches!(context, StaticFunctionContext::Returned(_)))
    );
}

#[test]
fn javascript_assigned_values_documentation_and_patterns_restore() {
    let text = "/** @typedef {import('./model').User} User */
/** @typedef {Object} Plain */
/**
 * @param {Array<User>} users
 * @param {User[]|null} more
 * @param {User[]|Item[]} mixed
 * @param {{name: string}} options
 * @param {Map<User>} map
 * @returns {User}
 */
function load(users, more, mixed, options = {}, map) { return users[0]; }
/** @param {User} user */
const pick = user => user;
/** @param {User} first */
function rest({ first }) {}
function assign() {
    let made;
    let object;
    made = create();
    object = {};
}
({ a: b, c = 1, ...d } = source);
[e = 2] = list;
with (scope) { value; }
const { f, ...others } = require('./module');
const callback = ({ g }) => g;
";
    let document = restored(ShippedLanguage::JavaScript, text);
    let facts = statics(&document);
    assert!(facts.bindings().iter().any(|binding| {
        matches!(binding.kind, StaticBindingKind::JavaScriptTypeImport { .. })
            && spelled(text, binding.name) == "User"
    }));
    assert!(
        facts
            .assigned_calls()
            .iter()
            .any(|row| spelled(text, row.call) == "create()")
    );
    assert!(
        facts
            .assigned_objects()
            .iter()
            .any(|row| spelled(text, row.object) == "{}")
    );
    assert!(facts.element_types().iter().any(
        |(name, element)| spelled(text, *name) == "users" && spelled(text, *element) == "User"
    ));
    assert!(!facts.callback_pattern_parameters().is_empty());
    assert!(!facts.unsupported_bindings().is_empty());
}

#[test]
fn javascript_class_values_and_namespaces_restore() {
    let text = "import * as tools from './tools';
const Widget = class { render() {} };
export default (function () {});
function typed(é, b) {}
";
    let document = restored(ShippedLanguage::JavaScript, text);
    let facts = statics(&document);
    assert!(
        facts
            .bindings()
            .iter()
            .any(|binding| matches!(binding.kind, StaticBindingKind::JavaScriptClassValue { .. }))
    );
}

#[test]
fn python_initializers_guards_and_bindings_restore() {
    let text = "import os
import os.path as paths
from dataclasses import dataclass, field

@dataclass
class Point:
    x: int
    y: int = 0

@dataclass(frozen)
class Frozen:
    x: int

@dataclass
class Computed:
    x: int = field()

class Client:
    def open(self: \"Client\", path) -> \"Client\":
        self.path = path
        return self

def check(value, other):
    if None is not value:
        pass
    if value.name is not None:
        pass
    if not callable(value):
        return
    if not isinstance(value, (int, str)):
        return
    if not isinstance(other, int):
        pass
    first, second = value
    alias = value
    for item in other:
        pass
    return Point(x=1, y=2)

@staticmethod
def decorated() -> int:
    return 1
";
    let document = restored(ShippedLanguage::Python, text);
    let facts = statics(&document);
    let initializer = facts
        .python_initializers()
        .iter()
        .find(|initializer| spelled(text, initializer.decorator) == "dataclass")
        .expect("dataclass initializer");
    let fields = initializer
        .fields
        .iter()
        .map(|field| (spelled(text, field.name), spelled(text, field.annotation)))
        .collect::<Vec<_>>();
    assert_eq!(fields, [("x", "int"), ("y", "int")]);
    assert_eq!(facts.python_initializers().len(), 1);
}

/// Heap material counts each initializer field a Python class writes.
#[test]
fn python_initializer_fields_count_toward_retained_material() {
    let with = "@dataclass\nclass Point:\n    x: int\n    y: int\n    z: int\n";
    let without = "class Point:\n    x: int\n    y: int\n    z: int\n";
    let with = parsed(ShippedLanguage::Python, with);
    let without = parsed(ShippedLanguage::Python, without);
    assert_eq!(statics(&with).python_initializers()[0].fields.len(), 3);
    assert!(statics(&without).python_initializers().is_empty());
    let field = std::mem::size_of::<rift_syntax::StaticPythonInitializerField>();
    assert!(
        get_size2::GetSize::get_heap_size(with.facts())
            >= get_size2::GetSize::get_heap_size(without.facts()) + 3 * field
    );
}

#[test]
fn star_exports_restore_with_their_source_and_name() {
    let text = "export * from './all';\nexport * as tools from './tools';\n";
    for shipped in [ShippedLanguage::JavaScript, ShippedLanguage::TypeScript] {
        let document = restored(shipped, text);
        let kinds = document
            .facts()
            .export_bindings()
            .expect("export bindings")
            .iter()
            .map(|binding| binding.kind)
            .collect::<Vec<_>>();
        assert_eq!(
            kinds,
            [SyntaxExportKind::All, SyntaxExportKind::Namespace],
            "{shipped:?}"
        );
    }
}

/// Inline modules after a closed sibling restore against the scope that encloses them.
#[test]
fn sibling_rust_module_scopes_restore() {
    let text = "mod first { mod inner {} }\nmod second { fn open() {} }\n";
    let document = restored(ShippedLanguage::Rust, text);
    let scopes = document.facts().scope().expect("module scopes");
    assert_eq!(scopes[0].0, rift_syntax::ScopeRange::File);
    let spelled_scopes = scopes[1..]
        .iter()
        .map(|(range, _)| match range {
            rift_syntax::ScopeRange::Inner(range) => spelled(text, *range),
            rift_syntax::ScopeRange::File => panic!("one file scope"),
        })
        .collect::<Vec<_>>();
    assert_eq!(
        spelled_scopes,
        ["{ mod inner {} }", "{}", "{ fn open() {} }"]
    );
}

/// File-level static scopes carry no range, so a comment appended to the file leaves the
/// use, macro barrier and macro definition rows equal.
#[test]
fn rust_static_scopes_ignore_a_trailing_comment() {
    let text = "use std::fmt;\nmacro_rules! local { () => {}; }\nlocal!();\nfn run() {}\n";
    let commented = format!("{text}\n// note\n");
    let plain = restored(ShippedLanguage::Rust, text);
    let noted = restored(ShippedLanguage::Rust, &commented);
    let (plain, noted) = (statics(&plain), statics(&noted));
    assert!(!plain.rust_uses().is_empty());
    assert!(!plain.rust_macro_barriers().is_empty());
    assert!(!plain.rust_macro_definitions().is_empty());
    assert_eq!(plain.rust_uses(), noted.rust_uses());
    assert_eq!(plain.rust_macro_barriers(), noted.rust_macro_barriers());
    assert_eq!(
        plain.rust_macro_definitions(),
        noted.rust_macro_definitions()
    );
}

/// A stored file scope written as a byte range is the old form and no longer decodes.
#[test]
fn rust_static_scope_rows_with_a_file_range_fail_to_decode() {
    let text = "macro_rules! local { () => {}; }\n";
    let document = restored(ShippedLanguage::Rust, text);
    let definition = statics(&document).rust_macro_definitions()[0];
    assert_eq!(definition.scope, rift_syntax::ScopeRange::File);
    let mut value = serde_json::to_value(definition).expect("definition row");
    value["scope"] = value["item"].clone();
    assert!(serde_json::from_value::<rift_syntax::StaticRustMacroDefinition>(value).is_err());
}

/// Every direct token of a macro body is checked, numeric, byte, C string and escaped
/// character literals included.
#[test]
fn macro_tokens_of_every_literal_form_are_complete() {
    let text = "m!(1u8, 0x1F, 1.5e3, b\"x\", c\"y\", '\\x41', '\\u{1F600}');\n";
    let document = restored(ShippedLanguage::Rust, text);
    let (_, _, children) = &document.facts().macro_invocations().expect("invocations")[0];
    let tokens = children
        .as_ref()
        .expect("complete direct tokens")
        .iter()
        .map(|range| spelled(text, *range))
        .collect::<Vec<_>>();
    assert_eq!(
        tokens,
        [
            "1u8",
            "0x1F",
            "1.5e3",
            "b\"x\"",
            "c\"y\"",
            "'\\x41'",
            "'\\u{1F600}'"
        ]
    );
    for refused in ["m!('\\xZZ');\n", "m!('\\u{}');\n"] {
        let document = parsed(ShippedLanguage::Rust, refused);
        let (_, _, children) = &document.facts().macro_invocations().expect("invocations")[0];
        assert!(children.is_none(), "{refused}");
    }
}

/// A module a macro body writes with its own braces is no module item of the invocation.
#[test]
fn macro_module_items_need_a_closing_semicolon() {
    let text = "m! { mod declared; }\nm! { mod inline {} }\n";
    let document = restored(ShippedLanguage::Rust, text);
    let modules = document
        .facts()
        .macro_invocations()
        .expect("invocations")
        .iter()
        .map(|(_, modules, _)| {
            modules
                .iter()
                .map(|range| spelled(text, *range))
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    assert_eq!(modules, [vec!["mod declared;"], vec![]]);
}

/// Placements that differ only in an export alias have different keys.
#[test]
fn placement_key_covers_every_alias_field() {
    let path = ProjectPath::new("src/facade.rs").expect("path");
    let alias = |target: &str| PlacedAlias {
        target_source: None,
        name: "Job".to_owned(),
        qualified_name: "Job".to_owned(),
        identity: rift_protocol::identity::SymbolAddress::parse(
            "rift://symbol/rust/fixture/facade/Job",
        )
        .expect("alias identity"),
        target_identity: rift_core::declaration_address(
            "rust",
            &format!("src/{target}.rs"),
            "Job",
            0,
        ),
        module_target: None,
        range: ByteRange { start: 0, end: 10 },
        visibility: None,
    };
    let placed = |aliases| {
        DocumentPlacement::project_path(&path)
            .expect("placement")
            .with_aliases(aliases)
            .placement_key()
            .expect("key")
    };
    let bare = placed(Vec::new());
    let task = placed(vec![alias("task")]);
    assert_eq!(task, placed(vec![alias("task")]));
    assert_ne!(task, bare);
    assert_ne!(task, placed(vec![alias("work")]));
}

/// A placeholder module that calls `Object` for anything but the module marker keeps no
/// initialization.
#[test]
fn class_export_initializations_refuse_other_object_calls() {
    let initialization = |text: &str| {
        let later = text.rfind("exports.Bus = Bus").expect("later assignment");
        let earlier = text.find("exports.Bus").expect("placeholder");
        let range = |start: usize, length: usize| ByteRange {
            start: u64::try_from(start).expect("start"),
            end: u64::try_from(start + length).expect("end"),
        };
        let later = range(later, "exports.Bus = Bus".len());
        let initializations = BTreeMap::from([(later, range(earlier, "exports.Bus".len()))]);
        JavaScriptSyntaxProvider::commonjs_class_export_initializations(
            text,
            SyntaxLimits::default(),
            &initializations,
        )
        .contains(&later)
    };
    let marker = "Object.defineProperty(exports, \"__esModule\", { value: true });\n";
    let placeholder = "exports.Bus = void 0;\nclass Bus {}\nexports.Bus = Bus;\n";
    assert!(initialization(&format!("{marker}{placeholder}")));
    assert!(!initialization(&format!(
        "{marker}{placeholder}Object.keys(exports);\n"
    )));
}

#[test]
fn written_shapes_of_each_language_restore() {
    let cases = [
        (
            ShippedLanguage::JavaScript,
            "const Base = class {};\nconst Widget = class extends Base {};\nfunction owner(items) { items.map(({ x }) => x); var x; }\nfunction spread(...[first]) { return first; }\nimport { lone }\n",
        ),
        (
            ShippedLanguage::TypeScript,
            "function bound(this: Window, é: number) {}\nlet mapped: { [K in Keys]: K } = make();\ntype Twice = (x: number) => void;\ntype Twice = (y: string) => void;\nexport default class extends Base {}\n",
        ),
        (
            ShippedLanguage::Python,
            "class Client:\n    def open(self: \"Client\", path):\n        self.path = path\n\n@decorate\nclass Wrapped:\n    pass\n",
        ),
        (
            ShippedLanguage::Rust,
            "struct Wrapper<T> { inner: T }\nfn build() { let r#type = 1; let made = Wrapper::<u8> { inner: 1 }; let Wrapper { inner, .. } = made; drop((r#type, inner)); }\nimpl Wrapper<u8> { fn open() {} garbage( ) }\nfn broken() { let x = (1 + ; }\n",
        ),
    ];
    for (shipped, text) in cases {
        restored(shipped, text);
    }
}

/// A root error whose body writes braces inside comments still leaves out only that body.
#[test]
fn root_error_recovery_reads_past_braces_in_comments() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::root_error_recovery_reads_past_braces_in_comments"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let signatures = "  // a comment closing } early\n  /* and } here */\n  <T extends Before, U extends number>(\n    data: T,\n    status?: U\n  ): Wrapped<T, U, 'body'\n  <T extends Before, U extends number>(\n    data: T,\n    init?: Init<U>\n  ): Wrapped<T, U, 'body'>\n  <T extends null, U extends number>(\n    data: T,\n    status?: U\n  ): Wrapped<null, U, 'body'>\n";
    let tail = "export class Item {\n  read() { return 1 }\n}\nexport function later(item: Item) { return item.read() }\n";
    let text =
        format!("export type Before = string\nexport interface Respond {{\n{signatures}}}\n{tail}");
    let path = ProjectPath::new("main.ts").expect("source path");
    let source = SyntaxSource {
        path: &path,
        text: &text,
        identity: Some(&fixture_file_key_1),
    };
    let provider = rift_syntax::registry::provider_for_extension("ts").expect("provider");
    let document = provider
        .analyze(source, SyntaxLimits::DEFAULT)
        .expect("source facts");
    assert!(document.has_errors());
    let ranges = document
        .symbols()
        .iter()
        .map(|symbol| symbol.item_range)
        .collect::<Vec<_>>();
    let invalid = provider
        .invalid_declarations(source, SyntaxLimits::DEFAULT, &ranges)
        .expect("declaration validation");
    let valid = document
        .symbols()
        .iter()
        .filter(|symbol| !invalid.contains(&symbol.item_range))
        .map(|symbol| symbol.name.as_str())
        .collect::<Vec<_>>();
    for name in ["Before", "Respond", "Item", "read", "later"] {
        assert!(valid.contains(&name), "{name} kept in {valid:?}");
    }
    // A root error holding no inner error names no body to leave out.
    for text in [")", "( A :"] {
        let unbalanced = SyntaxSource {
            path: &path,
            text,
            identity: Some(&fixture_file_key_1),
        };
        let document = provider
            .analyze(unbalanced, SyntaxLimits::DEFAULT)
            .expect("source facts");
        assert!(document.has_errors(), "{text}");
        assert!(document.symbols().is_empty(), "{text}");
    }
}

fn declared(shipped: ShippedLanguage, text: &str) -> Vec<(String, &'static str)> {
    parsed(shipped, text)
        .symbols()
        .iter()
        .map(|symbol| (symbol.qualified_name.clone(), symbol.kind))
        .collect()
}

/// A member function assigned inside another member function keeps the receiver's
/// qualification, beside an anonymous default class.
#[test]
fn nested_member_functions_keep_their_receiver() {
    let text = "var res = {};\nres.outer = function () { res.inner = function () {}; };\nexport default class {}\n";
    assert_eq!(
        declared(ShippedLanguage::JavaScript, text),
        [
            ("res".to_owned(), "variable"),
            ("res.outer".to_owned(), "method"),
            ("res.inner".to_owned(), "method"),
            ("default".to_owned(), "class"),
        ]
    );
}

/// Native declarations name each written declarator; a declaration whose name the parser
/// leaves missing declares nothing.
#[test]
fn native_declarations_need_a_written_name() {
    let names = |shipped, text| {
        declared(shipped, text)
            .into_iter()
            .map(|(name, _)| name)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        names(
            ShippedLanguage::Cython,
            "ctypedef int Count\ncdef enum Color:\n    red\ncdef struct Point:\n    int x\ncdef public int shared\n"
        ),
        ["Count", "Color", "Point", "Point::x", "shared"]
    );
    assert_eq!(
        names(
            ShippedLanguage::C,
            "typedef int ;\nstruct { int x; } anonymous;\nint (*pointer)(void);\n"
        ),
        ["anonymous", "pointer"]
    );
}

/// A callable type outside every declaration declares no parameter, and a union of object
/// types inside a tuple types no owner.
#[test]
fn typescript_types_outside_a_declaration_declare_nothing() {
    assert!(
        declared(
            ShippedLanguage::TypeScript,
            "make() as (y: number) => void;\n"
        )
        .is_empty()
    );
    let tuple = parsed(
        ShippedLanguage::TypeScript,
        "type Tuple = [{ a: A } | { b: B }];\n",
    );
    assert!(statics(&tuple).typescript_union_branches().is_empty());
    let parenthesized = parsed(
        ShippedLanguage::TypeScript,
        "type Wrapped = ({ a: A } | { b: B });\n",
    );
    assert_eq!(statics(&parenthesized).typescript_union_branches().len(), 2);
}

/// A comment inside a destructuring assignment writes nothing.
#[test]
fn destructuring_assignments_read_past_comments() {
    let text = "({ a /* note */ } = source);\n";
    let document = restored(ShippedLanguage::JavaScript, text);
    let assigned = statics(&document)
        .assignments()
        .iter()
        .map(|range| spelled(text, *range))
        .collect::<Vec<_>>();
    assert_eq!(assigned, ["a"]);
}

/// A raw binding hides the parameter it spells, and a raw shorthand field binds no
/// shorthand name.
#[test]
fn rust_raw_names_leave_their_local_bindings_out() {
    let plain = "struct Kind { kind: u8 }\nfn read(kind: Kind, value: u8) -> u8 { let Kind { kind } = kind; let other = kind; other }\n";
    let raw = "struct Kind { r#type: u8 }\nfn read(kind: Kind, value: u8) -> u8 { let Kind { r#type } = kind; let r#value = r#type; r#value }\n";
    let locals = |text| {
        declared(ShippedLanguage::Rust, text)
            .into_iter()
            .filter(|(name, _)| name.starts_with("read::"))
            .map(|(name, _)| name)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        locals(plain),
        [
            "read::kind#parameter0",
            "read::value#parameter0",
            "read::kind#shorthand0",
            "read::other#0"
        ]
    );
    assert_eq!(locals(raw), ["read::kind#parameter0"]);
}

/// A rule whose selector the parser leaves missing declares no selector; its properties
/// stay.
#[test]
fn css_rules_without_a_written_selector_declare_only_their_properties() {
    let text = "{ color: red }\n";
    let document = parsed(ShippedLanguage::Css, text);
    assert!(document.has_errors());
    let names = document
        .symbols()
        .iter()
        .map(|symbol| (symbol.qualified_name.as_str(), symbol.kind))
        .collect::<Vec<_>>();
    assert_eq!(names, [("color", "property")]);
}

/// An assignment the parser reads only inside an error declares no variable.
#[test]
fn python_assignments_inside_an_error_declare_nothing() {
    let declared = |text| {
        parsed(ShippedLanguage::Python, text)
            .symbols()
            .iter()
            .map(|symbol| symbol.qualified_name.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(declared("x = 1\n"), [".", "x"]);
    assert_eq!(declared("x = 1 )\n"), ["."]);
}

/// An unread place takes the type of no binding outside it.
#[test]
fn rust_values_outside_an_unread_place_keep_their_initializer() {
    let text = "struct W;\nimpl W { fn open() {} garbage( ) }\nfn ok() { let value = make(); drop(value); }\n";
    let document = restored(ShippedLanguage::Rust, text);
    let facts = statics(&document);
    assert!(
        facts
            .unsupported_bindings()
            .iter()
            .any(|place| spelled(text, *place).starts_with("garbage"))
    );
    let value = facts
        .bindings()
        .iter()
        .find(|binding| spelled(text, binding.name) == "value")
        .expect("value binding");
    let StaticBindingKind::RustValue { initializer, .. } = value.kind else {
        panic!("typed value: {:?}", value.kind);
    };
    assert_eq!(spelled(text, initializer), "make()");
}

/// A receiver written through a parameter of the same name leaves its callable member
/// aliases unknown.
#[test]
fn member_aliases_need_every_receiver_write_owned_by_the_receiver() {
    let alias = "var req = {};\nreq.get = req.header = function header() { return 1; };\nmodule.exports = req;\n";
    let aliased = parsed(ShippedLanguage::JavaScript, alias);
    assert_eq!(statics(&aliased).member_aliases().len(), 1);
    let shadowed = format!("{alias}function reset(req) {{ req.extra = 1; }}\n");
    let shadowed = restored(ShippedLanguage::JavaScript, &shadowed);
    assert!(statics(&shadowed).member_aliases().is_empty());
}

/// Long callback parameters retain their declarations beside shorter parameters.
#[test]
fn long_callback_parameters_keep_their_declarations() {
    let long = "k".repeat(9_000);
    let text = format!("run((short) => short);\nrun(({long}) => 1);\n");
    let document = restored(ShippedLanguage::JavaScript, &text);
    let names = document
        .symbols()
        .iter()
        .filter(|symbol| symbol.is_ecmascript_callback_parameter())
        .map(|symbol| symbol.name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(names, ["short", long.as_str()]);
}

/// After `module.exports` is replaced, `Object.defineProperty` names an export only on
/// `module.exports` itself: `exports` names the replaced object.
#[test]
fn defined_exports_after_a_replacement_follow_the_exported_object() {
    let text = "module.exports = create;\nfunction create() {}\nObject.defineProperty(module.exports, \"kept\", { value: create });\nObject.defineProperty(exports, \"lost\", { value: create });\nObject.defineProperty(exports, \"short\");\n";
    let document = restored(ShippedLanguage::JavaScript, text);
    let mut names = document
        .facts()
        .export_bindings()
        .expect("export bindings")
        .iter()
        .filter(|binding| binding.kind == SyntaxExportKind::Named)
        .filter_map(|binding| binding.exported.map(|name| spelled(text, name)))
        .collect::<Vec<_>>();
    names.sort_unstable();
    assert_eq!(names, ["kept"]);
}

#[test]
fn javascript_jsdoc_type_reference_sites_restore() {
    let text = "/** @param {Input} value @returns {Output} */\nfunction run(value) {}\n/** @type {Value} */\nlet value;\n/** @typedef {{ first: First, second: Second[] }} Pair */\n/** @type {import('x').T | Local} */\nlet imported;\n";
    let document = restored(ShippedLanguage::JavaScript, text);
    let facts = statics(&document);
    let expected = [
        ByteRange { start: 12, end: 17 },
        ByteRange { start: 35, end: 41 },
        ByteRange { start: 80, end: 85 },
        ByteRange {
            start: 115,
            end: 149,
        },
        ByteRange {
            start: 170,
            end: 191,
        },
    ];
    assert_eq!(facts.javascript_documented_types(), expected);
    let rebuilt = StaticFacts::from_parts(
        text,
        SyntaxLimits::default(),
        StaticFactsParts {
            javascript_documented_types: facts.javascript_documented_types().to_vec(),
            ..StaticFactsParts::default()
        },
    )
    .expect("documented type ranges restore");
    assert_eq!(rebuilt.javascript_documented_types(), expected);
    let references = facts
        .references()
        .iter()
        .filter(|reference| reference.role == rift_core::ReferenceRole::Type)
        .map(|reference| spelled(text, reference.target))
        .collect::<Vec<_>>();
    assert_eq!(
        references,
        ["Input", "Output", "Value", "First", "Second", "T", "Local"]
    );
}

#[test]
fn javascript_jsdoc_wrappers_and_declarations_restore() {
    let text = "/** @template T @param {T} x */\nfunction identity(x) {}\n/** @typedef {{ value: string }} Foo */\n/** @callback Handler */\n/** @param {Foo} x @param {Handler} h @param {string=} s @param {?Thing} t @param {...Thing} rest @param {!Thing} n @param {Broken<} bad */\nfunction use(x,h,s,t,rest,n,bad) {}";
    let document = restored(ShippedLanguage::JavaScript, text);
    let facts = statics(&document);
    let names = facts
        .bindings()
        .iter()
        .filter(|binding| binding.kind == StaticBindingKind::JavaScriptTypeDeclaration)
        .map(|binding| spelled(text, binding.name))
        .collect::<Vec<_>>();
    for name in ["T", "Foo", "Handler"] {
        assert!(names.contains(&name), "{names:?}");
    }
    let references = facts
        .references()
        .iter()
        .filter(|reference| reference.role == rift_core::ReferenceRole::Type)
        .map(|reference| spelled(text, reference.target))
        .collect::<Vec<_>>();
    assert_eq!(
        references,
        ["T", "Foo", "Handler", "Thing", "Thing", "Thing"]
    );
}

#[test]
fn javascript_jsdoc_closure_types_keep_original_reference_ranges() {
    for (written, expected) in [
        ("Object.<string, Foo>", vec!["Object", "Foo"]),
        ("Array.<Foo>", vec!["Array", "Foo"]),
        ("function(Foo): Bar", vec!["Foo", "Bar"]),
        ("function(...function(Foo): Bar)", vec!["Foo", "Bar"]),
        ("function(Foo, Bar): Baz", vec!["Foo", "Bar", "Baz"]),
        ("Array.<function(Foo): Bar>", vec!["Array", "Foo", "Bar"]),
        (
            "function(function(Foo): Bar): Baz",
            vec!["Foo", "Bar", "Baz"],
        ),
        (
            "Object.<'function(Fake): False', Foo>",
            vec!["Object", "Foo"],
        ),
    ] {
        for text in [
            format!("// é\n/** @param {{{written}}} f */ function use(f) {{}}"),
            format!("// é\n/** @type {{{written}}} */ let value;"),
        ] {
            let document = restored(ShippedLanguage::JavaScript, &text);
            let references = statics(&document)
                .references()
                .iter()
                .filter(|reference| reference.role == rift_core::ReferenceRole::Type)
                .map(|reference| spelled(&text, reference.target))
                .collect::<Vec<_>>();
            assert_eq!(references, expected, "{text}");
        }
    }
}

#[test]
fn javascript_jsdoc_typedef_templates_keep_the_comment_scope() {
    for comment in [
        "/** @template T @typedef {{value: T}} Box */",
        "/** @template T\n * @callback Handle\n * @param {T} value\n * @returns {T}\n */",
    ] {
        for (prefix, suffix) in [
            ("", "\n// another comment"),
            ("", "\nimport './other.js';"),
            ("class Holder {\n", "\nvalue;\n}"),
            ("", ""),
            ("", "\nfunction next() {}"),
        ] {
            let text = format!("{prefix}{comment}{suffix}");
            let document = restored(ShippedLanguage::JavaScript, &text);
            let facts = statics(&document);
            let template = facts
                .bindings()
                .iter()
                .find(|binding| {
                    binding.kind == StaticBindingKind::JavaScriptTypeDeclaration
                        && spelled(&text, binding.name) == "T"
                })
                .expect("type alias template binding");
            assert_eq!(spelled(&text, template.scope), comment, "{text}");
            let reference = facts
                .references()
                .iter()
                .find(|reference| {
                    reference.role == rift_core::ReferenceRole::Type
                        && spelled(&text, reference.target) == "T"
                })
                .expect("type alias template reference");
            assert!(
                template.scope.start <= reference.target.start
                    && template.scope.end >= reference.target.end
            );
        }
    }
}

#[test]
fn javascript_jsdoc_detached_template_keeps_the_comment_scope() {
    let text = "/** @template T @type {T} */\n// another comment";
    let document = restored(ShippedLanguage::JavaScript, text);
    let binding = statics(&document)
        .bindings()
        .iter()
        .find(|binding| {
            binding.kind == StaticBindingKind::JavaScriptTypeDeclaration
                && spelled(text, binding.name) == "T"
        })
        .expect("detached template binding");
    assert_eq!(spelled(text, binding.scope), "/** @template T @type {T} */");
}

#[test]
fn javascript_jsdoc_function_methods_keep_type_references() {
    for (written, expected) in [
        ("{ function(): Foo }", vec!["Foo"]),
        ("{ value: Foo; function(): Bar }", vec!["Foo", "Bar"]),
        ("{ value: Foo, function(): Bar }", vec!["Foo", "Bar"]),
        ("{ function(): void; value: Foo }", vec!["Foo"]),
        ("{ value: function(Foo): Bar }", vec!["Foo", "Bar"]),
        (
            "{ value: [Foo, function(Bar): Baz] }",
            vec!["Foo", "Bar", "Baz"],
        ),
    ] {
        let text = format!("/** @type {{{written}}} */ let value;");
        let document = restored(ShippedLanguage::JavaScript, &text);
        let references = statics(&document)
            .references()
            .iter()
            .filter(|reference| reference.role == rift_core::ReferenceRole::Type)
            .map(|reference| spelled(&text, reference.target))
            .collect::<Vec<_>>();
        assert_eq!(references, expected, "{written}");
    }
}

#[test]
fn jvm_static_calls_imports_and_heritage_restore_with_the_original_source() {
    for (language, source) in [
        (
            ShippedLanguage::Java,
            "package sample; import other.Base; class Client extends Base { void run(Client client) { client.stop(); } void stop() {} }",
        ),
        (
            ShippedLanguage::Kotlin,
            "package sample\nimport other.Base\nclass Client : Base() { fun run(client: Client) { client.stop() }\nfun stop() {} }\n",
        ),
    ] {
        let document = restored(language, source);
        assert_eq!(statics(&document).heritage_edges().len(), 1);
        assert!(
            statics(&document)
                .bindings()
                .iter()
                .any(|binding| matches!(binding.kind, StaticBindingKind::JvmImport { .. }))
        );
        assert!(
            statics(&document)
                .bindings()
                .iter()
                .any(|binding| matches!(binding.kind, StaticBindingKind::JvmReceiver { .. }))
        );
    }
}

#[test]
fn java_resource_catches_restore_inside_their_own_scope() {
    let source = "class Use { void f() { try (var input = open()) {} catch (IOException e) { e.close(); } } }";
    let document = restored(ShippedLanguage::Java, source);
    let binding = statics(&document)
        .bindings()
        .iter()
        .find(|binding| spelled(source, binding.name) == "e")
        .expect("catch binding");
    assert!(binding.scope.encloses(binding.name));
    assert!(matches!(
        binding.kind,
        StaticBindingKind::JvmReceiver { .. }
    ));
}

#[test]
fn rust_function_values_retain_mutability_across_restore() {
    let source =
        "fn free() {} fn run() { let frozen = free; let mut /* retained */ changed = free; }";
    let document = restored(ShippedLanguage::Rust, source);
    let facts = statics(&document);
    for (name, expected) in [("frozen", false), ("changed", true)] {
        let binding = facts
            .bindings()
            .iter()
            .find(|binding| spelled(source, binding.name) == name)
            .expect("local value");
        let StaticBindingKind::RustValue { mutable, .. } = binding.kind else {
            panic!("function value: {:?}", binding.kind);
        };
        assert_eq!(mutable, expected, "{name}");
    }
}
