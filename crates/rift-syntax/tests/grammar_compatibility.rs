//! Proves every pinned grammar's compatibility with the pinned Tree-sitter
//! runtime.

use rift_core::ProjectPath;
use rift_syntax::{
    ByteRange, RustQuery, SyntaxLimits, SyntaxProvider, SyntaxSource, TypeScriptDialect,
};
use tree_sitter::{Language, MIN_COMPATIBLE_LANGUAGE_VERSION, Parser, Tree};

const REQUIRED_CAPTURE: &str = "rift.syntax_element";

/// Grammar kinds the ECMAScript rules read from every pinned grammar in the
/// family, restated here so a grammar bump that renames one fails this
/// suite before it fails extraction.
const ECMASCRIPT_CORE_KINDS: &[&str] = &[
    "function_declaration",
    "generator_function_declaration",
    "class_declaration",
    "method_definition",
    "variable_declarator",
    "lexical_declaration",
    "variable_declaration",
    "export_statement",
    "identifier",
];

/// Grammar kinds the ECMAScript rules read from the two TypeScript grammars
/// only.
const TYPESCRIPT_KINDS: &[&str] = &[
    "interface_declaration",
    "enum_declaration",
    "type_alias_declaration",
    "internal_module",
    "function_signature",
    "accessibility_modifier",
];

/// Grammar fields the ECMAScript rules read from every pinned grammar in
/// the family.
const ECMASCRIPT_FIELDS: &[&str] = &["name", "body", "value"];

/// Grammar kinds the markdown rules read from the pinned block grammar,
/// restated here so a grammar bump that renames one fails this suite before
/// it fails extraction.
const MARKDOWN_KINDS: &[&str] = &["section", "atx_heading", "setext_heading"];

/// Grammar fields the markdown rules read from the pinned block grammar.
const MARKDOWN_FIELDS: &[&str] = &["heading_content"];

/// Grammar kinds the JSON rules read from the pinned grammar, restated here so
/// a grammar bump that renames one fails this suite before it fails
/// extraction.
const JSON_KINDS: &[&str] = &["pair", "string"];

/// Grammar fields the JSON rules read from the pinned grammar.
const JSON_FIELDS: &[&str] = &["key", "value"];

/// Grammar kinds the YAML rules read from the pinned grammar, restated here so
/// a grammar bump that renames one fails this suite before it fails
/// extraction.
const YAML_KINDS: &[&str] = &[
    "stream",
    "document",
    "block_node",
    "flow_node",
    "block_mapping_pair",
    "flow_pair",
    "plain_scalar",
    "single_quote_scalar",
    "double_quote_scalar",
    "block_scalar",
];

/// Grammar fields the YAML rules read from the pinned grammar.
const YAML_FIELDS: &[&str] = &["key", "value"];

/// Grammar kinds the TOML rules read from the pinned grammar, restated here so
/// a grammar bump that renames one fails this suite before it fails
/// extraction. The pinned grammar declares no fields at all, so there is no
/// matching `TOML_FIELDS` constant.
const TOML_KINDS: &[&str] = &[
    "pair",
    "table",
    "table_array_element",
    "bare_key",
    "quoted_key",
    "dotted_key",
    "comment",
];

fn rust_language() -> Language {
    tree_sitter_rust::LANGUAGE.into()
}

fn javascript_language() -> Language {
    tree_sitter_javascript::LANGUAGE.into()
}

fn typescript_language() -> Language {
    tree_sitter_typescript::language_typescript()
}

fn tsx_language() -> Language {
    tree_sitter_typescript::language_tsx()
}

fn markdown_language() -> Language {
    tree_sitter_md::LANGUAGE.into()
}

fn json_language() -> Language {
    tree_sitter_json::LANGUAGE.into()
}

fn yaml_language() -> Language {
    tree_sitter_yaml::LANGUAGE.into()
}

fn toml_language() -> Language {
    tree_sitter_toml_ng::LANGUAGE.into()
}

fn assert_abi_in_runtime_window(name: &str, language: &Language) {
    assert!(
        (MIN_COMPATIBLE_LANGUAGE_VERSION..=tree_sitter::LANGUAGE_VERSION)
            .contains(&language.abi_version()),
        "{name} grammar ABI must fit the pinned Tree-sitter runtime: abi_version={}",
        language.abi_version(),
    );
}

fn assert_kinds_resolve(name: &str, language: &Language, kinds: &[&str]) {
    for kind in kinds {
        assert_ne!(
            language.id_for_node_kind(kind, true),
            0,
            "pinned {name} grammar must define syntax_element kind used by symbol \
             extraction: kind={kind}",
        );
    }
}

fn assert_fields_resolve(name: &str, language: &Language, fields: &[&str]) {
    for field in fields {
        assert!(
            language.field_id_for_name(field).is_some(),
            "pinned {name} grammar must define field used by symbol \
             extraction: field={field}",
        );
    }
}

fn parse(language: &Language, source: &str) -> Tree {
    let mut parser = Parser::new();
    parser
        .set_language(language)
        .unwrap_or_else(|error| panic!("grammar must use supported Tree-sitter ABI: {error}"));
    parser
        .parse(source, None)
        .unwrap_or_else(|| panic!("fixed fixture parse must not be cancelled"))
}

fn query_has_capture(language: &Language, source: &str, query_source: &str) -> bool {
    let _tree = parse(language, source);
    let query = RustQuery::new(query_source)
        .unwrap_or_else(|error| panic!("required capture query must compile: {error}"));
    assert_eq!(
        query.capture_names(),
        &[REQUIRED_CAPTURE],
        "query must expose exact required capture vocabulary",
    );
    assert!(query.has_capture(REQUIRED_CAPTURE));
    !query
        .captures(source, 1)
        .expect("bounded compatibility capture must execute")
        .is_empty()
}

#[test]
fn test_rust_grammar_parses_valid_and_malformed_fixtures() {
    let language = rust_language();
    let valid_tree = parse(&language, include_str!("fixtures/rust/valid.rs"));
    assert!(!valid_tree.root_node().has_error(), "valid Rust must parse");

    let malformed_tree = parse(&language, include_str!("fixtures/rust/malformed.rs"));
    assert!(
        malformed_tree.root_node().has_error(),
        "malformed Rust must report an error"
    );
}

#[test]
fn test_rust_grammar_compiles_required_capture_query() {
    let language = rust_language();
    assert!(
        query_has_capture(
            &language,
            include_str!("fixtures/rust/valid.rs"),
            "(source_file) @rift.syntax_element",
        ),
        "required query must capture Rust root",
    );
}

#[test]
fn test_rust_grammar_uses_supported_abi() {
    let rust = rust_language();
    assert!(
        (MIN_COMPATIBLE_LANGUAGE_VERSION..=tree_sitter::LANGUAGE_VERSION)
            .contains(&rust.abi_version()),
        "Rust grammar ABI must fit Tree-sitter 0.25: abi_version={}",
        rust.abi_version(),
    );
}

#[test]
fn test_rust_grammar_resolves_attachment_syntax_element_kind_ids() {
    let language = rust_language();
    for kind in ["attribute_item", "line_comment", "block_comment"] {
        assert_ne!(
            language.id_for_node_kind(kind, true),
            0,
            "pinned Rust grammar must define syntax_element kind used by attachment \
             classification: kind={kind}",
        );
    }
}

#[test]
fn test_rust_break_keeps_the_inclusive_range_as_its_value() {
    let tree = parse(&rust_language(), "fn run() { loop { break ..=end(); } }");
    let root = tree.root_node();
    let syntax = root.to_sexp();
    assert!(!root.has_error(), "{syntax}");
    assert!(
        syntax.contains("(break_expression (range_expression (call_expression"),
        "{syntax}"
    );
}

#[test]
fn test_rust_break_keeps_values_that_start_with_doubled_punctuation() {
    let language = rust_language();
    for (value, kind) in [
        ("&& x", "reference_expression"),
        ("&&mut x", "reference_expression"),
        ("|| f()", "closure_expression"),
        ("<<T as A>::B>::make()", "call_expression"),
    ] {
        for (label, child) in [("", ""), (" 'a", " (label (identifier))")] {
            let source = format!("fn run() {{ 'a: loop {{ break{label} {value}; }} }}");
            let tree = parse(&language, &source);
            let root = tree.root_node();
            let syntax = root.to_sexp();
            assert!(!root.has_error(), "{source}\n{syntax}");
            let operand = format!("(break_expression{child} ({kind}");
            assert!(syntax.contains(&operand), "{source}\n{syntax}");
        }
    }
}

#[test]
fn test_rust_qualified_where_bound_keeps_ordinary_punctuation() {
    let source = "fn run<T>() where for<'a> <&'a T as B>::C: D {}";
    let tree = parse(&rust_language(), source);
    let root = tree.root_node();
    let syntax = root.to_sexp();
    assert!(!root.has_error(), "{syntax}");
    assert!(syntax.contains("(higher_ranked_trait_bound"), "{syntax}");
    assert!(syntax.contains("(qualified_type"), "{syntax}");
    assert!(syntax.contains("(reference_type"), "{syntax}");
}

#[test]
fn test_python_comment_runs_read_a_linear_amount_of_input() {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_python::LANGUAGE.into())
        .expect("Python grammar");

    let lines = 2_000;
    for (name, middle) in [
        ("unindented comments", "# comment\n".repeat(lines)),
        ("indented comments", "    # comment\n".repeat(lines)),
        (
            "consecutive line continuations",
            format!("    # before\n{}    # after\n", "\\\n".repeat(lines)),
        ),
    ] {
        let source = format!("def example():\n    before()\n{middle}    after()\n");
        let mut reads = 0;
        // A short input chunk makes repeated lookahead through the same run
        // observable regardless of the machine's parse speed.
        let tree = parser
            .parse_with_options(
                &mut |offset, _| {
                    reads += 1;
                    &source.as_bytes()[offset..(offset + 32).min(source.len())]
                },
                None,
                None,
            )
            .expect("comment run");
        let root = tree.root_node();
        assert!(!root.has_error());
        let function = root.named_child(0).expect("function");
        let body = function.child_by_field_name("body").expect("body");
        let mut children = body.walk();
        let last = body
            .named_children(&mut children)
            .last()
            .expect("last statement");
        assert_eq!(&source[last.byte_range()], "after()");
        assert!(
            reads < 8 * lines,
            "{name}: {reads} input reads for {lines} lines"
        );
    }
}

#[test]
fn test_python_comment_run_edits_keep_the_same_tree_as_a_fresh_parse() {
    use tree_sitter::{InputEdit, Point};

    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_python::LANGUAGE.into())
        .expect("Python grammar");

    for newline in ["\n", "\r\n"] {
        let source = [
            "def example():",
            "\tbefore()",
            "\t# inside",
            "\x0c\t# replace",
            "# less indented",
            "\t# still inside",
            "# at the end",
        ]
        .join(newline);
        let mut previous = parser.parse(&source, None).expect("initial parse");
        assert!(!previous.root_node().has_error());
        let start = source.find("# replace").expect("comment");
        let end = start + "# replace".len();
        let replacement = "after()";
        previous.edit(&InputEdit {
            start_byte: start,
            old_end_byte: end,
            new_end_byte: start + replacement.len(),
            start_position: Point::new(3, 2),
            old_end_position: Point::new(3, 2 + "# replace".len()),
            new_end_position: Point::new(3, 2 + replacement.len()),
        });
        let mut edited = source;
        edited.replace_range(start..end, replacement);
        let incremental = parser
            .parse(&edited, Some(&previous))
            .expect("incremental parse");
        let fresh = parser.parse(&edited, None).expect("fresh parse");
        let root = fresh.root_node();
        assert!(!root.has_error());
        assert_eq!(
            incremental.root_node().to_sexp(),
            root.to_sexp(),
            "{newline:?}"
        );
        let function = root.named_child(0).expect("function");
        let body = function.child_by_field_name("body").expect("body");
        let mut children = body.walk();
        assert!(body.named_children(&mut children).any(|node| {
            node.kind() == "expression_statement" && &edited[node.byte_range()] == replacement
        }));
    }
}

#[test]
fn test_javascript_grammar_uses_supported_abi() {
    assert_abi_in_runtime_window("JavaScript", &javascript_language());
}

#[test]
fn test_typescript_grammars_use_supported_abi() {
    assert_abi_in_runtime_window("TypeScript", &typescript_language());
    assert_abi_in_runtime_window("TSX", &tsx_language());
}

#[test]
fn test_javascript_grammar_resolves_every_read_kind_and_field() {
    let language = javascript_language();
    assert_kinds_resolve("JavaScript", &language, ECMASCRIPT_CORE_KINDS);
    assert_fields_resolve("JavaScript", &language, ECMASCRIPT_FIELDS);
}

#[test]
fn test_typescript_grammars_resolve_every_read_kind_and_field() {
    for (name, language) in [
        ("TypeScript", typescript_language()),
        ("TSX", tsx_language()),
    ] {
        assert_kinds_resolve(name, &language, ECMASCRIPT_CORE_KINDS);
        assert_kinds_resolve(name, &language, TYPESCRIPT_KINDS);
        assert_fields_resolve(name, &language, ECMASCRIPT_FIELDS);
    }
}

#[test]
fn test_javascript_grammar_parses_valid_and_malformed_fixtures() {
    let language = javascript_language();
    let valid_tree = parse(&language, include_str!("fixtures/javascript/valid.js"));
    assert!(
        !valid_tree.root_node().has_error(),
        "valid JavaScript with JSX must parse"
    );

    let malformed_tree = parse(&language, include_str!("fixtures/javascript/malformed.js"));
    assert!(
        malformed_tree.root_node().has_error(),
        "malformed JavaScript must report an error"
    );
}

#[test]
fn test_typescript_grammar_parses_valid_and_malformed_fixtures() {
    let language = typescript_language();
    let valid_tree = parse(&language, include_str!("fixtures/typescript/valid.ts"));
    assert!(
        !valid_tree.root_node().has_error(),
        "valid TypeScript must parse"
    );

    let malformed_tree = parse(&language, include_str!("fixtures/typescript/malformed.ts"));
    assert!(
        malformed_tree.root_node().has_error(),
        "malformed TypeScript must report an error"
    );
}

#[test]
fn test_tsx_grammar_parses_valid_and_malformed_fixtures() {
    let language = tsx_language();
    let valid_tree = parse(&language, include_str!("fixtures/tsx/valid.tsx"));
    assert!(!valid_tree.root_node().has_error(), "valid TSX must parse");

    let malformed_tree = parse(&language, include_str!("fixtures/tsx/malformed.tsx"));
    assert!(
        malformed_tree.root_node().has_error(),
        "malformed TSX must report an error"
    );
}

#[test]
fn test_markdown_block_grammar_uses_supported_abi() {
    assert_abi_in_runtime_window("markdown", &markdown_language());
}

#[test]
fn test_markdown_block_grammar_resolves_every_read_kind_and_field() {
    let language = markdown_language();
    assert_kinds_resolve("markdown", &language, MARKDOWN_KINDS);
    assert_fields_resolve("markdown", &language, MARKDOWN_FIELDS);
}

/// The block grammar accepts nearly any text as prose; the malformed
/// fixture is the case it does refuse - an ATX heading as the file's last
/// bytes with no trailing line ending.
#[test]
fn test_markdown_block_grammar_parses_valid_and_malformed_fixtures() {
    let language = markdown_language();
    let valid_tree = parse(&language, include_str!("fixtures/markdown/valid.md"));
    assert!(
        !valid_tree.root_node().has_error(),
        "valid markdown must parse"
    );

    let malformed_tree = parse(&language, include_str!("fixtures/markdown/malformed.md"));
    assert!(
        malformed_tree.root_node().has_error(),
        "an unterminated heading must report an error"
    );
}

#[test]
fn test_json_grammar_uses_supported_abi() {
    assert_abi_in_runtime_window("JSON", &json_language());
}

#[test]
fn test_json_grammar_resolves_every_read_kind_and_field() {
    let language = json_language();
    assert_kinds_resolve("JSON", &language, JSON_KINDS);
    assert_fields_resolve("JSON", &language, JSON_FIELDS);
}

/// The pinned grammar marks a pair missing its value; the malformed fixture
/// is exactly that pair.
#[test]
fn test_json_grammar_parses_valid_and_malformed_fixtures() {
    let language = json_language();
    let valid_tree = parse(&language, include_str!("fixtures/json/valid.json"));
    assert!(!valid_tree.root_node().has_error(), "valid JSON must parse");

    let malformed_tree = parse(&language, include_str!("fixtures/json/malformed.json"));
    assert!(
        malformed_tree.root_node().has_error(),
        "a pair missing its value must report an error"
    );
}

#[test]
fn test_yaml_grammar_uses_supported_abi() {
    assert_abi_in_runtime_window("YAML", &yaml_language());
}

#[test]
fn test_yaml_grammar_resolves_every_read_kind_and_field() {
    let language = yaml_language();
    assert_kinds_resolve("YAML", &language, YAML_KINDS);
    assert_fields_resolve("YAML", &language, YAML_FIELDS);
}

#[test]
fn test_yaml_grammar_parses_valid_and_malformed_fixtures() {
    let language = yaml_language();
    let valid_tree = parse(&language, include_str!("fixtures/yaml/valid.yaml"));
    assert!(!valid_tree.root_node().has_error(), "valid YAML must parse");

    let malformed_tree = parse(&language, include_str!("fixtures/yaml/malformed.yaml"));
    assert!(
        malformed_tree.root_node().has_error(),
        "an unclosed flow sequence must report an error"
    );
}

#[test]
fn test_toml_grammar_uses_supported_abi() {
    assert_abi_in_runtime_window("TOML", &toml_language());
}

/// The pinned TOML grammar declares no fields at all - only kind ids are
/// asserted here, and the field count is pinned to `0` so a grammar bump
/// that starts declaring fields is a fact this suite would want reviewed.
#[test]
fn test_toml_grammar_resolves_every_read_kind_and_declares_no_fields() {
    let language = toml_language();
    assert_kinds_resolve("TOML", &language, TOML_KINDS);
    assert_eq!(
        language.field_count(),
        0,
        "pinned TOML grammar must declare no fields"
    );
}

/// A pair with no value at all parses as an `ERROR` syntax element wrapping the bare
/// key and `=`, not a `pair` syntax element; the malformed fixture is exactly that.
#[test]
fn test_toml_grammar_parses_valid_and_malformed_fixtures() {
    let language = toml_language();
    let valid_tree = parse(&language, include_str!("fixtures/toml/valid.toml"));
    assert!(!valid_tree.root_node().has_error(), "valid TOML must parse");

    let malformed_tree = parse(&language, include_str!("fixtures/toml/malformed.toml"));
    assert!(
        malformed_tree.root_node().has_error(),
        "a pair missing its value must report an error"
    );
}

/// The dialect split at the grammar level: the TSX fixture's bytes break
/// through the plain TypeScript grammar, where an angle bracket opens a
/// type construct.
#[test]
fn test_tsx_fixture_breaks_through_the_plain_typescript_grammar() {
    let tree = parse(
        &typescript_language(),
        include_str!("fixtures/tsx/valid.tsx"),
    );
    assert!(
        tree.root_node().has_error(),
        "TSX bytes must report an error through plain TypeScript"
    );
}

#[test]
fn test_contextual_global_keeps_identifier_ranges_and_ambient_scope() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::test_contextual_global_keeps_identifier_ranges_and_ambient_scope"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );
    let fixture_file_key_2 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::test_contextual_global_keeps_identifier_ranges_and_ambient_scope"
        )
        .to_owned(),
        "2".to_owned(),
        "source".to_owned(),
    );

    let path = ProjectPath::new("index.ts").expect("syntax fixture path");
    let text = "export {};\nfunction pass(global = true) { return global; }\nconst global = true;\npass(global);\nfunction inspect() { const global = globalThis as any; return global?.process }\nfunction make() { const global = class {}; class Child extends global {} }\ndeclare global { interface Ambient {} }\n";
    for dialect in [TypeScriptDialect::TypeScript, TypeScriptDialect::Tsx] {
        let provider = dialect.provider();
        let document = provider
            .analyze(
                SyntaxSource {
                    path: &path,
                    text,
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::default(),
            )
            .expect("contextual global syntax");
        assert!(!document.has_errors());
        for (prefix, occurrence) in [
            ("", "global = true)"),
            ("return ", "return global;"),
            ("return ", "return global?.process"),
            ("const ", "const global = true;"),
            ("pass(", "pass(global);"),
            ("extends ", "extends global {}"),
        ] {
            let start = text.find(occurrence).expect("original token") + prefix.len();
            let range = ByteRange {
                start: u64::try_from(start).expect("token start"),
                end: u64::try_from(start + "global".len()).expect("token end"),
            };
            assert!(
                document
                    .syntax_elements()
                    .iter()
                    .any(|element| element.kind == "identifier" && element.range == range),
                "{occurrence}"
            );
        }
        assert!(document.symbols().iter().any(|symbol| {
            symbol.name == "Ambient" && symbol.container.as_deref() == Some("global")
        }));
        let malformed = provider
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: "function broken(global: ) {}",
                    identity: Some(&fixture_file_key_2),
                },
                SyntaxLimits::default(),
            )
            .expect("malformed TypeScript syntax");
        assert!(malformed.has_errors());
    }
}

#[test]
fn test_newline_separated_generic_call_signatures_keep_their_spans() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::test_newline_separated_generic_call_signatures_keep_their_spans"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );
    let fixture_file_key_2 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::test_newline_separated_generic_call_signatures_keep_their_spans"
        )
        .to_owned(),
        "2".to_owned(),
        "source".to_owned(),
    );
    let fixture_file_key_3 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::test_newline_separated_generic_call_signatures_keep_their_spans"
        )
        .to_owned(),
        "3".to_owned(),
        "source".to_owned(),
    );

    let text = "export type Handler<T> = {\n    (): T\n    <U>(value: U): U\n} & T\n\nexport type Container<T> = {\n    listen: {\n        (value: T): T\n        <U>(value: U): U\n    }\n}\n";
    let path = ProjectPath::new("index.ts").expect("syntax fixture path");
    for dialect in [TypeScriptDialect::TypeScript, TypeScriptDialect::Tsx] {
        let provider = dialect.provider();
        let document = provider
            .analyze(
                SyntaxSource {
                    path: &path,
                    text,
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::default(),
            )
            .expect("call signature syntax");
        assert!(!document.has_errors());
        let signatures = document
            .syntax_elements()
            .iter()
            .filter(|element| element.kind == "call_signature")
            .map(|element| {
                let start = usize::try_from(element.range.start).expect("signature start");
                let end = usize::try_from(element.range.end).expect("signature end");
                &text[start..end]
            })
            .collect::<Vec<_>>();
        assert_eq!(
            signatures,
            [
                "(): T",
                "<U>(value: U): U",
                "(value: T): T",
                "<U>(value: U): U"
            ]
        );
        let malformed = provider
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: "export type Invalid<T> = { (): T <U>(value: U): U }",
                    identity: Some(&fixture_file_key_2),
                },
                SyntaxLimits::default(),
            )
            .expect("same-line call signatures");
        assert!(malformed.has_errors());
        let multiline = provider
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: "type Control<T> = { value: Array<\n T\n> };\nconst comparison = 1\n< 2;\nconst genericValue = <T,>(value: T): T => value;\nconst invoked = genericValue\n<string>('value');",
                    identity: Some(&fixture_file_key_3),
                },
                SyntaxLimits::default(),
            )
            .expect("multiline generic types and expressions");
        assert!(!multiline.has_errors());
    }
}

#[test]
fn test_generic_inline_import_types_keep_following_declarations() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::test_generic_inline_import_types_keep_following_declarations"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let path = ProjectPath::new("index.d.ts").expect("syntax fixture path");
    let source = concat!(
        "type Local = import('./payload.js').Plain;\n",
        "export declare function carry<T>(value: import('./payload.js').Payload<T>): ",
        "import('./payload.js').ns.Payload<T>;\n",
        "export type Carried<T> = import('./payload.js').Payload<Array<T>>;\n",
        "export type Following = { name: string; prior: Local };\n",
    );
    for dialect in [TypeScriptDialect::TypeScript, TypeScriptDialect::Tsx] {
        let provider = dialect.provider();
        let parse = |text| {
            provider
                .analyze(
                    SyntaxSource {
                        path: &path,
                        text,
                        identity: Some(&fixture_file_key_1),
                    },
                    SyntaxLimits::default(),
                )
                .expect("generic inline import fixture")
        };
        let document = parse(source);
        assert!(!document.has_errors());
        let generic = document
            .syntax_elements()
            .iter()
            .filter(|element| element.kind == "generic_type")
            .map(|element| {
                let start = usize::try_from(element.range.start).expect("generic start");
                let end = usize::try_from(element.range.end).expect("generic end");
                &source[start..end]
            })
            .filter(|spelling| spelling.starts_with("import("))
            .collect::<Vec<_>>();
        assert_eq!(
            generic,
            [
                "import('./payload.js').Payload<T>",
                "import('./payload.js').ns.Payload<T>",
                "import('./payload.js').Payload<Array<T>>",
            ]
        );
        let local = document
            .symbols()
            .iter()
            .find(|symbol| symbol.name == "Local")
            .expect("plain inline import alias");
        let start = usize::try_from(local.item_range.start).expect("plain start");
        let end = usize::try_from(local.item_range.end).expect("plain end");
        assert_eq!(
            &source[start..end],
            "type Local = import('./payload.js').Plain;"
        );
        let following = document
            .symbols()
            .iter()
            .find(|symbol| symbol.name == "Following")
            .expect("following declaration");
        let begin = usize::try_from(following.item_range.start).expect("alias start");
        let end = usize::try_from(following.item_range.end).expect("alias end");
        assert_eq!(
            &source[begin..end],
            "type Following = { name: string; prior: Local };"
        );
        assert!(document.symbols().iter().any(|symbol| {
            symbol.name == "name" && symbol.container.as_deref() == Some("Following")
        }));
        for valid in [
            "declare function plain(value: import('./payload.js').Payload): void;",
            "import type { Payload } from './payload.js'; type Item<T> = Payload<T>;",
            "const result = import('./payload.js').then(convert);",
        ] {
            assert!(!parse(valid).has_errors(), "{valid}");
        }
        for malformed in [
            "type Item = read().Payload<string>;",
            "type Item = import(source).Payload<string>;",
            "type Item = import('./payload.js').read().Payload<string>;",
            "type Item = import('./payload.js').Payload<>;",
        ] {
            assert!(parse(malformed).has_errors(), "{malformed}");
        }
    }
}
