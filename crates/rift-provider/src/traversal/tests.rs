use std::collections::{BTreeMap, BTreeSet};

use rift_protocol::{
    identity::{SourceAddress, SymbolAddress},
    occurrence::{OccurrenceCandidate, OccurrenceOwner, OccurrenceTarget, StoredOccurrence},
    read::{EdgeDerivation, EdgeKind, EdgeProvider, ExactKind},
    search::TraversalDirection,
    symbol_read::{SymbolBinding, SymbolUnavailableReason},
};

use super::{
    FlowEnd, FlowEvidence, FlowFilter, FlowReachLimits, FlowWalk, FlowWalkLimits, VisitClaims,
    WalkStep, reach, walk,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const LIMITS: FlowWalkLimits = FlowWalkLimits {
    flows_max: 8,
    skip: 0,
};

fn source(path: &str, start: u64, end: u64) -> Result<SourceAddress, rift_error::RiftError> {
    SourceAddress::parse(&format!(
        "rift://source?namespace=local&project=local&worktree=local&path={path}#{start}-{end}"
    ))
}

fn candidate(
    name: &str,
    binding: &[(&str, &str)],
) -> Result<OccurrenceCandidate, Box<dyn std::error::Error>> {
    let facts = binding
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<_, _>>();
    Ok(OccurrenceCandidate {
        owner: SymbolAddress::parse(&format!("rift://symbol/typescript/app#{name}"))?,
        binding: SymbolBinding::new(facts)?,
        provider: "syntax".to_owned(),
        member: name.to_owned(),
    })
}

/// The visit of `name` at its contribution `path` bytes `start..end`.
fn visit(
    name: &str,
    path: &str,
    start: u64,
    end: u64,
) -> Result<OccurrenceTarget, Box<dyn std::error::Error>> {
    bound_visit(name, &[], path, start, end)
}

fn bound_visit(
    name: &str,
    binding: &[(&str, &str)],
    path: &str,
    start: u64,
    end: u64,
) -> Result<OccurrenceTarget, Box<dyn std::error::Error>> {
    Ok(OccurrenceTarget {
        revision: None,
        candidate: candidate(name, binding)?,
        symbol: SymbolAddress::parse(&format!("rift://symbol/typescript/app#{name}"))?,
        source: Some(source(path, start, end)?),
        scope: None,
    })
}

/// A resolved `calls` claim by `provider` at bytes `at` inside `owner`, reaching `target`.
fn claim(
    owner: &OccurrenceTarget,
    at: (u64, u64),
    target: &OccurrenceTarget,
    provider: EdgeProvider,
) -> Result<StoredOccurrence, Box<dyn std::error::Error>> {
    let owner_source = owner.source.clone().ok_or("owner without source")?;
    Ok(StoredOccurrence {
        source: owner_source.with_range(rift_protocol::read::TextRange {
            start: at.0,
            end: at.1,
        })?,
        key: format!("use:{}", at.0),
        owner: Some(OccurrenceOwner {
            candidate: owner.candidate.clone(),
            symbol: owner.symbol.clone(),
            provider: owner.candidate.provider.clone(),
            member: owner.candidate.member.clone(),
            source: owner_source,
        }),
        target: OccurrenceTarget {
            revision: None,
            candidate: target.candidate.clone(),
            symbol: target.symbol.clone(),
            source: target.source.clone(),
            scope: target.scope.clone(),
        },
        kind: ExactKind("calls".to_owned()),
        kinds: vec![EdgeKind::Calls],
        provider,
        provider_revision: 1,
        producer: None,
        derivation: EdgeDerivation::Resolution,
        confidence: None,
    })
}

fn call(
    owner: &OccurrenceTarget,
    at: (u64, u64),
    target: &OccurrenceTarget,
) -> Result<StoredOccurrence, Box<dyn std::error::Error>> {
    claim(owner, at, target, EdgeProvider::Static)
}

/// Claims served from memory; records every visit the walk asked about.
#[derive(Default)]
struct Claims {
    records: Vec<StoredOccurrence>,
    scopes: Vec<SourceAddress>,
    gaps: Vec<OccurrenceTarget>,
    asked: Vec<OccurrenceTarget>,
}

impl FlowEvidence for Claims {
    fn claims(
        &mut self,
        visit: &OccurrenceTarget,
        direction: TraversalDirection,
    ) -> Result<VisitClaims, SymbolUnavailableReason> {
        self.asked.push(visit.clone());
        let entering = self
            .records
            .iter()
            .filter(|record| record.target.candidate == visit.candidate)
            .map(|record| record.key.clone())
            .collect::<BTreeSet<_>>();
        Ok(VisitClaims {
            records: self
                .records
                .iter()
                .filter(|record| match direction {
                    TraversalDirection::Out => {
                        record.owner.as_ref().map(|owner| &owner.candidate)
                            == Some(&visit.candidate)
                    }
                    TraversalDirection::In => entering.contains(&record.key),
                })
                .cloned()
                .collect(),
            scopes: self.scopes.clone(),
            complete: !self.gaps.contains(visit),
        })
    }
}

fn end(visits: &[&OccurrenceTarget]) -> FlowEnd {
    FlowEnd {
        candidates: visits.iter().map(|visit| visit.candidate.clone()).collect(),
        source: None,
        external: BTreeSet::new(),
        by_name: false,
    }
}

fn symbols(walk: &FlowWalk) -> Vec<Vec<String>> {
    walk.flows
        .iter()
        .map(|flow| {
            flow.iter()
                .map(|step| step.visit.candidate.member.clone())
                .collect()
        })
        .collect()
}

fn run(
    claims: &mut Claims,
    from: &OccurrenceTarget,
    to: &FlowEnd,
    limits: FlowWalkLimits,
) -> Result<FlowWalk, String> {
    walk_with(claims, from, to, limits, &FlowFilter::outgoing())
}

fn walk_with(
    claims: &mut Claims,
    from: &OccurrenceTarget,
    to: &FlowEnd,
    limits: FlowWalkLimits,
    filter: &FlowFilter,
) -> Result<FlowWalk, String> {
    walk(vec![from.clone()], to, claims, limits, filter, None)
        .map_err(|reason| format!("{reason:?}"))
}

fn incoming() -> FlowFilter {
    FlowFilter {
        direction: TraversalDirection::In,
        kinds: BTreeSet::new(),
    }
}

/// A resolved claim of `kind` at bytes `at` inside `owner`, reaching `target`.
fn related(
    owner: &OccurrenceTarget,
    at: (u64, u64),
    target: &OccurrenceTarget,
    (exact, kind): (&str, EdgeKind),
) -> Result<StoredOccurrence, Box<dyn std::error::Error>> {
    let mut record = call(owner, at, target)?;
    record.kind = ExactKind(exact.to_owned());
    record.kinds = vec![kind];
    Ok(record)
}

#[test]
fn an_accepted_external_target_ends_the_branch_as_a_hop() -> TestResult {
    let load = visit("load", "src/config.rs", 0, 57)?;
    let read = SymbolAddress::parse("rift://symbol/rust/std/fs#read_to_string")?;
    let outside = OccurrenceTarget {
        revision: Some(rift_protocol::revision::Revision::parse(
            "pkg:cargo/demo@1.0.0",
        )?),
        candidate: OccurrenceCandidate {
            owner: read.clone(),
            binding: SymbolBinding::default(),
            provider: "syntax".to_owned(),
            member: "read_to_string".to_owned(),
        },
        symbol: read.clone(),
        source: Some(source("std/src/fs.rs", 0, 10)?),
        scope: None,
    };
    let mut record = call(&load, (30, 49), &outside)?;
    record.target.revision.clone_from(&outside.revision);
    let mut claims = Claims {
        records: vec![record],
        ..Claims::default()
    };
    let to = FlowEnd {
        external: BTreeSet::from([read]),
        ..FlowEnd::default()
    };
    let found = run(&mut claims, &load, &to, LIMITS)?;
    assert_eq!(found.flows.len(), 1);
    assert_eq!(found.flows[0].len(), 2);
    assert_eq!(found.flows[0][1].kind, Some(ExactKind("calls".to_owned())));
    assert!(
        !claims.asked.contains(&outside),
        "the walk does not enter the external target"
    );
    Ok(())
}

#[test]
fn a_use_that_names_the_end_by_syntax_is_a_last_hop_alone() -> TestResult {
    let named = |address: &str| -> Result<OccurrenceTarget, Box<dyn std::error::Error>> {
        let symbol = SymbolAddress::parse(address)?;
        Ok(OccurrenceTarget {
            revision: None,
            candidate: OccurrenceCandidate {
                owner: symbol.clone(),
                binding: SymbolBinding::default(),
                provider: "syntax".to_owned(),
                member: address.to_owned(),
            },
            symbol,
            source: None,
            scope: None,
        })
    };
    let load = visit("load", "src/config.rs", 0, 57)?;
    let read = named("rift://symbol/rust/std/fs#read_to_string")?;
    let other = named("rift://symbol/rust/std/fs#read")?;
    let by = |target, derivation| -> Result<StoredOccurrence, Box<dyn std::error::Error>> {
        let mut record = call(&load, (30, 49), target)?;
        record.derivation = derivation;
        Ok(record)
    };
    let syntax = EdgeDerivation::Syntax;
    // The call leads to the end when the end takes names and each claim of the call names it.
    for (records, by_name, flows) in [
        (vec![by(&read, syntax)?], true, 1),
        (vec![by(&read, syntax)?], false, 0),
        (vec![by(&read, syntax)?, by(&other, syntax)?], true, 0),
        (vec![by(&other, syntax)?], true, 0),
        (vec![by(&read, EdgeDerivation::Heuristic)?], true, 0),
    ] {
        let mut claims = Claims {
            records,
            ..Claims::default()
        };
        let to = FlowEnd {
            external: BTreeSet::from([read.symbol.clone()]),
            by_name,
            ..FlowEnd::default()
        };
        let found = run(&mut claims, &load, &to, LIMITS)?;
        assert_eq!(found.flows.len(), flows, "{:#?}", claims.records);
        assert_eq!(found.stopped.len(), 1 - flows, "{:#?}", claims.records);
        assert!(!claims.asked.contains(&read), "the walk does not enter it");
    }
    Ok(())
}

#[test]
fn an_incoming_walk_follows_each_claim_back_to_its_owner() -> TestResult {
    let button = visit("Button", "src/Button.tsx", 37, 127)?;
    let label = visit("label", "src/label.ts", 0, 57)?;
    let format = visit("formatLabel", "src/label.ts", 59, 130)?;
    let mut claims = Claims {
        records: vec![
            call(&button, (107, 114), &label)?,
            call(&label, (30, 49), &format)?,
        ],
        ..Claims::default()
    };
    let found = walk_with(&mut claims, &format, &end(&[&button]), LIMITS, &incoming())?;
    assert!((found.covered && found.stopped.is_empty()));
    assert_eq!(
        symbols(&found),
        vec![vec![
            "formatLabel".to_owned(),
            "label".to_owned(),
            "Button".to_owned()
        ]]
    );
    assert_eq!(found.flows[0][1].kind, Some(ExactKind("calls".to_owned())));
    Ok(())
}

#[test]
fn an_incoming_walk_reaches_the_closure_scope_around_the_use() -> TestResult {
    let make = visit("makeLabel", "src/label.ts", 0, 100)?;
    let label = visit("label", "src/label.ts", 110, 160)?;
    let mut claims = Claims {
        records: vec![call(&make, (55, 62), &label)?],
        scopes: vec![source("src/label.ts", 41, 70)?],
        ..Claims::default()
    };
    let found = walk_with(&mut claims, &label, &end(&[&make]), LIMITS, &incoming())?;
    assert_eq!(found.flows.len(), 1);
    assert_eq!(
        found.flows[0][1].visit.scope,
        Some(source("src/label.ts", 41, 70)?),
        "the use runs inside the closure body"
    );
    Ok(())
}

#[test]
fn an_incoming_walk_stops_where_providers_disagree_on_the_target() -> TestResult {
    let button = visit("Button", "src/Button.tsx", 0, 200)?;
    let label = visit("label", "src/label.ts", 0, 57)?;
    let other = visit("other", "src/other.ts", 0, 40)?;
    let mut claims = Claims {
        records: vec![
            call(&button, (20, 31), &label)?,
            claim(&button, (20, 31), &other, EdgeProvider::Lsp)?,
        ],
        ..Claims::default()
    };
    let found = walk_with(&mut claims, &label, &end(&[&button]), LIMITS, &incoming())?;
    assert!(found.flows.is_empty());
    assert_eq!(found.stopped.len(), 1);
    assert_eq!(found.stopped[0].visit, label);
    assert_eq!(found.stopped[0].claims.len(), 2);
    assert_eq!(found.stopped[0].ambiguous_caller(), Some(&button.symbol));
    Ok(())
}

#[test]
fn only_call_claims_make_an_ambiguous_call() -> TestResult {
    let button = visit("Button", "src/Button.tsx", 0, 200)?;
    let label = visit("label", "src/label.ts", 0, 57)?;
    let other = visit("other", "src/other.ts", 0, 40)?;
    let mut read = claim(&button, (20, 31), &other, EdgeProvider::Lsp)?;
    read.kind = ExactKind("reads".to_owned());
    read.kinds = vec![EdgeKind::Reads];
    let mut claims = Claims {
        records: vec![call(&button, (20, 31), &label)?, read],
        ..Claims::default()
    };
    let found = walk_with(
        &mut claims,
        &button,
        &end(&[&other]),
        LIMITS,
        &FlowFilter::outgoing(),
    )?;
    assert_eq!(found.stopped.len(), 1, "providers disagree on the use");
    assert_eq!(
        found.stopped[0].ambiguous_caller(),
        None,
        "the call itself has one target"
    );
    Ok(())
}

#[test]
fn distinct_relations_keep_their_original_claims_at_one_occurrence() -> TestResult {
    let button = visit("Button", "src/Button.tsx", 0, 200)?;
    let label = visit("label", "src/label.ts", 0, 57)?;
    let other = visit("other", "src/other.ts", 0, 40)?;
    let reference = |target: &OccurrenceTarget| {
        claim(&button, (20, 31), target, EdgeProvider::Lsp).map(|mut record| {
            record.kind = ExactKind("references".to_owned());
            record.kinds = vec![EdgeKind::References];
            record
        })
    };
    let mut joined = Claims {
        records: vec![call(&button, (20, 31), &label)?, reference(&label)?],
        ..Claims::default()
    };
    let to_label = end(&[&label]);
    let found = walk_with(
        &mut joined,
        &button,
        &to_label,
        LIMITS,
        &FlowFilter::outgoing(),
    )?;
    assert!(found.stopped.is_empty());
    let kinds: Vec<_> = found
        .flows
        .iter()
        .map(|flow| flow[1].kind.clone())
        .collect();
    assert_eq!(
        kinds,
        [
            Some(ExactKind("calls".to_owned())),
            Some(ExactKind("references".to_owned()))
        ]
    );
    let backward = walk_with(&mut joined, &label, &end(&[&button]), LIMITS, &incoming())?;
    assert_eq!(
        backward
            .flows
            .iter()
            .map(|flow| flow[1].kind.clone())
            .collect::<Vec<_>>(),
        kinds
    );
    let reached = reach(
        vec![button.clone()],
        &mut joined,
        FlowReachLimits { depth_max: 1 },
        &FlowFilter::outgoing(),
    )
    .map_err(|reason| format!("{reason:?}"))?;
    let [found] = reached.reached.as_slice() else {
        return Err("one reached visit expected".into());
    };
    let providers: BTreeSet<_> = found.path[0]
        .claims
        .iter()
        .map(|record| record.provider)
        .collect();
    assert_eq!(providers, BTreeSet::from([EdgeProvider::Static]));
    assert_eq!(found.path[0].claims[0].kind, ExactKind("calls".to_owned()));
    assert_eq!(joined.records[1].kind, ExactKind("references".to_owned()));
    let mut split = Claims {
        records: vec![call(&button, (20, 31), &label)?, reference(&other)?],
        ..Claims::default()
    };
    let stopped = walk_with(
        &mut split,
        &button,
        &to_label,
        LIMITS,
        &FlowFilter::outgoing(),
    )?;
    assert!(stopped.flows.is_empty());
    assert_eq!(stopped.stopped.len(), 1);
    assert_eq!(stopped.stopped[0].claims, split.records);
    Ok(())
}

#[test]
fn a_kind_filter_follows_only_the_requested_relations() -> TestResult {
    let button = visit("Button", "src/Button.tsx", 0, 200)?;
    let label = visit("label", "src/label.ts", 0, 57)?;
    let theme = visit("theme", "src/theme.ts", 0, 40)?;
    let mut claims = Claims {
        records: vec![
            call(&button, (20, 31), &label)?,
            related(
                &button,
                (40, 45),
                &theme,
                ("references", EdgeKind::References),
            )?,
        ],
        ..Claims::default()
    };
    let calls = FlowFilter {
        direction: TraversalDirection::Out,
        kinds: BTreeSet::from([EdgeKind::Calls]),
    };
    let to_theme = walk_with(&mut claims, &button, &end(&[&theme]), LIMITS, &calls)?;
    assert!(to_theme.flows.is_empty());
    assert!((to_theme.covered && to_theme.stopped.is_empty()));
    let to_label = walk_with(&mut claims, &button, &end(&[&label]), LIMITS, &calls)?;
    assert_eq!(to_label.flows.len(), 1);
    let incoming_references = FlowFilter {
        direction: TraversalDirection::In,
        kinds: BTreeSet::from([EdgeKind::References]),
    };
    let referenced = walk_with(
        &mut claims,
        &theme,
        &end(&[&button]),
        LIMITS,
        &incoming_references,
    )?;
    assert_eq!(referenced.flows.len(), 1);
    assert_eq!(
        referenced.flows[0][1].kind,
        Some(ExactKind("references".to_owned()))
    );
    Ok(())
}

#[test]
fn a_flow_records_each_step_and_the_exact_kind_that_reached_it() -> TestResult {
    let button = visit("Button", "src/Button.tsx", 37, 127)?;
    let label = visit("label", "src/label.ts", 0, 57)?;
    let format = visit("formatLabel", "src/label.ts", 59, 130)?;
    let mut claims = Claims {
        records: vec![
            call(&button, (107, 114), &label)?,
            call(&label, (30, 49), &format)?,
        ],
        ..Claims::default()
    };
    let found = run(&mut claims, &button, &end(&[&format]), LIMITS)?;
    assert!((found.covered && found.stopped.is_empty()));
    assert_eq!(
        found.flows,
        vec![vec![
            WalkStep {
                visit: button,
                kind: None
            },
            WalkStep {
                visit: label,
                kind: Some(ExactKind("calls".to_owned()))
            },
            WalkStep {
                visit: format,
                kind: Some(ExactKind("calls".to_owned()))
            },
        ]]
    );
    Ok(())
}

#[test]
fn a_recursive_symbol_returns_to_itself_and_the_walk_ends() -> TestResult {
    let walker = visit("walk", "src/walk.ts", 0, 80)?;
    let helper = visit("helper", "src/walk.ts", 90, 140)?;
    let mut claims = Claims {
        records: vec![
            call(&walker, (20, 26), &walker)?,
            call(&walker, (40, 48), &helper)?,
            call(&helper, (100, 106), &walker)?,
        ],
        ..Claims::default()
    };
    let found = run(&mut claims, &walker, &end(&[&walker]), LIMITS)?;
    assert!((found.covered && found.stopped.is_empty()));
    assert_eq!(
        symbols(&found),
        vec![
            vec!["walk".to_owned(), "walk".to_owned()],
            vec!["walk".to_owned(), "helper".to_owned(), "walk".to_owned()]
        ]
    );
    assert_eq!(
        claims.asked.len(),
        2,
        "each reached visit is read once: {:?}",
        claims.asked
    );
    Ok(())
}

#[test]
fn an_exact_source_start_walks_only_that_contribution() -> TestResult {
    let first = visit("parse", "src/parse.ts", 0, 50)?;
    let second = visit("parse", "src/parse.ts", 60, 120)?;
    let left = visit("left", "src/left.ts", 0, 20)?;
    let right = visit("right", "src/right.ts", 0, 20)?;
    let mut claims = Claims {
        records: vec![
            call(&first, (10, 15), &left)?,
            call(&second, (70, 75), &right)?,
        ],
        ..Claims::default()
    };
    let to_right = run(&mut claims, &first, &end(&[&right]), LIMITS)?;
    assert!(to_right.flows.is_empty());
    assert!(
        (to_right.covered && to_right.stopped.is_empty()),
        "an uninterrupted empty walk proves no flow"
    );
    let to_left = run(&mut claims, &first, &end(&[&left]), LIMITS)?;
    assert_eq!(
        symbols(&to_left),
        vec![vec!["parse".to_owned(), "left".to_owned()]]
    );
    Ok(())
}

#[test]
fn an_exact_source_end_filters_established_paths() -> TestResult {
    let caller = visit("main", "src/main.ts", 0, 90)?;
    let first = visit("parse", "src/parse.ts", 0, 50)?;
    let second = visit("parse", "src/parse.ts", 60, 120)?;
    let mut claims = Claims {
        records: vec![call(&caller, (10, 15), &first)?],
        ..Claims::default()
    };
    let exact = FlowEnd {
        source: second.source.clone(),
        ..end(&[&second])
    };
    let found = run(&mut claims, &caller, &exact, LIMITS)?;
    assert!(found.flows.is_empty());
    assert!((found.covered && found.stopped.is_empty()));
    let exact = FlowEnd {
        source: first.source.clone(),
        ..end(&[&first])
    };
    assert_eq!(run(&mut claims, &caller, &exact, LIMITS)?.flows.len(), 1);
    Ok(())
}

#[test]
fn an_alias_step_keeps_its_exact_kind() -> TestResult {
    let caller = visit("main", "src/main.ts", 0, 90)?;
    let alias = visit("read", "src/index.ts", 0, 30)?;
    let target = visit("read_impl", "src/read.ts", 0, 40)?;
    let mut aliased = call(&alias, (5, 9), &target)?;
    aliased.kind = ExactKind("aliases".to_owned());
    aliased.kinds = vec![EdgeKind::Aliases];
    let mut claims = Claims {
        records: vec![call(&caller, (10, 14), &alias)?, aliased],
        ..Claims::default()
    };
    let found = run(&mut claims, &caller, &end(&[&target]), LIMITS)?;
    let kinds = found.flows[0]
        .iter()
        .map(|step| step.kind.as_ref().map(|kind| kind.0.clone()))
        .collect::<Vec<_>>();
    assert_eq!(
        kinds,
        vec![None, Some("calls".to_owned()), Some("aliases".to_owned())]
    );
    Ok(())
}

#[test]
fn a_closure_body_runs_only_through_a_call_that_enters_it() -> TestResult {
    let button = visit("Button", "src/Button.tsx", 0, 200)?;
    let make = visit("makeLabel", "src/label.ts", 0, 100)?;
    let closure = OccurrenceTarget {
        scope: Some(source("src/label.ts", 41, 70)?),
        ..make.clone()
    };
    let label = visit("label", "src/label.ts", 110, 160)?;
    let other = visit("other", "src/label.ts", 170, 190)?;
    let mut claims = Claims {
        records: vec![
            call(&button, (20, 31), &make)?,
            call(&button, (40, 52), &closure)?,
            call(&make, (55, 62), &label)?,
            call(&make, (80, 87), &other)?,
        ],
        scopes: vec![source("src/label.ts", 41, 70)?],
        ..Claims::default()
    };
    let to_label = run(&mut claims, &button, &end(&[&label]), LIMITS)?;
    assert_eq!(
        symbols(&to_label),
        vec![vec![
            "Button".to_owned(),
            "makeLabel".to_owned(),
            "label".to_owned()
        ]]
    );
    assert_eq!(
        to_label.flows[0][1].visit, closure,
        "only the closure call runs its body"
    );
    let created = run(&mut claims, &make, &end(&[&label]), LIMITS)?;
    assert!(
        created.flows.is_empty(),
        "creating the closure does not run its body"
    );
    assert!((created.covered && created.stopped.is_empty()));
    let to_other = run(&mut claims, &make, &end(&[&other]), LIMITS)?;
    assert_eq!(
        to_other.flows.len(),
        1,
        "the body around the closure still runs"
    );
    let through_closure_to_other = run(&mut claims, &closure, &end(&[&other]), LIMITS)?;
    assert!(
        through_closure_to_other.flows.is_empty(),
        "the closure scope does not hold other()"
    );
    let closure_end = FlowEnd {
        source: closure.scope.clone(),
        ..end(&[&make])
    };
    let into = run(&mut claims, &button, &closure_end, LIMITS)?;
    assert_eq!(into.flows.len(), 1);
    assert_eq!(into.flows[0][1].visit.scope, closure.scope);
    Ok(())
}

#[test]
fn a_generator_body_runs_only_through_a_resume() -> TestResult {
    let consumer = visit("consume", "src/consume.ts", 0, 100)?;
    let generator = visit("items", "src/items.ts", 0, 80)?;
    let body = OccurrenceTarget {
        scope: Some(source("src/items.ts", 20, 80)?),
        ..generator.clone()
    };
    let fetch = visit("fetch", "src/fetch.ts", 0, 30)?;
    let mut resume = call(&consumer, (40, 51), &body)?;
    resume.kind = ExactKind("resumes".to_owned());
    resume.kinds = Vec::new();
    let mut claims = Claims {
        records: vec![
            call(&consumer, (10, 17), &generator)?,
            resume,
            call(&generator, (30, 37), &fetch)?,
        ],
        scopes: vec![source("src/items.ts", 20, 80)?],
        ..Claims::default()
    };
    let found = run(&mut claims, &consumer, &end(&[&fetch]), LIMITS)?;
    assert!((found.covered && found.stopped.is_empty()));
    let kinds = found
        .flows
        .iter()
        .map(|flow| flow[1].kind.clone())
        .collect::<Vec<_>>();
    assert_eq!(kinds, vec![Some(ExactKind("resumes".to_owned()))]);
    let created = run(&mut claims, &generator, &end(&[&fetch]), LIMITS)?;
    assert!(
        created.flows.is_empty(),
        "creating the generator does not run its body"
    );
    Ok(())
}

#[test]
fn one_symbol_reached_in_two_closure_scopes_stops_the_branch() -> TestResult {
    let caller = visit("main", "src/main.ts", 0, 100)?;
    let make = visit("makeLabel", "src/label.ts", 0, 100)?;
    let first = OccurrenceTarget {
        scope: Some(source("src/label.ts", 10, 40)?),
        ..make.clone()
    };
    let second = OccurrenceTarget {
        scope: Some(source("src/label.ts", 50, 90)?),
        ..make.clone()
    };
    let mut claims = Claims {
        records: vec![
            call(&caller, (20, 30), &first)?,
            call(&caller, (20, 30), &second)?,
        ],
        ..Claims::default()
    };
    let found = run(&mut claims, &caller, &end(&[&make]), LIMITS)?;
    assert!(found.flows.is_empty(), "{:?}", found.flows);
    assert_eq!(found.stopped.len(), 1);
    assert_eq!(found.stopped[0].claims.len(), 2);
    assert_eq!(found.stopped[0].ambiguous_caller(), Some(&caller.symbol));
    Ok(())
}

#[test]
fn syntax_establishes_structural_relations_but_no_invocation() -> TestResult {
    let module = visit("module", "src/app.ts", 0, 200)?;
    let main = visit("main", "src/app.ts", 10, 100)?;
    let label = visit("label", "src/label.ts", 0, 40)?;
    let mut contains = call(&module, (10, 100), &main)?;
    contains.kind = ExactKind("contains".to_owned());
    contains.kinds = vec![EdgeKind::Contains];
    contains.derivation = EdgeDerivation::Syntax;
    let mut guessed = call(&main, (20, 27), &label)?;
    guessed.derivation = EdgeDerivation::Syntax;
    let mut claims = Claims {
        records: vec![contains, guessed],
        ..Claims::default()
    };
    let structural = run(&mut claims, &module, &end(&[&main]), LIMITS)?;
    assert_eq!(structural.flows.len(), 1);
    assert_eq!(
        structural.flows[0][1].kind,
        Some(ExactKind("contains".to_owned()))
    );
    let invoked = run(&mut claims, &module, &end(&[&label]), LIMITS)?;
    assert!(invoked.flows.is_empty());
    assert_eq!(invoked.stopped.len(), 1);
    assert_eq!(invoked.stopped[0].ambiguous_caller(), None);
    Ok(())
}

#[test]
fn pages_continue_without_losing_or_repeating_flows() -> TestResult {
    let caller = visit("main", "src/main.ts", 0, 1000)?;
    let ends = (0..4_u64)
        .map(|index| {
            visit(
                &format!("end{index}"),
                "src/ends.ts",
                index * 10,
                index * 10 + 5,
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let records = ends
        .iter()
        .enumerate()
        .map(|(index, target)| {
            let at = u64::try_from(index).map_or(0, |index| index * 10);
            call(&caller, (at, at + 5), target)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut claims = Claims {
        records,
        ..Claims::default()
    };
    let every = end(&ends.iter().collect::<Vec<_>>());
    let one = FlowWalkLimits {
        flows_max: 1,
        ..LIMITS
    };
    let first = run(&mut claims, &caller, &every, one)?;
    assert_eq!(
        symbols(&first),
        vec![vec!["main".to_owned(), "end0".to_owned()]]
    );

    assert_eq!(first.total, Some(4));
    let second = run(
        &mut claims,
        &caller,
        &every,
        FlowWalkLimits { skip: 1, ..LIMITS },
    )?;
    assert_ne!(first.flows[0], second.flows[0]);
    let full = run(&mut claims, &caller, &every, LIMITS)?;
    assert_eq!([first.flows, second.flows].concat(), full.flows);
    assert_eq!(second.total, Some(4));
    let past = run(
        &mut claims,
        &caller,
        &every,
        FlowWalkLimits { skip: 4, ..LIMITS },
    )?;
    assert_eq!((past.flows.len(), past.total), (0, Some(4)));
    Ok(())
}

#[test]
fn every_simple_flow_of_a_cyclic_graph_is_counted_once() -> TestResult {
    // Five symbols that all call each other and the end: 5 + 20 + 60 + 120 + 120 flows.
    let start = visit("start", "src/start.ts", 0, 1000)?;
    let finish = visit("finish", "src/finish.ts", 0, 1000)?;
    let ring = (0..5_u64)
        .map(|index| visit(&format!("n{index}"), &format!("src/n{index}.ts"), 0, 1000))
        .collect::<Result<Vec<_>, _>>()?;
    let mut records = Vec::new();
    for caller in std::iter::once(&start).chain(&ring) {
        let targets = ring
            .iter()
            .filter(|target| target.symbol != caller.symbol)
            .chain((caller.symbol != start.symbol).then_some(&finish));
        for (index, target) in targets.enumerate() {
            let at = u64::try_from(index)? * 10;
            records.push(call(caller, (at, at + 5), target)?);
        }
    }
    let mut claims = Claims {
        records,
        ..Claims::default()
    };
    let full = run(&mut claims, &start, &end(&[&finish]), LIMITS)?;
    assert_eq!((full.flows.len(), full.total), (8, Some(325)));
    assert!(
        full.flows
            .windows(2)
            .all(|pair| pair[0].len() <= pair[1].len())
    );
    let past = FlowWalkLimits {
        skip: 325,
        ..LIMITS
    };
    let past = run(&mut claims, &start, &end(&[&finish]), past)?;
    assert_eq!((past.flows.len(), past.total), (0, Some(325)));
    Ok(())
}

#[test]
fn a_dense_graph_ends_the_walk_at_its_step_budget_or_its_end_time() -> TestResult {
    // Seven layers of eight symbols, each calling every symbol of the next layer.
    let width = 8_u64;
    let start = visit("start", "src/start.ts", 0, 1000)?;
    let finish = visit("finish", "src/finish.ts", 0, 1000)?;
    let layers = (0..7_u64)
        .map(|layer| {
            (0..width)
                .map(|index| {
                    visit(
                        &format!("n{layer}_{index}"),
                        &format!("src/n{layer}_{index}.ts"),
                        0,
                        1000,
                    )
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut records = Vec::new();
    for target in &layers[0] {
        let at = records.len() as u64 * 10;
        records.push(call(&start, (at, at + 5), target)?);
    }
    for pair in layers.windows(2) {
        for caller in &pair[0] {
            for (index, target) in pair[1].iter().enumerate() {
                let at = index as u64 * 10;
                records.push(call(caller, (at, at + 5), target)?);
            }
        }
    }
    for caller in &layers[layers.len() - 1] {
        records.push(call(caller, (0, 5), &finish)?);
    }
    let mut claims = Claims {
        records,
        ..Claims::default()
    };
    // A filled page answers its flows without a total; a page the walk did not fill fails.
    for ends_at in [None, Some(std::time::Instant::now())] {
        let mut page = |skip| {
            walk(
                vec![start.clone()],
                &end(&[&finish]),
                &mut claims,
                FlowWalkLimits { flows_max: 1, skip },
                &FlowFilter::outgoing(),
                ends_at,
            )
        };
        let first = page(0).map_err(|reason| format!("{reason:?}"))?;
        assert_eq!((first.flows.len(), first.total), (1, None), "{ends_at:?}");
        assert_eq!(first.flows[0].len(), 9);
        assert_eq!(
            page(usize::MAX),
            Err(SymbolUnavailableReason::ResultBound),
            "{ends_at:?}"
        );
    }
    Ok(())
}

#[test]
fn a_parameter_call_follows_only_its_established_argument_binding() -> TestResult {
    let caller = visit("main", "src/main.ts", 0, 90)?;
    let apply = visit("apply", "src/apply.ts", 0, 40)?;
    let label = visit("label", "src/label.ts", 0, 20)?;
    let mut claims = Claims {
        records: vec![
            call(&caller, (10, 22), &apply)?,
            call(&apply, (20, 23), &label)?,
        ],
        ..Claims::default()
    };
    let bound = run(&mut claims, &caller, &end(&[&label]), LIMITS)?;
    assert_eq!(
        symbols(&bound),
        vec![vec![
            "main".to_owned(),
            "apply".to_owned(),
            "label".to_owned()
        ]]
    );
    let mut observed = call(&apply, (20, 23), &label)?;
    observed.derivation = EdgeDerivation::Syntax;
    claims.records[1] = observed;
    let unbound = run(&mut claims, &caller, &end(&[&label]), LIMITS)?;
    assert!(
        unbound.flows.is_empty(),
        "a syntax observation establishes no step"
    );
    assert!((!unbound.covered || !unbound.stopped.is_empty()));
    assert_eq!(unbound.stopped.len(), 1);
    assert_eq!(unbound.stopped[0].visit, apply);
    Ok(())
}

#[test]
fn competing_provider_claims_stop_the_branch_without_reachability() -> TestResult {
    let button = visit("Button", "src/Button.tsx", 0, 200)?;
    let static_label = visit("label", "src/label.ts", 0, 57)?;
    let lsp_label = visit("label", "src/label.tsx", 0, 57)?;
    let mut claims = Claims {
        records: vec![
            claim(&button, (107, 114), &static_label, EdgeProvider::Static)?,
            claim(&button, (107, 114), &lsp_label, EdgeProvider::Lsp)?,
        ],
        ..Claims::default()
    };
    let found = run(&mut claims, &button, &end(&[&static_label]), LIMITS)?;
    assert!(found.flows.is_empty());
    assert!((!found.covered || !found.stopped.is_empty()));
    assert_eq!(found.stopped.len(), 1);
    assert_eq!(
        found.stopped[0].claims.len(),
        2,
        "both competing claims are kept"
    );
    Ok(())
}

#[test]
fn competing_bindings_of_one_address_stop_the_branch() -> TestResult {
    let caller = visit("main", "src/main.ts", 0, 90)?;
    let first = bound_visit("load", &[("python", "3.12")], "src/load.py", 0, 30)?;
    let second = bound_visit("load", &[("python", "3.13")], "src/load.py", 0, 30)?;
    let mut claims = Claims {
        records: vec![
            call(&caller, (10, 14), &first)?,
            call(&caller, (10, 14), &second)?,
        ],
        ..Claims::default()
    };
    let found = run(&mut claims, &caller, &end(&[&first, &second]), LIMITS)?;
    assert!(found.flows.is_empty());
    assert!((!found.covered || !found.stopped.is_empty()));
    assert_eq!(found.stopped[0].claims.len(), 2);
    Ok(())
}

#[test]
fn each_established_dispatch_target_supplies_a_branch() -> TestResult {
    let caller = visit("speak_all", "src/main.rs", 0, 90)?;
    let dog = visit("Dog.speak", "src/dog.rs", 0, 30)?;
    let cat = visit("Cat.speak", "src/cat.rs", 0, 30)?;
    let mut claims = Claims {
        records: vec![
            call(&caller, (10, 21), &dog)?,
            call(&caller, (10, 21), &cat)?,
        ],
        ..Claims::default()
    };
    let found = run(&mut claims, &caller, &end(&[&dog, &cat]), LIMITS)?;
    assert!((found.covered && found.stopped.is_empty()));
    assert_eq!(found.flows.len(), 2);
    Ok(())
}

#[test]
fn an_uncovered_visit_interrupts_an_empty_walk() -> TestResult {
    let caller = visit("main", "src/main.ts", 0, 90)?;
    let leaf = visit("leaf", "src/leaf.ts", 0, 20)?;
    let mut claims = Claims {
        gaps: vec![caller.clone()],
        ..Claims::default()
    };
    let found = run(&mut claims, &caller, &end(&[&leaf]), LIMITS)?;
    assert!(found.flows.is_empty());
    assert!((!found.covered || !found.stopped.is_empty()));
    Ok(())
}

#[test]
fn a_walk_keeps_the_full_chain() -> TestResult {
    let chain = [
        visit("a", "src/chain.ts", 0, 50)?,
        visit("b", "src/chain.ts", 100, 150)?,
        visit("c", "src/chain.ts", 200, 250)?,
        visit("d", "src/chain.ts", 300, 350)?,
    ];
    let records = vec![
        call(&chain[0], (10, 15), &chain[1])?,
        call(&chain[1], (110, 115), &chain[2])?,
        call(&chain[2], (210, 215), &chain[3])?,
    ];
    let mut claims = Claims {
        records,
        ..Claims::default()
    };
    let to_last = end(&[&chain[3]]);
    let full = run(&mut claims, &chain[0], &to_last, LIMITS)?;
    assert_eq!(full.flows.len(), 1);
    assert!((full.covered && full.stopped.is_empty()));
    assert_eq!(symbols(&full), vec![vec!["a", "b", "c", "d"]]);
    Ok(())
}

#[test]
fn heuristic_claims_establish_no_step() -> TestResult {
    let caller = visit("main", "src/main.ts", 0, 90)?;
    let leaf = visit("leaf", "src/leaf.ts", 0, 20)?;
    let mut guessed = call(&caller, (10, 14), &leaf)?;
    guessed.derivation = EdgeDerivation::Heuristic;
    guessed.confidence = Some(0.9);
    let mut claims = Claims {
        records: vec![guessed],
        ..Claims::default()
    };
    let found = run(&mut claims, &caller, &end(&[&leaf]), LIMITS)?;
    assert!(found.flows.is_empty());
    assert!((!found.covered || !found.stopped.is_empty()));
    Ok(())
}

#[test]
fn a_reach_keeps_each_visit_once_at_its_shortest_path_within_the_depth() -> TestResult {
    let button = visit("Button", "src/Button.tsx", 0, 200)?;
    let label = visit("label", "src/label.ts", 0, 57)?;
    let format = visit("formatLabel", "src/label.ts", 59, 130)?;
    let trim = visit("trim", "src/trim.ts", 0, 40)?;
    let mut claims = Claims {
        records: vec![
            call(&button, (20, 31), &label)?,
            call(&button, (40, 52), &format)?,
            call(&label, (30, 49), &format)?,
            call(&format, (70, 80), &trim)?,
            call(&label, (10, 15), &button)?,
        ],
        ..Claims::default()
    };
    let limits = FlowReachLimits { depth_max: 1 };
    let near = reach(
        vec![button.clone()],
        &mut claims,
        limits,
        &FlowFilter::outgoing(),
    )
    .map_err(|reason| format!("{reason:?}"))?;
    let names = |found: &super::FlowReach| -> Vec<(String, usize)> {
        found
            .reached
            .iter()
            .map(|visit| (visit.visit.candidate.member.clone(), visit.path.len()))
            .collect()
    };
    assert_eq!(
        names(&near),
        vec![("label".to_owned(), 1), ("formatLabel".to_owned(), 1)],
        "the start is never reported and the depth bound keeps trim out"
    );
    assert_eq!(
        near.visited, 1,
        "only visits nearer than the bound are read"
    );
    assert_eq!(near.reached[0].path[0].claims.len(), 1);
    assert_eq!(near.reached[0].path[0].from, button);
    let far = reach(
        vec![button],
        &mut claims,
        FlowReachLimits { depth_max: 2 },
        &FlowFilter::outgoing(),
    )
    .map_err(|reason| format!("{reason:?}"))?;
    assert_eq!(
        names(&far),
        vec![
            ("label".to_owned(), 1),
            ("formatLabel".to_owned(), 1),
            ("trim".to_owned(), 2)
        ]
    );
    let none = reach(
        vec![label],
        &mut claims,
        FlowReachLimits { depth_max: 0 },
        &incoming(),
    )
    .map_err(|reason| format!("{reason:?}"))?;
    assert!(none.reached.is_empty());
    assert_eq!(none.visited, 0);
    Ok(())
}

#[test]
fn a_page_walks_a_long_branching_graph_without_listing_every_path() -> TestResult {
    let caller = visit("main", "src/main.ts", 0, 100)?;
    let leaf = visit("leaf", "src/leaf.ts", 0, 100)?;
    let mut previous = vec![caller.clone()];
    let mut records = Vec::new();
    for layer in 0..20 {
        let next = (0..2)
            .map(|side| {
                visit(
                    &format!("layer{layer}_{side}"),
                    &format!("src/layer{layer}_{side}.ts"),
                    0,
                    100,
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        for from in &previous {
            for (position, to) in next.iter().enumerate() {
                let offset = u64::try_from(position)? * 10;
                records.push(call(from, (offset, offset + 5), to)?);
            }
        }
        previous = next;
    }
    for from in previous {
        records.push(call(&from, (0, 5), &leaf)?);
    }
    let mut claims = Claims {
        records,
        ..Claims::default()
    };
    let page = run(
        &mut claims,
        &caller,
        &end(&[&leaf]),
        FlowWalkLimits {
            flows_max: 1,
            skip: 0,
        },
    )?;
    assert_eq!(page.flows.len(), 1);
    assert_eq!(page.flows[0].len(), 22);
    assert_eq!(page.total, None, "more flows than the walk may count");
    let empty = walk(
        vec![caller.clone()],
        &end(&[&leaf]),
        &mut claims,
        FlowWalkLimits {
            flows_max: 0,
            skip: 0,
        },
        &FlowFilter::outgoing(),
        None,
    );
    assert_eq!(empty, Err(SymbolUnavailableReason::Selection));
    Ok(())
}

fn ranked_fixture(
    seeds: &[(char, f64)],
    calls: &[(char, char)],
) -> Result<super::RankedTraversal, Box<dyn std::error::Error>> {
    let at = |name: char| {
        visit(
            &name.to_string(),
            "src/flow.ts",
            u64::from(u32::from(name)) * 100,
            u64::from(u32::from(name)) * 100 + 90,
        )
    };
    let mut claims = Claims::default();
    for (from, to) in calls {
        let owner = at(*from)?;
        let start = u64::from(u32::from(*from)) * 100 + 10;
        claims
            .records
            .push(call(&owner, (start, start + 5), &at(*to)?)?);
    }
    let selected = seeds
        .iter()
        .map(|(name, score)| {
            Ok(super::RankedSeed {
                visit: at(*name)?,
                score: *score,
            })
        })
        .collect::<Result<Vec<_>, Box<dyn std::error::Error>>>()?;
    Ok(super::RankedTraversal::read(selected, &mut claims)
        .map_err(|reason| format!("{reason:?}"))?)
}

fn ranked_names(page: &super::RankedFlows) -> Vec<(String, f64)> {
    page.paths
        .iter()
        .map(|path| {
            (
                path.steps
                    .iter()
                    .map(|step| step.visit.candidate.member.as_str())
                    .collect::<String>(),
                path.score,
            )
        })
        .collect()
}

#[test]
fn ranked_flows_keep_both_directions_original_evidence_and_scores() -> TestResult {
    let graph = ranked_fixture(
        &[('b', 4.0)],
        &[('a', 'b'), ('b', 'c'), ('b', 'c'), ('x', 'y')],
    )?;
    let page = graph
        .page(FlowWalkLimits {
            flows_max: 32,
            skip: 0,
        })
        .map_err(|reason| format!("{reason:?}"))?;
    assert_eq!(ranked_names(&page), vec![("abc".to_owned(), 4.0)]);
    assert!(page.paths[0].claims.iter().all(|claims| !claims.is_empty()));
    assert!(
        page.paths[0]
            .claims
            .iter()
            .flatten()
            .all(|claim| claim.kind.0 == "calls")
    );
    Ok(())
}

#[test]
fn ranked_flow_pages_are_disjoint_ordered_and_cover_the_full_set() -> TestResult {
    let graph = ranked_fixture(
        &[('a', 4.0), ('d', 2.0)],
        &[('a', 'b'), ('a', 'c'), ('c', 'd')],
    )?;
    let full = graph
        .page(FlowWalkLimits {
            flows_max: 32,
            skip: 0,
        })
        .map_err(|reason| format!("{reason:?}"))?;
    assert_eq!(
        ranked_names(&full),
        vec![
            ("acd".to_owned(), 4.5),
            ("ab".to_owned(), 4.0),
            ("ac".to_owned(), 4.0),
            ("cd".to_owned(), 2.0)
        ]
    );
    for size in [1, 2] {
        let mut found = Vec::new();
        loop {
            let page = graph
                .page(FlowWalkLimits {
                    flows_max: size,
                    skip: found.len(),
                })
                .map_err(|reason| format!("{reason:?}"))?;
            let names = ranked_names(&page);
            assert!(names.iter().all(|path| !found.contains(path)));
            found.extend(names);
            if !page.more {
                break;
            }
        }
        assert_eq!(found, ranked_names(&full));
    }
    Ok(())
}

#[test]
fn ranked_flows_keep_every_seed_and_long_chain_and_guard_cycles() -> TestResult {
    let seeds = ('a'..='z').map(|name| (name, 1.0)).collect::<Vec<_>>();
    let calls = ('a'..='y')
        .map(|name| (name, char::from_u32(u32::from(name) + 1).expect("letter")))
        .collect::<Vec<_>>();
    let graph = ranked_fixture(&seeds, &calls)?;
    assert_eq!(graph.inputs().count(), 26);
    let page = graph
        .page(FlowWalkLimits {
            flows_max: 1,
            skip: 0,
        })
        .map_err(|reason| format!("{reason:?}"))?;
    assert!(!page.paths.is_empty());
    let cycle = ranked_fixture(
        &[('b', 2.0)],
        &[('a', 'a'), ('a', 'b'), ('b', 'c'), ('c', 'a')],
    )?;
    let page = cycle
        .page(FlowWalkLimits {
            flows_max: 32,
            skip: 0,
        })
        .map_err(|reason| format!("{reason:?}"))?;
    assert_eq!(
        ranked_names(&page),
        vec![
            ("abc".to_owned(), 2.0),
            ("bca".to_owned(), 2.0),
            ("cab".to_owned(), 2.0)
        ]
    );
    Ok(())
}

#[test]
fn ranked_flows_keep_stable_ties_and_every_three_symbol_graph() -> TestResult {
    let graph = ranked_fixture(
        &[('a', 4.0), ('a', 4.0)],
        &[('c', 'd'), ('b', 'd'), ('a', 'c'), ('a', 'b')],
    )?;
    let page = graph
        .page(FlowWalkLimits {
            flows_max: 32,
            skip: 0,
        })
        .map_err(|reason| format!("{reason:?}"))?;
    assert_eq!(
        ranked_names(&page),
        vec![("abd".to_owned(), 4.0), ("acd".to_owned(), 4.0)]
    );
    let edges = [
        ('a', 'b'),
        ('a', 'c'),
        ('b', 'a'),
        ('b', 'c'),
        ('c', 'a'),
        ('c', 'b'),
    ];
    let paths = [
        "ab", "abc", "acb", "ba", "bac", "bc", "bca", "cab", "cb", "cba",
    ];
    for mask in 0..(1 << edges.len()) {
        let calls = edges
            .iter()
            .enumerate()
            .filter_map(|(index, edge)| (mask & (1 << index) != 0).then_some(*edge))
            .collect::<Vec<_>>();
        let present = paths
            .iter()
            .filter(|path| {
                path.as_bytes()
                    .windows(2)
                    .all(|pair| calls.contains(&(char::from(pair[0]), char::from(pair[1]))))
            })
            .collect::<Vec<_>>();
        let expected = present
            .iter()
            .filter(|path| {
                !present
                    .iter()
                    .any(|other| other.len() > path.len() && other.contains(**path))
            })
            .map(|path| ((*path).to_string(), 1.0))
            .collect::<Vec<_>>();
        let graph = ranked_fixture(&[('b', 1.0)], &calls)?;
        let page = graph
            .page(FlowWalkLimits {
                flows_max: 32,
                skip: 0,
            })
            .map_err(|reason| format!("{reason:?}"))?;
        assert_eq!(ranked_names(&page), expected, "edge mask {mask}");
    }
    Ok(())
}

#[test]
fn ranked_pages_walk_a_branching_graph_without_listing_every_path() -> TestResult {
    let visits = (0_u64..41)
        .map(|index| {
            visit(
                &format!("node{index:02}"),
                "src/branches.ts",
                index * 100,
                index * 100 + 90,
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut claims = Claims::default();
    let mut previous = vec![0_usize];
    for layer in 0..20 {
        let next = vec![layer * 2 + 1, layer * 2 + 2];
        for from in &previous {
            for to in &next {
                let start = u64::try_from(*from)? * 100 + 10;
                claims
                    .records
                    .push(call(&visits[*from], (start, start + 5), &visits[*to])?);
            }
        }
        previous = next;
    }
    let graph = super::RankedTraversal::read(
        vec![super::RankedSeed {
            visit: visits[0].clone(),
            score: 1.0,
        }],
        &mut claims,
    )
    .map_err(|reason| format!("{reason:?}"))?;
    let page = graph
        .page(FlowWalkLimits {
            flows_max: 1,
            skip: 0,
        })
        .map_err(|reason| format!("{reason:?}"))?;
    assert_eq!(graph.inputs().count(), 41);
    assert_eq!(page.paths.len(), 1);
    assert_eq!(page.paths[0].steps.len(), 21);
    assert!(page.more);
    Ok(())
}

#[test]
fn an_open_walk_returns_to_the_start_just_as_a_selected_pair_does() -> TestResult {
    let a = visit("start", "src/a.ts", 0, 40)?;
    let b = visit("next", "src/b.ts", 0, 40)?;
    let mut claims = Claims {
        records: vec![call(&a, (10, 17), &b)?, call(&b, (12, 19), &a)?],
        ..Claims::default()
    };
    let pair = run(&mut claims, &a, &end(&[&a]), LIMITS)?;
    let open = super::DirectedTraversal::read(vec![a], None, &mut claims, &FlowFilter::outgoing())
        .expect("reach")
        .page(LIMITS, None)
        .expect("paths");
    assert_eq!(open.paths.len(), 1);
    assert_eq!(open.paths[0].steps, pair.flows[0]);
    Ok(())
}

#[test]
fn evidence_and_paths_share_the_same_cancellable_allowance() {
    let stopped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watch = std::sync::Arc::clone(&stopped);
    let budget =
        super::FlowBudget::new(8, move || watch.load(std::sync::atomic::Ordering::Relaxed));
    assert!(budget.clone().charge(7).is_ok());
    assert_eq!(budget.charge(2), Err(SymbolUnavailableReason::ResultBound));
    assert!(budget.charge(1).is_ok());
    stopped.store(true, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(budget.charge(0), Err(SymbolUnavailableReason::ResultBound));
}

#[test]
fn an_open_walk_checks_its_reservation_during_expansion_and_again_on_the_page() -> TestResult {
    struct Guarded(Claims, super::FlowBudget);
    impl FlowEvidence for Guarded {
        fn budget(&self) -> super::FlowBudget {
            self.1.clone()
        }
        fn claims(
            &mut self,
            visit: &OccurrenceTarget,
            direction: TraversalDirection,
        ) -> Result<VisitClaims, SymbolUnavailableReason> {
            self.0.claims(visit, direction)
        }
    }
    let a = visit("start", "src/a.ts", 0, 40)?;
    let b = visit("next", "src/b.ts", 0, 40)?;
    let make = |budget| -> Result<Guarded, Box<dyn std::error::Error>> {
        Ok(Guarded(
            Claims {
                records: vec![call(&a, (10, 17), &b)?],
                ..Claims::default()
            },
            budget,
        ))
    };
    let read = |claims: &mut Guarded| {
        super::DirectedTraversal::read(vec![a.clone()], None, claims, &FlowFilter::outgoing())
    };
    let mut small = make(super::FlowBudget::new(1, || false))?;
    assert!(matches!(
        read(&mut small),
        Err(SymbolUnavailableReason::ResultBound)
    ));
    let stopped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watch = std::sync::Arc::clone(&stopped);
    let mut complete = make(super::FlowBudget::new(1 << 20, move || {
        watch.load(std::sync::atomic::Ordering::Relaxed)
    }))?;
    let graph = read(&mut complete).expect("complete reach");
    stopped.store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(matches!(
        graph.page(LIMITS, None),
        Err(SymbolUnavailableReason::ResultBound)
    ));
    let mut complete = make(super::FlowBudget::new(1 << 20, || false))?;
    let paths = read(&mut complete)
        .expect("reach")
        .page(LIMITS, None)
        .expect("complete page");
    assert_eq!(paths.paths[0].steps.last().expect("end").visit, b);
    Ok(())
}
