use rift_error::RiftError;
use rift_protocol::mcp_flows::{FLOWS_MAX_RESULTS, FlowsParams, FlowsResult};

use crate::{
    GlobalClient, active_response_body_bytes_max, contract, failure, response, serialize_body,
    supports_feature, validate_body_for_capabilities,
};

/// The capability feature a global API advertises when it serves `/v1/flows`.
const FLOWS_FEATURE: &str = "flows";

impl GlobalClient {
    /// Reads the flows from one package or runtime symbol to another of the same owner, in
    /// its exact release.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the request or answer breaks the contract or the endpoint is
    /// unavailable.
    pub async fn flows(&self, request: &FlowsParams) -> Result<FlowsResult, RiftError> {
        rift_tracing::traced!(component = "global", operation = "flows", async {
            if !self.inner.enabled {
                return Err(failure::configuration_invalid(
                    "enabled",
                    "global client disabled",
                ));
            }
            validate_request(request)?;
            let capabilities = self.get_capabilities().await?;
            if !supports_feature(&capabilities, FLOWS_FEATURE) {
                return Err(failure::configuration_invalid(
                    "feature",
                    &format!("global API does not advertise feature: {FLOWS_FEATURE}"),
                ));
            }
            let body = serialize_body(request, self.inner.config.max_request)?;
            validate_body_for_capabilities(&body, &capabilities, self.inner.config.max_request)?;
            let raw = self
                .request(
                    contract::Endpoint::Flows,
                    Some(body),
                    None,
                    active_response_body_bytes_max(&capabilities, self.inner.config.max_response),
                )
                .await;
            let raw = self.observed(raw).await?;
            let parsed = self
                .observed(response::exact_response::<FlowsResult>(
                    raw,
                    contract::Endpoint::Flows.operation_id(),
                    &[200],
                    |_, _| true,
                ))
                .await?;
            if !parsed.value.is_valid_for_request(request) {
                return self
                    .observed(Err(failure::response_invalid(
                        "flows",
                        "body",
                        "field failed validation",
                        Some(parsed.meta.status),
                    )))
                    .await;
            }
            Ok(parsed.value)
        })
        .await
    }
}

/// Accepts the one form the global API serves: two package or runtime symbols of one owner,
/// no `revision` other than a release of that owner, and a bounded `max_results`.
fn validate_request(request: &FlowsParams) -> Result<(), RiftError> {
    let from = crate::symbol::validate_release_selector(
        &request.from,
        "from",
        request.registry.as_ref(),
        request.revision.as_ref(),
    )?;
    let to = crate::symbol::validate_release_selector(
        &request.to,
        "to",
        request.registry.as_ref(),
        request.revision.as_ref(),
    )?;
    if from.owner() != to.owner() {
        return Err(failure::request_invalid(
            "validate_request",
            "to",
            "a flow joins symbols of one owner",
        ));
    }
    if !(1..=FLOWS_MAX_RESULTS).contains(&request.max_results) {
        return Err(failure::request_invalid(
            "validate_request",
            "max_results",
            "field failed validation",
        ));
    }
    Ok(())
}
