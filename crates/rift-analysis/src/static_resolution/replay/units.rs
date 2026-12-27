//! Verified source-block proofs for complete, bound positive observations.

use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet};
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::sync::{Arc, OnceLock};

use get_size2::{GetSizeTracker, NoTracker};
use rift_core::SourceUnitId;
use rift_protocol::retained_arc_material;
use rift_provider::{
    NormalizedGraph, NormalizedSyntaxUnit, NormalizedTarget, SyntaxUnitKey, SyntaxUnitReceipt,
};

use super::shared_map::SharedMap;
use super::{GraphRead, Index, OpenedRead, StaticReplay, base_of};

#[derive(Clone, Debug)]
pub(super) struct UnitClaim {
    key: Arc<SyntaxUnitKey>,
    locals: Box<[u32]>,
}

#[derive(Clone, Debug)]
pub(super) struct UnitStamp {
    key: Arc<SyntaxUnitKey>,
    range: Range<usize>,
    receipt: SyntaxUnitReceipt,
}

impl UnitStamp {
    pub(super) fn unit(&self) -> &SourceUnitId {
        self.key.unit()
    }

    pub(super) fn retained_heap<T: GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        retained_arc_material(&self.key, tracker, |key, tracker| {
            key.retained_heap(tracker)
        })
    }
}

/// A unit key found by its unit alone.
#[derive(Clone, Debug)]
struct ByUnit(Arc<SyntaxUnitKey>);

impl Borrow<SourceUnitId> for ByUnit {
    fn borrow(&self) -> &SourceUnitId {
        self.0.unit()
    }
}

impl Hash for ByUnit {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.unit().hash(state);
    }
}

impl PartialEq for ByUnit {
    fn eq(&self, other: &Self) -> bool {
        self.0.unit() == other.0.unit()
    }
}

impl Eq for ByUnit {}

/// The claimed units with the number of their claims. One publication hands them to the
/// next, so only the claims of the entries that come and go are counted.
#[derive(Clone, Debug, Default)]
pub(super) struct UnitLedger {
    claims: SharedMap<ByUnit, usize>,
    bytes: usize,
    positive: usize,
}

impl UnitLedger {
    /// Counts the claims of one entry. All claims on a unit name it under one key, and an
    /// entry with another key comes in only after every claim under the earlier one went
    /// out. An entry that breaks this is refused, and the ledger stays as it was.
    pub(super) fn acquire(&mut self, claims: &[UnitClaim]) -> Option<()> {
        for (position, claim) in claims.iter().enumerate() {
            let held = self.claims.get_key_value(claim.unit());
            let is_same = held.map(|(ByUnit(key), _)| *key == claim.key);
            debug_assert_ne!(is_same, Some(false), "one key for {:?}", claim.unit());
            match is_same {
                Some(false) => {
                    self.release(&claims[..position]);
                    return None;
                }
                Some(true) => {
                    *self.claims.get_mut(claim.unit()).expect("a held unit") += 1;
                }
                None => {
                    self.claims.insert(ByUnit(Arc::clone(&claim.key)), 1);
                    self.bytes = self.bytes.saturating_add(claim.shared_bytes());
                }
            }
            self.positive = self.positive.saturating_add(claim.count());
        }
        Some(())
    }

    pub(super) fn release(&mut self, claims: &[UnitClaim]) {
        for claim in claims {
            let count = self.claims.get_mut(claim.unit()).expect("admitted unit");
            *count -= 1;
            if *count == 0 {
                self.claims.remove(claim.unit());
                self.bytes = self.bytes.saturating_sub(claim.shared_bytes());
            }
            self.positive = self.positive.saturating_sub(claim.count());
        }
    }

    pub(super) const fn bytes(&self) -> usize {
        self.bytes
    }

    /// How many positive reads the claims stand for.
    pub(super) const fn positive_reads(&self) -> usize {
        self.positive
    }
}

struct UnitView<'source> {
    stamp: UnitStamp,
    view: NormalizedSyntaxUnit<'source>,
}

pub(super) struct Units<'index, 'source> {
    graph: &'source NormalizedGraph,
    /// The publication whose keys the units keep while they are as they were: the previous
    /// one, or the base of an overlay.
    stamped: Option<&'index StaticReplay>,
    /// Whether a unit is claimed only under the key it has there. The builds of an overlay
    /// follow the base alone, so no other key can be carried from one to the next.
    is_overlaid: bool,
    views: BTreeMap<&'source str, OnceLock<Option<UnitView<'source>>>>,
    index: &'index Index<'source>,
}

impl<'index, 'source> Units<'index, 'source> {
    pub(super) fn new(
        index: &'index Index<'source>,
        previous: Option<&'index StaticReplay>,
    ) -> Self {
        let views = index
            .files
            .0
            .iter()
            .filter(|(_, file)| file.document.captured.is_some())
            .map(|(&path, _)| (path, OnceLock::new()))
            .collect();
        let base = base_of(index);
        Self {
            graph: index.graph,
            stamped: base.or(previous),
            is_overlaid: base.is_some(),
            views,
            index,
        }
    }

    /// The publication that proves the claims held so far. A build of an overlay states no
    /// units of its own: whichever build a claim comes from, it stands under the key of the
    /// base, and the unit was as it is there.
    pub(super) const fn stamped(&self) -> Option<&'index StaticReplay> {
        self.stamped
    }

    fn view(&self, unit: &SourceUnitId) -> Option<&UnitView<'source>> {
        if unit.resolver().as_str() != "project" {
            return None;
        }
        let path = unit.key().as_str();
        let slot = self.views.get(path)?;
        let file = self.index.files.0.get(path)?;
        if file.document.placement.unit() != unit {
            return None;
        }
        slot.get_or_init(|| {
            let range = file.document.captured?.range(self.graph)?;
            let view = self.graph.syntax_unit(
                range.clone(),
                unit,
                file.document.facts.source_identity()?,
            )?;
            let previous = self.stamped.and_then(|prior| prior.unit_stamp(unit));
            if self.is_overlaid && previous.is_none() {
                return None;
            }
            let observed = previous
                .and_then(|prior| view.carry(&prior.receipt))
                .or_else(|| view.key())?;
            let key = match previous.filter(|prior| prior.key.as_ref() == &observed) {
                Some(prior) => Arc::clone(&prior.key),
                None if self.is_overlaid => return None,
                None => Arc::new(observed),
            };
            let receipt = view.receipt(&key)?;
            let stamp = UnitStamp {
                key,
                range,
                receipt,
            };
            Some(UnitView { stamp, view })
        })
        .as_ref()
    }

    fn stamp(&self, key: &SyntaxUnitKey) -> Option<UnitStamp> {
        let view = self.view(key.unit())?;
        (view.stamp.key.as_ref() == key).then(|| view.stamp.clone())
    }

    /// The stamps of the claimed units in this publication, in unit order, and the units
    /// that do not have the key they are claimed under.
    pub(super) fn stamps(&self, ledger: &UnitLedger) -> (Box<[UnitStamp]>, Vec<SourceUnitId>) {
        let mut stamps = Vec::with_capacity(ledger.claims.len());
        let mut unproven = Vec::new();
        for (_, ByUnit(key), _) in ledger.claims.parts().iter().flat_map(|part| part.iter()) {
            match self.stamp(key) {
                Some(stamp) => stamps.push(stamp),
                None => unproven.push(key.unit().clone()),
            }
        }
        stamps.sort_unstable_by(|left, right| left.unit().cmp(right.unit()));
        (stamps.into_boxed_slice(), unproven)
    }

    /// Whether `ledger` has claims on `unit` under a key the unit does not have here.
    pub(super) fn is_unproven(&self, ledger: &UnitLedger, unit: &SourceUnitId) -> bool {
        let held = ledger.claims.get_key_value(unit);
        held.is_some_and(|(ByUnit(key), _)| self.stamp(key).is_none())
    }

    /// The units claimed in `prior` that are not as they were.
    pub(super) fn invalid<'a>(&self, prior: &'a StaticReplay) -> BTreeSet<&'a SourceUnitId> {
        prior
            .proofs
            .units
            .claims
            .parts()
            .iter()
            .flat_map(|part| part.iter())
            .map(|(_, ByUnit(key), _)| key)
            .filter(|key| {
                self.view(key.unit())
                    .is_none_or(|view| view.stamp.key != **key)
            })
            .map(|key| key.unit())
            .collect()
    }

    fn compact(&self, read: &GraphRead) -> Option<(&Arc<SyntaxUnitKey>, u32)> {
        let (target @ NormalizedTarget::Symbol(_), binding) = read.expected.as_ref()? else {
            return None;
        };
        // A claim fails as a whole when any declaration of the unit moves.
        if read.follows {
            return None;
        }
        let view = self.view(binding.unit())?;
        let verified = view.view.verify(&view.stamp.key)?;
        let local = verified.local(&read.reference)?;
        let (reference, observed, physical) = verified.positive(local)?;
        (reference == &read.reference && &observed == target && physical == binding)
            .then_some((&view.stamp.key, u32::try_from(local).ok()?))
    }

    pub(super) fn partition(
        &self,
        reads: &[Arc<GraphRead>],
        needed_by_tail: &[bool],
    ) -> (Vec<Arc<GraphRead>>, Vec<usize>, Box<[UnitClaim]>) {
        let mut units = BTreeMap::<&SourceUnitId, (&Arc<SyntaxUnitKey>, Vec<u32>)>::new();
        let mut explicit = Vec::new();
        let mut translated = Vec::with_capacity(reads.len());
        for (read, retain) in reads.iter().zip(needed_by_tail) {
            translated.push(explicit.len());
            if !retain && let Some((key, local)) = self.compact(read) {
                units
                    .entry(key.unit())
                    .or_insert_with(|| (key, Vec::new()))
                    .1
                    .push(local);
            } else {
                explicit.push(Arc::clone(read));
            }
        }
        let claims = units
            .into_values()
            .map(|(key, mut locals)| {
                locals.sort_unstable();
                UnitClaim {
                    key: Arc::clone(key),
                    locals: locals.into_boxed_slice(),
                }
            })
            .collect();
        (explicit, translated, claims)
    }
}

impl UnitClaim {
    pub(super) fn open(
        &self,
        previous: &StaticReplay,
        graph: &NormalizedGraph,
        reads: &mut Vec<Arc<GraphRead>>,
    ) -> Option<()> {
        let stamp = previous.unit_stamp(self.unit())?;
        if stamp.key != self.key {
            return None;
        }
        let view = graph.syntax_unit(stamp.range.clone(), self.unit(), stamp.key.identity())?;
        let checked = view
            .verify_receipt(&stamp.receipt)
            .or_else(|| view.verify(&self.key))?;
        for &local in &self.locals {
            let (reference, target, binding) = checked.positive(local as usize)?;
            reads.push(Arc::new(GraphRead {
                reference: reference.clone(),
                expected: Some((target, binding.clone())),
                follows: false,
            }));
        }
        Some(())
    }

    /// The claimed declarations of an edited unit with the place each had in `stamped`
    /// ([`Units::stamped`]), and what the graph of `index` states of them now. That graph has
    /// to continue the one of `stamped`: then a declaration that is established still has the
    /// same target. `None` when one is not, or when the earlier publication is no longer held.
    pub(super) fn opened(
        &self,
        stamped: &StaticReplay,
        index: &Index<'_>,
    ) -> Option<Vec<OpenedRead>> {
        let stamp = stamped.unit_stamp(self.unit())?;
        if stamp.key != self.key {
            return None;
        }
        let declarations = stamp.receipt.declarations(&self.locals)?;
        let opened = declarations.into_iter().map(|(reference, before)| {
            let (target, binding) = index.target_state(&reference)?;
            let kept = matches!(target, NormalizedTarget::Symbol(_));
            (kept && binding.unit() == before.unit()).then(|| OpenedRead {
                before: (target.clone(), before),
                now: Arc::new(GraphRead {
                    reference,
                    expected: Some((target, binding.clone())),
                    follows: false,
                }),
            })
        });
        opened.collect()
    }

    pub(super) fn count(&self) -> usize {
        self.locals.len()
    }

    pub(super) fn unit(&self) -> &SourceUnitId {
        self.key.unit()
    }

    pub(super) fn local_bytes(&self) -> usize {
        std::mem::size_of_val(self.locals.as_ref())
    }

    pub(super) fn shared_bytes(&self) -> usize {
        retained_arc_material(&self.key, NoTracker::new(true), |key, tracker| {
            key.retained_heap(tracker)
        })
        .0
        .saturating_add(std::mem::size_of::<UnitStamp>())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rift_core::{ProjectPath, SourceUnitId};
    use rift_syntax::{SyntaxLimits, SyntaxSource, registry};

    use super::{UnitClaim, UnitLedger};

    /// The key of `leaf.ts` with this text, in a graph of its own.
    fn unit_key(text: &str) -> Arc<rift_provider::SyntaxUnitKey> {
        let path = ProjectPath::new("leaf.ts").expect("project path");
        let document = registry::provider_for_extension("ts")
            .expect("syntax provider")
            .analyze(
                SyntaxSource {
                    path: &path,
                    text,
                    identity: None,
                },
                SyntaxLimits::default(),
            )
            .expect("syntax document");
        let built =
            crate::WorkspaceSemantics::build_project_facts([(document.facts(), &path)], 32, None)
                .expect("semantics");
        let graph = built.semantics.graph();
        let rows = graph
            .publications()
            .publications()
            .next()
            .expect("syntax publication")
            .contributions()
            .len();
        let identity = rift_core::FileKey::released("fixture".into(), "1".into(), path.to_string());
        Arc::new(
            graph
                .syntax_unit(
                    0..rows,
                    &SourceUnitId::for_project(&path).expect("unit"),
                    &identity,
                )
                .expect("whole source")
                .key()
                .expect("unit key"),
        )
    }

    #[test]
    fn the_last_claim_releases_the_shared_unit_charge() {
        let key = unit_key("export function leaf() {}");
        let first = UnitClaim {
            key: Arc::clone(&key),
            locals: Box::new([1, 4]),
        };
        let second = UnitClaim {
            key,
            locals: Box::new([6]),
        };
        let mut budget = UnitLedger::default();
        let charge = first.shared_bytes();
        assert_eq!(budget.acquire(std::slice::from_ref(&first)), Some(()));
        assert_eq!(budget.acquire(std::slice::from_ref(&second)), Some(()));
        assert_eq!((budget.bytes(), budget.positive_reads()), (charge, 3));
        budget.release(&[first]);
        assert_eq!((budget.bytes(), budget.positive_reads()), (charge, 1));
        budget.release(&[second]);
        assert_eq!((budget.bytes(), budget.positive_reads()), (0, 0));
    }

    /// Two claims on `leaf.ts` as it was, and one as it is after an edit.
    fn edited_unit() -> (UnitLedger, UnitClaim, UnitClaim) {
        let [earlier, present] = [
            "export function leaf() {}",
            "export function leaf() { leaf(); }",
        ]
        .map(|text| UnitClaim {
            key: unit_key(text),
            locals: Box::new([1]),
        });
        assert_ne!(earlier.key, present.key);
        let mut ledger = UnitLedger::default();
        for _ in 0..2 {
            assert_eq!(ledger.acquire(std::slice::from_ref(&earlier)), Some(()));
        }
        (ledger, earlier, present)
    }

    #[test]
    fn an_edited_unit_is_claimed_anew_after_every_earlier_claim_went_out() {
        let (mut ledger, earlier, present) = edited_unit();
        for _ in 0..2 {
            ledger.release(std::slice::from_ref(&earlier));
        }
        for claims in 1..=2 {
            assert_eq!(ledger.acquire(std::slice::from_ref(&present)), Some(()));
            assert_eq!(ledger.positive_reads(), claims);
        }
        let (super::ByUnit(key), _) = ledger
            .claims
            .get_key_value(present.unit())
            .expect("a claimed unit");
        assert_eq!(*key, present.key);
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "one key for")]
    fn an_edited_unit_with_an_earlier_claim_is_not_claimed_anew() {
        let (mut ledger, earlier, present) = edited_unit();
        ledger.release(std::slice::from_ref(&earlier));
        let _ = ledger.acquire(std::slice::from_ref(&present));
    }
}
