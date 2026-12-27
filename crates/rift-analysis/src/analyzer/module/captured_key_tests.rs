use super::*;
use crate::{PackageImportRootOrigin, PackageSource};
use rift_core::{ContributionOrigin, ProjectPath, SourcePath, SourceResolverId, SourceUnitId};
use rift_protocol::read::{SourceKind, SourceLocation};
use rift_syntax::{PythonSyntaxProvider, SyntaxProvider, SyntaxSource};

fn anchors(
    text: &'static str,
    parsed: &'static str,
    captured: bool,
) -> BTreeMap<String, SymbolAddress> {
    let fixture_file_key_1 = crate::test_capture::static_key(text);
    let fixture_file_key_2 = crate::test_capture::static_key(parsed);
    let path = ProjectPath::new("main.py").expect("selected source");
    let original =
        SourcePath::new("typeshed-0123456789abcdef0123456789abcdef01234567/stdlib/main.pyi")
            .expect("original member");
    let unit = SourceUnitId::new(
        SourceResolverId::new("external").expect("resolver"),
        original.clone(),
    )
    .expect("captured unit");
    let origin = ContributionOrigin::new(Some(SourceLocation::External {}), SourceKind::Authored)
        .expect("captured origin");
    let source = PackageSource::new(&path, text).with_identity(&fixture_file_key_1);
    let source = if captured {
        source
            .with_captured_source_unit(&unit, &origin, &original)
            .expect("captured source")
    } else {
        source
    };
    let files = [source];
    let roots = [PackageImportRoot::new(
        None,
        vec!["main".to_owned()],
        PackageImportRootOrigin::PyModules,
    )
    .expect("explicit module")];
    let provider = PythonSyntaxProvider::default();
    let limits = SyntaxLimits::default();
    let syntax = provider
        .analyze(
            SyntaxSource {
                path: &path,
                text: parsed,
                identity: Some(&fixture_file_key_2),
            },
            limits,
        )
        .expect("syntax facts")
        .into_facts();
    let owner = SymbolNamespace::Local;
    let input = ModulePlacementInput::workspace(
        &owner,
        provider.language(),
        &files,
        &[],
        &roots,
        (
            1,
            u64::try_from(text.len()).expect("source bytes").max(1),
            limits,
        ),
    )
    .expect("captured namespace");
    python_file_module(
        &input,
        &syntax,
        source,
        &roots,
        &BTreeSet::new(),
        &BTreeSet::new(),
    )
    .map_or_else(BTreeMap::new, |module| {
        python_anchors(&input, &syntax, source, &module, None)
    })
}

#[test]
fn python_captured_and_uncaptured_file_key_keep_identical_unique_identity() {
    let text = "def beacon():\n    return 1\n";
    let ordinary = anchors(text, text, false);
    assert_eq!(ordinary.len(), 2);
    assert_eq!(anchors(text, text, true), ordinary);
    SymbolAddress::parse(ordinary["beacon"].as_str()).expect("canonical identity");
}

#[test]
fn python_cached_file_key_rejects_facts_from_different_bytes() {
    let text = "def beacon():\n    return 1\n";
    let changed = "def beacon():\n    return 2\n";
    assert!(anchors(text, changed, true).is_empty());
    assert!(anchors(text, changed, false).is_empty());
    assert_eq!(anchors(changed, changed, true).len(), 2);
}

#[test]
fn python_repeated_declarations_share_one_identity() {
    let text = "def beacon():\n    return 1\ndef beacon():\n    return 2\n";
    let ordinary = anchors(text, text, false);
    let captured = anchors(text, text, true);
    assert_eq!(ordinary, captured);
    assert_eq!(
        ordinary.len(),
        2,
        "both declarations spell one qualified name"
    );
    let identities = captured.values().collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        identities
            .into_iter()
            .map(SymbolAddress::as_str)
            .collect::<Vec<_>>(),
        [
            "rift://symbol/python/main",
            "rift://symbol/python/main#beacon"
        ]
    );
}

#[test]
fn python_captured_file_key_keeps_module_for_malformed_source_facts() {
    let malformed = "def beacon(\n";
    let ordinary = anchors(malformed, malformed, false);
    assert_eq!(anchors(malformed, malformed, true), ordinary);
    assert_eq!(
        ordinary.keys().map(String::as_str).collect::<Vec<_>>(),
        ["."]
    );
    assert_eq!(ordinary["."].as_str(), "rift://symbol/python/main");
}
use rift_protocol::identity::SymbolNamespace;
use rift_syntax::SyntaxLimits;
