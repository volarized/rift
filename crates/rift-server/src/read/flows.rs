//! Flows walked over the candidate-bound call claims of one read.

use std::collections::BTreeSet;

use rift_error::RiftError;
use rift_index::{OccurrenceFlowEvidence, ProviderClaims};
use rift_protocol::{
    context::LocalContext,
    mcp_flows::{
        CandidateFlow, CandidateFlowStep, FlowEndpoint, FlowsToolParams, FlowsToolResult,
        SeveralTargets,
    },
    occurrence::OccurrenceTarget,
    read::ReadWarning,
    symbol_read::{SymbolBinding, SymbolCandidatesParams, SymbolUnavailableReason},
};
use rift_provider::traversal::{self, FlowEnd, FlowWalk, FlowWalkLimits, WalkStep};

use super::ReadService;

impl ReadService {
    /// Reads the symbol addresses reachable from the start through published and supplied
    /// claims, including claims awaiting resolution. Engine acquisition visits these addresses.
    ///
    /// # Errors
    /// Returns the typed cause of an endpoint or publication failure.
    pub fn flow_inputs(
        &self,
        request: &FlowsToolParams,
        claims: &ProviderClaims,
    ) -> Result<BTreeSet<rift_protocol::identity::SymbolAddress>, SymbolUnavailableReason> {
        use rift_provider::traversal::FlowEvidence as _;
        let context = self
            .local_context()
            .map_err(|_| SymbolUnavailableReason::ReadFailed)?;
        let mut evidence =
            OccurrenceFlowEvidence::new(self.index(), &context)?.with_claims(claims)?;
        let mut pending = endpoint_visits(&mut evidence, &request.from, request)?;
        let mut seen = BTreeSet::new();
        let mut addresses = BTreeSet::new();
        while let Some(visit) = pending.pop() {
            let key = (
                visit.candidate.clone(),
                visit.source.as_ref().map(ToString::to_string),
                visit.scope.as_ref().map(ToString::to_string),
            );
            if !seen.insert(key) {
                continue;
            }
            addresses.insert(visit.symbol.clone());
            pending.extend(
                evidence
                    .claims(&visit, rift_protocol::read::TraversalDirection::Out)?
                    .records
                    .into_iter()
                    .map(|record| record.target),
            );
        }
        Ok(addresses)
    }

    /// Walks the flows from `request.from` to `request.to` over the published and supplied claims of this
    /// snapshot in `context`. Both endpoints are selected before the walk. Selectors that
    /// disagree answer `selection`; an endpoint or walk that finds nothing answers
    /// `no_results_found`.
    ///
    /// # Errors
    /// Returns revision failures. Selection and empty reads are typed outcomes.
    pub fn flows_in_context(
        &self,
        request: &FlowsToolParams,
        context: &LocalContext,
        claims: &ProviderClaims,
    ) -> Result<FlowsToolResult, RiftError> {
        let served = self.served_revision()?;
        let unavailable = |reason| {
            Ok(FlowsToolResult::unavailable(
                request,
                served.clone(),
                reason,
            ))
        };
        self.accept_revision(request.revision.as_ref())?;
        if let rift_protocol::revision::RevisionPoint::Commit(commit) = served.point()
            && context.source().selector("revision") != Some(commit)
        {
            return unavailable(SymbolUnavailableReason::Selection);
        }
        let mut evidence = match OccurrenceFlowEvidence::new(self.index(), context)
            .and_then(|evidence| evidence.with_claims(claims))
        {
            Ok(evidence) => evidence,
            Err(reason) => return unavailable(reason),
        };
        let mut walked = match walk_endpoints(&mut evidence, request, &served) {
            Ok(walked) => walked,
            Err(reason) => return unavailable(reason),
        };
        walked.next_cursor = walked
            .next_cursor
            .map(|cursor| serde_json::to_string(&(&served, &request.from, &request.to, cursor)))
            .transpose()
            .map_err(|error| {
                rift_error::errors::server::read_task()
                    .operation("flow cursor")
                    .detail(error.to_string())
                    .error()
            })?;
        let warnings = walk_warnings(&walked);
        if walked.flows.is_empty() && request.cursor.is_none() {
            return Ok(FlowsToolResult::Unavailable {
                from: request.from.clone(),
                to: request.to.clone(),
                revision: served,
                context: None,
                reason: SymbolUnavailableReason::NoResultsFound,
                several_targets: several_targets(&walked),
                warnings,
            });
        }
        let flows = walked
            .flows
            .iter()
            .map(|steps| CandidateFlow {
                steps: steps
                    .iter()
                    .map(|step| flow_step(self.index(), &evidence, step))
                    .collect(),
            })
            .collect();
        Ok(FlowsToolResult::Flows {
            from: request.from.clone(),
            to: request.to.clone(),
            revision: served,
            context: None,
            flows,
            next_cursor: walked.next_cursor,
            warnings,
        })
    }
}

/// Selects both endpoints, then walks between them.
fn walk_endpoints(
    evidence: &mut OccurrenceFlowEvidence<'_>,
    request: &FlowsToolParams,
    revision: &rift_protocol::revision::Revision,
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
    };
    let continuation = request
        .cursor
        .as_ref()
        .map(|cursor| {
            let (served, from, to, state): (
                rift_protocol::revision::Revision,
                FlowEndpoint,
                FlowEndpoint,
                String,
            ) = serde_json::from_str(cursor).map_err(|_| SymbolUnavailableReason::Selection)?;
            if served != *revision || from != request.from || to != request.to {
                return Err(SymbolUnavailableReason::Selection);
            }
            Ok(state)
        })
        .transpose()?;
    let limits = FlowWalkLimits {
        flows_max: usize::try_from(request.max_results).unwrap_or(usize::MAX),
        cursor: continuation.as_deref(),
    };
    traversal::walk(
        starts,
        &end,
        evidence,
        limits,
        &traversal::FlowFilter::outgoing(),
    )
}

/// The visits one endpoint selects.
fn endpoint_visits(
    evidence: &mut OccurrenceFlowEvidence<'_>,
    endpoint: &FlowEndpoint,
    request: &FlowsToolParams,
) -> Result<Vec<OccurrenceTarget>, SymbolUnavailableReason> {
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
/// choices; `path` and `line` place the declaration when the project holds its file.
fn flow_step(
    index: &rift_index::WorkspaceIndex,
    evidence: &OccurrenceFlowEvidence<'_>,
    step: &WalkStep,
) -> CandidateFlowStep {
    let choices = evidence.choices(&step.visit);
    let source = step
        .visit
        .scope
        .clone()
        .or_else(|| step.visit.source.clone());
    let (path, line) = place(index, step.visit.source.as_ref().or(source.as_ref()));
    CandidateFlowStep {
        symbol: step.visit.symbol.clone(),
        kind: step.kind.clone(),
        source: (step.visit.scope.is_some() || choices.sources > 1)
            .then_some(source)
            .flatten(),
        binding: (choices.bindings > 1)
            .then(|| binding(&step.visit.candidate.binding))
            .flatten(),
        path,
        line,
    }
}

/// The project path of a local declaration source, and the line its range starts on when the
/// index holds the file.
fn place(
    index: &rift_index::WorkspaceIndex,
    source: Option<&rift_protocol::identity::SourceAddress>,
) -> (Option<rift_protocol::read::ProjectPath>, Option<u64>) {
    use rift_protocol::identity::{SourceNamespace, SourceTarget};
    let Some(source) = source.filter(|source| source.namespace() == SourceNamespace::Local) else {
        return (None, None);
    };
    let SourceTarget::Path(path) = source.target() else {
        return (None, None);
    };
    let line = rift_core::ProjectPath::new(path.clone())
        .ok()
        .and_then(|path| index.file(&path))
        .zip(source.range())
        .map(|(file, range)| rift_core::line::line_number_at(file.source(), range.start));
    (Some(rift_protocol::read::ProjectPath(path.clone())), line)
}

/// The symbols whose calls stopped the walk with several possible targets, each with its
/// count of such calls, in address order. Ambiguity of other relations is not a call.
fn several_targets(walked: &FlowWalk) -> Vec<SeveralTargets> {
    let mut calls = std::collections::BTreeMap::<_, u64>::new();
    for caller in walked
        .stopped
        .iter()
        .filter_map(traversal::StoppedOccurrence::ambiguous_caller)
    {
        *calls.entry(caller.clone()).or_default() += 1;
    }
    calls
        .into_iter()
        .map(|(symbol, calls)| SeveralTargets { symbol, calls })
        .collect()
}

/// Operator warnings for a walk that a coverage gap or stopped branch interrupted.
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
    warnings
}

fn binding(binding: &SymbolBinding) -> Option<SymbolBinding> {
    (!binding.is_empty()).then(|| binding.clone())
}
