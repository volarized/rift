//! Flows walked over the candidate-bound call claims of one read, between two endpoints or
//! forward from ranked symbols.

use std::collections::{BTreeMap, BTreeSet};

use rift_error::RiftError;
use rift_index::StaticFlowEvidence;
use rift_protocol::{
    context::LocalContext,
    identity::{SourceTarget, SymbolFqdn},
    mcp_edges::CandidateEdge,
    mcp_flows::{
        CandidateFlow, CandidateFlowStep, FLOW_STEPS_MAX, FlowEndpoint, FlowsToolParams,
        FlowsToolResult,
    },
    read::{EdgeDerivation, EdgeKind, EdgeProvider, ReadWarning, SourceUnitId},
    symbol_read::{SymbolBinding, SymbolCandidatesParams, SymbolUnavailableReason},
};
use rift_provider::traversal::{
    self, FLOW_PATH_EXTENSIONS_MAX, FLOW_VISITS_MAX, FlowEnd, FlowEvidence as _, FlowVisit,
    FlowWalk, FlowWalkLimits, StoppedOccurrence, WalkStep,
};
use rift_search::sparql::{FlowCallSite, QueryFlow, QueryFlowStep, QueryFlows};

use super::ReadService;

impl ReadService {
    /// Walks the flows from `request.from` to `request.to` over the static call claims of this
    /// snapshot in `context`. Both endpoints are selected before the walk. Selectors that
    /// disagree answer `selection`; an endpoint or walk that finds nothing answers
    /// `no_results_found`.
    ///
    /// # Errors
    /// Returns revision failures. Selection and empty reads are typed outcomes.
    pub fn flows_in_context(
        &self,
        request: &FlowsToolParams,
        ready: bool,
        context: &LocalContext,
    ) -> Result<FlowsToolResult, RiftError> {
        let served = self.served_revision()?;
        let unavailable = |reason| {
            Ok(FlowsToolResult::unavailable(
                request,
                served.clone(),
                reason,
            ))
        };
        if !ready {
            return unavailable(SymbolUnavailableReason::IndexPreparing);
        }
        self.accept_revision(request.revision.as_ref())?;
        if let rift_protocol::revision::RevisionPoint::Commit(commit) = served.point()
            && context.source().selector("revision") != Some(commit)
        {
            return unavailable(SymbolUnavailableReason::Selection);
        }
        let mut evidence = match StaticFlowEvidence::new(self.index(), context) {
            Ok(evidence) => evidence,
            Err(reason) => return unavailable(reason),
        };
        let walked = match walk_endpoints(&mut evidence, request) {
            Ok(walked) => walked,
            Err(reason) => return unavailable(reason),
        };
        let warnings = walk_warnings(&walked);
        if walked.flows.is_empty() {
            let mut answer = FlowsToolResult::unavailable(
                request,
                served,
                SymbolUnavailableReason::NoResultsFound,
            );
            *answer.warnings_mut() = warnings;
            return Ok(answer);
        }
        let flows = walked
            .flows
            .iter()
            .map(|steps| CandidateFlow {
                steps: steps
                    .iter()
                    .map(|step| flow_step(&evidence, step))
                    .collect(),
            })
            .collect();
        Ok(FlowsToolResult::Flows {
            from: request.from.clone(),
            to: request.to.clone(),
            revision: served,
            flows,
            unresolved: walked.stopped.iter().flat_map(unresolved_edges).collect(),
            warnings,
        })
    }
}

/// Selects both endpoints, then walks between them.
fn walk_endpoints(
    evidence: &mut StaticFlowEvidence<'_>,
    request: &FlowsToolParams,
) -> Result<FlowWalk, SymbolUnavailableReason> {
    let starts = endpoint_visits(evidence, &request.from, request)?;
    let ends = endpoint_visits(evidence, &request.to, request)?;
    let end = FlowEnd {
        candidates: ends.iter().map(|visit| visit.candidate.clone()).collect(),
        source: request
            .to
            .source()
            .and(ends.first())
            .and_then(|visit| visit.scope.clone().or_else(|| visit.source.clone())),
        leaves: false,
    };
    let limits = FlowWalkLimits {
        steps_max: usize::try_from(FLOW_STEPS_MAX).unwrap_or(usize::MAX),
        flows_max: usize::try_from(request.max_results).unwrap_or(usize::MAX),
        visits_max: FLOW_VISITS_MAX,
        extensions_max: FLOW_PATH_EXTENSIONS_MAX,
    };
    traversal::walk(starts, &end, evidence, limits)
}

/// The visits one endpoint selects.
fn endpoint_visits(
    evidence: &mut StaticFlowEvidence<'_>,
    endpoint: &FlowEndpoint,
    request: &FlowsToolParams,
) -> Result<Vec<FlowVisit>, SymbolUnavailableReason> {
    let selection = |fqdn, source, binding| SymbolCandidatesParams {
        fqdn,
        revision: request.revision.clone(),
        source,
        binding,
        include: BTreeSet::new(),
        page: 1,
        max_results: rift_protocol::symbol_read::SYMBOL_MAX_RESULTS,
    };
    let visits = match endpoint {
        FlowEndpoint::Symbol(fqdn) => {
            evidence.symbol_visits(&selection(fqdn.clone(), None, None))?
        }
        FlowEndpoint::Source(source) => evidence.source_visits(source)?,
        FlowEndpoint::Selection(selected) => evidence.symbol_visits(&selection(
            selected.fqdn.clone(),
            selected.source.clone(),
            selected.binding.clone(),
        ))?,
    };
    if visits.is_empty() {
        return Err(SymbolUnavailableReason::NoResultsFound);
    }
    Ok(visits)
}

/// One wire step. `source` and `binding` appear when the symbol address alone leaves several
/// choices.
fn flow_step(evidence: &StaticFlowEvidence<'_>, step: &WalkStep) -> CandidateFlowStep {
    let choices = evidence.choices(&step.visit);
    let source = step
        .visit
        .scope
        .clone()
        .or_else(|| step.visit.source.clone());
    CandidateFlowStep {
        symbol: step.visit.symbol.clone(),
        kind: step.kind.clone(),
        source: (step.visit.scope.is_some() || choices.sources > 1)
            .then_some(source)
            .flatten(),
        binding: (choices.bindings > 1)
            .then(|| binding(&step.visit.candidate.binding))
            .flatten(),
    }
}

/// Operator warnings for a walk that a coverage gap, bound or stopped branch interrupted.
fn walk_warnings(walked: &FlowWalk) -> Vec<ReadWarning> {
    let mut warnings = Vec::new();
    if !walked.covered || !walked.stopped.is_empty() {
        warnings.push(ReadWarning::EdgeCoverageMissing {
            kinds: Vec::new(),
            detail: format!(
                "the flow walk met uncovered uses or {} stopped branches",
                walked.stopped.len()
            ),
        });
    }
    if walked.bounded {
        warnings.push(ReadWarning::TraversalTruncated {
            visited: u64::try_from(walked.visited).unwrap_or(u64::MAX),
            detail: "the flow walk reached its visit, step or extension bound".to_owned(),
        });
    }
    warnings
}

fn binding(binding: &SymbolBinding) -> Option<SymbolBinding> {
    (!binding.is_empty()).then(|| binding.clone())
}

/// The competing claims of one stopped occurrence, one edge per claim.
fn unresolved_edges(stopped: &StoppedOccurrence) -> Vec<CandidateEdge> {
    stopped
        .claims
        .iter()
        .filter_map(|claim| {
            let owner = claim.owner.as_ref()?;
            Some(CandidateEdge {
                from: owner.source.clone(),
                from_symbol: Some(stopped.visit.symbol.clone()),
                from_binding: binding(&owner.candidate.binding),
                to: claim.target.symbol.clone(),
                providers: BTreeSet::from([claim.provider]),
                kind: claim.kind.clone(),
                kinds: claim.kinds.clone(),
                entries: vec![super::edges::entry(claim, &owner.source)],
            })
        })
        .collect()
}

/// Most flows one ranked walk lists before scoring selects the strongest.
const RANKED_FLOWS_LISTED_MAX: usize = 256;
/// Weight of the second distinct ranked symbol on a flow.
const SECOND_SEED_WEIGHT: f64 = 0.25;

impl ReadService {
    /// Walks forward from ranked symbols over the static call claims of this snapshot in
    /// `context`. Each flow runs from a ranked candidate to the last established step of its
    /// chain. A flow scores its strongest ranked symbol plus a quarter of the second; a flow
    /// that is the tail of a listed flow is dropped. A coverage gap, bound or stopped branch is
    /// logged as an operator warning.
    ///
    /// # Errors
    /// Returns the typed cause when the claims of a reached visit cannot be read.
    pub fn ranked_flows_in_context(
        &self,
        seeds: &[(SymbolFqdn, f64)],
        flows_max: usize,
        context: &LocalContext,
    ) -> Result<QueryFlows, SymbolUnavailableReason> {
        let mut evidence = match StaticFlowEvidence::new(self.index(), context) {
            Ok(evidence) => evidence,
            Err(SymbolUnavailableReason::NoResultsFound) => return Ok(Vec::new()),
            Err(reason) => return Err(reason),
        };
        let mut starts = Vec::new();
        for (owner, _) in seeds {
            starts.extend(evidence.owner_visits(owner)?);
        }
        let end = FlowEnd {
            leaves: true,
            ..FlowEnd::default()
        };
        let limits = FlowWalkLimits {
            steps_max: usize::try_from(FLOW_STEPS_MAX).unwrap_or(usize::MAX),
            flows_max: RANKED_FLOWS_LISTED_MAX,
            visits_max: FLOW_VISITS_MAX,
            extensions_max: FLOW_PATH_EXTENSIONS_MAX,
        };
        let walked = traversal::walk(starts, &end, &mut evidence, limits)?;
        if walked.is_interrupted() {
            rift_tracing::warn!(
                component = "search",
                covered = walked.covered,
                bounded = walked.bounded,
                stopped = walked.stopped.len(),
                visited = walked.visited,
                "ranked flow walk met uncovered uses, a bound or stopped branches"
            );
        }
        let mut ranked = walked
            .flows
            .iter()
            .filter(|flow| !is_listed_tail(flow, &walked.flows))
            .map(|flow| (score(flow, seeds), flow))
            .collect::<Vec<_>>();
        ranked.sort_by(|(left, _), (right, _)| right.total_cmp(left));
        ranked
            .into_iter()
            .take(flows_max)
            .map(|(score, flow)| query_flow(&mut evidence, flow, score))
            .collect()
    }
}

/// Whether `flow` is the strict tail of another listed flow, which already carries its steps.
fn is_listed_tail(flow: &[WalkStep], listed: &[Vec<WalkStep>]) -> bool {
    listed.iter().any(|other| {
        other.len() > flow.len()
            && other[other.len() - flow.len()..]
                .iter()
                .zip(flow)
                .all(|(left, right)| left.visit == right.visit)
    })
}

/// The strongest ranked score among the flow's candidates plus a quarter of the second.
fn score(flow: &[WalkStep], seeds: &[(SymbolFqdn, f64)]) -> f64 {
    let mut scores = seeds
        .iter()
        .filter(|(owner, _)| flow.iter().any(|step| &step.visit.candidate.owner == owner))
        .map(|(_, score)| *score)
        .collect::<Vec<_>>();
    scores.sort_by(|left, right| right.total_cmp(left));
    let strongest = scores.first().copied().unwrap_or_default();
    let second = scores.get(1).copied().unwrap_or_default();
    (strongest + SECOND_SEED_WEIGHT * second).min(f64::MAX)
}

/// The SPARQL record of one walked flow, with the resolved uses that reached each step.
fn query_flow(
    evidence: &mut StaticFlowEvidence<'_>,
    flow: &[WalkStep],
    score: f64,
) -> Result<QueryFlow, SymbolUnavailableReason> {
    let mut steps = Vec::with_capacity(flow.len());
    let mut previous: Option<&WalkStep> = None;
    for step in flow {
        let sites = match previous {
            Some(caller) => call_sites(evidence, &caller.visit, step)?,
            None => Vec::new(),
        };
        steps.push(QueryFlowStep {
            symbol: step.visit.candidate.owner.clone(),
            visit: format!(
                "{} {:?} {} {}",
                step.visit.candidate.owner,
                step.visit.candidate.binding,
                step.visit
                    .source
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_default(),
                step.visit
                    .scope
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_default(),
            ),
            sites,
        });
        previous = Some(step);
    }
    Ok(QueryFlow { steps, score })
}

/// The resolved uses `caller` owns that reach `step` with its exact kind, one site per
/// physical range and portable kind.
fn call_sites(
    evidence: &mut StaticFlowEvidence<'_>,
    caller: &FlowVisit,
    step: &WalkStep,
) -> Result<Vec<FlowCallSite>, SymbolUnavailableReason> {
    let mut sites = BTreeMap::<(EdgeKind, String, u64, u64), BTreeSet<EdgeProvider>>::new();
    for claim in evidence.claims(caller)?.records {
        let reaches = caller.owns(&claim)
            && claim.derivation == EdgeDerivation::Resolution
            && claim.target.candidate == step.visit.candidate
            && claim.target.source == step.visit.source
            && claim.target.scope == step.visit.scope
            && step.kind.as_ref() == Some(&claim.kind);
        let (SourceTarget::Path(path), Some(range)) = (claim.source.target(), claim.source.range())
        else {
            continue;
        };
        if !reaches {
            continue;
        }
        for kind in &claim.kinds {
            sites
                .entry((*kind, path.to_owned(), range.start, range.end))
                .or_default()
                .insert(claim.provider);
        }
    }
    Ok(sites
        .into_iter()
        .map(|((kind, path, start, end), providers)| FlowCallSite {
            kind,
            unit: SourceUnitId::project(&path),
            start,
            end,
            providers,
        })
        .collect())
}
