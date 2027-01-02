//! The methods that operators call.

use super::rust_read_values::{ROOT, TYPES, after_an_edit, calls, header_taken};

/// An implementation for `K` of `name`, whose method has the `signature`.
fn implemented(name: &str, signature: &str) -> String {
    format!("impl {name} for K {{ type Output = K; fn {signature} {{ loop {{}} }} }}\n")
}

#[test]
fn an_operator_calls_the_method_of_its_trait() {
    for (name, method, token) in [
        ("Add", "add", "+"),
        ("Sub", "sub", "-"),
        ("Mul", "mul", "*"),
        ("Div", "div", "/"),
        ("Rem", "rem", "%"),
        ("BitAnd", "bitand", "&"),
        ("BitOr", "bitor", "|"),
        ("BitXor", "bitxor", "^"),
        ("Shl", "shl", "<<"),
        ("Shr", "shr", ">>"),
    ] {
        let signature = format!("{method}(self, right: K) -> K");
        let body = implemented(&format!("std::ops::{name}"), &signature);
        let body = format!("{body} pub fn run(left: K, right: K) -> K {{ left {token} right }}");
        assert_eq!(
            calls(&body, token),
            [format!("{ROOT}#K/{method}")],
            "{name}"
        );
        let body = format!(
            "impl core::ops::{name}Assign for K {{ fn {method}_assign(&mut self, right: K) {{}} }}\n\
             pub fn run(mut left: K, right: K) {{ left {token}= right; }}"
        );
        let expected = format!("{ROOT}#K/{method}_assign");
        assert_eq!(calls(&body, &format!("{token}=")), [expected], "{name}");
    }
    for (name, method, token) in [("Neg", "neg", "-"), ("Not", "not", "!")] {
        let body = implemented(
            &format!("std::ops::{name}"),
            &format!("{method}(self) -> K"),
        );
        let body = format!("{body} pub fn run(only: K) -> K {{ {token}only }}");
        assert_eq!(
            calls(&body, token),
            [format!("{ROOT}#K/{method}")],
            "{name}"
        );
    }
}

#[test]
fn a_comparison_calls_only_a_method_its_implementation_writes() {
    let compared = |token: &str| {
        let body = format!(
            "impl PartialEq for K {{ fn eq(&self, other: &K) -> bool {{ true }} }}\n\
             impl PartialOrd for K {{\n\
             fn partial_cmp(&self, other: &K) -> Option<std::cmp::Ordering> {{ None }}\n\
             fn lt(&self, other: &K) -> bool {{ true }} }}\n\
             pub fn run(left: K, right: K) -> bool {{ left {token} right }}"
        );
        calls(&body, token)
    };
    assert_eq!(compared("=="), [format!("{ROOT}#K/eq")]);
    assert_eq!(compared("<"), [format!("{ROOT}#K/lt")]);
    for token in ["!=", ">", "<=", ">="] {
        assert!(compared(token).is_empty(), "{token}");
    }
}

#[test]
fn an_operand_has_the_type_its_value_is_read_with() {
    let add = "use std::ops::Add; impl Add for K { type Output = K; fn add(self, r: K) -> K { r } }\n\
               pub struct S { k: K } fn made() -> K { loop {} } type Alias = K;\n";
    for expression in [
        "k + made()",
        "made() + k",
        "(k) + k",
        "s.k + k",
        "*lent + k",
        "named + k",
        "{ let local = k; local } + k",
    ] {
        let body = format!(
            "{add} pub fn run(k: K, s: S, lent: &K, named: Alias) -> Option<K> \
             {{ Some({expression}) }}"
        );
        assert_eq!(calls(&body, "+"), [format!("{ROOT}#K/add")], "{expression}");
    }
}

/// Implementations of `Add` for `K` and `&K`, one in a line.
const SUMS: &str = "impl std::ops::Add for K { type Output = K; fn add(self, r: K) -> K { r } }\n\
                    impl std::ops::Add<&K> for K { type Output = K; fn add(self, r: &K) -> K { self } }\n\
                    impl std::ops::Add<J> for K { type Output = K; fn add(self, r: J) -> K { self } }\n\
                    impl std::ops::Add<f32> for K { type Output = K; fn add(self, r: f32) -> K { self } }\n\
                    impl std::ops::Add for &K { type Output = K; fn add(self, r: &K) -> K { loop {} } }\n";

#[test]
fn the_types_of_both_operands_choose_the_implementation() {
    for (expression, header) in [
        ("k + k", Some("impl std::ops::Add for K")),
        ("k + lent", Some("impl std::ops::Add<&K> for K")),
        ("k + &k", Some("impl std::ops::Add<&K> for K")),
        ("k + *lent", Some("impl std::ops::Add for K")),
        ("k + j", Some("impl std::ops::Add<J> for K")),
        ("k + 1.5", Some("impl std::ops::Add<f32> for K")),
        ("lent + lent", Some("impl std::ops::Add for &K")),
        ("&k + &k", Some("impl std::ops::Add for &K")),
        ("k + elsewhere::made()", None),
        ("k + number", Some("impl std::ops::Add<f32> for K")),
        ("&mut k + &k", None),
    ] {
        let source = format!(
            "{TYPES}{SUMS}pub fn run(mut k: K, lent: &K, j: J, number: f32) {{ {expression}; }}\n"
        );
        let taken = header_taken(&source, "+");
        assert_eq!(taken.as_deref(), header, "{expression}");
    }
}

#[test]
fn an_operator_of_another_type_or_trait_has_no_target() {
    let add = "{ type Output = K; fn add(self, r: K) -> K { r } }";
    for body in [
        // The value is a box, which has no such operator.
        format!("impl std::ops::Add for K {add} pub fn run(k: Box<K>, r: K) {{ k + r; }}"),
        format!("impl std::ops::Add for K {add} pub fn run(k: K) {{ 1 + k; }}"),
        format!("impl std::ops::Add for K {add} pub fn run(k: K) {{ k + 1; }}"),
        format!("pub trait Add {{}} impl Add for K {add} pub fn run(k: K, r: K) {{ k + r; }}"),
        "impl K { fn add(self, r: K) -> K { r } } pub fn run(k: K, r: K) { k + r; }".to_owned(),
        "pub fn run(k: u8, r: u8) { k + r; }".to_owned(),
    ] {
        assert!(calls(&body, "+").is_empty(), "{body}");
    }
}

#[test]
fn a_derived_implementation_takes_the_type_itself_and_has_no_target() {
    let source = |right: &str| {
        format!(
            "#[derive(Debug, PartialEq)]\npub struct P;\npub struct Q;\n\
             impl PartialEq<Q> for P {{ fn eq(&self, other: &Q) -> bool {{ true }} }}\n\
             pub fn run(p: P, q: Q, r: P) -> bool {{ p == {right} }}\n"
        )
    };
    let header = "impl PartialEq<Q> for P";
    assert_eq!(header_taken(&source("q"), "==").as_deref(), Some(header));
    assert_eq!(header_taken(&source("r"), "=="), None);
    assert_eq!(header_taken(&source("elsewhere::made()"), "=="), None);
}

#[test]
fn a_derive_added_to_a_type_asks_again_for_its_operators() {
    let library = "mod other; use other::P;\n\
                   pub fn run(p: P) -> bool { p == elsewhere::made() }";
    let sources = |attribute: &str| {
        format!(
            "#[derive({attribute})] pub struct P;\n\
             impl PartialEq<str> for P {{ fn eq(&self, other: &str) -> bool {{ true }} }}"
        )
    };
    let (plain, derived) = (sources("Debug"), sources("Debug, PartialEq"));
    let [first, second] = after_an_edit(
        &[("src/lib.rs", library), ("src/other.rs", &plain)],
        &[("src/lib.rs", library), ("src/other.rs", &derived)],
        "==",
    );
    assert_eq!(first, [format!("{ROOT}/other#P/eq")]);
    assert!(second.is_empty());
}

#[test]
fn the_left_instantiation_is_checked_before_the_right_operand() {
    let source = "use std::ops::Add; pub struct P<T>(pub T); pub struct Q;
        impl Add<Q> for P<u8> { type Output = (); fn add(self, _: Q) {} }
        impl<T> Add<T> for P<u16> { type Output = (); fn add(self, _: T) {} }
        pub fn run(left: P<u16>, right: Q) { left + right; }";
    let result = super::resolution(
        "rust",
        &[("src/lib.rs", source)],
        &[(
            "Cargo.toml",
            "[package]\nname='fixture'\nversion='0.1.0'\nedition='2021'\n",
        )],
    );
    let found = result
        .occurrences
        .iter()
        .filter(|row| {
            row.role == rift_core::ReferenceRole::Call && super::source_of(row, source) == "+"
        })
        .collect::<Vec<_>>();
    assert_eq!(found.len(), 1);
    let binding = found[0].target_binding.as_ref().expect("implementation");
    assert!(
        binding.range().start() > source.find("impl<T>").expect("generic implementation") as u64
    );
}

#[test]
fn an_operator_in_generic_code_takes_the_one_implementation_of_the_type() {
    let source = "pub struct P<T>(pub T);
        impl<T> std::ops::Add for P<T> { type Output = P<T>; fn add(self, r: P<T>) -> P<T> { r } }
        pub fn run<T>(left: P<T>, right: P<T>) { left + right; }
";
    let taken = header_taken(source, "+");
    assert_eq!(
        taken.as_deref(),
        Some("        impl<T> std::ops::Add for P<T>")
    );
}

#[test]
fn an_unsuffixed_left_operand_uses_the_right_type_to_select_the_impl() {
    let source = "pub struct V; pub struct W;
impl core::ops::Mul<V> for u16 { type Output = V; fn mul(self, v: V) -> V { v } }
impl core::ops::Mul<W> for i32 { type Output = W; fn mul(self, v: W) -> W { v } }
impl core::ops::Mul<V> for f32 { type Output = V; fn mul(self, v: V) -> V { v } }";
    for (lhs, rhs, header) in [
        ("2", "v", "impl core::ops::Mul<V> for u16"),
        ("0x2e", "v", "impl core::ops::Mul<V> for u16"),
        ("2", "w", "impl core::ops::Mul<W> for i32"),
        ("2.0", "v", "impl core::ops::Mul<V> for f32"),
        ("2u16", "v", "impl core::ops::Mul<V> for u16"),
    ] {
        let run = format!("{source}\npub fn run(v: V, w: W) {{ let _ = {lhs} * {rhs}; }}");
        assert_eq!(
            header_taken(&run, "*").as_deref(),
            Some(header),
            "{lhs} * {rhs}"
        );
    }
    let second =
        "impl core::ops::Mul<V> for u64 { type Output = V; fn mul(self, v: V) -> V { v } }";
    let ambiguous = format!("{source}\n{second}\npub fn run(v: V) {{ let _ = 2 * v; }}");
    assert_eq!(header_taken(&ambiguous, "*"), None);
}

#[test]
fn signed_exponents_keep_the_float_suffix_for_operator_lookup() {
    let source = "pub struct K;
impl core::ops::Add<f32> for K { type Output = K; fn add(self, _: f32) -> K { self } }
impl core::ops::Add<u8> for K { type Output = K; fn add(self, _: u8) -> K { self } }";
    for literal in ["1e-3f32", "1.5E+2_f32"] {
        let body = format!("{source}\npub fn run(k: K) {{ let _ = k + {literal}; }}");
        assert_eq!(
            header_taken(&body, "+").as_deref(),
            Some("impl core::ops::Add<f32> for K")
        );
    }
}

#[test]
fn right_operand_arguments_select_the_numeric_implementation() {
    let small = "pub struct V<T>(T);
impl core::ops::Mul<V<u8>> for u16 { type Output = (); fn mul(self, _: V<u8>) {} }";
    let both = format!(
        "{small}\nimpl core::ops::Mul<V<u16>> for i32 {{ type Output = (); fn mul(self, _: V<u16>) {{}} }}"
    );
    for (types, lhs, expected) in [
        (
            both.as_str(),
            "2",
            Some("impl core::ops::Mul<V<u16>> for i32"),
        ),
        (small, "2", None),
        (both.as_str(), "2u16", None),
    ] {
        let source = format!("{types}\npub fn run(v: V<u16>) {{ {lhs} * v; }}");
        assert_eq!(header_taken(&source, "*").as_deref(), expected, "{source}");
    }
}
