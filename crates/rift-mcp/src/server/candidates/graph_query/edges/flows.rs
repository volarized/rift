//! Candidate-bound ranked flow acquisition and result paging.

use super::{RequestDeadline, ResolvedWorkspace, RiftMcp};
use rift_error::RiftError;
use rift_index::{OccurrenceFlowEvidence, ProviderClaims};
use rift_protocol::identity::SymbolAddress;
use rift_protocol::mcp_flows::{FlowEndpoint, FlowsToolParams};
use rift_protocol::read::TraversalDirection;
use rift_protocol::read::{ReadWarning, SearchHitTarget, SearchResult};
use rift_provider::traversal::{FlowWalkLimits, RankedSeed, RankedTraversal};
use rift_search::sparql::{QueryFlows, RetrievalSelection};
use std::collections::BTreeSet;

pub(in super::super) struct FlowAcquisition<'request> {
    server: &'request RiftMcp,
    resolved: &'request ResolvedWorkspace,
    deadline: RequestDeadline,
}

pub(in super::super) struct AcquiredFlows {
    flows: QueryFlows,
    pub(in super::super) publication: rift_protocol::context::PublicationAgreement,
}

impl<'request> FlowAcquisition<'request> {
    pub(in super::super) fn new(
        server: &'request RiftMcp,
        resolved: &'request ResolvedWorkspace,
        deadline: RequestDeadline,
    ) -> Self {
        Self {
            server,
            resolved,
            deadline,
        }
    }

    pub(in super::super) async fn directed(
        &self,
        selection: &RetrievalSelection,
        anchor: &SymbolAddress,
    ) -> Result<AcquiredFlows, RiftError> {
        let limit = selection.flow_limit.expect("a flow service has a limit");
        let page = selection.flow_page;
        let max_results = u64::try_from(limit).unwrap_or(u64::MAX);
        rift_protocol::mcp_flows::accept_flows_page(page, max_results)?;
        let open = match (&selection.flow_from, &selection.flow_to) {
            (Some(_), Some(_)) => None,
            (Some(_), None) => Some(TraversalDirection::Out),
            _ => Some(TraversalDirection::In),
        };
        let mut params = FlowsToolParams {
            from: FlowEndpoint::Symbol(selection.flow_from.as_ref().unwrap_or(anchor).clone()),
            to: FlowEndpoint::Symbol(selection.flow_to.as_ref().unwrap_or(anchor).clone()),
            context: rift_protocol::identity::SymbolNamespace::Local,
            registry: None,
            revision: None,
            page,
            max_results,
        };
        let ends_at = self
            .deadline
            .walk_end(self.resolved.capture_elapsed)
            .into_std();
        let token = crate::blocking::flow_token();
        let _guard = token.clone().drop_guard();
        let budget = rift_provider::traversal::FlowBudget::new(
            rift_search::sparql::COMPUTED_BYTES_MAX,
            move || token.is_cancelled() || std::time::Instant::now() >= ends_at,
        );
        let (claims, standard) = if self.resolved.published.serves_git_files() {
            params.revision = Some(self.resolved.published.reads.served_revision()?);
            Default::default()
        } else {
            self.server
                .flow_evidence(self.resolved, &params, self.deadline, open, budget.clone())
                .await?
        };
        let publication = standard.publication.clone();
        let written = selection
            .flow_to
            .as_ref()
            .and_then(|_| standard.select_flow_end(&mut params.to));
        let reads = std::sync::Arc::clone(&self.resolved.published.reads);
        let prepare = crate::blocking::flow_uses(reads.workspace_index_handle(), ends_at, &params);
        let flows = self
            .server
            .lanes
            .read
            .run_prepared_while_awaited("directed flow claims", prepare, move |awaited| {
                if awaited.is_cancelled() {
                    return rift_error::errors::server::read_cancelled().fail();
                }
                reads.directed_flows(
                    &params,
                    &claims,
                    |record| standard.apply_owned(record),
                    Some(ends_at),
                    (open, written),
                    budget,
                )
            })
            .await
            .map_err(|error| self.late(error))?;
        Ok(AcquiredFlows { flows, publication })
    }

    pub(in super::super) async fn acquire(
        &self,
        ranked: &SearchResult,
        limit: usize,
        page: u64,
    ) -> Result<AcquiredFlows, RiftError> {
        let seeds = ranked
            .results
            .iter()
            .filter_map(|hit| {
                let SearchHitTarget::Symbol { symbol } = &hit.hit else {
                    return None;
                };
                Some((symbol.fqdn.clone()?, hit.score?))
            })
            .collect::<Vec<_>>();

        let ends_at = self.deadline.at().into_std();
        let mut claims = ProviderClaims::default();
        let mut acquired = BTreeSet::new();
        let traversal = loop {
            let seeds = seeds.clone();
            let claims_read = claims.clone();
            let reads = std::sync::Arc::clone(&self.resolved.published.reads);
            let index = reads.workspace_index_handle();
            let prepare =
                crate::blocking::shared_uses(index, self.server.validation.cancellation.clone());
            let traversal = self
                .server
                .lanes
                .read
                .run_prepared_while_awaited("ranked candidate claims", prepare, move |_| {
                    let failure = flow_failure;
                    let context = reads.local_context()?;
                    let mut evidence =
                        OccurrenceFlowEvidence::new(reads.workspace_index(), &context)
                            .and_then(|evidence| {
                                evidence.ending_at(Some(ends_at)).with_claims(&claims_read)
                            })
                            .map_err(failure)?;
                    let mut selected = Vec::new();
                    for (symbol, score) in seeds {
                        selected.extend(
                            evidence
                                .fqdn_visits(&symbol)
                                .map_err(failure)?
                                .into_iter()
                                .map(|visit| RankedSeed { visit, score }),
                        );
                    }
                    RankedTraversal::read(selected, &mut evidence).map_err(failure)
                })
                .await
                .map_err(|error| self.late(error))?;
            let addresses = traversal
                .inputs()
                .filter(|address| !acquired.contains(*address))
                .cloned()
                .collect::<BTreeSet<_>>();
            if addresses.is_empty() || self.resolved.published.serves_git_files() {
                break traversal;
            }
            acquired.extend(addresses.iter().cloned());
            let requests = addresses
                .into_iter()
                .map(super::claims::flow_request)
                .collect::<Vec<_>>();
            let added = self
                .server
                .provider_claims(
                    self.resolved,
                    &requests,
                    &[
                        rift_protocol::read::TraversalDirection::Out,
                        rift_protocol::read::TraversalDirection::In,
                    ],
                    self.deadline.at(),
                )
                .await?;
            if added.rows.is_empty() {
                break traversal;
            }
            claims.rows.extend(added.rows);
            for (provider, covered) in added.coverage {
                *claims.coverage.entry(provider).or_insert(true) &= covered;
            }
        };
        let flows = self
            .server
            .lanes
            .read
            .run("ranked flow page", move || {
                flow_page(&traversal, limit, page)
            })
            .await?;
        Ok(AcquiredFlows {
            flows,
            publication: rift_protocol::context::PublicationAgreement::default(),
        })
    }

    /// The failure of a walk: the time limit of the query once that has passed, else `error`.
    fn late(&self, error: RiftError) -> RiftError {
        if self.deadline.is_spent() {
            return super::super::deadline_failure(self.deadline.budget());
        }
        error
    }
}

fn flow_page(
    traversal: &RankedTraversal,
    limit: usize,
    page: u64,
) -> Result<QueryFlows, RiftError> {
    rift_protocol::mcp_flows::accept_flows_page(page, u64::try_from(limit).unwrap_or(u64::MAX))?;
    let skip = usize::try_from(page.saturating_sub(1))
        .unwrap_or(usize::MAX)
        .saturating_mul(limit);
    let limits = FlowWalkLimits {
        flows_max: limit,
        skip,
    };
    traversal.page(limits).map_err(flow_failure)
}

impl AcquiredFlows {
    pub(in super::super) fn finish(self, warnings: &mut Vec<ReadWarning>) -> QueryFlows {
        if !self.flows.covered || !self.flows.stopped.is_empty() {
            warnings.push(ReadWarning::EdgeCoverageMissing {
                kinds: vec![rift_protocol::read::EdgeKind::Calls],
                detail: "the flow walk met unanswered or competing claims".to_owned(),
            });
        }
        self.flows
    }
}

fn flow_failure(reason: rift_protocol::symbol_read::SymbolUnavailableReason) -> RiftError {
    reason.read_error(
        "ranked flows",
        &rift_protocol::symbol_read::SymbolReadErrorContext::new("ranked flow occurrence claims"),
    )
}
