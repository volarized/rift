//! Shares complete adjacency lists across revisions after comparing each unit's admitted inputs.
//!
//! The sort key contains the physical occurrence unit. Distinct units cannot tie or
//! suppress each other when all rows fit. Within a unit, each batch first deduplicates
//! adjacent equal edges, then excludes every ordering key held by an earlier batch.
//! An exhausted global edge cap still goes through ordered whole-graph admission.

mod chunks;
use chunks::{ChunkObserver, Receipts};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::{
    Adjacency, DefinitionCursor, DefinitionSpans, Edge, EdgeStore, FileModuleReference,
    STATIC_BATCHES, StaticBatch, TargetEvidence, edge_order, role_kind,
};
use crate::static_resolution::{ExternalOccurrence, StaticOccurrence};
use get_size2::{GetSize as _, GetSizeTracker};
use rift_core::{DeclarationBinding, ReferenceRole, SourceRange, SourceUnitId};
use rift_protocol::identity::SymbolAddress;
use rift_protocol::read::EdgeDerivation;
use rift_protocol::read::EdgeKind;
use rift_protocol::revision::Revision;
use rift_provider::NormalizedTarget;
use rift_syntax::ByteRange;

/// Upper bound on retained candidate rows before adjacency deduplication.
const INPUT_BYTES_MAX: usize = 128 * 1024 * 1024;
// Every retained candidate can own one shared target value.
const CANDIDATE_BYTES: usize = std::mem::size_of::<Candidate>()
    + std::mem::size_of::<TargetEvidence>()
    + 2 * std::mem::size_of::<usize>();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Attributes {
    kind: EdgeKind,
    // Keep the presence bit beside the other edge flags. An Option<ByteRange>
    // would require a separately aligned discriminant in every retained candidate.
    callee: ByteRange,
    derivation: EdgeDerivation,
    graph: bool,
    mode: FileModuleReference,
    has_callee: bool,
}

impl Attributes {
    fn new(
        kind: EdgeKind,
        callee: Option<ByteRange>,
        derivation: EdgeDerivation,
        graph: bool,
        mode: FileModuleReference,
    ) -> Self {
        Self {
            kind,
            callee: callee.unwrap_or(ByteRange { start: 0, end: 0 }),
            derivation,
            graph,
            mode,
            has_callee: callee.is_some(),
        }
    }

    fn edge(
        self,
        from: &SymbolAddress,
        to: &SymbolAddress,
        occurrence: DeclarationBinding,
        target: Option<Arc<TargetEvidence>>,
    ) -> Edge {
        Edge {
            from: from.clone(),
            to: to.clone(),
            occurrence,
            target,
            kind: self.kind,
            static_callee: self.has_callee.then_some(self.callee),
            derivation: self.derivation,
            from_graph: self.graph,
            file_module_reference: self.mode,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct View<'a> {
    pub(super) from: &'a SymbolAddress,
    to: &'a SymbolAddress,
    binding: &'a DeclarationBinding,
    target_source: Option<&'a DeclarationBinding>,
    target_revision: Option<&'a Revision>,
    target_owner: Option<&'a rift_protocol::identity::SymbolNamespace>,
    attributes: Attributes,
}

impl<'a> View<'a> {
    fn graph(edge: &'a Edge) -> Self {
        Self {
            from: &edge.from,
            to: &edge.to,
            binding: &edge.occurrence,
            target_source: edge.target_source(),
            target_revision: edge.target_revision(),
            target_owner: edge
                .target
                .as_ref()
                .and_then(|target| target.owner.as_ref()),
            attributes: Attributes::new(
                edge.kind,
                edge.static_callee,
                edge.derivation,
                edge.from_graph,
                edge.file_module_reference,
            ),
        }
    }

    pub(super) fn occurrence(
        occurrence: &'a StaticOccurrence,
        definitions: &mut DefinitionCursor<'a>,
        spans: &'a DefinitionSpans,
        modules: &'a BTreeMap<SourceUnitId, SymbolAddress>,
        mode: FileModuleReference,
    ) -> Option<Self> {
        if occurrence.edge_kind.is_some() && occurrence.edge_from.is_none() {
            return None;
        }
        let NormalizedTarget::Symbol(to) = &occurrence.target else {
            return None;
        };
        Some(Self {
            from: occurrence
                .edge_from
                .as_ref()
                .or_else(|| definitions.resolve(spans, modules, &occurrence.binding))?,
            to,
            binding: &occurrence.binding,
            target_source: occurrence.target_binding.as_ref(),
            target_revision: None,
            target_owner: None,
            attributes: Attributes::new(
                occurrence
                    .edge_kind
                    .unwrap_or_else(|| role_kind(occurrence.role)),
                (occurrence.role == ReferenceRole::Call).then_some(occurrence.callee_range),
                if occurrence.edge_kind.is_some() {
                    EdgeDerivation::Syntax
                } else {
                    EdgeDerivation::Resolution
                },
                false,
                mode,
            ),
        })
    }

    pub(super) fn external(
        occurrence: &'a ExternalOccurrence,
        definitions: &mut DefinitionCursor<'a>,
        spans: &'a DefinitionSpans,
        modules: &'a BTreeMap<SourceUnitId, SymbolAddress>,
    ) -> Option<Self> {
        Some(Self {
            from: occurrence
                .edge_from
                .as_ref()
                .or_else(|| definitions.resolve(spans, modules, &occurrence.binding))?,
            to: &occurrence.target,
            binding: &occurrence.binding,
            target_source: occurrence.target_binding.as_ref(),
            target_revision: occurrence.target_revision.as_ref(),
            target_owner: Some(&occurrence.target_owner),
            attributes: Attributes::new(
                occurrence
                    .edge_kind
                    .unwrap_or_else(|| role_kind(occurrence.role)),
                (occurrence.role == ReferenceRole::Call).then_some(occurrence.callee_range),
                if occurrence.declared {
                    EdgeDerivation::Resolution
                } else {
                    EdgeDerivation::Syntax
                },
                false,
                FileModuleReference::None,
            ),
        })
    }

    pub(super) fn owned(self) -> Edge {
        self.attributes.edge(
            self.from,
            self.to,
            self.binding.clone(),
            TargetEvidence::new(self.target_source, self.target_revision, self.target_owner),
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Candidate {
    lane: u8,
    from: SymbolAddress,
    to: SymbolAddress,
    range: SourceRange,
    target: Option<Arc<TargetEvidence>>,
    attributes: Attributes,
}

impl Candidate {
    fn matches(&self, lane: u8, view: View<'_>) -> bool {
        self.lane == lane
            && &self.from == view.from
            && &self.to == view.to
            && self.range == view.binding.range()
            && self
                .target
                .as_ref()
                .and_then(|target| target.contribution.as_ref())
                == view.target_source
            && self
                .target
                .as_ref()
                .and_then(|target| target.revision.as_deref())
                == view.target_revision
            && self
                .target
                .as_ref()
                .and_then(|target| target.owner.as_ref())
                == view.target_owner
            && self.attributes == view.attributes
    }

    fn key(
        &self,
    ) -> (
        &SymbolAddress,
        &SymbolAddress,
        EdgeKind,
        SourceRange,
        Option<&Revision>,
        Option<&rift_protocol::identity::SymbolNamespace>,
    ) {
        (
            &self.from,
            &self.to,
            self.attributes.kind,
            self.range,
            self.target
                .as_ref()
                .and_then(|target| target.revision.as_deref()),
            self.target
                .as_ref()
                .and_then(|target| target.owner.as_ref()),
        )
    }

    fn edge(&self, unit: &SourceUnitId, evidence: &Self) -> Edge {
        self.attributes.edge(
            &self.from,
            &self.to,
            DeclarationBinding::new(unit.clone(), self.range),
            evidence.target.clone(),
        )
    }
}

#[derive(Debug)]
struct Unit {
    inputs: Box<[Candidate]>,
    from: Vec<SymbolAddress>,
    to: Vec<SymbolAddress>,
    static_count: usize,
}

#[derive(Debug)]
pub(super) struct Snapshot {
    units: BTreeMap<SourceUnitId, Arc<Unit>>,
    receipts: Receipts,
    outgoing: Adjacency,
    incoming: Adjacency,
    has_static: bool,
}

/// A matching prefix borrows the prior unit until a different or additional row appears.
struct Cursor<'a> {
    prior: Option<&'a Arc<Unit>>,
    read: usize,
    changed: Option<Vec<Candidate>>,
}

impl Cursor<'_> {
    fn observe(&mut self, lane: u8, row: View<'_>) {
        if self.changed.is_none()
            && self
                .prior
                .and_then(|prior| prior.inputs.get(self.read))
                .is_some_and(|prior| prior.matches(lane, row))
        {
            self.read += 1;
            return;
        }
        self.changed
            .get_or_insert_with(|| {
                self.prior
                    .map_or_else(Vec::new, |prior| prior.inputs[..self.read].to_vec())
            })
            .push(Candidate {
                lane,
                from: row.from.clone(),
                to: row.to.clone(),
                range: row.binding.range(),
                target: TargetEvidence::new(
                    row.target_source,
                    row.target_revision,
                    row.target_owner,
                ),
                attributes: row.attributes,
            });
        self.read += 1;
    }
}

#[derive(Default)]
struct Changes {
    units: BTreeSet<SourceUnitId>,
    outgoing: BTreeMap<SymbolAddress, Vec<Edge>>,
    incoming: BTreeMap<SymbolAddress, Vec<Edge>>,
}

impl Changes {
    fn remove(&mut self, unit: &SourceUnitId, prior: Option<&Unit>) {
        self.units.insert(unit.clone());
        if let Some(prior) = prior {
            for from in &prior.from {
                self.outgoing.entry(from.clone()).or_default();
            }
            for to in &prior.to {
                self.incoming.entry(to.clone()).or_default();
            }
        }
    }

    fn insert(&mut self, unit: &SourceUnitId, inputs: Vec<Candidate>) -> Arc<Unit> {
        let mut from = BTreeSet::new();
        let mut to = BTreeSet::new();
        let mut sites = BTreeMap::new();
        for row in &inputs {
            let (_, evidence): &mut (u8, &Candidate) =
                sites.entry(row.key()).or_insert((row.lane, row));
            if evidence
                .target
                .as_ref()
                .is_none_or(|target| target.contribution.is_none())
                && row
                    .target
                    .as_ref()
                    .is_some_and(|target| target.contribution.is_some())
            {
                *evidence = row;
            }
        }
        let mut static_count = 0;
        for group in inputs.chunk_by(|left, right| left.lane == right.lane) {
            let mut accepted = group.iter().collect::<Vec<_>>();
            accepted.sort_by(|left, right| left.key().cmp(&right.key()));
            if group[0].lane != 0 {
                accepted.dedup();
                accepted.retain(|row| sites[&row.key()].0 == row.lane);
                static_count += accepted.len();
            }
            for row in accepted {
                from.insert(&row.from);
                to.insert(&row.to);
                let edge = row.edge(unit, sites[&row.key()].1);
                self.outgoing
                    .entry(row.from.clone())
                    .or_default()
                    .push(edge.clone());
                self.incoming.entry(row.to.clone()).or_default().push(edge);
            }
        }
        let from = from.into_iter().cloned().collect();
        let to = to.into_iter().cloned().collect();
        Arc::new(Unit {
            inputs: inputs.into_boxed_slice(),
            from,
            to,
            static_count,
        })
    }
}

fn update(
    prior: Option<&Adjacency>,
    patches: BTreeMap<SymbolAddress, Vec<Edge>>,
    changed: &BTreeSet<SourceUnitId>,
    deduplicate: bool,
) -> Adjacency {
    if patches.is_empty() {
        return prior.cloned().unwrap_or_default();
    }
    let mut next = prior.map_or_else(BTreeMap::new, |prior| prior.as_ref().clone());
    for (key, mut rows) in patches {
        if let Some(previous) = next.get(&key) {
            rows.extend(
                previous
                    .iter()
                    .filter(|row| !changed.contains(row.occurrence.unit()))
                    .cloned(),
            );
        }
        if rows.is_empty() {
            next.remove(&key);
        } else {
            rows.sort_by(edge_order);
            if deduplicate {
                rows.dedup();
            }
            next.insert(key, Arc::new(rows));
        }
    }
    Arc::new(next)
}

fn collect<'a, 'p>(
    store: &'a EdgeStore,
    spans: &'a DefinitionSpans,
    batches: &[StaticBatch<'a>; STATIC_BATCHES],
    previous: Option<&'p Snapshot>,
    receipts: &mut Receipts,
) -> BTreeMap<&'a SourceUnitId, Cursor<'p>> {
    let mut current = BTreeMap::new();
    let empty = |unit: &SourceUnitId| Cursor {
        prior: previous.and_then(|prior| prior.units.get(unit)),
        read: 0,
        changed: None,
    };
    for edges in store.outgoing.values() {
        for group in edges.chunk_by(|l, r| l.occurrence.unit() == r.occurrence.unit()) {
            let unit = group[0].occurrence.unit();
            let cursor = current.entry(unit).or_insert_with(|| empty(unit));
            for edge in group {
                cursor.observe(0, View::graph(edge));
            }
        }
    }
    for (lane, batch) in (1u8..).zip(batches) {
        let mut definitions = DefinitionCursor::default();
        let mut observer = ChunkObserver {
            definitions: &mut definitions,
            spans,
            modules: &store.edge_modules,
            mode: batch.mode,
            lane,
            previous: previous.map(|held| &held.receipts),
            next: receipts,
        };
        for (owner, slice) in batch.internal.parts() {
            if let Some(owner) = owner {
                let unit = slice[0].binding.unit();
                let cursor = current.entry(unit).or_insert_with(|| empty(unit));
                if observer.carry(owner, cursor) {
                    continue;
                }
            }
            for group in slice.chunk_by(|l, r| l.binding.unit() == r.binding.unit()) {
                let unit = group[0].binding.unit();
                let cursor = current.entry(unit).or_insert_with(|| empty(unit));
                observer.observe(owner.filter(|_| group.len() == slice.len()), group, cursor);
            }
        }
        for group in batch
            .external
            .chunk_by(|l, r| l.binding.unit() == r.binding.unit())
        {
            let unit = group[0].binding.unit();
            let cursor = current.entry(unit).or_insert_with(|| empty(unit));
            for row in group {
                if let Some(view) =
                    View::external(row, &mut definitions, spans, &store.edge_modules)
                {
                    cursor.observe(lane, view);
                }
            }
        }
    }
    current
}

fn uncapped_row_count(
    store: &EdgeStore,
    batches: &[StaticBatch<'_>; STATIC_BATCHES],
    edges_max: usize,
    previous: Option<&Snapshot>,
) -> Option<usize> {
    let graph_rows = store
        .outgoing
        .values()
        .try_fold(0usize, |sum, edges| sum.checked_add(edges.len()))?;
    let count = batches.iter().try_fold(graph_rows, |sum, batch| {
        sum.checked_add(batch.internal.len())?
            .checked_add(batch.external.len())
    })?;
    let refused = if store.dropped_edges != 0 || count > edges_max {
        Some("edge_cap")
    } else if !candidate_material_fits(
        graph_rows,
        count,
        batches,
        previous.map(|prior| &prior.receipts),
    ) {
        Some("input_bytes")
    } else {
        None
    };
    if let Some(outcome) = refused {
        rift_tracing::info!(
            component = "analysis",
            operation = "analysis.incremental_adjacency",
            outcome,
            raw_rows = count,
            edges_max,
            "Used complete edge admission"
        );
        return None;
    }
    Some(count)
}

fn candidate_material_fits(
    graph_rows: usize,
    raw_rows: usize,
    batches: &[StaticBatch<'_>],
    receipts: Option<&Receipts>,
) -> bool {
    let maximum = INPUT_BYTES_MAX / CANDIDATE_BYTES;
    if raw_rows <= maximum {
        return true;
    }
    // A reference without a resolved symbol, or a syntax edge without an authored
    // source, cannot enter the retained table. Other candidates may still be refused
    // when they have no enclosing definition, so their count is a safe upper bound.
    let possible = batches.iter().fold(graph_rows, |total, batch| {
        total.saturating_add(batch.external.len()).saturating_add(
            batch
                .internal
                .parts()
                .map(|(owner, rows)| {
                    owner
                        .and_then(|owner| receipts?.eligible(owner))
                        .unwrap_or_else(|| rows.iter().filter(|row| chunks::eligible(row)).count())
                })
                .sum::<usize>(),
        )
    });
    rift_tracing::info!(
        component = "analysis",
        operation = "analysis.incremental_adjacency_capacity",
        raw_rows,
        possible,
        maximum,
        "Counted candidates eligible for retention"
    );
    possible <= maximum
}

pub(super) fn build(
    store: &mut EdgeStore,
    spans: &DefinitionSpans,
    batches: &[StaticBatch<'_>; STATIC_BATCHES],
    edges_max: usize,
    previous: Option<&Snapshot>,
) -> Option<Arc<Snapshot>> {
    let count = uncapped_row_count(store, batches, edges_max, previous)?;
    let mut next = BTreeMap::new();
    let mut changes = Changes::default();
    let mut retained = 0usize;
    let mut static_count = 0usize;
    let mut receipts = Receipts::default();
    for (unit, cursor) in collect(store, spans, batches, previous, &mut receipts) {
        if cursor.read == 0 {
            continue;
        }
        let value = if let Some(prior) = cursor
            .prior
            .filter(|prior| cursor.changed.is_none() && prior.inputs.len() == cursor.read)
        {
            retained += 1;
            Arc::clone(prior)
        } else {
            changes.remove(unit, cursor.prior.map(AsRef::as_ref));
            let inputs = cursor.changed.unwrap_or_else(|| {
                cursor
                    .prior
                    .map_or_else(Vec::new, |prior| prior.inputs[..cursor.read].to_vec())
            });
            changes.insert(unit, inputs)
        };
        static_count += value.static_count;
        next.insert(unit.clone(), value);
    }
    if let Some(prior) = previous {
        // The stock builder also deduplicates graph-only buckets when at least one
        // static edge is accepted anywhere. A transition can affect unchanged units.
        if prior.has_static != (static_count != 0) {
            rift_tracing::info!(
                component = "analysis",
                operation = "analysis.incremental_adjacency",
                outcome = "static_dedup",
                "Changed global graph-edge deduplication"
            );
            return None;
        }
        for (unit, old) in &prior.units {
            if !next.contains_key(unit) {
                changes.remove(unit, Some(old));
            }
        }
    }
    let has_static = static_count != 0;
    let outgoing = update(
        previous.map(|p| &p.outgoing),
        changes.outgoing,
        &changes.units,
        has_static,
    );
    let incoming = update(
        previous.map(|p| &p.incoming),
        changes.incoming,
        &changes.units,
        has_static,
    );
    rift_tracing::info!(
        component = "analysis",
        operation = "analysis.incremental_adjacency",
        units = next.len(),
        retained_units = retained,
        carried_static_rows = receipts.carried,
        dirty_units = changes.units.len(),
        raw_rows = count,
        "Published captured edge adjacency"
    );
    store.outgoing = Arc::clone(&outgoing);
    store.incoming = Arc::clone(&incoming);
    Some(Arc::new(Snapshot {
        units: next,
        receipts,
        outgoing,
        incoming,
        has_static,
    }))
}

pub(super) fn retained_adjacency<T: GetSizeTracker>(value: &Adjacency, tracker: T) -> (usize, T) {
    rift_protocol::retained_arc_material(value, tracker, |map, tracker| {
        rift_protocol::retained_map_material(map, tracker, |rows, tracker| {
            rift_protocol::retained_arc_material(
                rows,
                tracker,
                rift_protocol::retained_vector_material,
            )
        })
    })
}

impl Snapshot {
    #[cfg(test)]
    pub(super) fn carried_static_rows(&self) -> usize {
        self.receipts.carried
    }
    pub(super) fn retained<T: GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (out, tracker) = retained_adjacency(&self.outgoing, tracker);
        let (incoming, tracker) = retained_adjacency(&self.incoming, tracker);
        let (units, tracker) =
            rift_protocol::retained_map_material(&self.units, tracker, |unit, tracker| {
                rift_protocol::retained_arc_material(unit, tracker, |unit, tracker| {
                    let (from, tracker) =
                        rift_protocol::retained_vector_material(&unit.from, tracker);
                    let (to, tracker) = rift_protocol::retained_vector_material(&unit.to, tracker);
                    let (rows, tracker) = rift_protocol::retained_sequence_material(
                        unit.inputs.iter(),
                        unit.inputs
                            .len()
                            .saturating_mul(std::mem::size_of::<Candidate>()),
                        tracker,
                        |row, tracker| {
                            let (from, tracker) = row.from.get_heap_size_with_tracker(tracker);
                            let (to, tracker) = row.to.get_heap_size_with_tracker(tracker);
                            (from.saturating_add(to), tracker)
                        },
                    );
                    (from.saturating_add(to).saturating_add(rows), tracker)
                })
            });
        let (chunks, tracker) = self.receipts.retained(tracker);
        (
            units
                .saturating_add(out)
                .saturating_add(incoming)
                .saturating_add(chunks),
            tracker,
        )
    }
}

#[cfg(test)]
mod tests {
    use rift_core::{
        DeclarationBinding, FileDigest, ReferenceRole, SourcePath, SourceRange, SourceResolverId,
        SourceUnitId,
    };
    use rift_protocol::identity::SymbolAddress;
    use rift_protocol::read::EdgeKind;
    use rift_provider::NormalizedTarget;

    use super::{CANDIDATE_BYTES, INPUT_BYTES_MAX, candidate_material_fits};
    use crate::static_resolution::{StaticOccurrence, StaticResolution};

    fn callee() -> SymbolAddress {
        let identity = crate::PackageAnalyzer::symbol_address(
            &(rift_protocol::identity::SymbolNamespace::Local),
            &rift_core::Language {
                name: "rust".to_owned(),
                dialect: None,
            },
            &rift_protocol::identity::SymbolPath::declaration(
                vec!["fixture".to_owned()],
                vec!["callee".to_owned()],
            ),
        )
        .expect("canonical fixture identity");
        SymbolAddress::parse(identity.as_str()).expect("fixture symbol")
    }

    fn occurrence(start: u64, edge_kind: Option<EdgeKind>) -> StaticOccurrence {
        let unit = SourceUnitId::new(
            SourceResolverId::new("project").expect("fixture resolver"),
            SourcePath::new("src/lib.rs").expect("fixture path"),
        )
        .expect("fixture unit");
        StaticOccurrence {
            binding: DeclarationBinding::new(
                unit,
                SourceRange::new(start, start + 1).expect("fixture range"),
            ),
            target: NormalizedTarget::Symbol(callee()),
            target_binding: None,
            source_identity: FileDigest::of(b"capacity fixture"),
            callee_range: rift_syntax::ByteRange {
                start,
                end: start + 1,
            },
            role: ReferenceRole::Call,
            edge_from: None,
            edge_kind,
        }
    }

    /// Past the raw row bound, only the graph rows and the rows that can enter the
    /// retained table count: a syntax edge without an authored source cannot.
    #[test]
    fn candidates_past_the_raw_bound_count_only_rows_that_can_be_retained() {
        let mut resolution = StaticResolution {
            occurrences: vec![
                occurrence(1, None),
                occurrence(3, Some(EdgeKind::Extends)),
                occurrence(5, None),
            ]
            .into(),
            ..StaticResolution::default()
        };
        let batches = super::super::static_batches(&mut resolution);
        let maximum = INPUT_BYTES_MAX / CANDIDATE_BYTES;
        assert!(candidate_material_fits(maximum, maximum, &batches, None));
        assert!(candidate_material_fits(
            maximum - 2,
            maximum + 1,
            &batches,
            None
        ));
        assert!(!candidate_material_fits(
            maximum - 1,
            maximum + 1,
            &batches,
            None
        ));
    }
}
