use super::*;
use crate::{PackageImportRootOrigin, PackageSource};
use rift_core::{ContributionOrigin, ProjectPath, SourcePath, SourceResolverId, SourceUnitId};
use rift_protocol::identity::SourceDigest;
use rift_protocol::read::{SourceKind, SourceLocation};
use rift_syntax::{PythonSyntaxProvider, SyntaxProvider, SyntaxSource};
use sha2::{Digest as _, Sha256};

fn anchors(text: &str, parsed: &str, captured: bool) -> BTreeMap<String, SymbolFqdn> {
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
    let digest =
        SourceDigest::parse(&data_encoding::HEXLOWER.encode(&Sha256::digest(text.as_bytes())))
            .expect("complete digest");
    let source =
        PackageSource::new(&path, text).with_identity(rift_core::FileDigest::of(text.as_bytes()));
    let source = if captured {
        source
            .with_captured_source_unit(&unit, &origin, &original, &digest)
            .expect("checked immutable bytes")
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
                identity: Some(rift_core::FileDigest::of(parsed.as_bytes())),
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
    identity_anchors_with_roots(
        &input,
        &syntax,
        path.as_str(),
        source,
        &roots,
        &BTreeSet::new(),
    )
}

#[test]
fn python_captured_and_uncaptured_digest_keep_identical_unique_identity() {
    let text = "def beacon():\n    return 1\n";
    let ordinary = anchors(text, text, false);
    assert_eq!(ordinary.len(), 2);
    assert_eq!(anchors(text, text, true), ordinary);
    let identity = SymbolFqdn::parse(ordinary["beacon"].as_str()).expect("canonical identity");
    assert_eq!(identity.namespace(), SymbolNamespace::Local);
}

#[test]
fn python_cached_digest_rejects_facts_from_different_bytes() {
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
            .map(SymbolFqdn::as_str)
            .collect::<Vec<_>>(),
        [
            "rift://symbol/local/~/python/main",
            "rift://symbol/local/~/python/main#beacon"
        ]
    );
}

#[test]
fn python_captured_digest_keeps_module_for_malformed_source_facts() {
    let malformed = "def beacon(\n";
    let ordinary = anchors(malformed, malformed, false);
    assert_eq!(anchors(malformed, malformed, true), ordinary);
    assert_eq!(
        ordinary.keys().map(String::as_str).collect::<Vec<_>>(),
        ["."]
    );
    assert_eq!(ordinary["."].as_str(), "rift://symbol/local/~/python/main");
}
use rift_protocol::identity::SymbolNamespace;
use rift_syntax::SyntaxLimits;
