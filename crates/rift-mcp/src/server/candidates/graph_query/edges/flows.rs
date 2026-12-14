//! Candidate-bound ranked flow acquisition and result paging.

use super::{RequestDeadline, ResolvedWorkspace, RiftMcp};
use rift_error::RiftError;
use rift_index::{OccurrenceFlowEvidence, ProviderClaims};
use rift_protocol::read::{ReadWarning, SearchHitTarget, SearchResult};
use rift_provider::traversal::{FlowWalkLimits, RankedSeed, RankedTraversal};
use rift_search::sparql::QueryFlows;
use std::collections::BTreeSet;

pub(in super::super) struct FlowAcquisition<'request> {
    server: &'request RiftMcp,
    resolved: &'request ResolvedWorkspace,
    deadline: RequestDeadline,
}

pub(in super::super) struct AcquiredFlows {
    flows: QueryFlows,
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
        let mut claims = ProviderClaims::default();
        let mut acquired = BTreeSet::new();
        let traversal = loop {
            let seeds = seeds.clone();
            let claims_read = claims.clone();
            let reads = std::sync::Arc::clone(&self.resolved.published.reads);
            let traversal = self
                .server
                .blocking
                .run("ranked candidate claims", move || {
                    let context = reads.local_context()?;
                    let mut evidence =
                        OccurrenceFlowEvidence::new(reads.workspace_index(), &context)
                            .and_then(|evidence| evidence.with_claims(&claims_read))
                            .map_err(flow_failure)?;
                    let mut selected = Vec::new();
                    for (symbol, score) in seeds {
                        selected.extend(
                            evidence
                                .fqdn_visits(&symbol)
                                .map_err(flow_failure)?
                                .into_iter()
                                .map(|visit| RankedSeed { visit, score }),
                        );
                    }
                    RankedTraversal::read(selected, &mut evidence).map_err(flow_failure)
                })
                .await?;
            let addresses = traversal
                .inputs()
                .filter(|address| !acquired.contains(*address))
                .cloned()
                .collect::<BTreeSet<_>>();
            if addresses.is_empty() {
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
            .blocking
            .run("ranked flow page", move || {
                let mut cursor = None;
                for current in 1..=page {
                    let mut flows = traversal
                        .page(FlowWalkLimits {
                            flows_max: limit,
                            cursor: cursor.as_deref(),
                        })
                        .map_err(flow_failure)?;
                    if current == page {
                        return Ok(flows);
                    }
                    if flows.next_cursor.is_none() {
                        flows.paths.clear();
                        return Ok(flows);
                    }
                    cursor = flows.next_cursor;
                }
                Err(flow_failure(
                    rift_protocol::symbol_read::SymbolUnavailableReason::Selection,
                ))
            })
            .await?;
        Ok(AcquiredFlows { flows })
    }
}

impl AcquiredFlows {
    pub(in super::super) fn finish(self, warnings: &mut Vec<ReadWarning>) -> (QueryFlows, bool) {
        let partial = !self.flows.covered || !self.flows.stopped.is_empty();
        if partial {
            warnings.push(ReadWarning::EdgeCoverageMissing {
                kinds: vec![rift_protocol::read::EdgeKind::Calls],
                detail: "the ranked flow walk met unanswered or competing claims".to_owned(),
            });
        }
        (self.flows, partial)
    }
}

fn flow_failure(reason: rift_protocol::symbol_read::SymbolUnavailableReason) -> RiftError {
    rift_error::errors::server::read_unavailable()
        .operation("ranked flows")
        .detail(format!("{reason:?}"))
        .error()
}
