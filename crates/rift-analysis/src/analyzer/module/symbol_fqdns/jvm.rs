use super::{identity, prepared};

#[test]
fn file_private_functions_keep_class_addresses_distinct() {
    let found = prepared(
        &[("Use.kt", "class Client\nprivate fun Client(value: Int) {}")],
        &[],
    );
    let members = &found.scoped_anchors["Use.kt"]["Client"];
    assert_eq!(members.len(), 2);
    assert_ne!(members[&0], members[&1]);
    assert!(
        members
            .values()
            .all(|address| address.path().declarations() == ["Client"])
    );
}

#[test]
fn renamed_class_owners_keep_property_and_method_addresses_distinct() {
    let found = prepared(
        &[(
            "Use.java",
            "class Use { class Node { int item; void item() {} } void Node() {} }",
        )],
        &[],
    );
    let members = &found.scoped_anchors["Use.java"]["Use.Node.item"];
    assert_eq!(members.len(), 2);
    assert_ne!(members[&0], members[&1]);
}

#[test]
fn java_packages_and_nested_declarations_have_public_addresses() {
    let found = prepared(
        &[(
            "src/main/java/sample/Client.java",
            concat!(
                "package sample; public class Client<T> {\n",
                "  int count; class Nested {}\n",
                "  void run(int value) { int local = value; }\n",
                "}\n",
            ),
        )],
        &[],
    );
    for (name, suffix) in [
        ("sample.Client", "Client"),
        ("sample.Client.T", "Client/T"),
        ("sample.Client.count", "Client/count"),
        ("sample.Client.Nested", "Client/Nested"),
        ("sample.Client.run", "Client/run"),
        ("sample.Client.run.value", "Client/run/value"),
        ("sample.Client.run.local", "Client/run/local"),
    ] {
        assert_eq!(
            identity(&found, "src/main/java/sample/Client.java", name).as_str(),
            format!("rift://symbol/java/sample#{suffix}")
        );
    }
}

#[test]
fn java_overloads_and_their_parameters_keep_separate_addresses() {
    let found = prepared(
        &[(
            "Client.java",
            concat!(
                "class Client {\n",
                " void run(int value) {}\n",
                " void run(String value) {}\n",
                "}\n",
            ),
        )],
        &[],
    );
    let scopes = &found.scoped_anchors["Client.java"];
    for (name, expected) in [("Client.run", "run"), ("Client.run.value", "run/value")] {
        let first = &scopes[name][&0];
        let second = &scopes[name][&1];
        assert_ne!(first, second);
        assert_eq!(
            first.path().declarations().join("/"),
            format!("Client/{expected}")
        );
        assert_eq!(second.path().declarations()[1], "run#1");
    }
}

#[test]
fn java_body_edits_preserve_declaration_addresses() {
    let before = prepared(
        &[(
            "Client.java",
            "class Client { void run() { int value = 1; } }",
        )],
        &[],
    );
    let after = prepared(
        &[(
            "Client.java",
            "class Client { void run() { int value = 123456; } }",
        )],
        &[],
    );
    assert_eq!(before.anchors, after.anchors);
    assert_eq!(before.scoped_anchors, after.scoped_anchors);
}

#[test]
fn kotlin_packages_companions_extensions_and_script_declarations_have_addresses() {
    for path in ["src/main/kotlin/Client.kt", "src/main/kotlin/Client.kts"] {
        let found = prepared(
            &[(
                path,
                concat!(
                    "package sample\n",
                    "class Client(val label: String) {\n",
                    " companion object { fun create() = Client(\"ready\") }\n",
                    " fun run(value: Int) { val local = value }\n",
                    "}\n",
                    "fun String.wrap() = this\n",
                    "typealias Name = String\n",
                    "val count = 1\n",
                ),
            )],
            &[],
        );
        for (name, suffix) in [
            ("sample.Client", "Client"),
            ("sample.Client.label", "Client/label"),
            ("sample.Client.Companion", "Client/Companion"),
            ("sample.Client.Companion.create", "Client/Companion/create"),
            ("sample.Client.run", "Client/run"),
            ("sample.Client.run.value", "Client/run/value"),
            ("sample.Client.run.local", "Client/run/local"),
            ("sample.wrap", "ClientKt/wrap"),
            ("sample.Name", "Name"),
            ("sample.count", "ClientKt/count"),
        ] {
            assert_eq!(
                identity(&found, path, name).as_str(),
                format!("rift://symbol/kotlin/sample#{suffix}")
            );
        }
    }
}

#[test]
fn kotlin_top_level_declarations_belong_to_their_file_facade() {
    let source = "package sample\nfun toDto() {}\nval count = 1\n";
    let found = prepared(&[("A.kt", source), ("B.kt", source)], &[]);
    for (path, facade) in [("A.kt", "AKt"), ("B.kt", "BKt")] {
        assert_eq!(
            identity(&found, path, "sample.toDto").as_str(),
            format!("rift://symbol/kotlin/sample#{facade}/toDto")
        );
        assert_eq!(
            identity(&found, path, "sample.count").as_str(),
            format!("rift://symbol/kotlin/sample#{facade}/count")
        );
    }
    let scripts = prepared(
        &[("first.kts", "val x = 1\n"), ("second.kts", "val x = 1\n")],
        &[],
    );
    assert_ne!(
        identity(&scripts, "first.kts", "x"),
        identity(&scripts, "second.kts", "x")
    );
}

#[test]
fn kotlin_private_top_level_names_keep_their_source_file_scope() {
    let found = prepared(
        &[
            ("First.kt", "package sample\nprivate fun run() {}\n"),
            ("Second.kt", "package sample\nprivate fun run() {}\n"),
        ],
        &[],
    );
    assert_ne!(
        identity(&found, "First.kt", "sample.run"),
        identity(&found, "Second.kt", "sample.run")
    );
}

#[test]
fn java_ordinals_count_within_each_parent_and_separate_methods_from_fields() {
    let before = prepared(
        &[(
            "Client.java",
            "class Client { int size; int size() { return 0; } void run(int n) {} void run(String n) { int x = 1; } }",
        )],
        &[],
    );
    let after = prepared(
        &[(
            "Client.java",
            "class Client { int size() { return 0; } int size; void run(int n) { int x = 2; } void run(String n) { int x = 1; } }",
        )],
        &[],
    );
    assert_eq!(
        before.scoped_anchors["Client.java"]["Client.size"][&0],
        after.scoped_anchors["Client.java"]["Client.size"][&1]
    );
    assert_eq!(
        before.scoped_anchors["Client.java"]["Client.size"][&1],
        after.scoped_anchors["Client.java"]["Client.size"][&0]
    );
    assert_ne!(
        before.scoped_anchors["Client.java"]["Client.size"][&0],
        before.scoped_anchors["Client.java"]["Client.size"][&1]
    );
    assert_eq!(
        before.scoped_anchors["Client.java"]["Client.run.x"][&0],
        after.scoped_anchors["Client.java"]["Client.run.x"][&1]
    );
    assert_eq!(
        after.scoped_anchors["Client.java"]["Client.run.x"][&1]
            .path()
            .declarations()
            .join("/"),
        "Client/run#1/x"
    );
}

#[test]
fn java_malformed_overload_has_no_identity_of_another_declaration() {
    let found = prepared(
        &[(
            "Client.java",
            "class Client { void run() {} void run(int value,) {} }",
        )],
        &[],
    );
    assert!(found.scoped_anchors["Client.java"]["Client.run"].contains_key(&0));
    assert!(!found.scoped_anchors["Client.java"]["Client.run"].contains_key(&1));
    let path = rift_core::ProjectPath::new("Client.java").expect("path");
    let source = "class Client { void run() {} void run(int value,) {} }";
    let document = rift_syntax::registry::provider_for_extension("java")
        .expect("Java provider")
        .analyze(
            rift_syntax::SyntaxSource {
                path: &path,
                text: source,
                identity: None,
            },
            rift_syntax::SyntaxLimits::DEFAULT,
        )
        .expect("syntax");
    let placement = rift_syntax::DocumentPlacement::project(&document)
        .expect("placement")
        .with_shared_identity_anchors(
            Some(std::sync::Arc::clone(&found.anchors["Client.java"])),
            Some(std::sync::Arc::clone(&found.scoped_anchors["Client.java"])),
        );
    let symbol = document
        .symbols()
        .iter()
        .find(|symbol| symbol.qualified_name == "Client.run" && symbol.declaration_ordinal == 1)
        .expect("malformed overload");
    assert!(placement.logical_identity_for_symbol(symbol).is_none());
}

#[test]
fn jvm_source_roots_keep_logical_names_as_python_import_roots_do() {
    for (paths, source, name) in [
        (
            [
                "src/main/java/sample/Client.java",
                "src/test/java/sample/Client.java",
                "module/src/main/java/sample/Client.java",
            ],
            "package sample; class Client {}",
            "sample.Client",
        ),
        (
            [
                "src/main/kotlin/sample/Client.kt",
                "src/test/kotlin/sample/Client.kt",
                "module/src/main/kotlin/sample/Client.kt",
            ],
            "package sample\nclass Client\n",
            "sample.Client",
        ),
    ] {
        let files = paths.map(|path| (path, source));
        let found = prepared(&files, &[]);
        assert_eq!(
            identity(&found, paths[0], name),
            identity(&found, paths[1], name)
        );
        assert_eq!(
            identity(&found, paths[0], name),
            identity(&found, paths[2], name)
        );
    }
}

#[test]
fn kotlin_classes_keep_their_address_beside_a_same_named_facade_function() {
    let found = prepared(&[("Use.kt", "class Foo\nfun Foo() {}")], &[]);
    assert_eq!(
        found.scoped_anchors["Use.kt"]["Foo"][&0].as_str(),
        "rift://symbol/kotlin#Foo"
    );
    assert_eq!(
        found.scoped_anchors["Use.kt"]["Foo"][&1].as_str(),
        "rift://symbol/kotlin#UseKt/Foo"
    );
}
