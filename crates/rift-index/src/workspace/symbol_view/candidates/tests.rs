use super::*;
use rift_core::{
    ContributionOrigin, ContributionReference, IndexRevision, Language, PortableSymbolFacts,
    ProviderId, ProviderRevision, ProviderSymbolId, SourceApplicability, SourceKind,
    SourceRevision, TreeRevision,
};
use rift_protocol::{
    read::{Documentation, DocumentationFormat, ExactKind},
    symbol_read::{SymbolCandidatesParams, SymbolCandidatesResult},
};
use rift_provider::{Normalizer, ProviderPublication, PublicationLimits, PublicationSet};
use std::sync::Arc;

fn graph(rows: Vec<Contribution>) -> NormalizedGraph {
    let publication = ProviderPublication::new(
        ProviderId::new("candidate.tests").expect("provider"),
        ProviderRevision::new(1).expect("revision"),
        rows,
        PublicationLimits::default(),
    )
    .expect("publication");
    let publications = Arc::new(
        PublicationSet::empty(PublicationLimits::default())
            .replaced(publication)
            .expect("set"),
    );
    Normalizer::normalize(
        IndexRevision::new(1).expect("index"),
        SourceRevision::new(1).expect("source"),
        TreeRevision::new(1).expect("tree"),
        &publications,
        None,
    )
    .expect("graph")
}
fn row(
    owner: &str,
    member: &str,
    uri: &str,
    language: &str,
    binding: &[(&str, &str)],
) -> Contribution {
    let facts = PortableSymbolFacts::new(
        Language::from_identity_segment(language).expect("language"),
        "parse",
        "Parser.parse",
        ExactKind("method".into()),
    )
    .signatures(vec![
        serde_json::from_value(serde_json::json!({"display":member,"language":language}))
            .expect("signature"),
    ])
    .documentation(vec![Documentation {
        format: DocumentationFormat::Plain,
        text: "Provider documentation.".into(),
    }]);
    Contribution::builder(
        ContributionKey::new(
            ProviderId::new("candidate.tests").expect("provider"),
            ProviderRevision::new(1).expect("revision"),
            ProviderSymbolId::new(member).expect("member"),
        ),
        SourceApplicability::Independent,
        facts,
        ContributionOrigin::new(None, SourceKind::Synthetic).expect("origin"),
    )
    .identity_anchor(SymbolFqdn::parse(owner).expect("owner"))
    .candidate_binding(
        SymbolBinding::new(
            binding
                .iter()
                .map(|(key, value)| ((*key).into(), (*value).into()))
                .collect(),
        )
        .expect("full binding"),
    )
    .source_address(SourceAddress::parse(uri).expect("origin address"))
    .build()
    .expect("admitted contribution")
}
#[test]
fn admitted_java_overloads_and_jpms_bindings_keep_candidates_and_graph_identity() {
    let owner = "rift://symbol/local/~/java/com/acme/util#Parser/parse";
    let uri = "rift://source?namespace=local&key=Parser.parse";
    let rows = [
        ("reader", "parse(int)"),
        ("reader", "parse(String)"),
        ("writer", "parse(int)"),
    ]
    .map(|(module, signature)| {
        row(
            owner,
            &format!("{module}.{signature}"),
            uri,
            "java",
            &[
                ("module", module),
                ("graph", "one"),
                ("signature", signature),
            ],
        )
    });
    let graph = graph(Vec::from(rows));
    assert_eq!(graph.record_count(), 3);
    let request:SymbolCandidatesParams=serde_json::from_value(serde_json::json!({"fqdn":"rift://symbol/java/com/acme/util#Parser/parse","include":["signatures"]})).expect("request");
    let catalog = catalog(&graph, Some(&request.fqdn), true, &BTreeMap::new()).expect("catalog");
    let SymbolCandidatesResult::Candidates { candidates, .. } = catalog.read(&request) else {
        panic!("candidates")
    };
    assert_eq!(candidates.len(), 3);
    assert!(
        candidates
            .iter()
            .all(|candidate| candidate.sources[0].uri.to_string() == uri)
    );
    let mut selected = request.clone();
    selected.source = Some(candidates[0].sources[0].uri.clone());
    selected.binding = candidates[0].binding.clone();
    let identities = catalog.identities(&selected).expect("stable selection");
    assert_eq!(identities.len(), 1);
    let members = catalog
        .candidate_contributions(identities[0])
        .collect::<Vec<_>>();
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].member(), identities[0].member());
    assert_eq!(identities[0].owner().as_str(), owner);
    let contribution = graph
        .record_for(identities[0].member())
        .expect("continued candidate");
    assert_eq!(contribution.contributions().len(), 1);
    assert_eq!(catalog.contributions().count(), 3);
}
#[test]
fn admitted_fileless_origins_keep_namespace_and_requested_metadata() {
    let uri = "rift://source?namespace=stdlib&runtime=cpython&revision=3.14.0&key=builtins.parse";
    let graph = graph(vec![row(
        "rift://symbol/stdlib/cpython/~/python/builtins#parse",
        "builtins.parse",
        uri,
        "python",
        &[],
    )]);
    let request:SymbolCandidatesParams=serde_json::from_value(serde_json::json!({"fqdn":"rift://symbol/python/builtins#parse","source":uri,"include":["signatures","documentation"]})).expect("request");
    let catalog = catalog(&graph, Some(&request.fqdn), true, &BTreeMap::new()).expect("catalog");
    let SymbolCandidatesResult::Candidates { candidates, .. } = catalog.read(&request) else {
        panic!("fileless metadata")
    };
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].sources[0].uri.to_string(), uri);
    assert_eq!(
        candidates[0].sources[0].documentation[0].text,
        "Provider documentation."
    );
    assert_eq!(
        candidates[0].sources[0].origin.source_kind,
        SourceKind::Synthetic
    );
    assert_eq!(candidates[0].sources[0].signatures.len(), 1);
    let reference = ContributionReference::new(
        ProviderId::new("candidate.tests").expect("provider"),
        ProviderSymbolId::new("builtins.parse").expect("member"),
    );
    assert!(graph.record_for(&reference).is_some());
}

#[test]
fn established_identity_without_presentation_cannot_prove_absence() {
    let owner = SymbolFqdn::parse("rift://symbol/local/~/python/builtins#parse").expect("owner");
    let member = Contribution::fact_builder(
        ContributionKey::new(
            ProviderId::new("candidate.tests").expect("provider"),
            ProviderRevision::new(1).expect("revision"),
            ProviderSymbolId::new("parse").expect("member"),
        ),
        SourceApplicability::Independent,
        ContributionOrigin::new(None, SourceKind::Synthetic).expect("origin"),
    )
    .identity_anchor(owner)
    .build()
    .expect("admitted identity");
    let graph = graph(vec![member]);
    let request: SymbolCandidatesParams =
        serde_json::from_value(serde_json::json!({"fqdn":"rift://symbol/python/builtins#parse"}))
            .expect("request");
    let catalog = catalog(&graph, Some(&request.fqdn), true, &BTreeMap::new()).expect("catalog");
    assert!(matches!(
        catalog.read(&request),
        SymbolCandidatesResult::Unavailable {
            reason: rift_protocol::symbol_read::SymbolUnavailableReason::InsufficientCoverage,
            ..
        }
    ));
}

#[test]
fn resolved_typescript_declarations_group_with_javascript_implementation() {
    let root = tempfile::tempdir().expect("workspace");
    std::fs::write(
        root.path().join("package.json"),
        r#"{"name":"beacon","version":"1.0.0","main":"index.js","types":"index.d.ts"}"#,
    )
    .expect("metadata");
    std::fs::write(
        root.path().join("index.js"),
        "/** Implementation. */\nexport function open(path) {}\n",
    )
    .expect("implementation");
    std::fs::write(root.path().join("index.d.ts"), "export declare function open(path: string): void;\nexport declare function open(path: number): void;\n").expect("signatures");
    let index = WorkspaceIndex::build(
        root.path(),
        crate::WorkspaceIndexLimits::default(),
        &rift_core::SourceVisibility::default(),
        &rift_core::TextFileInclusion::default(),
    )
    .expect("index");
    let matched = index.symbols("open", 1).expect("declaration")[0];
    let assembled = index.assembled_symbol(matched).expect("symbol");
    let owner = assembled.identity().expect("owner");
    let address = rift_analysis::PackageAnalyzer::symbol_address(
        &owner
            .namespace()
            .with_registry(None)
            .expect("local namespace"),
        &owner.language(),
        &owner.path(),
    )
    .expect("address");
    let request: SymbolCandidatesParams = serde_json::from_value(
        serde_json::json!({"fqdn":address,"include":["signatures","documentation"]}),
    )
    .expect("request");
    let catalog = index.symbol_candidates(&request.fqdn).expect("catalog");
    let SymbolCandidatesResult::Candidates { candidates, .. } = catalog.read(&request) else {
        panic!("resolved declaration alias");
    };
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].sources.len(), 3);
    assert_eq!(
        candidates[0]
            .sources
            .iter()
            .map(|source| source.language.name.as_str())
            .collect::<std::collections::BTreeSet<_>>(),
        std::collections::BTreeSet::from(["javascript", "typescript"])
    );
}

#[test]
fn candidate_reads_match_cold_metadata_without_building_the_declaration_directory() {
    let root = tempfile::tempdir().expect("workspace");
    let path = root.path().join("index.ts");
    std::fs::write(&path, "/** Captured. */\nexport function open() {}\n").expect("source");
    let build = || {
        WorkspaceIndex::build(
            root.path(),
            crate::WorkspaceIndexLimits::default(),
            &rift_core::SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
        )
        .expect("index")
    };
    let index = build();
    let request: SymbolCandidatesParams = serde_json::from_value(serde_json::json!({"fqdn":"rift://symbol/typescript/index#open","include":["signatures","documentation"]})).expect("request");
    assert!(index.symbol_declarations.get().is_none());
    let held = index.symbol_candidates(&request.fqdn).expect("catalog");
    let answer = held.read(&request);
    let SymbolCandidatesResult::Candidates { candidates, .. } = &answer else {
        panic!("candidate metadata");
    };
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].sources[0].documentation[0].text, "Captured.");
    let cold = build();
    assert_eq!(
        answer,
        cold.symbol_candidates(&request.fqdn)
            .expect("cold catalog")
            .read(&request)
    );
    assert!(index.symbol_declarations.get().is_none());
    assert!(cold.symbol_declarations.get().is_none());
    std::fs::remove_file(path).expect("remove live source");
    assert_eq!(
        answer,
        index
            .symbol_candidates(&request.fqdn)
            .expect("captured catalog")
            .read(&request)
    );
    assert_eq!(answer, held.read(&request));
}

#[test]
fn incomplete_tsx_identity_coverage_refuses_semantic_typescript_absence() {
    let root = tempfile::tempdir().expect("workspace");
    let name = "n".repeat(rift_core::PROVIDER_SYMBOL_ID_BYTES_MAX + 1);
    std::fs::write(
        root.path().join("index.tsx"),
        format!("export function {name}() {{ return <div/>; }}\n"),
    )
    .expect("bounded source");
    let index = WorkspaceIndex::build(
        root.path(),
        crate::WorkspaceIndexLimits::default(),
        &rift_core::SourceVisibility::default(),
        &rift_core::TextFileInclusion::default(),
    )
    .expect("index");
    assert!(
        !index
            .files
            .values()
            .next()
            .expect("source")
            .syntax()
            .left_out_symbols()
            .is_empty()
    );
    let request: SymbolCandidatesParams =
        serde_json::from_value(serde_json::json!({"fqdn":"rift://symbol/typescript/index#absent"}))
            .expect("request");
    let result = index
        .symbol_candidates(&request.fqdn)
        .expect("catalog")
        .read(&request);
    assert!(matches!(
        result,
        SymbolCandidatesResult::Unavailable {
            reason: rift_protocol::symbol_read::SymbolUnavailableReason::InsufficientCoverage,
            ..
        }
    ));
    assert!(index.symbol_declarations.get().is_none());
    let captured = index.symbol_view().expect("captured view");
    assert_eq!(
        result,
        captured
            .symbol_candidates(&request.fqdn)
            .expect("captured catalog")
            .read(&request)
    );
}
