use crate::{
    Feature, GlobalClient, active_response_body_bytes_max, contract, failure, response,
    serialize_body, validate_body_for_capabilities,
};
use rift_error::RiftError;
use rift_protocol::{
    mcp_symbol::{SymbolCandidateReads, SymbolsRequest},
    symbol_read::SymbolSourceInclude,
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
        request: &SymbolsRequest,
    ) -> Result<rift_protocol::context::PublicationRead<SymbolCandidateReads>, RiftError> {
        if !self.inner.enabled {
            return Err(failure::configuration_invalid(
                "enabled",
                "global client disabled",
            ));
        }
        validate_request(request)?;
        let capabilities = self.capabilities().await?;
        crate::require_feature(&capabilities, Feature::Symbols)?;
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
        if !value.is_valid_for_request(request)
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
        Ok(rift_protocol::context::PublicationRead { value, evidence })
    }
}

fn metadata_fits(result: &SymbolCandidateReads, maximum: usize) -> bool {
    result
        .symbols
        .iter()
        .flat_map(|entry| &entry.candidates)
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

fn validate_request(request: &SymbolsRequest) -> Result<(), RiftError> {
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

#[cfg(test)]
mod tests;
