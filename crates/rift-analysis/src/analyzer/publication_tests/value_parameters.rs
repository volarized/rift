//! Value parameters of ordinary functions published in their function scope.

use super::*;
use rift_protocol::read::EdgeKind;
use rift_syntax::ShippedLanguage;

const RUST: &str = concat!(
    "pub fn choose(parameter: u16) -> u16 {\n",
    "    let local = parameter;\n",
    "    let nested = { let local = 7u16; local };\n",
    "    local + nested\n",
    "}\n",
    "pub fn alternate(parameter: u8) -> u8 { parameter }\n",
);
const PYTHON: &str = concat!(
    "def choose(parameter: int) -> int:\n",
    "    local = parameter\n",
    "    def nested() -> int:\n",
    "        local = 7\n",
    "        return local\n",
    "    return local + nested()\n",
    "def alternate(parameter: int) -> int:\n",
    "    return parameter\n",
);
const TYPESCRIPT: &str = concat!(
    "export function choose<Value>(parameter: Value): Value {\n",
    "  const local = parameter;\n",
    "  { const local = parameter; void local; }\n",
    "  return local;\n",
    "}\n",
    "export function alternate(parameter: number): number { return parameter; }\n",
);

/// One read row: reading scope, read target, and the written span.
type Read = (String, String, u64, u64);

fn publication(shipped: ShippedLanguage, path: &str, source: &str) -> PackagePublication {
    let metadata = (shipped == ShippedLanguage::TypeScript).then_some((
        "package.json",
        r#"{"name":"beacon","version":"1.0.0","types":"index.ts"}"#,
    ));
    fixture::package_result_with_metadata(shipped, vec![(path, source)], None, metadata)
        .expect("admitted package")
        .publication()
        .clone()
}

/// The `occurrence`-th written identifier `spelling`, as a byte span.
fn site(source: &str, spelling: &str, occurrence: usize) -> (u64, u64) {
    let start = source
        .match_indices(spelling)
        .filter(|(offset, _)| {
            let before = source[..*offset].chars().next_back();
            let after = source[*offset + spelling.len()..].chars().next();
            !before.is_some_and(|c| c.is_alphanumeric() || c == '_')
                && !after.is_some_and(|c| c.is_alphanumeric() || c == '_')
        })
        .nth(occurrence)
        .expect("written token")
        .0;
    let start = u64::try_from(start).expect("offset");
    (
        start,
        start + u64::try_from(spelling.len()).expect("length"),
    )
}

fn read(module: &str, from: &str, to: &str, (start, end): (u64, u64)) -> Read {
    (
        format!("{module}#{from}"),
        format!("{module}#{to}"),
        start,
        end,
    )
}

fn reads(publication: &PackagePublication) -> BTreeSet<Read> {
    publication
        .edges
        .iter()
        .filter(|edge| edge.kinds == [EdgeKind::Reads])
        .map(|edge| {
            let range = &edge.occurrence.as_ref().expect("written read").range;
            (
                edge.from.as_str().to_owned(),
                edge.to.as_str().to_owned(),
                range.start,
                range.end,
            )
        })
        .collect()
}

/// Asserts each `(symbol, span)` is one physical parameter declaration and
/// returns the published parameter identities.
fn parameters(
    publication: &PackagePublication,
    module: &str,
    expected: &[(&str, (u64, u64))],
) -> BTreeSet<String> {
    for (relative, (start, end)) in expected {
        let symbol = format!("{module}#{relative}");
        let declarations = publication
            .declarations
            .iter()
            .filter(|declaration| declaration.symbol.as_str() == symbol)
            .map(|declaration| {
                (
                    declaration.range.start,
                    declaration.range.end,
                    declaration.source.as_str(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(declarations, [(*start, *end, "parameter")], "{symbol}");
        assert!(
            publication.objects.iter().any(|object| {
                object.fqdn.as_ref().is_some_and(|id| id.as_str() == symbol)
                    && object.kinds.contains(&SymbolKind::Parameter)
            }),
            "{symbol}"
        );
    }
    let identities = expected
        .iter()
        .map(|(relative, _)| format!("{module}#{relative}"))
        .collect::<BTreeSet<_>>();
    assert_eq!(identities.len(), expected.len(), "separate identities");
    identities
}

#[test]
fn package_rust_value_parameters_bind_their_reads_per_function() {
    let module = "rift://symbol/rust/beacon";
    let result = publication(ShippedLanguage::Rust, "src/lib.rs", RUST);
    let choose = "choose/parameter%23parameter0";
    let alternate = "alternate/parameter%23parameter0";
    parameters(
        &result,
        module,
        &[
            (choose, site(RUST, "parameter", 0)),
            (alternate, site(RUST, "parameter", 2)),
        ],
    );
    let expected = BTreeSet::from([
        read(module, "choose", choose, site(RUST, "parameter", 1)),
        read(module, "choose", "choose/local%231", site(RUST, "local", 2)),
        read(module, "choose", "choose/local%230", site(RUST, "local", 3)),
        read(
            module,
            "choose",
            "choose/nested%230",
            site(RUST, "nested", 1),
        ),
        read(module, "alternate", alternate, site(RUST, "parameter", 3)),
    ]);
    assert_eq!(reads(&result), expected);
}

#[test]
fn package_python_value_parameters_bind_their_reads_per_function() {
    let module = "rift://symbol/python/pkg";
    let result = publication(ShippedLanguage::Python, "pkg/__init__.py", PYTHON);
    parameters(
        &result,
        module,
        &[
            ("choose/parameter", site(PYTHON, "parameter", 0)),
            ("alternate/parameter", site(PYTHON, "parameter", 2)),
        ],
    );
    let expected = BTreeSet::from([
        read(
            module,
            "choose",
            "choose/parameter",
            site(PYTHON, "parameter", 1),
        ),
        read(
            module,
            "choose/nested",
            "choose/nested/local",
            site(PYTHON, "local", 2),
        ),
        read(module, "choose", "choose/local", site(PYTHON, "local", 3)),
        read(
            module,
            "alternate",
            "alternate/parameter",
            site(PYTHON, "parameter", 3),
        ),
    ]);
    assert_eq!(reads(&result), expected);
}

#[test]
fn package_typescript_value_parameters_bind_their_reads_per_function() {
    let module = "rift://symbol/typescript/beacon";
    let result = publication(ShippedLanguage::TypeScript, "index.ts", TYPESCRIPT);
    parameters(
        &result,
        module,
        &[
            ("choose/parameter", site(TYPESCRIPT, "parameter", 0)),
            ("alternate/parameter", site(TYPESCRIPT, "parameter", 3)),
        ],
    );
    let all = reads(&result);
    let expected = BTreeSet::from([
        read(
            module,
            "choose",
            "choose/parameter",
            site(TYPESCRIPT, "parameter", 1),
        ),
        read(
            module,
            "choose",
            "choose/parameter",
            site(TYPESCRIPT, "parameter", 2),
        ),
        read(
            module,
            "alternate",
            "alternate/parameter",
            site(TYPESCRIPT, "parameter", 4),
        ),
    ]);
    let mut expected = expected;
    expected.insert(read(
        module,
        "choose",
        "choose/local%231",
        site(TYPESCRIPT, "local", 2),
    ));
    expected.insert(read(
        module,
        "choose",
        "choose/local%230",
        site(TYPESCRIPT, "local", 3),
    ));
    assert_eq!(all, expected);
}

#[test]
fn package_ecmascript_lexical_locals_bind_innermost_reads() {
    const SOURCE: &str = concat!(
        "export function choose() {\n",
        "  let local = 1;\n",
        "  { const local = 2; void local; { let local = 3; void local; } void local; }\n",
        "  void local;\n",
        "  let i = 9; for (let i = 0; i < 2; i++) { void i; } void i;\n",
        "  let e = 1; try {} catch (e) { void e; } void e;\n",
        "  var shared = 1; { var shared = 2; void shared; } void shared;\n",
        "}\n",
    );
    for (shipped, language, path, selector) in [
        (
            ShippedLanguage::TypeScript,
            "typescript",
            "index.ts",
            "types",
        ),
        (
            ShippedLanguage::TypeScriptTsx,
            "typescript",
            "index.tsx",
            "types",
        ),
        (
            ShippedLanguage::JavaScript,
            "javascript",
            "index.mjs",
            "main",
        ),
    ] {
        let metadata = format!(
            r#"{{"name":"beacon","version":"1.0.0","type":"module","{selector}":"./{path}"}}"#
        );
        let result = fixture::package_result_with_metadata(
            shipped,
            vec![(path, SOURCE)],
            None,
            Some(("package.json", &metadata)),
        )
        .expect("admitted lexical bindings")
        .publication()
        .clone();
        result.validate_facts().expect("valid lexical publication");
        let module = format!("rift://symbol/{language}/beacon");
        let expected = [
            ("local", 2, "local%231"),
            ("local", 4, "local%232"),
            ("local", 5, "local%231"),
            ("local", 6, "local%230"),
            ("i", 2, "i%231"),
            ("i", 3, "i%231"),
            ("i", 4, "i%231"),
            ("i", 5, "i%230"),
            ("e", 2, "e%231"),
            ("e", 3, "e%230"),
            ("shared", 2, "shared"),
            ("shared", 3, "shared"),
        ]
        .map(|(name, occurrence, target)| {
            read(
                &module,
                "choose",
                &format!("choose/{target}"),
                site(SOURCE, name, occurrence),
            )
        })
        .into_iter()
        .collect::<BTreeSet<_>>();
        assert_eq!(reads(&result), expected, "{path}");
        let local_declarations = result
            .declarations
            .iter()
            .filter(|row| {
                row.symbol
                    .as_str()
                    .starts_with(&format!("{module}#choose/local"))
            })
            .map(|row| (row.symbol.as_str().to_owned(), row.source.as_str()))
            .collect::<BTreeSet<_>>();
        assert_eq!(
            local_declarations,
            BTreeSet::from([
                (format!("{module}#choose/local%230"), "local = 1"),
                (format!("{module}#choose/local%231"), "local = 2"),
                (format!("{module}#choose/local%232"), "local = 3"),
            ]),
            "{path}"
        );
    }
}

fn ecmascript_binding_publication(
    variant: usize,
    source: &str,
    declarations: &[(&str, usize, &str)],
    expected_reads: &[(&str, usize, &str)],
) {
    let (shipped, language, path, selector) = [
        (
            ShippedLanguage::TypeScript,
            "typescript",
            "index.ts",
            "types",
        ),
        (
            ShippedLanguage::TypeScriptTsx,
            "typescript",
            "index.tsx",
            "types",
        ),
        (
            ShippedLanguage::JavaScript,
            "javascript",
            "index.mjs",
            "main",
        ),
    ][variant];
    let metadata =
        format!(r#"{{"name":"beacon","version":"1.0.0","type":"module","{selector}":"./{path}"}}"#);
    let result = fixture::package_result_with_metadata(
        shipped,
        vec![(path, source)],
        None,
        Some(("package.json", &metadata)),
    )
    .expect("admitted bindings")
    .publication()
    .clone();
    result.validate_facts().expect("valid binding publication");
    let module = format!("rift://symbol/{language}/beacon");
    let expected = expected_reads
        .iter()
        .map(|(name, occurrence, target)| {
            read(
                &module,
                "choose",
                &format!("choose/{target}"),
                site(source, name, *occurrence),
            )
        })
        .collect::<BTreeSet<_>>();
    assert_eq!(reads(&result), expected, "{path}");
    let actual = result
        .declarations
        .iter()
        .filter(|row| {
            row.symbol
                .as_str()
                .starts_with(&format!("{module}#choose/"))
        })
        .map(|row| {
            (
                row.symbol.as_str().to_owned(),
                row.range.start,
                row.range.end,
                row.source.as_str(),
            )
        })
        .collect::<BTreeSet<_>>();
    let expected = declarations
        .iter()
        .map(|(name, occurrence, target)| {
            let (start, end) = site(source, name, *occurrence);
            (format!("{module}#choose/{target}"), start, end, *name)
        })
        .collect::<BTreeSet<_>>();
    assert_eq!(actual, expected, "{path}");
}

fn ecmascript_loop_bindings(variant: usize) {
    const SOURCE: &str = concat!(
        "export function choose() {\n",
        "  for (const value of values) { void value; { for (let value in object) { void value; } } void value; }\n",
        "  for (const value in object) { void value; }\n",
        "}\n",
    );
    ecmascript_binding_publication(
        variant,
        SOURCE,
        &[
            ("value", 0, "value%230"),
            ("value", 2, "value%231"),
            ("value", 5, "value%232"),
        ],
        &[
            ("value", 1, "value%230"),
            ("value", 3, "value%231"),
            ("value", 4, "value%230"),
            ("value", 6, "value%232"),
        ],
    );
}

fn ecmascript_var_loop_bindings(variant: usize) {
    const SOURCE: &str = concat!(
        "export function choose() {\n",
        "  for (var item of values) { void item; }\n",
        "  void item;\n",
        "  for (const item of values) { void item; }\n",
        "  for (var item in object) { void item; }\n",
        "  void item;\n",
        "}\n",
    );
    ecmascript_binding_publication(
        variant,
        SOURCE,
        &[
            ("item", 0, "item%230"),
            ("item", 3, "item%231"),
            ("item", 5, "item%230"),
        ],
        &[
            ("item", 1, "item%230"),
            ("item", 2, "item%230"),
            ("item", 4, "item%231"),
            ("item", 6, "item%230"),
            ("item", 7, "item%230"),
        ],
    );
}

fn ecmascript_destructured_bindings(variant: usize) {
    const SOURCE: &str = concat!(
        "export function choose() {\n",
        "  const { a, b: c, ...rest } = o; void a; void c; void rest;\n",
        "  const [x, , y = 1] = q; void x; void y;\n",
        "  { const { a, nest: { deep }, arr: [item] } = o; void a; void deep; void item; } void a;\n",
        "  try {} catch ({ message, cause: { detail }, ...extra }) { void message; void detail; void extra; }\n",
        "  try {} catch ([message = 1]) { void message; }\n",
        "  for (const { piece } of values) { void piece; }\n",
        "}\n",
    );
    ecmascript_binding_publication(
        variant,
        SOURCE,
        &[
            ("a", 0, "a%230"),
            ("c", 0, "c"),
            ("rest", 0, "rest"),
            ("x", 0, "x"),
            ("y", 0, "y"),
            ("a", 2, "a%231"),
            ("deep", 0, "deep"),
            ("item", 0, "item"),
            ("message", 0, "message%230"),
            ("detail", 0, "detail"),
            ("extra", 0, "extra"),
            ("message", 2, "message%231"),
            ("piece", 0, "piece"),
        ],
        &[
            ("a", 1, "a%230"),
            ("c", 1, "c"),
            ("rest", 1, "rest"),
            ("x", 1, "x"),
            ("y", 1, "y"),
            ("a", 3, "a%231"),
            ("deep", 1, "deep"),
            ("item", 1, "item"),
            ("a", 4, "a%230"),
            ("message", 1, "message%230"),
            ("detail", 1, "detail"),
            ("extra", 1, "extra"),
            ("message", 3, "message%231"),
            ("piece", 1, "piece"),
        ],
    );
}

#[test]
fn package_typescript_loop_bindings() {
    ecmascript_loop_bindings(0);
}
#[test]
fn package_typescript_tsx_loop_bindings() {
    ecmascript_loop_bindings(1);
}
#[test]
fn package_javascript_loop_bindings() {
    ecmascript_loop_bindings(2);
}
#[test]
fn package_typescript_var_loop_bindings() {
    ecmascript_var_loop_bindings(0);
}
#[test]
fn package_typescript_tsx_var_loop_bindings() {
    ecmascript_var_loop_bindings(1);
}
#[test]
fn package_javascript_var_loop_bindings() {
    ecmascript_var_loop_bindings(2);
}
#[test]
fn package_typescript_destructured_bindings() {
    ecmascript_destructured_bindings(0);
}
#[test]
fn package_typescript_tsx_destructured_bindings() {
    ecmascript_destructured_bindings(1);
}
#[test]
fn package_javascript_destructured_bindings() {
    ecmascript_destructured_bindings(2);
}

fn ecmascript_parameter_block_shadow(variant: usize) {
    const SOURCE: &str = "export function choose(value) { void value; { let value = 1; void value; { let value = 2; void value; } void value; } return value; }";
    let typed = SOURCE.replace("choose(value)", "choose(value: number)");
    let sources = if variant < 2 {
        vec![SOURCE, typed.as_str()]
    } else {
        vec![SOURCE]
    };
    for source in sources {
        ecmascript_shadow_publication(
            variant,
            source,
            &[
                ("value", 0, "choose/value%230"),
                ("value = 1", 0, "choose/value%231"),
                ("value = 2", 0, "choose/value%232"),
            ],
            &[
                ("choose", "value", 1, "choose/value%230"),
                ("choose", "value", 3, "choose/value%231"),
                ("choose", "value", 5, "choose/value%232"),
                ("choose", "value", 6, "choose/value%231"),
                ("choose", "value", 7, "choose/value%230"),
            ],
        );
    }
}

fn ecmascript_method_parameter_block_shadow(variant: usize) {
    const SOURCE: &str =
        "export const holder = { pick(value) { { let value = 1; void value; } return value; } };";
    ecmascript_shadow_publication(
        variant,
        SOURCE,
        &[
            ("value", 0, "holder/pick/value%230"),
            ("value = 1", 0, "holder/pick/value%231"),
        ],
        &[
            ("holder/pick", "value", 2, "holder/pick/value%231"),
            ("holder/pick", "value", 3, "holder/pick/value%230"),
        ],
    );
}

fn ecmascript_module_block_shadow(variant: usize) {
    const SOURCE: &str = "const value = 1; { let value = 2; void value; { const value = 3; void value; } void value; } export const result = value;";
    ecmascript_shadow_publication(
        variant,
        SOURCE,
        &[
            ("value = 1", 0, "value%230"),
            ("value = 2", 0, "value%231"),
            ("value = 3", 0, "value%232"),
        ],
        &[
            ("", "value", 2, "value%231"),
            ("", "value", 4, "value%232"),
            ("", "value", 5, "value%231"),
            ("result", "value", 6, "value%230"),
        ],
    );
}

fn ecmascript_shadow_publication(
    variant: usize,
    source: &str,
    declarations: &[(&str, usize, &str)],
    expected_reads: &[(&str, &str, usize, &str)],
) {
    ecmascript_shadow_modules(
        variant,
        source,
        declarations,
        expected_reads,
        &[false, true],
    );
}

fn ecmascript_shadow_modules(
    variant: usize,
    source: &str,
    declarations: &[(&str, usize, &str)],
    expected_reads: &[(&str, &str, usize, &str)],
    modules: &[bool],
) -> Vec<(PackagePublication, String)> {
    let mut published = Vec::new();
    let (shipped, language, path, selector) = [
        (
            ShippedLanguage::TypeScript,
            "typescript",
            "index.ts",
            "types",
        ),
        (
            ShippedLanguage::TypeScriptTsx,
            "typescript",
            "index.tsx",
            "types",
        ),
        (
            ShippedLanguage::JavaScript,
            "javascript",
            "index.mjs",
            "main",
        ),
    ][variant];
    for &internal in modules {
        let entry = if internal {
            "entry".to_owned() + &path[path.find('.').expect("extension")..]
        } else {
            path.to_owned()
        };
        let forwarding = format!("export * from './{path}';");
        let sources = if internal {
            vec![(entry.as_str(), forwarding.as_str()), (path, source)]
        } else {
            vec![(path, source)]
        };
        let metadata = format!(
            r#"{{"name":"beacon","version":"1.0.0","type":"module","{selector}":"./{entry}"}}"#
        );
        let result = fixture::package_result_with_metadata(
            shipped,
            sources,
            None,
            Some(("package.json", &metadata)),
        )
        .expect("admitted shadows")
        .publication()
        .clone();
        result.validate_facts().expect("valid shadow publication");
        let suffix = if internal {
            format!("/{path}")
        } else {
            String::new()
        };
        let module = format!("rift://symbol/{language}/beacon{suffix}");
        let actual = result
            .declarations
            .iter()
            .filter(|row| {
                declarations.iter().any(|(text, _, _)| row.source == *text)
                    || row.source.starts_with("value")
                    || row.source.starts_with("function value")
                    || row.source.starts_with("class value")
                    || row.source.starts_with("get value")
                    || row.source.starts_with("set value")
            })
            .map(|row| {
                (
                    row.symbol.as_str().to_owned(),
                    row.range.start,
                    row.range.end,
                    row.source.clone(),
                )
            })
            .collect::<BTreeSet<_>>();
        let expected = declarations
            .iter()
            .map(|(text, occurrence, target)| {
                let (start, end) = site(source, text, *occurrence);
                (format!("{module}#{target}"), start, end, (*text).to_owned())
            })
            .collect::<BTreeSet<_>>();
        assert_eq!(actual, expected, "{path} declarations, internal {internal}");
        let expected = expected_reads
            .iter()
            .map(|(owner, name, occurrence, target)| {
                let mut row = read(&module, owner, target, site(source, name, *occurrence));
                if owner.is_empty() {
                    row.0 = module.clone();
                }
                row
            })
            .collect::<BTreeSet<_>>();
        assert_eq!(
            reads(&result),
            expected,
            "{path} reads, internal {internal}"
        );
        published.push((result, module));
    }
    published
}

/// Asserts the object is a private local owned by the module's first callback, with one
/// written declaration.
fn assert_callback_local(publication: &PackagePublication, module: &str, name: &str) {
    let local = format!("{module}#{name}");
    let object = publication
        .objects
        .iter()
        .find(|object| object.fqdn.as_ref().map(SymbolAddress::as_str) == Some(local.as_str()))
        .expect("callback local object");
    assert!(object.document_local, "{local}");
    assert_eq!(
        object.container.as_ref().map(SymbolAddress::as_str),
        Some(format!("{module}#$callback%230").as_str()),
        "{local}"
    );
    let rows = publication
        .declarations
        .iter()
        .filter(|row| row.symbol.as_str() == local)
        .collect::<Vec<_>>();
    let [row] = rows.as_slice() else {
        panic!("one callback local declaration of {local}");
    };
    assert!(!row.public && row.source_complete, "{local}");
}

#[test]
fn package_typescript_parameter_block_shadow() {
    ecmascript_parameter_block_shadow(0);
}
#[test]
fn package_typescript_tsx_parameter_block_shadow() {
    ecmascript_parameter_block_shadow(1);
}
#[test]
fn package_javascript_parameter_block_shadow() {
    ecmascript_parameter_block_shadow(2);
}
#[test]
fn package_typescript_module_block_shadow() {
    ecmascript_module_block_shadow(0);
}
#[test]
fn package_typescript_tsx_module_block_shadow() {
    ecmascript_module_block_shadow(1);
}
#[test]
fn package_javascript_module_block_shadow() {
    ecmascript_module_block_shadow(2);
}
#[test]
fn package_typescript_method_parameter_block_shadow() {
    ecmascript_method_parameter_block_shadow(0);
}
#[test]
fn package_typescript_tsx_method_parameter_block_shadow() {
    ecmascript_method_parameter_block_shadow(1);
}
#[test]
fn package_javascript_method_parameter_block_shadow() {
    ecmascript_method_parameter_block_shadow(2);
}

#[test]
fn package_typescript_shadow_1619_expression() {
    ecmascript_shadow_publication(
        0,
        "export const choose = function (value) { { let value = 1; void value; } return value; };",
        &[
            ("value", 0, "choose/value%230"),
            ("value = 1", 0, "choose/value%231"),
        ],
        &[
            ("choose", "value", 2, "choose/value%231"),
            ("choose", "value", 3, "choose/value%230"),
        ],
    );
}

#[test]
fn package_tsx_shadow_1619_expression() {
    ecmascript_shadow_publication(
        1,
        "export const choose = function (value) { { let value = 1; void value; } return value; };",
        &[
            ("value", 0, "choose/value%230"),
            ("value = 1", 0, "choose/value%231"),
        ],
        &[
            ("choose", "value", 2, "choose/value%231"),
            ("choose", "value", 3, "choose/value%230"),
        ],
    );
}

#[test]
fn package_javascript_shadow_1619_expression() {
    ecmascript_shadow_publication(
        2,
        "export const choose = function (value) { { let value = 1; void value; } return value; };",
        &[
            ("value", 0, "choose/value%230"),
            ("value = 1", 0, "choose/value%231"),
        ],
        &[
            ("choose", "value", 2, "choose/value%231"),
            ("choose", "value", 3, "choose/value%230"),
        ],
    );
}

#[test]
fn package_typescript_shadow_1619_arrow() {
    ecmascript_shadow_publication(
        0,
        "export const choose = (value) => { { let value = 1; void value; } return value; };",
        &[
            ("value", 0, "choose/value%230"),
            ("value = 1", 0, "choose/value%231"),
        ],
        &[
            ("choose", "value", 2, "choose/value%231"),
            ("choose", "value", 3, "choose/value%230"),
        ],
    );
}

#[test]
fn package_tsx_shadow_1619_arrow() {
    ecmascript_shadow_publication(
        1,
        "export const choose = (value) => { { let value = 1; void value; } return value; };",
        &[
            ("value", 0, "choose/value%230"),
            ("value = 1", 0, "choose/value%231"),
        ],
        &[
            ("choose", "value", 2, "choose/value%231"),
            ("choose", "value", 3, "choose/value%230"),
        ],
    );
}

#[test]
fn package_javascript_shadow_1619_arrow() {
    ecmascript_shadow_publication(
        2,
        "export const choose = (value) => { { let value = 1; void value; } return value; };",
        &[
            ("value", 0, "choose/value%230"),
            ("value = 1", 0, "choose/value%231"),
        ],
        &[
            ("choose", "value", 2, "choose/value%231"),
            ("choose", "value", 3, "choose/value%230"),
        ],
    );
}

#[test]
fn package_typescript_shadow_1619_default() {
    ecmascript_shadow_publication(
        0,
        "export default function (value) { { let value = 1; void value; } return value; }",
        &[
            ("value", 0, "default/value%230"),
            ("value = 1", 0, "default/value%231"),
        ],
        &[
            ("default", "value", 2, "default/value%231"),
            ("default", "value", 3, "default/value%230"),
        ],
    );
}

#[test]
fn package_tsx_shadow_1619_default() {
    ecmascript_shadow_publication(
        1,
        "export default function (value) { { let value = 1; void value; } return value; }",
        &[
            ("value", 0, "default/value%230"),
            ("value = 1", 0, "default/value%231"),
        ],
        &[
            ("default", "value", 2, "default/value%231"),
            ("default", "value", 3, "default/value%230"),
        ],
    );
}

#[test]
fn package_javascript_shadow_1619_default() {
    ecmascript_shadow_publication(
        2,
        "export default function (value) { { let value = 1; void value; } return value; }",
        &[
            ("value", 0, "default/value%230"),
            ("value = 1", 0, "default/value%231"),
        ],
        &[
            ("default", "value", 2, "default/value%231"),
            ("default", "value", 3, "default/value%230"),
        ],
    );
}

#[test]
fn package_typescript_shadow_1619_object() {
    ecmascript_shadow_publication(
        0,
        "export function choose({ value }) { { let value = 1; void value; } return value; }",
        &[
            ("value", 0, "choose/value%230"),
            ("value = 1", 0, "choose/value%231"),
        ],
        &[
            ("choose", "value", 2, "choose/value%231"),
            ("choose", "value", 3, "choose/value%230"),
        ],
    );
}

#[test]
fn package_tsx_shadow_1619_object() {
    ecmascript_shadow_publication(
        1,
        "export function choose({ value }) { { let value = 1; void value; } return value; }",
        &[
            ("value", 0, "choose/value%230"),
            ("value = 1", 0, "choose/value%231"),
        ],
        &[
            ("choose", "value", 2, "choose/value%231"),
            ("choose", "value", 3, "choose/value%230"),
        ],
    );
}

#[test]
fn package_javascript_shadow_1619_object() {
    ecmascript_shadow_publication(
        2,
        "export function choose({ value }) { { let value = 1; void value; } return value; }",
        &[
            ("value", 0, "choose/value%230"),
            ("value = 1", 0, "choose/value%231"),
        ],
        &[
            ("choose", "value", 2, "choose/value%231"),
            ("choose", "value", 3, "choose/value%230"),
        ],
    );
}

#[test]
fn package_typescript_shadow_1619_array() {
    ecmascript_shadow_publication(
        0,
        "export function choose([value]) { { let value = 1; void value; } return value; }",
        &[
            ("value", 0, "choose/value%230"),
            ("value = 1", 0, "choose/value%231"),
        ],
        &[
            ("choose", "value", 2, "choose/value%231"),
            ("choose", "value", 3, "choose/value%230"),
        ],
    );
}

#[test]
fn package_tsx_shadow_1619_array() {
    ecmascript_shadow_publication(
        1,
        "export function choose([value]) { { let value = 1; void value; } return value; }",
        &[
            ("value", 0, "choose/value%230"),
            ("value = 1", 0, "choose/value%231"),
        ],
        &[
            ("choose", "value", 2, "choose/value%231"),
            ("choose", "value", 3, "choose/value%230"),
        ],
    );
}

#[test]
fn package_javascript_shadow_1619_array() {
    ecmascript_shadow_publication(
        2,
        "export function choose([value]) { { let value = 1; void value; } return value; }",
        &[
            ("value", 0, "choose/value%230"),
            ("value = 1", 0, "choose/value%231"),
        ],
        &[
            ("choose", "value", 2, "choose/value%231"),
            ("choose", "value", 3, "choose/value%230"),
        ],
    );
}

#[test]
fn package_typescript_shadow_1619_single_arrow() {
    ecmascript_shadow_publication(
        0,
        "export const choose = value => { { let value = 1; void value; } return value; };",
        &[
            ("value", 0, "choose/value%230"),
            ("value = 1", 0, "choose/value%231"),
        ],
        &[
            ("choose", "value", 2, "choose/value%231"),
            ("choose", "value", 3, "choose/value%230"),
        ],
    );
}

#[test]
fn package_typescript_shadow_1619_expression_object() {
    ecmascript_shadow_publication(
        0,
        "export const choose = function ({ value }) { { let value = 1; void value; } return value; };",
        &[
            ("value", 0, "choose/value%230"),
            ("value = 1", 0, "choose/value%231"),
        ],
        &[
            ("choose", "value", 2, "choose/value%231"),
            ("choose", "value", 3, "choose/value%230"),
        ],
    );
}

#[test]
fn package_typescript_shadow_1619_arrow_array() {
    ecmascript_shadow_publication(
        0,
        "export const choose = ([value]) => { { let value = 1; void value; } return value; };",
        &[
            ("value", 0, "choose/value%230"),
            ("value = 1", 0, "choose/value%231"),
        ],
        &[
            ("choose", "value", 2, "choose/value%231"),
            ("choose", "value", 3, "choose/value%230"),
        ],
    );
}

#[test]
fn package_typescript_shadow_1619_generator() {
    ecmascript_shadow_publication(
        0,
        "export function* choose(value) { { let value = 1; void value; } return value; }",
        &[
            ("value", 0, "choose/value%230"),
            ("value = 1", 0, "choose/value%231"),
        ],
        &[
            ("choose", "value", 2, "choose/value%231"),
            ("choose", "value", 3, "choose/value%230"),
        ],
    );
}

#[test]
fn package_tsx_shadow_1619_single_arrow() {
    ecmascript_shadow_publication(
        1,
        "export const choose = value => { { let value = 1; void value; } return value; };",
        &[
            ("value", 0, "choose/value%230"),
            ("value = 1", 0, "choose/value%231"),
        ],
        &[
            ("choose", "value", 2, "choose/value%231"),
            ("choose", "value", 3, "choose/value%230"),
        ],
    );
}

#[test]
fn package_tsx_shadow_1619_expression_object() {
    ecmascript_shadow_publication(
        1,
        "export const choose = function ({ value }) { { let value = 1; void value; } return value; };",
        &[
            ("value", 0, "choose/value%230"),
            ("value = 1", 0, "choose/value%231"),
        ],
        &[
            ("choose", "value", 2, "choose/value%231"),
            ("choose", "value", 3, "choose/value%230"),
        ],
    );
}

#[test]
fn package_tsx_shadow_1619_arrow_array() {
    ecmascript_shadow_publication(
        1,
        "export const choose = ([value]) => { { let value = 1; void value; } return value; };",
        &[
            ("value", 0, "choose/value%230"),
            ("value = 1", 0, "choose/value%231"),
        ],
        &[
            ("choose", "value", 2, "choose/value%231"),
            ("choose", "value", 3, "choose/value%230"),
        ],
    );
}

#[test]
fn package_tsx_shadow_1619_generator() {
    ecmascript_shadow_publication(
        1,
        "export function* choose(value) { { let value = 1; void value; } return value; }",
        &[
            ("value", 0, "choose/value%230"),
            ("value = 1", 0, "choose/value%231"),
        ],
        &[
            ("choose", "value", 2, "choose/value%231"),
            ("choose", "value", 3, "choose/value%230"),
        ],
    );
}

#[test]
fn package_javascript_shadow_1619_single_arrow() {
    ecmascript_shadow_publication(
        2,
        "export const choose = value => { { let value = 1; void value; } return value; };",
        &[
            ("value", 0, "choose/value%230"),
            ("value = 1", 0, "choose/value%231"),
        ],
        &[
            ("choose", "value", 2, "choose/value%231"),
            ("choose", "value", 3, "choose/value%230"),
        ],
    );
}

#[test]
fn package_javascript_shadow_1619_expression_object() {
    ecmascript_shadow_publication(
        2,
        "export const choose = function ({ value }) { { let value = 1; void value; } return value; };",
        &[
            ("value", 0, "choose/value%230"),
            ("value = 1", 0, "choose/value%231"),
        ],
        &[
            ("choose", "value", 2, "choose/value%231"),
            ("choose", "value", 3, "choose/value%230"),
        ],
    );
}

#[test]
fn package_javascript_shadow_1619_arrow_array() {
    ecmascript_shadow_publication(
        2,
        "export const choose = ([value]) => { { let value = 1; void value; } return value; };",
        &[
            ("value", 0, "choose/value%230"),
            ("value = 1", 0, "choose/value%231"),
        ],
        &[
            ("choose", "value", 2, "choose/value%231"),
            ("choose", "value", 3, "choose/value%230"),
        ],
    );
}

#[test]
fn package_javascript_shadow_1619_generator() {
    ecmascript_shadow_publication(
        2,
        "export function* choose(value) { { let value = 1; void value; } return value; }",
        &[
            ("value", 0, "choose/value%230"),
            ("value = 1", 0, "choose/value%231"),
        ],
        &[
            ("choose", "value", 2, "choose/value%231"),
            ("choose", "value", 3, "choose/value%230"),
        ],
    );
}

#[test]
fn package_typescript_shadow_1620_function() {
    ecmascript_shadow_publication(
        0,
        "export function choose(value) { { function value() {} void value; } return value; }",
        &[
            ("value", 0, "choose/value%230"),
            ("function value() {}", 0, "choose/value%231"),
        ],
        &[
            ("choose", "value", 2, "choose/value%231"),
            ("choose", "value", 3, "choose/value%230"),
        ],
    );
}

#[test]
fn package_tsx_shadow_1620_function() {
    ecmascript_shadow_publication(
        1,
        "export function choose(value) { { function value() {} void value; } return value; }",
        &[
            ("value", 0, "choose/value%230"),
            ("function value() {}", 0, "choose/value%231"),
        ],
        &[
            ("choose", "value", 2, "choose/value%231"),
            ("choose", "value", 3, "choose/value%230"),
        ],
    );
}

#[test]
fn package_javascript_shadow_1620_function() {
    ecmascript_shadow_publication(
        2,
        "export function choose(value) { { function value() {} void value; } return value; }",
        &[
            ("value", 0, "choose/value%230"),
            ("function value() {}", 0, "choose/value%231"),
        ],
        &[
            ("choose", "value", 2, "choose/value%231"),
            ("choose", "value", 3, "choose/value%230"),
        ],
    );
}

#[test]
fn package_typescript_shadow_1620_class() {
    ecmascript_shadow_publication(
        0,
        "export function choose(value) { { class value {} void value; } return value; }",
        &[
            ("value", 0, "choose/value%230"),
            ("class value {}", 0, "choose/value%231"),
        ],
        &[
            ("choose", "value", 2, "choose/value%231"),
            ("choose", "value", 3, "choose/value%230"),
        ],
    );
}

#[test]
fn package_tsx_shadow_1620_class() {
    ecmascript_shadow_publication(
        1,
        "export function choose(value) { { class value {} void value; } return value; }",
        &[
            ("value", 0, "choose/value%230"),
            ("class value {}", 0, "choose/value%231"),
        ],
        &[
            ("choose", "value", 2, "choose/value%231"),
            ("choose", "value", 3, "choose/value%230"),
        ],
    );
}

#[test]
fn package_javascript_shadow_1620_class() {
    ecmascript_shadow_publication(
        2,
        "export function choose(value) { { class value {} void value; } return value; }",
        &[
            ("value", 0, "choose/value%230"),
            ("class value {}", 0, "choose/value%231"),
        ],
        &[
            ("choose", "value", 2, "choose/value%231"),
            ("choose", "value", 3, "choose/value%230"),
        ],
    );
}

#[test]
fn package_typescript_shadow_1620_module_class() {
    ecmascript_shadow_publication(
        0,
        "const value = 1; { class value {} void value; } export const result = value;",
        &[
            ("value = 1", 0, "value%230"),
            ("class value {}", 0, "value%231"),
        ],
        &[
            ("", "value", 2, "value%231"),
            ("result", "value", 3, "value%230"),
        ],
    );
}

#[test]
fn package_tsx_shadow_1620_module_class() {
    ecmascript_shadow_publication(
        1,
        "const value = 1; { class value {} void value; } export const result = value;",
        &[
            ("value = 1", 0, "value%230"),
            ("class value {}", 0, "value%231"),
        ],
        &[
            ("", "value", 2, "value%231"),
            ("result", "value", 3, "value%230"),
        ],
    );
}

#[test]
fn package_javascript_shadow_1620_module_class() {
    ecmascript_shadow_publication(
        2,
        "const value = 1; { class value {} void value; } export const result = value;",
        &[
            ("value = 1", 0, "value%230"),
            ("class value {}", 0, "value%231"),
        ],
        &[
            ("", "value", 2, "value%231"),
            ("result", "value", 3, "value%230"),
        ],
    );
}

#[test]
fn package_typescript_shadow_1620_module_catch() {
    ecmascript_shadow_publication(
        0,
        "const value = 1; try {} catch (value) { void value; } export const result = value;",
        &[("value = 1", 0, "value%230"), ("value", 1, "value%231")],
        &[
            ("", "value", 2, "value%231"),
            ("result", "value", 3, "value%230"),
        ],
    );
}

#[test]
fn package_tsx_shadow_1620_module_catch() {
    ecmascript_shadow_publication(
        1,
        "const value = 1; try {} catch (value) { void value; } export const result = value;",
        &[("value = 1", 0, "value%230"), ("value", 1, "value%231")],
        &[
            ("", "value", 2, "value%231"),
            ("result", "value", 3, "value%230"),
        ],
    );
}

#[test]
fn package_javascript_shadow_1620_module_catch() {
    ecmascript_shadow_publication(
        2,
        "const value = 1; try {} catch (value) { void value; } export const result = value;",
        &[("value = 1", 0, "value%230"), ("value", 1, "value%231")],
        &[
            ("", "value", 2, "value%231"),
            ("result", "value", 3, "value%230"),
        ],
    );
}

#[test]
fn package_typescript_binding_1621_parameter_entry() {
    ecmascript_shadow_modules(
        0,
        "export function pick(value) { var value = 2; return value; }",
        &[("value", 0, "pick/value"), ("value = 2", 0, "pick/value")],
        &[("pick", "value", 2, "pick/value")],
        &[false],
    );
}

#[test]
fn package_typescript_binding_1621_parameter_internal() {
    ecmascript_shadow_modules(
        0,
        "export function pick(value) { var value = 2; return value; }",
        &[("value", 0, "pick/value"), ("value = 2", 0, "pick/value")],
        &[("pick", "value", 2, "pick/value")],
        &[true],
    );
}

#[test]
fn package_tsx_binding_1621_parameter_entry() {
    ecmascript_shadow_modules(
        1,
        "export function pick(value) { var value = 2; return value; }",
        &[("value", 0, "pick/value"), ("value = 2", 0, "pick/value")],
        &[("pick", "value", 2, "pick/value")],
        &[false],
    );
}

#[test]
fn package_tsx_binding_1621_parameter_internal() {
    ecmascript_shadow_modules(
        1,
        "export function pick(value) { var value = 2; return value; }",
        &[("value", 0, "pick/value"), ("value = 2", 0, "pick/value")],
        &[("pick", "value", 2, "pick/value")],
        &[true],
    );
}

#[test]
fn package_javascript_binding_1621_parameter_entry() {
    ecmascript_shadow_modules(
        2,
        "export function pick(value) { var value = 2; return value; }",
        &[("value", 0, "pick/value"), ("value = 2", 0, "pick/value")],
        &[("pick", "value", 2, "pick/value")],
        &[false],
    );
}

#[test]
fn package_javascript_binding_1621_parameter_internal() {
    ecmascript_shadow_modules(
        2,
        "export function pick(value) { var value = 2; return value; }",
        &[("value", 0, "pick/value"), ("value = 2", 0, "pick/value")],
        &[("pick", "value", 2, "pick/value")],
        &[true],
    );
}

#[test]
fn package_typescript_binding_1621_block_var_entry() {
    ecmascript_shadow_modules(
        0,
        "export function pick(value) { { var value = 2; void value; } return value; }",
        &[("value", 0, "pick/value"), ("value = 2", 0, "pick/value")],
        &[
            ("pick", "value", 2, "pick/value"),
            ("pick", "value", 3, "pick/value"),
        ],
        &[false],
    );
}

#[test]
fn package_typescript_binding_1621_block_var_internal() {
    ecmascript_shadow_modules(
        0,
        "export function pick(value) { { var value = 2; void value; } return value; }",
        &[("value", 0, "pick/value"), ("value = 2", 0, "pick/value")],
        &[
            ("pick", "value", 2, "pick/value"),
            ("pick", "value", 3, "pick/value"),
        ],
        &[true],
    );
}

#[test]
fn package_tsx_binding_1621_block_var_entry() {
    ecmascript_shadow_modules(
        1,
        "export function pick(value) { { var value = 2; void value; } return value; }",
        &[("value", 0, "pick/value"), ("value = 2", 0, "pick/value")],
        &[
            ("pick", "value", 2, "pick/value"),
            ("pick", "value", 3, "pick/value"),
        ],
        &[false],
    );
}

#[test]
fn package_tsx_binding_1621_block_var_internal() {
    ecmascript_shadow_modules(
        1,
        "export function pick(value) { { var value = 2; void value; } return value; }",
        &[("value", 0, "pick/value"), ("value = 2", 0, "pick/value")],
        &[
            ("pick", "value", 2, "pick/value"),
            ("pick", "value", 3, "pick/value"),
        ],
        &[true],
    );
}

#[test]
fn package_javascript_binding_1621_block_var_entry() {
    ecmascript_shadow_modules(
        2,
        "export function pick(value) { { var value = 2; void value; } return value; }",
        &[("value", 0, "pick/value"), ("value = 2", 0, "pick/value")],
        &[
            ("pick", "value", 2, "pick/value"),
            ("pick", "value", 3, "pick/value"),
        ],
        &[false],
    );
}

#[test]
fn package_javascript_binding_1621_block_var_internal() {
    ecmascript_shadow_modules(
        2,
        "export function pick(value) { { var value = 2; void value; } return value; }",
        &[("value", 0, "pick/value"), ("value = 2", 0, "pick/value")],
        &[
            ("pick", "value", 2, "pick/value"),
            ("pick", "value", 3, "pick/value"),
        ],
        &[true],
    );
}

#[test]
fn package_typescript_binding_1621_module_var_entry() {
    ecmascript_shadow_modules(
        0,
        "\nvar value = 1; { var value = 2; void value; } export const result = value;\n",
        &[("value = 1", 0, "value"), ("value = 2", 0, "value")],
        &[("", "value", 2, "value"), ("result", "value", 3, "value")],
        &[false],
    );
}

#[test]
fn package_typescript_binding_1621_module_var_internal() {
    ecmascript_shadow_modules(
        0,
        "\nvar value = 1; { var value = 2; void value; } export const result = value;\n",
        &[("value = 1", 0, "value"), ("value = 2", 0, "value")],
        &[("", "value", 2, "value"), ("result", "value", 3, "value")],
        &[true],
    );
}

#[test]
fn package_tsx_binding_1621_module_var_entry() {
    ecmascript_shadow_modules(
        1,
        "\nvar value = 1; { var value = 2; void value; } export const result = value;\n",
        &[("value = 1", 0, "value"), ("value = 2", 0, "value")],
        &[("", "value", 2, "value"), ("result", "value", 3, "value")],
        &[false],
    );
}

#[test]
fn package_tsx_binding_1621_module_var_internal() {
    ecmascript_shadow_modules(
        1,
        "\nvar value = 1; { var value = 2; void value; } export const result = value;\n",
        &[("value = 1", 0, "value"), ("value = 2", 0, "value")],
        &[("", "value", 2, "value"), ("result", "value", 3, "value")],
        &[true],
    );
}

#[test]
fn package_javascript_binding_1621_module_var_entry() {
    ecmascript_shadow_modules(
        2,
        "\nvar value = 1; { var value = 2; void value; } export const result = value;\n",
        &[("value = 1", 0, "value"), ("value = 2", 0, "value")],
        &[("", "value", 2, "value"), ("result", "value", 3, "value")],
        &[false],
    );
}

#[test]
fn package_javascript_binding_1621_module_var_internal() {
    ecmascript_shadow_modules(
        2,
        "\nvar value = 1; { var value = 2; void value; } export const result = value;\n",
        &[("value = 1", 0, "value"), ("value = 2", 0, "value")],
        &[("", "value", 2, "value"), ("result", "value", 3, "value")],
        &[true],
    );
}

#[test]
fn package_typescript_binding_1622_direct_entry() {
    ecmascript_shadow_modules(
        0,
        "export const value = 1; { const value = 2; void value; } export const result = value;",
        &[("value = 1", 0, "value"), ("value = 2", 0, "value%231")],
        &[
            ("", "value", 2, "value%231"),
            ("result", "value", 3, "value"),
        ],
        &[false],
    );
}

#[test]
fn package_typescript_binding_1622_direct_internal() {
    ecmascript_shadow_modules(
        0,
        "export const value = 1; { const value = 2; void value; } export const result = value;",
        &[("value = 1", 0, "value"), ("value = 2", 0, "value%231")],
        &[
            ("", "value", 2, "value%231"),
            ("result", "value", 3, "value"),
        ],
        &[true],
    );
}

#[test]
fn package_tsx_binding_1622_direct_entry() {
    ecmascript_shadow_modules(
        1,
        "export const value = 1; { const value = 2; void value; } export const result = value;",
        &[("value = 1", 0, "value"), ("value = 2", 0, "value%231")],
        &[
            ("", "value", 2, "value%231"),
            ("result", "value", 3, "value"),
        ],
        &[false],
    );
}

#[test]
fn package_tsx_binding_1622_direct_internal() {
    ecmascript_shadow_modules(
        1,
        "export const value = 1; { const value = 2; void value; } export const result = value;",
        &[("value = 1", 0, "value"), ("value = 2", 0, "value%231")],
        &[
            ("", "value", 2, "value%231"),
            ("result", "value", 3, "value"),
        ],
        &[true],
    );
}

#[test]
fn package_javascript_binding_1622_direct_entry() {
    ecmascript_shadow_modules(
        2,
        "export const value = 1; { const value = 2; void value; } export const result = value;",
        &[("value = 1", 0, "value"), ("value = 2", 0, "value%231")],
        &[
            ("", "value", 2, "value%231"),
            ("result", "value", 3, "value"),
        ],
        &[false],
    );
}

#[test]
fn package_javascript_binding_1622_direct_internal() {
    ecmascript_shadow_modules(
        2,
        "export const value = 1; { const value = 2; void value; } export const result = value;",
        &[("value = 1", 0, "value"), ("value = 2", 0, "value%231")],
        &[
            ("", "value", 2, "value%231"),
            ("result", "value", 3, "value"),
        ],
        &[true],
    );
}

#[test]
fn package_typescript_binding_1622_clause_entry() {
    ecmascript_shadow_modules(
        0,
        "const value = 1; { const value = 2; void value; } export { value }; export const result = value;",
        &[("value = 1", 0, "value"), ("value = 2", 0, "value%231")],
        &[
            ("", "value", 2, "value%231"),
            ("result", "value", 4, "value"),
        ],
        &[false],
    );
}

#[test]
fn package_typescript_binding_1622_clause_internal() {
    ecmascript_shadow_modules(
        0,
        "const value = 1; { const value = 2; void value; } export { value }; export const result = value;",
        &[("value = 1", 0, "value"), ("value = 2", 0, "value%231")],
        &[
            ("", "value", 2, "value%231"),
            ("result", "value", 4, "value"),
        ],
        &[true],
    );
}

#[test]
fn package_tsx_binding_1622_clause_entry() {
    ecmascript_shadow_modules(
        1,
        "const value = 1; { const value = 2; void value; } export { value }; export const result = value;",
        &[("value = 1", 0, "value"), ("value = 2", 0, "value%231")],
        &[
            ("", "value", 2, "value%231"),
            ("result", "value", 4, "value"),
        ],
        &[false],
    );
}

#[test]
fn package_tsx_binding_1622_clause_internal() {
    ecmascript_shadow_modules(
        1,
        "const value = 1; { const value = 2; void value; } export { value }; export const result = value;",
        &[("value = 1", 0, "value"), ("value = 2", 0, "value%231")],
        &[
            ("", "value", 2, "value%231"),
            ("result", "value", 4, "value"),
        ],
        &[true],
    );
}

#[test]
fn package_javascript_binding_1622_clause_entry() {
    ecmascript_shadow_modules(
        2,
        "const value = 1; { const value = 2; void value; } export { value }; export const result = value;",
        &[("value = 1", 0, "value"), ("value = 2", 0, "value%231")],
        &[
            ("", "value", 2, "value%231"),
            ("result", "value", 4, "value"),
        ],
        &[false],
    );
}

#[test]
fn package_javascript_binding_1622_clause_internal() {
    ecmascript_shadow_modules(
        2,
        "const value = 1; { const value = 2; void value; } export { value }; export const result = value;",
        &[("value = 1", 0, "value"), ("value = 2", 0, "value%231")],
        &[
            ("", "value", 2, "value%231"),
            ("result", "value", 4, "value"),
        ],
        &[true],
    );
}

#[test]
fn package_typescript_binding_1621_arrow_entry() {
    ecmascript_shadow_modules(
        0,
        "\nexport const pick = (value) => { var value = 2; return value; };\n",
        &[("value", 0, "pick/value"), ("value = 2", 0, "pick/value")],
        &[("pick", "value", 2, "pick/value")],
        &[false],
    );
}

#[test]
fn package_typescript_binding_1621_arrow_internal() {
    ecmascript_shadow_modules(
        0,
        "\nexport const pick = (value) => { var value = 2; return value; };\n",
        &[("value", 0, "pick/value"), ("value = 2", 0, "pick/value")],
        &[("pick", "value", 2, "pick/value")],
        &[true],
    );
}

#[test]
fn package_typescript_binding_1621_expression_entry() {
    ecmascript_shadow_modules(
        0,
        "\nexport const pick = function (value) { var value = 2; return value; };\n",
        &[("value", 0, "pick/value"), ("value = 2", 0, "pick/value")],
        &[("pick", "value", 2, "pick/value")],
        &[false],
    );
}

#[test]
fn package_typescript_binding_1621_expression_internal() {
    ecmascript_shadow_modules(
        0,
        "\nexport const pick = function (value) { var value = 2; return value; };\n",
        &[("value", 0, "pick/value"), ("value = 2", 0, "pick/value")],
        &[("pick", "value", 2, "pick/value")],
        &[true],
    );
}

#[test]
fn package_typescript_binding_1621_method_entry() {
    ecmascript_shadow_modules(
        0,
        "\nexport class Box { pick(value) { var value = 2; return value; } }\n",
        &[
            ("value", 0, "Box/pick/value"),
            ("value = 2", 0, "Box/pick/value"),
        ],
        &[("Box/pick", "value", 2, "Box/pick/value")],
        &[false],
    );
}

#[test]
fn package_typescript_binding_1621_method_internal() {
    ecmascript_shadow_modules(
        0,
        "\nexport class Box { pick(value) { var value = 2; return value; } }\n",
        &[
            ("value", 0, "Box/pick/value"),
            ("value = 2", 0, "Box/pick/value"),
        ],
        &[("Box/pick", "value", 2, "Box/pick/value")],
        &[true],
    );
}

#[test]
fn package_tsx_binding_1621_arrow_entry() {
    ecmascript_shadow_modules(
        1,
        "\nexport const pick = (value) => { var value = 2; return value; };\n",
        &[("value", 0, "pick/value"), ("value = 2", 0, "pick/value")],
        &[("pick", "value", 2, "pick/value")],
        &[false],
    );
}

#[test]
fn package_tsx_binding_1621_arrow_internal() {
    ecmascript_shadow_modules(
        1,
        "\nexport const pick = (value) => { var value = 2; return value; };\n",
        &[("value", 0, "pick/value"), ("value = 2", 0, "pick/value")],
        &[("pick", "value", 2, "pick/value")],
        &[true],
    );
}

#[test]
fn package_tsx_binding_1621_expression_entry() {
    ecmascript_shadow_modules(
        1,
        "\nexport const pick = function (value) { var value = 2; return value; };\n",
        &[("value", 0, "pick/value"), ("value = 2", 0, "pick/value")],
        &[("pick", "value", 2, "pick/value")],
        &[false],
    );
}

#[test]
fn package_tsx_binding_1621_expression_internal() {
    ecmascript_shadow_modules(
        1,
        "\nexport const pick = function (value) { var value = 2; return value; };\n",
        &[("value", 0, "pick/value"), ("value = 2", 0, "pick/value")],
        &[("pick", "value", 2, "pick/value")],
        &[true],
    );
}

#[test]
fn package_tsx_binding_1621_method_entry() {
    ecmascript_shadow_modules(
        1,
        "\nexport class Box { pick(value) { var value = 2; return value; } }\n",
        &[
            ("value", 0, "Box/pick/value"),
            ("value = 2", 0, "Box/pick/value"),
        ],
        &[("Box/pick", "value", 2, "Box/pick/value")],
        &[false],
    );
}

#[test]
fn package_tsx_binding_1621_method_internal() {
    ecmascript_shadow_modules(
        1,
        "\nexport class Box { pick(value) { var value = 2; return value; } }\n",
        &[
            ("value", 0, "Box/pick/value"),
            ("value = 2", 0, "Box/pick/value"),
        ],
        &[("Box/pick", "value", 2, "Box/pick/value")],
        &[true],
    );
}

#[test]
fn package_javascript_binding_1621_arrow_entry() {
    ecmascript_shadow_modules(
        2,
        "\nexport const pick = (value) => { var value = 2; return value; };\n",
        &[("value", 0, "pick/value"), ("value = 2", 0, "pick/value")],
        &[("pick", "value", 2, "pick/value")],
        &[false],
    );
}

#[test]
fn package_javascript_binding_1621_arrow_internal() {
    ecmascript_shadow_modules(
        2,
        "\nexport const pick = (value) => { var value = 2; return value; };\n",
        &[("value", 0, "pick/value"), ("value = 2", 0, "pick/value")],
        &[("pick", "value", 2, "pick/value")],
        &[true],
    );
}

#[test]
fn package_javascript_binding_1621_expression_entry() {
    ecmascript_shadow_modules(
        2,
        "\nexport const pick = function (value) { var value = 2; return value; };\n",
        &[("value", 0, "pick/value"), ("value = 2", 0, "pick/value")],
        &[("pick", "value", 2, "pick/value")],
        &[false],
    );
}

#[test]
fn package_javascript_binding_1621_expression_internal() {
    ecmascript_shadow_modules(
        2,
        "\nexport const pick = function (value) { var value = 2; return value; };\n",
        &[("value", 0, "pick/value"), ("value = 2", 0, "pick/value")],
        &[("pick", "value", 2, "pick/value")],
        &[true],
    );
}

#[test]
fn package_javascript_binding_1621_method_entry() {
    ecmascript_shadow_modules(
        2,
        "\nexport class Box { pick(value) { var value = 2; return value; } }\n",
        &[
            ("value", 0, "Box/pick/value"),
            ("value = 2", 0, "Box/pick/value"),
        ],
        &[("Box/pick", "value", 2, "Box/pick/value")],
        &[false],
    );
}

#[test]
fn package_javascript_binding_1621_method_internal() {
    ecmascript_shadow_modules(
        2,
        "\nexport class Box { pick(value) { var value = 2; return value; } }\n",
        &[
            ("value", 0, "Box/pick/value"),
            ("value = 2", 0, "Box/pick/value"),
        ],
        &[("Box/pick", "value", 2, "Box/pick/value")],
        &[true],
    );
}

#[test]
fn package_typescript_binding_1622_before_direct_entry() {
    ecmascript_shadow_modules(
        0,
        "\n{ let value = 2; void value; } export const value = 1; export const result = value;\n",
        &[("value = 2", 0, "value%230"), ("value = 1", 0, "value")],
        &[
            ("", "value", 1, "value%230"),
            ("result", "value", 3, "value"),
        ],
        &[false],
    );
}

#[test]
fn package_typescript_binding_1622_before_direct_internal() {
    ecmascript_shadow_modules(
        0,
        "\n{ let value = 2; void value; } export const value = 1; export const result = value;\n",
        &[("value = 2", 0, "value%230"), ("value = 1", 0, "value")],
        &[
            ("", "value", 1, "value%230"),
            ("result", "value", 3, "value"),
        ],
        &[true],
    );
}

#[test]
fn package_typescript_binding_1622_before_clause_entry() {
    ecmascript_shadow_modules(
        0,
        "\nexport { value }; { let value = 2; void value; } const value = 1; export const result = value;\n",
        &[("value = 2", 0, "value%230"), ("value = 1", 0, "value")],
        &[
            ("", "value", 2, "value%230"),
            ("result", "value", 4, "value"),
        ],
        &[false],
    );
}

#[test]
fn package_typescript_binding_1622_before_clause_internal() {
    ecmascript_shadow_modules(
        0,
        "\nexport { value }; { let value = 2; void value; } const value = 1; export const result = value;\n",
        &[("value = 2", 0, "value%230"), ("value = 1", 0, "value")],
        &[
            ("", "value", 2, "value%230"),
            ("result", "value", 4, "value"),
        ],
        &[true],
    );
}

#[test]
fn package_tsx_binding_1622_before_direct_entry() {
    ecmascript_shadow_modules(
        1,
        "\n{ let value = 2; void value; } export const value = 1; export const result = value;\n",
        &[("value = 2", 0, "value%230"), ("value = 1", 0, "value")],
        &[
            ("", "value", 1, "value%230"),
            ("result", "value", 3, "value"),
        ],
        &[false],
    );
}

#[test]
fn package_tsx_binding_1622_before_direct_internal() {
    ecmascript_shadow_modules(
        1,
        "\n{ let value = 2; void value; } export const value = 1; export const result = value;\n",
        &[("value = 2", 0, "value%230"), ("value = 1", 0, "value")],
        &[
            ("", "value", 1, "value%230"),
            ("result", "value", 3, "value"),
        ],
        &[true],
    );
}

#[test]
fn package_tsx_binding_1622_before_clause_entry() {
    ecmascript_shadow_modules(
        1,
        "\nexport { value }; { let value = 2; void value; } const value = 1; export const result = value;\n",
        &[("value = 2", 0, "value%230"), ("value = 1", 0, "value")],
        &[
            ("", "value", 2, "value%230"),
            ("result", "value", 4, "value"),
        ],
        &[false],
    );
}

#[test]
fn package_tsx_binding_1622_before_clause_internal() {
    ecmascript_shadow_modules(
        1,
        "\nexport { value }; { let value = 2; void value; } const value = 1; export const result = value;\n",
        &[("value = 2", 0, "value%230"), ("value = 1", 0, "value")],
        &[
            ("", "value", 2, "value%230"),
            ("result", "value", 4, "value"),
        ],
        &[true],
    );
}

#[test]
fn package_javascript_binding_1622_before_direct_entry() {
    ecmascript_shadow_modules(
        2,
        "\n{ let value = 2; void value; } export const value = 1; export const result = value;\n",
        &[("value = 2", 0, "value%230"), ("value = 1", 0, "value")],
        &[
            ("", "value", 1, "value%230"),
            ("result", "value", 3, "value"),
        ],
        &[false],
    );
}

#[test]
fn package_javascript_binding_1622_before_direct_internal() {
    ecmascript_shadow_modules(
        2,
        "\n{ let value = 2; void value; } export const value = 1; export const result = value;\n",
        &[("value = 2", 0, "value%230"), ("value = 1", 0, "value")],
        &[
            ("", "value", 1, "value%230"),
            ("result", "value", 3, "value"),
        ],
        &[true],
    );
}

#[test]
fn package_javascript_binding_1622_before_clause_entry() {
    ecmascript_shadow_modules(
        2,
        "\nexport { value }; { let value = 2; void value; } const value = 1; export const result = value;\n",
        &[("value = 2", 0, "value%230"), ("value = 1", 0, "value")],
        &[
            ("", "value", 2, "value%230"),
            ("result", "value", 4, "value"),
        ],
        &[false],
    );
}

#[test]
fn package_javascript_binding_1622_before_clause_internal() {
    ecmascript_shadow_modules(
        2,
        "\nexport { value }; { let value = 2; void value; } const value = 1; export const result = value;\n",
        &[("value = 2", 0, "value%230"), ("value = 1", 0, "value")],
        &[
            ("", "value", 2, "value%230"),
            ("result", "value", 4, "value"),
        ],
        &[true],
    );
}

#[test]
fn package_typescript_binding_1622_alias_collision_entry() {
    ecmascript_shadow_modules(
        0,
        "\nconst value = 1; const other = 2; { const value = 3; void value; } export { other as value }; export const result = value;\n",
        &[("value = 1", 0, "value%230"), ("value = 3", 0, "value%231")],
        &[
            ("", "value", 2, "value%231"),
            ("result", "value", 4, "value%230"),
        ],
        &[false],
    );
}

#[test]
fn package_typescript_binding_1622_alias_collision_internal() {
    ecmascript_shadow_modules(
        0,
        "\nconst value = 1; const other = 2; { const value = 3; void value; } export { other as value }; export const result = value;\n",
        &[("value = 1", 0, "value%230"), ("value = 3", 0, "value%231")],
        &[
            ("", "value", 2, "value%231"),
            ("result", "value", 4, "value%230"),
        ],
        &[true],
    );
}

#[test]
fn package_tsx_binding_1622_alias_collision_entry() {
    ecmascript_shadow_modules(
        1,
        "\nconst value = 1; const other = 2; { const value = 3; void value; } export { other as value }; export const result = value;\n",
        &[("value = 1", 0, "value%230"), ("value = 3", 0, "value%231")],
        &[
            ("", "value", 2, "value%231"),
            ("result", "value", 4, "value%230"),
        ],
        &[false],
    );
}

#[test]
fn package_tsx_binding_1622_alias_collision_internal() {
    ecmascript_shadow_modules(
        1,
        "\nconst value = 1; const other = 2; { const value = 3; void value; } export { other as value }; export const result = value;\n",
        &[("value = 1", 0, "value%230"), ("value = 3", 0, "value%231")],
        &[
            ("", "value", 2, "value%231"),
            ("result", "value", 4, "value%230"),
        ],
        &[true],
    );
}

#[test]
fn package_javascript_binding_1622_alias_collision_entry() {
    ecmascript_shadow_modules(
        2,
        "\nconst value = 1; const other = 2; { const value = 3; void value; } export { other as value }; export const result = value;\n",
        &[("value = 1", 0, "value%230"), ("value = 3", 0, "value%231")],
        &[
            ("", "value", 2, "value%231"),
            ("result", "value", 4, "value%230"),
        ],
        &[false],
    );
}

#[test]
fn package_javascript_binding_1622_alias_collision_internal() {
    ecmascript_shadow_modules(
        2,
        "\nconst value = 1; const other = 2; { const value = 3; void value; } export { other as value }; export const result = value;\n",
        &[("value = 1", 0, "value%230"), ("value = 3", 0, "value%231")],
        &[
            ("", "value", 2, "value%231"),
            ("result", "value", 4, "value%230"),
        ],
        &[true],
    );
}

#[test]
fn package_typescript_type_literal_1613_function() {
    ecmascript_shadow_publication(
        0,
        "export function choose(options: { value: number }) { const value = options.value; return value; }\n",
        &[
            ("value = options.value", 0, "choose/value"),
            ("value: number", 0, "choose/$type-literal/value"),
        ],
        &[
            ("choose", "options", 1, "choose/options"),
            ("choose", "value", 3, "choose/value"),
        ],
    );
}

#[test]
fn package_typescript_type_literal_1613_arrow() {
    ecmascript_shadow_publication(
        0,
        "export const choose = (options: { value: number }) => { const value = options.value; return value; };\n",
        &[
            ("value = options.value", 0, "choose/value"),
            ("value: number", 0, "choose/$type-literal/value"),
        ],
        &[
            ("choose", "options", 1, "choose/options"),
            ("choose", "value", 3, "choose/value"),
        ],
    );
}

#[test]
fn package_typescript_type_literal_1613_method() {
    ecmascript_shadow_publication(
        0,
        "export class Box { choose(options: { value: number }) { const value = options.value; return value; } }\n",
        &[
            ("value = options.value", 0, "Box/choose/value"),
            ("value: number", 0, "Box/choose/$type-literal/value"),
        ],
        &[
            ("Box/choose", "options", 1, "Box/choose/options"),
            ("Box/choose", "value", 3, "Box/choose/value"),
        ],
    );
}

#[test]
fn package_typescript_type_literal_1613_variable() {
    ecmascript_shadow_publication(
        0,
        "export function choose(options) { const { value }: { value: number } = options; return value; }\n",
        &[
            ("value", 0, "choose/value"),
            ("value: number", 0, "choose/$type-literal/value"),
        ],
        &[
            ("choose", "options", 1, "choose/options"),
            ("choose", "value", 2, "choose/value"),
        ],
    );
}

#[test]
fn package_typescript_type_literal_1613_nested() {
    ecmascript_shadow_publication(
        0,
        "export function choose(options: { value: { valueDeep: number } }) { return options; }\n",
        &[
            (
                "value: { valueDeep: number }",
                0,
                "choose/$type-literal/value",
            ),
            (
                "valueDeep: number",
                0,
                "choose/$type-literal/value/$type-literal/valueDeep",
            ),
        ],
        &[("choose", "options", 1, "choose/options")],
    );
}

#[test]
fn package_tsx_type_literal_1613_function() {
    ecmascript_shadow_publication(
        1,
        "export function choose(options: { value: number }) { const value = options.value; return value; }\n",
        &[
            ("value = options.value", 0, "choose/value"),
            ("value: number", 0, "choose/$type-literal/value"),
        ],
        &[
            ("choose", "options", 1, "choose/options"),
            ("choose", "value", 3, "choose/value"),
        ],
    );
}

#[test]
fn package_tsx_type_literal_1613_arrow() {
    ecmascript_shadow_publication(
        1,
        "export const choose = (options: { value: number }) => { const value = options.value; return value; };\n",
        &[
            ("value = options.value", 0, "choose/value"),
            ("value: number", 0, "choose/$type-literal/value"),
        ],
        &[
            ("choose", "options", 1, "choose/options"),
            ("choose", "value", 3, "choose/value"),
        ],
    );
}

#[test]
fn package_tsx_type_literal_1613_method() {
    ecmascript_shadow_publication(
        1,
        "export class Box { choose(options: { value: number }) { const value = options.value; return value; } }\n",
        &[
            ("value = options.value", 0, "Box/choose/value"),
            ("value: number", 0, "Box/choose/$type-literal/value"),
        ],
        &[
            ("Box/choose", "options", 1, "Box/choose/options"),
            ("Box/choose", "value", 3, "Box/choose/value"),
        ],
    );
}

#[test]
fn package_tsx_type_literal_1613_variable() {
    ecmascript_shadow_publication(
        1,
        "export function choose(options) { const { value }: { value: number } = options; return value; }\n",
        &[
            ("value", 0, "choose/value"),
            ("value: number", 0, "choose/$type-literal/value"),
        ],
        &[
            ("choose", "options", 1, "choose/options"),
            ("choose", "value", 2, "choose/value"),
        ],
    );
}

#[test]
fn package_tsx_type_literal_1613_nested() {
    ecmascript_shadow_publication(
        1,
        "export function choose(options: { value: { valueDeep: number } }) { return options; }\n",
        &[
            (
                "value: { valueDeep: number }",
                0,
                "choose/$type-literal/value",
            ),
            (
                "valueDeep: number",
                0,
                "choose/$type-literal/value/$type-literal/valueDeep",
            ),
        ],
        &[("choose", "options", 1, "choose/options")],
    );
}

#[test]
fn package_typescript_type_literal_1613_named_types() {
    ecmascript_shadow_publication(
        0,
        "export interface Shape { value: { valueDeep: number } }\nexport type Alias = { value: { valueDeep: number } };\n",
        &[
            ("value: { valueDeep: number }", 0, "Shape/value"),
            ("valueDeep: number", 0, "Shape/value/valueDeep"),
            ("value: { valueDeep: number }", 1, "Alias/value"),
            ("valueDeep: number", 1, "Alias/value/valueDeep"),
        ],
        &[],
    );
}

#[test]
fn package_tsx_type_literal_1613_named_types() {
    ecmascript_shadow_publication(
        1,
        "export interface Shape { value: { valueDeep: number } }\nexport type Alias = { value: { valueDeep: number } };\n",
        &[
            ("value: { valueDeep: number }", 0, "Shape/value"),
            ("valueDeep: number", 0, "Shape/value/valueDeep"),
            ("value: { valueDeep: number }", 1, "Alias/value"),
            ("valueDeep: number", 1, "Alias/value/valueDeep"),
        ],
        &[],
    );
}

#[test]
fn package_typescript_arrow_1618_pattern_parameters() {
    ecmascript_shadow_publication(
        0,
        "export function choose() {\n  const g = ({ value }: any) => value;\n  const k = ({ value }) => value;\n  return [g, k];\n}\n",
        &[
            ("value", 0, "choose/g/value"),
            ("value", 2, "choose/k/value"),
        ],
        &[
            ("choose/g", "value", 1, "choose/g/value"),
            ("choose/k", "value", 3, "choose/k/value"),
            ("choose", "g", 1, "choose/g"),
            ("choose", "k", 1, "choose/k"),
        ],
    );
}

#[test]
fn package_typescript_arrow_1624_plain_parameters() {
    ecmascript_shadow_publication(
        0,
        "export const choose = (value: number) => value;\n",
        &[("value", 0, "choose/value")],
        &[("choose", "value", 1, "choose/value")],
    );
}

#[test]
fn package_tsx_arrow_1618_pattern_parameters() {
    ecmascript_shadow_publication(
        1,
        "export function choose() {\n  const g = ({ value }: any) => value;\n  const k = ({ value }) => value;\n  return [g, k];\n}\n",
        &[
            ("value", 0, "choose/g/value"),
            ("value", 2, "choose/k/value"),
        ],
        &[
            ("choose/g", "value", 1, "choose/g/value"),
            ("choose/k", "value", 3, "choose/k/value"),
            ("choose", "g", 1, "choose/g"),
            ("choose", "k", 1, "choose/k"),
        ],
    );
}

#[test]
fn package_tsx_arrow_1624_plain_parameters() {
    ecmascript_shadow_publication(
        1,
        "export const choose = (value: number) => value;\n",
        &[("value", 0, "choose/value")],
        &[("choose", "value", 1, "choose/value")],
    );
}

#[test]
fn package_typescript_type_literal_1613_constraint() {
    ecmascript_shadow_publication(
        0,
        "export function choose<T extends { value: number }>(options: T) { const value = options.value; return value; }\n",
        &[
            ("value = options.value", 0, "choose/value"),
            ("value: number", 0, "choose/$type-literal/value"),
        ],
        &[
            ("choose", "options", 1, "choose/options"),
            ("choose", "value", 3, "choose/value"),
        ],
    );
}

#[test]
fn package_typescript_type_literal_1613_assertion() {
    ecmascript_shadow_publication(
        0,
        "export function choose(options: unknown) { const { value }: { value: number } = options as { value: number }; return value; }\n",
        &[
            ("value", 0, "choose/value"),
            ("value: number", 0, "choose/$type-literal/value"),
            ("value: number", 1, "choose/$type-literal/value"),
        ],
        &[
            ("choose", "options", 1, "choose/options"),
            ("choose", "value", 3, "choose/value"),
        ],
    );
}

#[test]
fn package_typescript_type_literal_1613_satisfies() {
    ecmascript_shadow_publication(
        0,
        "export function choose() { const options = { value: 1 } satisfies { value: number }; return options; }\n",
        &[
            ("value: 1", 0, "choose/options/value"),
            ("value: number", 0, "choose/options/$type-literal/value"),
        ],
        &[("choose", "options", 1, "choose/options")],
    );
}

#[test]
fn package_tsx_type_literal_1613_constraint() {
    ecmascript_shadow_publication(
        1,
        "export function choose<T extends { value: number }>(options: T) { const value = options.value; return value; }\n",
        &[
            ("value = options.value", 0, "choose/value"),
            ("value: number", 0, "choose/$type-literal/value"),
        ],
        &[
            ("choose", "options", 1, "choose/options"),
            ("choose", "value", 3, "choose/value"),
        ],
    );
}

#[test]
fn package_tsx_type_literal_1613_assertion() {
    ecmascript_shadow_publication(
        1,
        "export function choose(options: unknown) { const { value }: { value: number } = options as { value: number }; return value; }\n",
        &[
            ("value", 0, "choose/value"),
            ("value: number", 0, "choose/$type-literal/value"),
            ("value: number", 1, "choose/$type-literal/value"),
        ],
        &[
            ("choose", "options", 1, "choose/options"),
            ("choose", "value", 3, "choose/value"),
        ],
    );
}

#[test]
fn package_tsx_type_literal_1613_satisfies() {
    ecmascript_shadow_publication(
        1,
        "export function choose() { const options = { value: 1 } satisfies { value: number }; return options; }\n",
        &[
            ("value: 1", 0, "choose/options/value"),
            ("value: number", 0, "choose/options/$type-literal/value"),
        ],
        &[("choose", "options", 1, "choose/options")],
    );
}

/// Every function form writing `{P}` as its only parameter and reading `value`
/// in its body, with the function the parameter belongs to.
const PARAMETER_FORMS: &[(&str, &str)] = &[
    ("export function choose({P}) { return value; }\n", "choose"),
    (
        "export const choose = function ({P}) { return value; };\n",
        "choose",
    ),
    ("export const choose = ({P}) => value;\n", "choose"),
    (
        "export const holder = { pick({P}) { return value; } };\n",
        "holder/pick",
    ),
    (
        "export class Holder { pick({P}) { return value; } }\n",
        "Holder/pick",
    ),
];

/// A rest parameter declares its name under every function form, and the
/// body reads it, in TypeScript as in JavaScript.
fn ecmascript_rest_parameters(variant: usize) {
    let parameter = if variant < 2 {
        "...value: number[]"
    } else {
        "...value"
    };
    for (form, owner) in PARAMETER_FORMS {
        let source = form.replace("{P}", parameter);
        ecmascript_shadow_publication(
            variant,
            &source,
            &[("value", 0, &format!("{owner}/value"))],
            &[(owner, "value", 1, &format!("{owner}/value"))],
        );
    }
    let nested = format!(
        "export function choose() {{\n  const g = ({parameter}) => value;\n  return g;\n}}\n"
    );
    ecmascript_shadow_publication(
        variant,
        &nested,
        &[("value", 0, "choose/g/value")],
        &[
            ("choose/g", "value", 1, "choose/g/value"),
            ("choose", "g", 1, "choose/g"),
        ],
    );
}

#[test]
fn package_typescript_rest_parameters_1637() {
    ecmascript_rest_parameters(0);
}
#[test]
fn package_tsx_rest_parameters_1637() {
    ecmascript_rest_parameters(1);
}
#[test]
fn package_javascript_rest_parameters_1637() {
    ecmascript_rest_parameters(2);
}

/// A destructured or plain parameter with a default value declares the names
/// it binds under every function form. Members of the default object and its
/// annotation stay separate from the bindings used in the body.
fn ecmascript_defaulted_patterns(variant: usize) {
    let annotation = if variant < 2 {
        ": { value?: number }"
    } else {
        ""
    };
    let parameters = [
        format!("{{ value }}{annotation} = {{ value: fallback }}"),
        format!("{{ value = fallback }}{annotation} = {{ other: fallback }}"),
        "[value] = [fallback]".to_owned(),
        "value = { value: fallback }".to_owned(),
    ];
    for parameter in &parameters {
        for (form, owner) in PARAMETER_FORMS {
            let source = format!("const fallback = 1;\n{}", form.replace("{P}", parameter));
            let value = format!("{owner}/value");
            let body_read = source.matches("value").count() - 1;
            let mut expected = vec![(*owner, "value", body_read, value.as_str())];
            expected.extend(
                (1..source.matches("fallback").count())
                    .map(|occurrence| (*owner, "fallback", occurrence, "fallback")),
            );
            let key = format!("{owner}/$object-literal/value");
            let other = format!("{owner}/$object-literal/other");
            let field = format!("{owner}/$type-literal/value");
            let mut declarations = vec![("value", 0, value.as_str())];
            if parameter.contains("value?: number") {
                declarations.push(("value?: number", 0, field.as_str()));
            }
            if parameter.contains("value: fallback") {
                declarations.push(("value: fallback", 0, key.as_str()));
            }
            if parameter.contains("other: fallback") {
                declarations.push(("other: fallback", 0, other.as_str()));
            }
            ecmascript_shadow_publication(variant, &source, &declarations, &expected);
        }
    }
    ecmascript_shadow_publication(
        variant,
        "export function choose() {\n  const g = ({ value } = { value: 1 }) => value;\n  return g;\n}\n",
        &[
            ("value", 0, "choose/g/value"),
            ("value: 1", 0, "choose/g/$object-literal/value"),
        ],
        &[
            ("choose/g", "value", 2, "choose/g/value"),
            ("choose", "g", 1, "choose/g"),
        ],
    );
}

#[test]
fn package_typescript_defaulted_patterns_1638() {
    ecmascript_defaulted_patterns(0);
}
#[test]
fn package_tsx_defaulted_patterns_1638() {
    ecmascript_defaulted_patterns(1);
}
#[test]
fn package_javascript_defaulted_patterns_1638() {
    ecmascript_defaulted_patterns(2);
}

#[test]
fn package_typescript_defaulted_methods_1638() {
    ecmascript_shadow_publication(
        0,
        "export function choose(value = { value() { return 1; } }) { return value; }\nexport class Box { pick(value = { get value() { return 1; } }) { return value; } }\n",
        &[
            ("value", 0, "choose/value"),
            ("value", 3, "Box/pick/value"),
            ("value() { return 1; }", 0, "choose/$object-literal/value"),
            (
                "get value() { return 1; }",
                0,
                "Box/pick/$object-literal/value",
            ),
        ],
        &[
            ("choose", "value", 2, "choose/value"),
            ("Box/pick", "value", 5, "Box/pick/value"),
        ],
    );
}

#[test]
fn package_tsx_defaulted_methods_1638() {
    ecmascript_shadow_publication(
        1,
        "export function choose(value = { value() { return 1; } }) { return value; }\nexport class Box { pick(value = { get value() { return 1; } }) { return value; } }\n",
        &[
            ("value", 0, "choose/value"),
            ("value", 3, "Box/pick/value"),
            ("value() { return 1; }", 0, "choose/$object-literal/value"),
            (
                "get value() { return 1; }",
                0,
                "Box/pick/$object-literal/value",
            ),
        ],
        &[
            ("choose", "value", 2, "choose/value"),
            ("Box/pick", "value", 5, "Box/pick/value"),
        ],
    );
}

#[test]
fn package_javascript_defaulted_methods_1638() {
    ecmascript_shadow_publication(
        2,
        "export function choose(value = { value() { return 1; } }) { return value; }\nexport class Box { pick(value = { get value() { return 1; } }) { return value; } }\n",
        &[
            ("value", 0, "choose/value"),
            ("value", 3, "Box/pick/value"),
            ("value() { return 1; }", 0, "choose/$object-literal/value"),
            (
                "get value() { return 1; }",
                0,
                "Box/pick/$object-literal/value",
            ),
        ],
        &[
            ("choose", "value", 2, "choose/value"),
            ("Box/pick", "value", 5, "Box/pick/value"),
        ],
    );
}

fn ecmascript_parameter_default_reads(variant: usize) {
    for parameter in [
        "value, other = value",
        "{ value }, [other, last = value]",
        "[value, other = value]",
    ] {
        for (form, owner) in PARAMETER_FORMS {
            let source = form.replace("{P}", parameter);
            let target = format!("{owner}/value");
            ecmascript_shadow_publication(
                variant,
                &source,
                &[("value", 0, &target)],
                &[(owner, "value", 1, &target), (owner, "value", 2, &target)],
            );
        }
    }
    for (form, owner) in PARAMETER_FORMS {
        let source = format!(
            "const fallback = 1;\n{}",
            form.replace("{P}", "value = fallback")
        );
        let target = format!("{owner}/value");
        ecmascript_shadow_publication(
            variant,
            &source,
            &[("value", 0, &target)],
            &[
                (owner, "fallback", 1, "fallback"),
                (owner, "value", 1, &target),
            ],
        );
    }
    ecmascript_shadow_publication(
        variant,
        "const fallback = 1;\nexport function choose(value = fallback) { const fallback = 2; return value; }\n",
        &[("value", 0, "choose/value")],
        &[
            ("choose", "fallback", 1, "fallback"),
            ("choose", "value", 1, "choose/value"),
        ],
    );
}

#[test]
fn package_typescript_parameter_default_reads_1617() {
    ecmascript_parameter_default_reads(0);
}
#[test]
fn package_tsx_parameter_default_reads_1617() {
    ecmascript_parameter_default_reads(1);
}
#[test]
fn package_javascript_parameter_default_reads_1617() {
    ecmascript_parameter_default_reads(2);
}

fn ecmascript_body_object_property_parameter(variant: usize) {
    ecmascript_shadow_publication(
        variant,
        "export function choose(value) { const o = { value: 1 }; return value; }\n",
        &[
            ("value", 0, "choose/value"),
            ("value: 1", 0, "choose/o/value"),
        ],
        &[("choose", "value", 2, "choose/value")],
    );
    ecmascript_shadow_publication(
        variant,
        "export function choose(value) { void ({ value: 1 }); return value; }\n",
        &[
            ("value", 0, "choose/value"),
            ("value: 1", 0, "choose/$object-literal/value"),
        ],
        &[("choose", "value", 2, "choose/value")],
    );
    ecmascript_shadow_publication(
        variant,
        "export class Box { pick(value) { void [{ value: 1 }]; return value; } }\n",
        &[
            ("value", 0, "Box/pick/value"),
            ("value: 1", 0, "Box/pick/$object-literal/value"),
        ],
        &[("Box/pick", "value", 2, "Box/pick/value")],
    );
}

#[test]
fn package_typescript_body_object_property_parameter_1645() {
    ecmascript_body_object_property_parameter(0);
}
#[test]
fn package_tsx_body_object_property_parameter_1645() {
    ecmascript_body_object_property_parameter(1);
}
#[test]
fn package_javascript_body_object_property_parameter_1645() {
    ecmascript_body_object_property_parameter(2);
}

#[test]
fn literal_reader_distinguishes_a_block_local_outside_the_key_scope() {
    for statement in ["return { x: seed };", "let result; result = { x: seed };"] {
        let source =
            format!("const seed = 1; export function f() {{ {{ const x = 0; }} {statement} }}");
        ecmascript_shadow_publication(
            0,
            &source,
            &[("x = 0", 0, "f/x"), ("x: seed", 0, "f/$object-literal/x")],
            &[("f/$object-literal/x", "seed", 1, "seed")],
        );
    }
}

#[test]
fn literal_reader_preserves_the_method_parameter_and_its_read_when_a_key_moves() {
    ecmascript_shadow_publication(
        0,
        "export function f() { const box = 0; void ({ box: { m(p) { return p; } } }); }",
        &[
            ("box = 0", 0, "f/box"),
            ("box: { m(p) { return p; } }", 0, "f/$object-literal/box"),
            ("m(p) { return p; }", 0, "f/$object-literal/box/m"),
            ("p", 0, "f/$object-literal/box/m/p"),
        ],
        &[(
            "f/$object-literal/box/m",
            "p",
            1,
            "f/$object-literal/box/m/p",
        )],
    );
}

#[test]
fn literal_reader_uses_the_executing_function_for_nested_defaults_and_arrow_values() {
    for variant in 0..3 {
        ecmascript_shadow_publication(
            variant,
            "const a = 1, b = 2; export function f(o = { box: { k: a }, run: () => b }) {}",
            &[("run: () => b", 0, "f/$object-literal/run")],
            &[("f", "a", 1, "a"), ("f/$object-literal/run", "b", 1, "b")],
        );
    }
}

#[test]
fn explicit_property_reads_are_distinct_from_defaults_and_shorthand() {
    for variant in 0..3 {
        ecmascript_shadow_publication(
            variant,
            "const base = 1; export function choose(key, opts = { key: base }) { const data = [1]; return { key: data[0] }; }",
            &[
                ("key", 0, "choose/key"),
                ("key: base", 0, "choose/$object-literal/key"),
                ("key: data[0]", 0, "choose/$body-literal/key"),
            ],
            &[
                ("choose", "base", 1, "base"),
                ("choose/$body-literal/key", "data", 1, "choose/data"),
            ],
        );
    }
    ecmascript_shadow_publication(
        0,
        "export function choose() { const key = 1; const other = 2; return { key: other, other }; }",
        &[("key: other", 0, "choose/$object-literal/key")],
        &[
            ("choose/$object-literal/key", "other", 1, "choose/other"),
            ("choose", "other", 2, "choose/other"),
        ],
    );
}

#[test]
fn explicit_property_reads_the_local_even_when_both_have_the_same_name() {
    for body in [
        "const item = get(); return { item: item };",
        "const item = get(); return { item: item.promise };",
        "const item = get(); return { item: item.serialize() };",
        "const item = get(); return { item: item || {} };",
        "const item = get(); return { item: item as boolean as any };",
        "const item = get(); target.info = { item: `root/${item}` };",
        "const item = get(); run(() => send({ item: item }));",
        "for (const [item] of rows) { send({ item: format(item) }); }",
        "try { run() } catch (item) { return send({ item: String(item) }); }",
    ] {
        let source = format!("export function choose() {{ {body} }}");
        let found = publication(ShippedLanguage::TypeScript, "index.ts", &source);
        found
            .validate_facts()
            .expect("valid declarations and edges");
        let expected = read(
            "rift://symbol/typescript/beacon",
            "choose/$object-literal/item",
            "choose/item",
            site(&source, "item", 2),
        );
        assert_eq!(reads(&found), BTreeSet::from([expected]), "{body}");
    }
}

fn ecmascript_body_object_shorthand_parameter(variant: usize) {
    let (declarations, target) = if variant == 2 {
        (
            vec![
                ("value", 0, "choose/$parameter/value"),
                ("value", 1, "choose/value"),
            ],
            "choose/$parameter/value",
        )
    } else {
        (
            vec![
                ("value", 0, "choose/value"),
                ("value", 1, "choose/$object-literal/value"),
            ],
            "choose/value",
        )
    };
    ecmascript_shadow_publication(
        variant,
        "export function choose(value) { f({ value }); return value; }\n",
        &declarations,
        &[
            ("choose", "value", 1, target),
            ("choose", "value", 2, target),
        ],
    );
    ecmascript_shadow_publication(
        variant,
        "const value = 1; export function choose(other) { f({ value }); return other; }\n",
        &[("value = 1", 0, "value"), ("value", 1, "choose/value")],
        &[
            ("choose/value", "value", 1, "value"),
            ("choose", "other", 1, "choose/other"),
        ],
    );
}

fn ecmascript_body_object_method_parameter(variant: usize, key: &str) {
    let source = format!("export function choose(value) {{ void ({{ {key} }}); return value; }}\n");
    ecmascript_shadow_publication(
        variant,
        &source,
        &[
            ("value", 0, "choose/value"),
            (key, 0, "choose/$object-literal/value"),
        ],
        &[("choose", "value", 2, "choose/value")],
    );
    let source = format!("export function choose(other) {{ void ({{ {key} }}); return other; }}\n");
    ecmascript_shadow_publication(
        variant,
        &source,
        &[(key, 0, "choose/value")],
        &[("choose", "other", 1, "choose/other")],
    );
}

#[test]
fn package_typescript_body_object_shorthand_parameter_1645() {
    ecmascript_body_object_shorthand_parameter(0);
}

#[test]
fn package_typescript_body_object_method_parameter_1645() {
    ecmascript_body_object_method_parameter(0, "value() { return 1; }");
}

#[test]
fn package_typescript_body_object_getter_parameter_1645() {
    ecmascript_body_object_method_parameter(0, "get value() { return 1; }");
}

#[test]
fn package_typescript_body_object_setter_parameter_1645() {
    ecmascript_body_object_method_parameter(0, "set value(next) {}");
}

#[test]
fn package_tsx_body_object_shorthand_parameter_1645() {
    ecmascript_body_object_shorthand_parameter(1);
}

#[test]
fn package_tsx_body_object_method_parameter_1645() {
    ecmascript_body_object_method_parameter(1, "value() { return 1; }");
}

#[test]
fn package_tsx_body_object_getter_parameter_1645() {
    ecmascript_body_object_method_parameter(1, "get value() { return 1; }");
}

#[test]
fn package_tsx_body_object_setter_parameter_1645() {
    ecmascript_body_object_method_parameter(1, "set value(next) {}");
}

#[test]
fn package_javascript_body_object_shorthand_parameter_1645() {
    ecmascript_body_object_shorthand_parameter(2);
}

#[test]
fn package_javascript_body_object_method_parameter_1645() {
    ecmascript_body_object_method_parameter(2, "value() { return 1; }");
}

#[test]
fn package_javascript_body_object_getter_parameter_1645() {
    ecmascript_body_object_method_parameter(2, "get value() { return 1; }");
}

#[test]
fn package_javascript_body_object_setter_parameter_1645() {
    ecmascript_body_object_method_parameter(2, "set value(next) {}");
}

/// A nested function declaration reads the enclosing function's parameter,
/// and a nested parameter of the same name still shadows it.
fn ecmascript_nested_declaration_outer_parameter(variant: usize) {
    ecmascript_shadow_publication(
        variant,
        "export function choose(value) { function g() { return value; } function k(value) { return value; } return [g, k]; }",
        &[("value", 0, "choose/value"), ("value", 2, "choose/k/value")],
        &[
            ("choose/g", "value", 1, "choose/value"),
            ("choose/k", "value", 3, "choose/k/value"),
            ("choose", "g", 1, "choose/g"),
            ("choose", "k", 1, "choose/k"),
        ],
    );
}

#[test]
fn package_typescript_nested_declaration_outer_parameter_1623() {
    ecmascript_nested_declaration_outer_parameter(0);
}

#[test]
fn package_tsx_nested_declaration_outer_parameter_1623() {
    ecmascript_nested_declaration_outer_parameter(1);
}

#[test]
fn package_javascript_nested_declaration_outer_parameter_1623() {
    ecmascript_nested_declaration_outer_parameter(2);
}

/// Anonymous function values read the enclosing function's parameter: a
/// returned arrow, an arrow held by a `const`, and a callback argument whose
/// block local shadows the parameter only inside its block.
fn ecmascript_anonymous_arrow_outer_parameter(variant: usize) {
    ecmascript_shadow_publication(
        variant,
        "export function choose(value) { const h = () => value; void h; return () => value; }",
        &[("value", 0, "choose/value")],
        &[
            ("choose/h", "value", 1, "choose/value"),
            ("choose", "value", 2, "choose/value"),
            ("choose", "h", 1, "choose/h"),
        ],
    );
    ecmascript_shadow_publication(
        variant,
        "export function choose(value) { return [value].map(() => value); }",
        &[("value", 0, "choose/value")],
        &[
            ("choose", "value", 1, "choose/value"),
            ("choose", "value", 2, "choose/value"),
        ],
    );
    // The entry also pins reads beside a callback's block shadow.
    ecmascript_shadow_modules(
        variant,
        "export const choose = (value) => [value].map(() => { { let value = 1; void value; } return value; });",
        &[
            ("value", 0, "choose/value%230"),
            ("value = 1", 0, "choose/value%231"),
        ],
        &[
            ("choose", "value", 1, "choose/value%230"),
            ("choose", "value", 3, "choose/value%231"),
            ("choose", "value", 4, "choose/value%230"),
        ],
        &[false],
    );
}

#[test]
fn package_typescript_anonymous_arrow_outer_parameter_1628() {
    ecmascript_anonymous_arrow_outer_parameter(0);
}

#[test]
fn package_tsx_anonymous_arrow_outer_parameter_1628() {
    ecmascript_anonymous_arrow_outer_parameter(1);
}

#[test]
fn package_javascript_anonymous_arrow_outer_parameter_1628() {
    ecmascript_anonymous_arrow_outer_parameter(2);
}

/// A callback's block shadow keeps both bindings in entry and internal modules.
fn ecmascript_nested_callback_block_shadow(variant: usize, declaration: bool) {
    let source = if declaration {
        "export function choose(value) { return [value].map(() => { { let value = 1; void value; } return value; }); }"
    } else {
        "export const choose = (value) => [value].map(() => { { let value = 1; void value; } return value; });"
    };
    ecmascript_shadow_publication(
        variant,
        source,
        &[
            ("value", 0, "choose/value%230"),
            ("value = 1", 0, "choose/value%231"),
        ],
        &[
            ("choose", "value", 1, "choose/value%230"),
            ("choose", "value", 3, "choose/value%231"),
            ("choose", "value", 4, "choose/value%230"),
        ],
    );
}

#[test]
fn package_typescript_arrow_nested_callback_block_shadow_1630_1650() {
    ecmascript_nested_callback_block_shadow(0, false);
}

#[test]
fn package_tsx_arrow_nested_callback_block_shadow_1630_1650() {
    ecmascript_nested_callback_block_shadow(1, false);
}

#[test]
fn package_javascript_arrow_nested_callback_block_shadow_1630_1650() {
    ecmascript_nested_callback_block_shadow(2, false);
}

#[test]
fn package_typescript_function_nested_callback_block_shadow_1630_1650() {
    ecmascript_nested_callback_block_shadow(0, true);
}

#[test]
fn package_tsx_function_nested_callback_block_shadow_1630_1650() {
    ecmascript_nested_callback_block_shadow(1, true);
}

#[test]
fn package_javascript_function_nested_callback_block_shadow_1630_1650() {
    ecmascript_nested_callback_block_shadow(2, true);
}

/// An outer local keeps its identity beside a block shadow in a nested callback.
fn ecmascript_nested_callback_outer_local(variant: usize, declaration: bool) {
    for binding in ["let", "const", "var"] {
        let source = if declaration {
            format!(
                "export function choose() {{ {binding} value = 0; return [value].map(() => {{ {{ let value = 1; void value; }} return value; }}); }}"
            )
        } else {
            format!(
                "export const choose = () => {{ {binding} value = 0; return [value].map(() => {{ {{ let value = 1; void value; }} return value; }}); }};"
            )
        };
        ecmascript_shadow_publication(
            variant,
            &source,
            &[
                ("value = 0", 0, "choose/value%230"),
                ("value = 1", 0, "choose/value%231"),
            ],
            &[
                ("choose", "value", 1, "choose/value%230"),
                ("choose", "value", 3, "choose/value%231"),
                ("choose", "value", 4, "choose/value%230"),
            ],
        );
    }
}

#[test]
fn package_typescript_arrow_nested_callback_outer_local_1630_1650() {
    ecmascript_nested_callback_outer_local(0, false);
}

#[test]
fn package_tsx_arrow_nested_callback_outer_local_1630_1650() {
    ecmascript_nested_callback_outer_local(1, false);
}

#[test]
fn package_javascript_arrow_nested_callback_outer_local_1630_1650() {
    ecmascript_nested_callback_outer_local(2, false);
}

#[test]
fn package_typescript_function_nested_callback_outer_local_1630_1650() {
    ecmascript_nested_callback_outer_local(0, true);
}

#[test]
fn package_tsx_function_nested_callback_outer_local_1630_1650() {
    ecmascript_nested_callback_outer_local(1, true);
}

#[test]
fn package_javascript_function_nested_callback_outer_local_1630_1650() {
    ecmascript_nested_callback_outer_local(2, true);
}

fn ecmascript_sibling_callback_locals(variant: usize, ternary: bool) {
    let source = if ternary {
        "export const choose = () => true ? [1].map(() => { let value = 1; return value; }) : [2].map(() => { let value = 2; return value; });"
    } else {
        "export const choose = () => { [1].map(() => { let value = 1; return value; }); return [2].map(() => { let value = 2; return value; }); };"
    };
    ecmascript_shadow_publication(
        variant,
        source,
        &[
            ("value = 1", 0, "choose/value%230"),
            ("value = 2", 0, "choose/value%231"),
        ],
        &[
            ("choose", "value", 1, "choose/value%230"),
            ("choose", "value", 3, "choose/value%231"),
        ],
    );
}

#[test]
fn package_typescript_sibling_callbacks_1655() {
    ecmascript_sibling_callback_locals(0, false);
}

#[test]
fn package_typescript_ternary_callbacks_1655() {
    ecmascript_sibling_callback_locals(0, true);
}

#[test]
fn package_tsx_sibling_callbacks_1655() {
    ecmascript_sibling_callback_locals(1, false);
}

#[test]
fn package_tsx_ternary_callbacks_1655() {
    ecmascript_sibling_callback_locals(1, true);
}

#[test]
fn package_javascript_sibling_callbacks_1655() {
    ecmascript_sibling_callback_locals(2, false);
}

#[test]
fn package_javascript_ternary_callbacks_1655() {
    ecmascript_sibling_callback_locals(2, true);
}

fn typescript_overload_implementation_locals(variant: usize, internal: bool) {
    const SOURCE: &str = "export function choose(a: number): number; export function choose(a: string): string; export function choose(a: unknown) { { let value = 1; void value; } return [a].map(() => { let value = 2; return value; }); }";
    ecmascript_shadow_modules(
        variant,
        SOURCE,
        &[
            ("a", 0, "choose/$overload%230/a"),
            ("a", 1, "choose/$overload%231/a"),
            ("a", 2, "choose/$overload%232/a"),
            ("value = 1", 0, "choose/value%230"),
            ("value = 2", 0, "choose/value%231"),
        ],
        &[
            ("choose", "value", 1, "choose/value%230"),
            ("choose", "a", 3, "choose/$overload%232/a"),
            ("choose", "value", 3, "choose/value%231"),
        ],
        &[internal],
    );
}

#[test]
fn package_typescript_overload_implementation_locals_entry_1656() {
    typescript_overload_implementation_locals(0, false);
}

#[test]
fn package_typescript_overload_implementation_locals_internal_1656() {
    typescript_overload_implementation_locals(0, true);
}

#[test]
fn package_tsx_overload_implementation_locals_entry_1656() {
    typescript_overload_implementation_locals(1, false);
}

#[test]
fn package_tsx_overload_implementation_locals_internal_1656() {
    typescript_overload_implementation_locals(1, true);
}

fn typescript_class_overload_implementation_locals(
    variant: usize,
    internal: bool,
    abstract_method: bool,
) {
    let source = if abstract_method {
        "export abstract class C { abstract m(a: number): number; abstract m(a: string): string; m(a: unknown) { { let value = 1; void value; } return [a].map(() => { let value = 2; return value; }); } }"
    } else {
        "export class C { m(a: number): number; m(a: string): string; m(a: unknown) { { let value = 1; void value; } return [a].map(() => { let value = 2; return value; }); } }"
    };
    ecmascript_shadow_modules(
        variant,
        source,
        &[
            ("a", 0, "C/m/$overload%230/a"),
            ("a", 1, "C/m/$overload%231/a"),
            ("a", 2, "C/m/$overload%232/a"),
            ("value = 1", 0, "C/m/value%230"),
            ("value = 2", 0, "C/m/value%231"),
        ],
        &[
            ("C/m", "value", 1, "C/m/value%230"),
            ("C/m", "a", 3, "C/m/$overload%232/a"),
            ("C/m", "value", 3, "C/m/value%231"),
        ],
        &[internal],
    );
}

#[test]
fn package_typescript_class_overload_implementation_locals_entry_1656() {
    typescript_class_overload_implementation_locals(0, false, false);
}

#[test]
fn package_typescript_class_overload_implementation_locals_internal_1656() {
    typescript_class_overload_implementation_locals(0, true, false);
}

#[test]
fn package_tsx_class_overload_implementation_locals_entry_1656() {
    typescript_class_overload_implementation_locals(1, false, false);
}

#[test]
fn package_tsx_class_overload_implementation_locals_internal_1656() {
    typescript_class_overload_implementation_locals(1, true, false);
}

#[test]
fn package_typescript_abstract_class_overload_implementation_locals_entry_1656() {
    typescript_class_overload_implementation_locals(0, false, true);
}

#[test]
fn package_typescript_abstract_class_overload_implementation_locals_internal_1656() {
    typescript_class_overload_implementation_locals(0, true, true);
}

#[test]
fn package_tsx_abstract_class_overload_implementation_locals_entry_1656() {
    typescript_class_overload_implementation_locals(1, false, true);
}

#[test]
fn package_tsx_abstract_class_overload_implementation_locals_internal_1656() {
    typescript_class_overload_implementation_locals(1, true, true);
}

/// Same-named locals of sibling callbacks directly in a namespace body belong to the namespace.
fn typescript_namespace_sibling_callback_locals(variant: usize, internal: bool, exported: bool) {
    let body = "namespace N { [1].map(v => { const value = v; void value; }); [2].map(w => { const value = w; void value; }) }";
    // A file without imports or exports is a script, so the plain namespace sits in a module.
    let source = if exported {
        format!("export {body}")
    } else {
        format!("{body} export const result = 1;")
    };
    ecmascript_shadow_modules(
        variant,
        &source,
        &[
            ("value = v", 0, "N/value%230"),
            ("value = w", 0, "N/value%231"),
        ],
        &[
            ("N", "v", 1, "$callback%230/v"),
            ("N", "value", 1, "N/value%230"),
            ("N", "w", 1, "$callback%231/w"),
            ("N", "value", 3, "N/value%231"),
        ],
        &[internal],
    );
}

#[test]
fn package_typescript_namespace_sibling_callbacks_entry_1660() {
    typescript_namespace_sibling_callback_locals(0, false, false);
    typescript_namespace_sibling_callback_locals(0, false, true);
}

#[test]
fn package_typescript_namespace_sibling_callbacks_internal_1660() {
    typescript_namespace_sibling_callback_locals(0, true, false);
    typescript_namespace_sibling_callback_locals(0, true, true);
}

#[test]
fn package_tsx_namespace_sibling_callbacks_entry_1660() {
    typescript_namespace_sibling_callback_locals(1, false, false);
    typescript_namespace_sibling_callback_locals(1, false, true);
}

#[test]
fn package_tsx_namespace_sibling_callbacks_internal_1660() {
    typescript_namespace_sibling_callback_locals(1, true, false);
    typescript_namespace_sibling_callback_locals(1, true, true);
}

/// Reads in the body of a callback passed at module level belong to that callback.
fn ecmascript_module_callback_reads(variant: usize, internal: bool) {
    const SOURCE: &str =
        "const value = 1; [1].map(() => { void value; return value; }); export const result = 1;";
    ecmascript_shadow_modules(
        variant,
        SOURCE,
        &[("value = 1", 0, "value")],
        &[
            ("$callback%230", "value", 1, "value"),
            ("$callback%230", "value", 2, "value"),
        ],
        &[internal],
    );
}

#[test]
fn package_typescript_module_callback_reads_entry_1664() {
    ecmascript_module_callback_reads(0, false);
}

#[test]
fn package_typescript_module_callback_reads_internal_1664() {
    ecmascript_module_callback_reads(0, true);
}

#[test]
fn package_tsx_module_callback_reads_entry_1664() {
    ecmascript_module_callback_reads(1, false);
}

#[test]
fn package_tsx_module_callback_reads_internal_1664() {
    ecmascript_module_callback_reads(1, true);
}

#[test]
fn package_javascript_module_callback_reads_entry_1664() {
    ecmascript_module_callback_reads(2, false);
}

#[test]
fn package_javascript_module_callback_reads_internal_1664() {
    ecmascript_module_callback_reads(2, true);
}

/// The issue's own shape: a callback local initialized from a module name and returned.
fn ecmascript_module_callback_local_reads(variant: usize, internal: bool) {
    const SOURCE: &str =
        "const value = 1; [1].map(v => { const x = value; return x }); export const result = 1;";
    for (publication, module) in ecmascript_shadow_modules(
        variant,
        SOURCE,
        &[("value = 1", 0, "value"), ("x = value", 0, "x")],
        &[("x", "value", 1, "value"), ("$callback%230", "x", 1, "x")],
        &[internal],
    ) {
        assert_callback_local(&publication, &module, "x");
    }
}

#[test]
fn package_typescript_module_callback_local_reads_entry_1664() {
    ecmascript_module_callback_local_reads(0, false);
}

#[test]
fn package_typescript_module_callback_local_reads_internal_1664() {
    ecmascript_module_callback_local_reads(0, true);
}

#[test]
fn package_tsx_module_callback_local_reads_entry_1664() {
    ecmascript_module_callback_local_reads(1, false);
}

#[test]
fn package_tsx_module_callback_local_reads_internal_1664() {
    ecmascript_module_callback_local_reads(1, true);
}

#[test]
fn package_javascript_module_callback_local_reads_entry_1664() {
    ecmascript_module_callback_local_reads(2, false);
}

#[test]
fn package_javascript_module_callback_local_reads_internal_1664() {
    ecmascript_module_callback_local_reads(2, true);
}

/// A block local inside a module-level callback is a local of that callback beside the
/// callback's parameter, and each read binds to the nearest declaration.
fn ecmascript_module_callback_block_local(variant: usize, internal: bool) {
    const SOURCE: &str = "[2].map((value) => { { let value = 3; void value; } return value; }); export const result = 1;";
    let typed = SOURCE.replace("(value)", "(value: number)");
    let sources = if variant < 2 {
        vec![SOURCE, typed.as_str()]
    } else {
        vec![SOURCE]
    };
    for source in sources {
        for (publication, module) in ecmascript_shadow_modules(
            variant,
            source,
            &[
                ("value", 0, "$callback%230/value"),
                ("value = 3", 0, "value"),
            ],
            &[
                ("$callback%230", "value", 2, "value"),
                ("$callback%230", "value", 3, "$callback%230/value"),
            ],
            &[internal],
        ) {
            assert_callback_local(&publication, &module, "value");
        }
        // Two block locals split by lexical scope, as same-named callback locals always do.
        let repeated = source.replace(
            "void value; }",
            "void value; } { let value = 4; void value; }",
        );
        for (publication, module) in ecmascript_shadow_modules(
            variant,
            &repeated,
            &[
                ("value", 0, "$callback%230/value"),
                ("value = 3", 0, "value%230"),
                ("value = 4", 0, "value%231"),
            ],
            &[
                ("$callback%230", "value", 2, "value%230"),
                ("$callback%230", "value", 4, "value%231"),
                ("$callback%230", "value", 5, "$callback%230/value"),
            ],
            &[internal],
        ) {
            assert_callback_local(&publication, &module, "value%230");
            assert_callback_local(&publication, &module, "value%231");
        }
    }
}

#[test]
fn package_typescript_module_callback_block_local_entry_1629() {
    ecmascript_module_callback_block_local(0, false);
}

#[test]
fn package_typescript_module_callback_block_local_internal_1629() {
    ecmascript_module_callback_block_local(0, true);
}

#[test]
fn package_tsx_module_callback_block_local_entry_1629() {
    ecmascript_module_callback_block_local(1, false);
}

#[test]
fn package_tsx_module_callback_block_local_internal_1629() {
    ecmascript_module_callback_block_local(1, true);
}

#[test]
fn package_javascript_module_callback_block_local_entry_1629() {
    ecmascript_module_callback_block_local(2, false);
}

#[test]
fn package_javascript_module_callback_block_local_internal_1629() {
    ecmascript_module_callback_block_local(2, true);
}
