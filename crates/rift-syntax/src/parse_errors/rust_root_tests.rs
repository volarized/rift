//! Only declarations with a known file scope survive an ERROR root.

use super::*;
use crate::{RustSyntaxProvider, SyntaxProvider};
use rift_core::ProjectPath;

fn invalid(text: &str) -> (crate::SyntaxDocument, BTreeSet<ByteRange>) {
    let path = ProjectPath::new("src/lib.rs").expect("source path");
    let source = SyntaxSource {
        path: &path,
        text,
        identity: None,
    };
    let provider = RustSyntaxProvider::default();
    let document = provider
        .analyze(source, SyntaxLimits::DEFAULT)
        .expect("parsed source");
    let ranges = document
        .facts()
        .symbols()
        .iter()
        .map(|symbol| symbol.item_range)
        .collect::<Vec<_>>();
    let invalid = provider
        .invalid_declarations(source, SyntaxLimits::DEFAULT, &ranges)
        .expect("validation");
    (document, invalid)
}

#[test]
fn rust_error_root_preserves_closed_file_declarations() {
    let text = "pub fn leaf() {}\npub fn draft() { if true {}\n";
    let (document, invalid) = invalid(text);
    let leaf = document
        .symbols()
        .iter()
        .find(|symbol| symbol.name == "leaf")
        .expect("retained leaf");
    assert!(!invalid.contains(&leaf.item_range));
}

#[test]
fn rust_an_item_inside_an_unclosed_root_scope_has_no_address() {
    let text =
        "pub fn leaf() {}\npub fn draft() { if true {}\npub fn hidden() {}\npub mod child;\n";
    let (document, invalid) = invalid(text);
    for name in ["hidden", "child"] {
        let symbol = document
            .symbols()
            .iter()
            .find(|symbol| symbol.name == name)
            .expect("retained inner item");
        assert!(invalid.contains(&symbol.item_range), "{name}");
    }
    let leaf = document
        .symbols()
        .iter()
        .find(|symbol| symbol.name == "leaf")
        .expect("retained file item");
    assert!(!invalid.contains(&leaf.item_range));
}

/// Its place is known: the function that holds it is read, and only a statement is not.
#[test]
fn rust_an_item_held_inside_a_damaged_function_keeps_its_address() {
    let text = "pub fn leaf() {}\npub fn draft() { let x = ; pub fn hidden() {} }\n";
    let (document, invalid) = invalid(text);
    let hidden = document
        .symbols()
        .iter()
        .find(|symbol| symbol.name == "hidden")
        .expect("retained nested function");
    assert_eq!(hidden.container.as_deref(), Some("draft"));
    assert!(!invalid.contains(&hidden.item_range));
}

#[test]
fn rust_braces_in_literals_comments_and_macros_open_no_scope() {
    let text = "pub const OPEN: &str = \"{\";\npub const RAW: &str = r#\"{ [\"#;\n\
        pub const MARK: char = '{';\n/* { */ // {\n\
        macro_rules! nest { () => { mod made {} }; }\nnest! { { ( ) } }\n\
        pub fn life<'a>(text: &'a str) -> &'a str { text }\npub mod child;\n\
        pub fn draft() { if true {}\npub mod hidden;\n";
    let (document, invalid) = invalid(text);
    for (name, refused) in [
        ("OPEN", false),
        ("RAW", false),
        ("MARK", false),
        ("life", false),
        ("child", false),
        ("hidden", true),
    ] {
        let symbol = document
            .symbols()
            .iter()
            .find(|symbol| symbol.name == name)
            .expect("retained item");
        assert_eq!(invalid.contains(&symbol.item_range), refused, "{name}");
    }
}
