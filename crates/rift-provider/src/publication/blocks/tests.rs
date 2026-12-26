use super::*;
use crate::{NormalizedTarget, Normalizer, ProviderPublication, PublicationSet};
use rift_core::{
    ContributionEdge, ContributionKey, ContributionOrigin, ContributionReference,
    DeclarationBinding, EdgeKind, IndexRevision, ProviderSymbolId, SourcePath, SourceRange,
    SourceResolverId,
};
use rift_protocol::read::{SourceKind, SourceLocation};

fn identity() -> &'static rift_core::FileKey {
    static IDENTITY: std::sync::OnceLock<rift_core::FileKey> = std::sync::OnceLock::new();
    IDENTITY
        .get_or_init(|| rift_core::FileKey::released("fixture".into(), "1".into(), "unit".into()))
}

fn provider() -> ProviderId {
    ProviderId::new("syntax").expect("provider")
}
fn scope(rev: u64) -> Scope {
    (
        ProviderRevision::new(rev).expect("provider revision"),
        SourceRevision::new(rev).expect("source revision"),
        TreeRevision::new(rev).expect("tree revision"),
    )
}
fn unit(path: &str) -> SourceUnitId {
    SourceUnitId::new(
        SourceResolverId::new("project").expect("resolver"),
        SourcePath::new(path).expect("path"),
    )
    .expect("unit")
}
fn symbol(name: &str) -> ProviderSymbolId {
    ProviderSymbolId::new(name).expect("provider symbol")
}
fn row(
    path: &str,
    rev: u64,
    name: &str,
    start: u64,
    anchor: Option<&str>,
    target: Option<&str>,
) -> Contribution {
    let scope = scope(rev);
    let mut row = Contribution::fact_builder(
        ContributionKey::new(provider(), scope.0, symbol(name)),
        exact(scope),
        ContributionOrigin::new(
            Some(SourceLocation::Project { package: None }),
            SourceKind::Authored,
        )
        .expect("origin"),
    )
    .source(DeclarationBinding::new(
        unit(path),
        SourceRange::new(start, start + 1).expect("range"),
    ));
    if let Some(anchor) = anchor {
        row = row.identity_anchor(SymbolAddress::parse(anchor).expect("identity"));
    }
    if let Some(target) = target {
        row = row.edges(vec![ContributionEdge::new(
            EdgeKind::Alias,
            ContributionReference::new(provider(), symbol(target)),
        )]);
    }
    row.build().expect("row")
}
fn block(path: &str, rev: u64, rows: Vec<Contribution>) -> SourceBlock {
    SourceBlock::new(&provider(), &unit(path), scope(rev), rows).expect("block")
}
fn set(
    rev: u64,
    blocks: Vec<SourceBlock>,
    held: Option<crate::publication::CarriedPositions<'_>>,
) -> Arc<PublicationSet> {
    let rows = ProviderPublication::from_source_blocks(provider(), scope(rev), blocks, held)
        .expect("publication");
    Arc::new(PublicationSet::empty().replaced(rows))
}
fn projected(publication: &ProviderPublication) -> usize {
    let Rows::Captured(parts) = &publication.contributions else {
        panic!("source blocks")
    };
    assert!(parts.dense.get().is_none());
    parts
        .parts
        .iter()
        .filter(|p| p.current.get().is_some())
        .count()
}
fn graph(
    set: &Arc<PublicationSet>,
    rev: u64,
    prior: Option<&crate::NormalizedGraph>,
) -> crate::NormalizedGraph {
    Normalizer::normalize(
        IndexRevision::new(rev).expect("index"),
        scope(rev).1,
        scope(rev).2,
        set,
        prior,
    )
    .expect("normalized")
}

fn checked_caller<'a>(
    second: &'a crate::NormalizedGraph,
    current: &ProviderPublication,
) -> &'a Contribution {
    let reference = ContributionReference::new(provider(), symbol("caller"));
    assert!(
        second
            .contribution_binding(&reference, scope(1).0)
            .is_none()
    );
    assert!(
        second
            .bound_record_position(&reference, scope(1).0)
            .is_none()
    );
    assert_eq!(
        second
            .contribution_binding(&reference, scope(2).0)
            .expect("current binding")
            .unit(),
        &unit("a.rs")
    );
    let (position, binding) = second
        .bound_record_position(&reference, scope(2).0)
        .expect("bound current record");
    assert_eq!(Some(position), second.record_position_for(&reference));
    assert_eq!(
        Some(binding),
        second.contribution_binding(&reference, scope(2).0)
    );
    assert_eq!(second.record_member_facts(0).count(), 1);
    assert!(!second.record_assembles_facts(0));
    assert_eq!(current.rebound_source_rows(), 0);
    let before_read = get_size2::GetSize::get_heap_size(second);
    assert!(before_read > 0);
    assert_eq!(current.rebound_source_rows(), 0);
    let seen = second
        .record_contributions(0)
        .next()
        .expect("first current member");
    assert_eq!(seen.key().publication(), scope(2).0);
    assert_eq!(seen.applicability(), exact(scope(2)));
    assert_eq!(projected(current), 1);
    assert_eq!(current.rebound_source_rows(), 2);
    seen
}

#[test]
fn carried_source_blocks_resolve_new_targets_without_rebinding_unread_rows() {
    let id = "rift://symbol/rust/app#Marker";
    let a = |rev| {
        block(
            "a.rs",
            rev,
            vec![
                row("a.rs", rev, "caller", 0, None, Some("marker")),
                row("a.rs", rev, "inside", 4, None, None),
            ],
        )
    };
    let b = |rev| block("b.rs", rev, vec![row("b.rs", rev, "keep", 0, None, None)]);
    let marker = |rev| {
        block(
            "c.rs",
            rev,
            vec![row("c.rs", rev, "marker", 0, Some(id), None)],
        )
    };
    let root = set(1, vec![a(1), b(1)], None);
    let first = graph(&root, 1, None);
    assert!(matches!(
        first.edges()[0].target(),
        NormalizedTarget::Contribution(_)
    ));
    let old = root.provider(&provider()).expect("provider");
    let carry = |range: Range<usize>, path, prior: &ProviderPublication, from, to| {
        prior
            .carry_source(
                range,
                &unit(path),
                (scope(from).1, scope(from).2),
                scope(to),
            )
            .expect("exact source")
    };
    assert!(
        old.carry_source(0..2, &unit("b.rs"), (scope(1).1, scope(1).2), scope(2))
            .is_none()
    );
    assert!(
        old.carry_source(0..2, &unit("a.rs"), (scope(2).1, scope(1).2), scope(2))
            .is_none()
    );
    let changed = set(
        2,
        vec![
            carry(0..2, "a.rs", old, 1, 2),
            carry(2..3, "b.rs", old, 1, 2),
            marker(2),
        ],
        Some((old, &[(0..3, 0)])),
    );
    let current = changed.provider(&provider()).expect("changed provider");
    let second = graph(&changed, 2, Some(&first));
    let fresh = graph(&set(2, vec![a(2), b(2), marker(2)], None), 2, None);
    assert_eq!(second.group_work(), ("carried", 3));
    assert_eq!(second.records(), fresh.records());
    assert_eq!(second.edges(), fresh.edges());
    assert!(
        matches!(second.edges()[0].target(),NormalizedTarget::Symbol(symbol) if symbol.as_str()==id)
    );
    assert_eq!(second.edges()[0].source().publication(), scope(2).0);
    assert_eq!(projected(current), 0);
    let seen = checked_caller(&second, current);
    let restored = set(
        3,
        vec![
            carry(0..2, "a.rs", current, 2, 3),
            carry(2..3, "b.rs", current, 2, 3),
        ],
        Some((current, &[(0..3, 0)])),
    );
    let third = graph(&restored, 3, Some(&second));
    assert!(matches!(
        third.edges()[0].target(),
        NormalizedTarget::Contribution(_)
    ));
    assert_eq!(third.edges()[0].source().publication(), scope(3).0);
    let latest = restored.provider(&provider()).expect("latest");
    assert_eq!(projected(latest), 0);
    assert!(old.shared_source(0, latest, 0).is_some());
    assert!(
        latest
            .contributions()
            .iter()
            .all(|row| row.key().publication() == scope(3).0)
    );
    assert_eq!(seen.key().publication(), scope(2).0);
}

#[test]
fn unchanged_source_claimants_still_join_new_anchors_or_physical_bindings() {
    let id = "rift://symbol/rust/app#Shared";
    for same_anchor in [false, true] {
        let root = set(
            1,
            vec![block(
                "lib.rs",
                1,
                vec![row("lib.rs", 1, "old", 0, Some(id), None)],
            )],
            None,
        );
        let previous = graph(&root, 1, None);
        let before = root.provider(&provider()).expect("root");
        let carry = before
            .carry_source(0..1, &unit("lib.rs"), (scope(1).1, scope(1).2), scope(2))
            .expect("original block");
        let path = if same_anchor { "other.rs" } else { "lib.rs" };
        let new = block(
            path,
            2,
            vec![row(
                path,
                2,
                "different",
                0,
                same_anchor.then_some(id),
                None,
            )],
        );
        let both = set(2, vec![carry, new], Some((before, &[(0..1, 0)])));
        let after = graph(&both, 2, Some(&previous));
        let fresh = graph(&both, 2, None);
        assert_eq!(after.group_work().0, "physical_binding_or_claimant");
        assert_eq!(after.records(), fresh.records());
        assert_eq!(after.record_count(), 1);
        assert_eq!(after.record_contributions(0).count(), 2);
    }
}

#[test]
fn new_or_overlapping_blocks_keep_publication_bounds_and_duplicate_checks() {
    let wrong = SourceBlock::new(
        &provider(),
        &unit("elsewhere.rs"),
        scope(1),
        vec![row("a.rs", 1, "same", 0, None, None)],
    )
    .expect_err("source block contains another unit");
    assert_eq!(
        wrong.slug().as_str(),
        "rift.provider.publication_source_mismatch"
    );

    let a = block("a.rs", 1, vec![row("a.rs", 1, "same", 0, None, None)]);
    let b = block("b.rs", 1, vec![row("b.rs", 1, "same", 0, None, None)]);
    assert!(
        ProviderPublication::from_source_blocks(
            provider(),
            scope(1),
            vec![a.clone(), b.clone()],
            None
        )
        .is_err()
    );
    let root = set(1, vec![a], None);
    let old = root.provider(&provider()).expect("root");
    let carry = old
        .carry_source(0..1, &unit("a.rs"), (scope(1).1, scope(1).2), scope(2))
        .expect("carry");
    let repeated = block("b.rs", 2, vec![row("b.rs", 2, "same", 0, None, None)]);
    assert!(
        ProviderPublication::from_source_blocks(
            provider(),
            scope(2),
            vec![carry.clone(), repeated],
            Some((old, &[(0..1, 0)]))
        )
        .is_err()
    );
    assert!(ProviderPublication::from_source_blocks(provider(), scope(2), vec![b], None).is_err());
}

#[test]
fn formatting_merges_and_splits_exact_groups_without_rebinding_other_units() {
    const LEFT: &str = "rift://symbol/rust/app#Left";
    const RIGHT: &str = "rift://symbol/rust/app#Right";
    let dirty = |revision, joined| {
        block(
            "changed.rs",
            revision,
            vec![
                row("changed.rs", revision, "a", 0, Some(LEFT), Some("c")),
                row(
                    "changed.rs",
                    revision,
                    "b",
                    if joined { 0 } else { 2 },
                    None,
                    None,
                ),
                row(
                    "changed.rs",
                    revision,
                    "c",
                    if joined { 0 } else { 4 },
                    Some(RIGHT),
                    None,
                ),
            ],
        )
    };
    let root = set(
        1,
        vec![
            dirty(1, false),
            block(
                "shared.rs",
                1,
                vec![row("shared.rs", 1, "d", 0, Some(LEFT), None)],
            ),
            block(
                "stable.rs",
                1,
                vec![row("stable.rs", 1, "e", 0, None, Some("b"))],
            ),
        ],
        None,
    );
    let mut before = graph(&root, 1, None);
    let mut held = root;
    for (revision, joined, reason) in [
        (2, true, "regrouped_binding_merge"),
        (3, false, "regrouped_binding_split"),
    ] {
        let old = held.provider(&provider()).expect("previous provider");
        let carried = |range, path| {
            old.carry_source(
                range,
                &unit(path),
                (scope(revision - 1).1, scope(revision - 1).2),
                scope(revision),
            )
            .expect("carried block")
        };
        let next = set(
            revision,
            vec![
                dirty(revision, joined),
                carried(3..4, "shared.rs"),
                carried(4..5, "stable.rs"),
            ],
            Some((old, &[(3..5, 3)])),
        );
        let warm = graph(&next, revision, Some(&before));
        let current = next.provider(&provider()).expect("current publication");
        assert_eq!(warm.group_work(), (reason, 1));
        assert_eq!(current.rebound_source_rows(), 1);
        assert_eq!(
            warm.carried_units_from(&Arc::downgrade(&held))
                .expect("checked units"),
            &[unit("changed.rs"), unit("shared.rs")]
                .into_iter()
                .collect()
        );
        let cold = graph(&next, revision, None);
        assert_eq!(warm.records(), cold.records());
        assert_eq!(warm.candidates(), cold.candidates());
        assert_eq!(warm.candidates().is_empty(), !joined);
        assert_eq!(warm.edges(), cold.edges());
        assert_eq!(warm.references(), cold.references());
        for row in current.contributions() {
            assert_eq!(
                warm.record_position_for(row.key().reference()),
                cold.record_position_for(row.key().reference())
            );
        }
        before = warm;
        held = next;
    }
}

/// A file whose declaration takes another address regroups with the files that hold the
/// earlier or the present one. The others stay carried, those that name the declaration too.
#[test]
fn a_declaration_at_another_address_regroups_the_files_of_both_addresses() {
    const FIRST: &str = "rift://symbol/rust/first/common#Kind";
    const SECOND: &str = "rift://symbol/rust/second/common#Kind";
    let changed = |rev, address| {
        let rows = vec![
            row("changed.rs", rev, "a", 0, Some(address), None),
            row("changed.rs", rev, "b", 2, None, None),
        ];
        block("changed.rs", rev, rows)
    };
    let shared = row("shared.rs", 1, "d", 0, Some(SECOND), None);
    let stable = row("stable.rs", 1, "e", 0, None, Some("a"));
    let mut held = set(
        1,
        vec![
            changed(1, FIRST),
            block("shared.rs", 1, vec![shared]),
            block("stable.rs", 1, vec![stable]),
        ],
        None,
    );
    let mut before = graph(&held, 1, None);
    for (rev, address) in [(2, SECOND), (3, FIRST)] {
        let old = held.provider(&provider()).expect("previous provider");
        let carried = |range, path| {
            old.carry_source(
                range,
                &unit(path),
                (scope(rev - 1).1, scope(rev - 1).2),
                scope(rev),
            )
            .expect("carried block")
        };
        let next = set(
            rev,
            vec![
                changed(rev, address),
                carried(2..3, "shared.rs"),
                carried(3..4, "stable.rs"),
            ],
            Some((old, &[(2..4, 2)])),
        );
        let warm = graph(&next, rev, Some(&before));
        assert_eq!(warm.group_work(), ("regrouped_address", 1));
        assert_eq!(
            warm.carried_units_from(&Arc::downgrade(&held))
                .expect("checked units"),
            &[unit("changed.rs"), unit("shared.rs")]
                .into_iter()
                .collect()
        );
        let cold = graph(&next, rev, None);
        assert_eq!(warm.records(), cold.records());
        assert_eq!(warm.candidates(), cold.candidates());
        assert_eq!(warm.edges(), cold.edges());
        assert_ne!(warm.edges()[0].target(), before.edges()[0].target());
        assert_eq!(warm.references(), cold.references());
        let current = next.provider(&provider()).expect("current publication");
        for row in current.contributions() {
            assert_eq!(
                warm.record_position_for(row.key().reference()),
                cold.record_position_for(row.key().reference())
            );
        }
        before = warm;
        held = next;
    }
}

/// The previous graph, the next publication carrying `a.rs` and `m.rs` from `held`, and a
/// fresh `z.rs` block.
fn carried_before_changed(
    held: &Arc<PublicationSet>,
    rev: u64,
    changed: SourceBlock,
) -> Arc<PublicationSet> {
    let old = held.provider(&provider()).expect("previous provider");
    let carried = |range, path| {
        old.carry_source(
            range,
            &unit(path),
            (scope(rev - 1).1, scope(rev - 1).2),
            scope(rev),
        )
        .expect("carried block")
    };
    set(
        rev,
        vec![carried(0..1, "a.rs"), carried(1..3, "m.rs"), changed],
        Some((old, &[(0..3, 0)])),
    )
}

/// The last unit's rows split and join again. It regroups alone: `m.rs`, whose anchors
/// only surround `z.rs`'s anchor, stays carried, and the regrouped records follow every
/// carried one. The warm graph equals the cold one.
#[test]
fn a_changed_last_unit_regroups_after_every_carried_unit() {
    const ALPHA: &str = "rift://symbol/rust/app#Alpha";
    const MIKE: &str = "rift://symbol/rust/app#Mike";
    const ZULU: &str = "rift://symbol/rust/app#Zulu";
    let changed = |rev, joined| {
        block(
            "z.rs",
            rev,
            vec![
                row("z.rs", rev, "left", 0, None, None),
                row("z.rs", rev, "right", if joined { 0 } else { 2 }, None, None),
                row("z.rs", rev, "mike", 4, Some(MIKE), None),
            ],
        )
    };
    let mut held = set(
        1,
        vec![
            block("a.rs", 1, vec![row("a.rs", 1, "open", 0, None, None)]),
            block(
                "m.rs",
                1,
                vec![
                    row("m.rs", 1, "alpha", 0, Some(ALPHA), None),
                    row("m.rs", 1, "zulu", 2, Some(ZULU), None),
                ],
            ),
            changed(1, true),
        ],
        None,
    );
    let mut before = graph(&held, 1, None);
    for (rev, joined, reason) in [
        (2, false, "regrouped_binding_split"),
        (3, true, "regrouped_binding_merge"),
    ] {
        let next = carried_before_changed(&held, rev, changed(rev, joined));
        let warm = graph(&next, rev, Some(&before));
        assert_eq!(warm.group_work().0, reason);
        let cold = graph(&next, rev, None);
        assert_eq!(warm.records(), cold.records());
        assert_eq!(warm.candidates(), cold.candidates());
        assert_eq!(warm.edges(), cold.edges());
        assert_eq!(warm.references(), cold.references());
        let current = next.provider(&provider()).expect("current publication");
        for row in current.contributions() {
            assert_eq!(
                warm.record_position_for(row.key().reference()),
                cold.record_position_for(row.key().reference())
            );
        }
        before = warm;
        held = next;
    }
}

/// A changed unit holding more rows than one regroup reads rebuilds every record instead,
/// and still reaches the cold graph.
#[test]
fn a_changed_unit_past_the_regroup_row_bound_rebuilds_every_record() {
    let changed = |rev, split| {
        let rows = (0..=65_536_u64)
            .map(|index| {
                let start = if split && index == 1 {
                    2
                } else {
                    2 * (index / 2)
                };
                row("z.rs", rev, &format!("row{index}"), start, None, None)
            })
            .collect();
        block("z.rs", rev, rows)
    };
    let held = set(
        1,
        vec![
            block("a.rs", 1, vec![row("a.rs", 1, "open", 0, None, None)]),
            block(
                "m.rs",
                1,
                vec![
                    row("m.rs", 1, "alpha", 0, None, None),
                    row("m.rs", 1, "zulu", 2, None, None),
                ],
            ),
            changed(1, false),
        ],
        None,
    );
    let before = graph(&held, 1, None);
    let next = carried_before_changed(&held, 2, changed(2, true));
    let warm = graph(&next, 2, Some(&before));
    assert_eq!(warm.group_work().0, "physical_binding_or_claimant");
    assert_eq!(warm.records(), graph(&next, 2, None).records());
}

#[test]
fn changing_one_binding_class_preserves_other_conflict_candidates() {
    const LEFT: &str = "rift://symbol/rust/app#Left";
    const RIGHT: &str = "rift://symbol/rust/app#Right";
    let changed = |rev, extra| {
        let mut rows = vec![row("changed.rs", rev, "a", 0, None, None)];
        if extra {
            rows.push(row("changed.rs", rev, "b", 0, None, None));
        }
        block("changed.rs", rev, rows)
    };
    let mut held = set(
        1,
        vec![
            changed(1, false),
            block(
                "untouched.rs",
                1,
                vec![
                    row("untouched.rs", 1, "c", 0, Some(LEFT), None),
                    row("untouched.rs", 1, "d", 0, Some(RIGHT), None),
                ],
            ),
        ],
        None,
    );
    let mut previous = graph(&held, 1, None);
    assert_eq!(previous.candidates().len(), 1);
    for (rev, extra, old_start, new_start) in [(2, true, 1, 2), (3, false, 2, 1)] {
        let prior = held.provider(&provider()).expect("held publication");
        let range = old_start..old_start + 2;
        let stable = prior
            .carry_source(
                range.clone(),
                &unit("untouched.rs"),
                (scope(rev - 1).1, scope(rev - 1).2),
                scope(rev),
            )
            .expect("carried file");
        let next = set(
            rev,
            vec![changed(rev, extra), stable],
            Some((prior, &[(range, new_start)])),
        );
        let warm = graph(&next, rev, Some(&previous));
        assert_eq!(warm.group_work(), ("regrouped_binding_claim", 2));
        assert_eq!(
            next.provider(&provider())
                .expect("provider")
                .rebound_source_rows(),
            0
        );
        let cold = graph(&next, rev, None);
        assert_eq!(warm.records(), cold.records());
        assert_eq!(warm.candidates(), cold.candidates());
        assert_eq!(warm.candidates(), previous.candidates());
        previous = warm;
        held = next;
    }
}

#[test]
fn portable_unit_resolves_positive_ordinals_after_a_global_offset_change() {
    const ANCHOR: &str = "rift://symbol/rust/app#Shared";
    let rows = |revision| {
        block(
            "a.rs",
            revision,
            vec![
                row("a.rs", revision, "first", 1, Some(ANCHOR), None),
                row("a.rs", revision, "second", 5, None, None),
            ],
        )
    };
    let root = set(1, vec![rows(1)], None);
    let before = graph(&root, 1, None);
    let held = before
        .syntax_unit(0..2, &unit("a.rs"), identity())
        .expect("whole unit");
    let key = held.key().expect("normalized key");
    let receipt = held.receipt(&key).expect("live receipt");
    assert!(held.verify_receipt(&receipt).is_some());
    let changed_identity =
        rift_core::FileKey::released("fixture".into(), "2".into(), "unit".into());
    assert!(
        before
            .syntax_unit(0..2, &unit("a.rs"), &changed_identity)
            .expect("same structural position")
            .verify(&key)
            .is_none()
    );
    let old = root.provider(&provider()).expect("prior syntax");
    let scope1 = scope(1);
    let moved = old
        .carry_source(0..2, &unit("a.rs"), (scope1.1, scope1.2), scope(2))
        .expect("same source material");
    let prefix = block("0.rs", 2, vec![row("0.rs", 2, "before", 0, None, None)]);
    let next = set(2, vec![prefix, moved], Some((old, &[(0..2, 1)])));
    let after = graph(&next, 2, Some(&before));
    let current = after
        .syntax_unit(1..3, &unit("a.rs"), identity())
        .expect("new current ordinals");
    assert!(current.verify_receipt(&receipt).is_none());
    assert_eq!(current.carry(&receipt), Some(key.clone()));
    assert_eq!(
        next.provider(&provider())
            .expect("provider")
            .source_bindings(1..3, &unit("a.rs"))
            .expect("source block")
            .range(),
        1..3
    );
    let verified = current.verify(&key).expect("portable unit");
    let (a, established, binding) = verified.positive(0).expect("established");
    assert_eq!(a.symbol().as_str(), "first");
    assert_eq!(
        established,
        NormalizedTarget::Symbol(SymbolAddress::parse(ANCHOR).expect("canonical FQDN"))
    );
    assert_eq!(binding.range().start(), 1);
    let (b, unresolved, _) = verified.positive(1).expect("bound unresolved");
    assert_eq!(unresolved, NormalizedTarget::Contribution(b.clone()));
    assert_eq!(verified.local(a), Some(0));
    assert_eq!(verified.local(b), Some(1));
    for outside in [
        ContributionReference::new(provider(), symbol("before")),
        ContributionReference::new(provider(), symbol("missing")),
        ContributionReference::new(ProviderId::new("other").expect("provider"), symbol("first")),
    ] {
        assert_eq!(verified.local(&outside), None);
    }
    assert!(verified.positive(2).is_none());
    assert!(after.syntax_unit(2..3, &unit("a.rs"), identity()).is_none());
    assert!(after.syntax_unit(1..3, &unit("0.rs"), identity()).is_none());

    let cold = graph(&next, 2, None);
    let cold_unit = cold
        .syntax_unit(1..3, &unit("a.rs"), identity())
        .expect("cold unit");
    assert_eq!(cold_unit.carry(&receipt), None);
    let cold_key = cold_unit.key().expect("cold normalization key");
    assert_ne!(cold_key, key);
    assert_eq!(
        cold_unit
            .verify(&cold_key)
            .expect("cold verification")
            .positive(0),
        verified.positive(0)
    );
    let fork = set(1, vec![rows(1)], None);
    let independent = graph(&fork, 1, None);
    let wrong = independent
        .syntax_unit(0..2, &unit("a.rs"), identity())
        .expect("equal-revision fork")
        .key()
        .expect("fork key");
    let fork_unit = independent
        .syntax_unit(0..2, &unit("a.rs"), identity())
        .expect("fork unit");
    let wrong = fork_unit.receipt(&wrong).expect("fork receipt");
    assert!(held.verify_receipt(&wrong).is_none());
    assert_eq!(current.carry(&wrong), None);
}

#[test]
fn portable_unit_rejects_reordering_and_changed_physical_ranges() {
    let build = |names: [&str; 2], start| {
        let held = set(
            7,
            vec![block(
                "u.rs",
                7,
                vec![
                    row("u.rs", 7, names[0], start, None, None),
                    row("u.rs", 7, names[1], start, None, None),
                ],
            )],
            None,
        );
        graph(&held, 7, None)
    };
    let old = build(["ab", "c"], 0);
    let key = old
        .syntax_unit(0..2, &unit("u.rs"), identity())
        .expect("old unit")
        .key()
        .expect("key");
    for changed in [
        build(["c", "ab"], 0),
        build(["a", "bc"], 0),
        build(["ab", "c"], 1),
    ] {
        let rows = changed
            .syntax_unit(0..2, &unit("u.rs"), identity())
            .expect("updated unit");
        assert!(rows.verify(&key).is_none());
    }
}

#[test]
fn portable_unit_rejects_another_sources_conflicting_claim() {
    const LEFT: &str = "rift://symbol/rust/app#Left";
    const RIGHT: &str = "rift://symbol/rust/app#Right";
    let scope1 = scope(1);
    let target = Contribution::fact_builder(
        ContributionKey::new(provider(), scope1.0, symbol("target")),
        exact(scope1),
        ContributionOrigin::new(
            Some(SourceLocation::Project { package: None }),
            SourceKind::Authored,
        )
        .expect("origin"),
    )
    .source(DeclarationBinding::new(
        unit("u.rs"),
        SourceRange::new(4, 5).expect("range"),
    ))
    .equivalence(
        ["left", "right"]
            .into_iter()
            .map(|name| {
                rift_core::EquivalenceEvidence::Explicit(ContributionReference::new(
                    provider(),
                    symbol(name),
                ))
            })
            .collect(),
    )
    .build()
    .expect("observed row");
    let external = |revision, second| {
        block(
            "other.rs",
            revision,
            vec![
                row("other.rs", revision, "left", 0, Some(LEFT), None),
                row("other.rs", revision, "right", 2, Some(second), None),
            ],
        )
    };
    let root = set(
        1,
        vec![block("u.rs", 1, vec![target]), external(1, LEFT)],
        None,
    );
    let before = graph(&root, 1, None);
    let old = before
        .syntax_unit(0..1, &unit("u.rs"), identity())
        .expect("observed unit");
    let key = old.key().expect("old key");
    assert!(
        old.verify(&key)
            .expect("observed result")
            .positive(0)
            .is_some()
    );
    let provider = root.provider(&provider()).expect("old syntax");
    let untouched = provider
        .carry_source(0..1, &unit("u.rs"), (scope1.1, scope1.2), scope(2))
        .expect("unchanged content");
    let next = set(
        2,
        vec![untouched, external(2, RIGHT)],
        Some((provider, &[(0..1, 0)])),
    );
    let after = graph(&next, 2, Some(&before));
    let now = after
        .syntax_unit(0..1, &unit("u.rs"), identity())
        .expect("same physical unit");
    assert!(
        now.carry(&old.receipt(&key).expect("old receipt"))
            .is_none()
    );
    assert!(now.verify(&key).is_none());
    let changed = now.key().expect("current key");
    assert!(
        now.verify(&changed)
            .expect("current receipt")
            .positive(0)
            .is_none()
    );
}
