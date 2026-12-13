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
fn metadata_byte_bound_preserves_locator_inventory_and_allows_omitted_sections() {
    let mut row = source(identity(OWNER, "open", &[]), URI, "typescript", "open()");
    row.source.documentation[0].text =
        "x".repeat(usize::try_from(SOURCE_READ_BYTES_MAX).expect("source byte bound"));
    let catalog = SymbolCandidateCatalog::new(vec![row], true);
    let mut request = request();
    assert_eq!(candidates(catalog.read(&request)).len(), 1);
    request.include.insert(SymbolSourceInclude::Documentation);
    assert!(matches!(
        catalog.read(&request),
        SymbolCandidatesResult::Unavailable {
            reason: SymbolUnavailableReason::ResultBound,
            ..
        }
    ));
    assert_eq!(catalog.contributions().count(), 1);
    assert_eq!(
        catalog
            .identities(&request)
            .expect("locator identity")
            .len(),
        1
    );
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
    assert_eq!(catalog.identities(&request), Ok(vec![&left]));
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
fn source_plus_binding_is_checked_before_bounds_and_paging() {
    let mut entries = Vec::new();
    for ordinal in 0..=SYMBOL_SOURCES_MAX {
        let uri = format!("rift://source?namespace=local&path=f{ordinal}.ts#0-12");
        entries.push(source(
            identity(OWNER, &format!("open{ordinal}"), &[]),
            &uri,
            "typescript",
            "open()",
        ));
    }
    let catalog = SymbolCandidateCatalog::new(entries, true);
    let mut request = request();
    request.max_results = 1;
    assert_eq!(
        catalog.read(&request),
        SymbolCandidatesResult::unavailable(&request, SymbolUnavailableReason::ResultBound)
    );
    assert_eq!(catalog.contributions().count(), SYMBOL_SOURCES_MAX + 1);
    request.source = Some(
        SourceAddress::parse("rift://source?namespace=local&path=f10000.ts#0-12").expect("source"),
    );
    assert_eq!(candidates(catalog.read(&request)).len(), 1);
    request.page = 2;
    let SymbolCandidatesResult::Candidates {
        candidates,
        pagination,
        ..
    } = catalog.read(&request)
    else {
        panic!("second page")
    };
    assert!(candidates.is_empty());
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
        SymbolCandidatesResult::unavailable(
            &request,
            SymbolUnavailableReason::InsufficientCoverage
        )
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
    let SymbolCandidatesResult::Candidates {
        candidates,
        coverage,
        ..
    } = answer
    else {
        panic!("candidate answer: {answer:?}")
    };
    assert_eq!(candidates.len(), 1);
    assert_eq!(
        coverage,
        Some(rift_protocol::symbol_read::SymbolCandidatesCoverage::Incomplete)
    );
    let SymbolCandidatesResult::Candidates { coverage, .. } =
        SymbolCandidateCatalog::new(catalog.contributions.clone(), true).read(&request)
    else {
        panic!("complete candidate answer")
    };
    assert_eq!(coverage, None);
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
    let identities = catalog.identities(&request).expect("graph identities");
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
fn unselected_sources_do_not_spend_candidate_bound() {
    let outside = source(
        identity(OWNER, "outside", &[]),
        "rift://source?namespace=local&path=outside.ts#0-12",
        "typescript",
        "open()",
    );
    let inside = source(identity(OWNER, "inside", &[]), URI, "typescript", "open()");
    let rows = std::iter::repeat_n(outside, SYMBOL_SOURCES_MAX + 1)
        .chain([inside])
        .collect();
    let catalog = SymbolCandidateCatalog::new(rows, true);
    assert!(matches!(
        catalog.read(&request()),
        SymbolCandidatesResult::Unavailable {
            reason: SymbolUnavailableReason::ResultBound,
            ..
        }
    ));
    let mut selected = request();
    selected.source = Some(SourceAddress::parse(URI).expect("selected source"));
    let SymbolCandidatesResult::Candidates {
        candidates,
        pagination,
        ..
    } = catalog.read(&selected)
    else {
        panic!("one selected source remains within the bound");
    };
    assert_eq!(pagination.total, 1);
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].sources.len(), 1);
    assert_eq!(candidates[0].sources[0].uri.to_string(), URI);
}
