//! Language engine and server claims of one edges read, at the inventory boundary.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rift_error::RiftError;
use rift_index::ProviderClaims;
use rift_protocol::identity::{SymbolAddress, SymbolFqdn};
use rift_protocol::read::{EdgeKind, EdgeProvider, TraversalDirection};

use super::super::super::super::{ResolvedWorkspace, RiftMcp};

/// Kinds a language engine answers from its inventory, apart from calls.
const INVENTORY_KINDS: [EdgeKind; 3] = [EdgeKind::Extends, EdgeKind::Implements, EdgeKind::HasType];

impl RiftMcp {
    /// Reads the claims the language engine serving each of `addresses` makes in
    /// `directions` for the candidates of that address, with each original row at its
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
                match Box::pin(rift_server::graph_calls(
                    &resolved.published.reads,
                    &engines,
                    &roots,
                    fqdn,
                    *direction,
                    end,
                ))
                .await
                {
                    Ok(calls) => {
                        admit(&mut coverage, calls.complete, &calls.edges);
                        claims.rows.extend(calls.edges);
                    }
                    Err(error) => uncovered(&mut coverage, fqdn, error)?,
                }
                for kind in INVENTORY_KINDS {
                    let seed = (*direction == TraversalDirection::Out).then_some(fqdn);
                    match Box::pin(self.inventory_for_kind(resolved, kind, seed, None, end)).await {
                        Ok(inventory) => {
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
                                .collect::<Vec<_>>();
                            admit(&mut coverage, !inventory.partial, &rows);
                            claims.rows.extend(rows);
                        }
                        Err(error) => uncovered(&mut coverage, fqdn, error)?,
                    }
                }
            }
        }
        claims.coverage = coverage;
        Ok(claims)
    }
}

fn admit(
    coverage: &mut BTreeMap<EdgeProvider, bool>,
    complete: bool,
    rows: &[rift_protocol::index::StoredEdge],
) {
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
