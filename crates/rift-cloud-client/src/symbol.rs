use crate::{
    Feature, GlobalClient, active_response_body_bytes_max, contract, failure, response,
    serialize_body, validate_body_for_capabilities,
};
use rift_error::RiftError;
use rift_protocol::{
    identity::{Registry, SymbolFqdn, SymbolNamespace},
    mcp_symbol::{SymbolsParams, SymbolsResult},
    read::{SourceKind, SourceLocationKind, SymbolOrigin},
    revision::Revision,
    symbol_read::SymbolSourceInclude,
};

/// Unavailability causes admitted by the public symbol transport.
pub(crate) const PUBLIC_SYMBOL_REASONS: [rift_protocol::symbol_read::SymbolUnavailableReason; 9] = {
    use rift_protocol::symbol_read::SymbolUnavailableReason as Reason;
    [
        Reason::ExactRelease,
        Reason::IndexPreparing,
        Reason::ReadFailed,
        Reason::CorruptPublication,
        Reason::NoResultsFound,
        Reason::ViewExpired,
        Reason::ViewContext,
        Reason::ResultBound,
        Reason::Selection,
    ]
};

impl GlobalClient {
    /// Reads independent symbol candidates with selected source metadata and publication evidence.
    ///
    /// # Errors
    /// Returns request, transport or response validation failures.
    ///
    /// # Cancel safety
    /// Cancellation drops the request without changing its publication.
    pub async fn symbols_with_evidence(
        &self,
        request: &SymbolsParams,
    ) -> Result<rift_protocol::context::PublicationRead<SymbolsResult>, RiftError> {
        if !self.inner.enabled {
            return Err(failure::configuration_invalid(
                "enabled",
                "global client disabled",
            ));
        }
        validate_request(request)?;
        let capabilities = self.capabilities().await?;
        if request
            .include
            .contains(&SymbolSourceInclude::Documentation)
        {
            crate::require_feature(&capabilities, Feature::SymbolDocumentation)?;
        }
        let body = serialize_body(request, self.inner.config.max_request)?;
        validate_body_for_capabilities(&body, &capabilities, self.inner.config.max_request)?;
        let raw = self
            .request(
                contract::Endpoint::Symbols,
                Some(body),
                active_response_body_bytes_max(&capabilities, self.inner.config.max_response),
            )
            .await;
        let raw = match raw {
            Ok(raw) => raw,
            Err(error) => return self.observed(Err(error)).await,
        };
        let response::Parsed {
            value,
            meta,
            evidence,
        } = match response::symbols(raw) {
            Ok(parsed) => parsed,
            Err(error) => return self.observed(Err(error)).await,
        };
        if !value.symbols.iter().all(|entry| match entry {
            rift_protocol::symbol_read::SymbolCandidatesResult::Unavailable { reason, .. } => {
                PUBLIC_SYMBOL_REASONS.contains(reason)
            }
            rift_protocol::symbol_read::SymbolCandidatesResult::Candidates { .. } => true,
        }) || !value.is_valid_for_request(request)
            || !metadata_fits(
                &value,
                crate::smaller_bound(
                    capabilities.bounds.source_bytes_max,
                    self.inner.config.max_source,
                ),
            )
        {
            return self
                .observed(Err(failure::response_invalid(
                    "symbols",
                    "body",
                    "field failed validation",
                    Some(meta.status),
                )))
                .await;
        }
        if value.symbols.iter().any(|entry| {
            matches!(
                entry,
                rift_protocol::symbol_read::SymbolCandidatesResult::Unavailable {
                    reason: rift_protocol::symbol_read::SymbolUnavailableReason::NoResultsFound,
                    ..
                }
            )
        }) {
            rift_tracing::warn!(
                component = "global",
                operation = "symbols",
                "the symbol read has no established answer"
            );
        }
        Ok(rift_protocol::context::PublicationRead { value, evidence })
    }
}

fn metadata_fits(result: &SymbolsResult, maximum: usize) -> bool {
    result
        .symbols
        .iter()
        .filter_map(|entry| match entry {
            rift_protocol::symbol_read::SymbolCandidatesResult::Candidates {
                candidates, ..
            } => Some(candidates),
            rift_protocol::symbol_read::SymbolCandidatesResult::Unavailable { .. } => None,
        })
        .flatten()
        .flat_map(|candidate| &candidate.sources)
        .flat_map(|source| {
            source
                .signatures
                .iter()
                .map(|signature| signature.display.len())
                .chain(
                    source
                        .documentation
                        .iter()
                        .map(|documentation| documentation.text.len()),
                )
        })
        .try_fold(0_usize, |total, length| {
            total.checked_add(length).filter(|total| *total <= maximum)
        })
        .is_some()
}

fn validate_request(request: &SymbolsParams) -> Result<(), RiftError> {
    if !(1..=rift_protocol::symbol_read::SYMBOL_MAX_RESULTS).contains(&request.max_results) {
        return Err(failure::request_invalid(
            "symbols",
            "max_results",
            "field failed validation",
        ));
    }
    if request.page == 0 {
        return Err(failure::request_invalid(
            "symbols",
            "page",
            "expected a 1-based page",
        ));
    }
    Ok(())
}

/// Admits a package or runtime address with its optional registry and release selectors.
pub(crate) fn validate_release_selector(
    id: &SymbolFqdn,
    id_field: &'static str,
    registry: Option<&Registry>,
    revision: Option<&Revision>,
) -> Result<SymbolFqdn, RiftError> {
    let invalid =
        |field| failure::request_invalid("validate_request", field, "field failed validation");
    let identity = SymbolFqdn::parse(id.as_str())?;
    match identity.namespace() {
        SymbolNamespace::Package { .. } => {}
        SymbolNamespace::Runtime { .. } if registry.is_none() => {}
        SymbolNamespace::Runtime { .. } => return Err(invalid("registry")),
        _ => return Err(invalid(id_field)),
    }
    if revision.is_some_and(|revision| !revision.answers_for_symbol(&identity)) {
        return Err(invalid("revision"));
    }
    Ok(identity)
}

/// Whether `origin` names `owner` at the answered release `version`.
pub(crate) fn valid_origin(
    origin: &SymbolOrigin,
    owner: &SymbolNamespace,
    version: Option<&str>,
) -> bool {
    if origin.source_kind == SourceKind::Synthetic {
        return false;
    }
    match owner {
        SymbolNamespace::Package { .. } => {
            origin.location == Some(SourceLocationKind::Dependency)
                && origin.runtime.is_none()
                && origin.package.as_ref().is_some_and(|package| {
                    package.namespace().is_ok_and(|actual| &actual == owner)
                        && version == Some(package.version.as_str())
                })
        }
        SymbolNamespace::Runtime { .. } => {
            origin.location == Some(SourceLocationKind::Stdlib)
                && origin.package.is_none()
                && origin.runtime.as_ref().is_some_and(|runtime| {
                    runtime.namespace().is_ok_and(|actual| &actual == owner)
                        && version == Some(runtime.version.as_str())
                })
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests;
