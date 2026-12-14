use super::*;
use crate::{PackageImportRootOrigin, PackageSource};
use rift_core::{ProjectPath, SourceUnitId};
use rift_syntax::{PythonSyntaxProvider, SyntaxProvider, SyntaxSource};

fn anchors(text: &str, parsed: &str, captured: bool) -> BTreeMap<String, SymbolFqdn> {
    let path = ProjectPath::new("main.py").expect("selected source");
    let file = tempfile::NamedTempFile::new().expect("captured file");
    std::fs::write(file.path(), text).expect("source bytes");
    let source_digest =
        rift_core::FileDigest::of_identity(rift_protocol::file_identity::FileIdentity::Stat(
            rift_protocol::file_identity::FileStat::of(
                &file.as_file().metadata().expect("source stat"),
            ),
        ));
    let package = crate::analyzer::fixture::identity();
    let unit = SourceUnitId::for_owner(package.namespace().expect("physical owner"), path.as_str())
        .expect("captured unit");
    let origin = crate::analyzer::fixture::origin(&package);
    let source = PackageSource::new(&path, text).with_file_digest(source_digest);
    let source = if captured {
        source
            .with_source_unit(&unit, &origin)
            .expect("captured source")
    } else {
        source
    };
    if !std::ptr::eq(text, parsed) {
        std::fs::write(file.path(), parsed).expect("changed syntax bytes");
    }
    let syntax_digest =
        rift_core::FileDigest::of_identity(rift_protocol::file_identity::FileIdentity::Stat(
            rift_protocol::file_identity::FileStat::of(
                &file.as_file().metadata().expect("syntax stat"),
            ),
        ));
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
            },
            limits,
        )
        .expect("syntax facts")
        .with_file_digest(syntax_digest)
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
