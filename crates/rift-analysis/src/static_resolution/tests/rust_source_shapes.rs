//! Rust source shapes real crates write that each select or refuse one resolution path.

use super::{resolution, source_of, target};
use crate::static_resolution::StaticResolution;
use rift_core::ReferenceRole;
use std::fmt::Write as _;

const MANIFEST: (&str, &str) = (
    "Cargo.toml",
    "[package]\nname='fixture'\nversion='0.1.0'\nedition='2021'\n[features]\noff=[]\n",
);
const ROOT: &str = "rift://symbol/rust/fixture";

fn rust(source: &str) -> StaticResolution {
    resolution("rust", &[("src/lib.rs", source)], &[MANIFEST])
}

/// The local target each occurrence of `role` at the written `site` names.
fn targets(
    result: &StaticResolution,
    source: &str,
    role: ReferenceRole,
    site: &str,
) -> Vec<String> {
    result
        .occurrences
        .iter()
        .filter(|occurrence| occurrence.role == role && source_of(occurrence, source) == site)
        .map(|occurrence| target(occurrence).to_owned())
        .collect()
}

/// The dependency or standard-library target each external occurrence at `site` names.
fn external(result: &StaticResolution, source: &str, site: &str) -> Vec<String> {
    result
        .external
        .iter()
        .filter(|occurrence| {
            let range = occurrence.binding.range();
            let start = usize::try_from(range.start()).expect("fixture start");
            let end = usize::try_from(range.end()).expect("fixture end");
            &source[start..end] == site
        })
        .map(|occurrence| occurrence.target.as_str().to_owned())
        .collect()
}

fn call(result: &StaticResolution, source: &str, site: &str) -> Vec<String> {
    targets(result, source, ReferenceRole::Call, site)
}

/// The source of the declaration each call at the written `site` selects.
fn called_declarations<'source>(
    result: &StaticResolution,
    source: &'source str,
    site: &str,
) -> Vec<&'source str> {
    result
        .occurrences
        .iter()
        .filter(|occurrence| {
            occurrence.role == ReferenceRole::Call && source_of(occurrence, source) == site
        })
        .filter_map(|occurrence| {
            let range = occurrence.target_binding.as_ref()?.range();
            let start = usize::try_from(range.start()).ok()?;
            let end = usize::try_from(range.end()).ok()?;
            source.get(start..end)
        })
        .collect()
}

#[test]
fn rust_enum_variant_calls_inherit_the_enum_visibility() {
    for visibility in ["", "pub(self)", "pub(super)", "pub(crate)", "pub"] {
        for module in [false, true] {
            let body = format!(
                r"
{visibility} enum Re {{ Sy(u8) }}
struct St(u8);
fn k(x: u8) {{ Re::Sy(x); }}
fn s(x: u8) {{ St(x); }}
impl Re {{
    fn i(x: u8) {{ Self::Sy(x); Re::Sy(x); }}
    fn m() {{}}
    fn n() {{ Re::m(); }}
}}
fn imported(x: u8) {{ use self::Re::Sy; Sy(x); }}
fn aliased(x: u8) {{ use self::Re::Sy as Variant; Variant(x); }}
mod child {{
    fn k(x: u8) {{ super::Re::Sy(x); }}
    fn imported(x: u8) {{ use super::Re::Sy; Sy(x); }}
}}
"
            );
            let source = if module {
                format!(
                    "mod a {{ {body} }} fn parent(x: u8) {{ a::Re::Sy(x); }} fn imported_parent(x: u8) {{ use a::Re::Sy; Sy(x); }}"
                )
            } else {
                body
            };
            let result = rust(&source);
            let namespace = if module {
                format!("{ROOT}/a")
            } else {
                ROOT.to_owned()
            };
            let variant = format!("{namespace}#Re/Sy");
            let context = format!("visibility={visibility:?}, module={module}");
            for (site, count) in [
                ("Re::Sy(x)", 2),
                ("Self::Sy(x)", 1),
                ("Variant(x)", 1),
                ("super::Re::Sy(x)", 1),
            ] {
                assert_eq!(
                    call(&result, &source, site),
                    vec![variant.clone(); count],
                    "{site}: {context}"
                );
            }
            let parent_visible = module && !matches!(visibility, "" | "pub(self)");
            assert_eq!(
                call(&result, &source, "Sy(x)"),
                vec![variant.clone(); 2 + usize::from(parent_visible)],
                "imported: {context}"
            );
            if module {
                assert_eq!(
                    call(&result, &source, "a::Re::Sy(x)"),
                    if parent_visible {
                        vec![variant]
                    } else {
                        vec![]
                    },
                    "parent: {context}"
                );
            }
            assert_eq!(
                call(&result, &source, "St(x)"),
                [format!("{namespace}#St")],
                "{context}"
            );
            assert_eq!(
                call(&result, &source, "Re::m()"),
                [format!("{namespace}#Re/m")],
                "{context}"
            );
        }
    }
}

#[test]
fn rust_self_method_calls_inside_arguments_resolve_across_impl_modules() {
    let source = "mod server;";
    let server = "mod methods; #[derive(Clone)] pub struct S; #[tool_router] impl S { #[tool] async fn a(&self) { Box::pin(self.b()).await } }";
    let methods = "use super::S; impl S { pub(in crate::server) async fn b(&self) { outer(self.c()).await } async fn c(&self) {} } fn outer<T>(value: T) -> T { value }";
    let result = resolution(
        "rust",
        &[
            ("src/lib.rs", source),
            ("src/server.rs", server),
            ("src/server/methods.rs", methods),
        ],
        &[MANIFEST],
    );

    for (path, text, site, method) in [
        ("src/server.rs", server, "self.b()", "b"),
        ("src/server/methods.rs", methods, "self.c()", "c"),
    ] {
        let found = super::calls(&result, path)
            .filter(|occurrence| source_of(occurrence, text) == site)
            .map(target)
            .collect::<Vec<_>>();
        assert_eq!(found, [format!("{ROOT}/server#S/{method}")]);
    }
}

#[test]
fn rust_restricted_visibility_reexports_resolve_within_the_named_ancestor() {
    let source = r"
mod graph_query {
    pub mod edges {
        pub(super) use flows::f;
        mod flows {
            pub(in super::super) fn f() {}
        }
    }
    fn allowed() { edges::f(); }
}
fn denied() { graph_query::edges::f(); }
";
    let result = rust(source);
    assert_eq!(
        call(&result, source, "edges::f()"),
        [format!("{ROOT}/graph_query/edges/flows#f")]
    );
    assert!(call(&result, source, "graph_query::edges::f()").is_empty());
}

#[test]
fn rust_restricted_visibility_keeps_calls_within_the_named_ancestor() {
    for visibility in [
        "pub(in crate::server)",
        "pub(in super)",
        "pub(in super::super::server)",
    ] {
        let source = format!(
            "mod server {{ pub struct S; impl S {{ fn allowed(&self) {{ self.b(); self.private(); methods::helper(); }} }} mod methods {{ use super::S; impl S {{ {visibility} fn b(&self) {{}} pub(in self) fn private(&self) {{}} }} {visibility} fn helper() {{}} }} }} fn denied(value: server::S) {{ value.b(); }}"
        );
        let result = rust(&source);
        assert_eq!(
            call(&result, &source, "self.b()"),
            [format!("{ROOT}/server#S/b")],
            "{visibility}"
        );
        assert!(
            call(&result, &source, "value.b()").is_empty(),
            "{visibility}"
        );
        assert!(call(&result, &source, "self.private()").is_empty());
        assert_eq!(
            call(&result, &source, "methods::helper()"),
            [format!("{ROOT}/server/methods#helper")]
        );
    }
}

#[test]
fn rust_restricted_visibility_qualified_methods_resolve_from_the_parent_module() {
    let source = r"
mod m {
    pub mod sub {
        pub struct S;
        impl S { pub(super) fn b() {} }
    }
    fn allowed() { sub::S::b(); }
}
fn denied() { m::sub::S::b(); }
";
    let result = rust(source);
    assert!(call(&result, source, "m::sub::S::b()").is_empty());
    assert_eq!(
        call(&result, source, "sub::S::b()"),
        [format!("{ROOT}/m/sub#S/b")]
    );
}

#[test]
fn rust_restricted_visibility_qualified_methods_resolve_from_a_descendant_module() {
    let source = r"
mod m {
    pub mod sub {
        pub struct S;
        impl S { pub(in crate::m::sub) fn b() {} }
        mod inner {
            use super::S;
            fn allowed() { S::b(); }
        }
    }
}
";
    let result = rust(source);
    assert_eq!(
        call(&result, source, "S::b()"),
        [format!("{ROOT}/m/sub#S/b")]
    );
}

#[test]
fn rust_restricted_visibility_qualified_methods_use_the_impl_module() {
    let source = r"
mod m {
    pub struct S;
    mod sub {
        mod inner {
            use super::super::S;
            impl S { pub(super) fn b() {} }
        }
        fn allowed() { super::S::b(); }
    }
    fn denied() { S::b(); }
}
";
    let result = rust(source);
    assert_eq!(
        call(&result, source, "super::S::b()"),
        [format!("{ROOT}/m#S/b")]
    );
    assert!(call(&result, source, "S::b()").is_empty());
}

#[test]
fn rust_trait_path_calls_select_the_one_implementation_of_the_argument_type() {
    let source = "pub trait Render { fn render(&self) -> u8; }\n\
                  pub struct Page;\n\
                  impl Render for Page { fn render(&self) -> u8 { 1 } }\n\
                  pub struct Note;\n\
                  impl Note { pub fn render(self) -> u8 { 2 } }\n\
                  pub trait Show { fn show(&self) -> u8; }\n\
                  impl Show for &Page { fn show(&self) -> u8 { 4 } }\n\
                  pub fn run(page: Page, note: Note, items: Vec<u8>) -> u8 {\n    \
                      external::Render::render(&page) + external::Render::render(note)\n        \
                      + external::Render::render(&items) + external::Show::show(&page)\n}\n";
    let result = rust(source);
    // `Note` declares `render` only on an inherent impl, so the trait path names nothing.
    assert!(call(&result, source, "external::Render::render(note)").is_empty());
    // The implementation for `&Page` is one of the owners a `Page` argument selects.
    let shown = call(&result, source, "external::Show::show(&page)");
    assert_eq!(shown.len(), 1, "{shown:?}");
    assert!(shown[0].ends_with("/show"), "{shown:?}");
    // A standard library receiver has no local implementation to select.
    assert!(call(&result, source, "external::Render::render(&items)").is_empty());
    assert_eq!(
        call(&result, source, "external::Render::render(&page)"),
        [format!("{ROOT}#Page/render")]
    );
}

/// The argument of a trait path call can be the result of the call before it. The chain is
/// followed to its end, however long the file makes it.
#[test]
fn rust_trait_path_calls_follow_a_chain_of_arguments() {
    let chain = |links: usize| {
        let mut source = "pub struct Page;\n\
                          impl external::Render for Page { fn render(&self) -> Page { Page } }\n\
                          pub fn run(a0: Page) {\n"
            .to_owned();
        for link in 0..links {
            let next = link + 1;
            writeln!(
                source,
                "    let a{next} = external::Render::render(&a{link});"
            )
            .expect("source");
        }
        source.push_str("}\n");
        source
    };
    let render = [format!("{ROOT}#Page/render")];
    let links = 600;
    let source = chain(links);
    let result = rust(&source);
    for link in 0..links {
        let site = format!("external::Render::render(&a{link})");
        assert_eq!(call(&result, &source, &site), render, "{site}");
    }
}

#[test]
fn rust_self_paths_in_trait_default_methods_name_the_trait_member() {
    let source = "pub trait Shape {\n    \
                      fn area(&self) -> u8;\n    \
                      fn twice(&self) -> u8 { Self::area(self) * 2 }\n}\n\
                  pub struct Square;\n\
                  impl Square { pub fn side() -> u8 { 1 } }\n\
                  pub fn side() -> u8 { fn local() -> u8 { Self::side() } local() }\n";
    let result = rust(source);
    assert_eq!(
        call(&result, source, "Self::area(self)"),
        [format!("{ROOT}#Shape/area")]
    );
    // `Self` in a free function's nested item names no implementation.
    assert!(call(&result, source, "Self::side()").is_empty());
}

#[test]
fn rust_paths_through_a_trait_cast_name_the_method_of_the_trait_implementation() {
    let source = "pub trait Named { fn name() -> u8; }\n\
                  pub struct Item;\n\
                  impl Item { pub fn name() -> u8 { 1 } }\n\
                  impl Named for Item { fn name() -> u8 { 2 } }\n\
                  pub fn run() -> u8 { <Item>::name() + <Item as Named>::name() }\n";
    let result = rust(source);
    assert_eq!(
        call(&result, source, "<Item>::name()"),
        [format!("{ROOT}#Item/name@value")]
    );
    assert_eq!(
        called_declarations(&result, source, "<Item>::name()"),
        ["pub fn name() -> u8 { 1 }"]
    );
    // The trait cast selects the implementation of `Named`, not the inherent method.
    assert_eq!(
        call(&result, source, "<Item as Named>::name()"),
        [format!("{ROOT}#Item/name@trait(Named)")]
    );
    assert_eq!(
        called_declarations(&result, source, "<Item as Named>::name()"),
        ["fn name() -> u8 { 2 }"]
    );
}

#[test]
fn rust_trait_cast_calls_name_the_method_of_the_implementation_for_the_type() {
    let source = "pub trait Tr { fn m(&self) -> u8; }\n\
                  pub struct Item;\n\
                  impl Tr for Item { fn m(&self) -> u8 { 1 } }\n\
                  impl Item { pub fn own(&self) -> u8 { 1 } }\n\
                  pub fn a(x: &Item) -> u8 { <Item as Tr>::m(x) }\n\
                  pub fn b(x: &Item) -> u8 { Tr::m(x) }\n\
                  pub fn c(x: &Item) -> u8 { Item::m(x) }\n\
                  pub fn d(x: &Item) -> u8 { <Item>::own(x) }\n";
    let result = rust(source);
    assert_eq!(
        call(&result, source, "<Item as Tr>::m(x)"),
        [format!("{ROOT}#Item/m")]
    );
    assert_eq!(call(&result, source, "Tr::m(x)"), [format!("{ROOT}#Tr/m")]);
    assert_eq!(
        call(&result, source, "Item::m(x)"),
        [format!("{ROOT}#Item/m")]
    );
    assert_eq!(
        call(&result, source, "<Item>::own(x)"),
        [format!("{ROOT}#Item/own")]
    );
}

#[test]
fn rust_trait_cast_calls_through_a_type_parameter_name_the_trait_member() {
    let source = "pub trait Tr { fn m(&self) -> u8; }\n\
                  pub struct Item;\n\
                  impl Tr for Item { fn m(&self) -> u8 { 1 } }\n\
                  pub fn e<T: Tr>(x: &T) -> u8 { <T as Tr>::m(x) }\n";
    let result = rust(source);
    assert_eq!(
        call(&result, source, "<T as Tr>::m(x)"),
        [format!("{ROOT}#Tr/m")]
    );
}

#[test]
fn rust_trait_cast_calls_select_the_implementation_by_the_written_trait_arguments() {
    let source = "pub trait Tr<T> { fn m(&self) -> u8; }\n\
                  pub struct Item;\n\
                  impl Tr<u8> for Item { fn m(&self) -> u8 { 8 } }\n\
                  impl Tr<u16> for Item { fn m(&self) -> u8 { 16 } }\n\
                  pub fn narrow(x: &Item) -> u8 { <Item as Tr<u8>>::m(x) }\n\
                  pub fn wide(x: &Item) -> u8 { <Item as Tr<u16>>::m(x) }\n\
                  pub fn unwritten(x: &Item) -> u8 { <Item as Tr>::m(x) }\n";
    let result = rust(source);
    assert_eq!(
        call(&result, source, "<Item as Tr<u8>>::m(x)"),
        [format!("{ROOT}#Item/m")]
    );
    assert_eq!(
        called_declarations(&result, source, "<Item as Tr<u8>>::m(x)"),
        ["fn m(&self) -> u8 { 8 }"]
    );
    assert_eq!(
        call(&result, source, "<Item as Tr<u16>>::m(x)"),
        [format!("{ROOT}#Item/m")]
    );
    assert_eq!(
        called_declarations(&result, source, "<Item as Tr<u16>>::m(x)"),
        ["fn m(&self) -> u8 { 16 }"]
    );
    // Without the trait arguments both implementations match, so nothing is named.
    assert!(call(&result, source, "<Item as Tr>::m(x)").is_empty());
}

#[test]
fn rust_trait_cast_calls_with_unknown_trait_arguments_name_nothing() {
    let source = "pub trait Tr<T> { fn m(&self) -> u8; }\n\
                  pub struct Item;\n\
                  impl Tr<u8> for Item { fn m(&self) -> u8 { 8 } }\n\
                  pub fn f<U>(x: &Item) -> u8 where Item: Tr<U> { <Item as Tr<U>>::m(x) }\n\
                  pub fn g(x: &Item) -> u8 { <Item as Tr<_>>::m(x) }\n\
                  pub fn h(x: &Item) -> u8 { <Item as Tr<u8>>::m(x) }\n";
    let result = rust(source);
    // The compiler picks the bound of `f` per instantiation, not the one implementation.
    assert!(call(&result, source, "<Item as Tr<U>>::m(x)").is_empty());
    assert!(call(&result, source, "<Item as Tr<_>>::m(x)").is_empty());
    assert_eq!(
        call(&result, source, "<Item as Tr<u8>>::m(x)"),
        [format!("{ROOT}#Item/m")]
    );
}

#[test]
fn rust_trait_cast_calls_refused_by_the_implementation_do_not_name_the_trait_member() {
    let source = "pub trait Tr<T> { fn m(&self) -> u8 { 0 } }\n\
                  pub struct Item;\n\
                  impl Tr<String> for Item { fn m(&self) -> u8 { 1 } }\n\
                  pub fn a(x: &Item) -> u8 { <Item as Tr<std::string::String>>::m(x) }\n\
                  pub fn b(x: &Item) -> u8 { <Item as Tr<u8>>::m(x) }\n";
    let result = rust(source);
    // The written `std::string::String` names the prelude `String` of the impl.
    assert_eq!(
        call(&result, source, "<Item as Tr<std::string::String>>::m(x)"),
        [format!("{ROOT}#Item/m")]
    );
    // No implementation admits `u8`, so neither the impl nor the trait member is named.
    let named = call(&result, source, "<Item as Tr<u8>>::m(x)");
    assert!(named.is_empty(), "{named:?}");
}

#[test]
fn rust_trait_cast_arguments_match_a_prelude_name_and_its_standard_path() {
    let source = "pub trait Tr<T> { fn m(&self) -> u8; }\n\
                  pub struct Item;\n\
                  impl Tr<String> for Item { fn m(&self) -> u8 { 1 } }\n\
                  impl Tr<u8> for Item { fn m(&self) -> u8 { 8 } }\n\
                  pub struct Other;\n\
                  impl Tr<std::string::String> for Other { fn m(&self) -> u8 { 2 } }\n\
                  impl Tr<u8> for Other { fn m(&self) -> u8 { 9 } }\n\
                  pub fn run(x: &Item) -> u8 { <Item as Tr<std::string::String>>::m(x) }\n\
                  pub fn back(x: &Other) -> u8 { <Other as Tr<String>>::m(x) }\n";
    let result = rust(source);
    assert_eq!(
        call(&result, source, "<Item as Tr<std::string::String>>::m(x)"),
        [format!("{ROOT}#Item/m")]
    );
    assert_eq!(
        called_declarations(&result, source, "<Item as Tr<std::string::String>>::m(x)"),
        ["fn m(&self) -> u8 { 1 }"]
    );
    assert_eq!(
        call(&result, source, "<Other as Tr<String>>::m(x)"),
        [format!("{ROOT}#Other/m")]
    );
    assert_eq!(
        called_declarations(&result, source, "<Other as Tr<String>>::m(x)"),
        ["fn m(&self) -> u8 { 2 }"]
    );
}

#[test]
fn rust_trait_cast_nested_arguments_match_a_prelude_name_and_its_standard_path() {
    let source = "pub trait Tr<T> { fn m(&self) -> u8; }\n\
                  pub struct Item;\n\
                  impl Tr<Vec<String>> for Item { fn m(&self) -> u8 { 1 } }\n\
                  impl Tr<Vec<u8>> for Item { fn m(&self) -> u8 { 8 } }\n\
                  pub fn run(x: &Item) -> u8 { <Item as Tr<std::vec::Vec<std::string::String>>>::m(x) }\n";
    let result = rust(source);
    // Both the outer and the nested argument name the prelude types of the impl.
    assert_eq!(
        call(
            &result,
            source,
            "<Item as Tr<std::vec::Vec<std::string::String>>>::m(x)"
        ),
        [format!("{ROOT}#Item/m")]
    );
    assert_eq!(
        called_declarations(
            &result,
            source,
            "<Item as Tr<std::vec::Vec<std::string::String>>>::m(x)"
        ),
        ["fn m(&self) -> u8 { 1 }"]
    );
}

#[test]
fn rust_trait_cast_arguments_match_a_prelude_name_and_its_alloc_path() {
    let source = "extern crate alloc;\n\
                  pub trait Tr<T> { fn m(&self) -> u8; }\n\
                  pub struct Item;\n\
                  impl Tr<String> for Item { fn m(&self) -> u8 { 1 } }\n\
                  impl Tr<u8> for Item { fn m(&self) -> u8 { 8 } }\n\
                  pub fn run(x: &Item) -> u8 { <Item as Tr<alloc::string::String>>::m(x) }\n";
    let result = rust(source);
    // `alloc::string::String` is the type the prelude `String` re-exports.
    assert_eq!(
        call(&result, source, "<Item as Tr<alloc::string::String>>::m(x)"),
        [format!("{ROOT}#Item/m")]
    );
    assert_eq!(
        called_declarations(&result, source, "<Item as Tr<alloc::string::String>>::m(x)"),
        ["fn m(&self) -> u8 { 1 }"]
    );
}

#[test]
fn rust_trait_cast_arguments_match_a_prelude_name_through_a_renamed_import() {
    let source = "use std::string::String as S;\n\
                  pub trait Tr<T> { fn m(&self) -> u8; }\n\
                  pub struct Item;\n\
                  impl Tr<String> for Item { fn m(&self) -> u8 { 1 } }\n\
                  impl Tr<u8> for Item { fn m(&self) -> u8 { 8 } }\n\
                  pub fn run(x: &Item) -> u8 { <Item as Tr<S>>::m(x) }\n";
    let result = rust(source);
    // `S` imports the standard `String` under another name.
    assert_eq!(
        call(&result, source, "<Item as Tr<S>>::m(x)"),
        [format!("{ROOT}#Item/m")]
    );
    assert_eq!(
        called_declarations(&result, source, "<Item as Tr<S>>::m(x)"),
        ["fn m(&self) -> u8 { 1 }"]
    );
}

#[test]
fn rust_type_arguments_select_methods_by_a_prelude_name_and_its_standard_path() {
    let source = "pub struct Holder<T>(pub T);\n\
                  impl Holder<String> { pub fn make() -> u8 { 1 } }\n\
                  impl Holder<u8> { pub fn make() -> u8 { 8 } }\n\
                  pub struct Other<T>(pub T);\n\
                  impl Other<std::string::String> { pub fn make() -> u8 { 2 } }\n\
                  impl Other<u8> { pub fn make() -> u8 { 9 } }\n\
                  pub fn run() -> u8 { Holder::<std::string::String>::make() + Other::<String>::make() }\n";
    let result = rust(source);
    assert_eq!(
        called_declarations(&result, source, "Holder::<std::string::String>::make()"),
        ["pub fn make() -> u8 { 1 }"]
    );
    assert_eq!(
        called_declarations(&result, source, "Other::<String>::make()"),
        ["pub fn make() -> u8 { 2 }"]
    );
}

/// Two implementations take the `Item` of two packages. The import paths choose between them.
#[test]
fn rust_type_arguments_tell_equal_names_of_two_packages_apart() {
    const SITE: &str = "crate::Holder::<Item>::make()";
    const ONE: &str = "pub fn make() -> u8 { 1 }";
    const TWO: &str = "pub fn make() -> u8 { 2 }";
    const RENAMED: &str =
        "use two::Item as Other; impl crate::Holder<Other> { pub fn make() -> u8 { 2 } }";
    const ALIKE: &str = "use two::Item; impl crate::Holder<Item> { pub fn make() -> u8 { 2 } }";
    let cases: [(&str, &str, &[&str]); 13] = [
        (RENAMED, "use one::Item;", &[ONE]),
        (RENAMED, "use two::Item;", &[TWO]),
        (RENAMED, "use one::*;", &[ONE]),
        (RENAMED, "use two::*;", &[TWO]),
        (RENAMED, "use crate::named::Item;", &[TWO]),
        // `facade` can export the type of `one`, and no other header writes the name.
        (RENAMED, "use facade::Item;", &[ONE]),
        (RENAMED, "use one::*; use two::*;", &[ONE]),
        (ALIKE, "use one::Item;", &[ONE]),
        (ALIKE, "use two::Item;", &[TWO]),
        (ALIKE, "use two::*;", &[TWO]),
        (ALIKE, "use crate::named::Item;", &[TWO]),
        // Both headers write the name, and no path tells which one is meant.
        (ALIKE, "use facade::Item;", &[]),
        (ALIKE, "use one::*; use two::*;", &[]),
    ];
    for (second, uses, expected) in cases {
        let source = format!(
            "pub struct Holder<T>(pub T);\n\
             mod named {{ pub use two::Item; }}\n\
             mod a {{ use one::Item; impl crate::Holder<Item> {{ {ONE} }} }}\n\
             mod b {{ {second} }}\n\
             mod c {{ {uses} pub fn run() -> u8 {{ {SITE} }} }}\n"
        );
        let result = rust(&source);
        let called = called_declarations(&result, &source, SITE);
        assert_eq!(called, expected, "{second} {uses}");
    }
}

/// One implementation alone writes the name, so an unknown or another path loses no call.
#[test]
fn rust_type_arguments_written_alike_keep_the_one_implementation() {
    const SITE: &str = "crate::Holder::<Item>::make()";
    for (header, site) in [
        ("use one::*;", "use super::*;"),
        ("use one::Item;", "use super::*;"),
        ("use one::*;", "use one::Item;"),
        ("use one::Item;", "use facade::Item;"),
        ("use facade::prelude::*;", "use one::Item;"),
    ] {
        let source = format!(
            "pub struct Holder<T>(pub T);\n\
             impl Holder<u8> {{ pub fn make() -> u8 {{ 8 }} }}\n\
             mod a {{\n\
             {header}\n\
             impl crate::Holder<Item> {{ pub fn make() -> u8 {{ 1 }} }}\n\
             mod tests {{ {site} pub fn run() -> u8 {{ {SITE} }} }}\n\
             }}\n"
        );
        let result = rust(&source);
        assert_eq!(
            called_declarations(&result, &source, SITE),
            ["pub fn make() -> u8 { 1 }"],
            "{header} {site}"
        );
    }
}

#[test]
fn rust_trait_cast_arguments_tell_equal_names_of_two_packages_apart() {
    const SITE: &str = "<crate::Holder as crate::Tr<Item>>::m(x)";
    for (uses, expected) in [
        ("use one::Item;", "fn m(&self) -> u8 { 1 }"),
        ("use two::Item;", "fn m(&self) -> u8 { 2 }"),
    ] {
        let source = format!(
            "pub trait Tr<T> {{ fn m(&self) -> u8; }}\n\
             pub struct Holder;\n\
             mod a {{ use one::Item; impl crate::Tr<Item> for crate::Holder {{ fn m(&self) -> u8 {{ 1 }} }} }}\n\
             mod b {{ use two::Item; impl crate::Tr<Item> for crate::Holder {{ fn m(&self) -> u8 {{ 2 }} }} }}\n\
             mod c {{ {uses} pub fn run(x: &crate::Holder) -> u8 {{ {SITE} }} }}\n"
        );
        let result = rust(&source);
        assert_eq!(
            called_declarations(&result, &source, SITE),
            [expected],
            "{uses}"
        );
    }
}

/// The implementation for `Holder<u8>` writes the trait by the path of the call, and the one
/// for the type of the call writes it alike.
#[test]
fn rust_trait_cast_paths_choose_only_among_implementations_for_the_self_type() {
    for (site, call) in [
        (
            "<crate::Holder<u16> as crate::Tr<Item>>::m(x)",
            "pub fn run(x: &crate::Holder<u16>) -> u8 { SITE }",
        ),
        (
            "<Self as crate::Tr<Item>>::m(self)",
            "impl crate::Holder<u16> { pub fn run(&self) -> u8 { SITE } }",
        ),
    ] {
        let source = format!(
            "pub trait Tr<T> {{ fn m(&self) -> u8; }}\n\
             pub struct Holder<T>(pub T);\n\
             mod a {{ impl crate::Tr<one::Item> for crate::Holder<u8> {{ fn m(&self) -> u8 {{ 1 }} }} }}\n\
             mod b {{ use facade::Item; impl crate::Tr<Item> for crate::Holder<u16> {{ fn m(&self) -> u8 {{ 2 }} }} }}\n\
             mod c {{ use one::Item; {} }}\n",
            call.replace("SITE", site)
        );
        let result = rust(&source);
        assert_eq!(
            called_declarations(&result, &source, site),
            ["fn m(&self) -> u8 { 2 }"],
            "{site}"
        );
    }
}

/// A header can name the other type through an alias, which writes no arguments.
#[test]
fn rust_trait_cast_paths_see_the_arguments_behind_an_alias() {
    const SITE: &str = "<crate::Holder<u16> as crate::Tr<Item>>::m(x)";
    let source = format!(
        "pub trait Tr<T> {{ fn m(&self) -> u8; }}\n\
         pub struct Holder<T>(pub T);\n\
         pub type Small = Holder<u8>;\n\
         mod a {{ impl crate::Tr<one::Item> for crate::Small {{ fn m(&self) -> u8 {{ 1 }} }} }}\n\
         mod b {{ use facade::Item; impl crate::Tr<Item> for crate::Holder<u16> {{ fn m(&self) -> u8 {{ 2 }} }} }}\n\
         mod c {{ use one::Item; pub fn run(x: &crate::Holder<u16>) -> u8 {{ {SITE} }} }}\n"
    );
    let result = rust(&source);
    assert_eq!(
        called_declarations(&result, &source, SITE),
        ["fn m(&self) -> u8 { 2 }"]
    );
}

/// A glob import gives neither a keyword nor a primitive type nor an associated type.
#[test]
fn rust_type_arguments_match_words_a_glob_import_does_not_give() {
    const SITE: &str = "crate::Holder::<dyn Iterator<Item = u8>>::make()";
    let source = format!(
        "pub struct Holder<T: ?Sized>(pub T);\n\
         impl Holder<dyn Iterator<Item = u8>> {{ pub fn make() -> u8 {{ 1 }} }}\n\
         impl Holder<u16> {{ pub fn make() -> u8 {{ 2 }} }}\n\
         mod user {{ use one::*; pub fn run() -> u8 {{ {SITE} }} }}\n"
    );
    let result = rust(&source);
    assert_eq!(
        called_declarations(&result, &source, SITE),
        ["pub fn make() -> u8 { 1 }"]
    );
}

#[test]
fn rust_trait_cast_arguments_keep_a_local_type_that_shadows_a_prelude_name() {
    let source = "pub trait Tr<T> { fn m(&self) -> u8; }\n\
                  pub struct String;\n\
                  pub struct Item;\n\
                  impl Tr<String> for Item { fn m(&self) -> u8 { 1 } }\n\
                  pub fn run(x: &Item) -> u8 { <Item as Tr<std::string::String>>::m(x) }\n\
                  pub fn local(x: &Item) -> u8 { <Item as Tr<String>>::m(x) }\n";
    let result = rust(source);
    // The impl names the local `String`, which is not the standard one.
    let named = call(&result, source, "<Item as Tr<std::string::String>>::m(x)");
    assert!(named.is_empty(), "{named:?}");
    assert_eq!(
        call(&result, source, "<Item as Tr<String>>::m(x)"),
        [format!("{ROOT}#Item/m")]
    );
}

#[test]
fn rust_type_arguments_keep_a_local_type_that_shadows_a_prelude_name() {
    let source = "pub struct String;\n\
                  pub struct Holder<T>(pub T);\n\
                  impl Holder<String> { pub fn make() -> u8 { 1 } }\n\
                  impl Holder<u8> { pub fn make() -> u8 { 8 } }\n\
                  pub fn run() -> u8 { Holder::<std::string::String>::make() + Holder::<String>::make() }\n";
    let result = rust(source);
    // The impl names the local `String`, which is not the standard one.
    let named = called_declarations(&result, source, "Holder::<std::string::String>::make()");
    assert!(named.is_empty(), "{named:?}");
    assert_eq!(
        called_declarations(&result, source, "Holder::<String>::make()"),
        ["pub fn make() -> u8 { 1 }"]
    );
}

#[test]
fn rust_trait_cast_calls_to_a_default_method_name_the_trait_member() {
    let source = "pub trait Tr { fn m(&self) -> u8 { 1 } }\n\
                  pub struct Item;\n\
                  impl Tr for Item {}\n\
                  pub fn a(x: &Item) -> u8 { <Item as Tr>::m(x) }\n";
    let result = rust(source);
    assert_eq!(
        call(&result, source, "<Item as Tr>::m(x)"),
        [format!("{ROOT}#Tr/m")]
    );
}

#[test]
fn rust_trait_cast_calls_through_a_trait_outside_the_package_name_the_implementation() {
    let source = "pub struct Item;\n\
                  impl std::fmt::Display for Item { fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { Ok(()) } }\n\
                  pub fn show(x: &Item, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { <Item as std::fmt::Display>::fmt(x, f) }\n";
    let result = rust(source);
    assert_eq!(
        call(&result, source, "<Item as std::fmt::Display>::fmt(x, f)"),
        [format!("{ROOT}#Item/fmt")]
    );
}

#[test]
fn rust_inherent_and_trait_methods_of_one_name_prefer_the_inherent_one_once() {
    let source = "pub trait Reset { fn reset(&mut self); }\n\
                  pub struct Counter;\n\
                  impl Counter { pub fn reset(&mut self) {} }\n\
                  impl Counter { pub fn reset(&mut self) {} }\n\
                  impl Reset for Counter { fn reset(&mut self) {} }\n\
                  pub fn run(counter: &mut Counter) { Counter::reset(counter); }\n";
    let result = rust(source);
    // Two inherent declarations of one method leave the path ambiguous.
    assert!(call(&result, source, "Counter::reset(counter)").is_empty());
}

#[test]
fn rust_receiver_references_strip_to_their_operand() {
    let source = "pub struct Cell;\n\
                  impl Cell { pub fn get(&self) -> u8 { 1 } }\n\
                  pub trait Read { fn read(&self) -> u8; }\n\
                  impl Read for Cell { fn read(&self) -> u8 { 2 } }\n\
                  pub fn run(cell: Cell) -> u8 { external::Read::read(&( cell )) + external::Read::read(&()) }\n";
    let result = rust(source);
    assert_eq!(
        call(&result, source, "external::Read::read(&( cell ))"),
        [format!("{ROOT}#Cell/read")]
    );
    assert!(call(&result, source, "external::Read::read(&())").is_empty());
}

#[test]
fn rust_conditional_imports_and_macro_names_survive_inactive_items() {
    let root = r#"
        #[macro_export] macro_rules! fire { () => {} }
        mod selected { pub fn direct() {} pub fn via_glob() {} }
        mod outer { mod inner {
            #[cfg(feature="off")] fn direct() {}
            #[cfg(feature="off")] fn via_glob() {}
            #[cfg(feature="off")] fn absent() {}
            #[cfg(feature="off")] macro_rules! signal { () => {} }
            use crate::selected::direct;
            use crate::selected::*;
            use crate::fire as signal;
            fn run() { direct(); via_glob(); signal!(); absent(); }
        } }
    "#;
    let result = rust(root);
    for (site, member) in [
        ("direct()", "/selected#direct"),
        ("via_glob()", "/selected#via_glob"),
        ("signal!()", "#fire"),
    ] {
        assert_eq!(
            call(&result, root, site),
            [format!("{ROOT}{member}")],
            "{site}"
        );
    }
    assert!(call(&result, root, "absent()").is_empty());
}

#[test]
fn rust_conditional_sources_use_unconditional_macros_and_fields() {
    let source = "#[macro_export] macro_rules! exported { () => { 0 } }\n\
                  macro_rules! local { () => { 0 } }\n\
                  #[cfg(unknown)] macro_rules! hidden { () => { 0 } }\n\
                  pub struct Point { pub x: u8 }\n\
                  #[cfg(unknown)] pub const LIMIT: u8 = 1;\n\
                  pub const KNOWN: u8 = 2;\n\
                  pub fn take(value: u8) -> u8 { value }\n\
                  pub fn run() -> u8 { crate::exported!() + local!() + hidden!() + take(KNOWN) + take(LIMIT) + Point { x: 1 }.x }\n\
                  #[cfg(unknown)] pub fn later() -> u8 { crate::exported!() + Point { x: 2 }.x }\n";
    let result = rust(source);
    assert_eq!(
        call(&result, source, "crate::exported!()"),
        [format!("{ROOT}#exported"), format!("{ROOT}#exported")]
    );
    assert_eq!(call(&result, source, "local!()"), [format!("{ROOT}#local")]);
    assert!(call(&result, source, "hidden!()").is_empty());
    assert_eq!(
        targets(&result, source, ReferenceRole::Read, "KNOWN"),
        [format!("{ROOT}#KNOWN")]
    );
    assert!(targets(&result, source, ReferenceRole::Read, "LIMIT").is_empty());
    // The field is present wherever either literal is written.
    assert_eq!(
        targets(&result, source, ReferenceRole::Write, "x"),
        [format!("{ROOT}#Point/x"), format!("{ROOT}#Point/x")]
    );
}

#[test]
fn rust_paths_through_function_local_items_name_no_module_declaration() {
    let source = "pub mod shapes { pub struct Point { pub x: u8 } pub const ZERO: u8 = 0; }\n\
                  pub fn take(value: u8) -> u8 { value }\n\
                  pub fn outer() -> u8 { shapes::Point { x: 1 }.x + take(shapes::ZERO) }\n\
                  pub fn inner() -> u8 {\n    \
                      mod shapes { pub struct Point { pub x: u8 } pub const ZERO: u8 = 0; }\n    \
                      shapes::Point { x: 3 }.x + take(shapes::ZERO)\n}\n";
    let result = rust(source);
    // The module-level paths resolve once, from `outer`; the function-local module
    // shadows them inside `inner` and has no module path of its own.
    let zero = format!("{ROOT}/shapes#ZERO");
    let inner =
        u64::try_from(source.find("pub fn inner").expect("inner function")).expect("offset");
    let reads = result
        .occurrences
        .iter()
        .filter(|occurrence| target(occurrence) == zero)
        .map(|occurrence| occurrence.binding.range().start())
        .collect::<Vec<_>>();
    assert!(!reads.is_empty());
    assert!(reads.iter().all(|start| *start < inner), "{reads:?}");
    assert_eq!(
        targets(&result, source, ReferenceRole::Write, "x"),
        [format!("{ROOT}/shapes#Point/x")]
    );
}

#[test]
fn rust_extern_self_aliases_reach_tuple_structs_and_inherent_methods() {
    let source = "extern crate self as facade;\n\
                  pub struct Wrapper(pub u8);\n\
                  impl Wrapper { pub fn open() -> Self { Wrapper(0) } }\n\
                  pub fn run() -> u8 { facade::Wrapper(1).0 + facade::Wrapper::open().0 }\n";
    let result = rust(source);
    assert_eq!(
        call(&result, source, "facade::Wrapper(1)"),
        [format!("{ROOT}#Wrapper")]
    );
    assert_eq!(
        call(&result, source, "facade::Wrapper::open()"),
        [format!("{ROOT}#Wrapper/open")]
    );
}

#[test]
fn rust_formatting_trait_paths_and_long_runtime_paths() {
    let source = "use std::fmt;\n\
                  pub struct Hex(u8);\n\
                  impl fmt::UpperHex for Hex {\n    \
                      fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { fmt::UpperHex::fmt(&self.0, f) }\n}\n\
                  pub fn run() -> std::sync::Arc<u8> { std::sync::Arc::new(1) }\n";
    let result = rust(source);
    assert_eq!(
        external(&result, source, "fmt::UpperHex::fmt(&self.0, f)"),
        ["rift://symbol/rust/std/fmt#UpperHex/fmt"]
    );
    // Four segments name no module boundary unless the trait is a formatting trait.
    assert!(external(&result, source, "std::sync::Arc::new(1)").is_empty());
}

/// Every (role, site, target) row of one pass, for comparing passes.
fn rows(result: &StaticResolution, source: &str) -> std::collections::BTreeSet<String> {
    let internal = result.occurrences.iter().map(|occurrence| {
        format!(
            "{:?} {} {}",
            occurrence.role,
            source_of(occurrence, source),
            target(occurrence)
        )
    });
    let external = result.external.iter().map(|occurrence| {
        let range = occurrence.binding.range();
        let start = usize::try_from(range.start()).expect("fixture start");
        let end = usize::try_from(range.end()).expect("fixture end");
        format!(
            "{:?} {} {}",
            occurrence.role,
            &source[start..end],
            occurrence.target.as_str()
        )
    });
    internal.chain(external).collect()
}

#[test]
fn rust_late_passes_keep_only_complete_rows_under_every_budget() {
    let source = "extern crate std as platform;\n\
                  pub const LIMIT: u8 = 3;\n\
                  pub fn take(value: u8) -> u8 { value }\n\
                  pub mod child {\n    \
                      pub fn up() -> u8 { super::take(super::LIMIT) }\n    \
                      pub fn pause() { platform::thread::yield_now(); }\n}\n\
                  mod shapes { pub struct Thing; impl Thing { pub fn new() -> Self { Thing } } }\n\
                  use shapes::Thing;\n\
                  use std::thread::yield_now as pause;\n\
                  pub fn run() -> u8 { Thing::new(); pause(); take(LIMIT) + take(child::up()) }\n";
    let complete = rust(source);
    let expected = rows(&complete, source);
    for site in ["super::take", "Thing::new()", "pause()"] {
        assert!(
            expected.iter().any(|row| row.contains(site)),
            "{site}: {expected:?}"
        );
    }
}

#[test]
fn rust_extern_aliases_in_conditional_code_still_exclude_crate_relative_calls() {
    let source = "extern crate std as platform;\n\
                  pub fn active() { platform::thread::yield_now(); crate::missing(); }\n\
                  #[cfg(unknown)] pub fn hidden() { platform::thread::park(); }\n";
    let result = rust(source);
    assert_eq!(
        external(&result, source, "platform::thread::yield_now()"),
        ["rift://symbol/rust/std/thread#yield_now"]
    );
    assert_eq!(
        external(&result, source, "platform::thread::park()"),
        ["rift://symbol/rust/std/thread#park"]
    );
    assert!(external(&result, source, "crate::missing()").is_empty());
}

#[test]
fn rust_tests_use_the_dependency_library_build_for_pointer_traits() {
    let caller = "use a::Pick; pub struct K; impl K { pub fn go(&self) {} }
                  #[cfg(test)] pub fn check(k: Box<K>) { k.go(); }";
    let manifests = [
        ("Cargo.toml", "[workspace]\nmembers=['a','b']\n"),
        (
            "a/Cargo.toml",
            "[package]\nname='a'\nversion='0.1.0'\nedition='2021'\n",
        ),
        (
            "b/Cargo.toml",
            "[package]\nname='b'\nversion='0.1.0'\nedition='2021'\n\
                         [dependencies]\na={path='../a'}\n",
        ),
    ];
    for (condition, inherent) in [("test", true), ("not(test)", false)] {
        let library = format!(
            "pub trait Pick {{ fn go(&self); }}
             #[cfg({condition})] impl<T> Pick for Box<T> {{ fn go(&self) {{}} }}"
        );
        let sources = [("a/src/lib.rs", library.as_str()), ("b/src/lib.rs", caller)];
        let result = resolution("rust", &sources, &manifests);
        let found = super::calls(&result, "b/src/lib.rs")
            .filter(|edge| source_of(edge, caller) == "k.go()")
            .any(|edge| target(edge).ends_with("#K/go"));
        assert_eq!(found, inherent, "{condition}: {result:?}");
    }
}

#[test]
fn rust_local_path_dependencies_name_the_dependency_crate_from_edition_2018() {
    const LIBRARY: &str =
        "pub fn shared() {}\npub struct Item;\nimpl Item { pub fn make() -> Self { Item } }\n";
    let caller = "pub fn run() { a::shared(); a::Item::make(); a(); }\n";
    let files = [
        ("a/src/lib.rs", LIBRARY),
        ("b/src/lib.rs", caller),
        ("c/src/lib.rs", caller),
    ];
    let manifests = [
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"a\", \"b\", \"c\"]\n",
        ),
        (
            "a/Cargo.toml",
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (
            "b/Cargo.toml",
            "[package]\nname = \"b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [dependencies]\na = { path = \"../a\" }\n",
        ),
        (
            "c/Cargo.toml",
            "[package]\nname = \"c\"\nversion = \"0.1.0\"\n\n[dependencies]\na = { path = \"../a\" }\n",
        ),
    ];
    let result = resolution("rust", &files, &manifests);

    let from = |unit: &str| {
        let unit = format!("rift://source?namespace=local&path={unit}");
        result
            .occurrences
            .iter()
            .filter(|occurrence| {
                occurrence.role == ReferenceRole::Call
                    && occurrence.binding.unit().to_string() == unit
            })
            .map(|occurrence| {
                (
                    source_of(occurrence, caller).to_owned(),
                    target(occurrence).to_owned(),
                )
            })
            .collect::<Vec<_>>()
    };
    let b = from("b/src/lib.rs");
    assert!(
        b.iter()
            .any(|(site, target)| site == "a::shared()" && target.ends_with("/rust/a#shared")),
        "{b:?}"
    );
    assert!(
        b.iter().any(
            |(site, target)| site == "a::Item::make()" && target.ends_with("/rust/a#Item/make")
        ),
        "{b:?}"
    );
    assert!(!b.iter().any(|(site, _)| site == "a()"), "{b:?}");
    // Edition 2015 needs `extern crate` to name a dependency, so `c` resolves nothing in `a`.
    assert!(from("c/src/lib.rs").is_empty());
}

#[test]
fn a_call_reaches_a_workspace_member_through_the_name_extern_crate_gives_it() {
    const ALIASED: &str = "use renamed::alloc::Allocator;\n\
        pub fn aliased() { Allocator::get(); renamed::assist(); }\n\
        pub fn of_root() { crate::renamed::assist(); crate::helper::assist(); }\n\
        pub fn direct() { helper::assist(); }\n\
        mod below { pub fn hidden() { crate::uses::renamed::assist(); } }\n";
    let manifests = |edition: &str| {
        format!(
            "[package]\nname = \"user\"\nversion = \"0.1.0\"\nedition = \"{edition}\"\n\n\
             [dependencies]\nhelper = {{ path = \"../helper\" }}\n"
        )
    };
    let called = |edition: &str, root: &str| {
        let files = [
            ("helper/src/lib.rs", "pub mod alloc; pub fn assist() {}"),
            (
                "helper/src/alloc.rs",
                "pub struct Allocator; impl Allocator { pub fn get() {} }",
            ),
            ("user/src/lib.rs", root),
            ("user/src/uses.rs", ALIASED),
        ];
        let manifests = [
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"helper\", \"user\"]\n",
            ),
            (
                "helper/Cargo.toml",
                "[package]\nname = \"helper\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            ("user/Cargo.toml", &manifests(edition)),
        ];
        resolution("rust", &files, &manifests)
            .occurrences
            .iter()
            .filter(|occurrence| {
                occurrence.role == ReferenceRole::Call
                    && occurrence.binding.unit().to_string().ends_with("uses.rs")
            })
            .map(|occurrence| source_of(occurrence, ALIASED).to_owned())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
    };
    let renamed = "extern crate helper as renamed; mod uses;";
    assert_eq!(
        called("2021", renamed),
        [
            "Allocator::get()",
            "crate::renamed::assist()",
            "helper::assist()",
            "renamed::assist()",
        ]
    );
    assert_eq!(
        called("2015", renamed),
        [
            "Allocator::get()",
            "crate::renamed::assist()",
            "renamed::assist()",
        ]
    );
    assert_eq!(called("2021", "mod uses;"), ["helper::assist()"]);
    assert_eq!(
        called("2021", "extern crate elsewhere as helper; mod uses;"),
        [""; 0]
    );
}

#[test]
fn rust_trait_path_calls_skip_implementations_without_a_receiver() {
    let source = "pub trait Build { fn build() -> u8; fn size(&self) -> u8; }\n\
                  pub struct Page;\n\
                  impl Build for Page { fn build() -> u8 { 3 } fn size(&self) -> u8 { 1 } }\n\
                  pub fn run(page: Page) -> u8 { external::Build::build(&page) + external::Build::size(&page) }\n";
    let result = rust(source);
    assert!(call(&result, source, "external::Build::build(&page)").is_empty());
    assert_eq!(
        call(&result, source, "external::Build::size(&page)"),
        [format!("{ROOT}#Page/size")]
    );
}

#[test]
fn rust_module_emissions_of_escaped_names_replay_like_a_cold_pass() {
    use super::{parse_sources, resolution_from_parsed, resolve_unshared};

    const FILES: [(&str, &str); 2] = [
        ("src/lib.rs", "mod child; pub fn root() { child::naïve(); }"),
        ("src/child.rs", "pub fn naïve() {}"),
    ];
    let parsed = parse_sources(&FILES);
    let pass = |previous: Option<&crate::static_resolution::StaticReplay>| {
        resolution_from_parsed(
            "rust",
            &FILES,
            &[MANIFEST],
            &parsed,
            &|graph, documents, namespace| {
                crate::static_resolution::resolve_reusing(
                    graph,
                    documents,
                    &[],
                    namespace,
                    previous,
                )
            },
        )
    };
    let first = pass(None);
    let mut second = pass(first.replay.as_deref());
    let replay = second.replay.take().expect("per-file receipts");
    assert!(replay.reused_rust_module_files > 0);
    let cold = resolution_from_parsed("rust", &FILES, &[MANIFEST], &parsed, &resolve_unshared);
    assert_eq!(format!("{second:?}"), format!("{cold:?}"));
    assert_eq!(
        call(&second, FILES[0].1, "child::naïve()"),
        [format!("{ROOT}/child#na%C3%AFve")]
    );
}

#[test]
fn rust_cloned_and_function_field_values_keep_only_a_known_owner() {
    let source = "pub struct Plain;\n\
                  impl Plain { pub fn render(&self) -> u8 { 2 } }\n\
                  pub struct Holder { pub make: fn() -> Plain }\n\
                  fn pick() -> fn() -> Plain { || Plain }\n\
                  pub fn run(plain: Plain, items: Vec<u8>, holder: Holder) -> u8 {\n    \
                      let copied = plain.clone();\n    \
                      let listed = items.clone();\n    \
                      let made = (holder.make)();\n    \
                      let picked = (pick())();\n    \
                      copied.render() + listed.render() + made.render() + picked.render()\n}\n";
    let result = rust(source);
    // `Plain` declares no `clone`, so the standard `Clone::clone` returns a `Plain`.
    assert_eq!(
        call(&result, source, "copied.render()"),
        [format!("{ROOT}#Plain/render")]
    );
    assert!(call(&result, source, "listed.render()").is_empty());
    assert_eq!(
        call(&result, source, "made.render()"),
        [format!("{ROOT}#Plain/render")]
    );
    // A called call names no field whose function type states the returned owner.
    assert!(call(&result, source, "picked.render()").is_empty());
}

#[test]
fn rust_calls_select_the_function_in_the_value_namespace_beside_a_type_alias() {
    let source = "pub type Beacon = u32;\n\
                  #[allow(non_snake_case)]\n\
                  pub fn Beacon() -> Beacon { 7 }\n\
                  pub fn run() -> Beacon { Beacon() }\n";
    let result = rust(source);
    assert_eq!(
        call(&result, source, "Beacon()"),
        [format!("{ROOT}#Beacon@value")]
    );
    assert_eq!(
        called_declarations(&result, source, "Beacon()"),
        ["pub fn Beacon() -> Beacon { 7 }"]
    );
}

#[test]
fn rust_calls_through_a_renamed_import_select_the_imported_function() {
    let source = "mod inner { pub fn helper() -> u8 { 1 } }\n\
                  use inner::helper as renamed;\n\
                  pub fn run() -> u8 { renamed() }\n";
    let result = rust(source);
    assert_eq!(
        call(&result, source, "renamed()"),
        [format!("{ROOT}/inner#helper")]
    );
    assert_eq!(
        called_declarations(&result, source, "renamed()"),
        ["pub fn helper() -> u8 { 1 }"]
    );
}

#[test]
fn rust_binaries_link_the_package_library_under_its_crate_name() {
    // Cargo links the package library into each other target under the library crate
    // name: `src/main.rs` shares that name, `src/bin/tool.rs` is the crate `tool`.
    const MAIN: &str = "fn main() {\n    example_project::config::load_default_config();\n    print_root();\n}\nfn print_root() {}\n";
    const TOOL: &str =
        "fn main() { example_project::config::load_default_config(); helper(); }\nfn helper() {}\n";
    let files = [
        ("src/lib.rs", "pub mod config;\n"),
        (
            "src/config.rs",
            "pub fn load_default_config() -> u32 { 1 }\n",
        ),
        ("src/main.rs", MAIN),
        ("src/bin/tool.rs", TOOL),
    ];
    let manifests = [(
        "Cargo.toml",
        "[package]\nname = \"example-project\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )];
    let result = resolution("rust", &files, &manifests);
    let calls = |path: &str, source: &str| {
        let unit = format!("rift://source?namespace=local&path={path}");
        result
            .occurrences
            .iter()
            .filter(|occurrence| {
                occurrence.role == ReferenceRole::Call
                    && occurrence.binding.unit().to_string() == unit
            })
            .map(|occurrence| {
                (
                    source_of(occurrence, source).to_owned(),
                    target(occurrence).to_owned(),
                )
            })
            .collect::<Vec<_>>()
    };
    let library = "rift://symbol/rust/example_project/config#load_default_config";
    assert_eq!(
        calls("src/main.rs", MAIN),
        [
            (
                "example_project::config::load_default_config()".to_owned(),
                library.to_owned()
            ),
            (
                "print_root()".to_owned(),
                "rift://symbol/rust/example_project#print_root".to_owned()
            ),
        ]
    );
    assert_eq!(
        calls("src/bin/tool.rs", TOOL),
        [
            (
                "example_project::config::load_default_config()".to_owned(),
                library.to_owned()
            ),
            (
                "helper()".to_owned(),
                "rift://symbol/rust/tool#helper".to_owned()
            ),
        ]
    );
}

#[test]
fn rust_binaries_named_after_the_library_keep_their_own_crate() {
    // `src/main.rs` and `src/lib.rs` are two crates of one name: `crate::` stays in each
    // crate, and the binary reaches the library through its name. Both call into a local
    // path dependency.
    const LIBRARY: &str =
        "pub fn helper() {}\npub fn library_caller() { agent_a::shared(); crate::helper(); }\n";
    const MAIN: &str = "fn helper() {}\nfn main() {\n    crate::helper();\n    example_project::helper();\n    agent_a::shared();\n}\n";
    let files = [
        ("agent-a/src/lib.rs", "pub fn shared() {}\n"),
        ("src/lib.rs", LIBRARY),
        ("src/main.rs", MAIN),
    ];
    let manifests = [
        (
            "Cargo.toml",
            "[package]\nname = \"example-project\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [dependencies]\nagent-a = { path = \"agent-a\" }\n",
        ),
        (
            "agent-a/Cargo.toml",
            "[package]\nname = \"agent-a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
    ];
    let result = resolution("rust", &files, &manifests);
    let calls = |path: &str, source: &str| {
        let unit = format!("rift://source?namespace=local&path={path}");
        result
            .occurrences
            .iter()
            .filter(|occurrence| {
                occurrence.role == ReferenceRole::Call
                    && occurrence.binding.unit().to_string() == unit
            })
            .map(|occurrence| {
                let declared = occurrence
                    .target_binding
                    .as_ref()
                    .map(|binding| binding.unit().to_string())
                    .unwrap_or_default();
                (
                    source_of(occurrence, source).to_owned(),
                    target(occurrence).to_owned(),
                    declared
                        .strip_prefix("rift://source?namespace=local&path=")
                        .unwrap_or(&declared)
                        .to_owned(),
                )
            })
            .collect::<Vec<_>>()
    };
    let call = |site: &str, symbol: &str, file: &str| {
        (
            site.to_owned(),
            format!("rift://symbol/rust/{symbol}"),
            file.to_owned(),
        )
    };
    assert_eq!(
        calls("src/lib.rs", LIBRARY),
        [
            call("agent_a::shared()", "agent_a#shared", "agent-a/src/lib.rs"),
            call("crate::helper()", "example_project#helper", "src/lib.rs"),
        ]
    );
    assert_eq!(
        calls("src/main.rs", MAIN),
        [
            call("crate::helper()", "example_project#helper", "src/main.rs"),
            call(
                "example_project::helper()",
                "example_project#helper",
                "src/lib.rs"
            ),
            call("agent_a::shared()", "agent_a#shared", "agent-a/src/lib.rs"),
        ]
    );
}

/// The calls in `path` as (call site, target symbol, file of the target declaration).
fn calls_with_declarations(
    result: &crate::static_resolution::StaticResolution,
    path: &str,
    source: &str,
) -> Vec<(String, String, String)> {
    let unit = format!("rift://source?namespace=local&path={path}");
    result
        .occurrences
        .iter()
        .filter(|occurrence| {
            occurrence.role == ReferenceRole::Call && occurrence.binding.unit().to_string() == unit
        })
        .map(|occurrence| {
            let declared = occurrence
                .target_binding
                .as_ref()
                .map(|binding| binding.unit().to_string())
                .unwrap_or_default();
            (
                source_of(occurrence, source).to_owned(),
                target(occurrence).to_owned(),
                declared
                    .strip_prefix("rift://source?namespace=local&path=")
                    .unwrap_or(&declared)
                    .to_owned(),
            )
        })
        .collect()
}

const EXAMPLE_MANIFEST: (&str, &str) = (
    "Cargo.toml",
    "[package]\nname = \"example-project\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
);

#[test]
fn rust_library_and_binary_select_their_own_module_files() {
    // The library and the binary named after it each declare `config` with their own
    // `#[path]` file: each file belongs to the crate whose `mod` item names it.
    const LIBRARY_CONFIG: &str = "pub fn load_default_config() -> u32 { 1 }\n";
    const BINARY_CONFIG: &str = "pub fn load() { crate::helper(); }\n";
    const MAIN: &str = "#[path = \"bin_config.rs\"]\nmod config;\nfn helper() {}\nfn main() {\n    config::load();\n    example_project::config::load_default_config();\n}\n";
    let files = [
        (
            "src/lib.rs",
            "#[path = \"lib_config.rs\"]\npub mod config;\n",
        ),
        ("src/lib_config.rs", LIBRARY_CONFIG),
        ("src/bin_config.rs", BINARY_CONFIG),
        ("src/main.rs", MAIN),
    ];
    let result = resolution("rust", &files, &[EXAMPLE_MANIFEST]);
    let call = |site: &str, symbol: &str, file: &str| {
        (
            site.to_owned(),
            format!("rift://symbol/rust/{symbol}"),
            file.to_owned(),
        )
    };
    assert_eq!(
        calls_with_declarations(&result, "src/main.rs", MAIN),
        [
            call(
                "config::load()",
                "example_project/config#load",
                "src/bin_config.rs"
            ),
            call(
                "example_project::config::load_default_config()",
                "example_project/config#load_default_config",
                "src/lib_config.rs"
            ),
        ]
    );
    assert_eq!(
        calls_with_declarations(&result, "src/bin_config.rs", BINARY_CONFIG),
        [call(
            "crate::helper()",
            "example_project#helper",
            "src/main.rs"
        )]
    );
}

#[test]
fn rust_module_file_of_library_and_binary_resolves_in_each_crate() {
    // `src/config.rs` belongs to the library and to the binary named after it: Cargo
    // compiles it in each crate, so `crate::helper()` reaches the helper of each.
    const CONFIG: &str = "pub fn load() { crate::helper(); }\n";
    const LIBRARY: &str = "pub mod config;\npub fn helper() {}\n";
    const MAIN: &str = "mod config;\nfn helper() {}\nfn main() {\n    config::load();\n}\n";
    let files = [
        ("src/lib.rs", LIBRARY),
        ("src/config.rs", CONFIG),
        ("src/main.rs", MAIN),
    ];
    let result = resolution("rust", &files, &[EXAMPLE_MANIFEST]);
    let call = |file: &str| {
        (
            "crate::helper()".to_owned(),
            "rift://symbol/rust/example_project#helper".to_owned(),
            file.to_owned(),
        )
    };
    let mut calls = calls_with_declarations(&result, "src/config.rs", CONFIG);
    calls.sort();
    assert_eq!(calls, [call("src/lib.rs"), call("src/main.rs")]);
}

/// A file of two crates holds a chain of values. Each crate has a type of its own for them,
/// so every link leads to the declarations of both.
#[test]
fn rust_chain_of_library_and_binary_keeps_the_types_of_each_crate() {
    const LINKS: usize = 40;
    const VALUE: &str = "pub struct Value;\nimpl Value { pub fn next(&self) -> Value { Value } }\n\
                         pub fn make() -> Value { Value }\n";
    let mut chain = "pub fn run() {\n    let v0 = crate::make();\n".to_owned();
    for link in 0..LINKS {
        writeln!(chain, "    let v{} = v{link}.next();", link + 1).expect("source");
    }
    chain.push_str("}\n");
    let library = format!("pub mod chain;\n{VALUE}");
    let binary = format!("mod chain;\n{VALUE}fn main() {{ chain::run(); }}\n");
    let files = [
        ("src/lib.rs", library.as_str()),
        ("src/chain.rs", chain.as_str()),
        ("src/main.rs", binary.as_str()),
    ];
    let result = resolution("rust", &files, &[EXAMPLE_MANIFEST]);
    let calls = calls_with_declarations(&result, "src/chain.rs", &chain);
    for link in 0..LINKS {
        let site = format!("v{link}.next()");
        let declared = calls.iter().filter(|(call, _, _)| *call == site);
        let mut files = declared
            .map(|(_, _, file)| file.as_str())
            .collect::<Vec<_>>();
        files.sort_unstable();
        assert_eq!(files, ["src/lib.rs", "src/main.rs"], "{site}");
    }
}

#[test]
fn a_unit_struct_value_has_the_methods_of_its_type() {
    let source = "pub struct K; impl K { pub fn go(&self) {} }
                  pub fn direct() { K.go(); }
                  pub fn local() { let k = K; k.go(); }
                  mod other { use super::K as Held; pub fn run() { Held.go(); } }";
    let result = resolution("rust", &[("src/lib.rs", source)], &[MANIFEST]);
    let found = result
        .occurrences
        .iter()
        .filter(|row| row.role == ReferenceRole::Call)
        .filter(|row| target(row).ends_with("#K/go"))
        .count();
    assert_eq!(found, 3);
}

#[test]
fn a_shadowing_value_is_not_a_unit_struct_constructor() {
    for value in ["const K: u8 = 0;", "static K: u8 = 0;", "fn K() {}"] {
        let source = format!(
            "pub struct K; impl K {{ pub fn go(&self) {{}} }}\n\
            mod other {{ use super::*; {value} pub fn run() {{ K.go(); }} }}"
        );
        let found = rust(&source);
        assert!(
            targets(&found, &source, ReferenceRole::Call, "K.go()").is_empty(),
            "{value}"
        );
    }
}

mod receiver_values {
    use super::super::rust_read_values::{
        ROOT, TYPES, after_an_edit, assert_calls, calls, calls_in, header_taken,
    };

    #[test]
    fn standard_pointers_reach_the_targets_methods() {
        for written in [
            "Box<K>",
            "std::boxed::Box<K>",
            "std::rc::Rc<K>",
            "&std::sync::Arc<K>",
            "std::rc::Rc<Box<K>>",
            "Held<K>",
            "Aliased<K>",
        ] {
            let body = format!(
                "use std::rc::Rc as Held; type Aliased<T> = std::sync::Arc<T>;\n\
                            pub fn run(k: {written}) {{ k.go(); }}"
            );
            assert_calls(&body, "k.go()", "K/go");
        }
        for expression in ["(&k).go()", "lent.go()", "holder.k.go()", "made().go()"] {
            let body = format!(
                "pub struct Holder {{ k: Box<K> }} fn made() -> Box<K> {{ loop {{}} }}\n\
            pub fn run(k: Box<K>, holder: Holder) {{ let lent = &k; {expression}; }}"
            );
            assert_calls(&body, expression, "K/go");
        }
        let body = "pub trait Go { fn dflt(&self) {} } impl Go for K {}\n\
                pub fn run(k: Box<K>) { k.dflt(); }";
        assert_calls(body, "k.dflt()", "Go/dflt");
    }

    #[test]
    fn pointer_methods_are_selected_before_the_dereferenced_type() {
        for written in ["Box<K>", "std::rc::Rc<K>", "std::sync::Arc<K>"] {
            let body = format!(
                "impl K {{ pub fn clone(&self) {{}} }} impl Clone for K {{ fn clone(&self) -> Self {{ loop {{}} }} }}\n\
                            pub fn run(k: {written}) {{ k.clone(); }}"
            );
            assert!(calls(&body, "k.clone()").is_empty(), "{written}");
        }
        let body = "pub struct Box<T>(T); impl<T> Box<T> { pub fn go(&self) {} }\n\
                pub fn run(k: Box<K>) { k.go(); }";
        assert_calls(body, "k.go()", "Box/go");
    }

    #[test]
    fn a_pointer_target_changed_in_another_file_reaches_callers() {
        let library = format!("{TYPES}mod other; pub fn run(k: other::Held) {{ k.go(); }}");
        let sources = |other| [("src/lib.rs", library.as_str()), ("src/other.rs", other)];
        let [first, second] = after_an_edit(
            &sources("pub type Held = std::boxed::Box<crate::K>;"),
            &sources("pub type Held = std::sync::Arc<crate::J>;"),
            "k.go()",
        );
        assert_eq!(first, [format!("{ROOT}#K/go")]);
        assert_eq!(second, [format!("{ROOT}#J/go")]);
    }

    #[test]
    fn a_pointer_call_sees_an_override_added_in_another_file() {
        let library = "mod other; pub struct K; pub trait Go { fn dflt(&self) {} }\n\
                   pub fn run(k: Box<K>) { k.dflt(); }";
        let sources = |other| [("src/lib.rs", library), ("src/other.rs", other)];
        let [first, second] = after_an_edit(
            &sources("use crate::{K, Go}; impl Go for K {}"),
            &sources("use crate::{K, Go}; impl Go for K { fn dflt(&self) {} }"),
            "k.dflt()",
        );
        assert_eq!(first, [format!("{ROOT}#Go/dflt")]);
        assert_eq!(second, [format!("{ROOT}#K/dflt")]);
    }

    #[test]
    fn a_pointer_target_uses_rust_reference_method_order() {
        let source = "pub struct K;
impl K { pub fn go(&mut self) {} }
                  pub trait Read { fn go(self); }
impl Read for &K { fn go(self) {} }
                  pub fn run(k: std::rc::Rc<K>) { k.go(); }";
        assert_eq!(
            header_taken(source, "k.go()").as_deref(),
            Some("impl Read for &K")
        );
    }

    #[test]
    fn a_parent_glob_in_another_file_preserves_prelude_and_iterator_values() {
        let library = "pub struct K; impl K { pub fn go(&self) {} }\n\
                   pub fn made() -> Option<K> { None } mod child;";
        let child = "use super::*; pub fn run(items: Vec<K>) -> Option<()> {\n\
                 items.iter().for_each(|item| item.go());\n\
                 made()?.go(); let own: Option<K> = None; own?.go(); None }";
        let sources = [("src/lib.rs", library), ("src/child.rs", child)];
        for site in ["item.go()", "made()?.go()", "own?.go()"] {
            assert_eq!(
                calls_in(&sources, "src/child.rs", site),
                [format!("{ROOT}#K/go")]
            );
        }
    }

    #[test]
    fn an_enum_glob_does_not_replace_prelude_types() {
        let body = "pub enum Kind { One } use Kind::*;\n\
                pub fn run(items: Vec<K>) { items.iter().for_each(|item| item.go()); }";
        assert_calls(body, "item.go()", "K/go");
    }

    #[test]
    fn a_glob_in_another_file_preserves_unknown_imports() {
        let library = "mod other; use other::*;\n\
                   pub fn run(items: Vec<K>) { items.iter().for_each(|item| item.go()); }";
        let other = "pub use unknown::*; pub struct K; impl K { pub fn go(&self) {} }";
        let sources = [("src/lib.rs", library), ("src/other.rs", other)];
        assert!(calls_in(&sources, "src/lib.rs", "item.go()").is_empty());
    }

    #[test]
    fn an_override_changed_beyond_a_glob_reaches_iterator_callers() {
        let library = "mod other; use other::*; pub struct K;\n\
                   pub fn run(items: Vec<K>) { items.iter().for_each(|item| item.dflt()); }";
        let sources = |other| [("src/lib.rs", library), ("src/other.rs", other)];
        let [first, second] = after_an_edit(
            &sources("use crate::K; pub trait Go { fn dflt(&self) {} } impl Go for K {}"),
            &sources(
                "use crate::K; pub trait Go { fn dflt(&self) {} } impl Go for K { fn dflt(&self) {} }",
            ),
            "item.dflt()",
        );
        assert_eq!(first, [format!("{ROOT}/other#Go/dflt")]);
        assert_eq!(second, [format!("{ROOT}#K/dflt")]);
    }

    #[test]
    fn a_trait_whose_implementation_becomes_certain_asks_again_for_the_closures() {
        let library = "mod own; use own::Each; pub struct K; impl K { pub fn go(&self) {} }\n\
                   pub fn run(items: Vec<K>) { items.iter().for_each(|item| item.go()); }";
        let sources = |own| [("src/lib.rs", library), ("src/own.rs", own)];
        let [first, second] = after_an_edit(
            &sources(
                "pub trait Each { fn for_each(self); } #[cfg(feature = \"wide\")] impl<T> Each for T { fn for_each(self) {} }",
            ),
            &sources(
                "pub trait Each { fn for_each(self); } impl<T> Each for T { fn for_each(self) {} }",
            ),
            "item.go()",
        );
        assert_eq!(first, [format!("{ROOT}#K/go")]);
        assert!(second.is_empty());
    }

    #[test]
    fn a_conditional_parent_item_can_shadow_the_prelude() {
        for item in [
            "#[cfg(feature = \"wide\")] pub struct Option<T>(T);",
            "#[cfg(feature = \"wide\")] pub type Option<T> = Result<T, ()>;",
        ] {
            let library =
                format!("pub struct K; impl K {{ pub fn go(&self) {{}} }} {item} mod child;");
            let child =
                "use super::*; pub fn run(own: Option<K>) -> Option<()> { own?.go(); None }";
            assert!(
                calls_in(
                    &[("src/lib.rs", &library), ("src/child.rs", child)],
                    "src/child.rs",
                    "own?.go()"
                )
                .is_empty()
            );
        }
    }

    #[test]
    fn a_shared_parent_module_has_unknown_names_in_its_other_crate() {
        let root = "mod other;";
        let other = "mod child; mod my { pub struct Option<T>(pub T); }
        pub use my::Option; pub struct K; impl K { pub fn go(&self) {} }";
        let child = "use super::*; pub fn run(own: Option<K>) -> Option<()> { own?.go(); loop {} }";
        let sources = [
            ("src/lib.rs", root),
            ("src/main.rs", root),
            ("src/other.rs", other),
            ("src/other/child.rs", child),
        ];
        assert!(calls_in(&sources, "src/other/child.rs", "own?.go()").is_empty());
    }

    #[test]
    fn a_globs_import_is_resolved_where_it_is_written() {
        let library =
            "mod parent; use parent::*; pub fn run(own: Held<K>) -> Option<()> { own?.go(); None }";
        let parent = "mod types { pub type Held<T> = Option<T>; }
        pub use types::Held; pub struct K; impl K { pub fn go(&self) {} }";
        let sources = [("src/lib.rs", library), ("src/parent.rs", parent)];
        assert_eq!(
            calls_in(&sources, "src/lib.rs", "own?.go()"),
            [format!("{ROOT}/parent#K/go")]
        );
    }

    #[test]
    fn a_new_module_base_reaches_glob_readers() {
        let library = "mod other; use other::*; pub struct K; impl K { pub fn go(&self) {} }
        pub fn run(own: Option<K>) -> Option<()> { own?.go(); None }";
        let before = [("src/lib.rs", library)];
        let after = [
            ("src/lib.rs", library),
            ("src/other.rs", "pub use std::option::Option;"),
        ];
        let [first, second] = after_an_edit(&before, &after, "own?.go()");
        assert!(first.is_empty());
        assert_eq!(second, [format!("{ROOT}#K/go")]);
    }

    #[test]
    fn an_unrelated_import_is_read_in_its_declaring_module() {
        let library = "mod parent; use parent::*;
        pub fn run(items: Vec<K>) { items.iter().for_each(|item| item.go()); }";
        let parent = "mod types { pub struct Other; } pub use types::Other;
        pub struct K; impl K { pub fn go(&self) {} }";
        let sources = [("src/lib.rs", library), ("src/parent.rs", parent)];
        assert_eq!(
            calls_in(&sources, "src/lib.rs", "item.go()"),
            [format!("{ROOT}/parent#K/go")]
        );
    }

    #[test]
    fn a_conditional_item_below_an_inline_module_can_shadow_the_prelude() {
        let library = "pub struct K; impl K { pub fn go(&self) {} }
        pub mod m { #[cfg(feature = \"wide\")] pub struct Option<T>(pub T); }
        mod child;";
        let child = "use crate::m::*; use crate::K;
        pub fn run(own: Option<K>) -> Option<()> { own?.go(); loop {} }";
        assert!(
            calls_in(
                &[("src/lib.rs", library), ("src/child.rs", child)],
                "src/child.rs",
                "own?.go()"
            )
            .is_empty()
        );
    }

    #[test]
    fn an_unrelated_top_level_name_does_not_shadow_an_inline_glob() {
        let library = "pub struct Option<T>(pub T); pub struct K;
        impl K { pub fn go(&self) {} } pub mod m {} mod child;";
        let child = "use crate::m::*; use crate::K;
        pub fn run(own: Option<K>) -> Option<()> { own?.go(); None }";
        assert_eq!(
            calls_in(
                &[("src/lib.rs", library), ("src/child.rs", child)],
                "src/child.rs",
                "own?.go()"
            ),
            [format!("{ROOT}#K/go")]
        );
    }

    #[test]
    fn a_project_pointer_or_blanket_trait_precedes_the_target() {
        for (implementation, import) in [
            (
                "impl<T> Pick for Box<T> { fn go(&self) {} }",
                "use other::Pick;",
            ),
            (
                "type Held<T> = Box<T>; impl<T> Pick for Held<T> { fn go(&self) {} }",
                "use other::Pick;",
            ),
            ("impl<T> Pick for T { fn go(&self) {} }", "use other::Pick;"),
            (
                "impl<T> Pick for std::rc::Rc<T> { fn go(&self) {} }",
                "use other::Pick;",
            ),
            (
                "impl<T> Pick for std::sync::Arc<T> { fn go(&self) {} }",
                "use other::Pick;",
            ),
            (
                "impl<T> Pick for Box<T> { fn go(&self) {} }",
                "use missing::*;",
            ),
        ] {
            let written = if implementation.contains("Rc<T>") {
                "std::rc::Rc<K>"
            } else if implementation.contains("Arc<T>") {
                "std::sync::Arc<K>"
            } else {
                "Box<K>"
            };
            let body = format!(
                "mod other {{ pub trait Pick {{ fn go(&self); }} {implementation} }}
            {import} pub fn run(k: {written}) {{ k.go(); }}"
            );
            assert!(calls(&body, "k.go()").is_empty(), "{body}");
        }
        let body =
        "mod other { pub trait Pick { fn go(&self); } impl<T> Pick for Box<T> { fn go(&self) {} } }
        pub fn run(k: Box<K>) { k.go(); }";
        assert_eq!(calls(body, "k.go()"), [format!("{ROOT}#K/go")]);
    }

    #[test]
    fn a_pointer_implementation_added_in_another_file_reaches_callers() {
        let library = "mod other; use other::Pick; pub struct K; impl K { pub fn go(&self) {} }
        pub fn run(k: Box<K>) { k.go(); }";
        let before = "pub trait Pick { fn go(&self); }";
        let after = "pub trait Pick { fn go(&self); } impl<T> Pick for Box<T> { fn go(&self) {} }";
        let [first, second] = after_an_edit(
            &[("src/lib.rs", library), ("src/other.rs", before)],
            &[("src/lib.rs", library), ("src/other.rs", after)],
            "k.go()",
        );
        assert_eq!(first, [format!("{ROOT}#K/go")]);
        assert!(second.is_empty());
    }

    #[test]
    fn standard_pointer_traits_precede_inherent_target_methods() {
        for (pointer, members) in [
            (
                "Box<K>",
                &["clone", "as_ref", "as_mut", "into", "try_into"][..],
            ),
            (
                "std::rc::Rc<K>",
                &["clone", "as_ref", "into", "try_into", "to_owned"][..],
            ),
            (
                "std::sync::Arc<K>",
                &["clone", "as_ref", "into", "try_into", "to_owned"][..],
            ),
        ] {
            for member in members {
                let call = match *member {
                    "into" => format!("let _: {pointer} = k.into()"),
                    "try_into" => {
                        format!("let _: Result<{pointer}, std::convert::Infallible> = k.try_into()")
                    }
                    _ => format!("k.{member}()"),
                };
                let body = format!(
                    "#[derive(Clone)] pub struct Item;
                impl K {{ pub fn {member}(&self) {{}} }}
                impl Clone for K {{ fn clone(&self) -> Self {{ loop {{}} }} }}
                pub fn run(mut k: {pointer}) {{ {call}; }}"
                );
                assert!(calls(&body, &format!("k.{member}()")).is_empty(), "{body}");
            }
        }
        let body = "impl K { pub fn strong_count(&self) {} }
        pub fn run(k: std::rc::Rc<K>) { k.strong_count(); }";
        // Rc's inherent strong_count has no receiver, so Rust reaches K's method.
        assert_eq!(
            calls(body, "k.strong_count()"),
            [format!("{ROOT}#K/strong_count")]
        );
    }

    #[test]
    fn target_traits_decide_conditional_pointer_methods() {
        for (member, signature, call, implemented) in [
            (
                "eq",
                "fn eq(&self, _: &Self) -> bool { true }",
                "k.eq(&k)",
                "impl PartialEq for K { fn eq(&self, _: &Self) -> bool { true } }",
            ),
            (
                "to_string",
                "fn to_string(&self) -> String { String::new() }",
                "k.to_string()",
                "impl std::fmt::Display for K { fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { Ok(()) } }",
            ),
            (
                "to_owned",
                "fn to_owned(&self) {}",
                "k.to_owned()",
                "impl Clone for K { fn clone(&self) -> Self { loop {} } }",
            ),
        ] {
            let body = format!("impl K {{ pub {signature} }} pub fn run(k: Box<K>) {{ {call}; }}");
            assert_eq!(calls(&body, call), [format!("{ROOT}#K/{member}")]);
            let body = format!("{implemented} {body}");
            assert!(calls(&body, call).is_empty(), "{body}");
        }
        let body =
            "impl Iterator for K { type Item = (); fn next(&mut self) -> Option<()> { None } }
        pub fn run(mut k: Box<K>) { k.next(); }";
        assert!(calls(body, "k.next()").is_empty());
        assert_eq!(
            calls("pub fn run(k: Box<K>) { k.next(); }", "k.next()"),
            [format!("{ROOT}#K/next")]
        );
    }

    #[test]
    fn imported_standard_traits_precede_inherent_target_methods() {
        for (member, imported, call) in [
            ("borrow", "std::borrow::Borrow", "k.borrow()"),
            ("borrow_mut", "std::borrow::BorrowMut", "k.borrow_mut()"),
            ("deref", "std::ops::Deref", "k.deref()"),
            (
                "hash",
                "std::hash::Hash",
                "k.hash(&mut std::collections::hash_map::DefaultHasher::new())",
            ),
            ("fmt", "std::fmt::Debug", "k.fmt(f)"),
            ("type_id", "std::any::Any", "k.type_id()"),
        ] {
            let expression = match member {
                "borrow" => format!("let _: &Box<K> = {call}"),
                "borrow_mut" => format!("let _: &mut Box<K> = {call}"),
                _ => call.to_owned(),
            };
            let body = format!("use {imported}; impl K {{ pub fn {member}(&self) {{}} }}
            impl std::hash::Hash for K {{ fn hash<H: std::hash::Hasher>(&self, _: &mut H) {{}} }}
            impl std::fmt::Debug for K {{ fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {{ Ok(()) }} }}
            pub fn run(mut k: Box<K>, f: &mut std::fmt::Formatter<'_>) {{ {expression}; }}");
            assert!(calls(&body, call).is_empty(), "{body}");
        }
    }

    #[test]
    fn exact_size_and_into_iterator_methods_belong_to_the_box() {
        for (member, signature, call, implementation) in [
            (
                "len",
                "fn len(&self) -> bool { true }",
                "k.len()",
                "impl Iterator for P { type Item = (); fn next(&mut self) -> Option<()> { None } }
             impl ExactSizeIterator for P {}",
            ),
            (
                "into_iter",
                "fn into_iter(self) -> bool { true }",
                "k.into_iter()",
                "impl Iterator for P { type Item = (); fn next(&mut self) -> Option<()> { None } }",
            ),
        ] {
            let definition = format!("pub struct P; impl P {{ pub {signature} }}");
            let run = format!("pub fn run(k: Box<P>) {{ {call}; }}");
            assert_eq!(
                calls(&format!("{definition} {run}"), call),
                [format!("{ROOT}#P/{member}")]
            );
            assert!(calls(&format!("{definition} {implementation} {run}"), call).is_empty());
        }
    }

    #[test]
    fn clone_from_and_clone_into_use_the_pointer_clone_implementation() {
        for pointer in ["Box<P>", "std::rc::Rc<P>", "std::sync::Arc<P>"] {
            for (member, signature, call) in [
                (
                    "clone_from",
                    "fn clone_from(&mut self, _: &Self) -> bool { true }",
                    "k.clone_from(&other)",
                ),
                (
                    "clone_into",
                    "fn clone_into(&self, _: &mut Self) -> bool { true }",
                    "k.clone_into(&mut other)",
                ),
            ] {
                let definition = format!("pub struct P; impl P {{ pub {signature} }}");
                let run =
                    format!("pub fn run(mut k: {pointer}, mut other: {pointer}) {{ {call}; }}");
                let body = format!("{definition} {run}");
                if pointer == "Box<P>" {
                    assert_eq!(calls(&body, call), [format!("{ROOT}#P/{member}")]);
                } else {
                    assert!(calls(&body, call).is_empty());
                }
                let body = format!("impl Clone for P {{ fn clone(&self) -> Self {{ P }} }} {body}");
                assert!(calls(&body, call).is_empty());
            }
        }
    }

    #[test]
    fn a_derived_iterator_keeps_its_methods_before_those_of_the_target() {
        let body = "#[derive(Iterator)] pub struct P;
        impl P { pub fn count(&self) {} }
        pub fn run(k: Box<P>) { k.count(); }";
        assert!(calls(body, "k.count()").is_empty());
    }

    #[test]
    fn a_custom_derive_does_not_supply_iterator_methods() {
        for member in ["count", "map", "find"] {
            let body = format!(
                "#[derive(Serialize)] pub struct P;
            impl P {{ pub fn {member}(&self) {{}} }}
            pub fn run(k: Box<P>) {{ k.{member}(); }}"
            );
            assert_eq!(
                calls(&body, &format!("k.{member}()")),
                [format!("{ROOT}#P/{member}")]
            );
        }
    }

    #[test]
    fn a_test_glob_follows_an_ordinary_parent_and_ignores_disabled_names() {
        let source = "struct K; impl K { fn go(&self) {} }
        #[cfg(not(test))] struct Option<T>(T);
        #[cfg(test)] mod tests { use super::*;
            fn run(item: Option<Box<K>>) -> Option<()> { item?.go(); None }
        }";
        assert_eq!(
            calls_in(&[("src/lib.rs", source)], "src/lib.rs", "item?.go()"),
            [format!("{ROOT}#K/go")]
        );
    }

    #[test]
    fn only_a_pointer_trait_of_the_callers_build_can_hide_the_target() {
        let body = "trait Other { fn go(&self); }
            #[cfg(test)] impl<T> Other for Box<T> { fn go(&self) {} }
            fn normal(k: Box<K>) { k.go(); }
            #[cfg(test)] fn check(test: Box<K>) { test.go(); }";
        assert_calls(body, "k.go()", "K/go");
        assert!(calls(body, "test.go()").is_empty());
    }

    #[test]
    fn typed_self_is_probed_before_the_pointee() {
        for wrapper in ["Box", "std::rc::Rc", "std::sync::Arc"] {
            let body = format!(
                "pub trait Go {{fn go(self: {wrapper}<Self>) {{}}}} impl Go for K {{}}
                pub fn run(k: {wrapper}<K>, plain: K) {{ k.go(); plain.go(); }}"
            );
            assert_calls(&body, "k.go()", "Go/go");
            assert_calls(&body, "plain.go()", "K/go");
        }
        let other = "pub trait Go { fn go(self: std::rc::Rc<Self>) {} } impl Go for K {}
            pub fn run(k: Box<K>) { k.go(); }";
        assert_calls(other, "k.go()", "K/go");
    }

    #[test]
    fn only_a_matching_pointer_implementation_blocks_autoderef() {
        for (written, blocks) in [
            ("std::rc::Rc<K>", false),
            ("std::sync::Arc<K>", false),
            ("Box<J>", false),
            ("Box<K>", true),
        ] {
            let body = format!(
                "pub trait Pick {{fn go(&self) {{}}}} impl Pick for {written} {{}}
                pub fn run(k: Box<K>) {{ k.go(); }}"
            );
            if blocks {
                assert!(calls(&body, "k.go()").is_empty(), "{body}");
            } else {
                assert_calls(&body, "k.go()", "K/go");
            }
        }
    }

    #[test]
    fn pointer_replay_only_reopens_a_reader_of_the_edited_shape_build_and_member() {
        use super::super::{parse_sources, resolve_rust_shared};
        use crate::static_resolution::replay::{
            changed_rows::ChangedRows,
            lookups::{Key, TableName},
        };
        let source = format!("{TYPES} pub fn run(k: Box<K>) {{ k.go(); }}");
        let parsed = parse_sources(&[("src/lib.rs", &source)]);
        let (_, result) = resolve_rust_shared(
            &[("src/lib.rs", std::sync::Arc::new(source))],
            &parsed,
            (
                "Cargo.toml",
                "[package]\nname='fixture'\nversion='0.1.0'\nedition='2021'\n",
            ),
            None,
        );
        let replay = result.replay.expect("pointer reader");
        let reached = |shape: &str, build: &str, owner: &str, member: &str| {
            let mut rows = ChangedRows::default();
            let key = [
                shape,
                build,
                member,
                "",
                owner,
                "src/other.rs",
                "0",
                "fixture",
                "Pick",
            ]
            .map(str::to_owned);
            rows.state_cells(
                TableName::PointerTraits,
                Key::Path(key.to_vec()),
                None,
                Some(Box::default()),
            );
            !replay.askers.of_rows(&rows, |_, _| None).is_empty()
        };
        // An unguarded call is read twice. In the test build only the
        // local crate changes, while dependencies use the normal build.
        assert!(reached("boxed::Box", "0", "fixture", "go"));
        assert!(reached("", "0", "fixture", "go"));
        assert!(reached("boxed::Box", "1", "fixture", "go"));
        assert!(reached("boxed::Box", "0", "dependency", "go"));
        assert!(!reached("boxed::Box", "1", "dependency", "go"));
        assert!(!reached("rc::Rc", "0", "fixture", "go"));
        assert!(!reached("boxed::Box", "0", "fixture", "other"));
    }

    #[test]
    fn a_glob_must_supply_a_visible_type_to_shadow_option() {
        for item in [
            "pub fn Option() {}",
            "struct Option<T>(T);",
            "mod inner { pub fn Option() {} } pub use self::inner::Option;",
        ] {
            let body = format!(
                "mod m {{ {item} }} use m::*; pub fn run(x: Option<K>) -> Option<()> {{ x?.go(); None }}"
            );
            assert_calls(&body, "x?.go()", "K/go");
        }
        let shadow = "mod m { pub struct Option<T>(T); } use m::*;
            pub fn run(x: Option<K>) { x?.go(); }";
        assert!(calls(shadow, "x?.go()").is_empty());
    }

    #[test]
    fn a_box_clones_only_with_a_cloneable_target() {
        let body = "impl K {pub fn clone(&self) {}}
             pub fn run(k: Box<K>, r: std::rc::Rc<K>) { k.clone(); r.clone(); }";
        assert_calls(body, "k.clone()", "K/clone");
        assert!(calls(body, "r.clone()").is_empty());
        let cloneable =
            format!("impl Clone for K {{fn clone(&self) -> Self {{ loop {{}} }} }} {body}");
        assert!(calls(&cloneable, "k.clone()").is_empty());
    }
}

#[test]
fn index_and_deref_calls_follow_the_place() {
    use super::rust_read_values::{ROOT, calls};
    let impls="impl J { fn edit(&mut self){} } impl std::ops::Index<usize> for K {type Output=J; fn index(&self,i:usize)->&J{&self.inner}}
 impl std::ops::IndexMut<usize> for K {fn index_mut(&mut self,i:usize)->&mut J{&mut self.inner}}
 impl std::ops::Deref for K {type Target=J;fn deref(&self)->&J{&self.inner}}";
    for (body, token, method) in [
        ("k[0].go();", "[", "K/index"),
        ("k[0].go();", "k[0].go()", "J/go"),
        ("k[0]=J;", "[", "K/index_mut"),
        ("let _=&mut k[0];", "[", "K/index_mut"),
        ("let _=& /* note */ mut k[0];", "[", "K/index_mut"),
        ("let _=& /* note */ k[0];", "[", "K/index"),
        ("k[0].edit();", "[", "K/index_mut"),
        ("let _=&*k;", "*", "K/deref"),
    ] {
        assert_eq!(
            calls(&format!("{impls} pub fn run(mut k:K){{{body}}}"), token),
            [format!("{ROOT}#{method}")],
            "{body}"
        );
    }
    assert!(calls("pub fn run(k:&K){let _=&*k;}", "*").is_empty());
}

#[test]
fn nested_operands_have_the_output_of_the_chosen_implementation() {
    use super::rust_read_values::{ROOT, TYPES, calls, header_taken};
    let ops = "impl std::ops::Add<u8> for K {type Output=J;fn add(self,r:u8)->J{J}}
impl std::ops::Add<u16> for K {type Output=K;fn add(self,r:u16)->K{self}}
impl std::ops::Neg for J {type Output=J;fn neg(self)->J{self}}";
    for (suffix, expected) in [("u8", "J"), ("u16", "K")] {
        let typed = format!("{TYPES}{ops} pub fn run(k:K,rhs:{suffix}){{let _=k+rhs;}}");
        assert_eq!(
            header_taken(&typed, "+"),
            Some(format!("impl std::ops::Add<{suffix}> for K"))
        );
        let commented = typed.replace("Add<", "Add /* before */ < /* rhs */ ");
        assert_eq!(
            header_taken(&commented, "+"),
            Some(format!(
                "impl std::ops::Add /* before */ < /* rhs */ {suffix}> for K"
            ))
        );
        let expression = format!("(k+1{suffix}).go()");
        let body = format!("{ops} pub fn run(k:K){{{expression};}}");
        assert_eq!(calls(&body, &expression), [format!("{ROOT}#{expected}/go")]);
        assert_eq!(
            header_taken(&format!("{TYPES}{body}"), "+"),
            Some(format!("impl std::ops::Add<{suffix}> for K"))
        );
    }
    for value in [
        "(k+1u8)",
        "(if c {j}else{J})",
        "(match c {true=>j,false=>J})",
        "x?",
    ] {
        let body =
            format!("{ops} pub fn run(k:K,j:J,x:Option<J>,c:bool)->Option<J>{{Some(-{value})}}");
        assert_eq!(calls(&body, "-"), [format!("{ROOT}#J/neg")], "{body}");
    }
    assert!(calls(&format!("{ops} pub fn run(k:K){{let _=k+1;}}"), "+").is_empty());
}

#[test]
fn rust_field_methods_take_the_head_of_the_annotation() {
    let source = r"
pub struct Item;
impl Item { pub fn len(&self) -> usize { 1 } }
pub struct Holder<T> {
    array: [Item; 4], other: [Item; 2], slice: &'static [Item], pair: (Item, u8),
    pointer: *const Item, callback: fn(Item) -> Item, generic: [T; 4],
    direct: Item, borrowed: &'static Item, grouped: (Item), boxed: Box<Item>,
}
impl<T> Holder<T> {
    pub fn run(&self) {
        self.array.len(); self.slice.len(); self.pair.len();
        self.pointer.len(); self.callback.len(); self.generic.len();
        self.direct.len(); self.borrowed.len(); self.grouped.len(); self.boxed.len();
        self.other.iter().for_each(|item| { item.len(); });
    }
}
pub enum State { Named { items: [Item; 2] } }
pub fn read(state: State) {
    let State::Named { items } = state;
    items.len();
}";
    let result = rust(source);
    for field in ["array", "slice", "pair", "pointer", "callback", "generic"] {
        let read = format!("self.{field}");
        assert_eq!(
            targets(&result, source, ReferenceRole::Read, &read),
            [format!("{ROOT}#Holder/{field}")]
        );
        assert!(
            call(&result, source, &format!("{read}.len()")).is_empty(),
            "{read}"
        );
    }
    assert!(call(&result, source, "items.len()").is_empty());
    for receiver in [
        "self.direct",
        "self.borrowed",
        "self.grouped",
        "self.boxed",
        "item",
    ] {
        assert_eq!(
            call(&result, source, &format!("{receiver}.len()")),
            [format!("{ROOT}#Item/len")],
            "{receiver}"
        );
    }
}

#[test]
fn rust_numbered_fields_select_the_declared_position() {
    for (first, second) in [("B", "C"), ("C", "B")] {
        let source = format!(
            r"
pub struct B;
pub struct C;
impl B {{ pub fn go(&self) {{}} }}
impl C {{ pub fn go(&self) {{}} }}
pub struct A({first}, &'static {second});
impl A {{
    pub fn first(&self) {{ self.0.go(); }}
    pub fn second(&self) {{ self.1.go(); }}
}}
pub struct Named {{ pair: ({first}, {second}) }}
pub fn run(a: A, named: Named) {{
    a.0.go(); a.1.go(); named.pair.0.go(); named.pair.1.go();
    a.2.go(); named.pair.go();
}}
"
        );
        let result = rust(&source);
        for receiver in ["self", "a", "named.pair"] {
            for (position, owner) in [first, second].into_iter().enumerate() {
                let site = format!("{receiver}.{position}.go()");
                assert_eq!(
                    call(&result, &source, &site),
                    [format!("{ROOT}#{owner}/go")],
                    "{site}"
                );
            }
        }
        assert!(call(&result, &source, "a.2.go()").is_empty());
        assert!(call(&result, &source, "named.pair.go()").is_empty());
    }
}

#[test]
fn rust_numbered_fields_keep_their_visibility_and_pointer_rules() {
    let source = r"
pub struct B;
impl B { pub fn go(&self) {} }
mod inner { pub struct Pair(pub Box<crate::B>, crate::B); }
pub fn run(a: inner::Pair) { a.0.go(); a.1.go(); }
";
    let result = rust(source);
    assert_eq!(call(&result, source, "a.0.go()"), [format!("{ROOT}#B/go")]);
    assert!(call(&result, source, "a.1.go()").is_empty());
}

#[test]
fn rust_numbered_fields_substitute_arguments_and_keep_visibility_across_comments() {
    for (argument, other) in [("A", "B"), ("B", "A")] {
        let source = format!(
            r"
pub struct A;
pub struct B;
impl A {{ pub fn go(&self) {{}} }}
impl B {{ pub fn go(&self) {{}} }}
mod inner {{
    pub struct Pair<T>(pub /* visible */ T, /* private */ T);
    pub struct Plain(pub /* comment */ crate::{other}, /* private */ crate::{other});
}}
fn run(p: inner::Pair<{argument}>, q: inner::Plain) {{
    p.0.go(); p.1.go(); q.0.go(); q.1.go();
}}
"
        );
        let result = rust(&source);
        assert_eq!(
            call(&result, &source, "p.0.go()"),
            [format!("{ROOT}#{argument}/go")]
        );
        assert_eq!(
            call(&result, &source, "q.0.go()"),
            [format!("{ROOT}#{other}/go")]
        );
        assert!(call(&result, &source, "p.1.go()").is_empty());
        assert!(call(&result, &source, "q.1.go()").is_empty());
        assert_eq!(
            result.omitted.get(&rift_protocol::read::EdgeKind::Calls),
            Some(&2)
        );
    }
}

#[test]
fn rust_local_trait_edges_share_the_implementation_owner() {
    use rift_protocol::read::EdgeKind;
    for (parameters, ty) in [
        ("", "Own"),
        ("", "(Own)"),
        ("", "[u8]"),
        ("", "[u8; 2]"),
        ("", "(u8, u8)"),
        ("", "()"),
        ("", "&str"),
        ("<T>", "&T"),
        ("<T: ?Sized>", "T"),
        ("<T: Clone>", "T"),
        ("", "str"),
        ("", "u32"),
        ("", "String"),
        ("<T>", "Vec<T>"),
        ("<T>", "Box<T>"),
        ("", "dyn std::fmt::Debug"),
        ("", "fn()"),
    ] {
        let source = format!(
            "pub struct Own; pub trait Say {{ fn say(&self) -> u8; }}
             fn leaf() -> u8 {{ 1 }}
             impl{parameters} Say for {ty} {{ fn say(&self) -> u8 {{ leaf() }} }}"
        );
        let result = rust(&source);
        let source_of_edge = |kind, to: &str| {
            result
                .occurrences
                .iter()
                .find(|row| row.edge_kind == Some(kind) && target(row) == to)
                .and_then(|row| row.edge_from.as_ref())
                .map(|address| address.as_str().to_owned())
        };
        let owner = source_of_edge(EdgeKind::Implements, &format!("{ROOT}#Say"))
            .unwrap_or_else(|| panic!("missing implementation for {ty}"));
        let method = format!("{owner}/say");
        assert_eq!(
            source_of_edge(EdgeKind::Contains, &method),
            Some(owner),
            "{ty}"
        );
        assert_eq!(
            source_of_edge(EdgeKind::Overrides, &format!("{ROOT}#Say/say")),
            Some(method),
            "{ty}"
        );
        assert_eq!(call(&result, &source, "leaf()"), [format!("{ROOT}#leaf")]);
        assert_eq!(result.omitted.get(&EdgeKind::Implements), None, "{ty}");
    }
}

#[test]
fn rust_primitive_implementations_can_name_a_foreign_trait_or_a_shadowing_type() {
    use rift_protocol::read::EdgeKind;
    let result = rust("impl std::fmt::Display for u32 {}");
    assert!(result.external.iter().any(|row| {
        row.edge_kind == Some(EdgeKind::Implements)
            && row.target.as_str() == "rift://symbol/rust/std/fmt#Display"
            && row
                .edge_from
                .as_ref()
                .is_some_and(|from| from.as_str() == format!("{ROOT}#u32"))
    }));
    let result = rust(
        "pub mod types { pub struct str; } use types::str; pub trait Say {} impl Say for str {}",
    );
    assert!(result.occurrences.iter().any(|row| {
        row.edge_kind == Some(EdgeKind::Implements)
            && target(row) == format!("{ROOT}#Say")
            && row
                .edge_from
                .as_ref()
                .is_some_and(|from| from.as_str() == format!("{ROOT}/types#str"))
    }));
}

#[test]
fn rust_standard_expression_macros_resolve_calls_and_field_reads() {
    let source = r#"
pub fn leaf() -> u8 { 1 }
pub struct P { pub x: u8 }
pub fn b(p: P) {
    assert_eq!(leaf(), p.x);
    println!("{}", leaf());
    let _ = vec![leaf()];
}
"#;
    let result = rust(source);
    assert_eq!(
        call(&result, source, "leaf()"),
        vec![format!("{ROOT}#leaf"); 3]
    );
    assert_eq!(
        targets(&result, source, ReferenceRole::Read, "p.x"),
        [format!("{ROOT}#P/x")]
    );
}

#[test]
fn rust_expression_macro_families_parse_their_expression_slots() {
    for invocation in [
        "assert!(leaf())",
        "assert_ne!(false, leaf())",
        "debug_assert!(leaf())",
        "debug_assert_eq!(leaf(), true)",
        "debug_assert_ne!(leaf(), false)",
        r#"format!("{}", leaf())"#,
        r#"print!("{}", leaf())"#,
        r#"eprint!("{}", leaf())"#,
        r#"eprintln!("{}", leaf())"#,
        r#"write!(out, "{}", leaf())"#,
        r#"writeln!(out, "{}", leaf())"#,
        r#"panic!("{}", leaf())"#,
        r#"todo!("{}", leaf())"#,
        r#"unreachable!("{}", leaf())"#,
        "matches!(leaf(), true)",
        "matches!(1, x if leaf())",
        "vec![leaf(); 2]",
        "dbg!(dbg!(leaf()))",
        r#"std::println!("{}", leaf())"#,
    ] {
        let source = format!("fn leaf() -> bool {{ true }} fn run() {{ let _ = {invocation}; }}");
        let result = rust(&source);
        assert_eq!(
            call(&result, &source, "leaf()"),
            [format!("{ROOT}#leaf")],
            "{invocation}"
        );
    }
}

#[test]
fn rust_opaque_macro_arguments_are_one_cut_per_nonempty_tree() {
    let source = r"
macro_rules! custom { ($($t:tt)*) => { 0 }; }
macro_rules! println { ($($t:tt)*) => { 0 }; }
fn leaf() {}
fn run() {
    let _ = custom!(leaf(), leaf());
    let _ = custom!();
    let _ = println!(leaf());
    let _ = unknown!(leaf());
    let _ = dbg!(leaf());
}
";
    let result = rust(source);
    assert_eq!(call(&result, source, "leaf()"), [format!("{ROOT}#leaf")]);
    assert_eq!(
        result
            .omitted
            .get(&rift_protocol::read::EdgeKind::References),
        Some(&3)
    );
    assert_eq!(
        result.omitted.get(&rift_protocol::read::EdgeKind::Calls),
        Some(&2)
    );
}

#[test]
fn rust_macro_arguments_obey_parent_file_shadowing() {
    let source = "pub fn leaf() {} pub fn run() { let _ = dbg!(leaf()); }";
    for (prefix, count) in [("", 1), ("macro_rules! dbg { ($e:expr) => { () }; }", 0)] {
        let root = format!("{prefix} mod child;");
        let result = resolution(
            "rust",
            &[("src/lib.rs", &root), ("src/child.rs", source)],
            &[MANIFEST],
        );
        assert_eq!(
            super::calls(&result, "src/child.rs")
                .filter(|edge| source_of(edge, source) == "leaf()")
                .count(),
            count,
            "{prefix}"
        );
    }
}

#[test]
fn rust_replaced_expression_macros_leave_opaque_arguments() {
    for source in [
        "fn leaf() {} fn run() { dbg!(leaf()); } use std::stringify as dbg;",
        "#![no_implicit_prelude] fn leaf() {} fn run() { dbg!(leaf()); }",
        "fn leaf() {} fn run() { install!(); dbg!(leaf()); }",
        "fn leaf() {} fn run() { other::dbg!(leaf()); }",
    ] {
        let result = rust(source);
        assert!(call(&result, source, "leaf()").is_empty(), "{source}");
        assert_eq!(
            result
                .omitted
                .get(&rift_protocol::read::EdgeKind::References),
            Some(&1),
            "{source}"
        );
    }
}

#[test]
fn rust_std_macro_qualifier_obeys_module_scope_and_raw_names() {
    for qualifier in ["std", "r#std"] {
        let source = format!(
            r"
mod inner {{
    mod {qualifier} {{ pub use ::std::stringify as dbg; }}
    fn hidden() {{}}
    fn run() {{ std::dbg!(hidden()); }}
}}
fn leaf() {{}}
fn run() {{ std::dbg!(leaf()); dbg!(leaf()); }}
"
        );
        let result = rust(&source);
        assert!(call(&result, &source, "hidden()").is_empty());
        assert_eq!(
            call(&result, &source, "leaf()"),
            vec![format!("{ROOT}#leaf"); 2]
        );
        assert_eq!(
            result
                .omitted
                .get(&rift_protocol::read::EdgeKind::References),
            Some(&1)
        );
    }
}

#[test]
fn rust_macro_definition_shadows_only_the_remaining_textual_scope() {
    let source = r"
fn leaf() {}
fn prior() { dbg!(leaf()); }
fn sibling() {
    { macro_rules! dbg { ($e:expr) => { () }; } dbg!(leaf()); }
    dbg!(leaf());
}
macro_rules! dbg { ($e:expr) => { () }; }
fn later() { dbg!(leaf()); }
";
    let result = rust(source);
    assert_eq!(
        call(&result, source, "leaf()"),
        vec![format!("{ROOT}#leaf"); 2]
    );
    assert_eq!(
        result
            .omitted
            .get(&rift_protocol::read::EdgeKind::References),
        Some(&2)
    );
    assert_eq!(call(&result, source, "dbg!(leaf())").len(), 2);
}

#[test]
fn rust_standard_statement_keeps_nested_and_subsequent_macro_targets() {
    let source = r#"
macro_rules! pick { () => { 1 }; }
fn run() { println!("{}", pick!()); let _ = pick!(); }
fn opaque() { install!(); let _ = pick!(); }
"#;
    let result = rust(source);
    assert_eq!(
        call(&result, source, "pick!()"),
        vec![format!("{ROOT}#pick"); 2]
    );
    assert_eq!(
        result.omitted.get(&rift_protocol::read::EdgeKind::Calls),
        Some(&3)
    );
}

#[test]
fn rust_matches_uses_the_complete_scrutinee_and_the_guard_payload() {
    let source = r"
struct B;
impl B { fn ready(&self) -> bool { true } }
struct C;
impl C { fn ready(&self) -> bool { false } }
enum E { V(B), W(C) }
fn pick<A, D>() -> bool { true }
fn run(e: E, b: C) {
    let _ = matches!(pick::<u8, u16>(), true);
    let _ = matches!(e, E::V(b) if b.ready());
    let _ = b.ready();
    let _ = stringify!(pick::<u8, u16>());
}
";
    let result = rust(source);
    assert_eq!(
        call(&result, source, "pick::<u8, u16>()"),
        [format!("{ROOT}#pick")]
    );
    let mut owners = call(&result, source, "b.ready()");
    owners.sort();
    assert_eq!(
        owners,
        [format!("{ROOT}#B/ready"), format!("{ROOT}#C/ready")]
    );
    assert_eq!(
        result
            .omitted
            .get(&rift_protocol::read::EdgeKind::References),
        Some(&1)
    );
}

#[test]
fn rust_format_args_requires_the_standard_macro() {
    let source = r#"
fn leaf() -> u8 { 1 }
fn show() { let _ = format_args!("{}", leaf()); }
macro_rules! format_args { ($($t:tt)*) => { () }; }
fn hidden() { let _ = format_args!("{}", leaf()); }
"#;
    let result = rust(source);
    assert_eq!(call(&result, source, "leaf()"), [format!("{ROOT}#leaf")]);
    assert_eq!(
        result
            .omitted
            .get(&rift_protocol::read::EdgeKind::References),
        Some(&1)
    );
}

#[test]
fn initializer_block_items_do_not_shadow_reexports() {
    for block in [
        "const _: () = { ITEMS };",
        "const N: u8 = { ITEMS 1 };",
        "static X: u8 = { ITEMS 1 };",
        "type A = [u8; { ITEMS 1 }];",
        "enum E { A = { ITEMS 1 } }",
    ] {
        let local = block.replace(
            "ITEMS",
            "pub fn leaf() {} pub struct Item; impl Item { pub fn read(&self) {} }",
        );
        let facade = format!("pub use crate::other::{{leaf, Item}}; {local}");
        let result = resolution(
            "rust",
            &[
                ("src/lib.rs", "pub mod other; pub mod facade; pub mod user;"),
                (
                    "src/other.rs",
                    "pub struct Item; impl Item { pub fn read(&self) {} } pub fn leaf() {}",
                ),
                ("src/facade.rs", &facade),
                (
                    "src/user.rs",
                    "use crate::facade::{leaf, Item}; pub fn run(x: &Item) { leaf(); x.read(); }",
                ),
            ],
            &[MANIFEST],
        );
        for suffix in ["other#leaf", "other#Item/read"] {
            assert!(
                result
                    .occurrences
                    .iter()
                    .any(|row| row.role == ReferenceRole::Call
                        && target(row) == format!("{ROOT}/{suffix}")),
                "{block}: {suffix}"
            );
        }
    }
}
