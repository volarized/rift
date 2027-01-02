use super::*;
use crate::static_resolution::occurrence_rows::tests::occurrence;
#[cfg(target_pointer_width = "64")]
use rift_core::{ContributionReference, ProviderId, ProviderSymbolId};
#[cfg(target_pointer_width = "64")]
use rift_protocol::read::EdgeKind;

#[cfg(target_pointer_width = "64")]
fn sealed(rows: &mut OccurrenceRows, values: Vec<StaticOccurrence>) -> Arc<Vec<StaticOccurrence>> {
    rows.extend(values);
    Arc::clone(rows.seal().expect("nonempty chunk"))
}

fn index(rows: &OccurrenceRows, sorted: &UsageOrder, target: &SymbolAddress) -> Vec<u64> {
    sorted
        .for_target(rows, target)
        .map(|row| row.binding.range().start())
        .collect()
}

#[cfg(target_pointer_width = "64")]
#[test]
fn changed_middle_and_fresh_tail_merge_in_cold_order() {
    let wanted = occurrence(0).usage_target().expect("usage").clone();
    let different = SymbolAddress::parse("rift://symbol/typescript/file.ts#other").expect("target");
    let mut before = OccurrenceRows::default();
    let left = sealed(&mut before, vec![occurrence(12), occurrence(10)]);
    let _ = sealed(&mut before, vec![occurrence(8)]);
    let mut other = occurrence(6);
    other.target = NormalizedTarget::Symbol(different.clone());
    let right = sealed(&mut before, vec![other, occurrence(5)]);
    before.push(occurrence(3));
    let held = UsageOrder::build(&before, None);
    let mut after = OccurrenceRows::default();
    let _ = sealed(&mut after, vec![occurrence(15)]);
    after.append_chunk(left);
    let mut hidden = occurrence(9);
    hidden.edge_kind = Some(EdgeKind::Contains);
    let mut unresolved = occurrence(7);
    unresolved.target = NormalizedTarget::Contribution(ContributionReference::new(
        ProviderId::new("syntax").expect("provider"),
        ProviderSymbolId::new("pending").expect("symbol"),
    ));
    let _ = sealed(&mut after, vec![hidden, occurrence(11), unresolved]);
    after.append_chunk(right);
    after.push(occurrence(16));
    let Some(Positions::Chunked { chunks, .. }) = held.positions.get() else {
        panic!("chunked fixture")
    };
    let layout = Layout::between(chunks, &after).expect("shared rows in monotone order");
    assert_eq!(layout.old_to_new, [Some(1), None, Some(3)]);
    let next = UsageOrder::build(&after, Some(&held));
    let cold = UsageOrder::build(&after, None);
    for target in [&wanted, &different] {
        assert_eq!(index(&after, &next, target), index(&after, &cold, target));
    }
    assert_eq!(index(&after, &next, &wanted), [15, 12, 10, 11, 5, 16]);
    assert_eq!(index(&before, &held, &wanted), [12, 10, 8, 5, 3]);
}

#[cfg(target_pointer_width = "64")]
#[test]
fn exact_chunks_share_the_whole_order_and_reordered_or_duplicate_chunks_fall_back() {
    let wanted = occurrence(0).usage_target().expect("usage").clone();
    let mut before = OccurrenceRows::default();
    let a = sealed(&mut before, vec![occurrence(1)]);
    let b = sealed(&mut before, vec![occurrence(2)]);
    let held = UsageOrder::build(&before, None);
    let Some(Positions::Chunked { chunks, .. }) = held.positions.get() else {
        panic!("chunked fixture")
    };
    let mut same = OccurrenceRows::default();
    same.append_chunk(Arc::clone(&a));
    same.append_chunk(Arc::clone(&b));
    assert!(Arc::ptr_eq(&held, &UsageOrder::build(&same, Some(&held))));
    for last in [&a, &b] {
        let mut reordered = OccurrenceRows::default();
        reordered.append_chunk(Arc::clone(&b));
        reordered.append_chunk(Arc::clone(last));
        assert!(Layout::between(chunks, &reordered).is_none());
        let rebuilt = UsageOrder::build(&reordered, Some(&held));
        assert_eq!(
            index(&reordered, &rebuilt, &wanted),
            [2, last[0].binding.range().start()]
        );
    }
    drop(same);
    drop(before);
    drop(a);
    drop(b);
    assert!(chunks.iter().all(|chunk| chunk.upgrade().is_none()));
    let mut fresh = OccurrenceRows::default();
    let _ = sealed(&mut fresh, vec![occurrence(22)]);
    assert!(Layout::between(chunks, &fresh).is_none());
    assert_eq!(
        index(&fresh, &UsageOrder::build(&fresh, Some(&held)), &wanted),
        [22]
    );
}

#[test]
fn a_target_counts_each_place_that_uses_it_once() {
    let run = occurrence(0).usage_target().expect("usage").clone();
    let other = SymbolAddress::parse("rift://symbol/typescript/file.ts#other").expect("target");
    let mut contained = occurrence(9);
    contained.edge_kind = Some(rift_protocol::read::EdgeKind::Contains);
    let mut single = occurrence(7);
    single.target = NormalizedTarget::Symbol(other.clone());
    let mut rows = OccurrenceRows::default();
    rows.extend(vec![occurrence(3), occurrence(5)]);
    let _ = rows.seal();
    rows.extend(vec![occurrence(3), contained, single]);
    let order = UsageOrder::build(&rows, None);
    for _ in 0..2 {
        assert_eq!(
            order.counts(&rows).collect::<Vec<_>>(),
            [(&other, 1), (&run, 2)]
        );
    }
    let none = OccurrenceRows::default();
    assert_eq!(UsageOrder::build(&none, None).counts(&none).count(), 0);
}

#[test]
fn flat_tail_matches_checked_canonical_order() {
    let wanted = occurrence(0).usage_target().expect("usage").clone();
    let rows = OccurrenceRows::from(vec![occurrence(6), occurrence(3)]);
    let flat = UsageOrder::build(&rows, None);
    assert!(matches!(flat.positions.get(), Some(Positions::Flat(_))));
    assert_eq!(index(&rows, &flat, &wanted), [6, 3]);
}

#[cfg(target_pointer_width = "64")]
#[test]
fn sparse_insert_merges_equal_targets_at_chunk_boundaries() {
    let target = occurrence(0).usage_target().expect("usage").clone();
    let mut before = OccurrenceRows::default();
    let left = sealed(&mut before, (0..64).map(occurrence).collect());
    let right = sealed(&mut before, (64..128).map(occurrence).collect());
    let held = UsageOrder::build(&before, None);
    let mut after = OccurrenceRows::default();
    after.append_chunk(left);
    let _ = sealed(&mut after, vec![occurrence(300)]);
    after.append_chunk(right);
    after.push(occurrence(301));
    let warm = UsageOrder::build(&after, Some(&held));
    let cold = UsageOrder::build(&after, None);
    assert_eq!(index(&after, &warm, &target), index(&after, &cold, &target));
    assert_eq!(index(&after, &warm, &target)[64], 300);
    assert_eq!(index(&before, &held, &target), (0..128).collect::<Vec<_>>());
}

#[cfg(target_pointer_width = "64")]
#[test]
fn the_uses_of_one_address_stand_in_the_order_of_their_owners() {
    let runtime = || SymbolNamespace::Runtime {
        runtime: "node".to_owned(),
    };
    let package = || SymbolNamespace::Package {
        manager: "npm".to_owned(),
        registry: "registry.npmjs.org".to_owned(),
        name: "test".to_owned(),
    };
    let external = |start: u64, target_owner: SymbolNamespace| {
        let used = occurrence(start);
        ExternalOccurrence {
            target: used.usage_target().expect("usage").clone(),
            binding: used.binding,
            target_owner,
            target_binding: None,
            target_revision: None,
            source_identity: used.source_identity,
            callee_range: used.callee_range,
            role: used.role,
            edge_from: None,
            edge_kind: None,
            declared: false,
        }
    };
    let wanted = occurrence(0).usage_target().expect("usage").clone();
    let starts = |rows: &OccurrenceRows<ExternalOccurrence>,
                  order: &UsageOrder<ExternalOccurrence>| {
        let used = order.for_target(rows, &wanted);
        used.map(|row| row.binding.range().start())
            .collect::<Vec<_>>()
    };

    let mut before = OccurrenceRows::default();
    before.extend([external(1, runtime()), external(2, package())]);
    let kept = Arc::clone(before.seal().expect("nonempty chunk"));
    before.extend([external(3, package())]);
    let _ = before.seal();
    let held = UsageOrder::build(&before, None);
    assert_eq!(starts(&before, &held), [2, 3, 1]);

    let mut after = OccurrenceRows::default();
    after.append_chunk(kept);
    after.extend([external(4, package()), external(5, runtime())]);
    let _ = after.seal();
    let next = UsageOrder::build(&after, Some(&held));
    assert_eq!(starts(&after, &next), [2, 4, 1, 5]);
    assert_eq!(
        starts(&after, &UsageOrder::build(&after, None)),
        [2, 4, 1, 5]
    );
}
