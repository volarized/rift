//! Bounded acquisition of paths of call edges from ranked local symbols.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rift_error::RiftError;
use rift_protocol::mcp_flows::{FLOW_EDGE_KIND, Flow, FlowStep};
use rift_protocol::read::EdgeKind as StoredEdgeKind;
use rift_protocol::read::{HopDirection, ReadWarning, SearchHitTarget, SearchResult};
use rift_search::flow::{
    FlowAdjacency, FlowContinuation, FlowCut, FlowDiscovery, FlowLimits, FlowNeighbor, FlowSeed,
};
use rift_search::sparql::{FlowCallSite, QueryFlows};

use super::{
    AdjacencyStep, AdjacencyWalk, EdgeKind, GraphLimits, RequestDeadline, ResolvedWorkspace,
    RiftMcp, TraversalDirection, coverage_failure,
};

type Subject = Arc<rift_protocol::read::SymbolAddress>;
type Neighbor = FlowNeighbor<Subject, FlowCallSite>;

struct FlowNeighbors {
    neighbors: Vec<Neighbor>,
    coverage: FlowCoverage,
}

enum FlowCoverage {
    Complete,
    ProviderIncomplete,
    RequestLimit,
}

pub(in super::super) struct FlowAcquisition<'request> {
    walk: AdjacencyWalk<'request>,
    cache: BTreeMap<(Subject, HopDirection), FlowNeighbors>,
}

pub(in super::super) struct AcquiredFlows {
    discovery: FlowDiscovery<Subject, FlowCallSite>,
    partial: bool,
    request_limit: bool,
    pub(in super::super) publication: rift_protocol::context::PublicationAgreement,
}

impl<'request> FlowAcquisition<'request> {
    pub(in super::super) fn new(
        server: &'request RiftMcp,
        resolved: &'request ResolvedWorkspace,
        limits: GraphLimits,
        deadline: RequestDeadline,
    ) -> Self {
        let step = AdjacencyStep {
            direction: TraversalDirection::In,
            kind: EdgeKind::Calls,
        };
        Self {
            walk: AdjacencyWalk::new(server, resolved, None, step, limits, deadline),
            cache: BTreeMap::new(),
        }
    }

    pub(in super::super) async fn acquire(
        &mut self,
        ranked: &SearchResult,
    ) -> Result<AcquiredFlows, RiftError> {
        let mut partial = false;
        let seeds = ranked
            .results
            .iter()
            .filter_map(|hit| {
                if let SearchHitTarget::Symbol { symbol } = &hit.hit
                    && let (Some(subject), Some(score)) = (&symbol.fqdn, hit.score)
                    && score.is_finite()
                    && score >= 0.0
                {
                    return Some(FlowSeed {
                        subject: Arc::new(subject.clone()),
                        score,
                    });
                }
                partial = true;
                None
            })
            .collect::<Vec<_>>();
        let mut acquired = Box::pin(self.acquire_seeds(seeds)).await?;
        acquired.partial |= partial;
        Ok(acquired)
    }

    /// Acquires the call adjacency around a pair of symbols, both seeds of equal weight, so
    /// the discovered paths include those that lead from one to the other.
    pub(in super::super) async fn acquire_pair(
        &mut self,
        from: &rift_protocol::read::SymbolAddress,
        to: &rift_protocol::read::SymbolAddress,
    ) -> Result<AcquiredFlows, RiftError> {
        let seeds = [from, to].map(|subject| FlowSeed {
            subject: Arc::new(subject.clone()),
            score: 1.0,
        });
        Box::pin(self.acquire_seeds(seeds.into_iter().collect())).await
    }

    async fn acquire_seeds(
        &mut self,
        seeds: Vec<FlowSeed<Subject>>,
    ) -> Result<AcquiredFlows, RiftError> {
        let mut partial = false;
        let mut discovery = FlowDiscovery::new(seeds, FlowLimits::default());
        let mut request_limit = false;
        let initial_requests = self.walk.remaining.requests_max;
        while let Some(request) = discovery.next_adjacency() {
            let key = (Arc::clone(&request.subject), request.direction);
            if !self.cache.contains_key(&key) {
                let neighbors = Box::pin(self.read_neighbors(&request)).await?;
                self.cache.insert(key.clone(), neighbors);
            }
            let neighbors = self.cache.get(&key).ok_or_else(coverage_failure)?;
            match neighbors.coverage {
                FlowCoverage::Complete => {}
                FlowCoverage::ProviderIncomplete => partial = true,
                FlowCoverage::RequestLimit => request_limit = true,
            }
            discovery.accept_adjacency(request, neighbors.neighbors.iter().cloned());
        }
        let requests = initial_requests - self.walk.remaining.requests_max;
        rift_tracing::debug!(
            component = "search",
            requests,
            partial,
            "flow adjacency acquired"
        );
        Ok(AcquiredFlows {
            discovery,
            partial,
            request_limit,
            publication: self.walk.acquired.publication.clone(),
        })
    }

    async fn read_neighbors(
        &mut self,
        request: &FlowAdjacency<Subject>,
    ) -> Result<FlowNeighbors, RiftError> {
        if self.walk.remaining.requests_max == 0 || self.walk.reached.is_some() {
            return Ok(FlowNeighbors {
                neighbors: Vec::new(),
                coverage: FlowCoverage::RequestLimit,
            });
        }
        self.walk.acquired.incomplete = false;
        self.walk.step.direction = match request.direction {
            HopDirection::In => TraversalDirection::In,
            HopDirection::Out => TraversalDirection::Out,
        };
        let mut reached = BTreeSet::new();
        let step = Box::pin(self.walk.local_step(&request.subject, &mut reached)).await;
        if self.walk.spent(step)? {
            return Ok(FlowNeighbors {
                neighbors: Vec::new(),
                coverage: FlowCoverage::RequestLimit,
            });
        }
        self.walk.acquired.local_edges.clear();
        let mut sites = BTreeMap::<_, BTreeMap<_, BTreeSet<_>>>::new();
        for edge in std::mem::take(&mut self.walk.acquired.edge_facts) {
            let neighbor =
                super::endpoint((&edge.from, &edge.to), self.walk.step.direction).clone();
            let span = edge
                .occurrence
                .map(|span| (span.unit, span.range.start, span.range.end));
            sites
                .entry(neighbor)
                .or_default()
                .entry(span)
                .or_default()
                .insert(edge.provider);
        }
        for occurrence in std::mem::take(&mut self.walk.acquired.local) {
            let neighbor = match request.direction {
                HopDirection::In => occurrence.enclosing.ok_or_else(coverage_failure)?,
                HopDirection::Out => occurrence.target,
            };
            let span = Some((
                occurrence.source.unit,
                occurrence.source.range.start,
                occurrence.source.range.end,
            ));
            sites.entry(neighbor).or_default().entry(span).or_default();
        }
        let mut neighbors = Vec::new();
        for symbol in reached {
            let continuation = if self
                .walk
                .acquired
                .owner(&symbol)
                .is_none_or(|owner| owner.is_local())
            {
                FlowContinuation::Traverse
            } else {
                FlowContinuation::Terminal
            };
            let evidence = sites
                .remove(&symbol)
                .unwrap_or_else(|| BTreeMap::from([(None, BTreeSet::new())]));
            let subject = Arc::new(symbol);
            let kind = self.walk.step.kind;
            neighbors.extend(
                evidence
                    .into_iter()
                    .map(|(occurrence, providers)| FlowNeighbor {
                        subject: Arc::clone(&subject),
                        continuation,
                        evidence: FlowCallSite {
                            kind,
                            occurrence,
                            providers,
                        },
                    }),
            );
        }
        let coverage = if self.walk.acquired.incomplete {
            FlowCoverage::ProviderIncomplete
        } else {
            FlowCoverage::Complete
        };
        Ok(FlowNeighbors {
            neighbors,
            coverage,
        })
    }

    pub(in super::super) async fn validate(&self) -> Result<(), RiftError> {
        self.walk.verify_installed().await
    }
}

/// The distinct flows of `flows` that lead from `from` to `to`, shortest first, each cut to
/// the steps between the pair, at most `limit`. Each step after the first carries the kind of
/// the edge that reaches it, read from the evidence of its hop; a path whose hop carries no
/// evidence is left out.
fn flows_between(
    flows: &QueryFlows,
    from: &rift_protocol::read::SymbolAddress,
    to: &rift_protocol::read::SymbolAddress,
    limit: usize,
) -> Vec<Flow> {
    let mut between = BTreeSet::new();
    for path in &flows.paths {
        let Some(start) = path.steps.iter().position(|step| step.as_ref() == from) else {
            continue;
        };
        let Some(end) = path.steps[start..]
            .iter()
            .position(|step| step.as_ref() == to)
        else {
            continue;
        };
        if end == 0 {
            continue;
        }
        let kept = &path.steps[start..=start + end];
        let mut steps = vec![FlowStep {
            symbol: kept[0].as_ref().clone(),
            kind: None,
        }];
        for pair in kept.windows(2) {
            let kind = flows
                .evidence(Arc::clone(&pair[0]), Arc::clone(&pair[1]))
                .and_then(|sites| sites.first())
                .map(|site| site.kind);
            let Some(kind) = kind else {
                break;
            };
            steps.push(FlowStep {
                symbol: pair[1].as_ref().clone(),
                kind: Some(kind),
            });
        }
        if steps.len() == kept.len() {
            between.insert(steps);
        }
    }
    let mut between = between.into_iter().collect::<Vec<_>>();
    between.sort_by(|left, right| (left.len(), left).cmp(&(right.len(), right)));
    between.truncate(limit);
    between.into_iter().map(|steps| Flow { steps }).collect()
}

/// The flows from `from` to `to` over the call edges one committed revision stores: the
/// discovery the served tree's flows run, seeded with the pair, answered from `reads`'s
/// edge store alone. A served tree also reads call sites its language servers establish,
/// which a committed revision does not hold.
pub(in super::super) fn stored_flows(
    reads: &rift_server::ReadService,
    from: &rift_protocol::read::SymbolAddress,
    to: &rift_protocol::read::SymbolAddress,
    limit: usize,
    warnings: &mut Vec<ReadWarning>,
) -> Result<Vec<Flow>, RiftError> {
    let store = reads.edges();
    let acquired = stored_acquisition(from, to, store.is_complete(), |subject, direction| {
        let records = match direction {
            HopDirection::In => store.incoming(subject),
            HopDirection::Out => store.outgoing(subject),
        };
        let mut reached = BTreeSet::new();
        for record in records
            .iter()
            .filter(|record| record.kind() == FLOW_EDGE_KIND)
        {
            let end = match direction {
                HopDirection::In => record.from(),
                HopDirection::Out => record.to(),
            };
            reached.insert((end.clone(), record.kind()));
        }
        reached
    });
    acquired.between(from, to, limit, warnings)
}

/// The discovery a committed revision's flows run, seeded with `from` and `to`, each hop
/// answered by `called`: the ends one stored edge direction reaches, each with the kind of its
/// stored edge. `complete` says
/// whether the edge store covers every selected call direction.
fn stored_acquisition(
    from: &rift_protocol::read::SymbolAddress,
    to: &rift_protocol::read::SymbolAddress,
    complete: bool,
    mut called: impl FnMut(
        &rift_protocol::read::SymbolAddress,
        HopDirection,
    ) -> BTreeSet<(rift_protocol::read::SymbolAddress, StoredEdgeKind)>,
) -> AcquiredFlows {
    let seeds = [from, to].map(|subject| FlowSeed {
        subject: Arc::new(subject.clone()),
        score: 1.0,
    });
    let mut discovery = FlowDiscovery::<Subject, FlowCallSite>::new(seeds, FlowLimits::default());
    while let Some(request) = discovery.next_adjacency() {
        let reached = called(&request.subject, request.direction);
        let mut neighbors = Vec::with_capacity(reached.len());
        for (symbol, kind) in reached {
            let continuation = FlowContinuation::Traverse;
            neighbors.push(FlowNeighbor {
                subject: Arc::new(symbol),
                continuation,
                evidence: FlowCallSite {
                    kind,
                    occurrence: None,
                    providers: BTreeSet::new(),
                },
            });
        }
        discovery.accept_adjacency(request, neighbors);
    }
    AcquiredFlows {
        discovery,
        partial: !complete,
        request_limit: false,
        publication: rift_protocol::context::PublicationAgreement::default(),
    }
}

impl AcquiredFlows {
    /// The distinct flows that lead from `from` to `to`, shortest first, each cut to the steps
    /// between the pair, at most `limit`.
    pub(in super::super) fn between(
        self,
        from: &rift_protocol::read::SymbolAddress,
        to: &rift_protocol::read::SymbolAddress,
        limit: usize,
        warnings: &mut Vec<ReadWarning>,
    ) -> Result<Vec<Flow>, RiftError> {
        let limited = self.partial || self.request_limit;
        let (flows, _) = self.finish(usize::MAX, warnings);
        let incomplete = limited || !flows.cuts.is_empty();
        let between = flows_between(&flows, from, to, limit);
        // An incomplete walk that found no flow cannot say there is none; flows it found
        // answer with the coverage warnings `finish` attached.
        if between.is_empty() && incomplete {
            return Err(coverage_failure());
        }
        Ok(between)
    }

    pub(in super::super) fn finish(
        self,
        limit: usize,
        warnings: &mut Vec<ReadWarning>,
    ) -> (QueryFlows, bool) {
        let flows = rift_tracing::traced!(component = "search", operation = "search.flows.rank", {
            self.discovery.finish(limit)
        });
        if self.partial {
            warnings.push(ReadWarning::EdgeCoverageMissing {
                kinds: vec![EdgeKind::Calls],
                detail: "some selected call directions have incomplete provider coverage"
                    .to_owned(),
            });
        }
        if self.request_limit || !flows.cuts.is_empty() {
            let cuts = flows
                .cuts
                .iter()
                .copied()
                .map(cut_name)
                .chain(self.request_limit.then_some("provider requests"))
                .collect::<Vec<_>>()
                .join(", ");
            warnings.push(ReadWarning::TraversalTruncated {
                visited: u64::try_from(flows.visited).unwrap_or(u64::MAX),
                detail: format!("flow discovery reached these bounds: {cuts}"),
            });
        }
        let paths = flows.paths.len();
        let steps = flows
            .paths
            .iter()
            .map(|path| path.steps.len())
            .sum::<usize>();
        rift_tracing::debug!(
            component = "search",
            visited = flows.visited,
            paths,
            steps,
            cuts = ?flows.cuts,
            "flow paths ranked"
        );
        (flows, self.partial)
    }
}

fn cut_name(cut: FlowCut) -> &'static str {
    match cut {
        FlowCut::Seeds => "ranked seeds",
        FlowCut::Subjects => "visited symbols",
        FlowCut::Evidence => "call sites",
        FlowCut::FanOut => "fan-out",
        FlowCut::Hops => "hops",
        FlowCut::Candidates => "candidate paths",
        FlowCut::Steps => "returned steps",
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use rift_error::errors;
    use rift_protocol::mcp_flows::{Flow, FlowStep};
    use rift_protocol::read::{EdgeKind, HopDirection, ReadWarning, SymbolAddress};

    use super::{AcquiredFlows, stored_acquisition};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn symbol(name: &str) -> Result<SymbolAddress, serde_json::Error> {
        serde_json::from_value(serde_json::json!(format!(
            "rift://symbol/typescript/index.ts#{name}"
        )))
    }

    /// A walk over `caller -> leaf` when `linked`, over no call at all otherwise.
    fn walk(
        caller: &SymbolAddress,
        leaf: &SymbolAddress,
        complete: bool,
        linked: bool,
    ) -> AcquiredFlows {
        walk_over(caller, leaf, complete, linked.then_some(EdgeKind::Calls))
    }

    /// A walk over one stored `caller -> leaf` edge of `kind`, over no edge at all without one.
    fn walk_over(
        caller: &SymbolAddress,
        leaf: &SymbolAddress,
        complete: bool,
        kind: Option<EdgeKind>,
    ) -> AcquiredFlows {
        stored_acquisition(caller, leaf, complete, |subject, direction| {
            let mut reached = BTreeSet::new();
            if let Some(kind) = kind {
                match direction {
                    HopDirection::Out if subject == caller => {
                        reached.insert((leaf.clone(), kind));
                    }
                    HopDirection::In if subject == leaf => {
                        reached.insert((caller.clone(), kind));
                    }
                    _ => {}
                }
            }
            reached
        })
    }

    /// The flow from `caller` straight to `leaf` over one edge of `kind`.
    fn direct(caller: &SymbolAddress, leaf: &SymbolAddress, kind: EdgeKind) -> Flow {
        Flow {
            steps: vec![
                FlowStep {
                    symbol: caller.clone(),
                    kind: None,
                },
                FlowStep {
                    symbol: leaf.clone(),
                    kind: Some(kind),
                },
            ],
        }
    }

    fn assert_coverage_refusal(answer: Result<Vec<Flow>, rift_error::RiftError>) -> TestResult {
        let Err(error) = answer else {
            return Err(format!("an empty incomplete walk must refuse: {answer:?}").into());
        };
        assert_eq!(
            error.slug(),
            errors::server::search_coverage_unavailable::SLUG,
            "{error:?}"
        );
        Ok(())
    }

    #[test]
    fn stored_flows_from_an_incomplete_store_return_found_flows_with_a_warning() -> TestResult {
        let (caller, leaf) = (symbol("caller")?, symbol("leaf")?);
        let mut warnings = Vec::new();
        let flows = walk(&caller, &leaf, false, true).between(&caller, &leaf, 8, &mut warnings)?;
        assert_eq!(flows, vec![direct(&caller, &leaf, EdgeKind::Calls)]);
        assert!(
            warnings
                .iter()
                .any(|warning| matches!(warning, ReadWarning::EdgeCoverageMissing { .. })),
            "{warnings:?}"
        );
        Ok(())
    }

    #[test]
    fn stored_flows_from_an_incomplete_store_refuse_an_empty_walk() -> TestResult {
        let (caller, leaf) = (symbol("caller")?, symbol("leaf")?);
        assert_coverage_refusal(walk(&caller, &leaf, false, false).between(
            &caller,
            &leaf,
            8,
            &mut Vec::new(),
        ))
    }

    #[test]
    fn a_complete_empty_flow_walk_answers_no_flow() -> TestResult {
        let (caller, leaf) = (symbol("caller")?, symbol("leaf")?);
        let mut warnings = Vec::new();
        let flows = walk(&caller, &leaf, true, false).between(&caller, &leaf, 8, &mut warnings)?;
        assert!(flows.is_empty());
        assert!(warnings.is_empty(), "{warnings:?}");
        Ok(())
    }

    #[test]
    fn a_request_limited_flow_walk_returns_found_flows_with_a_warning() -> TestResult {
        let (caller, leaf) = (symbol("caller")?, symbol("leaf")?);
        let mut limited = walk(&caller, &leaf, true, true);
        limited.request_limit = true;
        let mut warnings = Vec::new();
        let flows = limited.between(&caller, &leaf, 8, &mut warnings)?;
        assert_eq!(flows, vec![direct(&caller, &leaf, EdgeKind::Calls)]);
        assert!(
            warnings
                .iter()
                .any(|warning| matches!(warning, ReadWarning::TraversalTruncated { .. })),
            "{warnings:?}"
        );
        Ok(())
    }

    #[test]
    fn a_request_limited_empty_flow_walk_refuses() -> TestResult {
        let (caller, leaf) = (symbol("caller")?, symbol("leaf")?);
        let mut limited = walk(&caller, &leaf, true, false);
        limited.request_limit = true;
        assert_coverage_refusal(limited.between(&caller, &leaf, 8, &mut Vec::new()))
    }

    #[test]
    fn a_stored_flow_step_carries_the_kind_of_its_stored_edge() -> TestResult {
        let (caller, leaf) = (symbol("caller")?, symbol("leaf")?);
        let flows = walk_over(&caller, &leaf, true, Some(EdgeKind::Constructs)).between(
            &caller,
            &leaf,
            8,
            &mut Vec::new(),
        )?;
        assert_eq!(flows, vec![direct(&caller, &leaf, EdgeKind::Constructs)]);
        Ok(())
    }
}
