//! Trait object and opaque receivers use the trait's declared method.

use super::rust_read_values::{ROOT, after_an_edit, calls, calls_in};

const GO: &str = "pub trait Go { fn go(&self); fn dflt(&self) {} }";

#[test]
fn trait_objects_and_opaque_types_call_the_declared_method() {
    for written in [
        "&dyn Go",
        "Box<dyn Go>",
        "impl Go",
        "&impl Go",
        "std::rc::Rc<dyn Go>",
        "std::sync::Arc<dyn Go>",
        "&(dyn Go + 'static)",
        "Box<dyn Go + 'static>",
    ] {
        for member in ["go", "dflt"] {
            let site = format!("x.{member}()");
            let source = format!("{GO} pub fn run(x: {written}) {{ {site}; }}");
            assert_eq!(
                calls(&source, &site),
                [format!("{ROOT}#Go/{member}")],
                "{written}"
            );
        }
    }
}

#[test]
fn a_supertrait_declares_the_method_and_distinct_bounds_are_ambiguous() {
    for written in ["&dyn Sub", "impl Sub", "Box<dyn Sub>"] {
        for header in ["Sub: Go", "Sub where Self: Go"] {
            let source =
                format!("{GO} pub trait {header} {{}} pub fn run(x: {written}) {{ x.go(); }}");
            assert_eq!(calls(&source, "x.go()"), [format!("{ROOT}#Go/go")]);
        }
    }
    for written in ["impl Go + Other", "&(dyn Both)"] {
        let source = format!(
            "{GO} pub trait Other {{ fn go(&self); }}
            pub trait Both: Go + Other {{}} pub fn run(x: {written}) {{ x.go(); }}"
        );
        assert!(calls(&source, "x.go()").is_empty(), "{written}");
    }
    let source = format!(
        "{GO} pub trait Sub: Go {{}} pub trait Both: Sub + Go {{}}
        pub fn run(x: &dyn Both) {{ x.go(); }}"
    );
    assert_eq!(calls(&source, "x.go()"), [format!("{ROOT}#Go/go")]);
}

#[test]
fn trait_object_pointers_keep_the_pointer_method_precedence() {
    for written in [
        "Box<dyn Go>",
        "std::rc::Rc<dyn Go>",
        "std::sync::Arc<dyn Go>",
    ] {
        let source = format!(
            "pub trait Go {{ fn go(&self); fn clone(&self); }}
            pub fn run(x: {written}) {{ x.go(); x.clone(); }}"
        );
        assert_eq!(calls(&source, "x.go()"), [format!("{ROOT}#Go/go")]);
        if written == "Box<dyn Go>" {
            assert_eq!(calls(&source, "x.clone()"), [format!("{ROOT}#Go/clone")]);
        } else {
            assert!(calls(&source, "x.clone()").is_empty());
        }
        let source = format!(
            "pub trait Go {{ fn go(&self); }}
            pub trait Other {{ fn go(&self); }}
            impl Other for {written} {{ fn go(&self) {{}} }}
            pub fn run(x: {written}) {{ x.go(); }}"
        );
        assert!(calls(&source, "x.go()").is_empty());
    }
}

#[test]
fn a_supertrait_header_edit_reaches_trait_object_callers() {
    let library = "mod other; use other::{Go, Sub}; pub fn run(x: &dyn Sub) { x.go(); }";
    let before = format!("{GO} pub trait Sub: Go {{}}");
    let after = format!("{GO} pub trait Other {{ fn go(&self); }} pub trait Sub: Go + Other {{}}");
    let [first, second] = after_an_edit(
        &[("src/lib.rs", library), ("src/other.rs", &before)],
        &[("src/lib.rs", library), ("src/other.rs", &after)],
        "x.go()",
    );
    assert_eq!(first, [format!("{ROOT}/other#Go/go")]);
    assert!(second.is_empty());
}

#[test]
fn named_generic_bounds_keep_their_declared_method() {
    for signature in [
        "run<X: Go>(x: X)",
        "run<X: Go>(x: &X)",
        "run<X>(x: X) where X: Go",
    ] {
        let source = format!("{GO} pub fn {signature} {{ x.go(); }}");
        assert_eq!(calls(&source, "x.go()"), [format!("{ROOT}#Go/go")]);
    }
}

#[test]
fn an_inherent_object_method_excludes_a_trait_answer() {
    for condition in ["", "#[cfg(unknown)]"] {
        let source = format!(
            "{GO} {condition} impl dyn Go {{ pub fn go(&self) {{}} }}
            pub fn run(x: &dyn Go) {{ x.go(); }}"
        );
        assert!(calls(&source, "x.go()").is_empty());
    }
    let source = format!(
        "{GO} #[cfg(any())] impl dyn Go {{ pub fn go(&self) {{}} }}
        pub fn run(x: &dyn Go) {{ x.go(); }}"
    );
    assert_eq!(calls(&source, "x.go()"), [format!("{ROOT}#Go/go")]);
}

#[test]
fn a_named_generic_bound_also_sees_the_supertrait_method() {
    let source = format!("{GO} pub trait Sub: Go {{}} pub fn run<X: Sub>(x: X) {{ x.go(); }}");
    assert_eq!(calls(&source, "x.go()"), [format!("{ROOT}#Go/go")]);
}

#[test]
fn an_associated_type_in_another_bound_keeps_the_method_call() {
    let source = "trait Output { type read; }
        trait Read { fn read(&self); }
        fn run<T: Read + Output>(x: &T) { x.read(); T::read(x); }";
    for site in ["x.read()", "T::read(x)"] {
        assert_eq!(calls(source, site), [format!("{ROOT}#Read/read")], "{site}");
    }
}

#[test]
fn an_unresolved_supertrait_keeps_the_declared_path_call() {
    let source = "trait Held: Ord + Sized { fn find(key: u8) -> Self; }
        fn run<K: Held>() { K::find(1); }";
    assert_eq!(
        calls_in(&[("src/lib.rs", source)], "src/lib.rs", "K::find(1)"),
        [format!("{ROOT}#Held/find")]
    );
}

#[test]
fn an_unresolved_supertrait_keeps_value_and_reference_methods() {
    let source = "trait Value: Copy + external::Serialize { fn take(self); fn read(&self); }
        fn run<T: Value>(owned: T, borrowed: &T) { borrowed.read(); owned.take(); }";
    assert_eq!(
        calls(source, "borrowed.read()"),
        [format!("{ROOT}#Value/read")]
    );
    assert_eq!(
        calls(source, "owned.take()"),
        [format!("{ROOT}#Value/take")]
    );
}

#[test]
fn an_unresolved_supertrait_keeps_receiver_order() {
    for bounds in ["Copy + Base", "Base + Copy"] {
        let source = format!(
            "trait Base {{ fn go(&self); }}
             trait Sub: {bounds} {{ fn go(self); }}
             fn run<T: Sub>(owned: T, borrowed: &T) {{ owned.go(); borrowed.go(); }}"
        );
        assert_eq!(calls(&source, "owned.go()"), [format!("{ROOT}#Sub/go")]);
        assert_eq!(calls(&source, "borrowed.go()"), [format!("{ROOT}#Base/go")]);
    }
}

#[test]
fn an_unresolved_supertrait_keeps_only_methods_declared_in_the_chain() {
    let source = format!(
        "{GO} trait Middle: external::Serialize + Go {{}}
         trait Sub: Middle + Sized {{}}
         trait Unrelated {{ fn other(&self); fn find(); }}
         fn run<T: Sub>(x: &T) {{ x.go(); x.other(); T::find(); }}"
    );
    assert!(calls(&source, "x.other()").is_empty());
    assert!(calls(&source, "T::find()").is_empty());
    assert_eq!(calls(&source, "x.go()"), [format!("{ROOT}#Go/go")]);
}

#[test]
fn an_unresolved_supertrait_that_appears_reopens_its_callers() {
    let library = "mod bounds; mod parent;
        pub fn run<T: bounds::Sub>(x: T) { x.go(); }";
    let bounds = "pub trait Sub: crate::parent::Base { fn go(&self); }";
    let sources = |parent| {
        [
            ("src/lib.rs", library),
            ("src/bounds.rs", bounds),
            ("src/parent.rs", parent),
        ]
    };
    let [first, second] = after_an_edit(
        &sources("pub trait Other {}"),
        &sources("pub trait Other {} pub trait Base { fn go(self); }"),
        "x.go()",
    );
    assert_eq!(first, [format!("{ROOT}/bounds#Sub/go")]);
    assert_eq!(second, [format!("{ROOT}/parent#Base/go")]);
}

#[test]
fn an_unrelated_inherent_method_on_an_object_keeps_the_bound_call() {
    let source = format!(
        "{GO} impl dyn Go {{ fn other(&self) {{}} }}
        fn run(x: &dyn Go) {{ x.go(); }}"
    );
    assert_eq!(calls(&source, "x.go()"), [format!("{ROOT}#Go/go")]);
}

#[test]
fn markers_do_not_hide_a_trait_method_but_project_bounds_can_compete() {
    for written in [
        "&(dyn Go + Send + Sync)",
        "impl Go + Unpin",
        "Box<dyn Go + Send>",
    ] {
        let source = format!("{GO} fn run(x: {written}) {{ x.go(); }}");
        assert_eq!(
            calls(&source, "x.go()"),
            [format!("{ROOT}#Go/go")],
            "{written}"
        );
    }
    let source = format!(
        "{GO} trait Send {{ fn go(&self); }}
        fn run(x: impl Go + Send) {{ x.go(); }}"
    );
    assert!(calls(&source, "x.go()").is_empty());
}

#[test]
fn an_object_method_on_a_different_trait_has_a_different_receiver() {
    let source = format!(
        "{GO} trait Another {{}} impl dyn Another {{ fn go(&self) {{}} }}
        fn run(x: &dyn Go) {{ x.go(); }}"
    );
    assert_eq!(calls(&source, "x.go()"), [format!("{ROOT}#Go/go")]);
}

#[test]
fn the_earliest_receiver_form_can_belong_to_a_supertrait() {
    for signature in ["run<T: Sub>(x: T)", "run(x: impl Sub)"] {
        for (base, sub, expected) in [("self", "&self", "Base"), ("&self", "self", "Sub")] {
            let source = format!(
                "pub trait Base {{ fn go({base}); }} pub trait Sub: Base {{ fn go({sub}); }}
                pub fn {signature} {{ x.go(); }}"
            );
            assert_eq!(
                calls(&source, "x.go()"),
                [format!("{ROOT}#{expected}/go")],
                "{source}"
            );
        }
    }
    let source = "pub trait Base { fn go(self); } pub trait Sub: Base { fn go(&self); }
        pub fn run<T: Sub>(x: &T) { x.go(); }";
    assert_eq!(calls(source, "x.go()"), [format!("{ROOT}#Sub/go")]);
    let same = "pub trait Base { fn go(&self); } pub trait Sub: Base { fn go(&self); }
        pub fn run<T: Sub>(x: T) { x.go(); }";
    assert!(calls(same, "x.go()").is_empty());
}

#[test]
fn standard_bounds_compete_only_for_their_members() {
    for signature in [
        "run<T: Go + std::fmt::Debug>(x: T)",
        "run(x: impl Go + std::fmt::Debug)",
        "run(x: impl Go + Clone)",
    ] {
        let source = format!("{GO} pub fn {signature} {{ x.go(); }}");
        assert_eq!(
            calls(&source, "x.go()"),
            [format!("{ROOT}#Go/go")],
            "{source}"
        );
    }
    let competing = "trait Go { fn fmt(&self); } fn run(x: impl Go + std::fmt::Debug) { x.fmt(); }";
    assert!(calls(competing, "x.fmt()").is_empty());
    let unknown = format!("{GO} fn run(x: impl Go + missing::Debug) {{ x.go(); }}");
    assert!(calls(&unknown, "x.go()").is_empty());
}

#[test]
fn an_object_alias_with_an_inherent_method_gives_no_trait_edge() {
    let source = format!(
        "{GO} type Obj = dyn Go; impl Obj {{ fn go(&self) {{}} }}
        fn run(x: &Obj) {{ x.go(); }}"
    );
    assert!(calls(&source, "x.go()").is_empty());
}

#[test]
fn an_object_alias_competes_only_on_its_own_trait_and_member() {
    for (implementation, expected) in [
        ("", true),
        ("impl Obj { fn other(&self) {} }", true),
        ("impl Obj {fn go(&self){}}", false),
    ] {
        for ty in ["Obj", "dyn Go"] {
            let source =
                format!("{GO} type Obj=dyn Go; {implementation} fn run(x:&{ty}){{ x.go(); }}");
            assert_eq!(
                calls(&source, "x.go()"),
                expected
                    .then(|| format!("{ROOT}#Go/go"))
                    .into_iter()
                    .collect::<Vec<_>>(),
                "{source}"
            );
        }
    }
}

#[test]
fn object_alias_competition_requires_the_same_auto_traits_and_lifetime() {
    for (alias, receiver, conflict) in [
        ("dyn Go + Send", "dyn Go", false),
        ("dyn Go + Send", "(dyn Go + Send)", true),
        ("dyn Go + Send + Sync", "(dyn Go + Sync + Send)", true),
        ("dyn Go + 'static", "(dyn Go + 'static)", true),
        ("dyn Go + 'static", "(dyn Go + 'a)", false),
    ] {
        let source = format!(
            "{GO} type Obj={alias}; impl Obj {{fn go(&self){{}}}} fn run<'a>(x:&'a {receiver}){{x.go();}}"
        );
        assert_eq!(
            calls(&source, "x.go()"),
            (!conflict)
                .then(|| format!("{ROOT}#Go/go"))
                .into_iter()
                .collect::<Vec<_>>(),
            "{source}"
        );
    }
}
