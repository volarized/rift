//! Damaged Rust files retain the addresses and calls of the rest of their crate.

use super::*;

const ROOT: &str = "pub mod a;\npub mod c;\n";
const CALLEE: &str = "pub fn leaf() {}\n";
const USER: &str = "pub fn user() { crate::a::leaf() }\n";
const TAILS: &[&str] = &[
    "pub fn draft() {\n    if true {\n}\n",
    "pub fn draft() {\n    match 1 {\n        _ => {}\n}\n",
    "pub fn draft() {",
    "impl X {",
    "struct S {",
];

fn assert_user_call(view: &WorkspaceSemantics) {
    let calls = view
        .static_uses()
        .filter(|used| used.kind == rift_protocol::read::EdgeKind::Calls)
        .collect::<Vec<_>>();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert!(
        matches!(&calls[0].target, rift_provider::NormalizedTarget::Symbol(identity)
        if identity.as_str() == "rift://symbol/rust/kit/a#leaf")
    );
}

#[test]
fn rust_break_second_edit_and_repair_equal_cold_publications() {
    let manifest = ProjectPath::new("Cargo.toml").expect("manifest path");
    let metadata = [PackageSource::new(
        &manifest,
        "[package]\nname='kit'\nversion='0.1.0'\nedition='2024'\n",
    )];
    let lib = source_file("src/lib.rs", ROOT);
    let a = source_file("src/a.rs", CALLEE);
    let c = source_file("src/c.rs", USER);
    for (path, healthy) in [("src/lib.rs", ROOT), ("src/a.rs", CALLEE)] {
        for tail in TAILS {
            let mut previous = project_with_metadata(&[&lib, &a, &c], &metadata, 1, None);
            for (revision, source) in (2..).zip([
                format!("{healthy}{tail}"),
                format!("{healthy}{tail}\n    // editing\n"),
                healthy.to_owned(),
            ]) {
                let edited = source_file(path, &source);
                let files = if path == "src/lib.rs" {
                    [&edited, &a, &c]
                } else {
                    [&lib, &edited, &c]
                };
                let warm = project_with_metadata(&files, &metadata, revision, Some(&previous));
                let cold = project_with_metadata(&files, &metadata, revision, None);
                assert_eq!(warm.graph().records(), cold.graph().records(), "{source}");
                assert_eq!(warm.graph().edges(), cold.graph().edges(), "{source}");
                assert_same_uses(&warm, &cold);
                assert_eq!(static_outputs(&warm), static_outputs(&cold), "{source}");
                assert_user_call(&warm);
                assert_eq!(
                    rust_preparation(&warm).read_again(rust_preparation(&previous)),
                    [path],
                    "{source}"
                );
                previous = warm;
            }
        }
    }
}
