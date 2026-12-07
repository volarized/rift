//! Physical Rust let bindings and reads kept in their lexical scopes.

use rift_core::ProjectPath;
use rift_protocol::configuration::PackageConfiguration;
use rift_protocol::index::{PackageAnalysisWarning, PackagePublication, PackageSymbol};
use rift_protocol::read::{EdgeKind, SymbolKind};
use rift_syntax::ShippedLanguage;

use super::fixture;
use crate::{ExactPackageInput, ExactPackageLimits, PackageAnalyzer, PackageSource};

const ROOT: &str = "rift://symbol/cargo/beacon/~/rust/beacon";

fn analyze(source: &str) -> PackagePublication {
    analyze_with_limits(source, ExactPackageLimits::new(2, 1 << 20))
}

fn analyze_with_limits(source: &str, limits: ExactPackageLimits) -> PackagePublication {
    let package = fixture::identity();
    let owner = package.namespace().expect("package owner");
    let language = fixture::language(ShippedLanguage::Rust);
    let origin = fixture::origin(&package);
    let root = ProjectPath::new("src/lib.rs").expect("library path");
    let manifest = ProjectPath::new("Cargo.toml").expect("manifest path");
    let files = [PackageSource::new(&root, source)];
    let metadata = [PackageSource::new(
        &manifest,
        "[package]\nname='beacon'\nversion='1.0.0'\n",
    )];
    let input = ExactPackageInput::new(&owner, &language, &origin, &files, limits)
        .expect("bounded package input")
        .with_framework_context(&metadata, &[])
        .expect("captured Cargo manifest");
    PackageAnalyzer::analyze(input, 1)
        .expect("admitted Rust package")
        .into_parts()
        .0
}

fn position(source: &str, text: &str) -> u64 {
    u64::try_from(source.find(text).expect("source token")).expect("source offset")
}

fn declaration_at<'publication>(
    publication: &'publication PackagePublication,
    source: &str,
    text: &str,
) -> &'publication PackageSymbol {
    let start = position(source, text);
    publication
        .declarations
        .iter()
        .find(|declaration| declaration.range.start == start)
        .expect("physical declaration")
}

#[test]
fn package_rust_non_constant_import_names_publish_exact_locals_and_reads() {
    for (definition, name) in [
        ("pub fn helper() {}", "helper"),
        ("pub mod config {}", "config"),
        ("pub struct record { pub value: u8 }", "record"),
        ("pub struct tuple(pub u8);", "tuple"),
        ("pub type alias = u8;", "alias"),
        (
            "pub enum Choice { wrapped(u8) } pub use Choice::wrapped;",
            "wrapped",
        ),
    ] {
        let source = format!(
            "mod values {{ {definition} }} use values::{name}; pub fn choose() -> u8 {{ let {name} = 1; {name} + 1 }}"
        );
        let result = analyze(&source);
        let start = position(&source, &format!("{name} = 1"));
        let width = u64::try_from(name.len()).expect("name width");
        let declarations = result
            .declarations
            .iter()
            .filter(|row| row.symbol.as_str().contains("#choose/"))
            .map(|row| (row.range.start, row.range.end, row.source.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(declarations, [(start, start + width, name)], "{source}");
        let binding = declaration_at(&result, &source, &format!("{name} = 1"));
        let read = position(&source, &format!("{name} + 1"));
        let reads = result
            .edges
            .iter()
            .filter(|row| {
                row.kinds == [EdgeKind::Reads] && row.from.as_str() == format!("{ROOT}#choose")
            })
            .map(|row| {
                let site = row.occurrence.as_ref().expect("physical read");
                (site.range.start, site.range.end, row.to.as_str())
            })
            .collect::<Vec<_>>();
        assert_eq!(
            reads,
            [(read, read + width, binding.symbol.as_str())],
            "{source}"
        );
    }
}

#[test]
fn package_rust_imported_constant_aliases_publish_patterns_without_locals() {
    for (definition, path, target) in [
        ("pub const VALUE: () = ();", "VALUE", "VALUE"),
        ("pub struct Unit;", "Unit", "Unit"),
        ("pub enum Choice { Unit }", "Choice::Unit", "Choice/Unit"),
    ] {
        let source = format!(
            "mod values {{ {definition} }} use values::{path} as imported; pub fn choose() {{ let imported = (); imported }}"
        );
        let result = analyze(&source);
        let declarations = result
            .declarations
            .iter()
            .filter(|row| row.symbol.as_str().contains("#choose/"))
            .map(|row| row.symbol.as_str())
            .collect::<Vec<_>>();
        assert_eq!(declarations, Vec::<&str>::new(), "{source}");
        let reads = result
            .edges
            .iter()
            .filter(|row| {
                row.kinds == [EdgeKind::Reads] && row.from.as_str() == format!("{ROOT}#choose")
            })
            .map(|row| {
                let site = row.occurrence.as_ref().expect("physical read");
                (site.range.start, site.range.end, row.to.to_string())
            })
            .collect::<Vec<_>>();
        let pattern = position(&source, "imported =");
        let read = u64::try_from(source.rfind("imported").expect("read")).expect("offset");
        assert_eq!(
            reads,
            [
                (pattern, pattern + 8, format!("{ROOT}/values#{target}")),
                (read, read + 8, format!("{ROOT}/values#{target}"))
            ],
            "{source}"
        );
    }
}

#[test]
fn package_rust_unresolved_import_patterns_publish_no_locals_or_reads() {
    let source = "use missing::value as imported; pub fn choose() { match 0 { imported => imported, _ => 0 }; }";
    let result = analyze(source);
    let declarations = result
        .declarations
        .iter()
        .filter(|row| row.symbol.as_str().contains("#choose/"))
        .map(|row| row.symbol.as_str())
        .collect::<Vec<_>>();
    assert_eq!(declarations, Vec::<&str>::new());
    let reads = result
        .edges
        .iter()
        .filter(|row| {
            row.kinds == [EdgeKind::Reads] && row.from.as_str() == format!("{ROOT}#choose")
        })
        .collect::<Vec<_>>();
    assert_eq!(reads, Vec::<&rift_protocol::index::StoredEdge>::new());
}

#[test]
fn package_rust_match_scrutinee_call_arguments_publish_exact_local_reads() {
    for statement in [
        "match Some(x) { _ => () }",
        "match Some(Some(x)) { _ => () }",
        "match Some(take(x)) { _ => () }",
        "if let Some(_) = Some(x) {}",
        "while let Some(_) = Some(x) { break; }",
        "take(x);",
    ] {
        let source = format!(
            "pub fn take(_: i32) -> i32 {{ 0 }} pub fn choose() {{ let x = 1; {statement} }}"
        );
        let result = analyze(&source);
        let binding = declaration_at(&result, &source, "x = 1");
        let start = position(&source, "x)");
        let reads = result
            .edges
            .iter()
            .filter(|row| row.kinds == [EdgeKind::Reads] && row.to == binding.symbol)
            .map(|row| {
                let site = row.occurrence.as_ref().expect("physical read");
                (site.range.start, site.range.end, row.from.to_string())
            })
            .collect::<Vec<_>>();
        assert_eq!(
            reads,
            [(start, start + 1, format!("{ROOT}#choose"))],
            "{source}"
        );
    }
}

#[test]
fn package_rust_single_alternative_pattern_bindings_publish_exact_reads() {
    for (input, statement, token) in [
        (
            "Result<u8, u8>",
            "match r { Ok(a) => a + a, Err(_) => 0 }",
            "a)",
        ),
        (
            "Option<u8>",
            "match r { Some(a) => a + a, None => 0 }",
            "a)",
        ),
        ("Panel", "match r { Panel { value: a } => a + a }", "a }"),
        (
            "Panel",
            "match r { Panel { value } => value + value }",
            "value }",
        ),
        ("[u8; 1]", "match r { [a] => a + a }", "a]"),
        ("(u8,)", "match r { (a,) => a + a }", "a,"),
        (
            "Option<u8>",
            "if let Some(a) = r { a + a } else { 0 }",
            "a)",
        ),
        (
            "Option<u8>",
            "while let Some(a) = r { return a + a; } 0",
            "a)",
        ),
        (
            "Option<u8>",
            "let Some(a) = r else { return 0; }; a + a",
            "a)",
        ),
    ] {
        let source =
            format!("struct Panel {{ value: u8 }} pub fn pick(r: {input}) -> u8 {{ {statement} }}");
        let result = analyze(&source);
        let start = position(&source, token);
        let name = if token.starts_with("value") {
            "value"
        } else {
            "a"
        };
        let width = u64::try_from(name.len()).expect("name width");
        let bindings = result
            .declarations
            .iter()
            .filter(|row| row.symbol.as_str().contains("#pick/") && row.source == name)
            .collect::<Vec<_>>();
        assert_eq!(bindings.len(), 1, "one binding in {source}");
        assert_eq!(
            (bindings[0].range.start, bindings[0].range.end),
            (start, start + width)
        );
        let reads = result
            .edges
            .iter()
            .filter(|row| row.kinds == [EdgeKind::Reads] && row.to == bindings[0].symbol)
            .map(|row| {
                let site = row.occurrence.as_ref().expect("physical read");
                (site.range.start, site.range.end, row.from.as_str())
            })
            .collect::<Vec<_>>();
        let read = position(&source, &format!("{name} + {name}"));
        assert_eq!(
            reads,
            [
                (
                    read,
                    read + width,
                    "rift://symbol/cargo/beacon/~/rust/beacon#pick"
                ),
                (
                    read + width + 3,
                    read + width * 2 + 3,
                    "rift://symbol/cargo/beacon/~/rust/beacon#pick"
                )
            ],
            "{source}"
        );
    }
}

#[test]
fn package_rust_constants_in_patterns_publish_exact_reads() {
    for statement in [
        "match x { LIMIT => 1, _ => 0 }",
        "match x { LIMIT => LIMIT, _ => 0 }",
        "match x { crate::LIMIT => 1, _ => 0 }",
        "match x { 0..=LIMIT => 1, _ => 0 }",
        "match x { LIMIT..=9 => 1, _ => 0 }",
        "match x { LIMIT..=LIMIT => 1, _ => 0 }",
        "match Some(x) { Some(LIMIT) => 1, _ => 0 }",
        "match (x,) { (LIMIT,) => 1, _ => 0 }",
        "match [x] { [LIMIT] => 1, _ => 0 }",
        "match x { LIMIT | 3 => 1, _ => 0 }",
        "match x { 1 | LIMIT => 1, _ => 0 }",
        "match [x, x] { [LIMIT, _] => 1, _ => 0 }",
        "match (S { a: x }) { S { a: LIMIT } => 1, _ => 0 }",
        "match &x { &LIMIT => 1, _ => 0 }",
        "match x { LIMIT @ _ => 1 }",
        "match x { LIMIT..=5 => 1, _ => 0 }",
        "match x { n if n == LIMIT => LIMIT, _ => 0 }",
        "if let A = x && let B(LIMIT) = y { 1 } else { 0 }",
        "if let LIMIT = x { 1 } else { 0 }",
        "let LIMIT = x else { return 0; }; 1",
    ] {
        let source = format!(
            "pub const LIMIT: i32 = 2; struct S {{ a: i32 }} const A: i32 = 1; struct B(i32); pub fn pick(x: i32, y: B) -> i32 {{ {statement} }}"
        );
        let result = analyze(&source);
        let mut expected = ["LIMIT", "A"]
            .into_iter()
            .flat_map(|name| source.match_indices(name).skip(1))
            .map(|(start, name)| {
                let start = u64::try_from(start).expect("offset");
                (
                    start,
                    start + u64::try_from(name.len()).expect("width"),
                    format!("{ROOT}#pick"),
                    format!("{ROOT}#{name}"),
                )
            })
            .collect::<Vec<_>>();
        expected.sort();
        let actual = result
            .edges
            .iter()
            .filter(|row| {
                row.kinds == [EdgeKind::Reads]
                    && [format!("{ROOT}#LIMIT"), format!("{ROOT}#A")].contains(&row.to.to_string())
            })
            .map(|row| {
                let site = row.occurrence.as_ref().expect("physical read");
                (
                    site.range.start,
                    site.range.end,
                    row.from.to_string(),
                    row.to.to_string(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(actual, expected, "{source}");
        assert_eq!(
            result
                .declarations
                .iter()
                .filter(|row| expected
                    .iter()
                    .any(|(start, _, _, _)| row.range.start == *start))
                .count(),
            0,
            "{source}"
        );
    }
}

#[test]
fn package_rust_plain_let_constants_and_unit_structs_publish_exact_reads() {
    for (prefix, name, statement) in [
        ("pub const UNIT: () = ();", "UNIT", "let UNIT = ();"),
        (
            "pub const UNIT: () = ();",
            "UNIT",
            "let UNIT = (); let UNIT = ();",
        ),
        ("pub struct Unit;", "Unit", "let Unit = Unit;"),
        (
            "pub struct Unit;",
            "Unit",
            "let Unit = Unit; let Unit = Unit;",
        ),
        (
            "mod values { pub const UNIT: () = (); } use values::UNIT;",
            "UNIT",
            "let UNIT = ();",
        ),
        (
            "mod values { pub struct Unit; } use values::Unit;",
            "Unit",
            "let Unit = Unit;",
        ),
        ("", "local", "let local = ();"),
    ] {
        let source = format!("{prefix} pub fn choose() {{ {statement} }}");
        let result = analyze(&source);
        let expected = statement
            .match_indices(name)
            .filter(|_| !prefix.is_empty())
            .map(|(offset, _)| {
                let start = position(&source, statement) + u64::try_from(offset).expect("offset");
                (
                    start,
                    start + u64::try_from(name.len()).expect("width"),
                    format!("{ROOT}#choose"),
                    if prefix.starts_with("mod values") {
                        format!("{ROOT}/values#{name}")
                    } else {
                        format!("{ROOT}#{name}")
                    },
                )
            })
            .collect::<Vec<_>>();
        let actual = result
            .edges
            .iter()
            .filter(|row| {
                row.kinds == [EdgeKind::Reads] && row.from.as_str() == format!("{ROOT}#choose")
            })
            .map(|row| {
                let site = row.occurrence.as_ref().expect("physical read");
                (
                    site.range.start,
                    site.range.end,
                    row.from.to_string(),
                    row.to.to_string(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(actual, expected, "{source}");
        if !prefix.is_empty() {
            assert!(
                result
                    .declarations
                    .iter()
                    .all(|row| row.range.start != position(&source, &format!("{name} =")))
            );
        }
    }
}

#[test]
fn package_rust_pattern_names_resolve_imports_statics_and_new_bindings() {
    for (prefix, name, target) in [
        ("const limit: i32 = 2;", "limit", "#limit"),
        ("static LIMIT: i32 = 2;", "LIMIT", "#LIMIT"),
        (
            "mod limits { pub const LIMIT: i32 = 2; } use limits::LIMIT as limit;",
            "limit",
            "/limits#LIMIT",
        ),
    ] {
        let source =
            format!("{prefix} pub fn pick(x: i32) -> i32 {{ match x {{ {name} => 1, _ => 0 }} }}");
        let result = analyze(&source);
        let start = position(&source, &format!("{name} =>"));
        let end = start + u64::try_from(name.len()).expect("name width");
        let actual = result
            .edges
            .iter()
            .filter(|row| {
                row.kinds == [EdgeKind::Reads] && row.to.as_str() == format!("{ROOT}{target}")
            })
            .map(|row| {
                let site = row.occurrence.as_ref().expect("physical read");
                (site.range.start, site.range.end, row.from.to_string())
            })
            .collect::<Vec<_>>();
        assert_eq!(actual, [(start, end, format!("{ROOT}#pick"))], "{source}");
        assert_eq!(
            result
                .declarations
                .iter()
                .filter(|row| row.range.start == start)
                .count(),
            0,
            "{source}"
        );
    }
    let source = "pub fn pick(x: i32) -> i32 { match x { found => found + found } }";
    let result = analyze(source);
    let binding = declaration_at(&result, source, "found =>");
    let start = position(source, "found + found");
    let reads = result
        .edges
        .iter()
        .filter(|row| row.kinds == [EdgeKind::Reads] && row.to == binding.symbol)
        .map(|row| {
            let site = row.occurrence.as_ref().expect("physical read");
            (site.range.start, site.range.end, row.from.to_string())
        })
        .collect::<Vec<_>>();
    assert_eq!(
        reads,
        [
            (start, start + 5, format!("{ROOT}#pick")),
            (start + 8, start + 13, format!("{ROOT}#pick"))
        ]
    );
}

const OR_PATTERN_TUPLES: [&str; 10] = [
    "match r { Ok((a, b)) | Err((a, b)) => a + b }",
    "let (Ok((a, b)) | Err((b, a))) = r; a + b",
    "match r { | /* first */ Ok((a, b)) | Err((a, b)) | Ok((b, a)) => a + b }",
    "if let Ok((a, b)) | Err((a, b)) = r { a + b } else { 0 }",
    "while let Ok((a, b)) | Err((a, b)) = r { return a + b; } 0",
    "match r { Ok((a, b)) | Err((b, a)) => a + b }",
    "match (r, 0) { (Ok((a, b)) | Err((b, a)), _) => a + b }",
    "match Some(r) { Some(Ok((a, b)) | Err((b, a))) => a + b, None => 0 }",
    "match r { Ok((a, 0)) | Err((0, a)) => a + a, _ => 0 }",
    "match r { Ok((a, b)) | Err((b, a)) if a > 0 => a + b, _ => 0 }",
];
const OR_PATTERN_SCALARS: [&str; 8] = [
    "match r { Ok(a) | Err(a) => a + a }",
    "match r { Ok(ref a) | Err(ref a) => a + a }",
    "match r { Ok(mut a) | Err(mut a) => a + a }",
    "match r { Ok(a @ 0..=255) | Err(a @ 0..=255) => a + a }",
    "match (r, r) { (Ok(a) | Err(a), Ok(b) | Err(b)) => a + b }",
    "if let Ok(a) | Err(a) = r { a + a } else { 0 }",
    "while let Ok(a) | Err(a) = r { return a + a; } 0",
    "match Some(r) { Some(Ok(a) | Err(a)) => a + a, None => 0 }",
];
const OR_PATTERN_STRUCTS: [&str; 5] = [
    "match r { Ok(Panel { a, b }) | Err(Panel { a, b }) => a + b }",
    "if let Ok(Panel { a, b }) | Err(Panel { a, b }) = r { a + b } else { 0 }",
    "while let Ok(Panel { a, b }) | Err(Panel { a, b }) = r { return a + b; } 0",
    "match r { Ok(Panel { a, b }) | Err(Panel { a: b, b: a }) => a + b }",
    "match r { Ok(Panel { a: a, b: b }) | Err(Panel { a: b, b: a }) => a + b }",
];

#[test]
fn package_rust_or_pattern_bindings_share_one_target_per_name() {
    for (input, statement) in OR_PATTERN_TUPLES
        .into_iter()
        .map(|statement| ("(u8, u8)", statement))
        .chain(
            OR_PATTERN_SCALARS
                .into_iter()
                .map(|statement| ("u8", statement)),
        )
        .chain(
            OR_PATTERN_STRUCTS
                .into_iter()
                .map(|statement| ("Panel", statement)),
        )
        .chain([("[u8; 2]", "match r { Ok([a, b]) | Err([b, a]) => a + b }")])
    {
        let source = format!(
            "struct Panel {{ a: u8, b: u8 }} pub fn pick(r: Result<{input}, {input}>) -> u8 {{ {statement} }}"
        );
        let result = analyze(&source);
        let read_start = position(&source, "a + ");
        for (offset, name) in [
            (0, "a"),
            (
                4,
                if statement.contains("a + a") {
                    "a"
                } else {
                    "b"
                },
            ),
        ] {
            let bindings = result
                .declarations
                .iter()
                .filter(|declaration| {
                    declaration.symbol.as_str().contains("#pick/") && declaration.source == name
                })
                .collect::<Vec<_>>();
            assert_eq!(
                bindings.len(),
                1,
                "one shared binding of {name} in {source}"
            );
            assert!(
                bindings[0].range.start < read_start,
                "physical binding of {name} in {source}"
            );
            assert_eq!(bindings[0].range.end - bindings[0].range.start, 1);
            assert!(!bindings[0].public);
            let reads = result
                .edges
                .iter()
                .filter(|row| {
                    row.kinds == [EdgeKind::Reads]
                        && row
                            .occurrence
                            .as_ref()
                            .is_some_and(|site| site.range.start == read_start + offset)
                })
                .collect::<Vec<_>>();
            assert_eq!(reads.len(), 1, "one read of {name} in {source}");
            assert_eq!(
                reads[0].to, bindings[0].symbol,
                "shared binding read in {source}"
            );
            if offset == 0 && statement.contains("if a > 0") {
                let guard = result
                    .edges
                    .iter()
                    .filter(|row| {
                        row.kinds == [EdgeKind::Reads]
                            && row
                                .occurrence
                                .as_ref()
                                .is_some_and(|site| site.range.start == position(&source, "a > 0"))
                    })
                    .collect::<Vec<_>>();
                assert_eq!(guard.len(), 1, "one guard read in {source}");
                assert_eq!(guard[0].to, bindings[0].symbol, "guard binding in {source}");
            }
        }
    }
}

#[test]
fn package_rust_or_pattern_reads_keep_branch_scopes() {
    for (body, reads) in [
        (
            "if let Some(Ok(a) | Err(a)) = r && a > 0 { a + 1 } else { a + 2 }",
            vec![("a > 0", true), ("a + 1", true), ("a + 2", false)],
        ),
        (
            "while let Some(Ok(a) | Err(a)) = r && a > 0 { let _ = a + 1; break; } a + 2",
            vec![("a > 0", true), ("a + 1", true), ("a + 2", false)],
        ),
        (
            "match r { Some(Ok(a) | Err(a)) if a > 0 => a + 1, _ => a + 2 }",
            vec![("a > 0", true), ("a + 1", true), ("a + 2", false)],
        ),
    ] {
        let source = format!("pub fn pick(a: u8, r: Option<Result<u8, u8>>) -> u8 {{ {body} }}");
        let result = analyze(&source);
        let outer = declaration_at(&result, &source, "a: u8");
        let inner = declaration_at(&result, &source, "a) |");
        assert_ne!(outer.symbol, inner.symbol);
        for (written, local) in reads {
            let edges = result
                .edges
                .iter()
                .filter(|row| {
                    row.kinds == [EdgeKind::Reads]
                        && row
                            .occurrence
                            .as_ref()
                            .is_some_and(|site| site.range.start == position(&source, written))
                })
                .collect::<Vec<_>>();
            assert_eq!(edges.len(), 1, "one scoped read of {written} in {source}");
            assert_eq!(
                &edges[0].to,
                if local { &inner.symbol } else { &outer.symbol },
                "scoped read of {written} in {source}"
            );
        }
    }
}

#[test]
fn package_rust_one_line_callable_reads_keep_their_owner() {
    for (source, owner) in [
        (
            "pub fn choose() -> u16 { let (left, right) = (2u16, 4u16); left + right }",
            "#choose",
        ),
        (
            "pub fn choose() -> u16 {\n    let (left, right) = (2u16, 4u16);\n    left + right\n}",
            "#choose",
        ),
        (
            "pub fn choose() -> u16 { if let (left, right) = (2u16, 4u16) { return left + right; } 0 }",
            "#choose",
        ),
        (
            "pub struct Choice; impl Choice { pub fn choose() -> u16 { let (left, right) = (2u16, 4u16); left + right } }",
            "#Choice/choose",
        ),
        (
            "pub fn choose() -> u16 { let sum = |(left, right)| left + right; sum((2u16, 4u16)) }",
            "#choose/sum",
        ),
        (
            "pub fn choose() -> u16 { fn sum() -> u16 { let (left, right) = (2u16, 4u16); left + right } sum() }",
            "#choose/sum",
        ),
    ] {
        let padded = format!("\n{source}\n");
        for source in [source, padded.as_str()] {
            let result = analyze(source);
            let left = declaration_at(&result, source, "left,");
            let right = declaration_at(&result, source, "right)");
            for (offset, target) in [(0, left), (7, right)] {
                let start = position(source, "left + right") + offset;
                let reads = result
                    .edges
                    .iter()
                    .filter(|row| {
                        row.kinds == [EdgeKind::Reads]
                            && row.occurrence.as_ref().is_some_and(|site| {
                                site.range.start == start
                                    && site.range.end - start
                                        == target.range.end - target.range.start
                            })
                    })
                    .collect::<Vec<_>>();
                assert_eq!(reads.len(), 1, "one read in {source}");
                assert_eq!(reads[0].to, target.symbol, "binding read in {source}");
                assert!(
                    reads[0].from.as_str().ends_with(owner),
                    "read owner {} should end with {owner} in {source}",
                    reads[0].from
                );
            }
        }
    }
}

#[test]
fn package_rust_tuple_pattern_bindings_keep_their_tokens_and_reads() {
    for source in [
        "pub fn choose() -> u16 {\n    let (left, right) = (2u16, 4u16);\n    left + right\n}\n",
        "pub fn choose() -> u16 {\n    let ((left, _), right) = ((2u16, 0), 4u16);\n    left + right\n}\n",
        "pub fn choose((left, right): (u16, u16)) -> u16 {\n    left + right\n}\n",
        "pub fn choose() -> u16 {\n    for (left, right) in [(2u16, 4u16)] {\n        return left + right\n    } 0 }\n",
        "pub fn choose() -> u16 {\n    match (2u16, 4u16) { (left, right) => left + right } }\n",
        "pub fn choose() -> u16 {\n    (|(left, right)| {\n    left + right\n})((2u16, 4u16)) }\n",
    ] {
        let result = analyze(source);
        let left = declaration_at(&result, source, "left,");
        let right = declaration_at(&result, source, "right)");
        assert_ne!(left.symbol, right.symbol);
        assert_eq!(left.range.end - left.range.start, 4);
        assert_eq!(right.range.end - right.range.start, 5);
        assert_eq!(
            left.symbol
                .as_str()
                .rsplit_once('/')
                .map(|(owner, _)| owner),
            right
                .symbol
                .as_str()
                .rsplit_once('/')
                .map(|(owner, _)| owner)
        );
        assert!(!left.public && !right.public);
        for (offset, target) in [(0, left), (7, right)] {
            assert!(
                result.edges.iter().any(|row| {
                    row.kinds == [EdgeKind::Reads]
                        && row.to == target.symbol
                        && row.from.as_str().ends_with("#choose")
                        && row.occurrence.as_ref().is_some_and(|site| {
                            site.range.start == position(source, "left + right") + offset
                                && site.range.end - site.range.start
                                    == target.range.end - target.range.start
                        })
                }),
                "read of {} in {source}\n",
                target.symbol
            );
        }
    }
}

#[test]
fn package_rust_wrapped_tuple_patterns_keep_their_tokens_and_reads() {
    for statement in [
        "if let (left, right) = (2u16, 4u16) { return left + right; }",
        "while let (left, right) = (2u16, 4u16) { return left + right; }",
        "if let Some((left, right)) = Some((2u16, 4u16)) { return left + right; }",
        "while let Some((left, right)) = Some((2u16, 4u16)) { return left + right; }",
        "let v = [(2u16, 4u16)]; for &(left, right) in v.iter() { return left + right; }",
        "let _ = (|&(left, right)| left + right)(&(2u16, 4u16));",
        "let (ref left, mut right) = (2u16, 4u16); right += *left; return left + right;",
        "let (ref mut left, mut right) = (2u16, 4u16); right += *left; return *left + right;",
        "let Some((ref left, mut right)) = Some((2u16, 4u16)) else { return 0; }; right += *left; return left + right;",
        "match Some((2u16, 4u16)) { Some((ref left, mut right)) => { right += *left; return left + right; }, _ => {} }",
    ] {
        let source = format!("pub fn choose() -> u16 {{\n    {statement}\n    0\n}}\n");
        let result = analyze(&source);
        let left = declaration_at(&result, &source, "left,");
        let right = declaration_at(&result, &source, "right)");
        assert_ne!(left.symbol, right.symbol);
        assert_eq!(left.range.end - left.range.start, 4);
        assert_eq!(right.range.end - right.range.start, 5);
        assert!(!left.public && !right.public);
        for (offset, target) in [(0, left), (7, right)] {
            let start = position(&source, "left + right") + offset;
            let reads = result
                .edges
                .iter()
                .filter(|row| {
                    row.kinds == [EdgeKind::Reads]
                        && row
                            .occurrence
                            .as_ref()
                            .is_some_and(|site| site.range.start == start)
                })
                .collect::<Vec<_>>();
            assert_eq!(reads.len(), 1, "one read in {source}");
            assert_eq!(reads[0].to, target.symbol, "binding read in {source}");
            assert!(
                reads[0].from.as_str().ends_with("#choose"),
                "read owner {} in {source}",
                reads[0].from
            );
            assert_eq!(
                reads[0].occurrence.as_ref().expect("read site").range.end - start,
                target.range.end - target.range.start
            );
        }
        if statement.contains("*left") {
            assert!(
                result.edges.iter().any(|row| row.kinds == [EdgeKind::Reads]
                    && row.to == left.symbol
                    && row
                        .occurrence
                        .as_ref()
                        .is_some_and(|site| site.range.start == position(&source, "*left") + 1)),
                "ref read in {source}"
            );
        }
    }
}

#[test]
fn package_rust_conditional_tuple_reads_keep_outer_bindings_separate() {
    for keyword in ["if", "while"] {
        let source = format!(
            "pub fn choose() -> u16 {{ let left = 9u16; let right = 8u16; {keyword} let Some((ref left, mut right)) = Some((2u16, 4u16)) {{ right += *left; let _ = left + right; }} left + right }}"
        );
        let result = analyze(&source);
        for (name, width, offset) in [("left", 4, 0), ("right", 5, 7)] {
            let outer = declaration_at(&result, &source, &format!("{name} ="));
            let inner = declaration_at(
                &result,
                &source,
                &format!("{name}{}", if name == "left" { "," } else { ")" }),
            );
            assert_ne!(outer.symbol, inner.symbol);
            for (written, target) in [("left + right;", inner), ("left + right }", outer)] {
                let start = position(&source, written) + offset;
                let reads = result
                    .edges
                    .iter()
                    .filter(|row| {
                        row.kinds == [EdgeKind::Reads]
                            && row.occurrence.as_ref().is_some_and(|site| {
                                site.range.start == start && site.range.end == start + width
                            })
                    })
                    .collect::<Vec<_>>();
                assert_eq!(reads.len(), 1, "one scoped read in {source}");
                assert_eq!(reads[0].to, target.symbol, "scoped read in {source}");
            }
        }
    }
}

#[test]
fn package_rust_if_let_else_reads_the_outer_parameter() {
    let source =
        "pub fn choose(x: u8, o: Option<u8>) -> u8 { if let Some(x) = o { x } else { x } }";
    let result = analyze(source);
    let parameter = declaration_at(&result, source, "x: u8");
    let start = position(source, "else { x }") + 7;
    let reads = result
        .edges
        .iter()
        .filter(|row| {
            row.kinds == [EdgeKind::Reads]
                && row
                    .occurrence
                    .as_ref()
                    .is_some_and(|site| site.range.start == start)
        })
        .collect::<Vec<_>>();
    assert_eq!(reads.len(), 1, "one else read of the outer parameter");
    assert_eq!(reads[0].to, parameter.symbol);
}

#[test]
fn package_rust_conditional_pattern_reads_follow_branch_scopes() {
    for (body, expected) in [
        (
            "if let Some((x,)) = first { x + 1 } else { x + 2 }",
            vec![("x + 1", "x,)) = first"), ("x + 2", "x: u8")],
        ),
        (
            "if let Some((x,)) = first { x + 1 } else if x > 0 && let Some((x,)) = second { x + 2 } else { x + 3 }",
            vec![
                ("x + 1", "x,)) = first"),
                ("x > 0", "x: u8"),
                ("x + 2", "x,)) = second"),
                ("x + 3", "x: u8"),
            ],
        ),
        (
            "if let Some((x,)) = first && x > 0 { x + 1 } else { x + 2 }",
            vec![
                ("x > 0", "x,)) = first"),
                ("x + 1", "x,)) = first"),
                ("x + 2", "x: u8"),
            ],
        ),
        (
            "while let Some((x,)) = first { let _ = x + 1; break; } x + 2",
            vec![("x + 1", "x,)) = first"), ("x + 2", "x: u8")],
        ),
        (
            "while let Some((x,)) = first && x > 0 { let _ = x + 1; break; } x + 2",
            vec![
                ("x > 0", "x,)) = first"),
                ("x + 1", "x,)) = first"),
                ("x + 2", "x: u8"),
            ],
        ),
        (
            "match first { Some((x,)) if x > 0 => x + 1, _ => x + 2 }",
            vec![
                ("x > 0", "x,)) if"),
                ("x + 1", "x,)) if"),
                ("x + 2", "x: u8"),
            ],
        ),
    ] {
        let source = format!(
            "pub fn choose(x: u8, first: Option<(u8,)>, second: Option<(u8,)>) -> u8 {{ {body} }}"
        );
        let result = analyze(&source);
        for (written, binding) in expected {
            let target = declaration_at(&result, &source, binding);
            let start = position(&source, written);
            let reads = result
                .edges
                .iter()
                .filter(|row| {
                    row.kinds == [EdgeKind::Reads]
                        && row
                            .occurrence
                            .as_ref()
                            .is_some_and(|site| site.range.start == start)
                })
                .collect::<Vec<_>>();
            assert_eq!(reads.len(), 1, "one read of {written} in {source}");
            assert_eq!(
                reads[0].to, target.symbol,
                "binding of {written} in {source}"
            );
        }
    }
}

#[test]
fn package_rust_tuple_pattern_reads_follow_their_lexical_scope() {
    let source = "pub fn choose() -> u16 { let (left, right) = (2u16, 4u16); { let (left, right) = (6u16, 8u16); let _ = left + right; } left + right }";
    let result = analyze(source);
    let outer = declaration_at(&result, source, "left, right) = (2");
    let inner = declaration_at(&result, source, "left, right) = (6");
    assert_ne!(outer.symbol, inner.symbol);
    for (written, target) in [("left + right;", inner), ("left + right }", outer)] {
        assert!(result.edges.iter().any(|row| {
            row.kinds == [EdgeKind::Reads]
                && row.to == target.symbol
                && row
                    .occurrence
                    .as_ref()
                    .is_some_and(|site| site.range.start == position(source, written))
        }));
    }
}

#[test]
fn package_rust_let_reads_follow_their_physical_shadowing_scope() {
    const BODY: &str = "pub fn choose(parameter: u16) -> u16 {\n    let local = parameter;\n    let nested = { let local = 7u16; local };\n    local + nested\n}\n";
    let original = analyze(BODY);
    let outer = declaration_at(&original, BODY, "local = parameter;");
    let inner = declaration_at(&original, BODY, "local = 7u16;");
    let nested = declaration_at(&original, BODY, "nested =");
    assert_ne!(outer.symbol, inner.symbol);
    assert!(!outer.public && !inner.public && !nested.public);
    for (written, offset, target) in [
        ("local };", 0, inner),
        ("local + nested", 0, outer),
        ("local + nested", 8, nested),
    ] {
        let start = position(BODY, written) + offset;
        let row = original
            .edges
            .iter()
            .find(|row| {
                row.kinds == [EdgeKind::Reads]
                    && row
                        .occurrence
                        .as_ref()
                        .is_some_and(|site| site.range.start == start)
            })
            .expect("written local read");
        assert_eq!(row.to, target.symbol);
        assert!(row.from.as_str().ends_with("#choose"));
    }
    let shifted = format!("// Added without changing a binding.\n{BODY}");
    let shifted_publication = analyze(&shifted);
    for (written, before) in [("local = parameter;", outer), ("local = 7u16;", inner)] {
        assert_eq!(
            declaration_at(&shifted_publication, &shifted, written).symbol,
            before.symbol
        );
    }
}

#[test]
fn package_rust_let_scope_keeps_closures_and_imported_value_paths() {
    let source = "pub mod items { pub const BASE: u16 = 3; }\nuse items::BASE as imported;\npub fn choose() -> u16 {\n    let local = || 1u16;\n    let before = local();\n    let local = before;\n    let selected = crate::items::BASE;\n    let copied = imported;\n    local + selected + copied\n}\n";
    let result = analyze(source);
    let closure = declaration_at(&result, source, "let local = ||");
    let local = declaration_at(&result, source, "local = before;");
    assert_ne!(closure.symbol, local.symbol);
    assert!(result.edges.iter().any(|row| {
        row.kinds == [EdgeKind::Calls]
            && row.to == closure.symbol
            && row
                .occurrence
                .as_ref()
                .is_some_and(|site| site.range.start == position(source, "local()"))
    }));
    for written in ["BASE;\n    let copied", "imported;\n    local"] {
        assert!(result.edges.iter().any(|row| {
            row.kinds == [EdgeKind::Reads]
                && row.from.as_str().ends_with("#choose")
                && row.to.as_str().ends_with("/items#BASE")
                && row
                    .occurrence
                    .as_ref()
                    .is_some_and(|site| site.range.start == position(source, written))
        }));
    }
}

#[test]
fn package_rust_let_constant_pattern_has_no_local_declaration() {
    for included in [
        "#[allow(non_upper_case_globals)] const local: () = ();",
        "pub mod values { pub const VALUE: () = (); }\nuse values::VALUE as local;",
    ] {
        let source = format!("{included}\npub fn choose() {{ let local = (); local }}\n");
        let result = analyze(&source);
        let pattern = position(&source, "local = ();");
        assert!(
            result
                .declarations
                .iter()
                .all(|declaration| declaration.range.start != pattern)
        );
    }
}

#[test]
fn package_rust_let_does_not_reserve_identity_for_an_inactive_earlier_binding() {
    let source = "pub fn choose() -> u8 { #[cfg(any())] let local = 3; let local = 7; local }";
    let result = analyze(source);
    let inactive = position(source, "local = 3");
    assert!(
        result
            .declarations
            .iter()
            .all(|row| row.range.start != inactive)
    );
    let active = declaration_at(&result, source, "local = 7");
    assert!(active.symbol.as_str().ends_with("/local%230"));
    assert!(result.edges.iter().any(|row| {
        row.kinds == [EdgeKind::Reads]
            && row.to == active.symbol
            && row
                .occurrence
                .as_ref()
                .is_some_and(|site| site.range.start == position(source, "local }"))
    }));
}

#[test]
fn package_rust_let_does_not_displace_older_declarations_or_edges() {
    let source = format!(
        "pub fn leaf() {{}}\npub fn choose() -> u16 {{ {} let local = 3; local }}\n",
        "leaf(); ".repeat(128),
    );
    let limits = || ExactPackageLimits::new(2, 1 << 20);
    let full = analyze(&source);
    let local = declaration_at(&full, &source, "local = 3;").symbol.clone();
    let declarations = full
        .declarations
        .iter()
        .filter(|row| row.symbol != local && row.symbol.as_str() != ROOT)
        .cloned()
        .collect::<Vec<_>>();
    let edges = full
        .edges
        .iter()
        .filter(|row| row.to != local && row.from != local && row.from.as_str() != ROOT)
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(edges.len(), 128);
    let no_declaration_room = analyze_with_limits(
        &source,
        limits().with_declarations(2).expect("primary bound"),
    );
    assert_eq!(no_declaration_room.declarations, declarations);
    assert_eq!(no_declaration_room.edges, edges);
    assert!(no_declaration_room.warnings.iter().any(|warning| matches!(
        warning,
        PackageAnalysisWarning::PublicationTruncated { collection, .. }
            if collection == "local_declarations"
    )));
    let no_publication_room = analyze_with_limits(
        &source,
        limits()
            .with_publication(PackageConfiguration {
                symbols: 2,
                ..PackageConfiguration::default()
            })
            .expect("primary publication bound"),
    );
    assert_eq!(no_publication_room.declarations, declarations);
    assert_eq!(no_publication_room.edges, edges);
    let no_edge_room = analyze_with_limits(
        &source,
        limits().with_edges(edges.len()).expect("primary edge cap"),
    );
    assert_eq!(no_edge_room.declarations, full.declarations);
    assert_eq!(no_edge_room.edges, edges);
    assert!(no_edge_room.warnings.iter().any(|warning| matches!(
        warning,
        PackageAnalysisWarning::PublicationTruncated { collection, .. }
            if collection == "edges"
    )));
}

#[test]
fn package_rust_let_keeps_exact_primary_retained_source_budget() {
    let source = "pub fn leaf() {}\npub fn choose() -> u16 { leaf(); let local = 3; local }\n";
    let record = 64;
    let limits = |total| {
        ExactPackageLimits::new(2, 1 << 20)
            .with_retained_source_bytes(record, total)
            .expect("retained source bound")
    };
    let primary = analyze_with_limits(
        source,
        limits(u64::MAX)
            .with_declarations(2)
            .expect("two functions"),
    );
    let bytes = primary
        .units
        .iter()
        .map(|unit| unit.source.as_str())
        .chain(primary.declarations.iter().map(|row| row.source.as_str()))
        .chain(primary.documents.iter().flat_map(|doc| {
            [
                doc.file_content.as_deref(),
                doc.declaration_source.as_deref(),
            ]
            .into_iter()
            .flatten()
        }))
        .map(|text| u64::try_from(text.len()).expect("source length"))
        .sum();
    let exact = analyze_with_limits(source, limits(bytes));
    assert_eq!(exact.declarations, primary.declarations);
    assert_eq!(exact.edges, primary.edges);
    assert_eq!(exact.units, primary.units);
}

#[test]
fn package_rust_parameter_names_keep_their_callable_and_physical_read() {
    let source = "pub fn choose(parameter: u16) -> u16 {\n    let local = parameter;\n    let nested = { let local = 7u16; local };\n    local + nested\n}\npub fn alternate(parameter: u8) -> u8 { parameter }\n";
    let result = analyze(source);
    let first = declaration_at(&result, source, "parameter: u16");
    let second = declaration_at(&result, source, "parameter: u8");
    assert_ne!(first.symbol, second.symbol);
    assert!(!first.public && !second.public);
    for (parameter, function, read) in [
        (first, "#choose", "parameter;"),
        (second, "#alternate", "parameter }"),
    ] {
        assert!(result.objects.iter().any(|symbol| {
            symbol.fqdn.as_ref() == Some(&parameter.symbol)
                && symbol.kinds.contains(&SymbolKind::Parameter)
        }));
        let site = position(source, read);
        assert!(result.edges.iter().any(|row| {
            row.kinds == [EdgeKind::Reads]
                && row.from.as_str().ends_with(function)
                && row.to == parameter.symbol
                && row.occurrence.as_ref().is_some_and(|site_span| {
                    site_span.range.start == site && site_span.range.end == site + 9
                })
        }));
    }
}

#[test]
fn package_rust_parameter_shadowing_keeps_the_initializer_and_call_owner() {
    let source = "pub fn leaf() {}\npub fn choose(parameter: u16) -> u16 {\n    let previous = parameter;\n    let parameter = parameter + 1;\n    leaf();\n    previous + parameter\n}\n";
    let result = analyze(source);
    let parameter = declaration_at(&result, source, "parameter: u16");
    let shadow = declaration_at(&result, source, "parameter = parameter");
    assert_ne!(parameter.symbol, shadow.symbol);
    assert!(
        parameter
            .symbol
            .as_str()
            .ends_with("/parameter%23parameter0")
    );
    assert!(shadow.symbol.as_str().ends_with("/parameter%230"));
    for (written, target) in [
        ("parameter;", parameter),
        ("parameter + 1", parameter),
        ("parameter\n", shadow),
    ] {
        let site = position(source, written);
        assert!(result.edges.iter().any(|row| {
            row.kinds == [EdgeKind::Reads]
                && row.from.as_str().ends_with("#choose")
                && row.to == target.symbol
                && row
                    .occurrence
                    .as_ref()
                    .is_some_and(|span| span.range.start == site)
        }));
    }
    assert!(result.edges.iter().any(|row| {
        row.kinds == [EdgeKind::Calls]
            && row.from.as_str().ends_with("#choose")
            && row.to.as_str().ends_with("#leaf")
    }));
}

#[test]
fn package_rust_parameter_leaves_the_existing_let_slot_available() {
    let source = "pub fn choose(parameter: u16) -> u16 { let local = parameter; local }";
    let limits = ExactPackageLimits::new(2, 1 << 20)
        .with_declarations(2)
        .expect("room for the function and its earlier local");
    let result = analyze_with_limits(source, limits);
    let local = declaration_at(&result, source, "local = parameter;");
    let parameter = position(source, "parameter: u16");
    assert!(
        result
            .declarations
            .iter()
            .all(|row| row.range.start != parameter)
    );
    assert!(
        result
            .edges
            .iter()
            .any(|row| { row.kinds == [EdgeKind::Reads] && row.to == local.symbol })
    );
}

#[test]
fn package_rust_self_method_calls_inside_arguments_keep_restricted_call_edges() {
    for expression in ["Box::pin(self.b()).await", "outer(self.b()).await"] {
        let source = format!(
            "mod server {{ pub struct S; impl S {{ async fn a(&self) {{ {expression}; }} }} mod methods {{ use super::S; impl S {{ pub(in crate::server) async fn b(&self) {{}} }} }} fn outer<T>(value: T) -> T {{ value }} }}"
        );
        let result = analyze(&source);
        assert!(
            result.edges.iter().any(|edge| {
                edge.kinds == [EdgeKind::Calls]
                    && edge.from.as_str().ends_with("/server#S/a")
                    && edge.to.as_str().ends_with("/server#S/b")
            }),
            "missing a -> b restricted call edge for {expression}"
        );
    }
}

#[test]
fn package_rust_receiver_parameters_keep_their_method_and_physical_reads() {
    let source = r"
mod support { pub const ZERO: u8 = 0; }
use support::*;
pub trait Observed { fn observe(&self); }
pub struct Counter { value: u8 }
impl Counter {
    pub fn current(&self) -> u8 { self.value }
    pub fn owned(self) -> u8 { self.current() + ZERO }
    pub fn boxed(self: Box<Self>) -> u8 { self.current() + self::support::ZERO }
}
";
    let result = analyze(source);
    for (written, method, expression) in [
        ("self);", "#Observed/observe", None),
        (
            "self) -> u8 { self.value",
            "#Counter/current",
            Some("self.value"),
        ),
        (
            "self) -> u8 { self.current",
            "#Counter/owned",
            Some("self.current() + ZERO"),
        ),
        (
            "self: Box<Self>",
            "#Counter/boxed",
            Some("self.current() + self::"),
        ),
    ] {
        let receiver = declaration_at(&result, source, written);
        assert!(!receiver.public);
        assert_eq!(receiver.range.end, receiver.range.start + 4);
        assert!(result.objects.iter().any(|symbol| {
            symbol.fqdn.as_ref() == Some(&receiver.symbol)
                && symbol.kinds.contains(&SymbolKind::Parameter)
        }));
        assert!(result.edges.iter().any(|edge| {
            edge.kinds == [EdgeKind::Contains]
                && edge.from.as_str().ends_with(method)
                && edge.to == receiver.symbol
        }));
        let reads = result
            .edges
            .iter()
            .filter(|edge| edge.kinds == [EdgeKind::Reads] && edge.to == receiver.symbol)
            .collect::<Vec<_>>();
        if let Some(expression) = expression {
            let [read] = reads.as_slice() else {
                panic!("one receiver Read");
            };
            assert!(read.from.as_str().ends_with(method));
            let span = read.occurrence.as_ref().expect("receiver Read range");
            let start = position(source, expression);
            assert_eq!((span.range.start, span.range.end), (start, start + 4));
        } else {
            assert!(reads.is_empty());
        }
    }
    assert!(result.edges.iter().any(|edge| {
        edge.kinds == [EdgeKind::Reads]
            && edge.from.as_str().ends_with("#Counter/current")
            && edge.to.as_str().ends_with("#Counter/value")
    }));
    for method in ["#Counter/owned", "#Counter/boxed"] {
        assert!(result.edges.iter().any(|edge| {
            edge.kinds == [EdgeKind::Calls]
                && edge.from.as_str().ends_with(method)
                && edge.to.as_str().ends_with("#Counter/current")
        }));
    }
}

#[test]
fn package_rust_receiver_leaves_established_declarations_and_edges_at_the_caps() {
    let source = &format!(
        "pub fn leaf() {{}}
pub struct Counter {{ value: u8 }}
impl Counter {{
    pub fn current(&self, parameter: u8) -> u8 {{ {} let local = parameter; self.value + local }}
}}
",
        "leaf(); ".repeat(128),
    );
    let full = analyze(source);
    let receiver = &declaration_at(&full, source, "self, parameter").symbol;
    let declarations = full
        .declarations
        .iter()
        .filter(|row| &row.symbol != receiver && row.symbol.as_str() != ROOT)
        .cloned()
        .collect::<Vec<_>>();
    let edges = full
        .edges
        .iter()
        .filter(|edge| &edge.to != receiver && &edge.from != receiver && edge.from.as_str() != ROOT)
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        full.edges
            .iter()
            .filter(|edge| &edge.to == receiver)
            .count(),
        2
    );
    let no_declaration_room = analyze_with_limits(
        source,
        ExactPackageLimits::new(2, 1 << 20)
            .with_declarations(u32::try_from(declarations.len()).expect("declaration count"))
            .expect("room for established declarations"),
    );
    assert_eq!(no_declaration_room.declarations, declarations);
    assert_eq!(no_declaration_room.edges, edges);
    let no_edge_room = analyze_with_limits(
        source,
        ExactPackageLimits::new(2, 1 << 20)
            .with_edges(edges.len())
            .expect("room for established edges"),
    );
    assert_eq!(no_edge_room.declarations, full.declarations);
    assert_eq!(no_edge_room.edges, edges);
}

#[test]
fn package_rust_generic_parameters_keep_their_physical_item_scopes() {
    let source = "pub struct Pair<T>(T);
impl<T> Pair<T> {
    pub fn pick<'a, U, const N: usize>(&self, values: &'a [U; N]) -> Option<&'a U> { values.first() }
}
pub fn keep<U>(value: U) -> U { value }
";
    let result = analyze(source);
    let generics = [
        ("T>(T)", "#Pair", SymbolKind::TypeParameter, 1),
        ("T> Pair", "#Pair", SymbolKind::TypeParameter, 1),
        ("'a, U", "#Pair/pick", SymbolKind::TypeParameter, 2),
        ("U, const N", "#Pair/pick", SymbolKind::TypeParameter, 1),
        ("N: usize", "#Pair/pick", SymbolKind::Parameter, 1),
        ("U>(value", "#keep", SymbolKind::TypeParameter, 1),
    ];
    let mut identities = std::collections::BTreeSet::new();
    for (written, scope, kind, length) in generics {
        let parameter = declaration_at(&result, source, written);
        assert!(!parameter.public);
        assert_eq!(parameter.range.end, parameter.range.start + length);
        assert!(parameter.symbol.as_str().contains(scope));
        assert!(identities.insert(&parameter.symbol));
        assert!(result.objects.iter().any(|object| {
            object.fqdn.as_ref() == Some(&parameter.symbol) && object.kinds.contains(&kind)
        }));
    }
    let generic_uses = [
        ("T>(T)", "T);", 0, EdgeKind::HasType, 1),
        ("T> Pair", "T> {", 0, EdgeKind::HasType, 1),
        ("'a, U", "'a [U", 0, EdgeKind::HasType, 2),
        ("'a, U", "'a U>", 0, EdgeKind::HasType, 2),
        ("U, const N", "[U; N]", 1, EdgeKind::HasType, 1),
        ("N: usize", "N])", 0, EdgeKind::Reads, 1),
        ("U>(value", "U) -> U", 0, EdgeKind::HasType, 1),
    ];
    for (declaration, written, offset, kind, len) in generic_uses {
        let parameter = declaration_at(&result, source, declaration);
        let start = position(source, written) + offset;
        assert!(
            result.edges.iter().any(|edge| {
                edge.kinds == [kind]
                    && edge.to == parameter.symbol
                    && edge.occurrence.as_ref().is_some_and(|site| {
                        (site.range.start, site.range.end) == (start, start + len)
                    })
            }),
            "{written} resolves to {declaration}"
        );
    }
}

#[test]
fn package_rust_shorthand_struct_patterns_keep_binding_and_field_separate() {
    let source = "pub struct Panel { pub item: u8 }
pub fn choose(panel: Panel) -> u8 {
    let Panel { item } = panel;
    item
}
pub fn branch(panel: Panel) -> u8 {
    match panel {
        Panel { item } if item > 3 => item,
        Panel { item } => item + 1,
    }
}
pub fn parameter(Panel { item }: Panel) -> u8 {
    item
}
";
    let result = analyze(source);
    let field = result
        .declarations
        .iter()
        .find(|row| row.symbol.as_str().ends_with("#Panel/item"))
        .expect("separate field declaration");
    assert!(field.public);
    for (name, at, range, reads) in [
        ("choose", "item } = panel", "item\n}", 1),
        ("branch", "item } if", "item > 3", 2),
        ("branch", "item } =>", "item + 1", 1),
        ("parameter", "item }: Panel", "item\n}\n", 1),
    ] {
        let declaration = declaration_at(&result, source, at);
        assert_eq!(declaration.source, "item");
        assert!(!declaration.public);
        assert_ne!(declaration.symbol, field.symbol);
        assert!(
            declaration
                .symbol
                .as_str()
                .contains(&format!("#{name}/item%23shorthand"))
        );
        let occurrences = result
            .edges
            .iter()
            .filter(|edge| edge.to == declaration.symbol && edge.kinds == [EdgeKind::Reads])
            .filter_map(|edge| edge.occurrence.as_ref())
            .collect::<Vec<_>>();
        assert_eq!(occurrences.len(), reads, "{at}");
        let start = if name == "parameter" {
            u64::try_from(source.rfind(range).expect("parameter read")).expect("byte offset")
        } else {
            position(source, range)
        };
        assert!(
            occurrences
                .iter()
                .any(|site| site.range.start == start && site.range.end == start + 4)
        );
    }
    let established = result
        .declarations
        .iter()
        .filter(|row| !row.symbol.as_str().contains("%23shorthand"))
        .cloned()
        .collect::<Vec<_>>();
    let bounded = analyze_with_limits(
        source,
        ExactPackageLimits::new(2, 1 << 20)
            .with_declarations(u32::try_from(established.len()).expect("established rows"))
            .expect("room for previous declarations"),
    );
    assert_eq!(bounded.declarations, established);
    assert!(
        result
            .edges
            .iter()
            .filter(|edge| {
                !edge.from.as_str().contains("%23shorthand")
                    && !edge.to.as_str().contains("%23shorthand")
            })
            .all(|edge| bounded.edges.contains(edge))
    );
}

#[test]
fn exact_rust_definition_shorthand_is_admitted_after_existing_bindings() {
    use rift_core::{FileDigest, SourceRange};
    use rift_protocol::producer::{FactProducer, ProducerName, ProducerRevision};

    use crate::{RustLspDeclaration, RustLspDeclarationFile};

    let source = "pub struct Panel { pub item: u8 }
macro_rules! notice { () => { () } }
pub fn choose(panel: Panel) -> u8 {
    notice!();
    let Panel { item } = panel;
    item
}
";
    let base = analyze(source);
    let token = position(source, "item } = panel");
    let field = position(source, "item: u8");
    let span = |start| SourceRange::new(start, start + 4).expect("physical token");
    let producer = FactProducer {
        name: ProducerName::parse("rust-analyzer").expect("producer"),
        revision: ProducerRevision::parse("0.0.1").expect("producer revision"),
    };
    let path = ProjectPath::new("src/lib.rs").expect("opened Rust source");
    let declarations = [
        RustLspDeclaration {
            range: span(field),
            parameter: false,
        },
        RustLspDeclaration {
            range: span(token),
            parameter: false,
        },
    ];
    let observed = [RustLspDeclarationFile {
        path: &path,
        digest: FileDigest::of(source.as_bytes()),
        declarations: &declarations,
    }];
    assert!(base.declarations.iter().all(|row| row.range.start != token));
    let mut admitted = base.clone();
    let limits = ExactPackageLimits::new(2, 1 << 20);
    let result = PackageAnalyzer::admit_rust_lsp_shorthand_declarations(
        &mut admitted,
        &observed,
        &producer,
        limits,
    )
    .expect("verified Definition observation");
    assert_eq!(result.admitted, 1);
    let added = admitted
        .declarations
        .iter()
        .find(|row| row.range.start == token)
        .expect("authored shorthand definition");
    assert_eq!(added.range.end, token + 4);
    assert!(
        added
            .symbol
            .as_str()
            .ends_with("#choose/item%23lsp_shorthand0")
    );
    assert_eq!(
        added.syntax_element_kind.as_deref(),
        Some("shorthand_field_identifier")
    );
    assert!(
        base.declarations
            .iter()
            .all(|row| admitted.declarations.contains(row))
    );
    assert_eq!(admitted.edges, base.edges);

    let clipped = limits
        .with_declarations(u32::try_from(base.declarations.len()).expect("cap"))
        .expect("room for incumbent declarations");
    let mut held = base.clone();
    let result = PackageAnalyzer::admit_rust_lsp_shorthand_declarations(
        &mut held, &observed, &producer, clipped,
    )
    .expect("checked capped observation");
    assert_eq!(result.dropped_at_limit, 1);
    assert_eq!(held, base);
}

#[test]
fn package_rust_shorthand_refuses_an_in_scope_constant() {
    let source = "const item: u8 = 0;
pub struct Panel { pub item: u8 }
pub fn test(panel: Panel) -> bool {
    match panel {
        Panel { item } => true,
        _ => false,
    }
}
";
    let result = analyze(source);
    assert!(
        result
            .declarations
            .iter()
            .any(|row| row.symbol.as_str().ends_with("#Panel/item"))
    );
    assert!(result.declarations.iter().all(|row| {
        row.range.start != position(source, "item }")
            && !row.symbol.as_str().contains("%23shorthand")
    }));
}

#[test]
fn package_rust_macro_calls_preserve_bindings_in_disjoint_functions() {
    let source = r"
macro_rules! literal { () => { 3u16 } }
pub fn independent() -> u16 { literal!() }

pub fn choose(parameter: u16) -> u16 {
    let local = parameter;
    let mut kept = local;
    kept += 1;
    local
}

pub fn opaque(input: u16) -> u16 {
    let hidden = input;
    literal!();
    hidden
}
";
    let full = analyze(source);
    let parameter = declaration_at(&full, source, "parameter: u16");
    let local = declaration_at(&full, source, "local = parameter");
    let established = declaration_at(&full, source, "kept = local");
    assert!(established.symbol.as_str().ends_with("/kept%23explicit0"));
    let plain = source.replace("literal!()", "3u16");
    let control = analyze(&plain);
    assert_eq!(
        declaration_at(&control, &plain, "parameter: u16").symbol,
        parameter.symbol
    );
    assert_eq!(
        declaration_at(&control, &plain, "local = parameter").symbol,
        local.symbol
    );
    for (written, target) in [("parameter;", parameter), ("local\n}", local)] {
        assert!(full.edges.iter().any(|edge| {
            edge.kinds == [EdgeKind::Reads]
                && edge.to == target.symbol
                && edge.from.as_str().ends_with("#choose")
                && edge
                    .occurrence
                    .as_ref()
                    .is_some_and(|occurrence| occurrence.range.start == position(source, written))
        }));
    }
    assert!(full.declarations.iter().all(|row| {
        row.range.start != position(source, "input: u16")
            && row.range.start != position(source, "hidden = input")
    }));
    let retained = full
        .declarations
        .iter()
        .filter(|row| row.symbol != parameter.symbol && row.symbol != local.symbol)
        .cloned()
        .collect::<Vec<_>>();
    let bounded = analyze_with_limits(
        source,
        ExactPackageLimits::new(2, 1 << 20)
            .with_declarations(u32::try_from(retained.len()).expect("declaration count"))
            .expect("room for existing declarations"),
    );
    assert_eq!(bounded.declarations, retained);

    let root_macro = format!(
        "macro_rules! marker {{ () => {{ const MARKER: u16 = 1; }} }} marker!();\n{source}"
    );
    assert!(
        analyze(&root_macro)
            .declarations
            .iter()
            .all(|row| { row.symbol != parameter.symbol && row.symbol != local.symbol })
    );
}

#[test]
fn package_rust_explicit_lets_keep_declarations_when_macro_output_is_opaque() {
    let source = "mod values { #[allow(non_upper_case_globals)] pub const constant: () = (); }
use values::*;
macro_rules! shadow { ($name:ident) => { let $name = 3u8; } }
pub fn choose() -> u8 {
    let constant = ();
    #[cfg(any())] let mut local = 0;
    let mut local = 1;
    {
        let mut local = 2;
        local += 1;
    }
    shadow!(local);
    local
}
";
    let full = analyze(source);
    let first = declaration_at(&full, source, "local = 1");
    let second = declaration_at(&full, source, "local = 2");
    assert_ne!(first.symbol, second.symbol);
    assert!(first.symbol.as_str().ends_with("/local%23explicit0"));
    assert!(second.symbol.as_str().ends_with("/local%23explicit1"));
    assert!(!first.public && !second.public);
    for excluded in ["constant = ();", "local = 0", "local);", "local\n}"] {
        assert!(
            full.declarations
                .iter()
                .all(|row| row.range.start != position(source, excluded))
        );
    }
    assert!(full.edges.iter().all(|edge| edge.kinds != [EdgeKind::Reads]
        || (edge.to != first.symbol && edge.to != second.symbol)));

    let previous = full
        .declarations
        .iter()
        .filter(|row| row.symbol != first.symbol && row.symbol != second.symbol)
        .cloned()
        .collect::<Vec<_>>();
    let bounded = analyze_with_limits(
        source,
        ExactPackageLimits::new(2, 1 << 20)
            .with_declarations(u32::try_from(previous.len()).expect("declaration count"))
            .expect("room for established declarations"),
    );
    assert_eq!(bounded.declarations, previous);
    assert!(
        full.edges
            .iter()
            .filter(|row| row.to != first.symbol && row.to != second.symbol)
            .all(|row| bounded.edges.contains(row))
    );
}

#[test]
fn package_rust_lsp_declarations_add_only_anchored_bindings_under_their_callable() {
    use crate::{RustLspDeclaration, RustLspDeclarationFile};
    use rift_core::{FileDigest, SourceRange};
    use rift_protocol::producer::{FactProducer, ProducerName, ProducerRevision};

    let source = "macro_rules! bind { ($name:ident) => { let $name = 1u8; } }
pub fn choose(pair: (u8, u8)) -> u8 {
    let (left, right) = pair;
    bind!(expanded);
    left + right + expanded
}
";
    let existing = analyze(source);
    let file = ProjectPath::new("src/lib.rs").expect("Rust source path");
    let observations = [
        ("pair:", 4, true),
        ("left,", 4, false),
        ("right)", 5, false),
        ("expanded);", 8, false),
        ("left +", 4, false),
        ("choose(", 6, false),
    ]
    .map(|(token, size, parameter)| {
        let start = position(source, token);
        RustLspDeclaration {
            range: SourceRange::new(start, start + size).expect("ranged token"),
            parameter,
        }
    });
    let producer = FactProducer {
        name: ProducerName::parse("rust-analyzer").expect("producer"),
        revision: ProducerRevision::parse("1.0.0").expect("revision"),
    };
    let limits = ExactPackageLimits::new(2, 1 << 20);
    let admit = |base: &mut PackagePublication, digest, limits| {
        PackageAnalyzer::admit_rust_lsp_declarations(
            base,
            &[RustLspDeclarationFile {
                path: &file,
                digest,
                declarations: &observations,
            }],
            &producer,
            limits,
        )
        .expect("complete owned binding admission")
    };
    let mut augmented = existing.clone();
    let wrong = admit(&mut augmented, FileDigest::of(b"other bytes"), limits);
    assert_eq!(wrong.admitted, 0);
    assert_eq!(augmented, existing);
    let digest = FileDigest::of(source.as_bytes());
    assert_eq!(admit(&mut augmented, digest, limits).admitted, 3);

    for token in &observations[..3] {
        let record = augmented
            .declarations
            .iter()
            .find(|decl| decl.range.start == token.range.start())
            .expect("exact token declaration");
        assert_eq!(record.range.end, token.range.end());
        assert!(!record.public && record.source_complete);
        let object = augmented
            .objects
            .iter()
            .find(|object| object.fqdn.as_ref() == Some(&record.symbol))
            .expect("binding object");
        assert!(
            object
                .container
                .as_ref()
                .is_some_and(|container| container.as_str().ends_with("#choose"))
        );
        assert!(object.document_local);
        assert_eq!(
            object.kinds,
            [if token.parameter {
                SymbolKind::Parameter
            } else {
                SymbolKind::Value
            }]
        );
    }
    assert_eq!(augmented.edges, existing.edges);
    assert!(
        existing
            .declarations
            .iter()
            .all(|row| augmented.declarations.contains(row))
    );
    assert_eq!(admit(&mut augmented, digest, limits).admitted, 0);
    let mut capped = existing.clone();
    let cap = limits
        .with_declarations(u32::try_from(existing.declarations.len()).expect("incumbent count"))
        .expect("incumbent bound");
    assert_eq!(admit(&mut capped, digest, cap).dropped_at_limit, 3);
    assert_eq!(capped, existing);
}

const SHARED_BINDING_SOURCE: &str = "
pub struct Row { pub member: u8 }
pub fn choose(value: Option<Row>) -> u8 {
    match value {
        Some(found) => { let Row { member } = found; member }
        None => 0,
    }
}
";

fn shared_rust_binding_publication() -> PackagePublication {
    const MODULES: &str = r#"
#[path = "shared.rs"]
pub mod left;
#[path = "shared.rs"]
pub mod right;
"#;
    fixture::package_result(
        ShippedLanguage::Rust,
        vec![
            ("src/lib.rs", MODULES),
            ("src/shared.rs", SHARED_BINDING_SOURCE),
        ],
        None,
    )
    .expect("checked shared Rust source")
    .into_parts()
    .0
}

#[test]
fn rust_shared_source_preserves_semantic_bindings_and_refuses_ambiguous_shorthand() {
    use crate::{RustLspDeclaration, RustLspDeclarationFile};
    use rift_core::{FileDigest, SourceRange};
    use rift_protocol::producer::{FactProducer, ProducerName, ProducerRevision};

    let base = shared_rust_binding_publication();
    let path = ProjectPath::new("src/shared.rs").expect("opened Rust source");
    let unit = base
        .units
        .iter()
        .find(|unit| unit.path.0 == path.as_str())
        .expect("one shared physical unit");
    let owners = base
        .declarations
        .iter()
        .filter(|row| row.unit == unit.unit && row.symbol.as_str().ends_with("#choose"))
        .collect::<Vec<_>>();
    let [first, other] = owners.as_slice() else {
        panic!("two checked callable owners");
    };
    assert_eq!(first.range, other.range);
    assert_ne!(first.symbol, other.symbol);

    let token = |text, width, parameter| {
        let start = position(SHARED_BINDING_SOURCE, text);
        RustLspDeclaration {
            range: SourceRange::new(start, start + width).expect("exact token range"),
            parameter,
        }
    };
    let ordinary = [token("value:", 5, true), token("found)", 5, false)];
    let shorthand = [token("member }", 6, false)];
    assert!(base.declarations.iter().all(|row| row.unit != unit.unit
        || row.range.start != shorthand[0].range.start()
        || row.range.end != shorthand[0].range.end()));
    let producer = FactProducer {
        name: ProducerName::parse("rust-analyzer").expect("producer"),
        revision: ProducerRevision::parse("1.0.0").expect("revision"),
    };
    let limits = ExactPackageLimits::new(2, 1 << 20);
    let observation = |declarations| {
        [RustLspDeclarationFile {
            path: &path,
            digest: FileDigest::of(SHARED_BINDING_SOURCE.as_bytes()),
            declarations,
        }]
    };
    let mut held = base.clone();
    let refused = PackageAnalyzer::admit_rust_lsp_shorthand_declarations(
        &mut held,
        &observation(&shorthand),
        &producer,
        limits,
    )
    .expect("normal shorthand admission");
    assert_eq!(refused.admitted, 0);
    assert_eq!(held, base);
    let mut augmented = base.clone();
    let result = PackageAnalyzer::admit_rust_lsp_declarations(
        &mut augmented,
        &observation(&ordinary),
        &producer,
        limits,
    )
    .expect("normal semantic token admission");
    assert_eq!(result.admitted, 2);
    for token in &ordinary {
        let row = augmented
            .declarations
            .iter()
            .find(|row| {
                row.unit == unit.unit
                    && row.range.start == token.range.start()
                    && row.range.end == token.range.end()
            })
            .expect("same physical binding");
        let object = augmented
            .objects
            .iter()
            .find(|object| object.fqdn.as_ref() == Some(&row.symbol))
            .expect("binding object");
        assert_eq!(object.container.as_ref(), Some(&first.symbol));
    }
    assert_eq!(augmented.units, base.units);
    assert_eq!(augmented.edges, base.edges);
    assert!(
        base.declarations
            .iter()
            .all(|row| augmented.declarations.contains(row))
    );
    let cap = limits
        .with_declarations(u32::try_from(base.declarations.len()).expect("declaration count"))
        .expect("capacity for incumbent declarations");
    let dropped = PackageAnalyzer::admit_rust_lsp_declarations(
        &mut held,
        &observation(&ordinary),
        &producer,
        cap,
    )
    .expect("capped semantic token admission");
    assert_eq!(dropped.dropped_at_limit, 2);
    assert_eq!(held, base);
}

#[test]
fn package_rust_value_paths_read_direct_arguments_without_replacing_calls() {
    let source = "pub mod limits { pub const MAXIMUM: u8 = 2; }
pub fn leaf() -> u8 { 1 }
pub fn consume(number: u8, pending: fn() -> u8) -> u8 { number + pending() }
pub fn run() -> u8 { consume(limits::MAXIMUM, leaf) }
pub fn shadow(leaf: fn() -> u8) -> u8 { consume(0, leaf) }
#[cfg(any())]
pub fn inactive() -> u8 { consume(limits::MAXIMUM, leaf) }
";
    let source = &format!("{source}\npub fn bulk() {{ {} }}", "leaf(); ".repeat(128));
    let full = analyze(source);
    let argument_reads = |edge: &rift_protocol::index::StoredEdge| {
        edge.kinds == [EdgeKind::Reads]
            && edge.from.as_str().ends_with("#run")
            && (edge.to.as_str().ends_with("/limits#MAXIMUM")
                || edge.to.as_str().ends_with("#leaf"))
    };
    for (written, target, span) in [
        ("MAXIMUM, leaf", "/limits#MAXIMUM", 7),
        ("leaf) }", "#leaf", 4),
    ] {
        assert!(full.edges.iter().any(|edge| {
            let start = position(source, written);
            argument_reads(edge)
                && edge.to.as_str().ends_with(target)
                && edge
                    .occurrence
                    .as_ref()
                    .is_some_and(|site| site.range.start == start && site.range.end == start + span)
        }));
    }
    assert!(full.edges.iter().any(|edge| {
        edge.kinds == [EdgeKind::Calls]
            && edge.from.as_str().ends_with("#run")
            && edge.to.as_str().ends_with("#consume")
    }));
    assert!(full.edges.iter().all(|edge| {
        edge.kinds != [EdgeKind::Reads]
            || !(edge.from.as_str().ends_with("#inactive")
                || (edge.from.as_str().ends_with("#shadow")
                    && edge.to.as_str().ends_with("#leaf")
                    && !edge.to.as_str().contains("#shadow/")))
    }));
    let established = full
        .edges
        .iter()
        .filter(|edge| !argument_reads(edge))
        .cloned()
        .collect::<Vec<_>>();
    let bounded = analyze_with_limits(
        source,
        ExactPackageLimits::new(2, 1 << 20)
            .with_edges(established.len())
            .expect("existing edge capacity"),
    );
    assert_eq!(bounded.edges, established);
}

#[test]
fn package_rust_grouped_imports_keep_written_qualifiers_and_terminal_imports() {
    const SOURCE: &str = concat!(
        "pub mod serial { pub mod wire {\n",
        "    pub struct Code; pub struct Marker; pub struct Late; pub struct Base;\n",
        "} }\n",
        "use crate::serial::{wire::Code, wire::Marker};\n",
        "pub use self::serial::{wire::Base as Public};\n",
        "pub mod nested { pub use super::serial::{wire::Late as Local}; }\n",
        "#[cfg(any())]\n",
        "use crate::serial::{wire::Code as Inactive};\n",
        "pub fn run(_: Code, _: Marker) {}\n",
    );
    let full = analyze(SOURCE);
    let mut expected = std::collections::BTreeSet::new();
    for (path, qualifiers) in [
        (
            "crate::serial::{wire::Code, wire::Marker}",
            &[
                ("crate", ""),
                ("serial", "/serial"),
                ("wire::Code", "/serial/wire"),
                ("wire::Marker", "/serial/wire"),
            ][..],
        ),
        (
            "self::serial::{wire::Base as Public}",
            &[
                ("self", ""),
                ("serial", "/serial"),
                ("wire", "/serial/wire"),
            ],
        ),
        (
            "super::serial::{wire::Late as Local}",
            &[
                ("super", ""),
                ("serial", "/serial"),
                ("wire", "/serial/wire"),
            ],
        ),
    ] {
        let start = position(SOURCE, path);
        for (token, suffix) in qualifiers {
            let offset = start + position(path, token);
            let spelling = token.split("::").next().expect("qualifier spelling");
            let stop = offset + u64::try_from(spelling.len()).expect("token bytes");
            assert!(expected.insert((offset, stop, format!("{ROOT}{suffix}"))));
        }
    }

    let qualifier = |edge: &rift_protocol::index::StoredEdge| {
        edge.kinds == [EdgeKind::Reads]
            && edge.occurrence.as_ref().is_some_and(|site| {
                let end = position(SOURCE, "pub fn run");
                let start = position(SOURCE, "use crate::");
                site.range.start >= start && site.range.end <= end
            })
    };
    let actual = full
        .edges
        .iter()
        .filter(|edge| qualifier(edge))
        .map(|edge| {
            let site = edge.occurrence.as_ref().expect("written qualifier");
            (
                site.range.start,
                site.range.end,
                edge.to.as_str().to_owned(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(actual.len(), expected.len(), "{actual:?}");
    assert_eq!(
        actual
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>(),
        expected
    );
    for terminal in ["Code", "Marker", "Base", "Late"] {
        assert!(full.edges.iter().any(|edge| {
            edge.kinds == [EdgeKind::Imports]
                && edge.to.as_str() == format!("{ROOT}/serial/wire#{terminal}")
        }));
    }
}
