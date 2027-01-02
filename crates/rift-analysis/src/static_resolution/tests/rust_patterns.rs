//! Types and method choices of Rust pattern bindings.

use super::rust_read_values::{ROOT, after_an_edit, calls_in, header_taken};

const TYPES: &str = "pub struct K; pub struct J;\n\
    impl K { pub fn go(&self) {} } impl J { pub fn go(&self) {} }\n\
    pub enum E { A(K), B(K), Named { value: K }, Unit }\n\
    pub struct Pair(K, J); pub struct Named { value: K }\n\
    pub fn make() -> K { K }";

fn goes_to(body: &str, site: &str, member: &str) {
    let source = format!("{TYPES}{body}");
    assert_eq!(
        calls_in(&[("src/lib.rs", &source)], "src/lib.rs", site),
        [format!("{ROOT}#{member}")],
        "{body}"
    );
}

#[test]
fn project_patterns_select_their_fields_and_tuple_elements() {
    for body in [
        "fn run(e: E) { if let E::A(k) = e { k.go(); } }",
        "fn run(mut e: E) { while let E::A(k) = e { k.go(); e = E::Unit; } }",
        "fn run(e: E) { let E::A(k) = e else { return }; k.go(); }",
        "fn run(e: E) { match e { E::A(k) => k.go(), _ => {} } }",
        "fn run() { let (k, _) = (make(), 1); k.go(); }",
        "fn run() { let (_, k) = (1, make()); k.go(); }",
        "fn run(e: (K, J)) { let (k, _) = e; k.go(); }",
        "fn run(e: (J, J, K)) { let (.., k) = e; k.go(); }",
        "fn run(e: Pair) { let Pair(k, _) = e; k.go(); }",
        "fn run(e: E) { if let E::Named { value: k } = e { k.go(); } }",
        "struct Outer { inner: E } fn run(e: Outer) { if let E::A(k) = e.inner { k.go(); } }",
        "fn run(e: Named) { let Named { value: k } = e; k.go(); }",
        "fn run(e: &E) { if let E::A(k) = e { k.go(); } }",
        "fn run(e: &mut E) { if let E::A(k) = e { k.go(); } }",
        "impl E { fn run(&self) { if let E::A(k) = self { k.go(); } } }",
        "fn run(e: E) { if let E::A(ref k) = e { k.go(); } }",
        "fn run(mut e: E) { if let E::A(ref mut k) = e { k.go(); } }",
        "fn run(e: &(K,)) { let &(ref k,) = e; k.go(); }",
        "fn run((k, _): (K, J)) { k.go(); }",
        "fn run(e: E) { match e { E::A(k) | E::B(k) => k.go(), _ => {} } }",
    ] {
        goes_to(body, "k.go()", "K/go");
    }
    goes_to(
        "fn run(e: Named) { let Named { value } = e; value.go(); }",
        "value.go()",
        "K/go",
    );
    goes_to(
        "impl E { fn go(&self) {} } fn run(e: E) { if let all @ E::A(_) = e { all.go(); } }",
        "all.go()",
        "E/go",
    );
}

#[test]
fn standard_variants_select_their_written_type_argument() {
    for body in [
        "fn run(e: Option<K>) { if let Some(k) = e { k.go(); } }",
        "fn run(e: Option<K>) { let Some(k) = e else { return }; k.go(); }",
        "fn run(e: Option<K>) { match e { Some(k) => k.go(), None => {} } }",
        "fn run(e: &Option<K>) { if let Some(k) = e { k.go(); } }",
        "fn run(e: Result<K, J>) { if let Ok(k) = e { k.go(); } }",
        "fn run(e: Result<J, K>) { if let Err(k) = e { k.go(); } }",
        "fn run(e: std::option::Option<K>) { if let std::option::Option::Some(k) = e { k.go(); } }",
        "use std::option::Option::Some as Present; fn run(e: Option<K>) { if let Present(k) = e { k.go(); } }",
        "fn made() -> Option<K> { None } fn run() { if let Some(k) = made() { k.go(); } }",
        "enum Option<T> { Some(T) } fn run(e: Option<K>) { let Option::Some(k) = e; k.go(); }",
    ] {
        goes_to(body, "k.go()", "K/go");
    }
}

#[test]
fn default_binding_modes_choose_reference_implementations() {
    let types = "pub struct K; pub enum E { A(K) }\n\
        pub trait Read { fn read(self); }\n\
        impl Read for K { fn read(self) {} }\n\
        impl Read for &K { fn read(self) {} }\n\
        impl Read for &mut K { fn read(self) {} }\n";
    for (argument, pattern, expected) in [
        ("E", "E::A(k)", "impl Read for K"),
        ("&E", "E::A(k)", "impl Read for &K"),
        ("E", "E::A(ref k)", "impl Read for &K"),
        ("&mut E", "E::A(k)", "impl Read for &mut K"),
        ("E", "E::A(ref mut k)", "impl Read for &mut K"),
        ("&E", "&E::A(ref k)", "impl Read for &K"),
    ] {
        let source = format!("{types}fn run(mut e: {argument}) {{ let {pattern} = e; k.read(); }}");
        assert_eq!(header_taken(&source, "k.read()").as_deref(), Some(expected));
    }
}

#[test]
fn ambiguous_patterns_and_unknown_imports_have_no_method_target() {
    for body in [
        "enum Mixed { A(K), B(J) } fn run(e: Mixed) { match e { Mixed::A(k) | Mixed::B(k) => k.go() } }",
        "fn run(e: E) { match e { E::A(k) | E::Unit => k.go(), _ => {} } }",
        "fn run(e: Unknown) { if let E::A(k) = e { k.go(); } }",
        "fn run(e: J) { if let E::A(k) = e { k.go(); } }",
        "use unknown::Some; fn run(e: Option<K>) { if let Some(k) = e { k.go(); } }",
        "use unknown::*; fn run(e: Option<K>) { if let Some(k) = e { k.go(); } }",
        "fn run(e: E) { if let shape!(k) = e { k.go(); } }",
        "fn run(e: E) { if let E::A(k) = e { let k = unknown(); k.go(); } }",
        "fn run(e: E) { #[cfg(feature = \"wide\")] if let E::A(k) = e { k.go(); } }",
    ] {
        let source = format!("{TYPES}{body}");
        assert!(
            calls_in(&[("src/lib.rs", &source)], "src/lib.rs", "k.go()").is_empty(),
            "{body}"
        );
    }
}

#[test]
fn project_names_and_reference_fields_keep_their_own_types() {
    goes_to(
        "enum Option<T> { Some(T) } fn run(e: Option<J>) { let Option::Some(k) = e; k.go(); }",
        "k.go()",
        "J/go",
    );
    goes_to(
        "struct RefPair<'a>(&'a K); fn run(e: RefPair<'_>) { let RefPair(k) = e; k.go(); }",
        "k.go()",
        "K/go",
    );
    goes_to(
        "struct Generic<T> { value: T } fn run(e: Generic<J>) { let Generic { value: k } = e; k.go(); }",
        "k.go()",
        "J/go",
    );
    goes_to("fn run() { let ref k = K; k.go(); }", "k.go()", "K/go");
    goes_to(
        "fn run(e: &E) { match e { E::A(k) | E::B(k) => k.go(), _ => {} } }",
        "k.go()",
        "K/go",
    );
}

#[test]
fn cross_file_pattern_reads_change_with_fields_returns_and_imports() {
    let library =
        format!("{TYPES}mod made; use made::E; fn run(e: E) {{ let E::A(k) = e; k.go(); }}");
    // Keep only the enum declared by the other file.
    let library = library.replace("pub enum E { A(K), B(K), Named { value: K }, Unit }", "");
    for (before, after) in [
        ("pub enum E { A(crate::K) }", "pub enum E { A(crate::J) }"),
        (
            "use crate::K as Payload; pub enum E { A(Payload) }",
            "use crate::J as Payload; pub enum E { A(Payload) }",
        ),
    ] {
        let sources = |made| [("src/lib.rs", library.as_str()), ("src/made.rs", made)];
        let [first, second] = after_an_edit(&sources(before), &sources(after), "k.go()");
        assert_eq!(first, [format!("{ROOT}#K/go")]);
        assert_eq!(second, [format!("{ROOT}#J/go")]);
    }
    let library =
        format!("{TYPES}mod made; fn run() {{ if let Some(k) = made::make() {{ k.go(); }} }}");
    let sources = |made| [("src/lib.rs", library.as_str()), ("src/made.rs", made)];
    let [first, second] = after_an_edit(
        &sources("pub fn make() -> Option<crate::K> { None }"),
        &sources("pub fn make() -> Option<crate::J> { None }"),
        "k.go()",
    );
    assert_eq!(first, [format!("{ROOT}#K/go")]);
    assert_eq!(second, [format!("{ROOT}#J/go")]);
}

#[test]
fn cross_file_named_fields_and_generic_headers_are_read_again() {
    for (before, after) in [
        (
            "pub struct Named { pub value: crate::K }",
            "pub struct Named { pub value: crate::J }",
        ),
        (
            "use crate::K as Payload; pub struct Named { pub value: Payload }",
            "use crate::J as Payload; pub struct Named { pub value: Payload }",
        ),
    ] {
        let library = "pub struct K; pub struct J; impl K { fn go(&self) {} } impl J { fn go(&self) {} } mod made; fn run(e: made::Named) { let made::Named { value: k } = e; k.go(); }";
        let sources = |made| [("src/lib.rs", library), ("src/made.rs", made)];
        let [first, second] = after_an_edit(&sources(before), &sources(after), "k.go()");
        assert_eq!(first, [format!("{ROOT}#K/go")]);
        assert_eq!(second, [format!("{ROOT}#J/go")]);
    }
    let library = "pub struct K; pub struct J; impl K { fn go(&self) {} } impl J { fn go(&self) {} } mod made; fn run(e: made::E<K, J>) { let made::E::A(k, _) = e; k.go(); }";
    let sources = |made| [("src/lib.rs", library), ("src/made.rs", made)];
    let [first, second] = after_an_edit(
        &sources("pub enum E<T, U> { A(T, U) }"),
        &sources("pub enum E<U, T> { A(T, U) }"),
        "k.go()",
    );
    assert_eq!(first, [format!("{ROOT}#K/go")]);
    assert_eq!(second, [format!("{ROOT}#J/go")]);
}

#[test]
fn nested_payloads_keep_the_arguments_of_the_constructor_and_alias() {
    for body in [
        "enum Wrap<T> { One(Option<T>) }
         fn run(e: Wrap<K>) { if let Wrap::One(Some(k)) = e { k.go(); } }",
        "enum Wrap<T> { One((T, J)) } type Alias<U> = Wrap<U>;
         fn run(e: Alias<K>) { let Wrap::One((k, _)) = e; k.go(); }",
        "struct Holder<T> { item: Option<T> }
         fn run(e: Holder<K>) { if let Holder { item: Some(k) } = e { k.go(); } }",
    ] {
        goes_to(body, "k.go()", "K/go");
    }
    goes_to(
        "enum Wrap<T, U> { One(Option<U>, T) }
         fn run(e: Wrap<K, J>) { if let Wrap::One(Some(k), _) = e { k.go(); } }",
        "k.go()",
        "J/go",
    );
}

#[test]
fn a_pattern_bound_pointer_checks_the_wrapper_before_the_payload() {
    let run = "fn run(e: Option<Box<K>>) { if let Some(k) = e { k.go(); } }";
    goes_to(run, "k.go()", "K/go");
    let source = format!(
        "{TYPES} trait Other {{ fn go(&self); }}
        impl<T> Other for Box<T> {{ fn go(&self) {{}} }} {run}"
    );
    assert!(calls_in(&[("src/lib.rs", &source)], "src/lib.rs", "k.go()").is_empty());
}

#[test]
fn an_outer_glob_can_supply_the_enum_without_supplying_the_binding() {
    goes_to(
        "#[cfg(test)] mod tests { use super::*; fn run(e: E) { if let E::A(k) = e { k.go(); } } }",
        "k.go()",
        "K/go",
    );
}

#[test]
fn constructor_parameters_belong_to_their_own_declarations() {
    let module = "mod m { pub struct T; pub struct I(pub T); impl T { pub fn go(&self) {} } }";
    let source = format!(
        "{TYPES}{module} struct O<T>(m::I, T);
        fn run(x: O<J>) {{ let O(m::I(k), j) = x; k.go(); j.go(); }}"
    );
    let files = [("src/lib.rs", source.as_str())];
    assert_eq!(
        calls_in(&files, "src/lib.rs", "k.go()"),
        [format!("{ROOT}/m#T/go")]
    );
    assert_eq!(
        calls_in(&files, "src/lib.rs", "j.go()"),
        [format!("{ROOT}#J/go")]
    );
    goes_to(
        "struct I<T>(T); struct O<T>(I<K>, T);
        fn run(x: O<J>) { let O(I(k), _) = x; k.go(); }",
        "k.go()",
        "K/go",
    );
    goes_to(
        "struct I<T>(T); struct O<T>(I<T>);
        fn run(x: O<J>) { let O(I(k)) = x; k.go(); }",
        "k.go()",
        "J/go",
    );
}
