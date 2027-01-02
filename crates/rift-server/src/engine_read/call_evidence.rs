//! Compares independent call observations over the captured source.

use rift_protocol::language::ShippedLanguage;
use std::collections::{BTreeMap, BTreeSet};

use rift_protocol::identity::SymbolAddress;
use rift_protocol::read::{EdgeKind, ReadWarning, SourceUnitSpan, TextRange, TraversalDirection};

use crate::ReadService;

use super::{CallCorroboration, CallDestination, CallProvider, GraphCalls};

/// The engine references one confirmation read for each callee, kept for the other callers
/// of the same read.
///
/// A callee's references answer the same for every caller, so callers that share a callee
/// read its references once instead of once each: the read is linear in callers and callees,
/// not in their product. A failed read is not kept, so the next caller asks again.
#[derive(Default)]
pub(super) struct TargetReferences {
    reports: BTreeMap<SymbolAddress, TargetReport>,
}

/// The parts of one callee's engine references that a confirmation reads.
struct TargetReport {
    positions: BTreeMap<CallKey, SourceUnitSpan>,
    edge_warnings: Vec<ReadWarning>,
}

impl TargetReferences {
    /// The callee's references, read from the engine only the first time a caller asks.
    async fn read(
        &mut self,
        reads: &ReadService,
        engines: &crate::EnginePool,
        target: &SymbolAddress,
        deadline: tokio::time::Instant,
    ) -> Option<&TargetReport> {
        if !self.reports.contains_key(target) {
            // This read contains only engine observations, never captured references.
            let report = Box::pin(super::engine_graph_references(
                reads, engines, target, false, deadline,
            ))
            .await
            .ok()?;
            let positions = report
                .occurrences
                .into_iter()
                .filter(|occurrence| occurrence.target == *target)
                .map(|occurrence| (call_key(&occurrence.source), occurrence.source))
                .collect();
            self.reports.insert(
                target.clone(),
                TargetReport {
                    positions,
                    edge_warnings: report.edge_warnings,
                },
            );
        }
        self.reports.get(target)
    }
}

/// Retains a concrete call when a separate engine operation confirms its callee token.
/// Original disagreements and incomplete provider coverage remain in the answer.
pub(super) async fn confirm_reference_sites(
    reads: &ReadService,
    engines: &crate::EnginePool,
    seed: &SymbolAddress,
    mut calls: GraphCalls,
    targets: &mut TargetReferences,
    deadline: tokio::time::Instant,
) -> GraphCalls {
    let mut pending = BTreeMap::<SymbolAddress, Vec<usize>>::new();
    for (position, record) in calls.corroboration.iter().enumerate() {
        if !record.agrees && record.provider == CallProvider::Engine {
            pending
                .entry(record.static_target.clone())
                .or_default()
                .push(position);
        }
    }
    if pending.is_empty() {
        return calls;
    }
    for (target, records) in pending {
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        let Ok(identity) = SymbolAddress::parse(target.as_str()) else {
            continue;
        };
        let Some(slot) = engines.engine_for(&identity.language()) else {
            continue;
        };
        let provider = slot.edge_provider();
        let Some(report) = targets.read(reads, engines, &target, deadline).await else {
            continue;
        };
        for warning in &report.edge_warnings {
            if !calls.edge_warnings.contains(warning) {
                calls.edge_warnings.push(warning.clone());
            }
        }
        let positions = &report.positions;
        for position in records {
            let record = &calls.corroboration[position];
            let Some(observed) = reference_witness(positions, record) else {
                continue;
            };
            let confirmed = CallCorroboration {
                authored: record.authored.clone(),
                callee: TextRange {
                    start: record.callee.start,
                    end: record.callee.end,
                },
                observed: observed.clone(),
                static_target: target.clone(),
                engine_target: CallDestination::Local(target.clone()),
                provider: CallProvider::EngineReferences,
                agrees: true,
            };
            calls.push_local(
                seed,
                target.clone(),
                vec![confirmed.authored.clone()],
                TraversalDirection::Out,
                provider,
            );
            calls.corroboration.push(confirmed);
        }
    }
    merge_call_neighbors(&mut calls.local);
    calls
}

fn reference_witness<'a>(
    positions: &'a BTreeMap<CallKey, SourceUnitSpan>,
    record: &CallCorroboration,
) -> Option<&'a SourceUnitSpan> {
    let start = (record.authored.unit.to_string(), record.callee.start, 0);
    let end = (
        record.authored.unit.to_string(),
        record.callee.end,
        u64::MAX,
    );
    positions
        .range(start..=end)
        .map(|(_, source)| source)
        .find(|source| {
            source.range.start < source.range.end && source.range.end <= record.callee.end
        })
}

/// The calls one captured static pass established for a selected declaration.
pub(super) struct CapturedCalls<'read> {
    reads: &'read ReadService,
    direction: TraversalDirection,
    edges: Vec<crate::read::CapturedEdge>,
    edge_complete: bool,
}

impl<'read> CapturedCalls<'read> {
    pub(super) fn read(
        reads: &'read ReadService,
        seed: &SymbolAddress,
        direction: TraversalDirection,
    ) -> Result<Self, rift_error::RiftError> {
        let edges = reads
            .edges_at(seed, direction)?
            .list()
            .into_iter()
            .filter(|edge| edge.kind() == EdgeKind::Calls && edge.static_callee().is_some())
            .cloned()
            .collect();
        let edge_complete = super::edge_declarations(reads, seed).is_ok_and(|declarations| {
            !declarations.is_empty()
                && declarations.iter().all(|declaration| {
                    let range =
                        (direction == TraversalDirection::Out).then_some(rift_syntax::ByteRange {
                            start: declaration.symbol.item_range.start,
                            end: declaration.symbol.item_range.end,
                        });
                    reads
                        .index()
                        .static_edge_calls_complete(declaration.file.path(), range)
                })
        });
        Ok(Self {
            reads,
            direction,
            edges,
            edge_complete,
        })
    }

    pub(super) const fn is_complete(&self) -> bool {
        self.edge_complete
    }

    pub(super) fn answer(self) -> Option<GraphCalls> {
        (self.edge_complete || !self.edges.is_empty()).then(|| {
            let complete = self.is_complete();
            self.combine(GraphCalls {
                complete,
                ..GraphCalls::default()
            })
        })
    }

    /// Keeps authored external paths beside definition-site answers. Local captured
    /// calls still require the caller's independent hierarchy or reference evidence.
    pub(super) fn combine_external(mut self, engine: GraphCalls) -> GraphCalls {
        self.edges
            .retain(|edge| edge.target_owner().is_some_and(|owner| !owner.is_local()));
        self.combine(engine)
    }

    pub(super) fn combine(self, mut engine: GraphCalls) -> GraphCalls {
        if self.edges.is_empty() {
            return engine;
        }
        let comparison = CallEvidence::new(&engine);
        let mut removed = BTreeSet::new();
        let mut local = BTreeMap::<SymbolAddress, Vec<SourceUnitSpan>>::new();
        for (neighbor, ranges) in std::mem::take(&mut engine.local) {
            local.entry(neighbor).or_default().extend(ranges);
        }
        // One call can mean several declarations. A language server that names one of them does
        // not refute the others.
        let captured = self
            .edges
            .iter()
            .filter(|_| self.direction == TraversalDirection::Out)
            .filter_map(|edge| {
                let target = SymbolAddress::parse(edge.to().as_str()).ok()?;
                Some((call_key(&call_span(edge)), target))
            })
            .collect::<BTreeSet<_>>();
        for edge in self.edges {
            let neighbor = match self.direction {
                TraversalDirection::In => edge.from(),
                TraversalDirection::Out => edge.to(),
            };
            let neighbor = SymbolAddress::parse(neighbor.as_str()).expect("canonical symbol FQDN");
            let span = call_span(&edge);
            let Some(callee) = edge.static_callee() else {
                continue;
            };
            // A static edge to a dependency or standard-library symbol names the spelled
            // public path. An engine that names a dependency declaration at the same call
            // supplies the defining identity. A Rust trait call can name the interface
            // at the site while the engine names the method in a local implementation.
            let external = edge.target_owner().is_some_and(|owner| !owner.is_local());
            if external
                && (comparison.at(&span, callee).any(|(_, destinations)| {
                    destinations.iter().any(|(_, destination)| {
                        matches!(destination, CallDestination::Dependency(_))
                    })
                }) || self.direction == TraversalDirection::Out
                    && comparison.local_at(&span, callee).is_some_and(|method| {
                        rust_trait_method(self.reads, &neighbor, method) == Some(true)
                    }))
            {
                engine.edges.push(edge.to_protocol());
                engine.local.push((neighbor, vec![span]));
                continue;
            }
            let conflict = comparison.corroborate(
                &span,
                callee,
                &neighbor,
                (&mut removed, &mut engine.corroboration),
                |destination| {
                    matches!(destination, CallDestination::Local(id) if id == &neighbor
                        || captured.contains(&(call_key(&span), id.clone()))
                        || self.direction == TraversalDirection::In
                            && caller_contains(self.reads, id, &neighbor, &span))
                },
            );
            if conflict {
                engine.complete = false;
                continue;
            }
            engine.edges.push(edge.to_protocol());
            engine.local.push((neighbor, vec![span]));
        }
        for (neighbor, mut ranges) in local {
            ranges.retain(|range| !removed.contains(&call_key(range)));
            if !ranges.is_empty() || comparison.unlocated.contains(&neighbor) {
                engine.local.push((neighbor, ranges));
            }
        }
        engine.packages.retain_mut(|(_, ranges)| {
            let unlocated = ranges.is_empty();
            ranges.retain(|range| !removed.contains(&call_key(range)));
            unlocated || !ranges.is_empty()
        });
        engine.edges.retain(|edge| {
            edge.provider == rift_protocol::read::EdgeProvider::Static
                || edge
                    .occurrence
                    .as_ref()
                    .is_none_or(|span| !removed.contains(&call_key(span)))
        });
        merge_call_neighbors(&mut engine.local);
        engine
    }
}

/// Whether a local Rust method implements the trait member named at a call site.
fn rust_trait_method(
    reads: &ReadService,
    target: &SymbolAddress,
    method: &SymbolAddress,
) -> Option<bool> {
    let identity = SymbolAddress::parse(method.as_str()).ok()?;
    if ShippedLanguage::of(&identity.language()) != Some(ShippedLanguage::Rust) {
        return None;
    }
    let target = SymbolAddress::parse(target.as_str()).ok()?;
    let target_path = target.path();
    let (trait_method, trait_membership) = target_path.declarations().split_last()?;
    let identity_path = identity.path();
    let (method_name, method_membership) = identity_path.declarations().split_last()?;
    if trait_membership.is_empty() || method_membership.is_empty() || trait_method != method_name {
        return None;
    }
    let trait_id = target
        .with_path(&target.path().parent()?)
        .ok()?
        .as_str()
        .to_owned();
    let owner = identity.with_path(&identity.path().parent()?).ok()?;
    let owner = SymbolAddress::parse(owner.as_str()).ok()?;
    let method = SymbolAddress::parse(method.as_str()).ok()?;
    let (declarations, total) = reads.index().symbols_by_identity_page(&method, 0, 1).ok()?;
    let [declaration] = declarations.as_slice() else {
        return None;
    };
    if total != 1 {
        return None;
    }
    let implementation = declaration
        .file
        .syntax()
        .static_facts()?
        .inherent_impls()
        .iter()
        .filter(|item| item.range.encloses(declaration.symbol.item_range))
        .min_by_key(|item| item.range.end - item.range.start)?;
    let unit =
        rift_core::SourceUnitId::parse(crate::read::file_id(declaration.file.path()).as_str())
            .ok()?;
    let edges = reads.edges_at(&owner, TraversalDirection::Out).ok()?;
    Some(edges.list().into_iter().any(|edge| {
        let location = edge.occurrence();
        edge.kind() == EdgeKind::Implements
            && edge.to().as_str() == trait_id
            && location.unit() == &unit
            && implementation.range.start <= location.range().start()
            && location.range().end() <= implementation.type_path.start
    }))
}

fn caller_contains(
    reads: &ReadService,
    engine: &SymbolAddress,
    authored: &SymbolAddress,
    occurrence: &SourceUnitSpan,
) -> bool {
    let declaration = |id: &SymbolAddress| {
        let id = SymbolAddress::parse(id.as_str()).ok()?;
        let (declarations, count) = reads.index().symbols_by_identity_page(&id, 0, 1).ok()?;
        let [declaration] = declarations.as_slice() else {
            return None;
        };
        (count == 1 && crate::read::file_id(declaration.file.path()) == occurrence.unit)
            .then_some(declaration.symbol.item_range)
    };
    let (Some(outer), Some(inner)) = (declaration(engine), declaration(authored)) else {
        return false;
    };
    // Incoming observations already name the same callee. An engine can group a
    // nested initializer with its enclosing callable. Keep the innermost caller.
    outer != inner
        && outer.encloses(inner)
        && inner.start <= occurrence.range.start
        && occurrence.range.end <= inner.end
}

type CallKey = (String, u64, u64);

fn call_key(span: &SourceUnitSpan) -> CallKey {
    (span.unit.to_string(), span.range.start, span.range.end)
}

fn call_span(edge: &crate::read::CapturedEdge) -> SourceUnitSpan {
    let binding = edge.occurrence();
    SourceUnitSpan {
        unit: binding.unit().address(),
        range: TextRange {
            start: binding.range().start(),
            end: binding.range().end(),
        },
    }
}

struct CallEvidence {
    locations: BTreeMap<CallKey, Vec<(CallProvider, CallDestination)>>,
    unlocated: BTreeSet<SymbolAddress>,
}

impl CallEvidence {
    fn new(engine: &GraphCalls) -> Self {
        let mut locations = BTreeMap::<_, Vec<_>>::new();
        let mut unlocated = BTreeSet::new();
        for (target, ranges) in &engine.local {
            if ranges.is_empty() {
                unlocated.insert(target.clone());
            }
            for range in ranges {
                locations
                    .entry(call_key(range))
                    .or_default()
                    .push((CallProvider::Engine, CallDestination::Local(target.clone())));
            }
        }
        for (target, ranges) in &engine.packages {
            for range in ranges {
                locations.entry(call_key(range)).or_default().push((
                    CallProvider::Engine,
                    CallDestination::Dependency(Box::new(target.clone())),
                ));
            }
        }
        Self {
            locations,
            unlocated,
        }
    }

    fn at(
        &self,
        span: &SourceUnitSpan,
        callee: rift_syntax::ByteRange,
    ) -> impl Iterator<Item = (&CallKey, &Vec<(CallProvider, CallDestination)>)> {
        let key = call_key(span);
        let name = self
            .locations
            .range(
                (span.unit.to_string(), callee.start, 0)
                    ..=(span.unit.to_string(), callee.end, u64::MAX),
            )
            .filter(move |((_, start, end), _)| start < end && *end <= callee.end);
        let full = self
            .locations
            .get_key_value(&key)
            .filter(move |((_, start, end), _)| *start < callee.start || *end > callee.end);
        name.chain(full)
    }

    fn local_at(
        &self,
        span: &SourceUnitSpan,
        callee: rift_syntax::ByteRange,
    ) -> Option<&SymbolAddress> {
        let mut observed = self.at(span, callee).flat_map(|(_, destinations)| {
            destinations
                .iter()
                .filter_map(|(_, destination)| match destination {
                    CallDestination::Local(id) => Some(id),
                    CallDestination::Dependency(_) => None,
                })
        });
        let first = observed.next()?;
        observed.all(|id| id == first).then_some(first)
    }

    fn corroborate(
        &self,
        span: &SourceUnitSpan,
        callee: rift_syntax::ByteRange,
        target: &SymbolAddress,
        (removed, records): (&mut BTreeSet<CallKey>, &mut Vec<CallCorroboration>),
        agrees_with: impl Fn(&CallDestination) -> bool,
    ) -> bool {
        let mut conflict = false;
        for (key, destinations) in self.at(span, callee) {
            removed.insert(key.clone());
            for (provider, destination) in destinations {
                let agrees = agrees_with(destination);
                conflict |= !agrees;
                records.push(CallCorroboration {
                    authored: span.clone(),
                    callee: TextRange {
                        start: callee.start,
                        end: callee.end,
                    },
                    observed: SourceUnitSpan {
                        unit: span.unit.clone(),
                        range: TextRange {
                            start: key.1,
                            end: key.2,
                        },
                    },
                    static_target: target.clone(),
                    engine_target: destination.clone(),
                    provider: *provider,
                    agrees,
                });
            }
        }
        conflict
    }
}

fn merge_call_neighbors(neighbors: &mut Vec<(SymbolAddress, Vec<SourceUnitSpan>)>) {
    let mut unique = BTreeMap::<_, Vec<_>>::new();
    for (neighbor, ranges) in std::mem::take(neighbors) {
        unique.entry(neighbor).or_default().extend(ranges);
    }
    for (neighbor, mut ranges) in unique {
        ranges.sort_by_key(call_key);
        ranges.dedup();
        neighbors.push((neighbor, ranges));
    }
}

#[cfg(test)]
mod tests {
    use rift_protocol::read::SymbolAddress;

    #[test]
    fn reference_witness_excludes_arguments_and_other_source_units() {
        let text = "leaf(argument)";
        let unit =
            rift_protocol::read::SourceAddress::parse("rift://source?namespace=local&path=lib.rs")
                .expect("source address");
        let span = |unit: rift_protocol::read::SourceAddress, start, end| super::SourceUnitSpan {
            unit,
            range: super::TextRange { start, end },
        };
        let target =
            SymbolAddress::parse("rift://symbol/rust/app#leaf").expect("canonical symbol FQDN");
        let record = super::CallCorroboration {
            authored: span(unit.clone(), 0, text.len() as u64),
            callee: super::TextRange { start: 0, end: 4 },
            observed: span(unit.clone(), 0, 4),
            static_target: target.clone(),
            engine_target: super::CallDestination::Local(target),
            provider: super::CallProvider::Engine,
            agrees: false,
        };
        for (source, expected) in [
            (span(unit.clone(), 0, 4), true),
            (span(unit.clone(), 5, text.len() as u64 - 1), false),
            (span(unit.clone(), 0, 5), false),
            (span(unit, 4, 4), false),
            (
                span(
                    rift_protocol::read::SourceAddress::parse(
                        "rift://source?namespace=local&path=other.rs",
                    )
                    .expect("source address"),
                    0,
                    4,
                ),
                false,
            ),
        ] {
            let positions = std::collections::BTreeMap::from([(super::call_key(&source), source)]);
            assert_eq!(
                super::reference_witness(&positions, &record).is_some(),
                expected
            );
        }
    }

    #[test]
    fn test_edge_static_calls_answer_populated_and_empty_adjacency() {
        let directory = tempfile::tempdir().expect("workspace");
        std::fs::write(
            directory.path().join("entry.mjs"),
            "export function root() { leaf(); }\nfunction leaf() {}\n",
        )
        .expect("source");
        let reads = super::ReadService::build(
            directory.path(),
            rift_index::WorkspaceIndexLimits::default(),
            &rift_core::SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            rift_protocol::configuration::HistoryConfiguration::default(),
        )
        .expect("captured workspace");
        for (name, direction, count) in [
            ("root", super::TraversalDirection::Out, 1),
            ("leaf", super::TraversalDirection::In, 1),
            ("leaf", super::TraversalDirection::Out, 0),
        ] {
            let seed =
                super::SymbolAddress::parse(&format!("rift://symbol/javascript/entry#{name}"))
                    .expect("identity");
            let answer = super::CapturedCalls::read(&reads, &seed, direction)
                .expect("captured calls")
                .answer()
                .expect("static answer");
            assert_eq!(answer.local.len(), count);
        }
    }

    #[test]
    fn test_edge_static_calls_track_unresolved_calls_by_direction() {
        let directory = tempfile::tempdir().expect("workspace");
        std::fs::write(directory.path().join("entry.mjs"), "export function root() { leaf(); }\nfunction leaf() {}\nfunction unknown(callback) { callback(); }\n").expect("source");
        let reads = super::ReadService::build(
            directory.path(),
            rift_index::WorkspaceIndexLimits::default(),
            &rift_core::SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            rift_protocol::configuration::HistoryConfiguration::default(),
        )
        .expect("captured workspace");
        let identity = |name| {
            super::SymbolAddress::parse(&format!("rift://symbol/javascript/entry#{name}"))
                .expect("identity")
        };
        let root =
            super::CapturedCalls::read(&reads, &identity("root"), super::TraversalDirection::Out)
                .expect("captured calls")
                .answer()
                .expect("captured call");
        assert_eq!(root.local.len(), 1);
        let incoming =
            super::CapturedCalls::read(&reads, &identity("leaf"), super::TraversalDirection::In)
                .expect("captured calls")
                .answer()
                .expect("captured caller");
        assert_eq!(incoming.local.len(), 1);
        assert!(
            super::CapturedCalls::read(
                &reads,
                &identity("unknown"),
                super::TraversalDirection::Out
            )
            .expect("captured calls")
            .answer()
            .is_none()
        );
    }

    #[test]
    fn test_edge_incoming_calls_span_javascript_and_typescript_sources() {
        let directory = tempfile::tempdir().expect("workspace");
        std::fs::write(
            directory.path().join("entry.mjs"),
            "export function root() { leaf(); }\nfunction leaf() {}\n",
        )
        .expect("source");
        std::fs::write(
            directory.path().join("unknown.tsx"),
            "export function unknown(callback: () => void) { callback(); }\n",
        )
        .expect("source");
        let reads = super::ReadService::build(
            directory.path(),
            rift_index::WorkspaceIndexLimits::default(),
            &rift_core::SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            rift_protocol::configuration::HistoryConfiguration::default(),
        )
        .expect("captured workspace");
        let leaf =
            super::SymbolAddress::parse("rift://symbol/javascript/entry#leaf").expect("identity");
        let answer = super::CapturedCalls::read(&reads, &leaf, super::TraversalDirection::In)
            .expect("captured calls")
            .answer()
            .expect("captured edge");
        assert_eq!(answer.local.len(), 1);
    }

    #[test]
    fn incoming_engine_group_preserves_the_authored_initializer_caller() {
        // A value initializer's call belongs to the callable that holds it; an arrow function
        // initializer is a callable of its own.
        for (source, static_owner) in [
            (
                "function callee() {}\nexport function outer() { const token = callee(); return token; }\nfunction other() {}\n",
                "#outer",
            ),
            (
                "function callee() {}\nexport function outer() { const token = () => callee(); return token; }\nfunction other() {}\n",
                "/token",
            ),
        ] {
            assert_initializer_caller(source, static_owner);
        }
    }

    /// The static caller of `callee()` ends with `static_owner`, and an engine caller agrees
    /// only when it names `outer`, the declaration that holds the initializer.
    fn assert_initializer_caller(source: &str, static_owner: &str) {
        use rift_protocol::read::{TextRange, TraversalDirection};

        let directory = tempfile::tempdir().expect("workspace");
        std::fs::write(directory.path().join("entry.mjs"), source).expect("source");
        let reads = super::ReadService::build(
            directory.path(),
            rift_index::WorkspaceIndexLimits::default(),
            &rift_core::SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            rift_protocol::configuration::HistoryConfiguration::default(),
        )
        .expect("captured workspace");
        let identity = |name| {
            super::SymbolAddress::parse(&format!("rift://symbol/javascript/entry#{name}"))
                .expect("canonical identity")
        };
        let callee = identity("callee");
        let outer =
            SymbolAddress::parse(identity("outer").as_str()).expect("canonical symbol FQDN");
        let other =
            SymbolAddress::parse(identity("other").as_str()).expect("canonical symbol FQDN");
        let start = u64::try_from(source.find("callee();").expect("call")).expect("byte position");
        let captured = super::CapturedCalls::read(&reads, &callee, TraversalDirection::In)
            .expect("captured calls");
        let [edge] = captured.edges.as_slice() else {
            panic!("expected one static call");
        };
        let initializer =
            SymbolAddress::parse(edge.from().as_str()).expect("canonical symbol FQDN");
        assert_eq!(initializer == outer, static_owner == "#outer");
        assert!(
            initializer.as_str().ends_with(static_owner),
            "{initializer:?}"
        );
        let observed = super::SourceUnitSpan {
            unit: edge.occurrence().unit().address(),
            range: TextRange {
                start,
                end: start + 6,
            },
        };
        for (engine_caller, agrees) in [(outer, true), (other, false)] {
            let calls = super::CapturedCalls::read(&reads, &callee, TraversalDirection::In)
                .expect("captured calls")
                .combine(super::GraphCalls {
                    local: vec![(engine_caller.clone(), vec![observed.clone()])],
                    complete: true,
                    ..super::GraphCalls::default()
                });
            assert_eq!(calls.complete, agrees);
            let [record] = calls.corroboration.as_slice() else {
                panic!("expected one corroboration record");
            };
            assert_eq!(
                record.engine_target,
                super::CallDestination::Local(engine_caller)
            );
            assert_eq!(record.observed, observed);
            assert_eq!(record.agrees, agrees);
            if agrees {
                let [(actual, ranges)] = calls.local.as_slice() else {
                    panic!("expected one incoming caller");
                };
                assert_eq!(actual, &initializer);
                assert_eq!(ranges, std::slice::from_ref(&record.authored));
            } else {
                assert!(calls.local.is_empty());
            }
        }
    }

    #[test]
    fn authored_call_evidence_matches_full_and_identifier_ranges_only() {
        use rift_protocol::read::{SourceAddress, SourceUnitSpan, TextRange};

        let span = |start, end| SourceUnitSpan {
            unit: SourceAddress::parse("rift://source?namespace=local&path=src/lib.rs")
                .expect("source address"),
            range: TextRange { start, end },
        };
        let call = span(10, 32);
        let identifier = span(14, 17);
        let nested = span(18, 25);
        let other = span(3, 15);
        let engine = super::GraphCalls {
            local: vec![
                (
                    SymbolAddress::parse("rift://symbol/rust/fixture#target")
                        .expect("canonical symbol FQDN"),
                    vec![call.clone(), identifier.clone()],
                ),
                (
                    SymbolAddress::parse("rift://symbol/rust/fixture#nested")
                        .expect("canonical symbol FQDN"),
                    vec![nested, other],
                ),
            ],
            complete: true,
            ..super::GraphCalls::default()
        };
        let evidence = super::CallEvidence::new(&engine);
        let matching = evidence
            .at(&call, rift_syntax::ByteRange { start: 10, end: 17 })
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();
        assert_eq!(
            matching,
            [super::call_key(&identifier), super::call_key(&call)]
        );
    }

    #[test]
    fn rust_trait_call_keeps_its_external_path_and_the_confirmed_implementation() {
        use rift_protocol::read::{EdgeProvider, TraversalDirection};

        let directory = tempfile::tempdir().expect("workspace");
        std::fs::write(
            directory.path().join("Cargo.toml"),
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .expect("manifest");
        std::fs::create_dir(directory.path().join("src")).expect("sources");
        std::fs::write(
            directory.path().join("src/lib.rs"),
            "pub struct Shape;\nimpl Default for Shape { fn default() -> Self { Shape } }\n\
             pub struct Other;\nimpl Other { pub fn default() -> Self { Other } }\n\
             pub fn make() -> Shape { Default::default() }\n",
        )
        .expect("source");
        let reads = super::ReadService::build(
            directory.path(),
            rift_index::WorkspaceIndexLimits::default(),
            &rift_core::SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            rift_protocol::configuration::HistoryConfiguration::default(),
        )
        .expect("captured workspace");
        let caller =
            SymbolAddress::parse("rift://symbol/rust/fixture#make").expect("canonical symbol FQDN");
        let caller_id = super::SymbolAddress::parse(caller.as_str()).expect("caller identity");
        let capture = || {
            super::CapturedCalls::read(&reads, &caller_id, TraversalDirection::Out)
                .expect("captured calls")
        };
        let captured = capture();
        let [authored] = captured.edges.as_slice() else {
            panic!("expected one authored trait call");
        };
        let authored = authored.to_protocol();
        let occurrence = authored.occurrence.clone().expect("call site");
        let shape = SymbolAddress::parse("rift://symbol/rust/fixture#Shape/default")
            .expect("canonical symbol FQDN");
        let other = SymbolAddress::parse("rift://symbol/rust/fixture#Other/default")
            .expect("canonical symbol FQDN");
        for (targets, complete) in [
            (vec![shape.clone()], true),
            (vec![other.clone()], false),
            (vec![shape.clone(), other], false),
        ] {
            let mut definitions = super::GraphCalls {
                complete: true,
                ..super::GraphCalls::default()
            };
            for target in targets {
                definitions.push_local(
                    &caller,
                    target,
                    vec![occurrence.clone()],
                    TraversalDirection::Out,
                    EdgeProvider::Lsp,
                );
            }
            let calls = capture().combine_external(definitions);
            assert_eq!(calls.complete, complete);
            if complete {
                assert_eq!(calls.edges.len(), 2);
                assert!(calls.edges.contains(&authored));
                assert!(calls.edges.iter().any(|edge| {
                    edge.to == shape
                        && edge.provider == EdgeProvider::Lsp
                        && edge.occurrence.as_ref() == Some(&occurrence)
                }));
            } else {
                assert!(calls.edges.is_empty());
            }
        }
    }

    #[test]
    fn a_server_that_names_one_inherited_declaration_keeps_the_other() {
        use rift_protocol::read::{EdgeProvider, TraversalDirection};

        let directory = tempfile::tempdir().expect("workspace");
        std::fs::write(
            directory.path().join("Use.java"),
            "interface A { String name(); }\ninterface B { String name(); }\n\
             interface C { String name(); }\n\
             interface Both extends A, B { default void start() { name(); } }\n",
        )
        .expect("source");
        let reads = super::ReadService::build(
            directory.path(),
            rift_index::WorkspaceIndexLimits::default(),
            &rift_core::SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            rift_protocol::configuration::HistoryConfiguration::default(),
        )
        .expect("captured workspace");
        let address = |path: &str| {
            SymbolAddress::parse(&format!("rift://symbol/java#{path}")).expect("method address")
        };
        let caller = address("Both/start");
        let capture = || {
            super::CapturedCalls::read(&reads, &caller, TraversalDirection::Out)
                .expect("captured calls")
        };
        let occurrence = capture().edges[0]
            .to_protocol()
            .occurrence
            .expect("call site");
        for (named, kept) in [("A/name", 2), ("C/name", 0)] {
            let mut definitions = super::GraphCalls {
                complete: true,
                ..super::GraphCalls::default()
            };
            definitions.push_local(
                &caller,
                address(named),
                vec![occurrence.clone()],
                TraversalDirection::Out,
                EdgeProvider::Lsp,
            );
            let calls = capture().combine(definitions);
            assert_eq!(calls.edges.len(), kept, "{named}: {:?}", calls.edges);
            assert_eq!(calls.complete, kept == 2, "{named}");
        }
    }

    #[test]
    fn independent_call_providers_keep_original_agreement_and_conflict_evidence() {
        use rift_protocol::read::{SourceAddress, SourceUnitSpan, TextRange};
        use std::collections::BTreeSet;

        let span = |start, end| SourceUnitSpan {
            unit: SourceAddress::parse("rift://source?namespace=local&path=src/lib.rs")
                .expect("source address"),
            range: TextRange { start, end },
        };
        let static_target = SymbolAddress::parse("rift://symbol/rust/fixture#target")
            .expect("canonical symbol FQDN");
        let other_target = SymbolAddress::parse("rift://symbol/rust/fixture#other")
            .expect("canonical symbol FQDN");
        let authored = span(20, 31);
        let name = span(20, 24);
        let unrelated = span(41, 45);
        let engine = super::GraphCalls {
            local: vec![(static_target.clone(), vec![name.clone()])],
            complete: true,
            ..super::GraphCalls::default()
        };
        let mut evidence = super::CallEvidence::new(&engine);
        evidence.locations.insert(
            super::call_key(&authored),
            vec![(
                super::CallProvider::Extractor,
                super::CallDestination::Local(other_target.clone()),
            )],
        );
        evidence.locations.insert(
            super::call_key(&unrelated),
            vec![(
                super::CallProvider::Extractor,
                super::CallDestination::Local(static_target.clone()),
            )],
        );
        let mut removed = BTreeSet::new();
        let mut records = Vec::new();
        let conflict = evidence.corroborate(
            &authored,
            rift_syntax::ByteRange { start: 20, end: 24 },
            &static_target,
            (&mut removed, &mut records),
            |destination| matches!(destination, super::CallDestination::Local(id) if id == &static_target),
        );
        assert!(conflict);
        assert_eq!(
            removed,
            BTreeSet::from([super::call_key(&name), super::call_key(&authored)])
        );
        let [agreed, disagreed] = records.as_slice() else {
            panic!("expected independent agreement and disagreement, got {records:?}");
        };
        assert_eq!(agreed.provider, super::CallProvider::Engine);
        assert_eq!(agreed.observed, name);
        assert!(agreed.agrees);
        assert_eq!(disagreed.provider, super::CallProvider::Extractor);
        assert_eq!(disagreed.observed, authored);
        assert_eq!(
            disagreed.engine_target,
            super::CallDestination::Local(other_target)
        );
        assert!(!disagreed.agrees);
    }
}
