//! Flows walked over the candidate-bound call claims of one read.

use std::collections::BTreeSet;
use std::time::Instant;

use rift_error::{RiftError, errors};
use rift_index::{OccurrenceFlowEvidence, ProviderClaims};
use rift_protocol::{
    context::LocalContext,
    mcp_flows::{
        CandidateFlow, CandidateFlowStep, FlowEndpoint, FlowsToolParams, FlowsToolResult,
        SeveralTargets,
    },
    occurrence::{OccurrenceTarget, StoredOccurrence},
    read::{ReadWarning, TraversalDirection},
    symbol_read::{
        SymbolBinding, SymbolCandidatesParams, SymbolReadErrorContext, SymbolUnavailableReason,
        UnreadablePlace,
    },
};
use rift_provider::traversal::{self, FlowEnd, FlowWalk, FlowWalkLimits, WalkStep};

use super::ReadService;
use crate::file_lines::FileLines;

#[cfg(test)]
thread_local! {
    /// How often this thread built the evidence of a walk.
    pub(super) static EVIDENCE_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl ReadService {
    /// Reads the symbol addresses reachable from the start through published and supplied
    /// claims, including claims awaiting resolution. Engine acquisition visits these addresses.
    ///
    /// # Errors
    /// Returns the typed cause of an endpoint or publication failure, and
    /// [`SymbolUnavailableReason::ResultBound`] when `ends_at` comes before the last address.
    pub fn flow_inputs(
        &self,
        request: &FlowsToolParams,
        claims: &ProviderClaims,
        ends_at: Option<Instant>,
    ) -> Result<BTreeSet<rift_protocol::identity::SymbolAddress>, SymbolUnavailableReason> {
        let context = self
            .local_context()
            .map_err(|_| SymbolUnavailableReason::ReadFailed)?;
        let mut evidence = flow_evidence(self.index(), &context, ends_at)?.with_claims(claims)?;
        flow_reach(&mut evidence, request).map(|(addresses, _)| addresses)
    }

    /// Reads the claims the start of a flow owns, and those its targets own in turn, as the
    /// walk reads them. Targets outside the project name the standard library or a package.
    ///
    /// Only a flow that ends outside the project passes such a target, so a request whose end
    /// the project holds reads none.
    ///
    /// # Errors
    /// Returns the typed cause of an endpoint or publication failure, and
    /// [`SymbolUnavailableReason::ResultBound`] when `ends_at` comes before the last claim.
    pub fn flow_uses(
        &self,
        request: &FlowsToolParams,
        claims: &ProviderClaims,
        ends_at: Option<Instant>,
    ) -> Result<Vec<StoredOccurrence>, SymbolUnavailableReason> {
        self.flow_uses_for(
            request,
            claims,
            ends_at,
            None,
            traversal::FlowBudget::default(),
        )
    }

    /// The outside names of a tool walk or a service walk with an open endpoint.
    ///
    /// # Errors
    /// Returns unreadable evidence or the request bound.
    pub fn flow_uses_for(
        &self,
        request: &FlowsToolParams,
        claims: &ProviderClaims,
        ends_at: Option<Instant>,
        open: Option<TraversalDirection>,
        budget: traversal::FlowBudget,
    ) -> Result<Vec<StoredOccurrence>, SymbolUnavailableReason> {
        let Some(end) = outside_symbol(&request.to) else {
            return Ok(Vec::new());
        };
        let context = self
            .local_context()
            .map_err(|_| SymbolUnavailableReason::ReadFailed)?;
        let selected = endpoint_selection(request, end.clone(), None, None);
        let checks = budget.clone();
        let stopped = || checks.charge(0).is_err();
        let read = || {
            flow_evidence(self.index(), &context, ends_at)?
                .guarded(budget, &stopped)
                .with_claims(claims)
        };
        if open == Some(TraversalDirection::Out) {
            return flow_reach(&mut read()?, request).map(|(_, uses)| uses);
        }
        if open == Some(TraversalDirection::In) {
            use traversal::FlowEvidence as _;
            let mut evidence = read()?;
            let mut records = Vec::new();
            for visit in evidence.outside_visits(end)? {
                records.extend(evidence.claims(&visit, TraversalDirection::In)?.records);
            }
            return Ok(records);
        }
        match OccurrenceFlowEvidence::selected_visits(self.index(), &context, &selected) {
            Ok(visits) if !visits.is_empty() => Ok(Vec::new()),
            Ok(_) | Err(SymbolUnavailableReason::NoResultsFound) => {
                let mut evidence = read()?;
                flow_reach(&mut evidence, request).map(|(_, uses)| uses)
            }
            Err(reason) => Err(reason),
        }
    }

    /// Walks the flows from `request.from` to `request.to` over the published and supplied claims of this
    /// snapshot in `context`. Both endpoints are selected before the walk. Selectors that
    /// disagree return an invalid request; a missing endpoint returns an error naming it.
    /// A walk that finds no flow lists none, with the requested page of the callers it did not
    /// follow and its warnings.
    /// A walk that reaches `ends_at` or its step bound answers a page it filled without
    /// `total` and `pages`.
    ///
    /// # Errors
    /// Returns revision, selection, missing endpoint and publication failures, and
    /// `read_flows_bound` when the walk ends before the page is full.
    pub fn flows_in_context(
        &self,
        request: &FlowsToolParams,
        context: &LocalContext,
        claims: &ProviderClaims,
        retarget: impl Fn(StoredOccurrence) -> StoredOccurrence,
        ends_at: Option<Instant>,
    ) -> Result<FlowsToolResult, RiftError> {
        self.accept_flow_request(request, context)?;
        let evidence = flow_evidence(self.index(), context, ends_at)
            .and_then(|evidence| evidence.with_claims(claims));
        let mut evidence = match evidence {
            Ok(evidence) => evidence.with_retarget(&retarget),
            Err(reason) => return unwalked(request, reason),
        };
        let walked = walk_endpoints(self, &mut evidence, request, claims, ends_at)?;
        let warnings = walk_warnings(&walked);
        let per_page = request.max_results.max(1);
        // Only an answer without a flow names the callers the walk did not follow.
        let (several_targets, caller_pages) = if walked.total == Some(0) {
            several_targets(&walked, request.page, per_page)
        } else {
            (Vec::new(), 0)
        };
        let mut lines = FileLines::default();
        let flows = walked
            .flows
            .iter()
            .map(|steps| CandidateFlow {
                steps: steps
                    .iter()
                    .map(|step| flow_step(self.index(), &evidence, step, &mut lines))
                    .collect(),
            })
            .collect();
        let total = walked
            .total
            .map(|total| u64::try_from(total).unwrap_or(u64::MAX));
        Ok(FlowsToolResult::Flows {
            context: None,
            from: request.from.clone(),
            to: request.to.clone(),
            flows,
            total,
            page: request.page,
            pages: total.map(|total| total.div_ceil(per_page).max(caller_pages)),
            several_targets,
            warnings,
        })
    }

    /// Logs what ended the walk of `request` before its page was full, and describes it.
    #[must_use]
    pub fn flow_bound(request: &FlowsToolParams, ends_at: Option<Instant>) -> RiftError {
        log_walk_end(request, ends_at);
        rift_error::errors::server::read_flows_bound()
            .from(&*SymbolReadErrorContext::endpoint(&request.from).detail)
            .page(request.page)
            .to(&*SymbolReadErrorContext::endpoint(&request.to).detail)
            .error()
    }

    /// Describes the refused endpoint `argument`, `from` or `to`, with closest names when it does
    /// not exist.
    #[must_use]
    pub fn flow_endpoint_error(
        &self,
        argument: &str,
        endpoint: &FlowEndpoint,
        reason: SymbolUnavailableReason,
    ) -> RiftError {
        endpoint_error(self, argument, endpoint, reason)
    }
}

/// The captured uses of the project for one walk, read until `ends_at`.
fn flow_evidence<'index>(
    index: &'index rift_index::WorkspaceIndex,
    context: &'index LocalContext,
    ends_at: Option<Instant>,
) -> Result<OccurrenceFlowEvidence<'index>, SymbolUnavailableReason> {
    #[cfg(test)]
    EVIDENCE_BUILDS.set(EVIDENCE_BUILDS.get() + 1);
    Ok(OccurrenceFlowEvidence::new(index, context)?.ending_at(ends_at))
}

/// The symbol addresses the start of a flow reaches, and the claims owned on the way.
fn flow_reach(
    evidence: &mut OccurrenceFlowEvidence<'_>,
    request: &FlowsToolParams,
) -> Result<
    (
        BTreeSet<rift_protocol::identity::SymbolAddress>,
        Vec<StoredOccurrence>,
    ),
    SymbolUnavailableReason,
> {
    use rift_provider::traversal::FlowEvidence as _;
    let mut pending = endpoint_visits(evidence, &request.from, request)?;
    let mut seen = BTreeSet::new();
    let mut addresses = BTreeSet::new();
    let mut uses = Vec::new();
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
        let owned = evidence
            .claims(&visit, rift_protocol::read::TraversalDirection::Out)?
            .records;
        pending.extend(owned.iter().map(|record| record.target.clone()));
        uses.extend(owned);
    }
    Ok((addresses, uses))
}

/// Whether `endpoint` selects an installed declaration that an earlier answer named. It exists
/// also where no claim of this read reaches it.
fn is_declared(claims: &ProviderClaims, endpoint: &FlowEndpoint) -> bool {
    let (symbol, source) = match endpoint {
        FlowEndpoint::Symbol(symbol) => (Some(symbol), None),
        FlowEndpoint::Source(source) => (None, Some(source)),
        FlowEndpoint::Selection(selected) => {
            let binding = selected.binding.as_ref();
            if binding.is_some_and(|binding| !binding.is_empty()) {
                return false;
            }
            (Some(&selected.fqdn), selected.source.as_ref())
        }
    };
    claims.declared.iter().any(|(address, declared)| {
        symbol.is_none_or(|symbol| symbol == address)
            && source.is_none_or(|source| {
                SymbolCandidatesParams::accepts_selected_source(source, declared)
            })
    })
}

fn select_endpoints(
    reads: &ReadService,
    evidence: &mut OccurrenceFlowEvidence<'_>,
    request: &FlowsToolParams,
    claims: &ProviderClaims,
    open: Option<TraversalDirection>,
) -> Result<(Vec<OccurrenceTarget>, FlowEnd), RiftError> {
    let incoming = open == Some(TraversalDirection::In);
    let mut starts = if incoming {
        Vec::new()
    } else {
        match endpoint_visits(evidence, &request.from, request) {
            Ok(starts) => starts,
            Err(SymbolUnavailableReason::NoResultsFound) if is_declared(claims, &request.from) => {
                Vec::new()
            }
            Err(reason) => return Err(endpoint_error(reads, "from", &request.from, reason)),
        }
    };
    if open == Some(TraversalDirection::Out) {
        return Ok((starts, FlowEnd::default()));
    }
    let ends = match endpoint_visits(evidence, &request.to, request) {
        Ok(ends) => ends,
        Err(SymbolUnavailableReason::NoResultsFound)
            if outside_symbol(&request.to).is_some() || is_declared(claims, &request.to) =>
        {
            Vec::new()
        }
        Err(reason) => return Err(endpoint_error(reads, "to", &request.to, reason)),
    };
    // A symbol the project does not hold can still be the last hop: a target accepted outside it.
    let external: BTreeSet<rift_protocol::identity::SymbolAddress> = if ends.is_empty() {
        outside_symbol(&request.to).into_iter().cloned().collect()
    } else {
        BTreeSet::new()
    };
    // The use of a library symbol also leads there when nothing told where it is declared.
    let by_name = external
        .first()
        .is_some_and(|symbol| reads.external_target_owner(symbol).is_some());
    let end = FlowEnd {
        candidates: ends.iter().map(|visit| visit.candidate.clone()).collect(),
        source: end_source(evidence, request, &ends),
        external,
        by_name,
    };
    if incoming {
        starts = if let Some(address) = end.external.first() {
            evidence
                .outside_visits(address)
                .map_err(|reason| endpoint_error(reads, "to", &request.to, reason))?
        } else {
            ends
        };
    }
    Ok((starts, end))
}

impl ReadService {
    fn accept_flow_request(
        &self,
        request: &FlowsToolParams,
        context: &LocalContext,
    ) -> Result<(), RiftError> {
        rift_protocol::mcp_flows::accept_flows_page(request.page, request.max_results)?;
        let served = self.served_revision()?;
        self.accept_revision(request.revision.as_ref())?;
        self.require_endpoint_syntax(&request.from)?;
        self.require_endpoint_syntax(&request.to)?;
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
        Ok(())
    }

    /// Reads the tool's selected endpoints with the original claims for graph projection.
    ///
    /// # Errors
    /// Returns the endpoint selection error or the reason traversal stopped.
    pub fn directed_flows(
        &self,
        request: &FlowsToolParams,
        claims: &ProviderClaims,
        retarget: impl Fn(StoredOccurrence) -> StoredOccurrence,
        ends_at: Option<Instant>,
        (open, written): (
            Option<TraversalDirection>,
            Option<rift_protocol::identity::SymbolAddress>,
        ),
        budget: traversal::FlowBudget,
    ) -> Result<traversal::RankedFlows, RiftError> {
        let context = self.local_context()?;
        let failure = |reason| walk_error(request, ends_at, reason);
        self.accept_flow_request(request, &context)?;
        let checks = budget.clone();
        let cancelled = || checks.charge(0).is_err();
        let mut evidence = flow_evidence(self.index(), &context, ends_at)
            .map_err(failure)?
            .guarded(budget, &cancelled)
            .with_claims(claims)
            .map_err(failure)?
            .with_outside_name(written)
            .with_retarget(&retarget);
        let (starts, end) = select_endpoints(self, &mut evidence, request, claims, open)?;
        let flows_max = usize::try_from(request.max_results).unwrap_or(usize::MAX);
        let skip = usize::try_from(request.page.saturating_sub(1))
            .unwrap_or(usize::MAX)
            .saturating_mul(flows_max);
        let filter = traversal::FlowFilter {
            direction: open.unwrap_or(TraversalDirection::Out),
            kinds: BTreeSet::from([rift_protocol::read::EdgeKind::Calls]),
        };
        let page = traversal::DirectedTraversal::read(
            starts,
            open.is_none().then_some(&end),
            &mut evidence,
            &filter,
        )
        .and_then(|walk| walk.page(FlowWalkLimits { flows_max, skip }, ends_at))
        .map_err(failure)?;
        if page.paths.is_empty() && !page.more && skip == 0 {
            accept_empty_end(self, request, claims, &end)?;
        }
        Ok(page)
    }
}

/// Selects both endpoints, then walks between them.
fn walk_endpoints(
    reads: &ReadService,
    evidence: &mut OccurrenceFlowEvidence<'_>,
    request: &FlowsToolParams,
    claims: &ProviderClaims,
    ends_at: Option<Instant>,
) -> Result<FlowWalk, RiftError> {
    let (starts, end) = select_endpoints(reads, evidence, request, claims, None)?;
    let flows_max = usize::try_from(request.max_results).unwrap_or(usize::MAX);
    let limits = FlowWalkLimits {
        flows_max,
        skip: usize::try_from(request.page.saturating_sub(1))
            .unwrap_or(usize::MAX)
            .saturating_mul(flows_max),
    };
    let walked = traversal::walk(
        starts,
        &end,
        evidence,
        limits,
        &traversal::FlowFilter::outgoing(),
        ends_at,
    )
    .map_err(|reason| walk_error(request, ends_at, reason))?;
    if walked.total.is_none() {
        log_walk_end(request, ends_at);
    }
    if walked.total == Some(0) {
        accept_empty_end(reads, request, claims, &end)?;
    }
    Ok(walked)
}

fn accept_empty_end(
    reads: &ReadService,
    request: &FlowsToolParams,
    claims: &ProviderClaims,
    end: &FlowEnd,
) -> Result<(), RiftError> {
    // No flow into a symbol outside the project is an answer: the project cannot tell whether
    // that symbol exists. A name in a module the project declares is a missing symbol.
    if let Some(symbol) = end.external.first()
        && !end.by_name
        && !is_declared(claims, &request.to)
    {
        if reads.declares_first_module(symbol)? {
            return Err(endpoint_error(
                reads,
                "to",
                &request.to,
                SymbolUnavailableReason::NoResultsFound,
            ));
        }
        // A missing module can itself be the result of an unreadable manifest.
        if let Some(error) = unreadable_endpoint(reads, &request.to)? {
            return Err(error);
        }
    }
    Ok(())
}

/// The place a flow to `ends` stops at, when `request.to` names a source. An end that its
/// address alone selects needs none, and is reached as by that address: also at a callable
/// scope inside it, and by a use that names no place, as of a file module without
/// declarations.
fn end_source(
    evidence: &mut OccurrenceFlowEvidence<'_>,
    request: &FlowsToolParams,
    ends: &[OccurrenceTarget],
) -> Option<rift_protocol::identity::SourceAddress> {
    request.to.source()?;
    let end = ends.first()?;
    if end.scope.is_some() {
        return end.scope.clone();
    }
    let by_address = endpoint_selection(request, end.symbol.clone(), None, None);
    match evidence.symbol_visits(&by_address).as_deref() {
        Ok([only]) if only == end => None,
        _ => end.source.clone(),
    }
}

/// The failure of a walk: the bound it reached before the page was full, else the read error
/// for `reason`.
fn walk_error(
    request: &FlowsToolParams,
    ends_at: Option<Instant>,
    reason: SymbolUnavailableReason,
) -> RiftError {
    if reason != SymbolUnavailableReason::ResultBound {
        return reason.read_error(
            "flows",
            &SymbolReadErrorContext::new("flow occurrence claims"),
        );
    }
    ReadService::flow_bound(request, ends_at)
}

/// Logs what ended a walk before it counted every flow.
fn log_walk_end(request: &FlowsToolParams, ends_at: Option<Instant>) {
    let cause = if ends_at.is_some_and(|ends_at| Instant::now() >= ends_at) {
        "read deadline"
    } else {
        "step bound"
    };
    rift_tracing::info!(
        component = "flows",
        operation = "flows.walk",
        cause,
        steps_max = traversal::FLOW_STEPS_MAX,
        page = request.page,
        "the flow walk ended before it counted every flow"
    );
}

/// The symbol address of an end endpoint that selects a symbol by address alone.
fn outside_symbol(endpoint: &FlowEndpoint) -> Option<&rift_protocol::identity::SymbolAddress> {
    match endpoint {
        FlowEndpoint::Symbol(symbol) => Some(symbol),
        FlowEndpoint::Selection(_) | FlowEndpoint::Source(_) => None,
    }
}

/// The answer when occurrence evidence cannot be assembled: no flow when no static provider
/// published occurrences, else the read error for `reason`.
fn unwalked(
    request: &FlowsToolParams,
    reason: SymbolUnavailableReason,
) -> Result<FlowsToolResult, RiftError> {
    if reason != SymbolUnavailableReason::NoResultsFound {
        return Err(reason.read_error(
            "flows",
            &SymbolReadErrorContext::new("static occurrence publication"),
        ));
    }
    Ok(FlowsToolResult::Flows {
        context: None,
        from: request.from.clone(),
        to: request.to.clone(),
        flows: Vec::new(),
        total: Some(0),
        page: request.page,
        pages: Some(0),
        several_targets: Vec::new(),
        warnings: Vec::new(),
    })
}

/// The refusal of `endpoint` when it points into a file or folder that this process may not
/// open, or can be in a crate whose `Cargo.toml` has a syntax error: whether it exists is then
/// not known.
fn unreadable_endpoint(
    reads: &ReadService,
    endpoint: &FlowEndpoint,
) -> Result<Option<RiftError>, RiftError> {
    let place = match endpoint {
        FlowEndpoint::Symbol(symbol) => reads.unreadable_symbol(symbol)?,
        FlowEndpoint::Selection(selected) => reads.unreadable_symbol(&selected.fqdn)?,
        FlowEndpoint::Source(source) => {
            let path = super::source_bytes::publication_path(source).ok();
            path.and_then(|path| reads.workspace_index().denied_place_at(&path))
                .and_then(super::symbol::unreadable_entry)
        }
    };
    Ok(place.map(|place| {
        if !place.other_manifests.is_empty() {
            return errors::server::read_manifest_ambiguous()
                .detail(place.to_string())
                .error();
        }
        let path = rift_core::excerpt(&place.path);
        match place.line {
            Some(line) => errors::server::read_manifest_unreadable()
                .entry(place.kind.as_str())
                .path(path)
                .line(line)
                .error(),
            None => errors::server::read_permission_denied()
                .entry(place.kind.as_str())
                .path(path)
                .reason(UnreadablePlace::REASON)
                .error(),
        }
    }))
}

fn endpoint_error(
    reads: &ReadService,
    argument: &str,
    endpoint: &FlowEndpoint,
    reason: SymbolUnavailableReason,
) -> RiftError {
    let context = SymbolReadErrorContext::endpoint(endpoint);
    if reason != SymbolUnavailableReason::NoResultsFound {
        return reason.read_error("flows", &context);
    }
    if let FlowEndpoint::Source(source) = endpoint
        && super::source_bytes::publication_path(source)
            .is_ok_and(|path| reads.workspace_index().file(&path).is_some())
    {
        let detail = format!(
            "`{argument}` {} is not the exact source of a declaration",
            context.detail
        );
        return reason.read_error("flows", &SymbolReadErrorContext::new(&detail));
    }
    match unreadable_endpoint(reads, endpoint) {
        Ok(None) => {}
        Ok(Some(error)) | Err(error) => return error,
    }
    let mut detail = format!("`{argument}` {} does not exist", context.detail);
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
        let closest = super::symbol::closest_symbols(
            symbol,
            super::symbol::ClosestScope::Module,
            view.established_identities(),
        );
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

/// The candidates of `fqdn` one endpoint of `request` selects.
fn endpoint_selection(
    request: &FlowsToolParams,
    fqdn: rift_protocol::identity::SymbolAddress,
    source: Option<rift_protocol::identity::SourceAddress>,
    binding: Option<SymbolBinding>,
) -> SymbolCandidatesParams {
    SymbolCandidatesParams {
        fqdn,
        revision: request.revision.clone(),
        source,
        binding,
        include: BTreeSet::new(),
        page: 1,
        max_results: rift_protocol::symbol_read::SYMBOL_MAX_RESULTS,
    }
}

/// The visits one endpoint selects.
fn endpoint_visits(
    evidence: &mut OccurrenceFlowEvidence<'_>,
    endpoint: &FlowEndpoint,
    request: &FlowsToolParams,
) -> Result<Vec<OccurrenceTarget>, SymbolUnavailableReason> {
    let visits = match endpoint {
        FlowEndpoint::Symbol(fqdn) => {
            evidence.symbol_visits(&endpoint_selection(request, fqdn.clone(), None, None))?
        }
        FlowEndpoint::Source(source) => evidence.source_visits(source)?,
        FlowEndpoint::Selection(selected) => evidence.symbol_visits(&endpoint_selection(
            request,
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
    lines: &mut FileLines,
) -> CandidateFlowStep {
    let choices = evidence.choices(&step.visit);
    let source = step
        .visit
        .scope
        .clone()
        .or_else(|| step.visit.source.clone());
    let (path, line) = place(index, step.visit.source.as_ref().or(source.as_ref()), lines);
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
        release: None,
    }
}

/// The project path of a local declaration source, and the line its range starts on when the
/// index holds the file.
fn place(
    index: &rift_index::WorkspaceIndex,
    source: Option<&rift_protocol::identity::SourceAddress>,
    lines: &mut FileLines,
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
        .and_then(|(file, range)| {
            let at = file.decoded_range(range)?;
            Some(lines.line(path, file.source(), at.start))
        });
    (Some(rift_protocol::read::ProjectPath(path.clone())), line)
}

/// The symbols on `page` whose calls stopped the walk with several possible targets, each with
/// its count of such calls, in address order, and the pages they fill: zero when they fit on
/// one. Ambiguity of other relations is not a call.
fn several_targets(walked: &FlowWalk, page: u64, per_page: u64) -> (Vec<SeveralTargets>, u64) {
    let mut calls = std::collections::BTreeMap::<_, u64>::new();
    for caller in walked
        .stopped
        .iter()
        .filter_map(traversal::StoppedOccurrence::ambiguous_caller)
    {
        *calls.entry(caller.clone()).or_default() += 1;
    }
    let pages = u64::try_from(calls.len())
        .unwrap_or(u64::MAX)
        .div_ceil(per_page);
    let skip = page.saturating_sub(1).saturating_mul(per_page);
    let listed = calls
        .into_iter()
        .skip(usize::try_from(skip).unwrap_or(usize::MAX))
        .take(usize::try_from(per_page).unwrap_or(usize::MAX))
        .map(|(symbol, calls)| SeveralTargets { symbol, calls })
        .collect();
    (listed, if pages > 1 { pages } else { 0 })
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
    use super::{FlowsToolParams, FlowsToolResult, SymbolUnavailableReason, unwalked, walk_error};

    #[test]
    fn no_published_occurrences_answer_no_flow() -> Result<(), Box<dyn std::error::Error>> {
        let request: FlowsToolParams = serde_json::from_value(serde_json::json!({
            "from": "rift://symbol/javascript/flow#entry",
            "to": "rift://symbol/javascript/flow#finish",
        }))?;
        let answer = unwalked(&request, SymbolUnavailableReason::NoResultsFound)?;
        assert!(answer.is_valid_for_request(&request), "{answer:?}");
        assert!(
            matches!(answer, FlowsToolResult::Flows { total: Some(0), .. }),
            "{answer:?}"
        );
        let error = unwalked(&request, SymbolUnavailableReason::CorruptPublication)
            .expect_err("a corrupt publication fails");
        assert_eq!(
            error.slug(),
            rift_error::errors::server::read_corrupt_publication::SLUG
        );
        Ok(())
    }

    #[test]
    fn a_walk_that_did_not_fill_its_page_names_the_pair_and_the_way_out()
    -> Result<(), Box<dyn std::error::Error>> {
        let request: FlowsToolParams = serde_json::from_value(serde_json::json!({
            "from": "rift://symbol/javascript/flow#entry",
            "to": "rift://symbol/javascript/flow#finish",
            "page": 3,
        }))?;
        let error = walk_error(&request, None, SymbolUnavailableReason::ResultBound);
        assert_eq!(
            error.slug(),
            rift_error::errors::server::read_flows_bound::SLUG
        );
        assert_eq!(
            error.message(),
            "the walk from rift://symbol/javascript/flow#entry to \
             rift://symbol/javascript/flow#finish stopped before it filled page 3"
        );
        assert_eq!(
            error.action(),
            "choose a `from` and a `to` that are closer together, or lower `max_results` or `page`"
        );
        let other = walk_error(&request, None, SymbolUnavailableReason::CorruptPublication);
        assert_eq!(
            other.slug(),
            rift_error::errors::server::read_corrupt_publication::SLUG
        );
        Ok(())
    }
}
