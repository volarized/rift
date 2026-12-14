use super::*;
use rift_core::{
    ContributionOrigin, ExactKind, Language, ProviderId, ProviderSymbolId, SourceKind,
};
use rift_protocol::read::{Documentation, DocumentationFormat};
use serde_json::json;

fn request() -> SymbolCandidatesParams {
    serde_json::from_value(json!({"fqdn":"rift://symbol/typescript/demo#open"})).expect("request")
}
fn identity(owner: &str, member: &str, binding: &[(&str, &str)]) -> SymbolCandidateIdentity {
    SymbolCandidateIdentity::new(
        SymbolFqdn::parse(owner).expect("owner"),
        SymbolBinding::new(
            binding
                .iter()
                .map(|(key, value)| ((*key).into(), (*value).into()))
                .collect(),
        )
        .expect("binding"),
        ContributionReference::new(
            ProviderId::new("syntax").expect("provider"),
            ProviderSymbolId::new(member).expect("member"),
        ),
    )
}
fn source(
    identity: SymbolCandidateIdentity,
    uri: &str,
    language: &str,
    signature: &str,
) -> CandidateContribution {
    let facts = PortableSymbolFacts::new(
        Language::from_identity_segment(language).expect("language"),
        "open",
        "demo.open",
        ExactKind("function".into()),
    )
    .signatures(vec![
        serde_json::from_value(json!({"display":signature,"language":language}))
            .expect("signature"),
    ])
    .documentation(vec![Documentation {
        format: DocumentationFormat::Markdown,
        text: signature.into(),
    }]);
    CandidateContribution::new(
        identity,
        request().fqdn,
        SourceAddress::parse(uri).expect("address"),
        &facts,
        &ContributionOrigin::new(None, SourceKind::Synthetic).expect("origin"),
    )
}
const OWNER: &str = "rift://symbol/local/~/typescript/demo#open";
const URI: &str = "rift://source?namespace=local&path=index.ts#0-12";

#[test]
fn source_state_pinning_preserves_context_and_refuses_conflicting_states() {
    use rift_protocol::context::{LocalContext, ResolverInputs, SelectionUnavailable};
    let at = |revision: &str| {
        LocalContext::capture(
            SourceAddress::parse(&format!(
                "rift://source?namespace=local&project=demo&worktree=main&revision={revision}&path=index.ts"
            ))
            .expect("context address"),
            ResolverInputs::default(),
        )
        .expect("captured commit")
    };
    let revision = "a".repeat(40);
    let uri = "rift://source?namespace=local&project=demo&worktree=main&path=index.ts#0-12";
    let catalog = SymbolCandidateCatalog::new(
        vec![source(
            identity(OWNER, "open", &[]),
            uri,
            "typescript",
            "open()",
        )],
        true,
    )
    .in_local_context(&at(&revision))
    .expect("selected commit");
    let selected = &catalog.contributions[0].source.uri;
    assert_eq!(selected.selector("project"), Some("demo"));
    assert_eq!(selected.selector("worktree"), Some("main"));
    assert_eq!(selected.selector("revision"), Some(revision.as_str()));
    assert_eq!(
        catalog
            .clone()
            .in_local_context(&at(&"b".repeat(40)))
            .expect_err("another commit"),
        SelectionUnavailable::Conflicting
    );
    assert!(catalog.in_local_context(&at(&revision)).is_ok());
}

#[test]
fn captured_local_context_qualifies_sources_before_full_binding_selection() {
    use rift_protocol::context::{LocalContext, ResolverInputs, SelectionUnavailable};
    let context = LocalContext::capture(
        SourceAddress::parse(
            "rift://source?namespace=local&project=demo&worktree=main&profile=test&path=index.ts",
        )
        .expect("context address"),
        ResolverInputs::default(),
    )
    .expect("captured context");
    let catalog = SymbolCandidateCatalog::new(
        vec![source(
            identity(OWNER, "open", &[("module", "reader")]),
            URI,
            "typescript",
            "open()",
        )],
        true,
    )
    .in_local_context(&context)
    .expect("source context");
    let mut request = request();
    request.binding = Some(
        SymbolBinding::new(BTreeMap::from([("module".into(), "reader".into())]))
            .expect("full binding"),
    );
    request.source = Some(SourceAddress::parse("rift://source?namespace=local&project=demo&worktree=main&profile=test&path=index.ts#0-12").expect("selected source"));
    assert_eq!(candidates(catalog.read(&request)).len(), 1);
    let conflict = LocalContext::capture(
        SourceAddress::parse(
            "rift://source?namespace=local&project=other&worktree=main&path=index.ts",
        )
        .expect("other address"),
        ResolverInputs::default(),
    )
    .expect("other context");
    assert_eq!(
        catalog
            .in_local_context(&conflict)
            .expect_err("owner conflict"),
        SelectionUnavailable::Conflicting
    );
}

#[test]
fn metadata_reads_keep_full_documentation_and_omit_unrequested_sections() {
    let text = "x".repeat(1 << 21);
    let mut row = source(identity(OWNER, "open", &[]), URI, "typescript", "open()");
    row.source.documentation[0].text.clone_from(&text);
    let catalog = SymbolCandidateCatalog::new(vec![row], true);
    let mut request = request();
    let omitted = candidates(catalog.read(&request));
    assert!(omitted[0].sources[0].documentation.is_empty());
    request.include.insert(SymbolSourceInclude::Documentation);
    let read = candidates(catalog.read(&request));
    assert_eq!(read[0].sources[0].documentation[0].text, text);
}
fn identities<'catalog>(
    catalog: &'catalog SymbolCandidateCatalog,
    request: &SymbolCandidatesParams,
) -> Result<Vec<&'catalog SymbolCandidateIdentity>, SymbolUnavailableReason> {
    Ok(catalog.selected(request)?.into_keys().collect())
}
fn candidates(answer: SymbolCandidatesResult) -> Vec<SymbolCandidate> {
    let SymbolCandidatesResult::Candidates { candidates, .. } = answer else {
        panic!("candidate answer: {answer:?}")
    };
    candidates
}
#[test]
fn established_overloads_group_and_keep_each_sources_metadata() {
    let group = identity(OWNER, "open", &[]);
    let catalog = SymbolCandidateCatalog::new(
        vec![
            source(group.clone(), URI, "typescript:tsx", "open(value: string)"),
            source(
                group,
                "rift://source?namespace=local&path=index.ts#12-24",
                "typescript",
                "open(value: number)",
            ),
        ],
        true,
    );
    let mut request = request();
    request.include.extend([
        SymbolSourceInclude::Signatures,
        SymbolSourceInclude::Documentation,
    ]);
    let answer = candidates(catalog.read(&request));
    assert_eq!(answer.len(), 1);
    assert_eq!(answer[0].sources.len(), 2);
    assert_eq!(
        answer[0].sources[0].language.dialect.as_deref(),
        Some("tsx")
    );
    assert_eq!(
        answer[0].sources[0].signatures[0].display,
        "open(value: string)"
    );
    assert_eq!(
        answer[0].sources[1].documentation[0].text,
        "open(value: number)"
    );
}
#[test]
fn identical_addresses_and_bytes_keep_full_bindings_and_internal_owners() {
    let left = identity(OWNER, "open", &[("module", "reader"), ("graph", "one")]);
    let right = identity(OWNER, "open", &[("module", "reader"), ("graph", "two")]);
    let other = identity(
        "rift://symbol/local@other/~/typescript/demo#open",
        "open",
        &[],
    );
    let catalog = SymbolCandidateCatalog::new(
        vec![
            source(left.clone(), URI, "typescript", "open()"),
            source(right.clone(), URI, "typescript", "open()"),
            source(other.clone(), URI, "typescript", "open()"),
        ],
        true,
    );
    let mut request = request();
    assert_eq!(candidates(catalog.read(&request)).len(), 3);
    request.source = Some(SourceAddress::parse(URI).expect("source"));
    request.binding = Some(left.binding.clone());
    assert_eq!(identities(&catalog, &request), Ok(vec![&left]));
    assert_eq!(candidates(catalog.read(&request)).len(), 1);
    request.binding = Some(
        SymbolBinding::new(BTreeMap::from([("module".into(), "reader".into())])).expect("partial"),
    );
    assert_eq!(
        catalog.read(&request),
        SymbolCandidatesResult::unavailable(&request, SymbolUnavailableReason::Selection)
    );
}
#[test]
fn full_source_inventory_pages_without_a_count_bound() {
    const SOURCES: u64 = 10_001;
    let entries = (0..SOURCES)
        .map(|ordinal| {
            let uri = format!("rift://source?namespace=local&path=f{ordinal:05}.ts#0-12");
            source(
                identity(OWNER, &format!("open{ordinal:05}"), &[]),
                &uri,
                "typescript",
                "open()",
            )
        })
        .collect();
    let catalog = SymbolCandidateCatalog::new(entries, true);
    let mut request = request();
    request.max_results = 1;
    for (page, path) in [(1, "f00000.ts"), (SOURCES, "f10000.ts")] {
        request.page = page;
        let SymbolCandidatesResult::Candidates {
            candidates,
            pagination,
            ..
        } = catalog.read(&request)
        else {
            panic!("page {page}")
        };
        assert_eq!(pagination.total, SOURCES);
        assert_eq!(candidates.len(), 1);
        assert!(candidates[0].sources[0].uri.to_string().contains(path));
    }
    request.page = 1;
    request.source = Some(
        SourceAddress::parse("rift://source?namespace=local&path=f10000.ts#0-12").expect("source"),
    );
    let SymbolCandidatesResult::Candidates { pagination, .. } = catalog.read(&request) else {
        panic!("selected source")
    };
    assert_eq!(pagination.total, 1);
}
#[test]
fn source_and_binding_conflicts_cannot_establish_absence() {
    let left = identity(OWNER, "left", &[("module", "left")]);
    let right = identity(OWNER, "right", &[("module", "right")]);
    let catalog = SymbolCandidateCatalog::new(
        vec![
            source(left.clone(), URI, "typescript", "open()"),
            source(
                right,
                "rift://source?namespace=local&path=other.ts#0-12",
                "typescript",
                "open()",
            ),
        ],
        true,
    );
    let mut request = request();
    request.binding = Some(left.binding.clone());
    request.source = Some(
        SourceAddress::parse("rift://source?namespace=local&path=other.ts#0-12").expect("source"),
    );
    assert_eq!(
        catalog.read(&request),
        SymbolCandidatesResult::unavailable(&request, SymbolUnavailableReason::Selection)
    );
}
#[test]
fn empty_inventory_distinguishes_coverage_failure_from_proven_absence() {
    let request = request();
    assert!(candidates(SymbolCandidateCatalog::new(vec![], true).read(&request)).is_empty());
    assert_eq!(
        SymbolCandidateCatalog::new(vec![], false).read(&request),
        SymbolCandidatesResult::unavailable(&request, SymbolUnavailableReason::NoResultsFound)
    );
}
#[test]
fn found_candidates_answer_under_incomplete_coverage() {
    let catalog = SymbolCandidateCatalog::new(
        vec![source(
            identity(OWNER, "open", &[]),
            URI,
            "typescript",
            "open()",
        )],
        false,
    );
    let request = request();
    let answer = catalog.read(&request);
    assert!(answer.is_valid_for_request(&request), "{answer:?}");
    assert!(!catalog.is_complete());
    assert_eq!(candidates(answer).len(), 1);
}
#[test]
fn fileless_metadata_keeps_original_origin_without_requiring_bytes() {
    let uri = "rift://source?namespace=stdlib&runtime=cpython&revision=3.14.0&key=builtins.open";
    let catalog = SymbolCandidateCatalog::new(
        vec![source(
            identity(OWNER, "builtin", &[]),
            uri,
            "python",
            "open(file)",
        )],
        true,
    );
    let mut request = request();
    request.source = Some(SourceAddress::parse(uri).expect("fileless origin"));
    request.include.extend([
        SymbolSourceInclude::Signatures,
        SymbolSourceInclude::Documentation,
    ]);
    let answer = candidates(catalog.read(&request));
    let selected = &answer[0].sources[0];
    assert_eq!(selected.uri.to_string(), uri);
    assert_eq!(selected.origin.source_kind, SourceKind::Synthetic);
    assert!(selected.origin.location.is_none());
    assert_eq!(selected.documentation.len(), 1);
    assert_eq!(selected.signatures.len(), 1);
}
#[test]
fn java_overloads_and_jpms_modules_keep_separate_candidate_identities() {
    let mut entries = Vec::new();
    for (module, signature) in [
        ("reader", "parse(int)"),
        ("reader", "parse(String)"),
        ("writer", "parse(int)"),
    ] {
        let mut row = source(
            identity(
                "rift://symbol/local/~/java/com/acme#Parser/parse",
                signature,
                &[("module", module), ("graph", "one")],
            ),
            URI,
            "java",
            signature,
        );
        row.symbol.fqdn =
            SymbolAddress::parse("rift://symbol/java/com/acme#Parser/parse").expect("address");
        entries.push(row);
    }
    let catalog = SymbolCandidateCatalog::new(entries, true);
    let mut request = request();
    request.fqdn =
        SymbolAddress::parse("rift://symbol/java/com/acme#Parser/parse").expect("address");
    assert_eq!(candidates(catalog.read(&request)).len(), 3);
    let identities = identities(&catalog, &request).expect("graph identities");
    assert_ne!(identities[0], identities[1]);
    assert_ne!(identities[1], identities[2]);
}
#[test]
fn invalid_pages_and_source_selectors_are_typed_refusals() {
    let catalog = SymbolCandidateCatalog::new(
        vec![source(
            identity(OWNER, "open", &[]),
            URI,
            "typescript",
            "open()",
        )],
        true,
    );
    let mut request = request();
    for (page, max_results) in [(0, 1), (1, 0), (1, SYMBOL_MAX_RESULTS + 1)] {
        request.page = page;
        request.max_results = max_results;
        assert_eq!(
            catalog.read(&request),
            SymbolCandidatesResult::unavailable(&request, SymbolUnavailableReason::ResultBound)
        );
    }
    request.page = 1;
    request.max_results = 1;
    request.source = Some(
        SourceAddress::parse("rift://source?namespace=local&project=other&path=index.ts#0-12")
            .expect("selector"),
    );
    assert_eq!(
        catalog.read(&request),
        SymbolCandidatesResult::unavailable(&request, SymbolUnavailableReason::Selection)
    );
}

#[test]
fn projection_builds_only_requested_page_candidates_and_sources() {
    let rows = (0..5)
        .flat_map(|candidate| {
            (0..3).map(move |part| {
                source(
                    identity(OWNER, &format!("open{candidate}"), &[]),
                    &format!(
                        "rift://source?namespace=local&path=f{candidate}.ts#{}-{}",
                        part * 12,
                        (part + 1) * 12
                    ),
                    "typescript",
                    "open()",
                )
            })
        })
        .collect();
    let catalog = SymbolCandidateCatalog::new(rows, true);
    let mut request = request();
    request.max_results = 4;
    request.include.insert(SymbolSourceInclude::Documentation);
    for (page, expected_candidates, expected_sources) in
        [(1, 2, 4), (2, 2, 4), (4, 1, 3), (5, 0, 0)]
    {
        request.page = page;
        let mut projected = (0, 0);
        let answer = catalog
            .read_selected(&request, |identity, sources, request| {
                projected.0 += 1;
                projected.1 += sources.len();
                project(identity, sources, request)
            })
            .expect("selected page");
        assert_eq!(projected, (expected_candidates, expected_sources));
        let SymbolCandidatesResult::Candidates {
            candidates,
            pagination,
            ..
        } = answer
        else {
            panic!("candidate page")
        };
        assert_eq!(pagination.total, 15);
        assert_eq!(candidates.len(), expected_candidates);
        assert_eq!(
            candidates
                .iter()
                .map(|candidate| candidate.sources.len())
                .sum::<usize>(),
            expected_sources
        );
        assert!(
            candidates
                .iter()
                .flat_map(|candidate| &candidate.sources)
                .all(|source| source.documentation[0].text == "open()")
        );
    }
}

#[test]
fn paged_duplicate_sources_merge_all_metadata() {
    let group = identity(OWNER, "open", &[]);
    let catalog = SymbolCandidateCatalog::new(
        vec![
            source(group.clone(), URI, "typescript", "open(string)"),
            source(group, URI, "typescript", "open(number)"),
        ],
        true,
    );
    let mut request = request();
    request.max_results = 1;
    request.include.extend([
        SymbolSourceInclude::Signatures,
        SymbolSourceInclude::Documentation,
    ]);
    let answer = catalog.read(&request);
    let SymbolCandidatesResult::Candidates {
        candidates,
        pagination,
        ..
    } = answer
    else {
        panic!("candidate page")
    };
    assert_eq!(pagination.total, 1);
    assert_eq!(candidates[0].sources.len(), 1);
    assert_eq!(candidates[0].sources[0].signatures.len(), 2);
    assert_eq!(candidates[0].sources[0].documentation.len(), 2);
}
