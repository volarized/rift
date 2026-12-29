use super::*;
use rift_core::{ContributionOrigin, PortableSymbolFacts, SourceKind, SourceLocation};
use rift_protocol::{
    context::{PublicationEvidence, ResolverInputs},
    identity::SymbolAddress,
    occurrence::StoredOccurrence,
    read::{EdgeDerivation, ExactKind, Language},
    symbol_read::SymbolBinding,
};

fn evidence() -> PublicationEvidence {
    PublicationEvidence::new("analyzer", "corpus").expect("evidence")
}
fn source(path: &str, start: u64, end: u64) -> SourceAddress {
    SourceAddress::parse(&format!(
        "rift://source?namespace=local&project=app&worktree=main&path={path}#{start}-{end}"
    ))
    .expect("source")
}
fn context() -> LocalContext {
    LocalContext::capture(
        source("src/caller.ts", 0, 100).without_range(),
        ResolverInputs::default(),
    )
    .expect("context")
}
fn contribution(member: &str, path: &str) -> CandidateContribution {
    let owner = SymbolAddress::parse("rift://symbol/typescript/app#run").expect("owner");
    let reference = ContributionReference::new(
        ProviderId::new("syntax").expect("provider"),
        ProviderSymbolId::new(member).expect("member"),
    );
    let representative = ContributionReference::new(
        ProviderId::new("syntax").expect("provider"),
        ProviderSymbolId::new("caller").expect("representative"),
    );
    let identity = SymbolCandidateIdentity::new(owner, SymbolBinding::default(), representative);
    let facts = PortableSymbolFacts::new(
        Language {
            name: "typescript".to_owned(),
            dialect: None,
        },
        "run",
        "app::run",
        ExactKind("function".to_owned()),
    );
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Project { package: None }),
        SourceKind::Authored,
    )
    .expect("origin");
    CandidateContribution::new(
        identity,
        SymbolAddress::parse("rift://symbol/typescript/app#run").expect("address"),
        source(path, 0, 100),
        &facts,
        &origin,
    )
    .with_member(reference)
}
fn request(direction: TraversalDirection) -> OccurrenceSelection {
    OccurrenceSelection {
        symbol: SymbolCandidatesParams {
            fqdn: SymbolAddress::parse("rift://symbol/typescript/app#run").expect("address"),
            revision: None,
            source: None,
            binding: None,
            include: BTreeSet::new(),
            max_results: 100,
            page: 1,
        },
        direction,
        providers: BTreeSet::new(),
        kinds: BTreeSet::new(),
    }
}
fn row(provider: EdgeProvider) -> StoredOccurrence {
    let caller = contribution("caller", "src/caller.ts");
    StoredOccurrence {
        source: source("src/caller.ts", 10, 20),
        key: "call:10".to_owned(),
        owner: Some(OccurrenceOwner::from(&caller)),
        target: OccurrenceTarget {
            revision: None,
            candidate: OccurrenceCandidate::from(caller.identity()),
            symbol: caller.address().clone(),
            source: None,
            scope: None,
        },
        kind: ExactKind("calls".to_owned()),
        kinds: vec![EdgeKind::Calls],
        provider,
        provider_revision: 7,
        producer: None,
        derivation: EdgeDerivation::Resolution,
        confidence: None,
    }
}
fn publication(rows: Vec<StoredOccurrence>) -> OccurrencePublication {
    OccurrencePublication::new(
        rows,
        BTreeMap::from([
            (EdgeProvider::Static, true),
            (EdgeProvider::Lsp, true),
            (EdgeProvider::Engine, true),
        ]),
        context(),
        evidence(),
    )
    .expect("publication")
}
fn catalog() -> SymbolCandidateCatalog {
    SymbolCandidateCatalog::new(vec![contribution("caller", "src/caller.ts")], true)
}
fn read(publication: &OccurrencePublication, request: &OccurrenceSelection) -> OccurrenceRead {
    publication
        .read(&catalog(), &context(), &evidence(), request)
        .expect("selected read")
}

#[test]
fn distinct_sources_keep_encoded_order_without_encoding_whole_claims() {
    let first = row(EdgeProvider::Static);
    let same_source = row(EdgeProvider::Lsp);
    let mut other_source = first.clone();
    other_source.source = source("src/caller.ts", 2, 20);
    let mut read_use = other_source.clone();
    read_use.kind = ExactKind("reads".to_owned());
    read_use.kinds = vec![EdgeKind::Reads];
    let rows = vec![read_use, other_source, same_source, first.clone(), first];
    let mut expected = rows.clone();
    expected.sort_by_key(|row| serde_json::to_vec(row).expect("encoded claim"));
    expected.dedup();

    ENCODED.set(0);
    let answer = read(&publication(rows), &request(TraversalDirection::Out));
    assert_eq!(answer.candidates[0].records, expected);
    assert_eq!(ENCODED.get(), 3);
}

#[test]
fn an_outgoing_read_keeps_one_site_among_many_incoming_calls() {
    let mut rows = Vec::new();
    for index in 0..64 {
        let mut incoming = row(EdgeProvider::Static);
        let path = format!("src/caller{index}.ts");
        incoming.source = source(&path, 10, 20);
        let owner = incoming.owner.as_mut().expect("caller");
        owner.source = source(&path, 0, 100);
        owner.symbol = SymbolAddress::parse(&format!("rift://symbol/typescript/app#caller{index}"))
            .expect("caller address");
        owner.candidate.owner.clone_from(&owner.symbol);
        owner.member = format!("caller{index}");
        owner.candidate.member.clone_from(&owner.member);
        rows.push(incoming);
    }
    let mut outgoing = row(EdgeProvider::Static);
    outgoing.target.symbol =
        SymbolAddress::parse("rift://symbol/typescript/app#work").expect("target");
    outgoing
        .target
        .candidate
        .owner
        .clone_from(&outgoing.target.symbol);
    "work".clone_into(&mut outgoing.target.candidate.member);
    rows.insert(32, outgoing.clone());
    let publication = publication(rows);
    let incoming = read(&publication, &request(TraversalDirection::In));
    assert_eq!(incoming.candidates[0].records.len(), 64);
    assert_eq!(SITES.get(), 64);

    let answer = read(&publication, &request(TraversalDirection::Out));
    assert_eq!(answer.candidates[0].records, [outgoing]);
    assert_eq!(SITES.get(), 1);
}

#[test]
fn an_occurrence_read_reuses_qualified_sources() {
    let mut claim = row(EdgeProvider::Static);
    claim.target.source = Some(source("src/caller.ts", 0, 100));
    QUALIFIED.set(0);
    let answer = read(&publication(vec![claim]), &request(TraversalDirection::In));
    assert_eq!(answer.candidates[0].portable.len(), 1);
    assert_eq!(QUALIFIED.get(), 0);
}

#[test]
fn exact_provider_records_remain_while_portable_agreement_counts_one_use() {
    let static_row = row(EdgeProvider::Static);
    let mut lsp = row(EdgeProvider::Lsp);
    lsp.kind = ExactKind("call".to_owned());
    lsp.derivation = EdgeDerivation::Heuristic;
    lsp.confidence = Some(0.5);
    let publication = publication(vec![static_row.clone(), lsp, static_row]);
    let result = read(&publication, &request(TraversalDirection::Out));
    assert_eq!(result.candidates[0].records.len(), 2);
    assert_eq!(result.candidates[0].portable.len(), 1);
    assert_eq!(result.candidates[0].portable[0].records.len(), 2);
    let mut selected = request(TraversalDirection::Out);
    selected.providers.insert(EdgeProvider::Lsp);
    let result = read(&publication, &selected);
    assert_eq!(result.candidates[0].records[0].kind.0, "call");
    assert_eq!(result.candidates[0].records.len(), 1);
}

#[test]
fn filtering_precedes_partial_binding_grouping_and_disputes_survive() {
    let mut first = row(EdgeProvider::Static);
    first.target.source = Some(source("src/first.ts", 0, 100));
    let mut second = row(EdgeProvider::Lsp);
    second.target.source = Some(source("src/second.ts", 0, 100));
    let partial = row(EdgeProvider::Engine);
    let publication = publication(vec![partial, second.clone(), first.clone()]);
    let all = read(&publication, &request(TraversalDirection::Out));
    assert_eq!(all.candidates[0].records.len(), 3);
    assert_eq!(all.candidates[0].portable.len(), 3);
    let mut selected = request(TraversalDirection::Out);
    selected.providers = BTreeSet::from([EdgeProvider::Static, EdgeProvider::Engine]);
    let filtered = read(&publication, &selected);
    assert_eq!(filtered.candidates[0].portable.len(), 1);
    assert_eq!(
        filtered.candidates[0].portable[0].target.source,
        first.target.source
    );
    assert_eq!(filtered.candidates[0].portable[0].records.len(), 2);
    let reversed = publication.records().iter().cloned().rev().collect();
    let reordered = read(&self::publication(reversed), &selected);
    assert_eq!(
        filtered.candidates[0].records,
        reordered.candidates[0].records
    );
    assert_eq!(
        filtered.candidates[0].portable,
        reordered.candidates[0].portable
    );
}

#[test]
fn explicit_keys_link_callee_ranges_without_merging_nested_calls_or_expansions() {
    let first = row(EdgeProvider::Static);
    let mut callee = row(EdgeProvider::Lsp);
    callee.source = source("src/caller.ts", 10, 13);
    let mut nested = row(EdgeProvider::Static);
    nested.source = source("src/caller.ts", 12, 16);
    nested.key = "call:12".to_owned();
    let mut expansion = first.clone();
    expansion.key = "expansion:second".to_owned();
    let publication = publication(vec![first, callee, nested, expansion]);
    let result = read(&publication, &request(TraversalDirection::Out));
    assert_eq!(result.candidates[0].records.len(), 4);
    assert_eq!(result.candidates[0].portable.len(), 3);
}

#[test]
fn ownerless_uses_and_distinct_generated_callable_scopes_survive() {
    let mut first = row(EdgeProvider::Static);
    first.owner = None;
    first.target.scope = Some(
        SourceAddress::parse(
            "rift://source?namespace=local&project=app&worktree=main&key=expansion.first",
        )
        .expect("scope"),
    );
    let mut second = first.clone();
    second.target.scope = Some(
        SourceAddress::parse(
            "rift://source?namespace=local&project=app&worktree=main&key=expansion.second",
        )
        .expect("scope"),
    );
    let publication = publication(vec![first, second]);
    let incoming = read(&publication, &request(TraversalDirection::In));
    assert_eq!(incoming.candidates[0].portable.len(), 2);
    assert!(
        incoming.candidates[0]
            .records
            .iter()
            .all(|row| row.owner.is_none())
    );
    let outgoing = read(&publication, &request(TraversalDirection::Out));
    assert_eq!(outgoing.candidates.len(), 1);
    assert!(outgoing.candidates[0].records.is_empty());
}

#[test]
fn selected_contributions_do_not_expand_back_to_all_candidate_members() {
    let first = contribution("caller", "src/caller.ts");
    let second = contribution("second", "src/other.ts");
    let catalog = SymbolCandidateCatalog::new(vec![first.clone(), second], true);
    let mut selected = request(TraversalDirection::Out);
    selected.symbol.source = Some(first.source().uri.clone());
    let members = catalog
        .selected_contributions(&selected.symbol)
        .expect("selected member");
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].member(), first.member());
    let publication = publication(vec![row(EdgeProvider::Static)]);
    let result = publication
        .read(&catalog, &context(), &evidence(), &selected)
        .expect("source read");
    assert_eq!(result.candidates[0].sources.len(), 1);
    assert_eq!(result.candidates[0].records.len(), 1);
    selected.symbol.source = Some(source("src/other.ts", 0, 100));
    let result = publication
        .read(&catalog, &context(), &evidence(), &selected)
        .expect("other source");
    assert!(result.candidates[0].records.is_empty());
}

#[test]
fn a_source_selection_keeps_binding_only_incoming_entries_of_the_selected_candidate() {
    let mut binding_only = row(EdgeProvider::Static);
    binding_only.target.source = None;
    let publication = publication(vec![binding_only]);
    let mut selected = request(TraversalDirection::In);
    selected.symbol.source = Some(source("src/caller.ts", 0, 100));
    let result = publication
        .read(&catalog(), &context(), &evidence(), &selected)
        .expect("binding-only incoming read");
    assert_eq!(result.candidates[0].records.len(), 1);
    assert!(result.candidates[0].records[0].target.source.is_none());
}

#[test]
fn portable_kind_selection_retains_original_claim_without_other_portable_kinds() {
    let mut original = row(EdgeProvider::Static);
    original.kinds.push(EdgeKind::References);
    let publication = publication(vec![original.clone()]);
    let mut selected = request(TraversalDirection::Out);
    selected.kinds.insert(EdgeKind::Calls);
    let answer = read(&publication, &selected);
    assert_eq!(answer.candidates[0].records, [original]);
    assert_eq!(answer.candidates[0].portable.len(), 1);
    assert_eq!(answer.candidates[0].portable[0].kind, Some(EdgeKind::Calls));
}

#[test]
fn coverage_context_and_failed_selection_never_prove_empty_adjacency() {
    let mut publication = publication(Vec::new());
    let result = read(&publication, &request(TraversalDirection::Out));
    assert!(result.candidates[0].records.is_empty());
    assert!(result.complete);
    publication.coverage.insert(EdgeProvider::Lsp, false);
    let uncovered = read(&publication, &request(TraversalDirection::Out));
    assert!(uncovered.candidates[0].records.is_empty());
    assert!(!uncovered.complete);
    let mut selected = request(TraversalDirection::Out);
    selected.providers.insert(EdgeProvider::Static);
    let covered = read(&publication, &selected);
    assert!(covered.candidates[0].records.is_empty());
    assert!(covered.complete);
    selected.symbol.binding = Some(
        SymbolBinding::new(BTreeMap::from([("module".to_owned(), "other".to_owned())]))
            .expect("binding"),
    );
    assert_eq!(
        publication
            .read(&catalog(), &context(), &evidence(), &selected)
            .expect_err("selection"),
        SymbolUnavailableReason::Selection
    );
    selected.symbol.binding = None;
    let other = LocalContext::capture(
        SourceAddress::parse(
            "rift://source?namespace=local&project=app&worktree=other&path=src/caller.ts",
        )
        .expect("source"),
        ResolverInputs::default(),
    )
    .expect("other context");
    assert_eq!(
        publication
            .read(&catalog(), &other, &evidence(), &selected)
            .expect_err("context"),
        SymbolUnavailableReason::Selection
    );
}

#[test]
fn invalid_evidence_and_unmapped_exact_kinds_keep_their_contract() {
    let mut unmapped = row(EdgeProvider::Static);
    unmapped.kinds.clear();
    unmapped.kind = ExactKind("custom".to_owned());
    let publication = publication(vec![unmapped]);
    let result = read(&publication, &request(TraversalDirection::Out));
    assert_eq!(result.candidates[0].records.len(), 1);
    assert_eq!(result.candidates[0].portable.len(), 1);
    assert_eq!(result.candidates[0].portable[0].kind, None);
    assert_eq!(result.candidates[0].portable[0].records, [0]);
    let mut invalid = row(EdgeProvider::Static);
    invalid.confidence = Some(0.5);
    assert!(!invalid.has_valid_evidence());
    invalid.derivation = EdgeDerivation::Heuristic;
    assert!(invalid.has_valid_evidence());
    invalid.confidence = Some(f64::NAN);
    assert!(!invalid.has_valid_evidence());
}

#[test]
fn full_binding_selects_empty_adjacency_before_candidate_paging() {
    let first = contribution("caller", "src/caller.ts");
    let second_key = SymbolCandidateIdentity::new(
        first.identity().owner().clone(),
        SymbolBinding::new(BTreeMap::from([("module".to_owned(), "writer".to_owned())]))
            .expect("binding"),
        first.member().clone(),
    );
    let facts = PortableSymbolFacts::new(
        Language {
            name: "typescript".to_owned(),
            dialect: None,
        },
        "run",
        "app::run",
        ExactKind("function".to_owned()),
    );
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Project { package: None }),
        SourceKind::Authored,
    )
    .expect("origin");
    let second = CandidateContribution::new(
        second_key,
        first.address().clone(),
        first.source().uri.clone(),
        &facts,
        &origin,
    );
    let catalog = SymbolCandidateCatalog::new(vec![first, second], true);
    let publication = publication(vec![row(EdgeProvider::Static)]);
    let mut selected = request(TraversalDirection::In);
    selected.symbol.max_results = 1;
    selected.symbol.page = 2;
    let page = publication
        .read(&catalog, &context(), &evidence(), &selected)
        .expect("second candidate");
    assert_eq!(page.pagination.total, 2);
    assert_eq!(page.candidates.len(), 1);
    assert!(page.candidates[0].records.is_empty());
    selected.symbol.page = 1;
    selected.symbol.binding = Some(
        SymbolBinding::new(BTreeMap::from([("module".to_owned(), "writer".to_owned())]))
            .expect("binding"),
    );
    let selected = publication
        .read(&catalog, &context(), &evidence(), &selected)
        .expect("full binding");
    assert_eq!(selected.pagination.total, 1);
    assert!(selected.candidates[0].records.is_empty());
}

#[test]
fn publication_preserves_producer_revision_and_refuses_invalid_claims() {
    let mut claim = row(EdgeProvider::Lsp);
    claim.producer = Some(rift_protocol::producer::FactProducer {
        name: rift_protocol::producer::ProducerName::parse("external-analyzer").expect("producer"),
        revision: rift_protocol::producer::ProducerRevision::parse("1.2.3").expect("revision"),
    });
    let published = publication(vec![claim.clone()]);
    assert_eq!(published.records(), [claim.clone()]);
    claim.provider_revision = 0;
    assert_eq!(
        OccurrencePublication::new(
            vec![claim],
            BTreeMap::from([(EdgeProvider::Lsp, true)]),
            context(),
            evidence(),
        )
        .expect_err("zero revision"),
        SymbolUnavailableReason::CorruptPublication
    );
    let mut claim = row(EdgeProvider::Static);
    claim.owner.as_mut().expect("owner").member.clear();
    assert_eq!(
        OccurrencePublication::new(
            vec![claim],
            BTreeMap::from([(EdgeProvider::Static, true)]),
            context(),
            evidence(),
        )
        .expect_err("invalid member"),
        SymbolUnavailableReason::CorruptPublication
    );
}

#[test]
fn candidate_selection_retains_competing_target_claims_for_the_same_use() {
    let first = row(EdgeProvider::Static);
    let mut other = row(EdgeProvider::Lsp);
    other.target.candidate.binding =
        SymbolBinding::new(BTreeMap::from([("module".to_owned(), "other".to_owned())]))
            .expect("other binding");
    for rows in [
        vec![first.clone(), other.clone()],
        vec![other.clone(), first],
    ] {
        ENCODED.set(0);
        let result = read(&publication(rows), &request(TraversalDirection::In));
        assert_eq!(result.candidates[0].records.len(), 2);
        assert!(result.candidates[0].records.contains(&other));
        assert_eq!(result.candidates[0].portable.len(), 2);
        assert_eq!(ENCODED.get(), 2);
    }
}

#[test]
fn a_source_selected_read_keeps_a_claim_reaching_another_member_of_its_candidate() {
    let first = contribution("caller", "src/a.ts");
    let second = contribution("caller-b", "src/b.ts");
    let catalog = SymbolCandidateCatalog::new(vec![first.clone(), second.clone()], true);
    let mut reaching_a = row(EdgeProvider::Static);
    reaching_a.target.source = Some(first.source().uri.clone());
    let mut reaching_b = row(EdgeProvider::Lsp);
    reaching_b.target.source = Some(second.source().uri.clone());
    let publication = publication(vec![reaching_a, reaching_b.clone()]);
    let mut selected = request(TraversalDirection::In);
    selected.symbol.source = Some(first.source().uri.clone());
    let result = publication
        .read(&catalog, &context(), &evidence(), &selected)
        .expect("source-selected read");
    assert_eq!(result.candidates[0].records.len(), 2);
    assert!(result.candidates[0].records.contains(&reaching_b));
}

#[test]
fn agreeing_provider_members_and_implicit_context_share_one_portable_use() {
    let first = contribution("caller", "src/caller.ts");
    let second = contribution("caller", "src/caller.ts").with_member(ContributionReference::new(
        ProviderId::new("lsp").expect("provider"),
        ProviderSymbolId::new("caller-evidence").expect("member"),
    ));
    let catalog = SymbolCandidateCatalog::new(vec![first, second.clone()], true);
    let mut lsp = row(EdgeProvider::Lsp);
    lsp.owner = Some(OccurrenceOwner::from(&second));
    lsp.owner.as_mut().expect("owner").source =
        SourceAddress::parse("rift://source?namespace=local&path=src/caller.ts#0-100")
            .expect("unqualified owner");
    lsp.source = SourceAddress::parse("rift://source?namespace=local&path=src/caller.ts#10-20")
        .expect("unqualified use");
    let publication = publication(vec![row(EdgeProvider::Static), lsp]);
    let result = publication
        .read(
            &catalog,
            &context(),
            &evidence(),
            &request(TraversalDirection::Out),
        )
        .expect("context and members");
    assert_eq!(result.candidates[0].records.len(), 2);
    assert_eq!(result.candidates[0].portable.len(), 1);
}

#[test]
fn a_read_keeps_every_competing_target_and_filters_providers() {
    let rows = (0..300)
        .map(|index| {
            let mut row = row(if index == 0 {
                EdgeProvider::Static
            } else {
                EdgeProvider::Lsp
            });
            row.target.source = Some(source(&format!("src/target-{index}.ts"), 0, 100));
            row
        })
        .collect();
    let publication = publication(rows);
    let mut selected = request(TraversalDirection::Out);
    assert_eq!(
        read(&publication, &selected).candidates[0].records.len(),
        300
    );
    selected.providers.insert(EdgeProvider::Static);
    let result = read(&publication, &selected);
    assert_eq!(result.candidates[0].portable.len(), 1);
}

#[test]
fn agreeing_providers_count_one_use_and_disputes_stay_separate() {
    for disputed in [false, true] {
        let mut first = row(EdgeProvider::Static);
        first.target.source = Some(source("src/target.ts", 0, 100));
        let mut second = row(EdgeProvider::Lsp);
        second.target.source = Some(source(
            if disputed {
                "src/other.ts"
            } else {
                "src/target.ts"
            },
            0,
            100,
        ));
        let publication = publication(vec![first, second, row(EdgeProvider::Engine)]);
        let direct = read(&publication, &request(TraversalDirection::Out));
        assert_eq!(direct.candidates[0].records.len(), 3);
        assert_eq!(
            direct.candidates[0].portable.len(),
            if disputed { 3 } else { 1 }
        );
    }
}

#[test]
fn a_resolver_input_change_refuses_the_publication() {
    let publication = publication(Vec::new());
    let observed = |identity: Option<u8>| {
        LocalContext::capture(
            context().source().clone(),
            ResolverInputs::new(vec![rift_protocol::context::ResolverInput {
                source: source("Cargo.lock", 0, 1).without_range(),
                identity: identity.map(|byte| rift_protocol::file_identity::FileIdentity::Blob {
                    id: rift_protocol::file_identity::GitBlobId::from_bytes([byte; 20]),
                    length: 1,
                }),
            }])
            .expect("inputs"),
        )
        .expect("context")
    };
    for changed in [observed(None), observed(Some(7))] {
        assert_eq!(
            publication
                .read(
                    &catalog(),
                    &changed,
                    &evidence(),
                    &request(TraversalDirection::Out)
                )
                .expect_err("changed resolver input"),
            SymbolUnavailableReason::Selection
        );
    }
}

#[test]
fn distinct_kinds_target_sources_and_callable_scopes_survive_exact_deduplication() {
    let mut records = Vec::new();
    for kind in [EdgeKind::Reads, EdgeKind::Writes, EdgeKind::Calls] {
        let mut record = row(EdgeProvider::Engine);
        record.kind = ExactKind(kind.as_ref().to_owned());
        record.kinds = vec![kind];
        record.target.source = Some(source("src/first.ts", 0, 100));
        record.target.scope = Some(source("src/first.ts", 10, 20));
        records.push(record);
    }
    let mut other_source = records[0].clone();
    other_source.target.source = Some(source("src/second.ts", 0, 100));
    records.push(other_source);
    let mut other_scope = records[0].clone();
    other_scope.target.scope = Some(source("src/first.ts", 30, 40));
    records.push(other_scope);
    let original = records.clone();
    records.extend(original.clone());
    let answer = read(&publication(records), &request(TraversalDirection::Out));
    assert_eq!(answer.candidates[0].records.len(), original.len());
    assert!(
        original
            .iter()
            .all(|record| answer.candidates[0].records.contains(record))
    );
    assert_eq!(answer.candidates[0].portable.len(), original.len());
}
