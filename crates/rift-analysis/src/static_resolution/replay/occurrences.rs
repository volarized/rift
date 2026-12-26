use std::collections::BTreeMap;
use std::sync::Arc;

use get_size2::{GetSize, GetSizeTracker};
use rift_core::{
    ContributionReference, DeclarationBinding, FileKey, ReferenceRole, SourceRange, SourceUnitId,
};
use rift_protocol::identity::SymbolAddress;
use rift_protocol::read::EdgeKind;
use rift_provider::NormalizedTarget;
use rift_syntax::ByteRange;
use serde::{Deserialize, Serialize};

use crate::static_resolution::StaticOccurrence;

use super::GraphRead;

// The high bit marks an ordinal into the owning entry's ordered probe list.
const PROBE_TARGET: u32 = 1 << 31;

/// Primary occurrence groups share their source unit and checked graph targets.
/// Other targets use a private dictionary.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Occurrences {
    rows: [Box<[Occurrence]>; 4],
    targets: Box<[Target]>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Occurrence {
    #[serde(with = "super::codec::range")]
    source: SourceRange,
    callee: ByteRange,
    target: u32,
    role: ReferenceRole,
    #[serde(with = "super::codec::optional_symbol")]
    edge_from: Option<SymbolAddress>,
    edge_kind: Option<EdgeKind>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    #[serde(with = "super::codec::normalized_target")]
    identity: NormalizedTarget,
    #[serde(with = "super::codec::optional_binding")]
    binding: Option<DeclarationBinding>,
}

impl Occurrence {
    fn packed(row: &StaticOccurrence, target: u32) -> Self {
        Self {
            source: row.binding.range(),
            callee: row.callee_range,
            target,
            role: row.role,
            edge_from: row.edge_from.clone(),
            edge_kind: row.edge_kind,
        }
    }
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum TargetIdentity<'a> {
    Symbol(&'a SymbolAddress),
    Contribution(&'a ContributionReference),
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct TargetKey<'a> {
    identity: TargetIdentity<'a>,
    binding: Option<(&'a SourceUnitId, u64, u64)>,
}

impl<'a> TargetKey<'a> {
    fn new(identity: &'a NormalizedTarget, binding: Option<&'a DeclarationBinding>) -> Self {
        let identity = match identity {
            NormalizedTarget::Symbol(id) => TargetIdentity::Symbol(id),
            NormalizedTarget::Contribution(reference) => TargetIdentity::Contribution(reference),
        };
        let binding = binding.map(|binding| {
            (
                binding.unit(),
                binding.range().start(),
                binding.range().end(),
            )
        });
        Self { identity, binding }
    }
}

fn target_index(ordinal: usize) -> Option<u32> {
    let ordinal = u32::try_from(ordinal).ok()?;
    (ordinal < PROBE_TARGET).then_some(ordinal)
}

impl Occurrences {
    pub(super) fn capture(
        groups: [&[StaticOccurrence]; 4],
        unit: &SourceUnitId,
        digest: &FileKey,
        probes: &[Arc<GraphRead>],
    ) -> Option<Self> {
        let mut ordinals = Self::positive_ordinals(probes)?;
        let mut targets = Vec::new();
        let mut rows = std::array::from_fn(|_| Vec::new().into_boxed_slice());
        for (selected, group) in rows.iter_mut().zip(groups) {
            let mut held = Vec::with_capacity(group.len());
            for occurrence in group {
                if occurrence.binding.unit() != unit || &occurrence.source_identity != digest {
                    return None;
                }
                let ordinal = target_index(targets.len())?;
                let key = TargetKey::new(&occurrence.target, occurrence.target_binding.as_ref());
                let target = *ordinals.entry(key).or_insert_with(|| {
                    targets.push(Target {
                        identity: occurrence.target.clone(),
                        binding: occurrence.target_binding.clone(),
                    });
                    ordinal
                });
                held.push(Occurrence::packed(occurrence, target));
            }
            *selected = held.into_boxed_slice();
        }
        Some(Self {
            rows,
            targets: targets.into_boxed_slice(),
        })
    }

    fn positive_ordinals(probes: &[Arc<GraphRead>]) -> Option<BTreeMap<TargetKey<'_>, u32>> {
        let mut ordinals = BTreeMap::new();
        for (ordinal, probe) in probes.iter().enumerate() {
            if let Some((identity, binding)) = &probe.expected {
                // Different provider declarations can resolve to the same target.
                // Keep its first witness in the stable, ordered probe list.
                ordinals
                    .entry(TargetKey::new(identity, Some(binding)))
                    .or_insert(target_index(ordinal)? | PROBE_TARGET);
            }
        }
        Some(ordinals)
    }

    pub(super) fn primary_len(&self) -> usize {
        self.rows[0].len()
    }

    pub(super) fn tail_probes(&self, count: usize) -> Vec<bool> {
        let mut kept = vec![false; count];
        for row in self.rows[1..]
            .iter()
            .flatten()
            .filter(|row| row.target & PROBE_TARGET != 0)
        {
            kept[(row.target & !PROBE_TARGET) as usize] = true;
        }
        kept
    }

    pub(super) fn remap_tail_probes(&mut self, translated: &[usize]) {
        for row in self.rows[1..]
            .iter_mut()
            .flatten()
            .filter(|row| row.target & PROBE_TARGET != 0)
        {
            let old = (row.target & !PROBE_TARGET) as usize;
            let current = target_index(translated[old]).expect("bounded normalized targets");
            row.target = PROBE_TARGET | current;
        }
    }

    /// Drops the packed copy of the group's rows, retaining target ordinals for the codec.
    pub(super) fn omit_primary(&mut self) -> usize {
        let rows = std::mem::take(&mut self.rows[0]);
        std::mem::size_of_val(rows.as_ref())
    }

    /// Recreates portable group 0 using the same positive probes and private targets.
    pub(super) fn repack_primary(
        &mut self,
        rows: &[StaticOccurrence],
        unit: &SourceUnitId,
        digest: &FileKey,
        probes: &[Arc<GraphRead>],
    ) -> Option<()> {
        let mut ordinals = Self::positive_ordinals(probes)?;
        for (ordinal, target) in self.targets.iter().enumerate() {
            ordinals
                .entry(TargetKey::new(&target.identity, target.binding.as_ref()))
                .or_insert(target_index(ordinal)?);
        }
        self.rows[0] = rows
            .iter()
            .map(|row| {
                if row.binding.unit() != unit || &row.source_identity != digest {
                    return None;
                }
                let key = TargetKey::new(&row.target, row.target_binding.as_ref());
                Some(Occurrence::packed(row, *ordinals.get(&key)?))
            })
            .collect::<Option<Box<_>>>()?;
        Some(())
    }

    pub(super) fn append(
        &self,
        unit: &SourceUnitId,
        digest: &FileKey,
        probes: &[Arc<GraphRead>],
        output: [Option<&mut Vec<StaticOccurrence>>; 4],
    ) {
        for (rows, output) in self.rows.iter().zip(output) {
            let Some(output) = output else {
                continue;
            };
            output.extend(rows.iter().map(|row| {
                // Capture and restore both check the ordinal against these immutable inputs.
                let (identity, binding) = self
                    .target(row.target, probes)
                    .expect("retained occurrence has a target");
                StaticOccurrence {
                    binding: DeclarationBinding::new(unit.clone(), row.source),
                    target: identity.clone(),
                    target_binding: binding.cloned(),
                    source_identity: digest.clone(),
                    callee_range: row.callee,
                    role: row.role,
                    edge_from: row.edge_from.clone(),
                    edge_kind: row.edge_kind,
                }
            }));
        }
    }

    fn target<'a>(
        &'a self,
        ordinal: u32,
        probes: &'a [Arc<GraphRead>],
    ) -> Option<(&'a NormalizedTarget, Option<&'a DeclarationBinding>)> {
        let position = (ordinal & !PROBE_TARGET) as usize;
        if ordinal & PROBE_TARGET == 0 {
            let target = self.targets.get(position)?;
            Some((&target.identity, target.binding.as_ref()))
        } else {
            let (identity, binding) = probes.get(position)?.expected.as_ref()?;
            Some((identity, Some(binding)))
        }
    }

    #[cfg(test)]
    pub(super) fn references_probe_target(&self) -> bool {
        self.rows
            .iter()
            .flatten()
            .any(|row| row.target & PROBE_TARGET != 0)
    }

    pub(super) fn valid(&self, source: &str, probes: &[Arc<GraphRead>]) -> bool {
        self.rows.iter().flatten().all(|row| {
            self.target(row.target, probes).is_some()
                && super::codec::valid_range(source, row.source.start(), row.source.end())
                && super::codec::valid_range(source, row.callee.start, row.callee.end)
        })
    }

    pub(super) fn retained_size<T: GetSizeTracker>(&self, mut tracker: T) -> (usize, T) {
        let mut bytes = std::mem::size_of_val(self.targets.as_ref());
        for target in &self.targets {
            let (identity, next) = target.identity.get_heap_size_with_tracker(tracker);
            let (binding, next) = target.binding.get_heap_size_with_tracker(next);
            bytes = bytes.saturating_add(identity).saturating_add(binding);
            tracker = next;
        }
        for group in &self.rows {
            bytes = bytes.saturating_add(std::mem::size_of_val(group.as_ref()));
            for row in group {
                let (from, next) = row.edge_from.get_heap_size_with_tracker(tracker);
                bytes = bytes.saturating_add(from);
                tracker = next;
            }
        }
        (bytes, tracker)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rift_core::{
        ContributionReference, DeclarationBinding, FileKey, ProjectPath, ProviderId,
        ProviderSymbolId, ReferenceRole, SourceRange, SourceUnitId,
    };
    use rift_protocol::identity::SymbolAddress;
    use rift_provider::NormalizedTarget;
    use rift_syntax::ByteRange;

    use super::{GraphRead, Occurrences, PROBE_TARGET, StaticOccurrence};

    #[test]
    fn positive_probe_ordinals_preserve_private_and_duplicate_targets() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::positive_probe_ordinals_preserve_private_and_duplicate_targets"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let path = ProjectPath::new("entry.ts").expect("project path");
        let unit = SourceUnitId::for_project(&path).expect("project unit");
        let source = "abc";
        let digest = fixture_file_key_1.clone();
        let source_range = SourceRange::new(0, 1).expect("source range");
        let identity = NormalizedTarget::Symbol(
            SymbolAddress::parse("rift://symbol/typescript/entry.ts#leaf").expect("symbol FQDN"),
        );
        let binding = DeclarationBinding::new(unit.clone(), source_range);
        let other = DeclarationBinding::new(
            unit.clone(),
            SourceRange::new(1, 2).expect("other source range"),
        );
        let probe = |key, expected| {
            Arc::new(GraphRead {
                reference: ContributionReference::new(
                    ProviderId::new("syntax").expect("provider"),
                    ProviderSymbolId::new(key).expect("provider id"),
                ),
                expected,
                follows: false,
            })
        };
        let probes = [
            probe("first", Some((identity.clone(), binding.clone()))),
            probe("second", Some((identity.clone(), binding.clone()))),
            probe("unknown", None),
        ];
        let expected =
            [Some(binding.clone()), Some(other), None, Some(binding)].map(|target_binding| {
                StaticOccurrence {
                    binding: DeclarationBinding::new(unit.clone(), source_range),
                    target: identity.clone(),
                    target_binding,
                    source_identity: digest.clone(),
                    callee_range: ByteRange { start: 0, end: 1 },
                    role: ReferenceRole::Call,
                    edge_from: None,
                    edge_kind: None,
                }
            });
        let mut rows = Occurrences::capture([&expected, &[], &[], &[]], &unit, &digest, &probes)
            .expect("occurrences with mixed targets");
        assert_eq!(rows.targets.len(), 2);
        assert_eq!(rows.rows[0][0].target, PROBE_TARGET);
        assert_eq!(rows.rows[0][3].target, PROBE_TARGET);

        let encoded = serde_json::to_vec(&rows).expect("encode tagged ordinals");
        assert_eq!(
            rows.omit_primary(),
            expected.len() * std::mem::size_of::<super::Occurrence>()
        );
        assert_eq!(rows.primary_len(), 0);
        rows.repack_primary(&expected, &unit, &digest, &probes)
            .expect("portable primary");
        assert_eq!(
            encoded,
            serde_json::to_vec(&rows).expect("encode repacked rows")
        );
        let mut decoded: Occurrences =
            serde_json::from_slice(&encoded).expect("read tagged ordinals");
        assert!(decoded.valid(source, &probes));
        let [mut restored, mut literals, mut lexical, mut union] =
            std::array::from_fn(|_| Vec::new());
        decoded.append(
            &unit,
            &digest,
            &probes,
            [
                Some(&mut restored),
                Some(&mut literals),
                Some(&mut lexical),
                Some(&mut union),
            ],
        );
        assert_eq!(format!("{restored:?}"), format!("{expected:?}"));
        for invalid in [PROBE_TARGET | 2, PROBE_TARGET | 3, 2] {
            decoded.rows[0][0].target = invalid;
            assert!(!decoded.valid(source, &probes));
        }

        let probes = [
            Arc::clone(&probes[0]),
            Arc::clone(&probes[1]),
            probe(
                "tail",
                Some((
                    identity,
                    expected[1].target_binding.clone().expect("tail binding"),
                )),
            ),
        ];
        assert_tail_remapping(&expected, &unit, &digest, &probes);
    }

    fn assert_tail_remapping(
        expected: &[StaticOccurrence],
        unit: &SourceUnitId,
        digest: &FileKey,
        probes: &[Arc<GraphRead>],
    ) {
        let supplemental = std::slice::from_ref(&expected[1]);
        let mut mixed =
            Occurrences::capture([expected, supplemental, &[], &[]], unit, digest, probes)
                .expect("tail target");
        let original = serde_json::to_vec(&mixed).expect("original probe order");
        assert_eq!(mixed.tail_probes(probes.len()), [false, false, true]);
        let _ = mixed.omit_primary();
        mixed.remap_tail_probes(&[0, 1, 1]);
        assert_eq!(mixed.rows[1][0].target, PROBE_TARGET | 1);
        mixed.remap_tail_probes(&[0, 2]);
        mixed
            .repack_primary(expected, unit, digest, probes)
            .expect("portable probe order");
        assert_eq!(
            serde_json::to_vec(&mixed).expect("rehydrated probe order"),
            original
        );
    }
}
