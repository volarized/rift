use rift_error::RiftError;

use std::collections::HashSet;

use rift_protocol::{
    identity::{SymbolAddressNamespace, SymbolFqdn, SymbolNamespace, parse_source_unit_identity},
    source_read::{DeclarationPositionResult, FindDeclarationsParams, FindDeclarationsResult},
};

use crate::{
    GlobalClient, PACKAGES_MAX, active_response_body_bytes_max, contract, failure, response,
    serialize_body, smaller_bound, validate_body_for_capabilities,
};

impl GlobalClient {
    /// Names declarations holding source positions in one immutable selection.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the request or answer breaks the contract, declaration lookup
    /// is unavailable, or the endpoint is unavailable.
    pub async fn find_declarations(
        &self,
        request: &FindDeclarationsParams,
    ) -> Result<FindDeclarationsResult, RiftError> {
        rift_tracing::traced!(
            component = "global",
            operation = "find_declarations",
            async {
                if !self.inner.enabled {
                    return Err(failure::configuration_invalid(
                        "enabled",
                        "global client disabled",
                    ));
                }
                if !request.is_valid() {
                    return Err(failure::request_invalid(
                        "find_declarations",
                        "positions",
                        "field failed validation",
                    ));
                }
                let mut selections = HashSet::new();
                for position in &request.positions {
                    selections.insert((
                        global_source_owner(position.unit.as_str())?,
                        position.revision.as_ref(),
                        position.origin.as_ref(),
                    ));
                }
                let capabilities = self.capabilities().await?;
                crate::require_feature(&capabilities, crate::Feature::Declarations)?;
                if selections.len() > smaller_bound(capabilities.bounds.packages_max, PACKAGES_MAX)
                {
                    return Err(failure::request_invalid(
                        "find_declarations",
                        "positions",
                        "field failed validation",
                    ));
                }
                let body = serialize_body(request, self.inner.config.max_request)?;
                validate_body_for_capabilities(
                    &body,
                    &capabilities,
                    self.inner.config.max_request,
                )?;
                let raw = self
                    .request(
                        contract::Endpoint::Facets,
                        Some(body),
                        active_response_body_bytes_max(
                            &capabilities,
                            self.inner.config.max_response,
                        ),
                    )
                    .await;
                let raw = self.observed(raw).await?;
                let parsed = self.observed(response::source_declarations(raw)).await?;
                if !parsed.value.is_valid_for(request)
                    || !parsed.value.results.iter().all(|result| match result {
                        DeclarationPositionResult::Found { fqdn: id, .. } => {
                            SymbolFqdn::parse(id.as_str()).is_ok_and(|identity| {
                                matches!(
                                    identity.namespace(),
                                    SymbolNamespace::Package { .. }
                                        | SymbolNamespace::Runtime { .. }
                                )
                            })
                        }
                        _ => true,
                    })
                {
                    return self
                        .observed(Err(failure::response_invalid(
                            "find_declarations",
                            "body",
                            "field failed validation",
                            Some(parsed.meta.status),
                        )))
                        .await;
                }
                Ok(parsed.value)
            }
        )
        .await
    }
}

fn global_source_owner(unit: &str) -> Result<SymbolAddressNamespace, RiftError> {
    let (owner, _) = parse_source_unit_identity(unit)?;
    match owner {
        Some(owner @ (SymbolNamespace::Package { .. } | SymbolNamespace::Runtime { .. })) => {
            Ok(owner)
        }
        _ => Err(failure::request_invalid(
            "global_source_owner",
            "unit",
            "field failed validation",
        )),
    }
}
