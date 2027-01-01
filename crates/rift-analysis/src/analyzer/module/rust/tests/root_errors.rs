//! Addresses whose declarations survive parser recovery at the file root.

use super::*;

const TAILS: &[&str] = &[
    "pub fn draft() {\n    if true {\n}\n",
    "pub fn draft() {\n    match 1 {\n        _ => {}\n}\n",
    "pub fn draft() {",
    "impl X {",
    "struct S {",
];

#[test]
fn rust_retained_file_items_keep_addresses_below_an_error_root() {
    for tail in TAILS {
        let source = format!("pub fn leaf() {{}}\n{tail}");
        let found = selected_anchors(
            &[("Cargo.toml", MANIFEST)],
            &[("src/lib.rs", "pub mod a;"), ("src/a.rs", &source)],
            None,
            false,
        );
        assert_eq!(
            found["src/a.rs"]["leaf"].as_str(),
            "rift://symbol/rust/crate_root/a#leaf",
            "{tail}"
        );
    }
}

#[test]
fn rust_retained_module_lines_keep_the_other_crate_files_addressed() {
    for tail in TAILS {
        let source = format!("pub mod a;\npub mod c;\n{tail}");
        let found = selected_anchors(
            &[("Cargo.toml", MANIFEST)],
            &[
                ("src/lib.rs", &source),
                ("src/a.rs", "pub fn leaf() {}"),
                ("src/c.rs", "pub fn user() { crate::a::leaf() }"),
            ],
            None,
            false,
        );
        assert_eq!(
            found["src/a.rs"]["leaf"].as_str(),
            "rift://symbol/rust/crate_root/a#leaf",
            "{tail}"
        );
        assert_eq!(
            found["src/c.rs"]["user"].as_str(),
            "rift://symbol/rust/crate_root/c#user",
            "{tail}"
        );
    }
}

#[test]
fn rust_readable_modules_after_an_isolated_error_keep_addresses() {
    let found = selected_anchors(
        &[("Cargo.toml", MANIFEST)],
        &[
            ("src/lib.rs", "pub mod a;\npub fn draft =\npub mod c;\n"),
            ("src/a.rs", "pub fn leaf() {}"),
            ("src/c.rs", "pub fn user() {}"),
        ],
        None,
        false,
    );
    assert_eq!(
        found["src/c.rs"]["user"].as_str(),
        "rift://symbol/rust/crate_root/c#user"
    );
}

#[test]
fn rust_an_unread_module_line_does_not_assign_a_module_path() {
    let found = selected_anchors(
        &[("Cargo.toml", MANIFEST)],
        &[
            ("src/lib.rs", "pub mod a;\npub mod ;\n"),
            ("src/a.rs", "pub fn leaf() {}"),
            ("src/c.rs", "pub fn user() {}"),
        ],
        None,
        false,
    );
    assert_eq!(
        found["src/a.rs"]["leaf"].as_str(),
        "rift://symbol/rust/crate_root/a#leaf"
    );
    assert!(!found.contains_key("src/c.rs"));
}

#[test]
fn rust_a_damaged_body_keeps_the_cargo_root_address() {
    let prepared = prepared_package(&[
        ("src/lib.rs", "pub mod a;\npub fn draft() { if true {}\n"),
        ("src/a.rs", "pub fn leaf() {}\n"),
    ]);
    assert_eq!(prepared.rust_package_roots.len(), 1);
    let (path, address) = prepared
        .rust_package_roots
        .first_key_value()
        .expect("captured Cargo root");
    assert_eq!(path, "src/lib.rs");
    assert_eq!(address.as_str(), "rift://symbol/rust/crate_root");
}
