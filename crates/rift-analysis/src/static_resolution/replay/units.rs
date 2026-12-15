//! Verified source-block proofs for complete, bound positive observations.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Range;
use std::sync::{Arc, OnceLock};

use get_size2::{GetSizeTracker, NoTracker};
use rift_core::SourceUnitId;
use rift_protocol::retained_arc_material;
use rift_provider::{
    NormalizedGraph, NormalizedSyntaxUnit, NormalizedTarget, SyntaxUnitKey, SyntaxUnitReceipt,
};

use super::{GraphRead, Index, StaticReplay};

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

#[derive(Default)]
pub(super) struct UnitLedger {
    claims: HashMap<SourceUnitId, usize>,
    bytes: usize,
}

impl UnitLedger {
    pub(super) fn acquire(&mut self, claims: &[UnitClaim]) -> usize {
        let mut added = 0_usize;
        for claim in claims {
            let count = self.claims.entry(claim.unit().clone()).or_default();
            if *count == 0 {
                added = added.saturating_add(claim.shared_bytes());
            }
            *count += 1;
        }
        self.bytes += added;
        added
    }

    pub(super) fn release(&mut self, claims: &[UnitClaim]) -> usize {
        let mut removed = 0_usize;
        for claim in claims {
            let count = self.claims.get_mut(claim.unit()).expect("admitted unit");
            *count -= 1;
            if *count == 0 {
                self.claims.remove(claim.unit());
                removed = removed.saturating_add(claim.shared_bytes());
            }
        }
        self.bytes -= removed;
        removed
    }

    pub(super) fn bytes(&self) -> usize {
        self.bytes
    }
}

struct UnitView<'source> {
    stamp: UnitStamp,
    view: NormalizedSyntaxUnit<'source>,
}

pub(super) struct Units<'index, 'source> {
    graph: &'source NormalizedGraph,
    previous: Option<&'index StaticReplay>,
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
        Self {
            graph: index.graph,
            previous,
            views,
            index,
        }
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
            let previous = self.previous.and_then(|prior| prior.unit_stamp(unit));
            let observed = previous
                .and_then(|prior| view.carry(&prior.receipt))
                .or_else(|| view.key())?;
            let key = previous
                .filter(|prior| prior.key.as_ref() == &observed)
                .map_or_else(|| Arc::new(observed), |prior| Arc::clone(&prior.key));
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

    pub(super) fn stamp(&self, claim: &UnitClaim) -> Option<UnitStamp> {
        let view = self.view(claim.unit())?;
        (view.stamp.key == claim.key).then(|| view.stamp.clone())
    }

    pub(super) fn invalid<'a>(&self, prior: &'a StaticReplay) -> BTreeSet<&'a SourceUnitId> {
        prior
            .units
            .iter()
            .filter(|stamp| {
                self.view(stamp.unit())
                    .is_none_or(|view| view.stamp.key != stamp.key)
            })
            .map(UnitStamp::unit)
            .collect()
    }

    fn compact(&self, read: &GraphRead) -> Option<(&Arc<SyntaxUnitKey>, u32)> {
        let (target @ NormalizedTarget::Symbol(_), binding) = read.expected.as_ref()? else {
            return None;
        };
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
            }));
        }
        Some(())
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

    #[test]
    fn the_last_claim_releases_the_shared_unit_charge() {
        let path = ProjectPath::new("leaf.ts").expect("project path");
        let document = registry::provider_for_extension("ts")
            .expect("syntax provider")
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: "export function leaf() {}",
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
        let key = Arc::new(
            graph
                .syntax_unit(
                    0..rows,
                    &SourceUnitId::for_project(&path).expect("unit"),
                    &identity,
                )
                .expect("whole source")
                .key()
                .expect("unit key"),
        );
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
        assert_eq!(budget.acquire(std::slice::from_ref(&first)), charge);
        assert_eq!(budget.acquire(std::slice::from_ref(&second)), 0);
        assert_eq!(budget.release(&[first]), 0);
        assert_eq!(budget.bytes(), charge);
        assert_eq!(budget.release(&[second]), charge);
        assert_eq!(budget.bytes(), 0);
    }
}
