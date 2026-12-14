//! Language engine and server claims of one edges read, at the inventory boundary.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rift_error::RiftError;
use rift_index::ProviderClaims;
use rift_protocol::identity::{SymbolAddress, SymbolFqdn};
use rift_protocol::index::StoredEdge;
use rift_protocol::read::{EdgeKind, EdgeProvider, TraversalDirection};

use super::super::super::super::{ResolvedWorkspace, RiftMcp};

/// Kinds a language engine answers from its inventory, apart from calls and references.
const INVENTORY_KINDS: [EdgeKind; 3] = [EdgeKind::Extends, EdgeKind::Implements, EdgeKind::HasType];

impl RiftMcp {
    /// Reads the calls, references, heritage and type claims the language engine serving
    /// each of `addresses` makes in `directions` for the candidates of that address, with each original row at its
    /// physical occurrence. A claim the engine could not establish leaves its provider
    /// uncovered and is logged as an operator warning.
    pub(in crate::server) async fn provider_claims(
        &self,
        resolved: &ResolvedWorkspace,
        addresses: &[SymbolAddress],
        directions: &[TraversalDirection],
        end: tokio::time::Instant,
    ) -> Result<ProviderClaims, RiftError> {
        let mut claims = ProviderClaims::default();
        if resolved.stale.is_some() {
            return Ok(claims);
        }
        let engines = self.engine_pool_for(&resolved.published).await;
        let addresses = addresses
            .iter()
            .filter(|address| engines.engine_for(&address.language()).is_some())
            .cloned()
            .collect::<Vec<_>>();
        if addresses.is_empty() {
            return Ok(claims);
        }
        let reads = Arc::clone(&resolved.published.reads);
        let served = self
            .blocking
            .run("edge claim owners", move || {
                let mut owners = BTreeSet::new();
                for address in &addresses {
                    let catalog = reads.workspace_index().symbol_candidates(address)?;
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
            .blocking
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
                    match answer {
                        Ok((complete, answer)) => {
                            claims.contributions.extend(answer.contributions);
                            admit(&mut coverage, complete, &answer.rows);
                            claims.rows.extend(answer.rows);
                        }
                        Err(error) => uncovered(&mut coverage, fqdn, error)?,
                    }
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
        fqdn: &SymbolFqdn,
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
                        contributions: calls.contributions,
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
    fqdn: &SymbolFqdn,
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

fn uncovered(
    coverage: &mut BTreeMap<EdgeProvider, bool>,
    fqdn: &SymbolFqdn,
    error: RiftError,
) -> Result<(), RiftError> {
    if !super::super::lacks_coverage(&error) {
        return Err(error);
    }
    rift_tracing::warn!(
        component = "mcp",
        operation = "read.edges",
        symbol = %fqdn,
        error = %error,
        "the language engine did not answer this edges read"
    );
    for covered in coverage.values_mut() {
        *covered = false;
    }
    Ok(())
}
