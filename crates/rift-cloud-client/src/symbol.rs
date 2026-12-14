use rift_core::SourceUnitId;
use rift_error::RiftError;

use rift_protocol::{
    identity::{Registry, SymbolAddress, SymbolNamespace},
    read::{Language, SourceKind, SourceLocationKind, SymbolOrigin},
    revision::{Revision, RevisionPoint},
    symbol_read::{ExactSymbolParams, ExactSymbolResult, ExactSymbolsParams, ExactSymbolsResult},
};

use crate::{
    Feature, GlobalClient, active_response_body_bytes_max, contract, failure, response,
    serialize_body, smaller_bound, supports_feature, validate_body_for_capabilities,
};

impl GlobalClient {
    /// Reads canonical package or runtime symbols in their exact release and serving view,
    /// with one `/v1/symbols` request, the documentation the API advertises, and the
    /// operation's publication evidence.
    ///
    /// # Errors
    /// Returns [`RiftError`] when the request or answer breaks the contract, or the endpoint
    /// is unavailable.
    ///
    /// # Cancel safety
    /// Cancellation drops the request without changing the selected publication.
    pub async fn symbols_with_evidence(
        &self,
        request: &ExactSymbolsParams,
    ) -> Result<rift_protocol::context::PublicationRead<ExactSymbolsResult>, RiftError> {
        self.read_symbols(request, false).await
    }

    /// Reads one canonical symbol with its requested documentation and the publication
    /// evidence returned by its locator operation.
    ///
    /// # Errors
    /// Returns the request, response and transport failures of
    /// [`Self::symbols_with_evidence`], and a response violation for an empty answer.
    ///
    /// # Cancel safety
    /// Cancellation drops the request without changing the selected publication.
    pub async fn symbol_with_evidence(
        &self,
        request: &ExactSymbolParams,
    ) -> Result<rift_protocol::context::PublicationRead<ExactSymbolResult>, RiftError> {
        let answer = self.read_symbols(&request.clone().into(), true).await?;
        let value = answer.value.symbols.into_iter().next().ok_or_else(|| {
            failure::response_invalid("symbols", "symbols", "field failed validation", None)
        })?;
        Ok(rift_protocol::context::PublicationRead {
            value,
            evidence: answer.evidence,
        })
    }

    async fn read_symbols(
        &self,
        request: &ExactSymbolsParams,
        require_documentation: bool,
    ) -> Result<rift_protocol::context::PublicationRead<ExactSymbolsResult>, RiftError> {
        rift_tracing::traced!(component = "global", operation = "symbols", async {
            if !self.inner.enabled {
                return Err(failure::configuration_invalid(
                    "enabled",
                    "global client disabled",
                ));
            }
            validate_request(request)?;
            let capabilities = self.capabilities().await?;
            let documentation_unavailable = request.include.documentation
                && !supports_feature(&capabilities, Feature::SymbolDocumentation);
            if documentation_unavailable && require_documentation {
                crate::require_feature(&capabilities, Feature::SymbolDocumentation)?;
            }
            let mut available;
            let request = if documentation_unavailable {
                rift_tracing::warn!(
                    component = "global",
                    operation = "read.symbol.documentation",
                    feature = Feature::SymbolDocumentation.name(),
                    "the global API does not advertise symbol documentation"
                );
                available = request.clone();
                available.include.documentation = false;
                &available
            } else {
                request
            };
            let body = serialize_body(request, self.inner.config.max_request)?;
            validate_body_for_capabilities(&body, &capabilities, self.inner.config.max_request)?;
            let raw = match self
                .request(
                    contract::Endpoint::Symbols,
                    Some(body),
                    active_response_body_bytes_max(&capabilities, self.inner.config.max_response),
                )
                .await
            {
                Ok(raw) => raw,
                Err(error) => return self.observed(Err(error)).await,
            };
            let response::Parsed {
                value,
                meta,
                evidence,
            } = match response::exact_symbols(raw) {
                Ok(parsed) => parsed,
                Err(error) => return self.observed(Err(error)).await,
            };
            let source_bytes_max = smaller_bound(
                capabilities.bounds.source_bytes_max,
                self.inner.config.max_source,
            );
            let entries_valid =
                value.symbols.len() == request.fqdn.as_slice().len()
                    && value.symbols.iter().zip(&request.fqdn).all(|(entry, id)| {
                        valid_result(&request.exact(id), entry, source_bytes_max)
                    });
            if !entries_valid {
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
        })
        .await
    }
}

fn validate_request(request: &ExactSymbolsParams) -> Result<(), RiftError> {
    for id in &request.fqdn {
        validate_release_selector(
            id,
            "fqdn",
            request.registry.as_ref(),
            request.revision.as_ref(),
            &request.context,
        )?;
    }
    if !(1..=rift_protocol::symbol_read::SYMBOL_MAX_RESULTS).contains(&request.max_results) {
        return Err(failure::request_invalid(
            "validate_request",
            "max_results",
            "field failed validation",
        ));
    }
    if request.page == 0 {
        return Err(failure::request_invalid(
            "validate_request",
            "page",
            "expected a 1-based page",
        ));
    }
    Ok(())
}

/// Admits a package or runtime address with its optional registry and release selectors.
pub(crate) fn validate_release_selector(
    id: &SymbolAddress,
    id_field: &'static str,
    registry: Option<&Registry>,
    revision: Option<&Revision>,
    context: &SymbolNamespace,
) -> Result<SymbolAddress, RiftError> {
    let invalid =
        |field| failure::request_invalid("validate_request", field, "field failed validation");
    let identity = SymbolAddress::parse(id.as_str())?;
    context.validate()?;
    if registry.is_some_and(|registry| context.registry().as_ref() != Some(registry)) {
        return Err(invalid("registry"));
    }
    match context {
        SymbolNamespace::Package { .. } => {}
        SymbolNamespace::Runtime { .. } if registry.is_none() => {}
        SymbolNamespace::Runtime { .. } => return Err(invalid("registry")),
        _ => return Err(invalid(id_field)),
    }
    if revision.is_some_and(|revision| !revision.answers_for(context)) {
        return Err(invalid("revision"));
    }
    Ok(identity)
}

fn valid_result(
    request: &ExactSymbolParams,
    result: &ExactSymbolResult,
    source_bytes_max: usize,
) -> bool {
    if !result.is_valid_for_request(request) {
        return false;
    }
    let Ok(identity) = SymbolAddress::parse(request.fqdn.as_str()) else {
        return false;
    };
    let answered = result.revision();
    let other_release = answered
        .zip(request.revision.as_ref())
        .is_some_and(|(answered, requested)| answered != requested);
    if other_release {
        return false;
    }
    match result {
        ExactSymbolResult::Found {
            symbol,
            revision,
            declarations,
            pagination,
            history,
            documentation,
            ..
        } => {
            let RevisionPoint::Release(owner, version) = revision.point() else {
                return false;
            };
            let Ok(selected_owner) = owner.with_registry(symbol.registry.as_ref()) else {
                return false;
            };
            if !revision.answers_for(&request.context) || selected_owner != request.context {
                return false;
            }
            let version = Some(version);
            super::validate_pagination(
                pagination,
                request.max_results,
                request.page,
                declarations.len(),
            )
            .is_ok()
                && u64::try_from(declarations.len())
                    .is_ok_and(|length| length <= request.max_results)
                && declarations
                    .windows(2)
                    .all(|pair| (&pair[0].unit, &pair[0].range) < (&pair[1].unit, &pair[1].range))
                && (valid_origin(&symbol.origin, &selected_owner, version)
                    || (declarations.is_empty()
                        && symbol.origin.source_kind == SourceKind::Synthetic
                        && symbol.origin.location.is_none()
                        && symbol.origin.package.is_none()
                        && symbol.origin.runtime.is_none()))
                && declarations.iter().all(|declaration| {
                    declaration.unit.as_ref().is_some_and(|unit| {
                        SourceUnitId::parse(unit.as_str()).is_ok_and(|unit| {
                            (unit.source_owner() == Some(owner)
                                && valid_origin(&declaration.origin, &selected_owner, version))
                                || (typeshed_stdlib_unit(&unit, owner, &identity.language())
                                    && declaration.origin.location
                                        == Some(SourceLocationKind::External)
                                    && declaration.origin.source_kind == SourceKind::Authored
                                    && declaration.origin.package.is_none()
                                    && declaration.origin.runtime.is_none())
                        })
                    })
                })
                && history.is_some() == request.include.history
                && documentation.as_ref().is_none_or(|context| {
                    request.include.documentation
                        && valid_documentation(
                            context,
                            &request.fqdn,
                            (&selected_owner, &symbol.origin),
                            source_bytes_max,
                        )
                })
        }
        ExactSymbolResult::Missing { .. } | ExactSymbolResult::Unavailable { .. } => true,
    }
}

/// A pinned Typeshed standard-library stub that can declare a Python runtime symbol.
pub(crate) fn typeshed_stdlib_unit(
    unit: &SourceUnitId,
    owner: &rift_protocol::identity::SymbolAddressNamespace,
    language: &Language,
) -> bool {
    rift_protocol::source_bytes::is_runtime_stub_source(&unit.address(), owner, language)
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

/// Whether documentation answered for `target` stays inside its `owner` at the release of
/// the answered symbol's `origin`.
fn valid_documentation(
    context: &rift_protocol::documentation::DocumentationContext,
    target: &rift_protocol::read::SymbolAddress,
    (owner, origin): (&SymbolNamespace, &SymbolOrigin),
    source_bytes_max: usize,
) -> bool {
    if context
        .references
        .iter()
        .try_fold(0_usize, |bytes, reference| {
            bytes
                .checked_add(reference.excerpt.as_ref().map_or(0, String::len))
                .filter(|total| *total <= source_bytes_max)
        })
        .is_none()
    {
        return false;
    }
    match owner {
        SymbolNamespace::Package { .. } => {
            let Some(package) = origin
                .package
                .as_ref()
                .filter(|package| package.namespace().ok().as_ref() == Some(owner))
            else {
                return false;
            };
            crate::domain::validate_documentation_context(context, target, package).is_ok()
        }
        SymbolNamespace::Runtime { .. } => {
            let namespace = owner.address_namespace();
            if rift_analysis::documentation::validate_documentation_context(context, target)
                .is_err()
            {
                return false;
            }
            let valid_identity =
                |identity: &rift_protocol::documentation::DocumentationContentIdentity| {
                    let rift_protocol::documentation::DocumentationSourceIdentity::Package { unit } =
                        &identity.source
                    else {
                        return false;
                    };
                    rift_core::SourceUnitId::from_address(unit)
                        .is_ok_and(|unit| unit.source_owner() == Some(&namespace))
                };
            context.references.iter().all(|reference| {
                let source = &reference.documentation.source;
                valid_identity(&source.identity) && source.origin.runtime == origin.runtime
            }) && context
                .warnings
                .iter()
                .all(|warning| valid_identity(&warning.source))
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests;
