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
    symbol_read::{
        SymbolBinding, SymbolCandidatesParams, SymbolReadErrorContext, SymbolUnavailableReason,
    },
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
    /// disagree return an invalid request; a missing endpoint returns an error naming it.
    /// A walk that finds no flow returns `Unavailable` with `NoResultsFound` and its warnings.
    ///
    /// # Errors
    /// Returns revision, selection, missing endpoint and publication failures.
    pub fn flows_in_context(
        &self,
        request: &FlowsToolParams,
        context: &LocalContext,
        claims: &ProviderClaims,
    ) -> Result<FlowsToolResult, RiftError> {
        rift_protocol::mcp_flows::accept_flows_page(request.page, request.max_results)?;
        let served = self.served_revision()?;
        self.accept_revision(request.revision.as_ref())?;
        if let rift_protocol::revision::RevisionPoint::Commit(commit) = served.point()
            && context.source().selector("revision") != Some(commit)
        {
            return Err(rift_error::errors::server::read_invalid()
                .field("context")
                .violation(format!(
                    "context source {} has revision {}; the served revision is {served}",
                    context.source(),
                    context
                        .source()
                        .selector("revision")
                        .unwrap_or("live files")
                ))
                .error());
        }
        let mut evidence = match OccurrenceFlowEvidence::new(self.index(), context)
            .and_then(|evidence| evidence.with_claims(claims))
        {
            Ok(evidence) => evidence,
            Err(reason) => return unwalked(request, served, reason),
        };
        let walked = walk_endpoints(self, &mut evidence, request)?;
        let warnings = walk_warnings(&walked);
        if walked.flows.is_empty() && request.page == 1 {
            return Ok(FlowsToolResult::Unavailable {
                context: None,
                from: request.from.clone(),
                to: request.to.clone(),
                revision: served,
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
            context: None,
            from: request.from.clone(),
            to: request.to.clone(),
            revision: served,
            flows,
            page: request.page,
            more: walked.more,
            warnings,
        })
    }

    /// Describes a refused flow endpoint, with closest names when it does not exist.
    #[must_use]
    pub fn flow_endpoint_error(
        &self,
        endpoint: &FlowEndpoint,
        reason: SymbolUnavailableReason,
    ) -> RiftError {
        endpoint_error(self, endpoint, reason)
    }
}

/// Selects both endpoints, then walks between them.
fn walk_endpoints(
    reads: &ReadService,
    evidence: &mut OccurrenceFlowEvidence<'_>,
    request: &FlowsToolParams,
) -> Result<FlowWalk, RiftError> {
    let starts = endpoint_visits(evidence, &request.from, request)
        .map_err(|reason| endpoint_error(reads, &request.from, reason))?;
    let ends = endpoint_visits(evidence, &request.to, request)
        .map_err(|reason| endpoint_error(reads, &request.to, reason))?;
    let end = FlowEnd {
        candidates: ends.iter().map(|visit| visit.candidate.clone()).collect(),
        source: request
            .to
            .source()
            .and(ends.first())
            .and_then(|visit| visit.scope.clone().or_else(|| visit.source.clone())),
    };
    let flows_max = usize::try_from(request.max_results).unwrap_or(usize::MAX);
    let limits = FlowWalkLimits {
        flows_max,
        skip: usize::try_from(request.page.saturating_sub(1))
            .unwrap_or(usize::MAX)
            .saturating_mul(flows_max),
    };
    traversal::walk(
        starts,
        &end,
        evidence,
        limits,
        &traversal::FlowFilter::outgoing(),
    )
    .map_err(|reason| {
        reason.read_error(
            "flows",
            &SymbolReadErrorContext::new("flow occurrence claims"),
        )
    })
}

/// The answer when occurrence evidence cannot be assembled: no flow when no static provider
/// published occurrences, else the read error for `reason`.
fn unwalked(
    request: &FlowsToolParams,
    served: rift_protocol::revision::Revision,
    reason: SymbolUnavailableReason,
) -> Result<FlowsToolResult, RiftError> {
    if reason != SymbolUnavailableReason::NoResultsFound {
        return Err(reason.read_error(
            "flows",
            &SymbolReadErrorContext::new("static occurrence publication"),
        ));
    }
    Ok(FlowsToolResult::Unavailable {
        context: None,
        from: request.from.clone(),
        to: request.to.clone(),
        revision: served,
        reason,
        several_targets: Vec::new(),
        warnings: Vec::new(),
    })
}

fn endpoint_error(
    reads: &ReadService,
    endpoint: &FlowEndpoint,
    reason: SymbolUnavailableReason,
) -> RiftError {
    let context = SymbolReadErrorContext::endpoint(endpoint);
    if reason != SymbolUnavailableReason::NoResultsFound {
        return reason.read_error("flows", &context);
    }
    let mut detail = format!("{} does not exist", context.detail);
    let symbol = match endpoint {
        FlowEndpoint::Symbol(symbol) => Some(symbol),
        FlowEndpoint::Selection(selected) => Some(&selected.fqdn),
        FlowEndpoint::Source(_) => None,
    };
    if let Some(symbol) = symbol {
        let view = match reads.workspace_index().symbol_view() {
            Ok(view) => view,
            Err(error) => return error,
        };
        let closest = closest_symbols(symbol, view.objects().map(|(id, _)| id));
        if !closest.is_empty() {
            detail.push_str(". Closest:");
        }
        for id in closest {
            detail.push_str("\n  ");
            detail.push_str(id.as_str());
        }
    }
    if let FlowEndpoint::Source(source) = endpoint
        && let rift_protocol::identity::SourceTarget::Path(missing) = source.target()
    {
        let mut closest = Vec::with_capacity(2);
        for file in reads.workspace_index().files() {
            let path = file.path().as_str();
            let rank = path
                .bytes()
                .zip(missing.bytes())
                .take_while(|(left, right)| left == right)
                .count();
            if rank == 0 {
                continue;
            }
            let position = closest
                .iter()
                .position(|(other_rank, other): &(usize, &str)| {
                    rank > *other_rank || (rank == *other_rank && path < *other)
                })
                .unwrap_or(closest.len());
            if position < 2 {
                closest.insert(position, (rank, path));
                closest.truncate(2);
            }
        }
        if !closest.is_empty() {
            detail.push_str(". Closest:");
        }
        for (_, path) in closest {
            let mut address = rift_protocol::identity::SourceAddress::builder(
                source.namespace(),
                rift_protocol::identity::SourceTarget::Path(path.to_owned()),
            );
            for (key, value) in source.selectors() {
                address = address.selector(key, value);
            }
            match address.build() {
                Ok(address) => {
                    detail.push_str("\n  ");
                    detail.push_str(address.as_str());
                }
                Err(error) => return error,
            }
        }
    }
    reason.read_error("flows", &SymbolReadErrorContext::new(&detail))
}

fn closest_symbols<'a>(
    symbol: &rift_protocol::identity::SymbolAddress,
    symbols: impl Iterator<Item = &'a rift_protocol::identity::SymbolAddress>,
) -> Vec<&'a rift_protocol::identity::SymbolAddress> {
    let language = symbol.language();
    let module = symbol.path().module().to_vec();
    let mut closest = Vec::with_capacity(2);
    for id in symbols.filter(|id| id.language() == language && id.path().module() == module) {
        let rank = id
            .as_str()
            .bytes()
            .zip(symbol.as_str().bytes())
            .take_while(|(left, right)| left == right)
            .count();
        let position = closest
            .iter()
            .position(
                |(other_rank, other): &(usize, &rift_protocol::identity::SymbolAddress)| {
                    rank > *other_rank || (rank == *other_rank && id < *other)
                },
            )
            .unwrap_or(closest.len());
        if position < 2 {
            closest.insert(position, (rank, id));
            closest.truncate(2);
        }
    }
    closest.into_iter().map(|(_, id)| id).collect()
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

#[cfg(test)]
mod tests {
    use super::{
        FlowsToolParams, FlowsToolResult, SymbolUnavailableReason, closest_symbols, unwalked,
    };
    use rift_protocol::identity::SymbolAddress;

    #[test]
    fn closest_names_keep_the_same_language_and_module() {
        let requested =
            SymbolAddress::parse("rift://symbol/rust/example_project/config#load_confg")
                .expect("symbol");
        let names = [
            "rift://symbol/typescript/example_project/config#load_confg",
            "rift://symbol/rust/example_project/other#load_confg",
            "rift://symbol/rust/example_project/config#parse_config",
            "rift://symbol/rust/example_project/config#load_config",
            "rift://symbol/rust/example_project/config#load_default_config",
        ]
        .map(|name| SymbolAddress::parse(name).expect("symbol"));
        let expected = vec![&names[3], &names[4]];
        assert_eq!(closest_symbols(&requested, names.iter()), expected);
        assert_eq!(closest_symbols(&requested, names.iter().rev()), expected);
    }

    #[test]
    fn a_name_outside_every_module_has_no_closest_name() {
        let requested =
            SymbolAddress::parse("rift://symbol/rust/example_project/absent#load").expect("symbol");
        let names = ["rift://symbol/rust/example_project/config#load_config"]
            .map(|name| SymbolAddress::parse(name).expect("symbol"));
        assert!(closest_symbols(&requested, names.iter()).is_empty());
    }

    #[test]
    fn no_published_occurrences_answer_no_flow() -> Result<(), Box<dyn std::error::Error>> {
        let request: FlowsToolParams = serde_json::from_value(serde_json::json!({
            "from": "rift://symbol/javascript/flow#entry",
            "to": "rift://symbol/javascript/flow#finish",
        }))?;
        let served =
            rift_protocol::revision::Revision::parse("1f2080e49da12fee4431e6872630509355cd62d1")?;
        let answer = unwalked(
            &request,
            served.clone(),
            SymbolUnavailableReason::NoResultsFound,
        )?;
        assert!(matches!(
            answer,
            FlowsToolResult::Unavailable {
                reason: SymbolUnavailableReason::NoResultsFound,
                ..
            }
        ));
        let error = unwalked(
            &request,
            served,
            SymbolUnavailableReason::CorruptPublication,
        )
        .expect_err("a corrupt publication fails");
        assert_eq!(
            error.slug(),
            rift_error::errors::server::read_corrupt_publication::SLUG
        );
        Ok(())
    }
}
