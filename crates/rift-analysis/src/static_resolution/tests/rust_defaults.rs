//! Defaults use the implementation's admission and the trait's declaration.

use super::rust_read_values::{ROOT, after_an_edit, calls, header_taken};
use super::{resolution, source_of, target};
use rift_core::ReferenceRole;

#[test]
fn an_inactive_default_does_not_compete_with_another_method() {
    let source = "pub struct K; pub trait Go { fn go(&self) {} }
        pub trait Other { fn go(&self) {} }
        #[cfg(feature = \"off\")] impl Go for K {}
        #[cfg(not(feature = \"off\"))] impl Other for K {}
        pub fn run(k: K) { k.go(); }";
    let manifest = (
        "Cargo.toml",
        "[package]\nname='fixture'\nversion='0.1.0'\nedition='2021'\n[features]\noff=[]\n",
    );
    let result = resolution("rust", &[("src/lib.rs", source)], &[manifest]);
    let found = result
        .occurrences
        .iter()
        .filter(|row| row.role == ReferenceRole::Call && source_of(row, source) == "k.go()")
        .map(|row| target(row).to_owned())
        .collect::<Vec<_>>();
    assert_eq!(found, [format!("{ROOT}#Other/go")]);
}

#[test]
fn explicit_defaults_keep_placeholder_and_generic_arguments() {
    for (definitions, caller, expected) in [
        (
            "pub trait Go<T> { fn dflt(&self) {} } impl Go<u8> for K {}",
            "pub fn run() { <K as Go<_>>::dflt(&K); }",
            "Go/dflt",
        ),
        (
            "pub trait Go<T> { fn dflt(&self) {} fn run(&self); }",
            "impl<T> Go<T> for K { fn run(&self) { <Self as Go<T>>::dflt(self); } }",
            "Go/dflt",
        ),
        (
            "pub struct H<T>(pub T); pub trait One { fn one(&self) {} } impl One for H<u8> {} impl One for H<u16> {}",
            "pub fn run(h: H<u8>) { <H<_> as One>::one(&h); }",
            "One/one",
        ),
    ] {
        let source = format!("pub struct K; {definitions} {caller}");
        let result = resolution(
            "rust",
            &[("src/lib.rs", &source)],
            &[(
                "Cargo.toml",
                "[package]\nname='fixture'\nversion='0.1.0'\nedition='2021'\n",
            )],
        );
        assert!(
            result
                .occurrences
                .iter()
                .any(|row| row.role == ReferenceRole::Call
                    && target(row) == format!("{ROOT}#{expected}")),
            "{source}"
        );
    }
}

#[test]
fn an_authored_override_hides_the_default_and_owns_its_header() {
    let source = "pub trait Go { fn dflt(&self) {} } impl Go for K { fn dflt(&self) {} }
        pub fn run(k: K) { k.dflt(); }";
    assert_eq!(calls(source, "k.dflt()"), [format!("{ROOT}#K/dflt")]);
    let library = "mod other; use other::{K, Go}; pub fn run(k: K) { k.dflt(); }";
    let before = "pub struct K; pub trait Go { fn dflt(&self) {} } impl Go for K {}";
    let after = "pub struct K; pub trait Go { fn dflt(&self) {} } #[cfg(feature = \"wide\")] impl Go for K {}";
    let [first, second] = after_an_edit(
        &[("src/lib.rs", library), ("src/other.rs", before)],
        &[("src/lib.rs", library), ("src/other.rs", after)],
        "k.dflt()",
    );
    assert_eq!(first, [format!("{ROOT}/other#Go/dflt")]);
    assert!(second.is_empty());
}

#[test]
fn structural_defaults_require_scope_and_configuration() {
    let body = "pub trait Certain { fn on(&self); }
impl Certain for [u8] { fn on(&self) {} }
        mod other { pub trait Other { fn on(&self) {} } }
        impl other::Other for [u8] {}
        pub trait Run { fn run(&self); }
        impl Run for [u8] { fn run(&self) { self.on(); } }";
    assert_eq!(
        header_taken(body, "self.on()").as_deref(),
        Some("impl Certain for [u8]")
    );
    let unknown = "pub trait Maybe { fn on(&self) {} }
        #[cfg(feature = \"wide\")] impl Maybe for [u8] {}
        pub trait Run { fn run(&self); }
        impl Run for [u8] { fn run(&self) { self.on(); } }";
    assert!(calls(unknown, "self.on()").is_empty());
}

#[test]
fn an_authored_method_before_a_standard_one_stays_where_its_scope_is_not_read() {
    const AUTHORED: &str = "impl other::First for [u8; 2] { fn first(&self) {} }";
    const DEFAULT: &str = "impl other::First for [u8; 2] {}";
    let taken = |import: &str, method: &str, implementation: &str| {
        let source = format!(
            "{import}\nmod other {{\npub trait First {{ fn first(&self){method} }}\n}}\n\
             {implementation}\npub trait Run {{ fn run(&self); }}\n\
             impl Run for [u8; 2] {{ fn run(&self) {{ self.first(); }} }}\n"
        );
        header_taken(&source, "self.first()")
    };
    let conditional = "#[cfg(feature = \"wide\")] use other::First;";
    let authored = Some("impl other::First for [u8; 2]");
    for (import, method, implementation, expected) in [
        ("use other::First;", ";", AUTHORED, authored),
        (conditional, ";", AUTHORED, authored),
        ("", ";", AUTHORED, None),
        ("use other::First;", " {}", DEFAULT, Some("pub trait First")),
        (conditional, " {}", DEFAULT, None),
    ] {
        let found = taken(import, method, implementation);
        assert_eq!(found.as_deref(), expected, "{import} {implementation}");
    }
}

#[test]
fn a_trait_of_another_package_keeps_its_method_before_a_standard_one() {
    let source = "use ext::Size;\npub struct K;\npub trait Run { fn run(&self); }
impl Size<K> for [u8; 2] { fn len(&self, _: K) {} }
impl Run for [u8; 2] { fn run(&self) { self.len(K); } }";
    assert_eq!(
        header_taken(source, "self.len(K)").as_deref(),
        Some("impl Size<K> for [u8; 2]")
    );
}

#[test]
fn two_instantiations_of_one_default_name_one_body() {
    let body = "pub trait Go<T> { fn dflt(&self, _: T) {} }
        impl Go<u8> for K {} impl Go<u16> for K {}
        pub fn run(k: K) { k.dflt(1_u8); }";
    assert_eq!(calls(body, "k.dflt(1_u8)"), [format!("{ROOT}#Go/dflt")]);
}

#[test]
fn a_trait_path_names_the_method_of_that_trait_alone() {
    let own = "pub trait Go { fn dflt(&self) {} }
        #[cfg(feature = \"wide\")] impl Go for K {}
        pub fn run(k: K) { Go::dflt(&k); }";
    assert_eq!(calls(own, "Go::dflt(&k)"), [format!("{ROOT}#Go/dflt")]);
    let outside = "pub trait Go { fn dflt(&self) {} } impl Go for K {}
        pub fn run(k: K) { external::Go::dflt(&k); }";
    assert!(calls(outside, "external::Go::dflt(&k)").is_empty());
}

#[test]
fn a_conditional_trait_that_no_import_gives_is_no_candidate() {
    let body = "pub trait Certain { fn dflt(&self) {} } impl Certain for K {}
        mod other {
            #[cfg(feature = \"wide\")] pub trait Maybe { fn dflt(&self) {} }
            #[cfg(feature = \"wide\")] impl Maybe for crate::K {}
        }
        pub fn run(k: K) { k.dflt(); }";
    assert_eq!(calls(body, "k.dflt()"), [format!("{ROOT}#Certain/dflt")]);
}

#[test]
fn a_conditional_trait_default_stays_a_candidate() {
    let body = "pub trait Certain { fn dflt(&self) {} } impl Certain for K {}
        #[cfg(feature = \"wide\")] pub trait Maybe { fn dflt(&self) {} }
        impl Maybe for K {} pub fn run(k: K) { k.dflt(); }";
    assert!(calls(body, "k.dflt()").is_empty());
}

#[test]
fn one_known_trait_survives_unknown_scope_at_the_same_self_form() {
    let body = "use ext::prelude::*; use a::A;
        mod a { pub trait A { fn dflt(&self) {} } }
        mod b { pub trait B { fn dflt(&self) {} } }
        impl a::A for K {} impl b::B for K {}
        pub fn run(k: K) { k.dflt(); }";
    assert_eq!(calls(body, "k.dflt()"), [format!("{ROOT}/a#A/dflt")]);
}

#[test]
fn unknown_scope_with_another_self_form_can_change_the_choice() {
    let body = "use ext::prelude::*; use a::A;
        mod a { pub trait A { fn dflt(&self) {} } }
        mod b { pub trait B { fn dflt(self) where Self: Sized {} } }
        impl a::A for K {} impl b::B for K {}
        pub fn run(k: K) { k.dflt(); }";
    assert!(calls(body, "k.dflt()").is_empty());
}

#[test]
fn a_written_method_keeps_its_edge_beside_a_default_whose_scope_is_not_read() {
    for form in ["&self", "self"] {
        let body = format!(
            "use ext::prelude::*; use a::A;
            mod a {{ pub trait A {{ fn dflt(&self); }} }}
            mod b {{ pub trait B {{ fn dflt({form}) where Self: Sized {{}} }} }}
            impl a::A for K {{ fn dflt(&self) {{}} }} impl b::B for K {{}}
            pub fn run(k: K) {{ k.dflt(); }}"
        );
        assert_eq!(
            calls(&body, "k.dflt()"),
            [format!("{ROOT}#K/dflt")],
            "{form}"
        );
    }
    let built_in = "use ext::prelude::*;
        pub trait Certain { fn on(&self); }
impl Certain for [u8; 2] { fn on(&self) {} }
        mod other { pub trait Other { fn on(self) where Self: Sized {} } }
        impl other::Other for [u8; 2] {}
        pub trait Run { fn run(&self); }
        impl Run for [u8; 2] { fn run(&self) { self.on(); } }";
    assert_eq!(
        header_taken(built_in, "self.on()").as_deref(),
        Some("impl Certain for [u8; 2]")
    );
}

#[test]
fn a_written_method_whose_scope_is_not_read_stays_before_a_default() {
    let body = "use ext::prelude::*; use a::A;
        mod a { pub trait A { fn dflt(&self) {} } }
        mod b { pub trait B { fn dflt(self); } }
        impl a::A for K {} impl b::B for K { fn dflt(self) {} }
        pub fn run(k: K) { k.dflt(); }";
    assert_eq!(calls(body, "k.dflt()"), [format!("{ROOT}#K/dflt")]);
}

#[test]
fn the_first_written_method_of_a_reference_stays_where_its_scope_is_not_read() {
    const WRITTEN: (&str, &str) = (";", "impl early::Early for &K { fn go(self) {} }");
    const DEFAULT: (&str, &str) = (" where Self: Sized {}", "impl early::Early for &K {}");
    let conditional = "#[cfg(feature = \"wide\")] use early::Early;";
    let early = "impl early::Early for &K";
    let late = "impl Late for K";
    for (import, (method, implementation), expected) in [
        ("use early::Early;", WRITTEN, early),
        (conditional, WRITTEN, early),
        ("", WRITTEN, late),
        (conditional, DEFAULT, late),
    ] {
        let source = format!(
            "{import}\n#[derive(Clone, Copy)] pub struct K;\n\
             mod early {{ pub trait Early {{ fn go(self){method} }} }}\n{implementation}\n\
             pub trait Late {{ fn go(self); }}\nimpl Late for K {{ fn go(self) {{}} }}\n\
             pub trait Run {{ fn run(self); }}\n\
             impl Run for &K {{ fn run(self) {{ self.go(); }} }}\n"
        );
        let found = header_taken(&source, "self.go()");
        assert_eq!(
            found.as_deref(),
            Some(expected),
            "{import} {implementation}"
        );
    }
}

#[test]
fn a_default_compares_arguments_in_the_implementing_file() {
    let library = "mod go; mod other; use go::Go; use other::H;
        pub trait Other { fn dflt(&self) {} }
        pub fn run(h: H<u8>) { h.dflt(); }";
    let go = "pub trait Go { fn dflt(&self) {} }";
    let other = "pub struct H<T>(pub T); impl crate::go::Go for H<u16> {}
        impl crate::Other for H<u8> {}";
    assert_eq!(
        super::rust_read_values::calls_in(
            &[
                ("src/lib.rs", library),
                ("src/go.rs", go),
                ("src/other.rs", other)
            ],
            "src/lib.rs",
            "h.dflt()"
        ),
        [format!("{ROOT}#Other/dflt")]
    );
}

#[test]
fn a_body_edit_keeps_unreached_implementation_tables_lazy() {
    use std::fmt::Write as _;
    use std::sync::Arc;
    const MANIFEST: (&str, &str) = (
        "Cargo.toml",
        "[package]\nname='fixture'\nversion='0.1.0'\nedition='2021'\n",
    );
    let paths = (0..24)
        .map(|i| format!("src/leaf{i}.rs"))
        .collect::<Vec<_>>();
    let mut modules = String::new();
    for i in 0..paths.len() {
        write!(modules, "mod leaf{i};").expect("write to a string");
    }
    let root = format!(
        "{modules} pub trait Go {{ fn dflt(&self) {{}} }}
        pub fn run(k: leaf0::K) -> u8 {{ k.dflt(); 1 }}"
    );
    let mut texts = vec![("src/lib.rs", Arc::new(root.clone()))];
    texts.extend(paths.iter().map(|path| {
        (
            path.as_str(),
            Arc::new(
                "pub struct K; impl crate::Go for K {} #[cfg(test)] pub fn check() {}".to_owned(),
            ),
        )
    }));
    let source_refs = |texts: &[(&str, Arc<String>)]| {
        texts
            .iter()
            .map(|(path, text)| ((*path).to_owned(), Arc::clone(text)))
            .collect::<Vec<_>>()
    };
    let owned = source_refs(&texts);
    let sources = owned
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect::<Vec<_>>();
    // The earlier publication holds the facts and text while replay checks the edit.
    let original = super::parse_sources(&sources);
    let (graph, before) = super::resolve_rust_shared(&texts, &original, MANIFEST, None);
    let mut parsed = original.clone();
    texts[0].1 = Arc::new(root.replace("; 1 }", "; 2 }"));
    parsed[0] = super::parse_sources(&[(texts[0].0, texts[0].1.as_str())]).remove(0);
    let (_, mut warm) = super::resolve_rust_shared(
        &texts,
        &parsed,
        MANIFEST,
        Some((
            &graph,
            before.replay.as_deref().expect("retained publication"),
        )),
    );
    let held = warm.replay.take().expect("updated publication");
    assert!(
        held.built_file_tables <= 2,
        "unreached tables were built: {}",
        held.built_file_tables
    );
    let after = texts
        .iter()
        .map(|(path, text)| (*path, text.as_str()))
        .collect::<Vec<_>>();
    let cold = super::resolution("rust", &after, &[MANIFEST]);
    assert_eq!(format!("{warm:?}"), format!("{cold:?}"));
}

#[test]
fn a_default_for_a_box_does_not_hide_a_method_on_the_value() {
    let source = "pub trait Go { fn go(self: Box<Self>) {} }
        impl Go for K {} pub fn run(k: K) { k.go(); }";
    assert_eq!(calls(source, "k.go()"), [format!("{ROOT}#K/go")]);
    let typed = "pub trait Go { fn go(self: Self) where Self: Sized {} }
        impl Go for K {} pub fn run(k: K) { k.go(); }";
    assert_eq!(calls(typed, "k.go()"), [format!("{ROOT}#Go/go")]);
}

#[test]
fn a_default_competes_at_the_receiver_form_of_the_branches() {
    let source = "pub struct K;
        impl K { pub fn read(self) {} }
        pub trait Read { fn read(&self) {} }
        impl Read for K {}
        pub fn run(c: bool, k: K, other: K) {
            let lent = if c { &k } else { &other };
            lent.read();
            let owned = if c { k } else { other };
            owned.read();
        }";
    for (site, expected) in [("owned.read()", "K/read"), ("lent.read()", "Read/read")] {
        assert_eq!(
            super::rust_read_values::calls_in(&[("src/lib.rs", source)], "src/lib.rs", site),
            [format!("{ROOT}#{expected}")]
        );
    }
}

#[test]
fn a_structural_receiver_probes_by_value_before_borrowing() {
    let source = "pub trait Early { fn go(self); }
impl Early for [u8; 2] { fn go(self) {} }
        pub trait Late { fn go(&self) {} }
        impl Late for [u8; 2] {}
        pub trait Run { fn run(self); }
        impl Run for [u8; 2] { fn run(self) { self.go(); } }";
    assert_eq!(
        header_taken(source, "self.go()").as_deref(),
        Some("impl Early for [u8; 2]")
    );
}

#[test]
fn binding_an_argument_does_not_prove_an_impl_predicate() {
    let source = "mod other; pub struct K<T>(T); pub trait M {}
        pub trait Go { fn go(self) where Self: Sized {} }
        impl K<u8> { pub fn go(&self) {} } pub fn run(k: K<u8>) { k.go(); }";
    let files = |body| [("src/lib.rs", source), ("src/other.rs", body)];
    for constrained in [
        "impl<T: crate::M> crate::Go for crate::K<T> {}",
        "impl<T> crate::Go for crate::K<T> where T: crate::M {}",
    ] {
        let [before, after] = after_an_edit(&files(""), &files(constrained), "k.go()");
        assert_eq!(before, [format!("{ROOT}#K/go")]);
        assert_eq!(before, after);
    }
    let [_, after] = after_an_edit(
        &files(""),
        &files("impl<T> crate::Go for crate::K<T> {}"),
        "k.go()",
    );
    assert_eq!(after, [format!("{ROOT}#Go/go")]);
}

#[test]
fn branch_borrows_join_at_the_shared_receiver() {
    for (a, b, expected) in [
        ("&mut K", "&K", "K/go"),
        ("&K", "&mut K", "K/go"),
        ("&mut K", "&mut K", "Go/go"),
    ] {
        let body = format!(
            "pub trait Go {{fn go(&mut self) {{}}}} impl Go for K {{}}
            pub fn run(c: bool,a: {a},b: {b}) {{ let k = if c {{a}} else {{b}}; k.go(); }}"
        );
        assert_eq!(calls(&body, "k.go()"), [format!("{ROOT}#{expected}")]);
    }
}

#[test]
fn the_argument_selects_the_shared_default_or_its_override() {
    for (argument, target) in [
        ("1_u8", Some("Convert/change")),
        ("1u8 + 2u8", Some("Convert/change")),
        ("1u16 + 2u16", Some("K/change")),
        ("unknown() + 2u16", None),
        ("short", Some("K/change")),
        ("unknown()", None),
    ] {
        let body = format!(
            "pub trait Convert<T> {{ fn change(&self, _: T) {{}} }}
 impl Convert<u8> for K {{}}
 impl Convert<u16> for K {{fn change(&self,_:u16){{}}}}
 pub fn run(k: K, short:u16){{ k.change({argument}); }}"
        );
        assert_eq!(
            calls(&body, &format!("k.change({argument})")),
            target
                .map(|name| format!("{ROOT}#{name}"))
                .into_iter()
                .collect::<Vec<_>>(),
            "{body}"
        );
    }
}

#[test]
fn a_conditional_default_can_precede_a_borrowed_inherent_method() {
    for (condition, expected) in [
        ("custom", None),
        ("all()", Some("Go/go")),
        ("any()", Some("K/go")),
    ] {
        let source=format!("pub struct K; impl K{{pub fn go(&self){{}}}} pub trait Go{{fn go(self) where Self:Sized{{}}}}
 #[cfg({condition})] impl Go for K{{}} pub fn run(k:K){{k.go();}}");
        assert_eq!(
            super::rust_read_values::calls_in(&[("src/lib.rs", &source)], "src/lib.rs", "k.go()"),
            expected
                .map(|name| format!("{ROOT}#{name}"))
                .into_iter()
                .collect::<Vec<_>>(),
            "{condition}"
        );
    }
}

#[test]
fn distinct_defaults_do_not_hide_an_ambiguity() {
    let mut body = String::new();
    for i in 0..64 {
        use std::fmt::Write as _;
        write!(
            body,
            "trait Go{i} {{fn act(&self){{}}}} impl Go{i} for K {{}} "
        )
        .expect("write to string");
    }
    assert!(calls(&format!("{body} fn run(k:K){{k.act();}}"), "k.act()").is_empty());
    assert_eq!(
        calls(
            "trait One<T>{fn act(&self,_:T){}} impl One<u8> for K{} impl One<u16> for K{} fn run(k:K){k.act(1u8);}",
            "k.act(1u8)"
        ),
        [format!("{ROOT}#One/act")]
    );
}

#[test]
fn arithmetic_arguments_keep_the_type_of_every_operand() {
    for (term, owner) in [("1u16", "K"), ("1u8", "Convert")] {
        let expression = std::iter::repeat_n(term, 65)
            .collect::<Vec<_>>()
            .join(" + ");
        let site = format!("k.change({expression})");
        let body = format!(
            "pub trait Convert<T> {{ fn change(&self, _: T) {{}} }}
             impl Convert<u8> for K {{}}
             impl Convert<u16> for K {{fn change(&self,_:u16){{}}}}
             pub fn run(k: K){{ {site}; }}"
        );
        assert_eq!(calls(&body, &site), [format!("{ROOT}#{owner}/change")]);
    }
}
