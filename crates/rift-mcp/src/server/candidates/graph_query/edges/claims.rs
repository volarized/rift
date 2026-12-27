//! Language engine and server claims of one edges read, at the inventory boundary.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rift_error::RiftError;
use rift_index::ProviderClaims;
use rift_protocol::identity::SymbolAddress;
use rift_protocol::index::StoredEdge;
use rift_protocol::read::{EdgeKind, EdgeProvider, TraversalDirection};
use rift_protocol::symbol_read::SymbolCandidatesParams;
use rift_protocol::symbol_read::SymbolUnavailableReason;

use super::super::super::super::{ResolvedWorkspace, RiftMcp};

/// Kinds a language engine answers from its inventory, apart from calls and references.
const INVENTORY_KINDS: [EdgeKind; 3] = [EdgeKind::Extends, EdgeKind::Implements, EdgeKind::HasType];

impl RiftMcp {
    /// Acquires engine claims of every input reachable from a flow's start. New engine
    /// targets join the next round; each address is acquired once.
    pub(in crate::server) async fn flow_provider_claims(
        &self,
        resolved: &ResolvedWorkspace,
        request: &rift_protocol::mcp_flows::FlowsToolParams,
        end: tokio::time::Instant,
    ) -> Result<ProviderClaims, RiftError> {
        let mut claims = ProviderClaims::default();
        let mut acquired = std::collections::BTreeSet::new();
        loop {
            let request = request.clone();
            let supplied = claims.clone();
            let reads = std::sync::Arc::clone(&resolved.published.reads);
            let inputs = self
                .lanes
                .read
                .run("flow inputs", move || {
                    Ok(reads.flow_inputs(&request, &supplied))
                })
                .await?;
            let inputs = match inputs {
                Ok(inputs) => inputs,
                Err(
                    SymbolUnavailableReason::NoResultsFound | SymbolUnavailableReason::Selection,
                ) => break,
                Err(reason) => {
                    return Err(reason.read_error(
                        "flows",
                        &rift_protocol::symbol_read::SymbolReadErrorContext::new(
                            "reachable flow occurrence claims",
                        ),
                    ));
                }
            };
            let addresses = inputs.difference(&acquired).cloned().collect::<Vec<_>>();
            if addresses.is_empty() {
                break;
            }
            acquired.extend(addresses.iter().cloned());
            let requests = addresses
                .iter()
                .cloned()
                .map(flow_request)
                .collect::<Vec<_>>();
            let next = self
                .provider_claims_by(
                    resolved,
                    &requests,
                    &[rift_protocol::read::TraversalDirection::Out],
                    end,
                )
                .await?;
            let added = !next.rows.is_empty();
            claims.rows.extend(next.rows);
            for (provider, covered) in next.coverage {
                *claims.coverage.entry(provider).or_insert(true) &= covered;
            }
            if !added {
                break;
            }
        }
        Ok(claims)
    }

    /// [`Self::provider_claims`], ended at `end`: the engines stop there on their own, but the
    /// comparison of the tree after them does not. A read that asks no engine waits for nothing,
    /// so it answers even when `end` is past.
    pub(in crate::server) async fn provider_claims_by(
        &self,
        resolved: &ResolvedWorkspace,
        requests: &[SymbolCandidatesParams],
        directions: &[TraversalDirection],
        end: tokio::time::Instant,
    ) -> Result<ProviderClaims, RiftError> {
        let claims = Box::pin(self.provider_claims(resolved, requests, directions, end));
        tokio::time::timeout_at(end, claims)
            .await
            .unwrap_or_else(|_elapsed| {
                Err(rift_error::errors::server::read_unavailable()
                    .operation("engine references")
                    .detail("the request readiness deadline elapsed")
                    .error())
            })
    }

    /// Reads language-engine and server claims for the candidates each request selects, in
    /// `directions`, retaining every original row at its physical occurrence. Engine failures
    /// propagate through the shared read deadline. An answer that leaves the engines out gets
    /// no claims, with the engines as not covering the read.
    pub(in crate::server) async fn provider_claims(
        &self,
        resolved: &ResolvedWorkspace,
        requests: &[SymbolCandidatesParams],
        directions: &[TraversalDirection],
        end: tokio::time::Instant,
    ) -> Result<ProviderClaims, RiftError> {
        let mut claims = ProviderClaims::default();
        if resolved.stale.is_some() {
            return Ok(claims);
        }
        let engines = self.engine_pool_for(&resolved.published).await;
        let requests = requests
            .iter()
            .filter(|request| engines.engine_for(&request.fqdn.language()).is_some())
            .cloned()
            .collect::<Vec<_>>();
        if requests.is_empty() {
            return Ok(claims);
        }
        if crate::server::engines_left_out() {
            claims.coverage.insert(EdgeProvider::Engine, false);
            return Ok(claims);
        }
        // Outside an answer that starts over there is nothing to note it in.
        let _ = crate::server::ANSWER_READS.try_with(|reads| {
            reads
                .asked_engine
                .store(true, std::sync::atomic::Ordering::Relaxed);
        });
        let reads = Arc::clone(&resolved.published.reads);
        let served = self
            .lanes
            .read
            .run("edge claim owners", move || {
                let mut owners = BTreeSet::new();
                for request in &requests {
                    let catalog = reads.workspace_index().symbol_candidates(request)?;
                    owners.extend(
                        catalog
                            .contributions()
                            .map(|member| member.identity().owner().clone()),
                    );
                }
                Ok(owners)
            })
            .await?;
        let reads = Arc::clone(&resolved.published.reads);
        let capture = Arc::clone(&engines);
        let roots = self
            .lanes
            .read
            .run("edge package roots", move || {
                Ok(rift_server::CalleeRoots::read(&reads, &capture))
            })
            .await?;
        let mut coverage = BTreeMap::from([(EdgeProvider::Engine, true)]);
        for fqdn in &served {
            for direction in directions {
                let answers = self
                    .direction_claims(resolved, (&engines, &roots), fqdn, *direction, end)
                    .await;
                for answer in answers {
                    let (complete, answer) = answer?;
                    admit(&mut coverage, complete, &answer.rows);
                    claims.rows.extend(answer.rows);
                }
            }
        }
        claims.coverage = coverage;
        Ok(claims)
    }

    /// The original rows of each engine read of `fqdn` in `direction`, with whether that
    /// read covered it.
    async fn direction_claims(
        &self,
        resolved: &ResolvedWorkspace,
        (engines, roots): (&rift_server::EnginePool, &rift_server::CalleeRoots),
        fqdn: &SymbolAddress,
        direction: TraversalDirection,
        end: tokio::time::Instant,
    ) -> Vec<Result<(bool, ProviderClaims), RiftError>> {
        let reads = &resolved.published.reads;
        let mut answers = Vec::new();
        answers.push(
            Box::pin(rift_server::graph_calls(
                reads, engines, roots, fqdn, direction, end,
            ))
            .await
            .map(|calls| {
                (
                    calls.complete,
                    ProviderClaims {
                        rows: calls.edges,
                        ..ProviderClaims::default()
                    },
                )
            }),
        );
        answers.push(match direction {
            TraversalDirection::In => Box::pin(rift_server::graph_references(
                reads,
                engines,
                fqdn,
                false,
                rift_server::EngineWalkDeadline::AdmitBefore(end),
            ))
            .await
            .map(|references| {
                (
                    references.complete,
                    ProviderClaims {
                        rows: references.edges,
                        ..ProviderClaims::default()
                    },
                )
            }),
            TraversalDirection::Out => {
                let occurrences = rift_search::sparql::OccurrenceSelection {
                    source: false,
                    enclosing: true,
                };
                Box::pin(self.inventory_for_kind(
                    resolved,
                    EdgeKind::References,
                    None,
                    Some(occurrences),
                    end,
                ))
                .await
                .map(|inventory| inventory_rows(&inventory, EdgeKind::References, fqdn, direction))
            }
        });
        for kind in INVENTORY_KINDS {
            let seed = (direction == TraversalDirection::Out).then_some(fqdn);
            answers.push(
                Box::pin(self.inventory_for_kind(resolved, kind, seed, None, end))
                    .await
                    .map(|inventory| inventory_rows(&inventory, kind, fqdn, direction)),
            );
        }
        answers
    }
}

/// The rows of `kind` an inventory holds for `fqdn` in `direction`, with its coverage.
fn inventory_rows(
    inventory: &super::InventoryRead,
    kind: EdgeKind,
    fqdn: &SymbolAddress,
    direction: TraversalDirection,
) -> (bool, ProviderClaims) {
    let rows = inventory
        .edge_facts
        .iter()
        .filter(|edge| {
            edge.kinds.contains(&kind)
                && match direction {
                    TraversalDirection::Out => &edge.from == fqdn,
                    TraversalDirection::In => &edge.to == fqdn,
                }
        })
        .cloned()
        .collect();
    (
        !inventory.partial,
        ProviderClaims {
            rows,
            ..ProviderClaims::default()
        },
    )
}

fn admit(coverage: &mut BTreeMap<EdgeProvider, bool>, complete: bool, rows: &[StoredEdge]) {
    for row in rows {
        coverage.entry(row.provider).or_insert(true);
    }
    for covered in coverage.values_mut() {
        *covered &= complete;
    }
}

/// Selects every candidate of a reached flow address.
pub(super) fn flow_request(address: SymbolAddress) -> SymbolCandidatesParams {
    SymbolCandidatesParams {
        fqdn: address,
        revision: None,
        source: None,
        binding: None,
        include: BTreeSet::new(),
        max_results: rift_protocol::symbol_read::SYMBOL_MAX_RESULTS,
        page: 1,
    }
}
