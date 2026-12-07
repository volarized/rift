//! Authored value reads and statics from verified standard thread-local invocations.

use super::*;

const MANIFEST: &str = "[package]\nname='beacon'\nversion='1.0.0'\nedition='2024'\n";
const SOURCE: &str = "use std::thread_local;\nthread_local! {\n    pub(crate) static VALUE: std::cell::Cell<u8> =\n        const { std::cell::Cell::new(2) };\n}\npub fn read() -> u8 { VALUE.with(|value| value.get()) }\n";

fn analyze(source: &str, manifest: &str) -> PackagePublication {
    let package = fixture::identity();
    let owner = package.namespace().expect("package owner");
    let language = fixture::language(ShippedLanguage::Rust);
    let origin = fixture::origin(&package);
    let root = ProjectPath::new("src/lib.rs").expect("library path");
    let path = ProjectPath::new("Cargo.toml").expect("manifest path");
    let files = [PackageSource::new(&root, source)];
    let metadata = [PackageSource::new(&path, manifest)];
    let input = ExactPackageInput::new(
        &owner,
        &language,
        &origin,
        &files,
        ExactPackageLimits::new(2, 1 << 20),
    )
    .expect("bounded package")
    .with_framework_context(&metadata, &[])
    .expect("manifest")
    .with_library(&owner, metadata[0], files[0])
    .expect("selected Cargo library");
    PackageAnalyzer::analyze(input, 1)
        .expect("captured Rust package")
        .into_parts()
        .0
}

#[test]
fn package_rust_thread_local_static_has_exact_read_target() {
    let publication = analyze(SOURCE, MANIFEST);
    let declaration = publication
        .declarations
        .iter()
        .find(|row| row.source == "VALUE")
        .expect("authored thread-local static");
    let start = u64::try_from(SOURCE.find("VALUE:").expect("authored name")).expect("offset");
    assert_eq!(
        (declaration.range.start, declaration.range.end),
        (start, start + 5)
    );
    let read = publication
        .edges
        .iter()
        .find(|row| {
            row.kinds == [EdgeKind::Reads]
                && row.from.as_str().ends_with("#read")
                && row.to == declaration.symbol
        })
        .expect("read targets exact authored static");
    assert_eq!(
        read.to.as_str(),
        "rift://symbol/cargo/beacon/~/rust/beacon#VALUE"
    );
    let occurrence = read.occurrence.as_ref().expect("read occurrence");
    let start = u64::try_from(SOURCE.find("VALUE.with").expect("read")).expect("offset");
    assert_eq!(
        (occurrence.range.start, occurrence.range.end),
        (start, start + 5)
    );
    publication.validate_facts().expect("valid publication");
}

#[test]
fn package_rust_thread_local_statics_keep_names_kinds_and_visibility() {
    for prefix in [
        "",
        "use std::thread_local;",
        "#[macro_use] extern crate std;",
    ] {
        for path in ["thread_local", "std::thread_local", "::std::thread_local"] {
            let source = format!(
                "{prefix} {path}! {{ /// First.\n #[allow(dead_code)] pub(crate) static FIRST: u8 = const {{ 1 }}; pub static SECOND: u8 = 2; static THIRD: u8 = 3; }} pub fn read() -> u8 {{ FIRST + SECOND + THIRD }}"
            );
            let publication = analyze(&source, MANIFEST);
            for (name, visibility, public) in [
                ("FIRST", "pub(crate)", false),
                ("SECOND", "pub", true),
                ("THIRD", "private", false),
            ] {
                let declaration = publication
                    .declarations
                    .iter()
                    .find(|row| row.source == name)
                    .unwrap_or_else(|| panic!("{prefix} {path}: {name}"));
                let start =
                    u64::try_from(source.find(&format!("{name}:")).expect("name")).expect("offset");
                assert_eq!(
                    (declaration.range.start, declaration.range.end),
                    (
                        start,
                        start + u64::try_from(name.len()).expect("name length")
                    )
                );
                assert_eq!(
                    declaration.symbol.as_str(),
                    format!("rift://symbol/cargo/beacon/~/rust/beacon#{name}")
                );
                assert_eq!(declaration.public, public);
                let object = publication
                    .objects
                    .iter()
                    .find(|row| row.fqdn.as_ref() == Some(&declaration.symbol))
                    .expect("static object");
                assert_eq!(object.kind.0, "static");
                assert_eq!(object.visibility.as_deref(), Some(visibility));
                let read = publication
                    .edges
                    .iter()
                    .find(|row| {
                        row.kinds == [EdgeKind::Reads]
                            && row.from.as_str().ends_with("#read")
                            && row.to == declaration.symbol
                    })
                    .unwrap_or_else(|| panic!("{prefix} {path}: missing read of {name}"));
                let occurrence = read.occurrence.as_ref().expect("read occurrence");
                let start = u64::try_from(source.rfind(name).expect("read name")).expect("offset");
                assert_eq!(
                    (occurrence.range.start, occurrence.range.end),
                    (
                        start,
                        start + u64::try_from(name.len()).expect("name length")
                    ),
                    "{prefix} {path}: exact read of {name}"
                );
            }
            publication.validate_facts().expect("valid publication");
        }
    }
}

#[test]
fn package_rust_thread_local_refuses_unverified_bindings_and_arguments() {
    for (prefix, path, body, manifest) in [
        (
            "macro_rules! thread_local { ($($t:tt)*) => {}; }",
            "thread_local",
            "static VALUE: u8 = 1;",
            MANIFEST,
        ),
        (
            "use std::thread_local; macro_rules! thread_local { ($($t:tt)*) => {}; }",
            "thread_local",
            "static VALUE: u8 = 1;",
            MANIFEST,
        ),
        (
            "#![no_implicit_prelude]",
            "thread_local",
            "static VALUE: u8 = 1;",
            MANIFEST,
        ),
        (
            "use other::thread_local;",
            "thread_local",
            "static VALUE: u8 = 1;",
            MANIFEST,
        ),
        (
            "mod std { macro_rules! thread_local { ($($t:tt)*) => {}; } }",
            "std::thread_local",
            "static VALUE: u8 = 1;",
            MANIFEST,
        ),
        (
            "",
            "std::thread_local",
            "static VALUE: u8 = 1;",
            "[package]\nname='beacon'\nversion='1.0.0'\nedition='2024'\n[dependencies]\nstd='1'\n",
        ),
        (
            "",
            "thread_local",
            "static VALUE: u8 = 1; struct Hidden;",
            MANIFEST,
        ),
        (
            "",
            "thread_local",
            "static VALUE: u8 = 1; #[cfg(test)] static OTHER: u8 = 2;",
            MANIFEST,
        ),
        (
            "",
            "thread_local",
            "#[unknown] static VALUE: u8 = 1;",
            MANIFEST,
        ),
        (
            "",
            "thread_local",
            "#[cfg_attr(test, allow(dead_code))] static VALUE: u8 = 1;",
            MANIFEST,
        ),
        (
            "",
            "thread_local",
            "static VALUE: u8 = line!() as u8;",
            MANIFEST,
        ),
        ("", "thread_local", "static mut VALUE: u8 = 1;", MANIFEST),
        ("", "thread_local", "static VALUE: u8 = 1", MANIFEST),
        (
            "#![no_std] use std::thread_local;",
            "thread_local",
            "static VALUE: u8 = 1;",
            MANIFEST,
        ),
        (
            "#![no_std]",
            "std::thread_local",
            "static VALUE: u8 = 1;",
            MANIFEST,
        ),
        ("", "other", "static VALUE: u8 = 1;", MANIFEST),
    ] {
        let source = format!("{prefix} {path}! {{ {body} }} pub fn read() -> u8 {{ VALUE }}");
        let publication = analyze(&source, manifest);
        assert!(
            !publication
                .declarations
                .iter()
                .any(|row| row.source == "VALUE" || row.source == "OTHER"),
            "refused: {source}"
        );
        assert!(
            !publication
                .edges
                .iter()
                .any(|row| row.kinds == [EdgeKind::Reads] && row.to.as_str().ends_with("#VALUE")),
            "no invented target: {source}"
        );
    }
}

#[test]
fn package_rust_value_receivers_and_operands_have_exact_reads() {
    for declaration in [
        "static VALUE: i32 = 2;",
        "const VALUE: i32 = 2;",
        "thread_local! { static VALUE: i32 = 2; }",
    ] {
        for expression in [
            "VALUE.get()",
            "VALUE + 1",
            "1 + VALUE",
            "VALUE - 1",
            "1 - VALUE",
            "-VALUE",
            "crate::VALUE.get()",
            "1 + crate::VALUE",
            "-crate::VALUE",
        ] {
            let source = format!("{declaration} pub fn read() -> i32 {{ {expression} }}");
            let publication = analyze(&source, MANIFEST);
            let reads = publication
                .edges
                .iter()
                .filter(|row| {
                    row.kinds == [EdgeKind::Reads]
                        && row.to.as_str() == "rift://symbol/cargo/beacon/~/rust/beacon#VALUE"
                })
                .collect::<Vec<_>>();
            assert_eq!(reads.len(), 1, "{source}: exactly one read");
            let read = reads[0];
            assert_eq!(
                read.from.as_str(),
                "rift://symbol/cargo/beacon/~/rust/beacon#read"
            );
            assert_eq!(
                read.to.as_str(),
                "rift://symbol/cargo/beacon/~/rust/beacon#VALUE"
            );
            let occurrence = read.occurrence.as_ref().expect("read occurrence");
            let start = u64::try_from(source.rfind("VALUE").expect("read name")).expect("offset");
            assert_eq!(
                (occurrence.range.start, occurrence.range.end),
                (start, start + 5),
                "{source}"
            );
            publication.validate_facts().expect("valid publication");
        }
    }
}

#[test]
fn package_rust_value_receivers_and_operands_respect_local_shadowing() {
    for declaration in [
        "static VALUE: i32 = 2;",
        "const VALUE: i32 = 2;",
        "thread_local! { static VALUE: i32 = 2; }",
    ] {
        for expression in ["VALUE.get()", "VALUE + 1", "1 - VALUE", "-VALUE"] {
            for binding in ["let VALUE = 3;", "const VALUE: i32 = 3;"] {
                let source =
                    format!("{declaration} pub fn read() -> i32 {{ {binding} {expression} }}");
                let publication = analyze(&source, MANIFEST);
                // A plain name matching a constant is a pattern, including when
                // this particular initializer would make that pattern refutable.
                let expected = source
                    .match_indices("VALUE")
                    .skip(1)
                    .filter(|_| declaration.starts_with("const ") && binding.starts_with("let "))
                    .map(|(start, _)| {
                        let start = u64::try_from(start).expect("offset");
                        (
                            "rift://symbol/cargo/beacon/~/rust/beacon#read",
                            start,
                            start + 5,
                        )
                    })
                    .collect::<Vec<_>>();
                assert_eq!(value_reads(&publication), expected, "{source}");
                publication.validate_facts().expect("valid publication");
            }
        }
    }
}

const VALUE_URI: &str = "rift://symbol/cargo/beacon/~/rust/beacon#VALUE";

const VALUE_DECLARATIONS: [&str; 3] = [
    "static VALUE: i32 = 2;",
    "const VALUE: i32 = 2;",
    "thread_local! { static VALUE: i32 = 2; }",
];

/// Reads of `VALUE` as `(from, start, end)`.
fn value_reads(publication: &PackagePublication) -> Vec<(&str, u64, u64)> {
    publication
        .edges
        .iter()
        .filter(|row| row.kinds == [EdgeKind::Reads] && row.to.as_str() == VALUE_URI)
        .map(|row| {
            let occurrence = row.occurrence.as_ref().expect("read occurrence");
            (
                row.from.as_str(),
                occurrence.range.start,
                occurrence.range.end,
            )
        })
        .collect()
}

#[test]
fn package_rust_value_reads_cover_every_expression_position() {
    let read = "rift://symbol/cargo/beacon/~/rust/beacon#read";
    let item = "rift://symbol/cargo/beacon/~/rust/beacon#B";
    let variant = "rift://symbol/cargo/beacon/~/rust/beacon#E/A";
    let cases = [
        ("pub fn read() -> i32 { VALUE[0] }", read),
        (
            "pub fn read() -> i32 { let mut x = 0; x += VALUE; x }",
            read,
        ),
        ("pub fn read() -> i32 { let mut x = 0; x = VALUE; x }", read),
        ("pub fn read() -> i32 { (VALUE) }", read),
        ("pub fn read() -> i32 { -(VALUE) }", read),
        ("pub fn read() -> i32 { *&VALUE }", read),
        ("pub fn read() -> i64 { VALUE as i64 }", read),
        ("pub fn read() -> [i32; 1] { [0; VALUE] }", read),
        ("pub fn read() -> [i32; 1] { [VALUE] }", read),
        ("pub fn read() -> (i32, i32) { (1, VALUE) }", read),
        ("pub fn read() -> i32 { match VALUE { _ => 0 } }", read),
        ("pub fn read() -> i32 { match 0 { _ => VALUE } }", read),
        (
            "pub fn read() -> i32 { match 0 { _ if VALUE => 0, _ => 1 } }",
            read,
        ),
        ("pub fn read() -> i32 { if VALUE { 0 } else { 1 } }", read),
        ("pub fn read() { while VALUE {} }", read),
        ("pub fn read() { for _ in VALUE {} }", read),
        ("pub fn read() { if let 2 = VALUE {} }", read),
        ("pub fn read() { let _ = 0..VALUE; }", read),
        ("pub fn read() -> i32 { (|| VALUE)() }", read),
        ("pub fn read() -> i32 { loop { break VALUE; } }", read),
        ("pub fn read() -> i32 { return VALUE; }", read),
        ("pub fn read() -> i32 { VALUE? }", read),
        ("pub async fn read() -> i32 { VALUE.await }", read),
        (
            "pub struct S { a: i32 } pub fn read() -> S { S { a: VALUE } }",
            read,
        ),
        (
            "pub struct S { a: i32 } pub fn read() -> S { S { ..VALUE } }",
            read,
        ),
        (
            "pub struct S { VALUE: i32 } pub fn read() -> S { S { VALUE } }",
            read,
        ),
        ("pub const B: i32 = VALUE;", item),
        ("pub static B: i32 = VALUE;", item),
        ("pub const B: [u8; VALUE] = [0; 2];", item),
        ("pub enum E { A = VALUE }", variant),
    ];
    for declaration in VALUE_DECLARATIONS {
        for (usage, from) in cases {
            let source = format!("{declaration} {usage}");
            let publication = analyze(&source, MANIFEST);
            let start = u64::try_from(source.rfind("VALUE").expect("read name")).expect("offset");
            assert_eq!(
                value_reads(&publication),
                [(from, start, start + 5)],
                "{source}"
            );
            publication.validate_facts().expect("valid publication");
        }
    }
}

#[test]
fn package_rust_value_assignment_target_is_not_read() {
    let source = "static mut VALUE: i32 = 2; pub fn write() { unsafe { VALUE = 1; } }";
    let publication = analyze(source, MANIFEST);
    assert_eq!(value_reads(&publication), []);
    publication.validate_facts().expect("valid publication");
    let source = "static mut VALUE: i32 = 2; pub fn write() { unsafe { VALUE += 1; } }";
    let publication = analyze(source, MANIFEST);
    let start = u64::try_from(source.rfind("VALUE").expect("read name")).expect("offset");
    assert_eq!(
        value_reads(&publication),
        [(
            "rift://symbol/cargo/beacon/~/rust/beacon#write",
            start,
            start + 5
        )]
    );
    publication.validate_facts().expect("valid publication");
}

#[test]
fn package_rust_value_reads_in_every_position_respect_local_shadowing() {
    for declaration in VALUE_DECLARATIONS {
        for expression in [
            "VALUE[0]",
            "{ let mut x = 0; x += VALUE; x }",
            "(VALUE)",
            "*&VALUE",
            "VALUE as i32",
            "[0; VALUE][0]",
            "match VALUE { _ => 0 }",
        ] {
            for binding in ["let VALUE = 3;", "const VALUE: i32 = 3;"] {
                let source =
                    format!("{declaration} pub fn read() -> i32 {{ {binding} {expression} }}");
                let publication = analyze(&source, MANIFEST);
                // A plain name matching a constant is a pattern, including when
                // this particular initializer would make that pattern refutable.
                let expected = source
                    .match_indices("VALUE")
                    .skip(1)
                    .filter(|_| declaration.starts_with("const ") && binding.starts_with("let "))
                    .map(|(start, _)| {
                        let start = u64::try_from(start).expect("offset");
                        (
                            "rift://symbol/cargo/beacon/~/rust/beacon#read",
                            start,
                            start + 5,
                        )
                    })
                    .collect::<Vec<_>>();
                assert_eq!(value_reads(&publication), expected, "{source}");
                publication.validate_facts().expect("valid publication");
            }
            let source = format!("{declaration} pub fn read(VALUE: i32) -> i32 {{ {expression} }}");
            let publication = analyze(&source, MANIFEST);
            assert_eq!(value_reads(&publication), [], "{source}");
            publication.validate_facts().expect("valid publication");
        }
    }
}
