use rift_core::SourceUnitId;
use rift_error::RiftError;

use rift_protocol::{
    identity::{SymbolFqdn, SymbolNamespace},
    read::{
        FACETS_SOURCE_BYTES_MAX, FacetsEntry, FacetsParams, FacetsResult, Language, SymbolFacets,
        SyntaxElement,
    },
    revision::RevisionPoint,
};

use crate::{
    GlobalClient, PAGE_LIMIT_MAX, active_response_body_bytes_max, contract, failure, response,
    serialize_body, smaller_bound, validate_body_for_capabilities,
};

/// The bounds one facets page answers within: the advertised page and source bounds, each cut
/// to the client's own.
struct FacetsPageBounds {
    facets_max: usize,
    syntax_element_source_bytes_max: usize,
}

impl GlobalClient {
    /// Lists the facets of each requested package or runtime symbol, with their source text, in
    /// its exact release, or carries the cause of unavailability. The answer has one entry per
    /// symbol, in request order.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the request or answer breaks the contract, the global API
    /// cannot read a request naming one symbol, or the endpoint is unavailable.
    pub async fn facets(&self, request: &FacetsParams) -> Result<FacetsResult, RiftError> {
        rift_tracing::traced!(component = "global", operation = "facets", async {
            if !self.inner.enabled {
                return Err(failure::configuration_invalid(
                    "enabled",
                    "global client disabled",
                ));
            }
            let symbols = validate_request(request)?;
            let capabilities = self.capabilities().await?;
            crate::require_feature(&capabilities, crate::Feature::Facets)?;
            let body = serialize_body(request, self.inner.config.max_request)?;
            validate_body_for_capabilities(&body, &capabilities, self.inner.config.max_request)?;
            let raw = self
                .request(
                    contract::Endpoint::Facets,
                    Some(body),
                    active_response_body_bytes_max(&capabilities, self.inner.config.max_response),
                )
                .await;
            let raw = self.observed(raw).await?;
            let parsed = self.observed(response::facets(raw, &request.fqdn)).await?;
            let page_items_max = usize::try_from(PAGE_LIMIT_MAX).unwrap_or(usize::MAX);
            let bounds = FacetsPageBounds {
                facets_max: smaller_bound(capabilities.bounds.page_limit_max, page_items_max),
                syntax_element_source_bytes_max: smaller_bound(
                    capabilities.bounds.source_bytes_max,
                    self.inner.config.max_source,
                ),
            };
            let entries_valid = parsed.value.symbols.len() == symbols.len()
                && parsed
                    .value
                    .symbols
                    .iter()
                    .zip(request.fqdn.iter().zip(&symbols))
                    .all(|(entry, (id, symbol))| {
                        entry.fqdn() == id
                            && match entry {
                                FacetsEntry::Read(facets) => {
                                    valid_result(request, symbol, facets, &bounds)
                                }
                                FacetsEntry::Unavailable(_) => true,
                            }
                    });
            if !entries_valid {
                return self
                    .observed(Err(failure::response_invalid(
                        "facets",
                        "body",
                        "field failed validation",
                        Some(parsed.meta.status),
                    )))
                    .await;
            }
            if matches!(
                parsed.value.symbols.as_slice(),
                [FacetsEntry::Unavailable(_)]
            ) {
                return rift_error::errors::server::read_unavailable()
                    .operation("facets")
                    .detail("the global API could not read the requested symbol")
                    .fail();
            }
            Ok(parsed.value)
        })
        .await
    }

    /// Reads the facets of exactly one package or runtime symbol.
    ///
    /// # Errors
    ///
    /// Returns the request, response, and transport failures of [`Self::facets`].
    pub async fn symbol_facets(&self, request: &FacetsParams) -> Result<SymbolFacets, RiftError> {
        let [_] = request.fqdn.as_slice() else {
            return Err(failure::request_invalid(
                "facets",
                "fqdn",
                "one read names one symbol",
            ));
        };
        let mut answer = self.facets(request).await?;
        let Some(FacetsEntry::Read(facets)) = answer.symbols.pop() else {
            return Err(failure::response_invalid(
                "facets",
                "symbols",
                "the answer names no facets for the requested symbol",
                None,
            ));
        };
        Ok(facets)
    }
}

/// The symbols `request` lists the facets of, in request order, once the request holds the
/// one form the global API serves: package or runtime symbols, and no `revision` other than a
/// release of each symbol's owner.
fn validate_request(request: &FacetsParams) -> Result<Vec<SymbolFqdn>, RiftError> {
    let invalid =
        |field| failure::request_invalid("validate_request", field, "field failed validation");
    let identities = request
        .fqdn
        .iter()
        .map(|symbol| {
            crate::symbol::validate_release_selector(
                symbol,
                "fqdn",
                request.registry.as_ref(),
                request.revision.as_ref(),
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    if request.page == 0 {
        return Err(invalid("page"));
    }
    if !(1..=rift_protocol::read::FACETS_MAX_RESULTS).contains(&request.max_results) {
        return Err(invalid("max_results"));
    }
    Ok(identities)
}

/// Validates the selected symbol, exact release, syntax element sources, page bounds and pagination.
fn valid_result(
    request: &FacetsParams,
    symbol: &SymbolFqdn,
    result: &SymbolFacets,
    bounds: &FacetsPageBounds,
) -> bool {
    let RevisionPoint::Release(owner, _) = result.revision.point() else {
        return false;
    };
    let selected_origin = match (owner, &result.origin) {
        (SymbolNamespace::Package { .. }, Some(origin)) => {
            origin.is_valid()
                && request
                    .registry
                    .as_ref()
                    .is_none_or(|registry| origin.registry() == Some(registry))
        }
        (SymbolNamespace::Runtime { .. }, None) => request.registry.is_none(),
        _ => false,
    };
    let within_page = result.declarations.len() <= bounds.facets_max
        && result.declarations.len() as u64 <= request.max_results;
    let ordered = result
        .declarations
        .windows(2)
        .all(|pair| pair[0].span < pair[1].span);
    let declarations_valid = result.declarations.iter().all(|declaration| {
        let syntax = &declaration.syntax;
        let Some(root) = syntax.first() else {
            return false;
        };
        let root_valid = root.index == 0
            && root.parent.is_none()
            && root.facet.as_ref() == Some(&declaration.span)
            && root.kind == declaration.kind
            && root.unit == declaration.span.unit
            && declaration.span.range.start <= declaration.span.range.end
            && root.range.start <= declaration.span.range.start
            && declaration.span.range.end <= root.range.end
            && root.unit == declaration.source.span.unit
            && root.range == declaration.source.span.range
            && root.source == declaration.source.text;
        root_valid
            && syntax.iter().all(|element| {
                element.facet.as_ref() == Some(&declaration.span)
                    && element.unit == root.unit
                    && element.range.start >= root.range.start
                    && element.range.end <= root.range.end
                    && source_matches(root, element)
                    && valid_syntax_element(element, owner, &symbol.language())
                    && element.source.len() <= bounds.syntax_element_source_bytes_max
            })
    });
    let source_bytes = result
        .declarations
        .iter()
        .flat_map(|declaration| &declaration.syntax)
        .try_fold(0_u64, |total, element| {
            total.checked_add(u64::try_from(element.source.len()).ok()?)
        });
    let within_source = result.declarations.len() <= 1
        || source_bytes.is_some_and(|total| total <= FACETS_SOURCE_BYTES_MAX);
    let pagination_valid = super::validate_pagination(
        &result.pagination,
        request.max_results,
        request.page,
        result.declarations.len(),
    )
    .is_ok()
        && result.pagination.page == request.page
        && result.pagination.max_results == request.max_results
        && result.pagination
            == rift_protocol::read::Pagination::new(
                request.page,
                request.max_results,
                result.pagination.total,
            );
    let revision_valid = result.revision.answers_for_symbol(symbol)
        && request
            .revision
            .as_ref()
            .is_none_or(|requested| requested == &result.revision);
    selected_origin
        && within_page
        && ordered
        && declarations_valid
        && within_source
        && pagination_valid
        && revision_valid
}

/// Every syntax element quotes the same bytes as the declaration's complete source.
fn source_matches(root: &SyntaxElement, element: &SyntaxElement) -> bool {
    let range = element
        .range
        .start
        .checked_sub(root.range.start)
        .and_then(|start| usize::try_from(start).ok())
        .zip(
            element
                .range
                .end
                .checked_sub(root.range.start)
                .and_then(|end| usize::try_from(end).ok()),
        );
    range.is_some_and(|(start, end)| root.source.get(start..end) == Some(element.source.as_str()))
}

/// Checks the syntax element's source identity and the exact number of bytes its range spans.
fn valid_syntax_element(
    syntax_element: &SyntaxElement,
    owner: &rift_protocol::identity::SymbolAddressNamespace,
    language: &Language,
) -> bool {
    let in_release = SourceUnitId::parse(syntax_element.unit.as_str()).is_ok_and(|unit| {
        unit.source_owner() == Some(owner)
            || (&syntax_element.language == language
                && crate::symbol::typeshed_stdlib_unit(&unit, owner, language))
    });
    let spans_source = syntax_element
        .range
        .end
        .checked_sub(syntax_element.range.start)
        .is_some_and(|length| {
            u64::try_from(syntax_element.source.len()).is_ok_and(|bytes| bytes == length)
        });
    in_release && spans_source
}
