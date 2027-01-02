//! Native declaration kinds follow the modifier nearest the declared name.

use rift_core::ProjectPath;
use rift_syntax::{ShippedLanguage, SyntaxLimits, SyntaxSource};

#[test]
fn native_function_prototypes_and_nested_pointer_declarations_keep_distinct_kinds() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::native_function_prototypes_and_nested_pointer_declarations_keep_distinct_kinds"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let text = "int open(void); int *address(void); int (parenthesized)(void); int (*factory(void))(void); int (*callback)(void); int (*callbacks[2])(void); typedef int Port;";
    for shipped in [ShippedLanguage::C, ShippedLanguage::Cpp] {
        let path = ProjectPath::new("client.h").expect("fixture path");
        let document = rift_syntax::language::definition(shipped)
            .syntax_provider()
            .analyze(
                SyntaxSource {
                    path: &path,
                    text,
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::default(),
            )
            .expect("native declarations");
        assert!(!document.has_errors());
        for (name, kind) in [
            ("open", "function"),
            ("address", "function"),
            ("parenthesized", "function"),
            ("factory", "function"),
            ("callback", "variable"),
            ("callbacks", "variable"),
            ("Port", "type"),
        ] {
            let symbol = document
                .symbols()
                .iter()
                .find(|symbol| symbol.name == name)
                .unwrap_or_else(|| panic!("{shipped:?} missing {name}: {:?}", document.symbols()));
            assert_eq!(symbol.kind, kind, "{shipped:?} {name}");
        }
    }
}

#[test]
fn cpp_method_prototypes_and_function_references_keep_distinct_kinds() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::cpp_method_prototypes_and_function_references_keep_distinct_kinds"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let text = "struct Client { int open() const; int (*callback)(); }; extern int (&reference)(); extern int (&factory())();";
    let path = ProjectPath::new("client.hpp").expect("fixture path");
    let document = rift_syntax::language::definition(ShippedLanguage::Cpp)
        .syntax_provider()
        .analyze(
            SyntaxSource {
                path: &path,
                text,
                identity: Some(&fixture_file_key_1),
            },
            SyntaxLimits::default(),
        )
        .expect("C++ declarations");
    assert!(!document.has_errors());
    for (name, kind) in [
        ("open", "function"),
        ("callback", "variable"),
        ("reference", "variable"),
        ("factory", "function"),
    ] {
        let symbol = document
            .symbols()
            .iter()
            .find(|symbol| symbol.name == name)
            .unwrap_or_else(|| panic!("missing {name}: {:?}", document.symbols()));
        assert_eq!(symbol.kind, kind, "{name}");
    }
}

#[test]
fn every_native_declarator_in_one_declaration_preserves_its_name() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::every_native_declarator_in_one_declaration_preserves_its_name"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    for shipped in [ShippedLanguage::C, ShippedLanguage::Cpp] {
        let path = ProjectPath::new("client.h").expect("fixture path");
        let text = "int first = external(4), second = first; int open(void), close(void); int (*callback)(void), value;";
        let document = rift_syntax::language::definition(shipped)
            .syntax_provider()
            .analyze(
                SyntaxSource {
                    path: &path,
                    text,
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::default(),
            )
            .expect("native declarations");
        assert!(!document.has_errors());
        for (name, kind) in [
            ("first", "variable"),
            ("second", "variable"),
            ("open", "function"),
            ("close", "function"),
            ("callback", "variable"),
            ("value", "variable"),
        ] {
            let symbol = document
                .symbols()
                .iter()
                .find(|symbol| symbol.name == name)
                .unwrap_or_else(|| panic!("{shipped:?} missing {name}: {:?}", document.symbols()));
            assert_eq!(symbol.kind, kind, "{shipped:?} {name}");
            let name_range = symbol.name_range.expect("declarator name range");
            let start = usize::try_from(name_range.start).expect("fixture offset");
            let end = usize::try_from(name_range.end).expect("fixture offset");
            assert_eq!(&text[start..end], name);
            let start = usize::try_from(symbol.range.start).expect("fixture offset");
            let end = usize::try_from(symbol.range.end).expect("fixture offset");
            assert!(text[start..end].ends_with(';'), "whole declaration: {name}");
        }
        assert!(
            !document
                .symbols()
                .iter()
                .any(|symbol| symbol.name == "external")
        );
    }
}

#[test]
fn cython_multiple_names_exclude_initializer_references() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::cython_multiple_names_exclude_initializer_references"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let path = ProjectPath::new("client.pyx").expect("fixture path");
    let text = "cdef int first = external(4), second = first\ncdef int third, fourth\n";
    let document = rift_syntax::language::definition(ShippedLanguage::Cython)
        .syntax_provider()
        .analyze(
            SyntaxSource {
                path: &path,
                text,
                identity: Some(&fixture_file_key_1),
            },
            SyntaxLimits::default(),
        )
        .expect("Cython declarations");
    assert!(!document.has_errors());
    for name in ["first", "second", "third", "fourth"] {
        assert!(
            document.symbols().iter().any(|symbol| symbol.name == name),
            "missing {name}: {:?}",
            document.symbols()
        );
    }
    assert!(
        !document
            .symbols()
            .iter()
            .any(|symbol| symbol.name == "external")
    );
    assert_eq!(document.symbols().len(), 4);
}

#[test]
fn qualified_cpp_prototype_and_cython_pointer_keep_declaration_and_name_ranges() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::qualified_cpp_prototype_and_cython_pointer_keep_declaration_and_name_ranges"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let cases = [
        (
            ShippedLanguage::Cpp,
            "client.hpp",
            "int Widget::beam(void);",
            "int Widget::beam(void);",
            &[("beam", "function")][..],
        ),
        (
            ShippedLanguage::Cpp,
            "members.cpp",
            "int Box::first, Box::second;",
            "int Box::first, Box::second;",
            &[("first", "variable"), ("second", "variable")][..],
        ),
        (
            ShippedLanguage::Cython,
            "client.pyx",
            "cdef int first, *second\n",
            "int first, *second",
            &[("first", "variable"), ("second", "variable")][..],
        ),
    ];
    for (shipped, path, text, declaration, expected) in cases {
        let path = ProjectPath::new(path).expect("fixture path");
        let document = rift_syntax::language::definition(shipped)
            .syntax_provider()
            .analyze(
                SyntaxSource {
                    path: &path,
                    text,
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::default(),
            )
            .expect("native declarations");
        assert!(!document.has_errors());
        assert_eq!(document.symbols().len(), expected.len());
        for (name, kind) in expected {
            let symbol = document
                .symbols()
                .iter()
                .find(|symbol| symbol.name == *name)
                .unwrap_or_else(|| panic!("missing {name}: {:?}", document.symbols()));
            assert_eq!(symbol.kind, *kind);
            if shipped == ShippedLanguage::Cpp {
                let owner = if *kind == "function" { "Widget" } else { "Box" };
                assert_eq!(symbol.qualified_name, format!("{owner}::{name}"));
            }
            let name_range = symbol.name_range.expect("declarator name range");
            let start = usize::try_from(name_range.start).expect("fixture offset");
            let end = usize::try_from(name_range.end).expect("fixture offset");
            assert_eq!(&text[start..end], *name);
            let start = usize::try_from(symbol.range.start).expect("fixture offset");
            let end = usize::try_from(symbol.range.end).expect("fixture offset");
            assert_eq!(text[start..end].trim(), declaration);
        }
    }
}

#[test]
fn wide_native_declarations_keep_every_name_without_cross_parse_state() {
    const COUNT: usize = 2048;
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::wide_native_declarations_keep_every_name_without_cross_parse_state"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );
    let fixture_file_key_2 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::wide_native_declarations_keep_every_name_without_cross_parse_state"
        )
        .to_owned(),
        "2".to_owned(),
        "source".to_owned(),
    );

    let path = ProjectPath::new("wide.h").expect("fixture path");
    let names = (0..COUNT).map(|index| format!("value{index} = external({index})"));
    let text = format!("int {};", names.collect::<Vec<_>>().join(", "));
    for shipped in [ShippedLanguage::C, ShippedLanguage::Cpp] {
        let provider = rift_syntax::language::definition(shipped).syntax_provider();
        let document = provider
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: &text,
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::default(),
            )
            .expect("wide native declaration");
        assert!(!document.has_errors());
        assert_eq!(document.symbols().len(), COUNT);
        for (index, symbol) in document.symbols().iter().enumerate() {
            assert_eq!(symbol.name, format!("value{index}"));
            assert_eq!(symbol.kind, "variable");
        }
        let next = provider
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: "int open(void), close(void);",
                    identity: Some(&fixture_file_key_2),
                },
                SyntaxLimits::default(),
            )
            .expect("independent parse");
        assert_eq!(next.symbols().len(), 2);
        assert!(
            next.symbols()
                .iter()
                .all(|symbol| symbol.kind == "function")
        );
    }
}

fn cpp_declarations(text: &str) -> Vec<(String, &'static str)> {
    let path = ProjectPath::new("types.cpp").expect("path");
    let document = rift_syntax::language::definition(ShippedLanguage::Cpp)
        .syntax_provider()
        .analyze(
            SyntaxSource {
                path: &path,
                text,
                identity: None,
            },
            SyntaxLimits::DEFAULT,
        )
        .expect("C++ declarations");
    document
        .symbols()
        .iter()
        .map(|symbol| (symbol.qualified_name.clone(), symbol.kind))
        .collect()
}

#[test]
fn cpp_nested_types_need_a_declarator_to_introduce_a_field() {
    let rows = cpp_declarations(
        "struct Row {
        enum Tag : unsigned { Empty, Full };
        enum class Mode { Open };
        struct Entry {};
        class Item;
        enum State { Ready } state;
        Tag tag;
    };",
    );
    assert_eq!(
        rows,
        [
            ("Row".to_owned(), "struct"),
            ("Row::Tag".to_owned(), "enum"),
            ("Row::Mode".to_owned(), "enum"),
            ("Row::Entry".to_owned(), "struct"),
            ("Row::Item".to_owned(), "class"),
            ("Row::state".to_owned(), "variable"),
            ("Row::State".to_owned(), "enum"),
            ("Row::tag".to_owned(), "variable"),
        ]
    );
}

#[test]
fn cpp_owners_require_a_written_scope_separator() {
    // With short attributes the parser skips a word instead of inserting
    // a missing scope separator. Exercise both recovery shapes.
    let rows = cpp_declarations(
        "namespace io {
        ALWAYS_INLINE EncodedPayload finishParsingWithError(api::Context* context, api::Error& error, api::Value value) { return {}; }
        template<> api::EncodedPayload MEMBER_CALL_ATTRIBUTES ReaderConstructor::make(Context*, Frame*);
        template<> api::EncodedPayload MEMBER_CALL_ATTRIBUTES ReaderConstructor::make(Context* c, Frame* f) { return {}; }
        template<> api::Result CALL Reader::open(Context*, Frame*);
        static ALWAYS_INLINE storage::ConnectionData* connectionData(api::Context& context) { return nullptr; }
        int Outer /* qualifier */ :: Inner :: read() { return 1; }
    }",
    );
    let functions = rows
        .iter()
        .filter(|(_, kind)| *kind == "function")
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        functions,
        [
            "io::finishParsingWithError",
            "io::ReaderConstructor::make",
            "io::ReaderConstructor::make",
            "io::Reader::open",
            "io::connectionData",
            "io::Outer::Inner::read",
        ]
    );
}

#[test]
fn cpp_local_values_initialize_objects_and_types_declare_functions() {
    let rows = cpp_declarations(
        "using entry = int;
    void read() {
        api::Context& context = current();
        api::Guard guard(context);
        unsigned size = count();
        api::Buffer input(size), output(size);
        if (auto* entry = lookup()) {
            api::Slot slot(entry, Mode::Read);
        }
        api::Slot slot(entry);
        api::Guard open(Context);
    }",
    );
    let kinds = |name: &str| {
        rows.iter()
            .filter(|(candidate, _)| candidate == name)
            .map(|(_, kind)| *kind)
            .collect::<Vec<_>>()
    };
    assert_eq!(kinds("guard"), ["variable"]);
    assert_eq!(kinds("input"), ["variable"]);
    assert_eq!(kinds("output"), ["variable"]);
    assert_eq!(kinds("slot"), ["variable", "function"]);
    assert_eq!(kinds("open"), ["function"]);
}

#[test]
fn cpp_block_exit_restores_the_shadowed_argument() {
    let rows = cpp_declarations(
        "void use() {
            int value = 0;
            { using value = int; api::Guard prototype(value); }
            api::Guard guard(value);
        }",
    );
    assert!(rows.contains(&("prototype".to_owned(), "function")));
    assert!(rows.contains(&("guard".to_owned(), "variable")));
}
