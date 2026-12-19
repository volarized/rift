use rift_error::RiftError;
use rift_protocol::mcp_flows::{FLOWS_MAX_RESULTS, FlowsToolParams, FlowsToolResult};

use crate::{
    GlobalClient, active_response_body_bytes_max, contract, failure, response, serialize_body,
    validate_body_for_capabilities,
};

impl GlobalClient {
    /// Reads flows between selected endpoints in the importer context.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the request or answer breaks the contract or the endpoint is
    /// unavailable.
    pub async fn flows(&self, request: &FlowsToolParams) -> Result<FlowsToolResult, RiftError> {
        rift_tracing::traced!(component = "global", operation = "flows", async {
            if !self.inner.enabled {
                return Err(failure::configuration_invalid(
                    "enabled",
                    "global client disabled",
                ));
            }
            validate_request(request)?;
            let capabilities = self.capabilities().await?;
            crate::require_feature(&capabilities, crate::Feature::Flows)?;
            let body = serialize_body(request, self.inner.config.max_request)?;
            validate_body_for_capabilities(&body, &capabilities, self.inner.config.max_request)?;
            let raw = self
                .request(
                    contract::Endpoint::Flows,
                    Some(body),
                    active_response_body_bytes_max(&capabilities, self.inner.config.max_response),
                )
                .await;
            let raw = self.observed(raw).await?;
            let parsed = self
                .observed(response::exact_response::<FlowsToolResult>(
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

/// Validates the shared flow page size before sending the selected read context.
fn validate_request(request: &FlowsToolParams) -> Result<(), RiftError> {
    if !(1..=FLOWS_MAX_RESULTS).contains(&request.max_results) {
        return Err(failure::request_invalid(
            "validate_request",
            "max_results",
            "field failed validation",
        ));
    }
    rift_protocol::mcp_flows::accept_flows_page(request.page, request.max_results)
}
