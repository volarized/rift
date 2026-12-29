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
        [format!("{ROOT}#Item/name")]
    );
    assert_eq!(
        called_declarations(&result, source, "<Item>::name()"),
        ["pub fn name() -> u8 { 1 }"]
    );
    // The trait cast selects the implementation of `Named`, not the inherent method.
    assert_eq!(
        call(&result, source, "<Item as Named>::name()"),
        [format!("{ROOT}#Item/name")]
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
fn rust_conditional_items_supply_no_macro_field_or_value_target() {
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
        [format!("{ROOT}#exported")]
    );
    assert_eq!(call(&result, source, "local!()"), [format!("{ROOT}#local")]);
    assert!(call(&result, source, "hidden!()").is_empty());
    assert_eq!(
        targets(&result, source, ReferenceRole::Read, "KNOWN"),
        [format!("{ROOT}#KNOWN")]
    );
    assert!(targets(&result, source, ReferenceRole::Read, "LIMIT").is_empty());
    // Only the active literal writes the field; the conditional function's literal does not.
    assert_eq!(
        targets(&result, source, ReferenceRole::Write, "x"),
        [format!("{ROOT}#Point/x")]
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
fn rust_extern_aliases_skip_conditional_and_crate_relative_calls() {
    let source = "extern crate std as platform;\n\
                  pub fn active() { platform::thread::yield_now(); crate::missing(); }\n\
                  #[cfg(unknown)] pub fn hidden() { platform::thread::park(); }\n";
    let result = rust(source);
    assert_eq!(
        external(&result, source, "platform::thread::yield_now()"),
        ["rift://symbol/rust/std/thread#yield_now"]
    );
    assert!(external(&result, source, "platform::thread::park()").is_empty());
    assert!(external(&result, source, "crate::missing()").is_empty());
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
        [format!("{ROOT}#Beacon")]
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
