//! The declarations that method calls reach through the value a receiver or a local has.

use std::fmt::Write as _;

use super::{
    parse_sources, resolution, resolution_from_parsed, resolve_unshared, source_of, target,
};
use rift_core::ReferenceRole;

const MANIFEST: (&str, &str) = (
    "Cargo.toml",
    "[package]\nname='fixture'\nversion='0.1.0'\nedition='2021'\n",
);
pub(super) const ROOT: &str = "rift://symbol/rust/fixture";

/// The type every value of these fixtures has, beside one with a method of the same name.
pub(super) const TYPES: &str = "pub struct K { pub inner: J }\n\
                     impl K { pub fn go(&self) {} pub fn next(&self) -> K { loop {} } }\n\
                     pub struct J;\n\
                     impl J { pub fn go(&self) {} }\n\
                     pub struct E;\n";

/// The targets of the calls `source` writes as `site`, in the file at `path`.
pub(super) fn calls_in(sources: &[(&str, &str)], path: &str, site: &str) -> Vec<String> {
    let source = sources
        .iter()
        .find(|(candidate, _)| *candidate == path)
        .expect("fixture file")
        .1;
    resolution("rust", sources, &[MANIFEST])
        .occurrences
        .iter()
        .filter(|occurrence| {
            occurrence.role == ReferenceRole::Call
                && occurrence.binding.unit().key().as_str() == path
                && source_of(occurrence, source) == site
        })
        .map(|occurrence| target(occurrence).to_owned())
        .collect()
}

/// The targets of the calls written as `site` in a library of [`TYPES`] and `body`.
pub(super) fn calls(body: &str, site: &str) -> Vec<String> {
    let source = format!("{TYPES}{body}");
    calls_in(&[("src/lib.rs", &source)], "src/lib.rs", site)
}

pub(super) fn assert_calls(body: &str, site: &str, member: &str) {
    assert_eq!(calls(body, site), [format!("{ROOT}#{member}")], "{body}");
}

#[test]
fn a_local_has_the_owner_of_the_value_it_borrows_or_wraps() {
    for value in [
        "&k",
        "&mut k",
        "&&k",
        "(k)",
        "&(k)",
        "(&(k))",
        "{ k }",
        "{ let other = k; other }",
        "{ let k = k; k }",
        "unsafe { k }",
        "&K { inner: J }",
        "{ K { inner: J } }",
        "&k.next()",
    ] {
        let body = format!("pub fn run(mut k: K) {{ let a = {value}; a.go(); }}");
        assert_calls(&body, "a.go()", "K/go");
    }
    for value in ["&k.inner", "(k.inner)", "(&k).inner", "{ let k = J; k }"] {
        let body = format!("pub fn run(k: K) {{ let a = {value}; a.go(); }}");
        assert_calls(&body, "a.go()", "J/go");
    }
}

#[test]
fn a_method_call_reads_the_receiver_inside_parentheses_and_blocks() {
    for receiver in [
        "(k)",
        "(&k)",
        "(&mut k)",
        "((k))",
        "(k.next())",
        "(K { inner: J })",
        "({ k })",
        "(k).next()",
        "(k).next().next()",
    ] {
        let site = format!("{receiver}.go()");
        let body = format!("pub fn run(mut k: K) {{ {site}; }}");
        assert_calls(&body, &site, "K/go");
    }
    assert_calls(
        "pub fn run(k: K) { let _ = { k }.go(); }",
        "{ k }.go()",
        "K/go",
    );
    assert_calls(
        "pub fn run(k: K) { (&k.inner).go(); }",
        "(&k.inner).go()",
        "J/go",
    );
}

#[test]
fn a_value_nothing_is_read_from_leaves_the_call_without_a_target() {
    for value in [
        "&raw const k",
        "{ k; }",
        "{ #[cfg(any())] k }",
        "'found: { if c { break 'found k; } k }",
        "k as K",
        "[k]",
        "|| k",
    ] {
        let body = format!("pub fn run(k: K, c: bool) {{ let a = {value}; a.go(); }}");
        assert!(calls(&body, "a.go()").is_empty(), "{value}");
    }
}

#[test]
fn an_if_or_match_has_the_owner_all_its_branches_have() {
    for value in [
        "if c { k } else { k.next() }",
        "if c { &k } else if d { &other } else { &k }",
        "if c { let made = k.next(); made } else { k }",
        "if c { k } else { return }",
        "if c { k } else { return; }",
        "match c { true => k, false => K { inner: J } }",
        "match c { true => k, false => return }",
        "match c { true if d => k, true => { k } _ => if d { k } else { other } }",
        "(if c { k } else { other })",
    ] {
        let body =
            format!("pub fn run(k: K, other: K, c: bool, d: bool) {{ let a = {value}; a.go(); }}");
        assert_calls(&body, "a.go()", "K/go");
    }
    let receiver = "(if c { k } else { other }).go()";
    let body = format!("pub fn run(k: K, other: K, c: bool) {{ {receiver}; }}");
    assert_calls(&body, receiver, "K/go");
    for value in [
        // The branches do not agree, or one has a value nothing is read from.
        "if c { k } else { j }",
        "if c { k } else { made!() }",
        "match c { true => k, false => j }",
        "if c { k }",
        "if c { return } else { return }",
    ] {
        let body = format!("pub fn run(k: K, j: J, c: bool) {{ let a = {value}; a.go(); }}");
        assert!(calls(&body, "a.go()").is_empty(), "{value}");
    }
}

#[test]
fn borrows_of_a_value_choose_the_method_for_its_references() {
    for (value, taken) in [
        ("self", "impl Read for K"),
        ("(self)", "impl Read for K"),
        ("&self", "impl Read for &K"),
        ("(&self)", "impl Read for &K"),
    ] {
        let source = format!(
            "pub struct K;\n\
             pub trait Read {{ fn read(&self); }}\n\
             impl Read for K {{ fn read(&self) {{}} }}\n\
             impl Read for &K {{ fn read(&self) {{}} }}\n\
             pub trait Run {{ fn run(self); }}\n\
             impl Run for &K {{ fn run(self) {{ let a = {value}; a.read(); }} }}\n"
        );
        let result = resolution("rust", &[("src/lib.rs", &source)], &[MANIFEST]);
        let mut read = result.occurrences.iter().filter(|occurrence| {
            occurrence.role == ReferenceRole::Call && source_of(occurrence, &source) == "a.read()"
        });
        let binding = read.next().and_then(|call| call.target_binding.as_ref());
        let start = binding.expect("the method the call takes").range().start();
        let start = usize::try_from(start).expect("fixture offset");
        let header = source[..start]
            .rsplit('\n')
            .next()
            .expect("its implementation");
        assert_eq!(header, format!("{taken} {{ "), "{value}");
        assert!(read.next().is_none(), "{value}");
    }
}

#[test]
fn a_match_has_the_owner_of_its_branches_however_many_these_are() {
    let mut arms = String::new();
    for at in 0..70 {
        write!(arms, "{at} => k, ").expect("write to a string");
    }
    for (last, owners) in [("other", 1), ("j", 0)] {
        let value = format!("match c {{ {arms} _ => {last} }}");
        let body =
            format!("pub fn run(k: K, other: K, j: J, c: u8) {{ let a = {value}; a.go(); }}");
        assert_eq!(calls(&body, "a.go()").len(), owners, "{last}");
    }
}

/// The line before the method that the call written as `site` takes in `source`: the header
/// of its implementation.
pub(super) fn header_taken(source: &str, site: &str) -> Option<String> {
    let result = resolution("rust", &[("src/lib.rs", source)], &[MANIFEST]);
    let mut calls = result.occurrences.iter().filter(|occurrence| {
        occurrence.role == ReferenceRole::Call && source_of(occurrence, source) == site
    });
    let binding = calls.next()?.target_binding.as_ref()?;
    assert!(calls.next().is_none(), "one method");
    let start = usize::try_from(binding.range().start()).expect("fixture offset");
    let header = source[..start].rsplit('\n').next()?;
    Some(header.split('{').next()?.trim_end().to_owned())
}

/// A type and a reference to it that both have a method `read`, which takes `receiver`.
fn read_by_both(receiver: &str) -> String {
    format!(
        "#[derive(Clone)] pub struct K;\n\
         pub trait Read {{ fn read({receiver}); }}\n\
         impl Read for K {{ fn read({receiver}) {{}} }}\n\
         impl Read for &K {{ fn read({receiver}) {{}} }}\n\
         pub struct S {{ own: K, lent: &'static K }}\n\
         fn made() -> K {{ K }}\n\
         fn lend() -> &'static K {{ &K }}\n"
    )
}

#[test]
fn a_value_takes_the_method_of_its_type_or_of_a_reference_to_it() {
    let types = read_by_both("self");
    for (value, taken) in [
        ("k", Some("impl Read for K")),
        ("(k)", Some("impl Read for K")),
        ("K", Some("impl Read for K")),
        ("made()", Some("impl Read for K")),
        ("s.own", Some("impl Read for K")),
        ("k.clone()", Some("impl Read for K")),
        ("&k", Some("impl Read for &K")),
        ("(&k)", Some("impl Read for &K")),
        ("{ &k }", Some("impl Read for &K")),
        ("&&k", Some("impl Read for &K")),
        ("&made()", Some("impl Read for &K")),
        ("lent", Some("impl Read for &K")),
        ("lend()", Some("impl Read for &K")),
        ("s.lent", Some("impl Read for &K")),
        // The branches are not compared for the references they have.
        ("if c { &k } else { lent }", None),
    ] {
        let source = format!(
            "{types}pub fn run(k: K, lent: &K, s: S, c: bool) {{ let a = {value}; a.read(); }}\n"
        );
        assert_eq!(
            header_taken(&source, "a.read()").as_deref(),
            taken,
            "{value}"
        );
    }
    let source = format!("{types}pub fn run(k: K) {{ (&k).read(); }}\n");
    let taken = header_taken(&source, "(&k).read()");
    assert_eq!(taken.as_deref(), Some("impl Read for &K"));
}

#[test]
fn a_further_trait_of_a_reference_leaves_its_methods_as_they_are() {
    let types = read_by_both("self");
    let source = format!(
        "{types}pub trait Write {{ fn write(self); }}\n\
         impl Write for &K {{ fn write(self) {{}} }}\n\
         pub fn run(k: K) {{ (&k).read(); }}\n"
    );
    let taken = header_taken(&source, "(&k).read()");
    assert_eq!(taken.as_deref(), Some("impl Read for &K"));
}

#[test]
fn inherent_methods_precede_all_trait_candidates_for_references() {
    let taken = |modules: usize, site: &str| {
        let mut body = String::new();
        for at in 0..modules {
            write!(body, "mod m{at} {{ pub trait Mark {{ fn go(self); }} impl Mark for &crate::K {{ fn go(self) {{}} }} }} use m{at}::Mark as _;").expect("write");
        }
        let body = format!("{body} pub fn run(k: K) {{ k.go(); (&k).go(); }}");
        calls(&body, site)
    };
    // K's inherent method takes &K before any of the imported traits at that form.
    for modules in [64, 65] {
        for site in ["k.go()", "(&k).go()"] {
            assert_eq!(taken(modules, site), [format!("{ROOT}#K/go")]);
        }
    }
}

#[test]
fn a_method_that_borrows_its_receiver_is_that_of_the_type_for_a_reference_too() {
    let types = read_by_both("&self");
    for value in ["k", "&k", "lent", "lend()", "s.lent"] {
        let source =
            format!("{types}pub fn run(k: K, lent: &K, s: S) {{ let a = {value}; a.read(); }}\n");
        let taken = header_taken(&source, "a.read()");
        assert_eq!(taken.as_deref(), Some("impl Read for K"), "{value}");
    }
}

#[test]
fn an_implementation_added_for_a_reference_asks_again_for_the_values_of_the_type() {
    let library = "mod other; pub struct K; pub trait Read { fn read(self); }\n\
                   impl Read for K { fn read(self) {} } pub fn run(k: K) { (&k).read(); }";
    let sources = |other| [("src/lib.rs", library), ("src/other.rs", other)];
    let [first, second] = after_an_edit(
        &sources("use crate::{K, Read};"),
        &sources("use crate::{K, Read}; impl Read for &K { fn read(self) {} }"),
        "(&k).read()",
    );
    assert_eq!(first, [format!("{ROOT}#K/read")]);
    assert_eq!(second.len(), 1);
    assert_ne!(first, second);
}

#[test]
fn a_question_mark_takes_the_first_argument_of_a_standard_result_or_option() {
    for (written, value) in [
        ("fn g() -> Result<K, E> { loop {} }", "g()?"),
        ("fn g() -> Option<K> { loop {} }", "g()?"),
        ("fn g() -> Option<&'static K> { loop {} }", "g()?"),
        ("fn g() -> std::result::Result<K, E> { loop {} }", "g()?"),
        ("fn g() -> std::io::Result<K> { loop {} }", "g()?"),
        ("use std::io; fn g() -> io::Result<K> { loop {} }", "g()?"),
        (
            "use std::io::Result; fn g() -> Result<K> { loop {} }",
            "g()?",
        ),
        ("fn g() -> Result<Option<K>, E> { loop {} }", "g()??"),
        ("fn g() -> Result<K, E> { loop {} }", "&g()?"),
        ("fn g() -> Result<K, E> { loop {} }", "(g())?"),
        ("fn g() -> Result<K, E> { loop {} }", "{ let r = g(); r? }"),
        (
            "impl J { fn g(&self) -> Result<K, E> { loop {} } }",
            "J.g()?",
        ),
        (
            "impl K { fn g() -> Result<Self, E> { loop {} } }",
            "K::g()?",
        ),
        ("fn g() -> Result<K, E> { loop {} }", "g()?.next()"),
    ] {
        let body =
            format!("{written} pub fn run() -> Option<()> {{ let a = {value}; a.go(); None }}");
        assert_calls(&body, "a.go()", "K/go");
    }
    let body = "fn g() -> Option<K> { None } pub fn run() -> Option<()> { g()?.go(); None }";
    assert_calls(body, "g()?.go()", "K/go");
    let body = "pub fn run(r: Option<K>) -> Option<()> { r?.go(); None }";
    assert_calls(body, "r?.go()", "K/go");
    let body = "fn g() -> Option<K> { None } pub fn run() -> Option<()> { g()?.inner.go(); None }";
    assert_calls(body, "g()?.inner.go()", "J/go");
}

#[test]
fn a_question_mark_reads_through_the_aliases_of_the_package() {
    // The try operator yields the box, whose dereference exposes K's methods.
    assert_calls(
        "fn g() -> Option<Box<K>> { loop {} } pub fn run() -> Option<()> { g()?.go(); None }",
        "g()?.go()",
        "K/go",
    );
    for written in [
        "type Result<T> = std::result::Result<T, E>; fn g() -> Result<K> { loop {} }",
        "type Result<T, F = E> = std::result::Result<T, F>; fn g() -> Result<K> { loop {} }",
        "type Swapped<F, T> = Result<T, F>; fn g() -> Swapped<J, K> { loop {} }",
        "type Made<T = K> = Option<T>; fn g() -> Made { loop {} }",
        "type Made = Option<K>; fn g() -> Made { loop {} }",
        "type Inner<T> = Option<T>; type Outer<F, T> = Inner<T>; fn g() -> Outer<J, K> { loop {} }",
        "type Inner<T> = Result<K, T>; type Outer<K> = Inner<K>; fn g() -> Outer<J> { loop {} }",
        "mod error { pub type Result<T> = std::result::Result<T, super::E>; }\n\
         use error::Result; fn g() -> Result<K> { loop {} }",
    ] {
        let body = format!("{written} pub fn run() -> Option<()> {{ g()?.go(); None }}");
        assert_calls(&body, "g()?.go()", "K/go");
    }
}

#[test]
fn a_question_mark_after_a_type_of_unknown_origin_gives_no_target() {
    for written in [
        "use elsewhere::Result; fn g() -> Result<K> { loop {} }",
        "use elsewhere::*; fn g() -> Result<K> { loop {} }",
        "use std::ops::ControlFlow; fn g() -> ControlFlow<K, J> { loop {} }",
        "fn g<K>() -> Option<K> { loop {} }",
        "type Turn<T> = Turn<T>; fn g() -> Turn<K> { loop {} }",
    ] {
        let body = format!("{written} pub fn run() -> Option<()> {{ g()?.go(); None }}");
        assert!(calls(&body, "g()?.go()").is_empty(), "{written}");
    }
}

#[test]
fn repeated_alias_parameters_and_long_local_chains_reach_the_same_type() {
    // Each alias uses the one before it twice, so the steps double with every line.
    let doubled = |count: usize| {
        let mut aliases = "type A0<T> = T;".to_owned();
        for at in 1..=count {
            let before = at - 1;
            write!(aliases, "type A{at}<T> = A{before}<A{before}<T>>;").expect("write");
        }
        let body = format!("{aliases} pub fn run(k: A{count}<K>) {{ k.go(); }}");
        calls(&body, "k.go()")
    };
    // Every alias ultimately returns its parameter, including both uses of A0.
    for count in [4, 24] {
        assert_eq!(doubled(count), [format!("{ROOT}#K/go")]);
    }
    let chained = |count: usize| {
        let mut locals = "let k0 = r;".to_owned();
        for at in 1..=count {
            write!(locals, "let k{at} = k{};", at - 1).expect("write");
        }
        let body =
            format!("pub fn run(r: Option<K>) -> Option<()> {{ {locals} k{count}?.go(); None }}");
        calls(&body, &format!("k{count}?.go()"))
    };
    // Each binding still holds the original Option<K>, so ? produces K.
    for count in [900, 1100] {
        assert_eq!(chained(count), [format!("{ROOT}#K/go")]);
    }
}

/// Resolves `before`, then `after` with what the first pass retained, and requires the answer
/// a pass without it gives. Returns the targets of the calls written as `site` in `src/lib.rs`
/// before and after.
pub(super) fn after_an_edit(
    before: &[(&str, &str)],
    after: &[(&str, &str)],
    site: &str,
) -> [Vec<String>; 2] {
    let mut previous: Option<std::sync::Arc<super::super::StaticReplay>> = None;
    [before, after].map(|sources| {
        let parsed = parse_sources(sources);
        let held = previous.clone();
        let mut warm = resolution_from_parsed(
            "rust",
            sources,
            &[MANIFEST],
            &parsed,
            &|graph, documents, namespace| {
                super::super::resolve_reusing(graph, documents, &[], namespace, held.as_deref())
            },
        );
        previous = warm.replay.take();
        let cold = resolution_from_parsed("rust", sources, &[MANIFEST], &parsed, &resolve_unshared);
        assert_eq!(format!("{warm:?}"), format!("{cold:?}"));
        calls_in(sources, "src/lib.rs", site)
    })
}

#[test]
fn an_edit_of_the_returned_type_alone_asks_again_for_the_value_behind_a_question_mark() {
    let library =
        format!("{TYPES}mod made; use made::g; pub fn run() -> Option<()> {{ g()?.go(); None }}");
    let made = |alias: &str| format!("type Made = {alias}; pub fn g() -> Made {{ loop {{}} }}");
    let (before, after) = (made("Option<crate::K>"), made("Option<crate::J>"));
    let sources = |made| [("src/lib.rs", library.as_str()), ("src/made.rs", made)];
    let [first, second] = after_an_edit(
        &sources(before.as_str()),
        &sources(after.as_str()),
        "g()?.go()",
    );
    assert_eq!(first, [format!("{ROOT}#K/go")]);
    assert_eq!(second, [format!("{ROOT}#J/go")]);
}

#[test]
fn a_value_written_with_an_alias_has_the_members_of_the_type_behind_it() {
    for (body, site) in [
        ("type A = K; pub fn run(k: A) { k.go(); }", "k.go()"),
        ("type A = K; pub fn run(k: &A) { k.go(); }", "k.go()"),
        (
            "type A = &'static K; pub fn run(k: A) { k.go(); }",
            "k.go()",
        ),
        (
            "type A = B; type B = K; pub fn run(k: A) { k.go(); }",
            "k.go()",
        ),
        (
            "type A = K; pub fn g() -> A { loop {} } pub fn run() { g().go(); }",
            "g().go()",
        ),
        (
            "type A = K; pub struct S { k: A } pub fn run(s: S) { s.k.go(); }",
            "s.k.go()",
        ),
        (
            "type A = K; pub fn run() { let k = A { inner: J }; k.go(); }",
            "k.go()",
        ),
        ("type A = K; pub fn run(k: &K) { A::go(k); }", "A::go(k)"),
        (
            "type A = K; fn g() -> Option<A> { None } pub fn run() -> Option<()> { g()?.go(); None }",
            "g()?.go()",
        ),
        (
            "mod own { pub type A = super::K; } use own::A; pub fn run(k: A) { k.go(); }",
            "k.go()",
        ),
    ] {
        assert_calls(body, site, "K/go");
    }
    let body = "type A = K; pub fn run(k: A) { k.inner.go(); }";
    assert_calls(body, "k.inner.go()", "J/go");
}

#[test]
fn an_alias_without_a_known_type_behind_it_gives_no_target() {
    assert_calls(
        "type A = Box<K>; pub fn run(k: A) { k.go(); }",
        "k.go()",
        "K/go",
    );
    for body in [
        "type A = A; pub fn run(k: A) { k.go(); }",
        "type A = B; type B = A; pub fn run(k: A) { k.go(); }",
        "type A<T> = T; pub fn run<T>(k: A<T>) { k.go(); }",
        "type A<T> = B<T>; type B<T> = A<T>; pub fn run(k: A<K>) { k.go(); }",
        "type A<K> = K; pub struct S<T> { k: A<T> } pub fn run(s: S<K>) { let k = s.k; k.go(); }",
    ] {
        assert!(calls(body, "k.go()").is_empty(), "{body}");
    }
}

#[test]
fn the_type_behind_an_alias_supplies_the_arguments_that_choose_an_implementation() {
    let types = "pub struct Pair<A, B>(A, B);\n\
                 impl Pair<u8, u16> { pub fn get(&self) -> u8 { 1 } }\n\
                 impl Pair<u16, u8> { pub fn get(&self) -> u8 { 2 } }\n\
                 type Low = Pair<u8, u16>;\n\
                 type Swapped<A, B> = Pair<B, A>;\n\
                 type Twice<A, B> = Swapped<B, A>;\n\
                 type Filled<B, A = u8> = Pair<A, B>;\n";
    let taken = |parameter: &str| {
        let source = format!("{types}pub fn run(k: {parameter}) {{ k.get(); }}");
        let result = resolution("rust", &[("src/lib.rs", &source)], &[MANIFEST]);
        let calls = result.occurrences.iter().filter(|occurrence| {
            occurrence.role == ReferenceRole::Call && source_of(occurrence, &source) == "k.get()"
        });
        calls
            .map(|call| {
                let range = call.target_binding.as_ref().expect("a declaration").range();
                let start = usize::try_from(range.start()).expect("fixture start");
                let end = usize::try_from(range.end()).expect("fixture end");
                source[start..end].to_owned()
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(taken("Low"), ["pub fn get(&self) -> u8 { 1 }"]);
    assert_eq!(taken("Pair<u16, u8>"), ["pub fn get(&self) -> u8 { 2 }"]);
    // The arguments are those of the alias, in another order than the type takes them.
    assert_eq!(taken("Swapped<u8, u16>"), ["pub fn get(&self) -> u8 { 2 }"]);
    assert_eq!(taken("Swapped<u16, u8>"), ["pub fn get(&self) -> u8 { 1 }"]);
    assert_eq!(taken("Twice<u8, u16>"), ["pub fn get(&self) -> u8 { 1 }"]);
    assert_eq!(taken("Filled<u16>"), ["pub fn get(&self) -> u8 { 1 }"]);
}

#[test]
fn a_parameter_of_an_alias_is_the_argument_the_alias_is_used_with() {
    for (body, site) in [
        ("type A<T> = T; pub fn run(k: A<K>) { k.go(); }", "k.go()"),
        (
            "type A<T> = &'static T; pub fn run(k: A<K>) { k.go(); }",
            "k.go()",
        ),
        (
            "type A<T> = T; pub fn run(k: A<A<K>>) { k.go(); }",
            "k.go()",
        ),
        (
            "type A<T, U> = U; type B<T> = A<T, K>; pub fn run(k: B<J>) { k.go(); }",
            "k.go()",
        ),
        ("type A<T = K> = T; pub fn run(k: A) { k.go(); }", "k.go()"),
        (
            "type A<T, U = T> = U; pub fn run(k: A<K>) { k.go(); }",
            "k.go()",
        ),
        (
            "type A<T> = T; fn g() -> A<K> { loop {} } pub fn run() { g().go(); }",
            "g().go()",
        ),
        (
            "type A<T> = T; pub struct S { k: A<K> } pub fn run(s: S) { s.k.go(); }",
            "s.k.go()",
        ),
        (
            "type A<T> = Option<B<T>>; type B<T> = T; fn g() -> A<K> { None }\n\
             pub fn run() -> Option<()> { g()?.go(); None }",
            "g()?.go()",
        ),
    ] {
        assert_calls(body, site, "K/go");
    }
}

#[test]
fn a_long_chain_of_aliases_and_locals_is_followed_to_its_end() {
    let mut aliases = "type A0 = K;".to_owned();
    let mut locals = "let k0 = k;".to_owned();
    for at in 1..=70 {
        let before = at - 1;
        write!(aliases, "type A{at} = A{before};").expect("write to a string");
        write!(locals, "let k{at} = k{before};").expect("write to a string");
    }
    let body = format!("{aliases} pub fn run(k: A70) {{ {locals} k70.go(); }}");
    assert_calls(&body, "k70.go()", "K/go");
    let locals = locals.replace("let k0 = k;", "let k0 = r;");
    let body = format!("pub fn run(r: Option<K>) -> Option<()> {{ {locals} k70?.go(); None }}");
    assert_calls(&body, "k70?.go()", "K/go");
}

#[test]
fn an_edit_of_an_alias_alone_asks_again_for_the_values_written_with_it() {
    let library = format!("{TYPES}mod own; use own::A; pub fn run(k: A) {{ k.go(); }}");
    let sources = |own| [("src/lib.rs", library.as_str()), ("src/own.rs", own)];
    let [first, second] = after_an_edit(
        &sources("pub type A = crate::K;"),
        &sources("pub type A = crate::J;"),
        "k.go()",
    );
    assert_eq!(first, [format!("{ROOT}#K/go")]);
    assert_eq!(second, [format!("{ROOT}#J/go")]);
}

#[test]
fn a_reference_method_requires_its_trait_in_the_callers_module() {
    let source = "pub struct K;\nimpl K { pub fn go(&mut self) {} }
        mod other { pub trait Read { fn go(self); } impl Read for &crate::K { fn go(self) {} } }
        pub fn run(mut k: K) { k.go(); (k).go(); let a = k; a.go(); }";
    for site in ["k.go()", "(k).go()", "a.go()"] {
        assert_eq!(
            header_taken(source, site).as_deref(),
            Some("impl K"),
            "{site}"
        );
    }
}

#[test]
fn the_trait_an_implementation_is_of_is_in_scope_inside_it() {
    let source = "pub struct K;\npub struct J { k: K }\nmod t { pub trait Read { fn go(&self); fn run(&self); } }\n\
        impl t::Read for K { fn go(&self) {} fn run(&self) { self.go(); } }\n\
        impl t::Read for J { fn go(&self) {} fn run(&self) { self.k.go(); } }\n\
        impl J { pub fn out(k: &K) { k.go(); } }\n";
    for site in ["self.go()", "self.k.go()"] {
        let taken = header_taken(source, site);
        assert_eq!(taken.as_deref(), Some("impl t::Read for K"), "{site}");
    }
    assert!(header_taken(source, "k.go()").is_none());
}

#[test]
fn a_long_chain_of_locals_keeps_the_original_reference() {
    let mut source = "pub struct K;\npub trait Read { fn read(self); }\n\
        impl Read for K { fn read(self) {} }\nimpl Read for &K { fn read(self) {} }\n\
        pub fn run(k: &K) { let a0 = k;"
        .to_owned();
    for at in 1..1026 {
        write!(source, "let a{at} = a{};", at - 1).expect("write");
    }
    source.push_str("a1025.read(); }");
    // Every local copies the original &K.
    assert_eq!(
        header_taken(&source, "a1025.read()").as_deref(),
        Some("impl Read for &K")
    );
}

#[test]
fn a_long_chain_of_methods_uses_the_reference_each_call_returns() {
    let mut source = "pub struct K;\npub trait Read { fn read(self) -> &'static K; }\n\
        impl Read for K { fn read(self) -> &'static K { &K } }\n\
        impl Read for &K { fn read(self) -> &'static K { &K } }\n\
        pub fn run(k: &K) { let a0 = k;"
        .to_owned();
    for at in 1..=100 {
        write!(source, "let a{at} = a{}.read();", at - 1).expect("write");
    }
    source.push_str("}\n");
    // Both implementations return &K, so the next receiver is always borrowed.
    for at in [31, 32, 99] {
        let found = header_taken(&source, &format!("a{at}.read()"));
        assert_eq!(found.as_deref(), Some("impl Read for &K"), "a{at}");
    }
}

#[test]
fn a_type_behind_an_unread_glob_import_can_be_the_one_a_call_is_written_with() {
    let globs = "use one::*;\nuse two::*;";
    for value in ["u8", "K"] {
        let trait_method = format!("impl Go for P<{value}>");
        for (imports, other, taken) in [
            ("", "String", Some(trait_method.as_str())),
            (globs, "Held", None),
        ] {
            let source = format!(
                "{imports}\npub struct K;\npub struct P<T>(T);\npub trait Go {{ fn go(&self); }}\n\
                 impl P<{other}> {{ pub fn go(&self) {{}} }}\n{trait_method} {{ fn go(&self) {{}} }}\n\
                 pub fn run(p: P<{value}>) {{ p.go(); }}\n"
            );
            assert_eq!(
                header_taken(&source, "p.go()").as_deref(),
                taken,
                "{source}"
            );
        }
    }
}

#[test]
fn a_call_takes_the_one_method_of_a_type_whose_arguments_are_not_compared() {
    for (types, value, site) in [
        (
            "pub struct P<T>(T);\nimpl<T> P<T> { pub fn go(&mut self) {} pub fn run(&mut self) { self.go(); } }",
            "",
            "self.go()",
        ),
        (
            "pub struct P<T>(T);\nimpl<T> P<T> { pub fn go(&self) {} }",
            "pub fn run<T>(p: P<T>) { p.go(); }",
            "p.go()",
        ),
        (
            "pub struct P<A, B = u8>(A, B);\nimpl<A, B> P<A, B> { pub fn go(&self) {} }",
            "pub fn run(p: P<u16>) { p.go(); }",
            "p.go()",
        ),
        (
            "pub struct P<const N: usize>;\nimpl<const N: usize> P<N> { pub fn go(&self) {} }",
            "pub fn run(p: P<4>) { p.go(); }",
            "p.go()",
        ),
    ] {
        let header = types
            .split('\n')
            .nth(1)
            .and_then(|line| line.split(" {").next());
        let source = format!("{types}\n{value}\n");
        assert_eq!(header_taken(&source, site).as_deref(), header, "{source}");
    }
}

#[test]
fn arguments_that_are_not_compared_leave_a_competing_trait_method_without_a_choice() {
    for (parameters, header, value) in [
        ("A, B = u8", "impl<A, B> P<A, B>", "P<u8>"),
        ("const N: usize", "impl<const N: usize> P<N>", "P<4>"),
    ] {
        // The glob import could give the name of the constant parameter.
        let source = format!(
            "use std::fmt::*;\npub struct P<{parameters}>;\npub trait Go {{ fn go(&self); }}\n\
             {header} {{ pub fn go(&self) {{}} }}\nimpl Go for {value} {{ fn go(&self) {{}} }}\n\
             pub fn run(p: {value}) {{ p.go(); }}\n"
        );
        assert!(header_taken(&source, "p.go()").is_none(), "{source}");
    }
}

#[test]
fn a_value_with_unread_references_takes_the_only_method_of_its_type() {
    let source = "pub struct K;\nimpl K { pub fn go(self) {} }\n\
        pub fn run(c: bool, k: K, l: K) { let a = if c { k } else { l }; a.go(); }\n";
    assert_eq!(header_taken(source, "a.go()").as_deref(), Some("impl K"));
}

/// The header of the implementation in `library` whose method the call `k.go()` in another
/// file takes.
fn header_taken_by(library: &str, caller: &str) -> Option<String> {
    let names = "#[cfg(feature = \"wide\")] pub use crate::Read;\npub fn other() {}\n";
    let sources = [
        ("src/lib.rs", library),
        ("src/names.rs", names),
        ("src/run.rs", caller),
    ];
    let result = resolution("rust", &sources, &[MANIFEST]);
    let mut calls = result.occurrences.iter().filter(|occurrence| {
        occurrence.role == ReferenceRole::Call
            && occurrence.binding.unit().key().as_str() == "src/run.rs"
            && source_of(occurrence, caller) == "k.go()"
    });
    let binding = calls.next()?.target_binding.as_ref()?;
    assert!(calls.next().is_none(), "one method");
    let start = usize::try_from(binding.range().start()).expect("fixture offset");
    let header = library[..start].rsplit('\n').next()?;
    Some(header.split('{').next()?.trim_end().to_owned())
}

#[test]
fn a_trait_whose_scope_is_not_read_decides_only_where_its_method_competes() {
    let library = |methods: &str| {
        format!(
            "pub mod names;\npub mod run;\npub struct K;\n\
             pub trait Read {{ fn go(self); }}\n{methods}\n"
        )
    };
    let caller = |import: &str, value: &str| {
        format!("{import}\nuse crate::K;\npub fn run(k: {value}) {{ k.go(); }}\n")
    };
    let glob = "use crate::names::*;";
    let inherent = library("impl K { pub fn go(self) {} }\nimpl Read for &K { fn go(self) {} }");
    for (value, taken) in [("K", Some("impl K")), ("&K", None)] {
        let found = header_taken_by(&inherent, &caller(glob, value));
        assert_eq!(found.as_deref(), taken, "{value}");
    }
    let only = library("impl Read for K { fn go(self) {} }");
    for import in [glob, "#[cfg(feature = \"wide\")] use crate::Read;"] {
        let found = header_taken_by(&only, &caller(import, "K"));
        assert_eq!(found.as_deref(), Some("impl Read for K"), "{import}");
    }
}

#[test]
fn unrelated_reference_owners_do_not_use_the_methods_limit() {
    let mut source = "pub struct K;\npub trait Read { fn read(self); }\n\
        impl Read for K { fn read(self) {} }\nimpl Read for &K { fn read(self) {} }\n"
        .to_owned();
    for at in 0..65 {
        write!(
            source,
            "mod m{at} {{ pub trait Mark {{}} impl Mark for &crate::K {{}} }}"
        )
        .expect("write");
    }
    source.push_str("pub fn run(k: &K) { k.read(); }");
    assert_eq!(
        header_taken(&source, "k.read()").as_deref(),
        Some("impl Read for &K")
    );
}

#[test]
fn compound_alias_arguments_are_refused_until_their_parameters_are_substituted() {
    let source = "pub struct P<T>(T); impl P<Option<u8>> { pub fn go(&self) {} }
        impl P<Option<u16>> { pub fn go(&self) {} } type A<T> = P<Option<T>>;
        pub fn run(k: A<u8>) { k.go(); }";
    assert!(header_taken(source, "k.go()").is_none());
}

#[test]
fn a_function_copied_to_a_local_keeps_its_call_target() {
    for value in ["free", "crate::free", "{ free }", "(free)"] {
        let body =
            format!("pub fn free() {{}} pub fn run() {{ let f = {value}; let g = f; g(); }}");
        assert_calls(&body, "g()", "free");
    }
    let body = "mod other { pub fn free() {} } use other::free as renamed;\n\
                pub fn run() { let f = renamed; f(); }";
    assert_eq!(calls(body, "f()"), [format!("{ROOT}/other#free")]);
}

#[test]
fn a_reassigned_or_unknown_function_value_has_no_call_target() {
    for body in [
        "pub fn run() { let mut f = free; f = other; f(); }",
        "pub fn run() { let mut f = free; f(); f = other; }",
        "pub fn run(c: bool) { let f = if c { free } else { other }; f(); }",
        "pub fn run(f: fn()) { f(); }",
        "pub fn run() { let mut f: fn() = free; let r = &mut f; *r = other; f(); }",
        "pub fn run() { let mut /* retained */ f: fn() = free; let r = &mut f; *r = other; f(); }",
    ] {
        let body = format!("pub fn free() {{}} pub fn other() {{}} {body}");
        assert!(calls(&body, "f()").is_empty(), "{body}");
    }
}

#[test]
fn an_import_changed_in_another_file_reaches_copied_function_callers() {
    let library = "mod other; pub fn run() { let f = other::selected; f(); }";
    let sources = |other| [("src/lib.rs", library), ("src/other.rs", other)];
    let [first, second] = after_an_edit(
        &sources("pub fn first() {} pub fn second() {} pub use first as selected;"),
        &sources("pub fn first() {} pub fn second() {} pub use second as selected;"),
        "f()",
    );
    assert_eq!(first, [format!("{ROOT}/other#first")]);
    assert_eq!(second, [format!("{ROOT}/other#second")]);
}

#[test]
fn a_concrete_type_calls_its_traits_default() {
    let body = "pub trait Go { fn dflt(&self) {} } impl Go for K {}\n\
                pub fn run(k: K, lent: &K) { k.dflt(); lent.dflt(); }";
    for site in ["k.dflt()", "lent.dflt()"] {
        assert_calls(body, site, "Go/dflt");
    }
    let body = "pub trait Go { fn dflt(&self) {} }\n\
                impl Go for K { fn dflt(&self) {} }\n\
                pub fn run(k: K) { k.dflt(); }";
    assert_calls(body, "k.dflt()", "K/dflt");
}

#[test]
fn defaults_compete_with_inherent_methods_and_visible_traits() {
    for (definitions, expected) in [
        ("impl K { pub fn dflt(&self) {} }", Some("K/dflt")),
        (
            "pub trait Other { fn dflt(&self) {} } impl Other for K {}",
            None,
        ),
        (
            "mod other { pub trait Other { fn dflt(&self) {} } impl Other for crate::K {} }",
            Some("Go/dflt"),
        ),
    ] {
        let body = format!(
            "pub trait Go {{ fn dflt(&self) {{}} }} impl Go for K {{}}\n\
                            {definitions} pub fn run(k: K) {{ k.dflt(); }}"
        );
        let expected = expected.map(|member| format!("{ROOT}#{member}"));
        assert_eq!(
            calls(&body, "k.dflt()"),
            expected.into_iter().collect::<Vec<_>>()
        );
    }
}

#[test]
fn an_implementation_added_in_another_file_reaches_default_callers() {
    let library = "mod other; pub struct K; pub trait Go { fn dflt(&self) {} }\n\
                   pub fn run(k: K) { k.dflt(); }";
    let sources = |other| [("src/lib.rs", library), ("src/other.rs", other)];
    let [first, second] = after_an_edit(
        &sources("use crate::{K, Go};"),
        &sources("use crate::{K, Go}; impl Go for K {}"),
        "k.dflt()",
    );
    assert!(first.is_empty());
    assert_eq!(second, [format!("{ROOT}#Go/dflt")]);
}

#[test]
fn a_default_in_an_unknown_configuration_stays_a_candidate() {
    let source = "pub struct K;
        pub trait Certain { fn go(&self) {} } impl Certain for K {}
        pub trait Maybe { fn go(&self) {} }
        #[cfg(feature = \"wide\")] impl Maybe for K {}
        pub fn run(k: K) { k.go(); }";
    assert!(header_taken(source, "k.go()").is_none());
}

#[test]
fn deep_type_arguments_select_the_method_with_the_same_leaf() {
    let nested = |leaf: &str| format!("{}{leaf}{}", "Wrap<".repeat(72), ">".repeat(72));
    let yes = nested("u8");
    let no = nested("u16");
    let source = format!(
        "pub struct Wrap<T>(T); pub struct Pick<T>(T);
impl Pick<{no}> {{ pub fn select(&self) {{}} }}
impl Pick<{yes}> {{ pub fn select(&self) {{}} }}
pub fn run(value: Pick<{yes}>) {{ value.select(); }}"
    );
    assert_eq!(
        header_taken(&source, "value.select()"),
        Some(format!("impl Pick<{yes}>"))
    );
}
