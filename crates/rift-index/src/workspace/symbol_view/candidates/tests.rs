use super::*;
use rift_core::{
    ContributionOrigin, ContributionReference, IndexRevision, Language, PortableSymbolFacts,
    ProviderId, ProviderRevision, ProviderSymbolId, SourceApplicability, SourceKind,
    SourceRevision, TreeRevision,
};
use rift_protocol::{
    identity::SymbolAddress,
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
    row_with_kind(owner, member, uri, language, binding, "method")
}
fn row_with_kind(
    owner: &str,
    member: &str,
    uri: &str,
    language: &str,
    binding: &[(&str, &str)],
    kind: &str,
) -> Contribution {
    contribution(owner, member, Some(uri), language, binding, kind)
}
/// A contribution, with the source address `uri` names when one is given.
fn contribution(
    owner: &str,
    member: &str,
    uri: Option<&str>,
    language: &str,
    binding: &[(&str, &str)],
    kind: &str,
) -> Contribution {
    let facts = PortableSymbolFacts::new(
        Language::from_identity_segment(language).expect("language"),
        "parse",
        "Parser.parse",
        ExactKind(kind.into()),
    )
    .signatures(vec![
        serde_json::from_value(serde_json::json!({"display":member,"language":language}))
            .expect("signature"),
    ])
    .documentation(vec![Documentation {
        format: DocumentationFormat::Plain,
        text: "Provider documentation.".into(),
    }]);
    let builder = Contribution::builder(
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
    );
    match uri {
        Some(uri) => builder.source_address(SourceAddress::parse(uri).expect("origin address")),
        None => builder,
    }
    .build()
    .expect("admitted contribution")
}

#[test]
fn typescript_enum_groups_require_full_bindings_and_keep_unrelated_kinds_separate() {
    let owner = "rift://symbol/local/~/typescript/index#Mode";
    let mut rows = Vec::new();
    for resolution in ["one", "two"] {
        for (member, kind) in [
            ("first", "enum"),
            ("second", "enum"),
            ("extension", "namespace"),
        ] {
            rows.push(row_with_kind(
                owner,
                &format!("{resolution}.{member}"),
                &format!("rift://source?namespace=local&key={member}"),
                "typescript",
                &[("module", "app"), ("resolution", resolution)],
                kind,
            ));
        }
    }
    for (member, kind, resolution) in [
        ("alias", "type", "one"),
        ("invalid.enum", "enum", "invalid"),
        ("invalid.class", "class", "invalid"),
    ] {
        rows.push(row_with_kind(
            owner,
            member,
            &format!("rift://source?namespace=local&key={member}"),
            "typescript",
            &[("module", "app"), ("resolution", resolution)],
            kind,
        ));
    }
    let graph = graph(rows);
    let request: SymbolCandidatesParams =
        serde_json::from_value(serde_json::json!({"fqdn":"rift://symbol/typescript/index#Mode"}))
            .expect("request");
    let catalog = complete_catalog(&graph, &request).expect("catalog");
    let SymbolCandidatesResult::Candidates { candidates, .. } = catalog.read(&request) else {
        panic!("candidates")
    };
    assert_eq!(candidates.len(), 5);
    let rows = complete_rows(&graph, &request.fqdn);
    assert_eq!(rows.len(), 9);
    for resolution in ["one", "two"] {
        let mut selected = request.clone();
        selected.binding = Some(
            SymbolBinding::new(BTreeMap::from([
                ("module".into(), "app".into()),
                ("resolution".into(), resolution.into()),
            ]))
            .expect("binding"),
        );
        selected.source =
            Some(SourceAddress::parse("rift://source?namespace=local&key=second").expect("source"));
        let SymbolCandidatesResult::Candidates { candidates, .. } = catalog.read(&selected) else {
            panic!("selected candidate")
        };
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].binding, selected.binding);
        assert_eq!(candidates[0].sources.len(), 1);
        let identities = selected_identities(&rows, &selected);
        assert_eq!(identities.len(), 1);
        let members = members_of(&rows, identities[0])
            .filter(|member| selected.accepts_source(&member.source().uri))
            .collect::<Vec<_>>();
        assert_eq!(members.len(), 1);
        assert_eq!(
            members[0].member().symbol().as_str(),
            format!("{resolution}.second")
        );
    }
    let mut partial = request;
    partial.binding = Some(
        SymbolBinding::new(BTreeMap::from([("module".into(), "app".into())]))
            .expect("partial binding"),
    );
    assert!(matches!(
        catalog.read(&partial),
        SymbolCandidatesResult::Unavailable {
            reason: rift_protocol::symbol_read::SymbolUnavailableReason::Selection,
            ..
        }
    ));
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
    let catalog = complete_catalog(&graph, &request).expect("catalog");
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
    let rows = complete_rows(&graph, &request.fqdn);
    let identities = selected_identities(&rows, &selected);
    assert_eq!(identities.len(), 1);
    let members = members_of(&rows, identities[0]).collect::<Vec<_>>();
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].member(), identities[0].member());
    assert_eq!(identities[0].owner().as_str(), owner);
    let contribution = graph
        .record_for(identities[0].member())
        .expect("continued candidate");
    assert_eq!(contribution.contributions().len(), 1);
    assert_eq!(rows.len(), 3);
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
    let catalog = complete_catalog(&graph, &request).expect("catalog");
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
    let catalog = complete_catalog(&graph, &request).expect("catalog");
    assert!(matches!(
        catalog.read(&request),
        SymbolCandidatesResult::Unavailable {
            reason: rift_protocol::symbol_read::SymbolUnavailableReason::NoResultsFound,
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
    let catalog = index.symbol_candidates(&request).expect("catalog");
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
fn typescript_enum_sources_and_namespace_keep_one_candidate_after_source_selection() {
    for namespace in [false, true] {
        let root = tempfile::tempdir().expect("workspace");
        let mut source =
            String::from("export enum Mode { One = 1 }\nexport enum Mode { Two = 2 }\n");
        if namespace {
            source.push_str("export namespace Mode { export const value = 3; }\n");
        }
        std::fs::write(root.path().join("index.ts"), source).expect("source");
        std::fs::write(
            root.path().join("other.ts"),
            "export enum Mode { Other = 4 }\n",
        )
        .expect("independent module");
        let index = WorkspaceIndex::build(
            root.path(),
            crate::WorkspaceIndexLimits::default(),
            &rift_core::SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
        )
        .expect("index");
        let request: SymbolCandidatesParams = serde_json::from_value(serde_json::json!({
            "fqdn":"rift://symbol/typescript/index#Mode", "include":["signatures"]
        }))
        .expect("request");
        let catalog = index.symbol_candidates(&request).expect("catalog");
        let SymbolCandidatesResult::Candidates {
            candidates,
            pagination,
            ..
        } = catalog.read(&request)
        else {
            panic!("enum candidate");
        };
        assert_eq!(candidates.len(), 1, "namespace={namespace}");
        assert_eq!(pagination.total, 1);
        assert_eq!(candidates[0].sources.len(), if namespace { 3 } else { 2 });
        let rows = index_rows(&index, &request.fqdn);
        let identities = selected_identities(&rows, &request);
        assert_eq!(identities.len(), 1);
        for source in &candidates[0].sources {
            let mut selected = request.clone();
            selected.source = Some(source.uri.clone());
            selected.binding = candidates[0].binding.clone();
            let answer = index
                .symbol_candidates(&selected)
                .expect("selected catalog")
                .read(&selected);
            assert_eq!(answer, catalog.read(&selected));
            let SymbolCandidatesResult::Candidates {
                candidates,
                pagination,
                ..
            } = &answer
            else {
                panic!("source-selected enum candidate");
            };
            assert_eq!(candidates.len(), 1);
            assert_eq!(pagination.total, 1);
            assert_eq!(
                candidates[0].sources.as_slice(),
                std::slice::from_ref(source)
            );
            assert_eq!(selected_identities(&rows, &selected), identities);
            let members = members_of(&rows, identities[0])
                .filter(|member| selected.accepts_source(&member.source().uri))
                .collect::<Vec<_>>();
            assert_eq!(members.len(), 1);
            assert_eq!(members[0].source().uri, source.uri);
            assert!(
                index
                    .normalized_graph()
                    .record_for(members[0].member())
                    .is_some()
            );
        }
    }
}

#[test]
fn candidate_reads_match_cold_metadata() {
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
    let held = index.symbol_candidates(&request).expect("catalog");
    let answer = held.read(&request);
    let SymbolCandidatesResult::Candidates { candidates, .. } = &answer else {
        panic!("candidate metadata");
    };
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].sources[0].documentation[0].text, "Captured.");
    let cold = build();
    assert_eq!(
        answer,
        cold.symbol_candidates(&request)
            .expect("cold catalog")
            .read(&request)
    );
    std::fs::remove_file(path).expect("remove live source");
    assert_eq!(
        answer,
        index
            .symbol_candidates(&request)
            .expect("captured catalog")
            .read(&request)
    );
    assert_eq!(answer, held.read(&request));
}

#[test]
fn successive_edits_project_only_the_records_each_edit_added() {
    let root = tempfile::tempdir().expect("workspace");
    let held = (0..12)
        .map(|i| format!("export function held{i}() {{}}"))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(root.path().join("a.ts"), held).expect("held source");
    for file in ["b", "c", "d"] {
        std::fs::write(
            root.path().join(format!("{file}.ts")),
            "export function close() {}\n",
        )
        .expect("source");
    }
    let build = || {
        WorkspaceIndex::build(
            root.path(),
            crate::WorkspaceIndexLimits::default(),
            &rift_core::SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
        )
        .expect("index")
    };
    let read = |index: &WorkspaceIndex, address: &str| {
        let request: SymbolCandidatesParams =
            serde_json::from_value(serde_json::json!({"fqdn": address})).expect("request");
        index
            .symbol_candidates(&request)
            .expect("catalog")
            .read(&request)
    };
    let found = |answer: SymbolCandidatesResult| matches!(answer, SymbolCandidatesResult::Candidates { candidates, .. } if candidates.len() == 1);
    let projected = || super::directory::PROJECTED.with(std::cell::Cell::get);
    let mut index = build();
    assert!(found(read(&index, "rift://symbol/typescript/b#close")));
    let root_segment = Arc::clone(&index.normalized_graph().record_segments()[0]);
    for (step, file) in ["b", "c", "d"].into_iter().enumerate() {
        let content = "export function shut() {}\n";
        std::fs::write(root.path().join(format!("{file}.ts")), content).expect("edit");
        let path = ProjectPath::new(format!("{file}.ts")).expect("path");
        let current = crate::FileRecord::Identity(crate::FileDigest::of(content.as_bytes()));
        let changes =
            crate::PathChanges::resolve([(path, Some(current))], |path| index.record(path));
        let edited = index.rebuilt(&changes).expect("rebuild");
        let before = projected();
        assert!(found(read(
            &edited,
            &format!("rift://symbol/typescript/{file}#shut")
        )));
        let segments = edited.normalized_graph().record_segments();
        assert_eq!(segments.len(), step + 2, "one layer per edit");
        assert!(Arc::ptr_eq(&segments[0], &root_segment));
        let added = segments.last().expect("own layer").len();
        assert_eq!(
            projected() - before,
            added,
            "only the latest edit is projected"
        );
        let held = index
            .candidate_reads
            .directories
            .get()
            .expect("held directories");
        let now = edited
            .candidate_reads
            .directories
            .get()
            .expect("directories");
        for (directory, shared) in held.iter().zip(now) {
            assert!(Arc::ptr_eq(directory, shared));
        }
        index = edited;
    }
    let cold = build();
    for address in [
        "rift://symbol/typescript/a#held0",
        "rift://symbol/typescript/a#held11",
        "rift://symbol/typescript/b#shut",
        "rift://symbol/typescript/c#shut",
        "rift://symbol/typescript/d#shut",
        "rift://symbol/typescript/b#close",
        "rift://symbol/typescript/d#close",
    ] {
        assert_eq!(read(&index, address), read(&cold, address), "{address}");
    }
    assert!(matches!(
        read(&index, "rift://symbol/typescript/c#close"),
        SymbolCandidatesResult::Candidates { candidates, .. } if candidates.is_empty()
    ));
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
        .symbol_candidates(&request)
        .expect("catalog")
        .read(&request);
    assert!(matches!(
        result,
        SymbolCandidatesResult::Unavailable {
            reason: rift_protocol::symbol_read::SymbolUnavailableReason::NoResultsFound,
            ..
        }
    ));
}

/// Binding selection precedes grouping, so a contribution the read does not select cannot
/// fail it, while the read that does select it still fails.
#[test]
fn a_selected_binding_reads_beside_an_unselected_contribution_without_a_source() {
    let owner = "rift://symbol/local/~/python/app#parse";
    let graph = graph(vec![
        row(
            owner,
            "app.parse.a",
            "rift://source?namespace=local&key=a",
            "python",
            &[("module", "a")],
        ),
        contribution(
            owner,
            "app.parse.b",
            None,
            "python",
            &[("module", "b")],
            "method",
        ),
    ]);
    let request =
        unselected(&SymbolAddress::parse("rift://symbol/python/app#parse").expect("address"));
    assert!(complete_catalog(&graph, &request).is_err());
    let mut selected = request.clone();
    selected.binding =
        Some(SymbolBinding::new(BTreeMap::from([("module".into(), "a".into())])).expect("binding"));
    let SymbolCandidatesResult::Candidates { candidates, .. } = complete_catalog(&graph, &selected)
        .expect("selected catalog")
        .read(&selected)
    else {
        panic!("the selected candidate answers");
    };
    assert_eq!(candidates.len(), 1);
    assert_eq!(
        candidates[0].sources[0].uri.to_string(),
        "rift://source?namespace=local&key=a"
    );
}

/// A document key, keyed by its file in a language whose modules are not files, has no
/// public address; the records of that language that have one still answer.
#[test]
fn document_keys_leave_addressable_records_of_their_language_readable() {
    let graph = graph(vec![
        row(
            "rift://symbol/local/~/python/@file/notes.md#Intro",
            "notes.Intro",
            "rift://source?namespace=local&key=notes",
            "python",
            &[],
        ),
        row(
            "rift://symbol/local/~/python/app#parse",
            "app.parse",
            "rift://source?namespace=local&key=app",
            "python",
            &[],
        ),
    ]);
    let request: SymbolCandidatesParams =
        serde_json::from_value(serde_json::json!({"fqdn":"rift://symbol/python/app#parse"}))
            .expect("request");
    let catalog = complete_catalog(&graph, &request).expect("catalog");
    let SymbolCandidatesResult::Candidates { candidates, .. } = catalog.read(&request) else {
        panic!("the addressable record answers");
    };
    assert_eq!(candidates.len(), 1);
    assert_eq!(
        candidates[0].sources[0].uri.to_string(),
        "rift://source?namespace=local&key=app"
    );
}

/// The catalog a complete publication holding `graph` reads for `request`.
fn complete_catalog(
    graph: &NormalizedGraph,
    request: &SymbolCandidatesParams,
) -> Result<rift_provider::SymbolCandidateCatalog, RiftError> {
    let positions = super::CandidateReads::default().positions(graph, &request.fqdn)?;
    catalog(graph, request, &positions, true, &BTreeMap::new())
}

/// A read of every candidate `address` names.
fn unselected(address: &SymbolAddress) -> SymbolCandidatesParams {
    serde_json::from_value(serde_json::json!({ "fqdn": address })).expect("request")
}

/// The candidate contributions a graph-only catalog of `address` holds.
fn complete_rows(graph: &NormalizedGraph, address: &SymbolAddress) -> Vec<CandidateContribution> {
    let positions = super::CandidateReads::default()
        .positions(graph, address)
        .expect("positions");
    contributions(graph, &unselected(address), &positions, &BTreeMap::new())
        .expect("contributions")
        .0
}

/// The candidate contributions `index`'s catalog of `address` holds.
fn index_rows(index: &WorkspaceIndex, address: &SymbolAddress) -> Vec<CandidateContribution> {
    let graph = index.normalized_graph();
    let positions = index
        .candidate_reads
        .positions(graph, address)
        .expect("positions");
    contributions(graph, &unselected(address), &positions, &index.files)
        .expect("contributions")
        .0
}

/// Candidate identities whose contributions `request` selects, in candidate order.
fn selected_identities<'rows>(
    rows: &'rows [CandidateContribution],
    request: &SymbolCandidatesParams,
) -> Vec<&'rows SymbolCandidateIdentity> {
    let mut selected = rows
        .iter()
        .filter(|row| {
            row.address() == &request.fqdn
                && request
                    .binding
                    .as_ref()
                    .is_none_or(|binding| binding == row.identity().binding())
                && request.accepts_source(&row.source().uri)
        })
        .map(CandidateContribution::identity)
        .collect::<Vec<_>>();
    selected.sort();
    selected.dedup();
    selected
}

/// The contributions of one candidate identity.
fn members_of<'rows>(
    rows: &'rows [CandidateContribution],
    identity: &SymbolCandidateIdentity,
) -> impl Iterator<Item = &'rows CandidateContribution> {
    rows.iter().filter(move |row| row.identity() == identity)
}
