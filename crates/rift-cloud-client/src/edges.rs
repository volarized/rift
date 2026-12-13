//! Candidate occurrence reads through the bounded global transport.

use rift_error::RiftError;
use rift_protocol::edge_read::{EdgeBounds, EdgeFeature};

use crate::{GlobalClient, contract, failure, response};

/// Accepted operation bounds supplied by the shared query acquisition owner.
#[derive(Clone, Copy, Debug)]
pub struct EdgeReadLimits {
    /// Most HTTP pages acquired for this batch.
    pub requests_max: u64,
    /// Most original edge records retained across all pages.
    pub records_max: u64,
    /// Most serialized edge bytes retained across all pages.
    pub bytes_max: u64,
}

impl GlobalClient {
    /// Reads the exact direction and kinds supported by the advertised reader.
    ///
    /// # Errors
    /// Returns invalid response metadata for duplicate directions, empty or repeated kinds.
    pub fn edge_features(
        capabilities: &crate::Capabilities,
    ) -> Result<Vec<EdgeFeature>, RiftError> {
        let supported = capabilities
            .edge_features
            .iter()
            .map(|operation| {
                serde_json::from_value::<EdgeFeature>(serde_json::json!({
                    "direction": operation.direction,
                    "kinds": operation.kinds,
                }))
                .map(|mut selected| {
                    selected.bounds = operation.bounds.as_ref().map(|bounds| EdgeBounds {
                        max_ids: bounds.max_ids,
                        max_kinds: bounds.max_kinds,
                        max_edges: bounds.max_edges,
                        max_occurrences: bounds.max_occurrences,
                        max_symbols: bounds.max_symbols,
                        max_sources: bounds.max_sources,
                    });
                    selected
                })
                .map_err(|_| invalid("edge capabilities are invalid"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        if supported.len() > 2 {
            return Err(invalid("edge capabilities repeat a direction"));
        }
        if !supported.is_empty() && !crate::supports_feature(capabilities, crate::Feature::Edges) {
            return Err(invalid(
                "edge operation metadata differs from the advertised feature",
            ));
        }
        for (index, operation) in supported.iter().enumerate() {
            if operation.kinds.is_empty()
                || operation.bounds.as_ref().is_some_and(|bounds| {
                    [
                        bounds.max_ids,
                        bounds.max_kinds,
                        bounds.max_edges,
                        bounds.max_occurrences,
                        bounds.max_symbols,
                        bounds.max_sources,
                    ]
                    .contains(&0)
                })
                || supported[..index]
                    .iter()
                    .any(|previous| previous.direction == operation.direction)
                || operation
                    .kinds
                    .iter()
                    .enumerate()
                    .any(|(position, kind)| operation.kinds[..position].contains(kind))
            {
                return Err(invalid(
                    "edge capabilities repeat or omit a required selection",
                ));
            }
        }
        Ok(supported)
    }

    /// Intersects the accepted local counts with the advertised raw operation bounds.
    ///
    /// # Errors
    /// Returns unsupported when the exact raw operation or its count policy is absent.
    pub fn edge_bounds(
        &self,
        capabilities: &crate::Capabilities,
        direction: rift_protocol::read::TraversalDirection,
        kinds: &[rift_protocol::read::EdgeKind],
    ) -> Result<EdgeBounds, RiftError> {
        let selected = Self::edge_features(capabilities)?
            .into_iter()
            .find(|operation| {
                operation.direction == direction
                    && kinds.iter().all(|kind| operation.kinds.contains(kind))
            });
        let bounds = selected
            .and_then(|operation| operation.bounds)
            .ok_or_else(|| {
                rift_error::errors::server::read_unsupported()
                    .capability("global edge operation with advertised count bounds")
                    .error()
            })?;
        // A local usize above u64::MAX cannot restrict an advertised u64 count.
        let count = |remote: u64, local: usize| {
            u64::try_from(local).map_or(remote, |local| remote.min(local))
        };
        let config = &self.inner.config;
        Ok(EdgeBounds {
            max_ids: count(bounds.max_ids, config.max_ids),
            max_kinds: count(bounds.max_kinds, config.max_kinds),
            max_edges: count(bounds.max_edges, config.max_edges),
            max_occurrences: count(bounds.max_occurrences, config.max_occurrences),
            max_symbols: count(bounds.max_symbols, config.max_symbols),
            max_sources: count(bounds.max_sources, config.max_sources),
        })
    }

    /// Reads candidate occurrences under the request's selected publication.
    ///
    /// # Errors
    /// Returns request, capability, transport or response validation failures.
    pub async fn edges_with_evidence(
        &self,
        request: &rift_protocol::mcp_edges::EdgesParams,
    ) -> Result<
        rift_protocol::context::PublicationRead<rift_protocol::mcp_edges::EdgesResult>,
        RiftError,
    > {
        if !(1..=rift_protocol::symbol_read::SYMBOL_MAX_RESULTS).contains(&request.max_results)
            || request.page == 0
        {
            return Err(failure::request_invalid(
                "edges",
                "page",
                "candidate page exceeds its bound",
            ));
        }
        let capabilities = self.capabilities().await?;
        crate::require_feature(&capabilities, crate::Feature::Edges)?;
        for direction in request.directions() {
            let features = Self::edge_features(&capabilities)?;
            let selected = features
                .iter()
                .find(|feature| feature.direction == direction)
                .ok_or_else(|| invalid("the selected direction is unavailable"))?;
            let bounds = self.edge_bounds(&capabilities, direction, &selected.kinds)?;
            if request.fqdn.as_slice().len() as u64 > bounds.max_ids {
                return Err(failure::request_invalid(
                    "edges",
                    "fqdn",
                    "subject count exceeds the advertised bound",
                ));
            }
        }
        let body = crate::serialize_body(request, self.inner.config.max_request)?;
        crate::validate_body_for_capabilities(&body, &capabilities, self.inner.config.max_request)?;
        let raw = self
            .request(
                contract::Endpoint::Edges,
                Some(body),
                crate::active_response_body_bytes_max(
                    &capabilities,
                    self.inner.config.max_response,
                ),
            )
            .await;
        let parsed = self.observed(raw.and_then(response::edges)).await?;
        let valid = request
            .revision
            .as_ref()
            .is_none_or(|revision| match revision.point() {
                rift_protocol::revision::RevisionPoint::Reference(_) => matches!(
                    parsed.value.revision.point(),
                    rift_protocol::revision::RevisionPoint::Commit(_)
                ),
                _ => revision == &parsed.value.revision,
            })
            && valid_occurrences(&parsed.value, request.include.unwrap_or_default().providers)
            && parsed.value.is_valid_for_request(request)
            && parsed.value.symbols.iter().all(|entry| match entry {
                rift_protocol::mcp_edges::SymbolEdgesResult::Unavailable { reason, .. } => {
                    crate::symbol::PUBLIC_SYMBOL_REASONS.contains(reason)
                }
                rift_protocol::mcp_edges::SymbolEdgesResult::Candidates { .. } => true,
            });
        if !valid {
            return self
                .observed(Err(failure::response_invalid(
                    "edges",
                    "body",
                    "candidate occurrences differ from their selection",
                    Some(parsed.meta.status),
                )))
                .await;
        }
        if parsed.value.symbols.iter().any(|entry| {
            matches!(
                entry,
                rift_protocol::mcp_edges::SymbolEdgesResult::Unavailable {
                    reason: rift_protocol::symbol_read::SymbolUnavailableReason::NoResultsFound,
                    ..
                }
            )
        }) {
            rift_tracing::warn!(
                component = "global",
                operation = "edges",
                "the edge read has no established answer"
            );
        }
        Ok(rift_protocol::context::PublicationRead {
            value: parsed.value,
            evidence: parsed.evidence,
        })
    }
}

fn invalid(detail: &str) -> RiftError {
    failure::response_invalid("edges", "capabilities", detail, None)
}

fn valid_occurrences(result: &rift_protocol::mcp_edges::EdgesResult, providers: bool) -> bool {
    result.symbols.iter().all(|result| match result {
        rift_protocol::mcp_edges::SymbolEdgesResult::Unavailable { .. } => true,
        rift_protocol::mcp_edges::SymbolEdgesResult::Candidates { candidates, .. } => candidates
            .iter()
            .flat_map(|candidate| &candidate.edges)
            .all(|edge| {
                (providers || edge.providers.is_empty())
                    && edge.entries.iter().all(|entry| {
                        (entry.range.is_some() || entry.source.is_some())
                            && entry
                                .range
                                .as_ref()
                                .is_none_or(|range| range.start <= range.end)
                            && entry.confidence.is_none_or(|confidence| {
                                entry.derivation == rift_protocol::read::EdgeDerivation::Heuristic
                                    && confidence.is_finite()
                                    && (0.0..=1.0).contains(&confidence)
                            })
                    })
            }),
    })
}
