//! A retained Rust walk validates the same declaration ranges as a cold parse.

use super::declaration_tests::parse;
use super::*;
use crate::HeldTree;
use rift_core::{FileKey, ProjectPath};

#[test]
fn rust_error_root_facts_follow_break_second_edit_and_repair() {
    let provider = RustSyntaxProvider::default();
    let path = ProjectPath::new("src/lib.rs").expect("path");
    let healthy = "pub mod a;\npub fn leaf() {}\n";
    for tail in [
        "pub fn draft() { if true {}\n",
        "pub fn draft() { match 1 { _ => {} }\n",
    ] {
        let mut held = HeldTree::default();
        for (revision, text) in [
            healthy.to_owned(),
            format!("{healthy}{tail}"),
            format!("{healthy}{tail}\n// editing\n"),
            healthy.to_owned(),
        ]
        .iter()
        .enumerate()
        {
            let key = FileKey::released(
                "fixture".to_owned(),
                revision.to_string(),
                "source".to_owned(),
            );
            let source = SyntaxSource {
                path: &path,
                text,
                identity: Some(&key),
            };
            let warm = provider
                .analyze_held(source, SyntaxLimits::DEFAULT, &mut held)
                .expect("held parse");
            let cold = provider
                .analyze(source, SyntaxLimits::DEFAULT)
                .expect("cold parse");
            assert_eq!(warm.facts(), cold.facts(), "{text}");
            assert_eq!(
                warm.facts()
                    .invalid_declarations(source, SyntaxLimits::DEFAULT),
                cold.facts()
                    .invalid_declarations(source, SyntaxLimits::DEFAULT),
                "{text}"
            );
            let encoded = warm.facts().encode().expect("stored facts");
            let restored =
                crate::SyntaxFacts::decode(text, key.clone(), SyntaxLimits::DEFAULT, &encoded)
                    .expect("restored facts");
            assert_eq!(&restored, cold.facts(), "{text}");
            assert_eq!(
                restored.invalid_declarations(source, SyntaxLimits::DEFAULT),
                cold.facts()
                    .invalid_declarations(source, SyntaxLimits::DEFAULT),
                "{text}"
            );
        }
    }
}

#[test]
fn unfinished_function_leaves_earlier_calls_readable() {
    let text = "fn leaf() {} fn run() { leaf(); } pub(crate) fn draft() {";
    let doc = parse(text);
    let facts = doc.facts().static_facts().expect("static facts");
    let call = text.rfind("leaf").expect("call") as u64;
    assert!(doc.has_errors());
    assert!(
        facts
            .unsupported_bindings()
            .iter()
            .all(|range| !range.contains(call))
    );
}
