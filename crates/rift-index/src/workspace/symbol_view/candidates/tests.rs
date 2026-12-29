use super::*;
use crate::workspace::ProjectPath;
use rift_core::{
    ContributionKey, ContributionOrigin, IndexRevision, Language, PortableSymbolFacts, ProviderId,
    ProviderRevision, ProviderSymbolId, SourceApplicability, SourceKind, SourceRevision,
    TreeRevision,
};
use rift_protocol::{
    identity::SymbolAddress,
    read::{Documentation, DocumentationFormat, ExactKind},
    symbol_read::{SymbolCandidatesParams, SymbolCandidatesResult},
};
use rift_provider::{NormalizedGraph, Normalizer, ProviderPublication, PublicationSet};
use std::sync::Arc;

fn contributions(
    graph: &NormalizedGraph,
    request: &SymbolCandidatesParams,
    positions: &[usize],
    files: &LayeredMap<Arc<IndexedFile>>,
) -> Result<(Vec<CandidateContribution>, bool), RiftError> {
    let (mut rows, mut complete) = (Vec::new(), true);
    for &position in positions {
        let Some((_, Some(owner))) = graph.record_state(position) else {
            continue;
        };
        let held = graph.record_contributions(position).collect::<Vec<_>>();
        let members = graph
            .definition_ranks(&held)
            .into_iter()
            .zip(held)
            .map(|(rank, contribution)| RankedMember {
                rank,
                graph,
                contribution,
            })
            .collect::<Vec<_>>();
        complete &= append_candidates((request, owner), &members, files, &mut rows)?;
    }
    Ok((rows, complete))
}

fn graph(rows: Vec<Contribution>) -> NormalizedGraph {
    let publication = ProviderPublication::new(
        ProviderId::new("candidate.tests").expect("provider"),
        ProviderRevision::new(1).expect("revision"),
        rows,
    )
    .expect("publication");
    let publications = Arc::new(PublicationSet::empty().replaced(publication));
    Normalizer::normalize(
        IndexRevision::new(1).expect("index"),
        SourceRevision::new(1).expect("source"),
        TreeRevision::new(1).expect("tree"),
        &publications,
        None,
    )
    .expect("graph")
}
/// The local source address of the declaration a test contribution binds in `path`.
fn local(path: &str) -> SourceAddress {
    SourceAddress::builder(SourceNamespace::Local, SourceTarget::Path(path.to_owned()))
        .range(TextRange { start: 0, end: 1 })
        .build()
        .expect("local address")
}
fn row(
    owner: &str,
    member: &str,
    path: &str,
    language: &str,
    binding: &[(&str, &str)],
) -> Contribution {
    row_with_kind(owner, member, path, language, binding, "method")
}
fn row_with_kind(
    owner: &str,
    member: &str,
    path: &str,
    language: &str,
    binding: &[(&str, &str)],
    kind: &str,
) -> Contribution {
    contribution(owner, member, Some(path), language, binding, kind)
}
/// A contribution, declared in project file `path` when one is given.
fn contribution(
    owner: &str,
    member: &str,
    path: Option<&str>,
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
        match path {
            Some(_) => ContributionOrigin::new(
                Some(SourceLocation::Project { package: None }),
                SourceKind::Authored,
            ),
            None => ContributionOrigin::new(None, SourceKind::Synthetic),
        }
        .expect("origin"),
    )
    .identity_anchor(SymbolAddress::parse(owner).expect("owner"))
    .candidate_binding(
        SymbolBinding::new(
            binding
                .iter()
                .map(|(key, value)| ((*key).into(), (*value).into()))
                .collect(),
        )
        .expect("full binding"),
    );
    match path {
        Some(path) => builder.source(rift_core::DeclarationBinding::new(
            rift_core::SourceUnitId::parse(&format!("rift://source?namespace=local&path={path}"))
                .expect("unit"),
            rift_core::SourceRange::new(0, 1).expect("range"),
        )),
        None => builder,
    }
    .build()
    .expect("admitted contribution")
}

#[test]
fn typescript_enum_groups_require_full_bindings_and_keep_unrelated_kinds_separate() {
    let owner = "rift://symbol/typescript/index#Mode";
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
                member,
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
            member,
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
    let SymbolCandidatesResult { candidates, .. } = catalog.read(&request).expect("candidate page");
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
        selected.source = Some(local("second"));
        let SymbolCandidatesResult { candidates, .. } =
            catalog.read(&selected).expect("candidate page");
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
        Err(rift_protocol::symbol_read::SymbolUnavailableReason::Selection)
    ));
}
#[test]
fn admitted_java_overloads_and_jpms_bindings_keep_candidates_and_graph_identity() {
    let owner = "rift://symbol/java/com/acme/util#Parser/parse";
    let path = "Parser.parse";
    let uri = local(path).to_string();
    let rows = [
        ("reader", "parse(int)"),
        ("reader", "parse(String)"),
        ("writer", "parse(int)"),
    ]
    .map(|(module, signature)| {
        row(
            owner,
            &format!("{module}.{signature}"),
            path,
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
    let SymbolCandidatesResult { candidates, .. } = catalog.read(&request).expect("candidate page");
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
fn established_identity_without_presentation_cannot_prove_absence() {
    let owner = SymbolAddress::parse("rift://symbol/python/builtins#parse").expect("owner");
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
    assert!(!catalog.is_complete());
    let answer = catalog.read(&request).expect("the candidates found");
    assert!(answer.candidates.is_empty());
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
    let matched = index.symbols("open").expect("declaration")[0];
    let assembled = index.assembled_symbol(matched).expect("symbol");
    let address = assembled.identity().expect("address");
    let request: SymbolCandidatesParams = serde_json::from_value(
        serde_json::json!({"fqdn":address,"include":["signatures","documentation"]}),
    )
    .expect("request");
    let catalog = index.symbol_candidates(&request).expect("catalog");
    let SymbolCandidatesResult { candidates, .. } = catalog.read(&request).expect("candidate page");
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
        let SymbolCandidatesResult {
            candidates,
            pagination,
            ..
        } = catalog.read(&request).expect("candidate page");
        assert_eq!(candidates.len(), 1, "namespace={namespace}");
        assert_eq!(candidates[0].sources.len(), if namespace { 3 } else { 2 });
        assert_eq!(
            pagination.total,
            if namespace { 3 } else { 2 },
            "the page counts sources"
        );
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
                .read(&selected)
                .expect("candidate page");
            assert_eq!(answer, catalog.read(&selected).expect("selected page"));
            let SymbolCandidatesResult {
                candidates,
                pagination,
                ..
            } = &answer;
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
            assert!(index.own_graph().record_for(members[0].member()).is_some());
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
    let answer = held.read(&request).expect("candidate page");
    let SymbolCandidatesResult { candidates, .. } = &answer;
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].sources[0].documentation[0].text, "Captured.");
    let cold = build();
    assert_eq!(
        answer,
        cold.symbol_candidates(&request)
            .expect("cold catalog")
            .read(&request)
            .expect("candidate page")
    );
    std::fs::remove_file(path).expect("remove live source");
    assert_eq!(
        answer,
        index
            .symbol_candidates(&request)
            .expect("captured catalog")
            .read(&request)
            .expect("candidate page")
    );
    assert_eq!(answer, held.read(&request).expect("candidate page"));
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
            .expect("candidate page")
    };
    let found = |answer: SymbolCandidatesResult| matches!(answer, SymbolCandidatesResult { candidates, .. } if candidates.len() == 1);
    let projected = || super::directory::PROJECTED.with(std::cell::Cell::get);
    let mut index = build();
    index.prepare_edits();
    let before = projected();
    assert!(found(read(&index, "rift://symbol/typescript/b#close")));
    assert_eq!(projected(), before, "the prepared index projects nothing");
    let root_segment = Arc::clone(&index.own_graph().record_segments()[0]);
    for (step, file) in ["b", "c", "d"].into_iter().enumerate() {
        let content = "export function shut() {}\n";
        std::fs::write(root.path().join(format!("{file}.ts")), content).expect("edit");
        let path = ProjectPath::new(format!("{file}.ts")).expect("path");
        let stat = rift_protocol::file_identity::FileStat::of(
            &std::fs::metadata(root.path().join(path.as_str())).expect("edited stat"),
        );
        let current = crate::FileRecord::Identity(crate::workspace::stat_key(
            &root.path().join(path.as_str()),
            stat,
        ));
        let changes =
            crate::PathChanges::resolve([(path, Some(current))], |path| index.record(path));
        let edited = index.rebuilt(&changes).expect("rebuild");
        let before = projected();
        assert!(found(read(
            &edited,
            &format!("rift://symbol/typescript/{file}#shut")
        )));
        let segments = edited.own_graph().record_segments();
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
        SymbolCandidatesResult { candidates, .. } if candidates.is_empty()
    ));
}

#[test]
fn long_tsx_declarations_keep_their_original_syntax_facts() {
    let root = tempfile::tempdir().expect("workspace");
    let name = "n".repeat(8_192 + 1);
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
        index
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
    assert!(result.expect("complete inventory").candidates.is_empty());
}

/// Binding selection precedes grouping, so a contribution the read does not select cannot
/// fail it, while the read that does select it still fails.
#[test]
fn a_selected_binding_reads_beside_an_unselected_contribution_without_a_source() {
    let owner = "rift://symbol/python/app#parse";
    let graph = graph(vec![
        row(owner, "app.parse.a", "a", "python", &[("module", "a")]),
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
    let SymbolCandidatesResult { candidates, .. } = complete_catalog(&graph, &selected)
        .expect("selected catalog")
        .read(&selected)
        .expect("candidate page");
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].sources[0].uri, local("a"));
}

/// A document key, keyed by its file in a language whose modules are not files, has no
/// public address; the records of that language that have one still answer.
#[test]
fn document_keys_leave_addressable_records_of_their_language_readable() {
    let graph = graph(vec![
        row(
            "rift://symbol/python/notes.md#Intro",
            "notes.Intro",
            "notes",
            "python",
            &[],
        ),
        row(
            "rift://symbol/python/app#parse",
            "app.parse",
            "app",
            "python",
            &[],
        ),
    ]);
    let request: SymbolCandidatesParams =
        serde_json::from_value(serde_json::json!({"fqdn":"rift://symbol/python/app#parse"}))
            .expect("request");
    let catalog = complete_catalog(&graph, &request).expect("catalog");
    let SymbolCandidatesResult { candidates, .. } = catalog.read(&request).expect("candidate page");
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].sources[0].uri, local("app"));
}

/// The catalog a complete publication holding `graph` reads for `request`.
fn complete_catalog(
    graph: &NormalizedGraph,
    request: &SymbolCandidatesParams,
) -> Result<rift_provider::SymbolCandidateCatalog, RiftError> {
    let positions = super::CandidateReads::default().positions(graph, &request.fqdn);
    let (rows, grouped) = contributions(graph, request, &positions, &LayeredMap::default())?;
    Ok(rift_provider::SymbolCandidateCatalog::new(rows, grouped))
}

/// A read of every candidate `address` names.
fn unselected(address: &SymbolAddress) -> SymbolCandidatesParams {
    serde_json::from_value(serde_json::json!({ "fqdn": address })).expect("request")
}

/// The candidate contributions a graph-only catalog of `address` holds.
fn complete_rows(graph: &NormalizedGraph, address: &SymbolAddress) -> Vec<CandidateContribution> {
    let positions = super::CandidateReads::default().positions(graph, address);
    contributions(
        graph,
        &unselected(address),
        &positions,
        &LayeredMap::default(),
    )
    .expect("contributions")
    .0
}

/// The candidate contributions `index`'s catalog of `address` holds.
fn index_rows(index: &WorkspaceIndex, address: &SymbolAddress) -> Vec<CandidateContribution> {
    let graph = index.own_graph();
    let positions = index.candidate_reads.positions(graph, address);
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

/// The graph of several providers' publications, each named by its provider.
fn graph_of(publications: Vec<(&str, Vec<Contribution>)>) -> NormalizedGraph {
    let mut set = PublicationSet::empty();
    for (provider, rows) in publications {
        let publication = ProviderPublication::new(
            ProviderId::new(provider).expect("provider"),
            ProviderRevision::new(1).expect("revision"),
            rows,
        )
        .expect("publication");
        set = set.replaced(publication);
    }
    Normalizer::normalize(
        IndexRevision::new(1).expect("index"),
        SourceRevision::new(1).expect("source"),
        TreeRevision::new(1).expect("tree"),
        &Arc::new(set),
        None,
    )
    .expect("graph")
}

/// One `provider`'s Java method `member` of `Parser/parse`, declared at `range` of
/// `Parser.java`, with `equivalence` evidence.
fn java_method(
    provider: &str,
    member: &str,
    range: (u64, u64),
    equivalence: Vec<rift_core::EquivalenceEvidence>,
) -> Contribution {
    let facts = PortableSymbolFacts::new(
        Language::from_identity_segment("java").expect("language"),
        "parse",
        "Parser.parse",
        ExactKind("method".into()),
    );
    Contribution::builder(
        ContributionKey::new(
            ProviderId::new(provider).expect("provider"),
            ProviderRevision::new(1).expect("revision"),
            ProviderSymbolId::new(member).expect("member"),
        ),
        SourceApplicability::Independent,
        facts,
        ContributionOrigin::new(
            Some(SourceLocation::Project { package: None }),
            SourceKind::Authored,
        )
        .expect("origin"),
    )
    .identity_anchor(
        SymbolAddress::parse("rift://symbol/java/com/acme/util#Parser/parse").expect("owner"),
    )
    .source(rift_core::DeclarationBinding::new(
        rift_core::SourceUnitId::parse("rift://source?namespace=local&path=Parser.java")
            .expect("unit"),
        rift_core::SourceRange::new(range.0, range.1).expect("range"),
    ))
    .equivalence(equivalence)
    .build()
    .expect("admitted contribution")
}

/// Two providers' evidence of one Java method, at its shared range or stated equivalent,
/// is one candidate; the second overload beside it is another.
#[test]
fn java_groups_one_declaration_across_providers_and_separates_overloads() {
    let syntax = rift_core::ContributionReference::new(
        ProviderId::new("java.syntax").expect("provider"),
        ProviderSymbolId::new("parse(int)").expect("member"),
    );
    let graph = graph_of(vec![
        (
            "java.syntax",
            vec![
                java_method("java.syntax", "parse(int)", (0, 20), Vec::new()),
                java_method("java.syntax", "parse(String)", (30, 50), Vec::new()),
            ],
        ),
        (
            "java.engine",
            vec![
                java_method("java.engine", "int", (0, 20), Vec::new()),
                java_method(
                    "java.engine",
                    "int.name",
                    (7, 12),
                    vec![rift_core::EquivalenceEvidence::Explicit(syntax)],
                ),
            ],
        ),
    ]);
    assert_eq!(graph.record_count(), 1, "one owner and binding");
    let request = unselected(
        &SymbolAddress::parse("rift://symbol/java/com/acme/util#Parser/parse").expect("address"),
    );
    let SymbolCandidatesResult {
        candidates,
        pagination,
        ..
    } = complete_catalog(&graph, &request)
        .expect("catalog")
        .read(&request)
        .expect("candidate page");
    let ranges = candidates
        .iter()
        .map(|candidate| {
            candidate
                .sources
                .iter()
                .map(|source| {
                    let range = source.uri.range().expect("source range");
                    (range.start, range.end)
                })
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    assert_eq!(ranges, [vec![(0, 20), (7, 12)], vec![(30, 50)]]);
    assert_eq!(pagination.total, 3, "the page counts sources");
    let rows = complete_rows(&graph, &request.fqdn);
    let identities = selected_identities(&rows, &request);
    assert_eq!(identities.len(), 2);
    assert_eq!(members_of(&rows, identities[0]).count(), 3);
    assert_eq!(members_of(&rows, identities[1]).count(), 1);
}

/// The index of `files` under one fresh workspace root.
fn indexed_files(files: &[(&str, &str)]) -> (tempfile::TempDir, WorkspaceIndex) {
    let root = tempfile::tempdir().expect("workspace");
    for (path, text) in files {
        let path = root.path().join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("directories");
        std::fs::write(path, text).expect("source");
    }
    let index = WorkspaceIndex::build(
        root.path(),
        crate::WorkspaceIndexLimits::default(),
        &rift_core::SourceVisibility::default(),
        &rift_core::TextFileInclusion::default(),
    )
    .expect("index");
    (root, index)
}

/// The source ranges of each candidate `index` answers for `address`, in candidate order.
fn candidate_sources(index: &WorkspaceIndex, address: &str) -> Vec<Vec<String>> {
    let request = unselected(&SymbolAddress::parse(address).expect("address"));
    let SymbolCandidatesResult { candidates, .. } = index
        .symbol_candidates(&request)
        .expect("catalog")
        .read(&request)
        .expect("candidate page");
    candidates
        .iter()
        .map(|candidate| {
            candidate
                .sources
                .iter()
                .map(|source| source.uri.to_string())
                .collect()
        })
        .collect()
}

#[test]
fn rust_impl_blocks_stay_in_the_candidate_of_their_type() {
    let (_root, index) = indexed_files(&[
        ("Cargo.toml", "[package]\nname='beacon'\nversion='1.0.0'\n"),
        (
            "src/lib.rs",
            "pub struct Sender;\nimpl Sender { pub fn send(&self) {} }\nimpl Clone for Sender { fn clone(&self) -> Self { Sender } }\n",
        ),
    ]);
    assert_eq!(
        candidate_sources(&index, "rift://symbol/rust/beacon#Sender"),
        [["0-18", "19-56", "57-117"]
            .map(|range| format!("rift://source?namespace=local&path=src/lib.rs#{range}"))
            .to_vec()],
        "the struct and both impl blocks are one candidate"
    );
}

#[test]
fn kotlin_expect_and_actual_declarations_stay_one_candidate() {
    let owner = "rift://symbol/kotlin/com/acme#load";
    let paths = [
        "src/commonMain/kotlin/com/acme/Cfg.kt",
        "src/jvmMain/kotlin/com/acme/Cfg.kt",
    ];
    let graph = graph(
        [("expect.load", paths[0]), ("actual.load", paths[1])]
            .map(|(member, path)| {
                row(
                    owner,
                    member,
                    path,
                    "kotlin",
                    &[("signature", "load(): String")],
                )
            })
            .to_vec(),
    );
    assert_eq!(
        graph.record_count(),
        1,
        "the provider placed both in one record"
    );
    let request =
        unselected(&SymbolAddress::parse("rift://symbol/kotlin/com/acme#load").expect("address"));
    let catalog = complete_catalog(&graph, &request).expect("catalog");
    let SymbolCandidatesResult {
        candidates,
        pagination,
        ..
    } = catalog.read(&request).expect("candidate page");
    assert_eq!(candidates.len(), 1);
    assert_eq!(
        candidates[0]
            .sources
            .iter()
            .map(|source| source.uri.clone())
            .collect::<Vec<_>>(),
        paths.map(local).to_vec()
    );
    assert_eq!(pagination.total, 2);
}

#[test]
fn undeclared_modules_stop_at_one_file_and_check_each_advance() {
    let root = tempfile::tempdir().expect("workspace");
    for path in ["a.js", "a.mjs", "b.js"] {
        std::fs::write(root.path().join(path), "// no declarations\n").expect("source");
    }
    let index = WorkspaceIndex::build(
        root.path(),
        crate::WorkspaceIndexLimits::default(),
        &rift_core::SourceVisibility::default(),
        &rift_core::TextFileInclusion::default(),
    )
    .expect("index");
    let visited = std::cell::Cell::new(0);
    let mut modules = index.undeclared_file_modules(|| {
        visited.set(visited.get() + 1);
        Ok(())
    });
    let first = modules.next().expect("first module").expect("read");
    assert_eq!(visited.get(), 1);
    let rest = modules
        .collect::<Result<Vec<_>, _>>()
        .expect("remaining modules");
    assert_eq!(visited.get(), 3);
    assert_eq!(rest.len(), 1);
    assert_ne!(first, rest[0]);
    let mut cancelled = index
        .undeclared_file_modules(|| Err(rift_error::errors::index::workspace_provider().error()));
    assert!(matches!(cancelled.next(), Some(Err(_))));
}

#[test]
fn file_module_addresses_retain_each_captured_extension_candidate() {
    let root = tempfile::tempdir().expect("workspace");
    for (path, text) in [
        ("entry.ts", "export const value = 1;"),
        ("entry.d.ts", "export declare const value: number;"),
    ] {
        std::fs::write(root.path().join(path), text).expect("source");
    }
    let index = WorkspaceIndex::build(
        root.path(),
        crate::WorkspaceIndexLimits::default(),
        &rift_core::SourceVisibility::default(),
        &rift_core::TextFileInclusion::default(),
    )
    .expect("index");
    let request = unselected(
        &SymbolAddress::parse("rift://symbol/typescript/entry").expect("module address"),
    );
    let catalog = index.symbol_candidates(&request).expect("catalog");
    let owners = catalog
        .contributions()
        .map(|row| row.identity().owner().clone())
        .collect::<BTreeSet<_>>();
    assert_eq!(owners, BTreeSet::from([request.fqdn.clone()]));
    assert_eq!(catalog.contributions().count(), 2);
    let SymbolCandidatesResult { candidates, .. } =
        catalog.read(&request).expect("module candidates");
    assert_eq!(candidates.len(), 1);
    let files = candidates
        .iter()
        .flat_map(|candidate| candidate.sources.iter())
        .map(|source| source.uri.target().clone())
        .collect::<Vec<_>>();
    assert!(files.contains(&SourceTarget::Path("entry.ts".into())));
    assert!(files.contains(&SourceTarget::Path("entry.d.ts".into())));
}

/// An index of twelve functions beside a source file it leaves out.
fn twelve_beside_a_left_out_file() -> (tempfile::TempDir, WorkspaceIndex) {
    let root = tempfile::tempdir().expect("workspace");
    let held = (0..12)
        .map(|i| format!("export function held{i}() {{}}"))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(root.path().join("a.ts"), held).expect("held source");
    std::fs::write(root.path().join("b.ts"), [0xff, 0xfe, 0xff]).expect("left-out source");
    let index = WorkspaceIndex::build(
        root.path(),
        crate::WorkspaceIndexLimits::default(),
        &rift_core::SourceVisibility::default(),
        &rift_core::TextFileInclusion::default(),
    )
    .expect("index");
    assert!(
        index
            .warnings()
            .iter()
            .any(crate::WorkspaceIndexWarning::leaves_inventory_partial),
        "{:?}",
        index.warnings()
    );
    (root, index)
}

#[test]
fn an_occurrence_read_looks_up_the_same_addresses_with_more_callers() {
    use rift_protocol::{
        context::{LocalContext, ResolverInputs},
        read::TraversalDirection,
    };
    use std::fmt::Write as _;

    let lookups = |callers| {
        let mut body = "export function hub() {}\n".to_owned();
        for index in 0..callers {
            writeln!(body, "export function caller{index}() {{ hub(); }}").expect("caller");
        }
        let (_root, index) = indexed_files(&[("index.ts", &body)]);
        let context = LocalContext::capture(
            SourceAddress::parse(
                "rift://source?namespace=local&project=local&worktree=local&path=index.ts",
            )
            .expect("source"),
            ResolverInputs::default(),
        )
        .expect("context");
        let request =
            unselected(&SymbolAddress::parse("rift://symbol/typescript/index#hub").expect("hub"));
        super::directory::LOOKUPS.set(0);
        let publication = index
            .occurrence_publication(
                &context,
                &request,
                &[TraversalDirection::In],
                &crate::ProviderClaims::default(),
            )
            .expect("publication");
        let owners = publication
            .records()
            .iter()
            .filter_map(|row| row.owner.as_ref().map(|owner| &owner.symbol))
            .collect::<BTreeSet<_>>();
        for index in 0..callers {
            let caller =
                SymbolAddress::parse(&format!("rift://symbol/typescript/index#caller{index}"))
                    .expect("caller");
            assert!(owners.contains(&caller), "{owners:?}");
        }
        super::directory::LOOKUPS.get()
    };
    assert_eq!(lookups(2), lookups(64));
}

#[test]
fn occurrence_candidates_match_no_left_out_file_per_symbol() {
    let (_root, index) = twelve_beside_a_left_out_file();
    let before = COVERAGE_READS.with(std::cell::Cell::get);
    let catalog = index
        .occurrence_candidates(ShippedLanguage::TypeScript)
        .expect("candidates");
    assert!(catalog.contributions().count() >= 12);
    assert_eq!(COVERAGE_READS.with(std::cell::Cell::get), before);
}

#[test]
fn reading_every_symbol_matches_the_left_out_files_once() {
    let (_root, index) = twelve_beside_a_left_out_file();
    let before = COVERAGE_READS.with(std::cell::Cell::get);
    let view = index.symbol_view().expect("view");
    let mut symbols = 0;
    for (address, _) in view.objects() {
        let catalog = index
            .symbol_candidates(&unselected(address))
            .expect("catalog");
        assert!(catalog.contributions().next().is_some());
        assert!(!catalog.is_complete());
        symbols += 1;
    }
    assert!(symbols >= 12, "symbols={symbols}");
    assert_eq!(COVERAGE_READS.with(std::cell::Cell::get) - before, 1);
}
