//! Provider ordinals relative to one fully indexed publication.

use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;

use rift_core::{ProviderId, ProviderRevision, ProviderSymbolId};

use super::{ProviderPublication, Rows};

#[derive(Debug)]
struct Base {
    symbols: BTreeMap<ProviderSymbolId, usize>,
    key_bytes: usize,
}

#[derive(Debug)]
struct Span {
    base: Range<usize>,
    start: usize,
}

impl Span {
    fn end(&self) -> usize {
        self.start + self.base.len()
    }
}

#[derive(Debug)]
struct Delta {
    // Both base and destination ranges are ordered and disjoint.
    spans: Box<[Span]>,
    added: BTreeMap<ProviderSymbolId, usize>,
    absent_key_bytes: usize,
}

#[derive(Debug)]
pub(super) struct Positions {
    base: Arc<Base>,
    delta: Option<Delta>,
}

pub(super) fn key_bytes(symbol: &ProviderSymbolId) -> usize {
    symbol
        .as_str()
        .len()
        .saturating_add(2 * std::mem::size_of::<usize>())
}

fn mapped(spans: &[Span], ordinal: usize) -> Option<usize> {
    let index = spans.partition_point(|span| span.base.end <= ordinal);
    let span = spans.get(index)?;
    span.base
        .contains(&ordinal)
        .then(|| span.start + (ordinal - span.base.start))
}

impl Positions {
    pub(super) fn full(symbols: BTreeMap<ProviderSymbolId, usize>, key_bytes: usize) -> Self {
        Self {
            base: Arc::new(Base { symbols, key_bytes }),
            delta: None,
        }
    }

    pub(super) fn get(&self, symbol: &ProviderSymbolId) -> Option<usize> {
        match &self.delta {
            None => self.base.symbols.get(symbol).copied(),
            Some(delta) => delta
                .added
                .get(symbol)
                .copied()
                .or_else(|| mapped(&delta.spans, *self.base.symbols.get(symbol)?)),
        }
    }

    pub(super) fn retained<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (base, tracker) =
            rift_protocol::retained_arc_material(&self.base, tracker, |base, tracker| {
                // Carried key allocations are owned by this publication's Contributions too.
                // Dropped and replaced keys remain reachable only through the shared base.
                let nodes = rift_protocol::btree_material_bytes::<ProviderSymbolId, usize>(
                    base.symbols.len(),
                );
                let absent = self
                    .delta
                    .as_ref()
                    .map_or(0, |delta| delta.absent_key_bytes);
                (nodes.saturating_add(absent), tracker)
            });
        let delta = self.delta.as_ref().map_or(0, |delta| {
            std::mem::size_of_val(delta.spans.as_ref()).saturating_add(
                rift_protocol::btree_material_bytes::<ProviderSymbolId, usize>(delta.added.len()),
            )
        });
        (base.saturating_add(delta), tracker)
    }

    /// Intersects the last publication's base ranges with the ranges offered by this
    /// publication. Each result points directly at the full base, even after many edits.
    pub(super) fn reuse(
        held: &ProviderPublication,
        provider: &ProviderId,
        revision: ProviderRevision,
        rows: &Rows,
        carries: &[(Range<usize>, usize)],
    ) -> Option<Self> {
        if held.provider() != provider || carries.is_empty() {
            return None;
        }
        let index = &held.positions;
        let (spans, shared_rows, shared_bytes) =
            Self::carried(held, provider, revision, rows, carries)?;
        if shared_rows == rows.len() && shared_rows == index.base.symbols.len() {
            // Ordered, disjoint ranges cover both inventories at identical ordinals.
            return Some(Self {
                base: Arc::clone(&index.base),
                delta: None,
            });
        }
        // Keep one full base while at least half its keys and half this publication's rows
        // are shared. Rebuild when the delta would need one slot per current row.
        if shared_rows == 0
            || shared_rows < index.base.symbols.len().div_ceil(2)
            || shared_rows < rows.len().div_ceil(2)
            || (spans.len() + (rows.len() - shared_rows) >= rows.len() && rows.len() > 1)
        {
            return None;
        }
        let mut added = BTreeMap::new();
        let mut offset = 0;
        for before in spans
            .iter()
            .map(|span| (span.start, span.end()))
            .chain(std::iter::once((rows.len(), rows.len())))
        {
            for (pos, row) in rows.templates(offset..before.0).enumerate() {
                let key = row.key();
                let symbol = key.reference().symbol();
                if (matches!(rows, Rows::Dense(_)) && key.publication() != revision)
                    || key.reference().provider() != provider
                    || index
                        .base
                        .symbols
                        .get(symbol)
                        .and_then(|id| mapped(&spans, *id))
                        .is_some()
                    || added.insert(symbol.clone(), offset + pos).is_some()
                {
                    return None;
                }
            }
            offset = before.1;
        }
        Some(Self {
            base: Arc::clone(&index.base),
            delta: Some(Delta {
                spans: spans.into_boxed_slice(),
                added,
                absent_key_bytes: index.base.key_bytes.saturating_sub(shared_bytes),
            }),
        })
    }
    fn carried(
        held: &ProviderPublication,
        provider: &ProviderId,
        revision: ProviderRevision,
        rows: &Rows,
        carries: &[(Range<usize>, usize)],
    ) -> Option<(Vec<Span>, usize, usize)> {
        let index = &held.positions;
        let full = [Span {
            base: 0..index.base.symbols.len(),
            start: 0,
        }];
        let old_spans = index.delta.as_ref().map_or(&full[..], |delta| &delta.spans);
        let mut spans = Vec::<Span>::new();
        let mut span_index = 0;
        let mut shared_rows = 0;
        let mut shared_bytes = 0usize;
        let mut prior_end = 0;
        let mut new_end = 0;
        for (old, start) in carries {
            let end = start.checked_add(old.len())?;
            if old.start > old.end
                || old.start < prior_end
                || *start < new_end
                || end > rows.len()
                || old.end > held.len()
            {
                return None;
            }
            prior_end = old.end;
            new_end = end;
            while span_index < old_spans.len() && old_spans[span_index].end() <= old.start {
                span_index += 1;
            }
            for previous in &old_spans[span_index..] {
                if previous.start >= old.end {
                    break;
                }
                let first = old.start.max(previous.start);
                let last = old.end.min(previous.end());
                if first >= last {
                    continue;
                }
                let new_start = start + (first - old.start);
                let new_base = previous.base.start + (first - previous.start);
                let count = last - first;
                shared_bytes = shared_bytes.saturating_add(rows.carried_key_bytes(
                    new_start,
                    &held.contributions,
                    first,
                    count,
                    provider,
                    revision,
                )?);
                shared_rows += count;
                if let Some(span) = spans.last_mut()
                    && span.base.end == new_base
                    && span.end() == new_start
                {
                    span.base.end += count;
                } else {
                    spans.push(Span {
                        base: new_base..new_base + count,
                        start: new_start,
                    });
                }
                if previous.end() <= last {
                    span_index += 1;
                }
            }
        }
        Some((spans, shared_rows, shared_bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PublicationLimits;
    use rift_core::{
        Contribution, ContributionKey, ContributionOrigin, SourceApplicability, SourceRevision,
        TreeRevision,
    };
    use rift_protocol::read::SourceKind;

    fn provider() -> ProviderId {
        ProviderId::new("syntax").expect("valid provider")
    }
    fn revision(value: u64) -> ProviderRevision {
        ProviderRevision::new(value).expect("nonzero provider revision")
    }
    fn row(symbol: &str, rev: u64) -> Contribution {
        Contribution::fact_builder(
            ContributionKey::new(
                provider(),
                revision(rev),
                ProviderSymbolId::new(symbol).expect("valid provider symbol"),
            ),
            SourceApplicability::Exact {
                source_revision: SourceRevision::new(rev).expect("nonzero source revision"),
                tree_revision: TreeRevision::new(rev).expect("nonzero tree revision"),
            },
            ContributionOrigin::new(None, SourceKind::Synthetic).expect("valid synthetic origin"),
        )
        .build()
        .expect("valid contribution")
    }
    fn carry(held: &ProviderPublication, range: Range<usize>, next: u64) -> Vec<Contribution> {
        let previous = held.revision().get();
        held.contributions()[range]
            .iter()
            .map(|row| {
                row.at_exact_revision(
                    (
                        SourceRevision::new(previous).expect("nonzero source revision"),
                        TreeRevision::new(previous).expect("nonzero tree revision"),
                    ),
                    (
                        revision(next),
                        SourceRevision::new(next).expect("nonzero source revision"),
                        TreeRevision::new(next).expect("nonzero tree revision"),
                    ),
                )
                .expect("matching held source and tree")
            })
            .collect()
    }
    fn root() -> ProviderPublication {
        let rows = "abcdefghijkl"
            .chars()
            .map(|key| row(&key.to_string(), 1))
            .collect();
        ProviderPublication::new(provider(), revision(1), rows, PublicationLimits::default())
            .expect("valid provider publication")
    }
    fn apply(
        held: &ProviderPublication,
        rev: u64,
        rows: Vec<Contribution>,
        ranges: &[(Range<usize>, usize)],
    ) -> ProviderPublication {
        let ordinary = ProviderPublication::new(
            provider(),
            revision(rev),
            rows.clone(),
            PublicationLimits::default(),
        )
        .expect("valid provider publication");
        let built = ProviderPublication::new_reusing(
            provider(),
            revision(rev),
            rows,
            PublicationLimits::default(),
            held,
            ranges,
        )
        .expect("valid provider publication");
        for key in "abcdefghijklmnopqrstuvwxyz".chars() {
            let id = ProviderSymbolId::new(key.to_string()).expect("valid provider symbol");
            assert_eq!(built.ordinal(&id), ordinary.ordinal(&id), "{key}");
        }
        built
    }

    #[test]
    fn disjoint_carries_and_repeated_edits_point_directly_at_one_root() {
        let original = root();
        let mut next = vec![row("x", 2)];
        next.extend(carry(&original, 0..3, 2));
        next.extend(carry(&original, 4..6, 2));
        next.push(row("y", 2));
        next.extend(carry(&original, 7..12, 2));
        let first = apply(&original, 2, next, &[(0..3, 1), (4..6, 4), (7..12, 7)]);
        assert!(Arc::ptr_eq(&original.positions.base, &first.positions.base));
        let delta = first.positions.delta.as_ref().expect("carried ranges");
        assert_eq!((delta.spans.len(), delta.added.len()), (3, 2));
        let mut next = carry(&first, 0..5, 3);
        next.push(row("z", 3));
        next.extend(carry(&first, 6..12, 3));
        let second = apply(&first, 3, next, &[(0..5, 0), (6..12, 6)]);
        assert!(Arc::ptr_eq(
            &original.positions.base,
            &second.positions.base
        ));
        let delta = second.positions.delta.as_ref().expect("carried ranges");
        assert_eq!(delta.added.len(), 3);
        let key = ProviderSymbolId::new("a").expect("valid provider symbol");
        assert_eq!(delta.absent_key_bytes, 3 * key_bytes(&key));
        let small = apply(&second, 4, carry(&second, 0..2, 4), &[(0..2, 0)]);
        assert!(!Arc::ptr_eq(
            &original.positions.base,
            &small.positions.base
        ));
        assert!(small.positions.delta.is_none());
    }

    #[test]
    fn contiguous_and_fragmented_edits_match_a_fresh_index_for_every_mask() {
        let held = root();
        for changed in 0u32..64 {
            let mut rows = Vec::new();
            let mut carries = Vec::new();
            for source in 0..6 {
                let first = 2 * source;
                if changed & (1 << source) == 0 {
                    carries.push((first..first + 2, rows.len()));
                    rows.extend(carry(&held, first..first + 2, 2));
                } else {
                    let name = ["s", "t", "u", "v", "w", "x"][source];
                    rows.push(row(name, 2));
                }
            }
            let built = apply(&held, 2, rows, &carries);
            if changed == 0 {
                assert!(Arc::ptr_eq(&held.positions.base, &built.positions.base));
                assert!(built.positions.delta.is_none());
            }
        }
    }

    #[test]
    fn changed_or_incorrect_carried_keys_fall_back_to_ordinary_validation() {
        let original = root();
        let mut collided = carry(&original, 0..11, 2);
        collided.push(row("b", 2));
        let ordinary = ProviderPublication::new(
            provider(),
            revision(2),
            collided.clone(),
            PublicationLimits::default(),
        )
        .expect_err("duplicate key");
        let offered = ProviderPublication::new_reusing(
            provider(),
            revision(2),
            collided,
            PublicationLimits::default(),
            &original,
            &[(0..11, 0)],
        )
        .expect_err("duplicate key");
        assert_eq!(ordinary.slug(), offered.slug());
        let mut replaced = carry(&original, 0..12, 2);
        replaced[4] = row("p", 2);
        let fresh = apply(&original, 2, replaced, &[(0..12, 0)]);
        assert!(fresh.positions.delta.is_none());
        let wrong_order = apply(
            &original,
            2,
            carry(&original, 0..12, 2),
            &[(1..5, 0), (0..6, 6)],
        );
        assert!(wrong_order.positions.delta.is_none());
        let mut duplicate = carry(&original, 0..8, 2);
        duplicate.extend([row("q", 2), row("q", 2)]);
        let ordinary = ProviderPublication::new(
            provider(),
            revision(2),
            duplicate.clone(),
            PublicationLimits::default(),
        )
        .expect_err("duplicate key");
        let offered = ProviderPublication::new_reusing(
            provider(),
            revision(2),
            duplicate,
            PublicationLimits::default(),
            &original,
            &[(0..8, 0)],
        )
        .expect_err("duplicate key");
        assert_eq!(ordinary.slug(), offered.slug());
    }
}
