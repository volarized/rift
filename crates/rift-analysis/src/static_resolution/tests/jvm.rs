/// `Y.run` is called only by its name with `Y`: no type inherits a static method of an interface.
#[test]
fn static_methods_of_java_interfaces_are_not_inherited() {
    let source = concat!(
        "interface Y { static void run() {} } interface Z { default void run() {} } ",
        "interface P extends Z {} class Use implements Y, P { void start() { run(); Y.run(); } }",
    );
    let result = resolution("java", &[("Use.java", source)], &[]);
    let edges = calls(&result, "Use.java").collect::<Vec<_>>();
    assert_eq!(edges.len(), 2, "{result:?}");
    for (call, owner) in [("run()", "Z"), ("Y.run()", "Y")] {
        let edge = edges
            .iter()
            .find(|edge| source_of(edge, source) == call)
            .expect(call);
        assert!(target_path_ends_with(edge, &[owner, "run"]), "{edge:?}");
    }
}

/// Interfaces that extend each other do not compile; a call still never leaves them.
#[test]
fn interfaces_that_extend_each_other_keep_the_nearer_member() {
    let source = "interface A : B { fun run() }\ninterface B : A { fun run() }\nfun run() {}\ninterface Use : A { fun start() { run(); this.run() } }";
    let result = resolution("kotlin", &[("Use.kt", source)], &[]);
    let edges = calls(&result, "Use.kt").collect::<Vec<_>>();
    assert_eq!(edges.len(), 2, "{result:?}");
    assert!(
        edges
            .iter()
            .all(|edge| target_path_ends_with(edge, &["A", "run"])),
        "{edges:?}"
    );
}

/// `X` overrides `Y`, `Y` is nearer than `Z` and `Z` nearer than `X`: one of them is still called,
/// never the function outside.
#[test]
fn interfaces_that_precede_each_other_in_a_circle_keep_a_member() {
    for (language, path, source) in [
        (
            "java",
            "Use.java",
            concat!(
                "interface Y { void run(); } interface Z { void run(); } interface P extends Z {} ",
                "interface X extends Y { void run(); } interface Q extends X {} interface R extends Q {} ",
                "class Outer { static void run() {} ",
                "interface Use extends Y, P, R { default void start() { run(); this.run(); } } }",
            ),
        ),
        (
            "kotlin",
            "Use.kt",
            concat!(
                "interface Y { fun run() }\ninterface Z { fun run() }\ninterface P : Z\n",
                "interface X : Y { override fun run() }\ninterface Q : X\ninterface R : Q\n",
                "fun run() {}\ninterface Use : Y, P, R { fun start() { run(); this.run() } }",
            ),
        ),
    ] {
        let result = resolution(language, &[(path, source)], &[]);
        let edges = calls(&result, path).collect::<Vec<_>>();
        assert_eq!(edges.len(), 2, "{result:?}");
        assert!(
            edges
                .iter()
                .all(|edge| target_path_ends_with(edge, &["Z", "run"])),
            "{edges:?}"
        );
    }
}

#[test]
fn unrelated_interfaces_prefer_the_nearer_declaration() {
    for (language, path, source) in [
        (
            "java",
            "Use.java",
            "interface Named { String name(); } interface Base extends Named {} interface Shape { String name(); } interface Both extends Shape, Base { default void start() { name(); this.name(); } }",
        ),
        (
            "kotlin",
            "Use.kt",
            "interface Named { fun name(): String }\ninterface Base : Named\ninterface Shape { fun name(): String }\ninterface Both : Shape, Base { fun start() { name(); this.name() } }",
        ),
    ] {
        let result = resolution(language, &[(path, source)], &[]);
        let edges = calls(&result, path).collect::<Vec<_>>();
        assert_eq!(edges.len(), 2, "{result:?}");
        assert!(
            edges
                .iter()
                .all(|edge| target_path_ends_with(edge, &["Shape", "name"])),
            "{edges:?}"
        );
    }
}

#[test]
fn kotlin_class_chain_precedes_nearer_interfaces() {
    let source = "open class A { fun run() {} }\nopen class B : A()\ninterface I { fun run() }\nclass Use : B(), I { fun start() { run(); this.run() } }";
    let result = resolution("kotlin", &[("Use.kt", source)], &[]);
    let edges = calls(&result, "Use.kt")
        .filter(|edge| source_of(edge, source).ends_with("run()"))
        .collect::<Vec<_>>();
    assert_eq!(edges.len(), 2, "{result:?}");
    assert!(
        edges
            .iter()
            .all(|edge| target_path_ends_with(edge, &["A", "run"]))
    );
}

#[test]
fn inherited_subinterfaces_precede_direct_parent_interfaces() {
    for (language, path, source) in [
        (
            "java",
            "Use.java",
            "interface I1 { default void run() {} } interface I2 extends I1 { default void run() {} } class B implements I2 {} class Use extends B implements I1 { void start() { run(); this.run(); } }",
        ),
        (
            "kotlin",
            "Use.kt",
            "interface I1 { fun run() {} }\ninterface I2 : I1 { override fun run() {} }\nopen class B : I2\nclass Use : B(), I1 { fun start() { run(); this.run() } }",
        ),
    ] {
        let result = resolution(language, &[(path, source)], &[]);
        let edges = calls(&result, path)
            .filter(|edge| source_of(edge, source).ends_with("run()"))
            .collect::<Vec<_>>();
        assert_eq!(edges.len(), 2, "{result:?}");
        assert!(
            edges
                .iter()
                .all(|edge| target_path_ends_with(edge, &["I2", "run"])),
            "{edges:?}"
        );
    }
}
#[test]
fn kotlin_object_calls_check_argument_counts() {
    let source = "fun start(x: Other) { x.apply { val obj = object : X { fun stop(n: Int) {} fun run() { stop(1); this.stop(1); stop(); this.stop() } } } }";
    let result = resolution(
        "kotlin",
        &[("Use.kt", source), ("Other.kt", "class Other\ninterface X")],
        &[],
    );
    let edges = calls(&result, "Use.kt").collect::<Vec<_>>();
    assert_eq!(edges.len(), 2, "{result:?}");
    assert!(
        edges
            .iter()
            .all(|edge| source_of(edge, source).ends_with("stop(1)")),
        "{edges:?}"
    );
    assert_eq!(edges[0].target_binding, edges[1].target_binding);
}

#[test]
fn unknown_bases_keep_type_parameter_arguments_without_a_class_contradiction() {
    let source = "class Cache<T> extends Missing { void put(T v) {} } class Use { void start(Cache c, User u) { c.put(u); c.put(\"x\"); } } class User {}";
    let result = resolution("java", &[("Use.java", source)], &[]);
    let edges = calls(&result, "Use.java").collect::<Vec<_>>();
    assert_eq!(edges.len(), 2, "{result:?}");
    assert!(
        edges
            .iter()
            .all(|edge| target_path_ends_with(edge, &["Cache", "put"]))
    );
}

#[test]
fn unknown_bases_keep_kotlin_type_alias_arguments() {
    let source = "typealias Id = String\nclass Use : Missing() { fun find(id: Id) {} fun start() { find(\"x\") } }";
    let result = resolution("kotlin", &[("Use.kt", source)], &[]);
    let edges = calls(&result, "Use.kt")
        .filter(|edge| target_path_ends_with(edge, &["Use", "find"]))
        .collect::<Vec<_>>();
    assert_eq!(edges.len(), 1, "{result:?}");
}

#[test]
fn kotlin_objects_keep_inner_lambda_and_local_receivers_before_members() {
    for body in [
        "fun run(x: Other) { x.apply { stop() } }",
        "fun run() { val stop = {}; stop() }",
    ] {
        let source = format!(
            "fun start(x: Other) {{ x.apply {{ val obj = object : X {{ fun stop() {{}} {body} }} }} }}"
        );
        let result = resolution(
            "kotlin",
            &[
                ("Use.kt", &source),
                ("Other.kt", "class Other { fun stop() {} }\ninterface X"),
            ],
            &[],
        );
        assert_eq!(calls(&result, "Use.kt").count(), 0, "{result:?}");
    }
}

#[test]
fn kotlin_object_constructor_arguments_keep_outer_receivers() {
    let source = "fun start(x: Other) { x.apply { val obj = object : Base(size()) { fun size() = 2; fun run() { size(); this.size() } } } }";
    let result = resolution(
        "kotlin",
        &[
            ("Use.kt", source),
            ("Other.kt", "class Other\nopen class Base(val n: Int)"),
        ],
        &[],
    );
    let edges = calls(&result, "Use.kt")
        .filter(|edge| source_of(edge, source).ends_with("size()"))
        .collect::<Vec<_>>();
    assert_eq!(edges.len(), 2, "{result:?}");
    assert!(
        edges.iter().all(|edge| edge.binding.range().start()
            > u64::try_from(source.find("fun run").expect("body")).expect("position")),
        "{edges:?}"
    );
    assert_eq!(edges[0].target_binding, edges[1].target_binding);
}

#[test]
fn kotlin_object_local_functions_precede_implicit_members() {
    for body in [
        "fun run() { fun stop() {}; stop(); this.stop() }",
        "fun run() { fun wrap() { fun stop() {}; stop(); this.stop() }; wrap() }",
    ] {
        let source = format!(
            "fun start(x: Other) {{ x.apply {{ val obj = object : X {{ fun stop() {{}} {body} }} }} }}"
        );
        let result = resolution(
            "kotlin",
            &[
                ("Use.kt", &source),
                ("Other.kt", "class Other\ninterface X"),
            ],
            &[],
        );
        let edges = calls(&result, "Use.kt")
            .filter(|edge| source_of(edge, &source).ends_with("stop()"))
            .collect::<Vec<_>>();
        assert_eq!(edges.len(), 1, "{result:?}");
        assert_eq!(source_of(edges[0], &source), "this.stop()");
    }
}

#[test]
fn kotlin_objects_ask_their_own_members_before_outer_receivers() {
    for body in [
        "fun Other.start() { val obj = object : X { fun run() { stop(); this.stop() } fun stop() {} } }",
        "fun start(x: Other) { x.apply { val obj = object : X { fun run() { stop(); this.stop() } fun stop() {} } } }",
    ] {
        let source = format!("class Use {{ fun stop() {{}}\n{body} }}");
        let result = resolution(
            "kotlin",
            &[
                ("Use.kt", &source),
                ("Other.kt", "class Other { fun stop() {} }\ninterface X"),
            ],
            &[],
        );
        let edges = calls(&result, "Use.kt")
            .filter(|edge| source_of(edge, &source).ends_with("stop()"))
            .collect::<Vec<_>>();
        assert_eq!(edges.len(), 2, "{result:?}");
        assert!(
            edges
                .iter()
                .all(|edge| !target_path_ends_with(edge, &["Use", "stop"])
                    && !target_path_ends_with(edge, &["Other", "stop"])),
            "{edges:?}"
        );
        assert_eq!(edges[0].target_binding, edges[1].target_binding);
    }
}

#[test]
fn java_untyped_locals_do_not_shadow_explicit_this_fields() {
    let source =
        "class Use { Client c; void start() { var c = load(); this.c.save(); c.save(); } }";
    let result = resolution(
        "java",
        &[
            ("Use.java", source),
            ("Client.java", "class Client { void save() {} }"),
        ],
        &[],
    );
    let edges = calls(&result, "Use.java").collect::<Vec<_>>();
    assert_eq!(edges.len(), 1, "{result:?}");
    assert_eq!(source_of(edges[0], source), "this.c.save()");
    assert!(target_path_ends_with(edges[0], &["Client", "save"]));
}

#[test]
fn kotlin_when_subject_declarations_block_the_declared_receiver_type() {
    let source = "fun start(x: Base) { when (val y: Base = x) { is Derived -> y.run() } }";
    let result = resolution(
        "kotlin",
        &[
            ("Use.kt", source),
            (
                "Base.kt",
                "open class Base { open fun run() {} }\nclass Derived : Base() { override fun run() {} }",
            ),
        ],
        &[],
    );
    assert_eq!(calls(&result, "Use.kt").count(), 0, "{result:?}");
}

use super::{calls, resolution, source_of, target_path_ends_with};
use rift_protocol::read::EdgeKind;

#[test]
fn java_anonymous_constructor_arguments_use_the_enclosing_class() {
    let source = "class Box { Box(int n) {} } class Use { int size() { return 1; } void start() { new Box(size()) { int size() { return 2; } }; } }";
    let result = resolution("java", &[("Use.java", source)], &[]);
    let edge = calls(&result, "Use.java")
        .find(|edge| source_of(edge, source) == "size()")
        .expect("argument call");
    assert!(target_path_ends_with(edge, &["Use", "size"]), "{edge:?}");
}

#[test]
fn kotlin_smart_casts_never_select_the_declared_receiver_class() {
    for source in [
        "class Use { fun start(x: Base) { when (x) { is Derived -> x.run() } } }",
        "class Use { fun start(x: Base) { x as Derived; x.run() } }",
        "class Use { val x: Base = Base()\nfun start() { if (this.x is Derived) this.x.run() } }",
    ] {
        let result = resolution(
            "kotlin",
            &[
                ("Use.kt", source),
                (
                    "Base.kt",
                    "open class Base { open fun run() {} }\nclass Derived : Base() { override fun run() {} }",
                ),
            ],
            &[],
        );
        assert!(
            !calls(&result, "Use.kt").any(|edge| target_path_ends_with(edge, &["Base", "run"])),
            "{result:?}"
        );
    }
}

#[test]
fn kotlin_objects_keep_outer_extension_and_lambda_receivers() {
    for source in [
        "class Use { fun stop() {}\nfun Other.start() { val obj = object : X { fun run() { stop() } } } }",
        "class Use { fun stop() {}\nfun start(x: Other) { x.apply { val obj = object : X { fun run() { stop() } } } } }",
    ] {
        let result = resolution(
            "kotlin",
            &[
                ("Use.kt", source),
                ("Other.kt", "class Other { fun stop() {} }\ninterface X"),
            ],
            &[],
        );
        assert!(
            !calls(&result, "Use.kt").any(|edge| target_path_ends_with(edge, &["Use", "stop"])),
            "{result:?}"
        );
    }
}

#[test]
fn unknown_bases_refuse_contradictory_written_argument_classes() {
    let source =
        "class Use extends Missing { void run(Expected v) {} void start(Other v) { run(v); } }";
    let result = resolution(
        "java",
        &[
            ("Use.java", source),
            ("Expected.java", "class Expected {}"),
            ("Other.java", "class Other {}"),
        ],
        &[],
    );
    assert_eq!(calls(&result, "Use.java").count(), 0, "{result:?}");
}

#[test]
fn java_class_chain_precedes_nearer_interfaces() {
    let source = "class A { public void run() {} } class B extends A {} interface I { void run(); } class Use extends B implements I { void start() { run(); this.run(); } }";
    let result = resolution("java", &[("Use.java", source)], &[]);
    let edges = calls(&result, "Use.java").collect::<Vec<_>>();
    assert_eq!(edges.len(), 2, "{result:?}");
    assert!(
        edges
            .iter()
            .all(|edge| target_path_ends_with(edge, &["A", "run"]))
    );
}

#[test]
fn override_parameters_keep_resolved_package_identity() {
    let result = resolution(
        "java",
        &[
            (
                "Use.java",
                "import right.Entry; class Use extends Base { void put(Entry v) {} void start() { put(null); } }",
            ),
            (
                "Base.java",
                "import left.Entry; class Base { void put(Entry v) {} }",
            ),
            ("Left.java", "package left; class Entry {}"),
            ("Right.java", "package right; class Entry {}"),
        ],
        &[],
    );
    assert_eq!(calls(&result, "Use.java").count(), 0, "{result:?}");
}

#[test]
fn java_calls_follow_the_enclosing_class_single_import_and_package() {
    let source = concat!(
        "package sample; import other.Tools; import static other.Tools.launch;\n",
        "class Client { void run() { stop(); this.stop(); Tools.launch(); launch(); Peer.work(); } void stop() {} }\n",
    );
    let result = resolution(
        "java",
        &[
            ("Client.java", source),
            (
                "Tools.java",
                "package other; public class Tools { public static void launch() {} }",
            ),
            (
                "Peer.java",
                "package sample; class Peer { static void work() {} }",
            ),
        ],
        &[],
    );
    let edges = calls(&result, "Client.java").collect::<Vec<_>>();
    assert_eq!(edges.len(), 5, "{edges:?}");
    for (edge, target) in edges
        .iter()
        .zip(["stop", "stop", "launch", "launch", "work"])
    {
        assert!(target_path_ends_with(edge, &[target]), "{edge:?}");
        assert!(
            edge.edge_from
                .as_ref()
                .expect("caller address")
                .as_str()
                .ends_with("#Client/run")
        );
    }
}

#[test]
fn kotlin_calls_follow_the_package_alias_and_current_instance() {
    let source = concat!(
        "package sample\nimport other.launch as start\n",
        "class Client { fun run() { stop(); this.stop(); start(); work() }\nfun stop() {} }\n",
    );
    let result = resolution(
        "kotlin",
        &[
            ("Client.kt", source),
            ("Tools.kt", "package other\nfun launch() {}\n"),
            ("Peer.kt", "package sample\nfun work() {}\n"),
        ],
        &[],
    );
    let edges = calls(&result, "Client.kt").collect::<Vec<_>>();
    assert_eq!(edges.len(), 4, "{edges:?}");
    for (edge, target) in edges.iter().zip(["stop", "stop", "launch", "work"]) {
        assert!(target_path_ends_with(edge, &[target]), "{edge:?}");
    }
}

#[test]
fn jvm_heritage_keeps_class_and_interface_edges_distinct() {
    for (language, files) in [
        (
            "java",
            vec![
                (
                    "Client.java",
                    "package sample; class Client extends Base implements Ready {}",
                ),
                (
                    "Base.java",
                    "package sample; class Base {} interface Ready {}",
                ),
            ],
        ),
        (
            "kotlin",
            vec![
                (
                    "Client.kt",
                    "package sample\nclass Client : Base(), Ready\n",
                ),
                (
                    "Base.kt",
                    "package sample\nopen class Base\ninterface Ready\n",
                ),
            ],
        ),
    ] {
        let result = resolution(language, &files, &[]);
        let edges = result
            .occurrences
            .iter()
            .filter(|row| {
                matches!(
                    row.edge_kind,
                    Some(EdgeKind::Extends | EdgeKind::Implements)
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(edges.len(), 2, "{edges:?}");
        assert!(
            edges
                .iter()
                .any(|edge| edge.edge_kind == Some(EdgeKind::Extends)
                    && target_path_ends_with(edge, &["Base"]))
        );
        assert!(
            edges
                .iter()
                .any(|edge| edge.edge_kind == Some(EdgeKind::Implements)
                    && target_path_ends_with(edge, &["Ready"]))
        );
    }
}

#[test]
fn jvm_overloaded_names_and_shadowed_receivers_do_not_choose_a_declaration_by_order() {
    let source = "class Client { static void run(int value) {} static void run(String value) {} void start(Object Client) { run(1); Client.run(1); } }";
    let result = resolution("java", &[("Client.java", source)], &[]);
    assert_eq!(calls(&result, "Client.java").count(), 0);
}

#[test]
fn kotlin_can_call_a_java_method_with_an_authored_receiver_type() {
    let source = "package sample\nfun call(client: Client) { client.run() }\n";
    let result = resolution(
        "kotlin",
        &[
            ("Use.kt", source),
            (
                "Client.java",
                "package sample; public class Client { public void run() {} }",
            ),
        ],
        &[],
    );
    let edges = calls(&result, "Use.kt").collect::<Vec<_>>();
    assert_eq!(edges.len(), 1, "{edges:?}");
    assert_eq!(source_of(edges[0], source), "client.run()");
    assert!(edges[0].target_binding.is_some());
}

#[test]
fn jvm_calls_find_a_unique_inherited_method() {
    for (language, files, caller) in [
        (
            "java",
            vec![
                (
                    "Client.java",
                    "package sample; class Client extends Base { void start() { run(); this.run(); } }",
                ),
                ("Base.java", "package sample; class Base { void run() {} }"),
            ],
            "Client.java",
        ),
        (
            "kotlin",
            vec![
                (
                    "Client.kt",
                    "package sample\nclass Client : Base() { fun start() { run(); this.run() } }\n",
                ),
                (
                    "Base.kt",
                    "package sample\nopen class Base { fun run() {} }\n",
                ),
            ],
            "Client.kt",
        ),
    ] {
        let result = resolution(language, &files, &[]);
        let edges = calls(&result, caller)
            .filter(|edge| target_path_ends_with(edge, &["run"]))
            .collect::<Vec<_>>();
        assert_eq!(edges.len(), 2, "{edges:?}");
        assert!(
            edges
                .iter()
                .all(|edge| target_path_ends_with(edge, &["Base", "run"]))
        );
    }
}

#[test]
fn kotlin_constructed_receivers_and_java_written_receivers_select_the_declared_type() {
    for (language, path, source) in [
        (
            "java",
            "Client.java",
            "class Client { void run() { Client value = new Client(); value.stop(); } void stop() {} }",
        ),
        (
            "kotlin",
            "Client.kt",
            "class Client { fun run() { val value = Client(); value.stop() }\nfun stop() {} }",
        ),
    ] {
        let result = resolution(language, &[(path, source)], &[]);
        assert!(calls(&result, path).any(|edge| target_path_ends_with(edge, &["Client", "stop"])));
    }
}

#[test]
fn a_missing_explicit_import_keeps_its_name_over_the_current_package() {
    for (language, files, caller) in [
        (
            "java",
            vec![
                (
                    "Client.java",
                    "package sample; import other.Peer; class Client { void run() { Peer.work(); } }",
                ),
                (
                    "Peer.java",
                    "package sample; class Peer { static void work() {} }",
                ),
            ],
            "Client.java",
        ),
        (
            "kotlin",
            vec![
                (
                    "Client.kt",
                    "package sample\nimport other.work\nfun run() { work() }\n",
                ),
                ("Peer.kt", "package sample\nfun work() {}\n"),
            ],
            "Client.kt",
        ),
    ] {
        let result = resolution(language, &files, &[]);
        assert_eq!(calls(&result, caller).count(), 0);
        assert!(
            result
                .omitted
                .get(&EdgeKind::Calls)
                .is_some_and(|count| *count > 0)
        );
    }
}

#[test]
fn java_shadowed_receivers_select_the_local_scope_and_declaration_position() {
    for (source, site, expected) in [
        (
            "class Use { Client c; void start() { c.run(); Other c = null; } }",
            "c.run()",
            Some("Client"),
        ),
        (
            "class Use { Client c; void start() { for (Other c : values) c.run(); } }",
            "c.run()",
            Some("Other"),
        ),
        (
            "class Use { Client c; void start() { values.each(c -> c.run()); } }",
            "c.run()",
            None,
        ),
        (
            "class Use { Client c; void start() { if (x instanceof Other c) c.run(); } }",
            "c.run()",
            None,
        ),
        (
            "class Use { Client c; void start() { try (Other c = open()) { c.run(); } } }",
            "c.run()",
            Some("Other"),
        ),
        (
            "enum Enum { VALUE; Client c; } class Use { void start() { c.run(); } }",
            "c.run()",
            None,
        ),
    ] {
        let result = resolution(
            "java",
            &[
                ("Use.java", source),
                ("Client.java", "class Client { void run() {} }"),
                ("Other.java", "class Other { void run() {} }"),
            ],
            &[],
        );
        let edges = calls(&result, "Use.java")
            .filter(|edge| source_of(edge, source) == site)
            .collect::<Vec<_>>();
        match expected {
            Some(owner) => {
                assert_eq!(edges.len(), 1, "{source}: {edges:?}");
                assert!(target_path_ends_with(edges[0], &[owner, "run"]));
            }
            None => assert!(edges.is_empty(), "{source}: {edges:?}"),
        }
    }
}

#[test]
fn jvm_source_visibility_never_crosses_modules_or_main_into_tests() {
    for (caller_path, target_path, expected) in [
        (
            "src/main/java/sample/Use.java",
            "src/test/java/sample/Client.java",
            0,
        ),
        (
            "left/src/main/java/sample/Use.java",
            "right/src/main/java/sample/Client.java",
            0,
        ),
        (
            "left/src/test/java/sample/Use.java",
            "right/src/main/java/sample/Client.java",
            0,
        ),
        (
            "left/src/test/java/sample/Use.java",
            "left/src/main/java/sample/Client.java",
            1,
        ),
        (
            "left/src/main/java/sample/Use.java",
            "left/src/main/java/sample/Client.java",
            1,
        ),
    ] {
        let result = resolution(
            "java",
            &[
                (
                    caller_path,
                    "package sample; import other.*; class Use { void start() { Client.run(); } }",
                ),
                (
                    target_path,
                    "package sample; class Client { static void run() {} }",
                ),
            ],
            &[],
        );
        assert_eq!(
            calls(&result, caller_path).count(),
            expected,
            "{caller_path}, {target_path}: {result:?}"
        );
    }
    let result = resolution(
        "java",
        &[
            (
                "src/main/java/sample/Use.java",
                "package sample; class Use { void start() { Client.run(); } }",
            ),
            (
                "src/main/java/sample/Client.java",
                "package sample; class Client { static void run() {} }",
            ),
            (
                "src/main/java/sample/Other.java",
                "package sample; class Client { static void run() {} }",
            ),
        ],
        &[],
    );
    assert_eq!(calls(&result, "src/main/java/sample/Use.java").count(), 0);
}

#[test]
fn java_member_lookup_checks_bases_before_outer_scopes_and_imports() {
    for source in [
        "package sample; import static other.Tools.run; class Use extends Base { void start() { run(); } }",
        "package sample; class Outer { void run() {} class Use extends Base { void start() { run(); } } }",
    ] {
        let result = resolution(
            "java",
            &[
                ("Use.java", source),
                ("Base.java", "package sample; class Base { void run() {} }"),
                (
                    "Tools.java",
                    "package other; class Tools { static void run() {} }",
                ),
            ],
            &[],
        );
        let edges = calls(&result, "Use.java").collect::<Vec<_>>();
        assert_eq!(edges.len(), 1, "{edges:?}");
        assert!(target_path_ends_with(edges[0], &["Base", "run"]));
    }
}

#[test]
fn java_overloads_unknown_bases_and_nonstatic_imports_never_supply_guessed_calls() {
    for source in [
        "package sample; class Use extends Base { void run(String value) {} void start() { run(1); } }",
        "package sample; class Use extends Missing { void run(String value) {} void start() { run(1); } }",
        "package sample; import other.Tools.*; class Use { void start() { run(); } }",
        "package sample; class Use { void start() { Default.run(); } }",
    ] {
        let result = resolution(
            "java",
            &[
                ("Use.java", source),
                (
                    "Base.java",
                    "package sample; class Base { void run(int value) {} }",
                ),
                (
                    "Tools.java",
                    "package other; class Tools { static void run() {} }",
                ),
                ("Default.java", "class Default { static void run() {} }"),
            ],
            &[],
        );
        assert_eq!(
            calls(&result, "Use.java").count(),
            0,
            "{source}: {result:?}"
        );
    }
}

#[test]
fn java_base_names_first_search_the_enclosing_class() {
    let result = resolution(
        "java",
        &[
            (
                "Outer.java",
                "package sample; class Outer { class Base {} class Inner extends Base {} }",
            ),
            ("Base.java", "package sample; class Base {}"),
        ],
        &[],
    );
    let edges = result
        .occurrences
        .iter()
        .filter(|edge| edge.edge_kind == Some(EdgeKind::Extends))
        .collect::<Vec<_>>();
    assert_eq!(edges.len(), 1);
    assert!(target_path_ends_with(edges[0], &["Outer", "Base"]));
}

#[test]
fn java_loop_receiver_starts_after_the_iterable_expression() {
    let source = "class Use { Client c; void start() { for (Other c : c.peers()) c.run(); } }";
    let result = resolution(
        "java",
        &[
            ("Use.java", source),
            (
                "Client.java",
                "class Client { Other[] peers() { return null; } }",
            ),
            ("Other.java", "class Other { void run() {} }"),
        ],
        &[],
    );
    let edges = calls(&result, "Use.java").collect::<Vec<_>>();
    assert_eq!(edges.len(), 2, "{edges:?}");
    assert!(
        edges
            .iter()
            .any(|edge| source_of(edge, source) == "c.peers()"
                && target_path_ends_with(edge, &["Client", "peers"]))
    );
    assert!(edges.iter().any(|edge| source_of(edge, source) == "c.run()"
        && target_path_ends_with(edge, &["Other", "run"])));
}

#[test]
fn jvm_same_named_classes_never_supply_members_from_another_root() {
    for (language, caller, own, foreign) in [
        (
            "java",
            "package sample; class Use { void start() { Client.run(); } }",
            "package sample; class Client {}",
            "package sample; class Client { static void run() {} }",
        ),
        (
            "kotlin",
            "package sample\nclass Use { fun start() { Client.run() } }",
            "package sample\nclass Client",
            "package sample\nclass Client { companion object { fun run() {} } }",
        ),
    ] {
        let extension = if language == "java" { "java" } else { "kt" };
        let caller_path = format!("left/src/main/{language}/sample/Use.{extension}");
        let own_path = format!("left/src/main/{language}/sample/Client.{extension}");
        let foreign_path = format!("right/src/main/{language}/sample/Client.{extension}");
        let result = resolution(
            language,
            &[
                (caller_path.as_str(), caller),
                (own_path.as_str(), own),
                (foreign_path.as_str(), foreign),
            ],
            &[],
        );
        assert_eq!(calls(&result, &caller_path).count(), 0, "{result:?}");
    }
}

#[test]
fn kotlin_implicit_receivers_and_class_qualifiers_never_use_instance_methods() {
    for source in [
        "class Use { fun stop() {}\nfun start(x: Other) { x.apply { stop() } } }",
        "class Use { fun stop() {}\nfun Other.start() { this.stop() } }",
        "class Use { fun create() {}\nfun start() { Use.create() } }",
    ] {
        let result = resolution(
            "kotlin",
            &[
                ("Use.kt", source),
                ("Other.kt", "class Other { fun stop() {} }"),
            ],
            &[],
        );
        assert_eq!(calls(&result, "Use.kt").count(), 0, "{source}: {result:?}");
    }
}

#[test]
fn kotlin_calls_share_the_companion_names_retained_on_the_owner() {
    use std::fmt::Write as _;
    let mut source = String::from("class Plain { fun helper() {}\n");
    for n in 0..128 {
        writeln!(source, "fun f{n}() {{ helper() }}").expect("method");
    }
    source.push_str("}\nclass Other { companion object Named { fun helper() {} } }\n");
    let result = super::resolution_by(
        "kotlin",
        &[("Use.kt", &source)],
        &[],
        &|graph, documents, input| {
            super::super::resolve_by(graph, (documents, &[]), input, |index, work, result| {
                let plain = index.jvm.lookup(index, "Plain")[0];
                let other = index.jvm.lookup(index, "Other")[0];
                let reads = || {
                    index
                        .jvm
                        .companion_reads
                        .load(std::sync::atomic::Ordering::Relaxed)
                };
                let before = reads();
                index.resolve_files(work, result);
                assert!(
                    reads() - before >= 128,
                    "each helper call used the owner index"
                );
                assert!(index.jvm.companions(plain).is_empty());
                let names = index.jvm.companions(other);
                assert_eq!(names.len(), 1);
                assert_eq!(names[0].as_ref(), "Other.Named");
            })
        },
    );
    assert_eq!(calls(&result, "Use.kt").count(), 128);
}

#[test]
fn kotlin_companions_precede_package_functions_and_catch_bindings_hide_fields() {
    let source = "class Use { val c: Client = Client()\ncompanion object { fun create() {} }\nfun start() { create(); try {} catch (c: Other) { c.run() } } }\nfun create() {}";
    let result = resolution(
        "kotlin",
        &[
            ("Use.kt", source),
            ("Client.kt", "class Client { fun run() {} }"),
            ("Other.kt", "class Other { fun run() {} }"),
        ],
        &[],
    );
    let edges = calls(&result, "Use.kt").collect::<Vec<_>>();
    assert_eq!(edges.len(), 3, "{edges:?}");
    assert!(
        edges
            .iter()
            .any(|edge| source_of(edge, source) == "Client()"
                && target_path_ends_with(edge, &["Client"]))
    );
    assert!(
        edges
            .iter()
            .any(|edge| target_path_ends_with(edge, &["Use", "Companion", "create"]))
    );
    assert!(
        edges
            .iter()
            .any(|edge| target_path_ends_with(edge, &["Other", "run"]))
    );
}

#[test]
fn kotlin_loop_elements_never_take_the_iterable_constructor_type() {
    let source = "class Use { fun start() { for (c in Peers()) c.run() } }";
    let result = resolution(
        "kotlin",
        &[
            ("Use.kt", source),
            ("Peers.kt", "class Peers { fun run() {} }"),
        ],
        &[],
    );
    assert!(!calls(&result, "Use.kt").any(|edge| source_of(edge, source) == "c.run()"));
}

#[test]
fn jvm_unknown_bases_admit_only_own_applicable_methods_and_project_receivers() {
    for (language, path, source) in [
        (
            "java",
            "Use.java",
            "class Use extends Missing { Client c; void helper(int n) {} void start() { helper(1); this.helper(2); c.save(); helper(); absent(); new Client(); } }",
        ),
        (
            "kotlin",
            "Use.kt",
            "class Use : Missing() { val c: Client = Client()\nfun helper(n: Int) {}\nfun start() { helper(1); this.helper(2); c.save(); helper(); absent(); Client() } }",
        ),
    ] {
        let client_path = if language == "java" {
            "Client.java"
        } else {
            "Client.kt"
        };
        let client = if language == "java" {
            "class Client { void save() {} }"
        } else {
            "class Client { fun save() {} }"
        };
        let result = resolution(language, &[(path, source), (client_path, client)], &[]);
        let edges = calls(&result, path).collect::<Vec<_>>();
        assert_eq!(
            edges
                .iter()
                .filter(|edge| target_path_ends_with(edge, &["Use", "helper"]))
                .count(),
            2,
            "{result:?}"
        );
        assert!(
            edges
                .iter()
                .any(|edge| target_path_ends_with(edge, &["Client", "save"]))
        );
        assert!(
            edges
                .iter()
                .any(|edge| target_path_ends_with(edge, &["Client"])),
            "{language}: {edges:?}"
        );
    }
}

#[test]
fn jvm_overrides_keep_the_nearest_written_signature() {
    for (language, path, source) in [
        (
            "java",
            "Use.java",
            "interface Base { void save(int n); } class Use implements Base { public void save(int n) {} void start() { save(1); this.save(2); } }",
        ),
        (
            "kotlin",
            "Use.kt",
            "interface Base { fun save(n: Int) }\nclass Use : Base { override fun save(n: Int) {}\nfun start() { save(1); this.save(2) } }",
        ),
    ] {
        let result = resolution(language, &[(path, source)], &[]);
        let edges = calls(&result, path).collect::<Vec<_>>();
        assert_eq!(edges.len(), 2, "{result:?}");
        assert!(
            edges
                .iter()
                .all(|edge| target_path_ends_with(edge, &["Use", "save"]))
        );
    }
}

#[test]
fn jvm_this_fields_keep_the_class_binding_over_local_names() {
    for (language, path, source, client_path, client) in [
        (
            "java",
            "Use.java",
            "class Use { Client c; void start(Object c) { this.c.save(); } }",
            "Client.java",
            "class Client { void save() {} }",
        ),
        (
            "kotlin",
            "Use.kt",
            "class Use { val c: Client = Client()\nfun start(c: Any) { this.c.save() } }",
            "Client.kt",
            "class Client { fun save() {} }",
        ),
    ] {
        let result = resolution(language, &[(path, source), (client_path, client)], &[]);
        assert!(
            calls(&result, path).any(|edge| source_of(edge, source) == "this.c.save()"
                && target_path_ends_with(edge, &["Client", "save"]))
        );
    }
}

#[test]
fn jvm_super_calls_start_at_the_authored_class_base() {
    for (language, path, source) in [
        (
            "java",
            "Use.java",
            "class Base { void run() {} } class Use extends Base { void run() {} void start() { super.run(); this.run(); } }",
        ),
        (
            "kotlin",
            "Use.kt",
            "open class Base { open fun run() {} }\nclass Use : Base() { override fun run() {}\nfun start() { super.run(); this.run() } }",
        ),
    ] {
        let result = resolution(language, &[(path, source)], &[]);
        let edges = calls(&result, path).collect::<Vec<_>>();
        let methods = if language == "kotlin" {
            assert_eq!(source_of(edges[0], source), "Base()");
            assert!(target_path_ends_with(edges[0], &["Base"]));
            &edges[1..]
        } else {
            &edges[..]
        };
        assert_eq!(methods.len(), 2, "{result:?}");
        assert!(target_path_ends_with(methods[0], &["Base", "run"]));
        assert!(target_path_ends_with(methods[1], &["Use", "run"]));
    }
}

#[test]
fn equal_inherited_interface_methods_keep_each_declaration() {
    for (language, path, source) in [
        (
            "java",
            "Use.java",
            concat!(
                "interface A { String name(); } interface B { String name(); } ",
                "interface Both extends A, B { default void start() { name(); this.name(); } } ",
                "class Use { void start(Both value) { value.name(); } }"
            ),
        ),
        (
            "kotlin",
            "Use.kt",
            concat!(
                "interface A { fun name(): String }\ninterface B { fun name(): String }\n",
                "interface Both : A, B { fun start() { name(); this.name() } }\n",
                "fun start(value: Both) { value.name() }"
            ),
        ),
    ] {
        let result = resolution(language, &[(path, source)], &[]);
        let edges = calls(&result, path).collect::<Vec<_>>();
        assert_eq!(edges.len(), 6, "{result:?}");
        for call in ["name()", "this.name()", "value.name()"] {
            let found = edges
                .iter()
                .filter(|edge| source_of(edge, source) == call)
                .collect::<Vec<_>>();
            assert_eq!(found.len(), 2, "{call}: {result:?}");
            for owner in ["A", "B"] {
                let edge = found
                    .iter()
                    .find(|edge| target_path_ends_with(edge, &[owner, "name"]))
                    .expect("each inherited declaration");
                assert!(edge.target_binding.is_some());
                assert!(
                    edge.edge_from
                        .as_ref()
                        .is_some_and(|from| from.as_str().ends_with("start"))
                );
            }
            assert_ne!(found[0].target_binding, found[1].target_binding);
        }
    }
}

#[test]
fn an_own_override_keeps_one_interface_call_target() {
    for (language, path, source) in [
        (
            "java",
            "Use.java",
            concat!(
                "interface A { String name(); } interface B { String name(); } ",
                "interface Both extends A, B { String name(); ",
                "default void start() { name(); this.name(); } }"
            ),
        ),
        (
            "kotlin",
            "Use.kt",
            concat!(
                "interface A { fun name(): String }\ninterface B { fun name(): String }\n",
                "interface Both : A, B { override fun name(): String\n",
                "fun start() { name(); this.name() } }"
            ),
        ),
    ] {
        let result = resolution(language, &[(path, source)], &[]);
        let edges = calls(&result, path).collect::<Vec<_>>();
        assert_eq!(edges.len(), 2, "{result:?}");
        assert!(
            edges
                .iter()
                .all(|edge| target_path_ends_with(edge, &["Both", "name"]))
        );
    }
}

#[test]
fn tied_interface_methods_do_not_guess_an_overload_or_an_unknown_signature() {
    for (language, path, sources) in [
        (
            "java",
            "Use.java",
            &[
                "interface A<T> { void run(T x); } interface B<T> { void run(T x); } interface Both extends A<String>, B<Integer> { default void start(String x) { run(x); this.run(x); } }",
                "interface A { void run(Missing x); } interface B { void run(Missing x); } interface Both extends A, B { default void start(Missing x) { run(x); this.run(x); } }",
                "interface A { void run(); } interface B { void run(); } interface Both extends A, B, Missing { default void start() { run(); this.run(); } }",
                "import missing.String; interface A { void run(String x); } interface B { void run(String x); } interface Both extends A, B { default void start(String x) { run(x); this.run(x); } }",
                "interface A { void run(int x); } interface B { void run(int x); } interface Both extends A, B { default void start() { run(\"x\"); this.run(\"x\"); } }",
            ][..],
        ),
        (
            "kotlin",
            "Use.kt",
            &[
                "interface A<T> { fun run(x: T) }\ninterface B<T> { fun run(x: T) }\ninterface Both : A<String>, B<Int> { fun start(x: String) { run(x); this.run(x) } }",
                "interface A { fun run(x: Missing) }\ninterface B { fun run(x: Missing) }\ninterface Both : A, B { fun start(x: Missing) { run(x); this.run(x) } }",
                "interface A { fun run() }\ninterface B { fun run() }\ninterface Both : A, B, Missing { fun start() { run(); this.run() } }",
                "import missing.String\ninterface A { fun run(x: String) }\ninterface B { fun run(x: String) }\ninterface Both : A, B { fun start(x: String) { run(x); this.run(x) } }",
                "interface A { fun run(x: Int) }\ninterface B { fun run(x: Int) }\ninterface Both : A, B { fun start() { run(\"x\"); this.run(\"x\") } }",
            ][..],
        ),
    ] {
        for &source in sources {
            let result = resolution(language, &[(path, source)], &[]);
            assert_eq!(calls(&result, path).count(), 0, "{source}: {result:?}");
        }
    }
}

#[test]
fn matching_interface_parameter_types_keep_both_calls() {
    for (language, path, source, primitive) in [
        (
            "java",
            "Use.java",
            "class Value {} interface A { void run(Parameter x); } interface B { void run(Parameter x); } interface Both extends A, B { default void start(Parameter x) { run(x); this.run(x); } }",
            "int",
        ),
        (
            "kotlin",
            "Use.kt",
            "class Value {}\ninterface A { fun run(x: Parameter) }\ninterface B { fun run(x: Parameter) }\ninterface Both : A, B { fun start(x: Parameter) { run(x); this.run(x) } }",
            "Int",
        ),
    ] {
        for parameter in [primitive, "Value"] {
            let source = source.replace("Parameter", parameter);
            let result = resolution(language, &[(path, &source)], &[]);
            let edges = calls(&result, path).collect::<Vec<_>>();
            assert_eq!(edges.len(), 4, "{source}: {result:?}");
            for owner in ["A", "B"] {
                assert_eq!(
                    edges
                        .iter()
                        .filter(|edge| target_path_ends_with(edge, &[owner, "run"]))
                        .count(),
                    2
                );
            }
        }
    }
}

#[test]
fn inherited_overloads_keep_exactly_the_applicable_declarations() {
    for (language, path, source) in [
        (
            "java",
            "Use.java",
            "class Value {} interface A { void run(Value x); } interface B { void run(Value x[]); } interface Both extends A, B { default void start(Value x) { run(x); this.run(x); } }",
        ),
        (
            "java",
            "Use.java",
            "interface A { void run(int x); } interface B { void run(String x); } interface Both extends A, B { default void start() { run(1); this.run(1); } }",
        ),
        (
            "kotlin",
            "Use.kt",
            "interface A { fun run(x: Int) }\ninterface B { fun run(x: String) }\ninterface Both : A, B { fun start() { run(1); this.run(1) } }",
        ),
    ] {
        for tied in [false, true] {
            let source = if !tied {
                source.to_owned()
            } else if language == "java" {
                let parameter = if source.contains("Value") {
                    "Value"
                } else {
                    "int"
                };
                source.replace(
                    "interface Both extends A, B",
                    &format!(
                        "interface C {{ void run({parameter} x); }} interface Both extends A, B, C"
                    ),
                )
            } else {
                source.replace(
                    "interface Both : A, B",
                    "interface C { fun run(x: Int) }\ninterface Both : A, B, C",
                )
            };
            let answer = resolution(language, &[(path, &source)], &[]);
            let edges = calls(&answer, path).collect::<Vec<_>>();
            assert_eq!(
                edges.len(),
                if tied { 4 } else { 2 },
                "{source}: {answer:?}"
            );
            for owner in ["A", "C"] {
                assert_eq!(
                    edges
                        .iter()
                        .filter(|edge| target_path_ends_with(edge, &[owner, "run"]))
                        .count(),
                    if owner == "A" || tied { 2 } else { 0 }
                );
            }
        }
    }
}

#[test]
fn array_rank_edits_invalidate_unchanged_java_callers() {
    use super::{parse_sources, resolution_from_parsed};
    let mut previous: Option<std::sync::Arc<crate::static_resolution::StaticReplay>> = None;
    for (parameter, count) in [("int x[]", 1), ("int x  ", 2), ("int[] x", 1)] {
        let b = format!("interface B {{ void run({parameter}); }}");
        let sources = [
            ("A.java", "interface A { void run(int x); }"),
            ("B.java", b.as_str()),
            (
                "Both.java",
                "interface Both extends A, B { default void start() { run(1); } }",
            ),
        ];
        let parsed = parse_sources(&sources);
        let mut warm = resolution_from_parsed(
            "java",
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
        let cold = resolution("java", &sources, &[]);
        for answer in [&warm, &cold] {
            let edges = calls(answer, "Both.java").collect::<Vec<_>>();
            assert_eq!(edges.len(), count, "{parameter}: {answer:?}");
            assert!(
                edges
                    .iter()
                    .any(|edge| target_path_ends_with(edge, &["A", "run"]))
            );
        }
    }
}

#[test]
fn java_local_array_rank_selects_the_matching_interface() {
    for (local, owner) in [
        ("int v = 1", "A"),
        ("int v[] = {1}", "B"),
        ("int[] v = {1}", "B"),
        ("int first = 0, v[] = {1}", "B"),
        ("int[] v[] = {{1}}", "C"),
    ] {
        let source = format!(
            "interface A {{ void run(int x); }} interface B {{ void run(int[] x); }}
             interface C {{ void run(int[][] x); }} interface Both extends A, B, C {{
             default void start() {{ {local}; run(v); }} }}"
        );
        let answer = resolution("java", &[("Use.java", &source)], &[]);
        let edges = calls(&answer, "Use.java").collect::<Vec<_>>();
        assert_eq!(edges.len(), 1, "{local}: {edges:?}");
        assert!(
            target_path_ends_with(edges[0], &[owner, "run"]),
            "{local}: {edges:?}"
        );
    }
}

#[test]
fn equivalent_java_array_declarators_and_nested_calls_keep_both_targets() {
    for (parameter, argument, repeats) in [
        ("int[]", "values", 1),
        ("Value", "make()", 128),
        ("Value", "new Value()", 1),
    ] {
        let other = if parameter == "int[]" {
            "int x[]"
        } else {
            "Value x"
        };
        let body = format!("run({argument});").repeat(repeats);
        let source = format!(
            "class Value {{}} interface A {{ void run({parameter} x); }}
            interface B {{ void run({other}); }} interface Both extends A, B {{
            Value make(); default void start(int values[]) {{ {body} }} }}"
        );
        let answer = resolution("java", &[("Use.java", &source)], &[]);
        for owner in ["A", "B"] {
            assert_eq!(
                calls(&answer, "Use.java")
                    .filter(|edge| target_path_ends_with(edge, &[owner, "run"]))
                    .count(),
                repeats
            );
        }
    }
}
