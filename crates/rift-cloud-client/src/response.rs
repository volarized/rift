//! Generated response decoding after bounded body collection.

use rift_error::RiftError;

use crate::{
    ContextResponse, PackagePatternPage, PackageSearchPage, RawResponse, ResponseMeta,
    SearchPackagePatternsRequest, SearchPackagePatternsResponse, Stats, contract, failure,
};

pub(crate) struct Parsed<T> {
    pub(crate) value: T,
    pub(crate) meta: ResponseMeta,
}

pub(crate) fn stats(response: RawResponse) -> Result<Parsed<Stats>, RiftError> {
    exact_response(
        response,
        contract::Endpoint::Stats.operation_id(),
        &[200],
        |_, _| true,
    )
}

pub(crate) fn context(response: RawResponse) -> Result<Parsed<ContextResponse>, RiftError> {
    exact_response(
        response,
        contract::Endpoint::Context.operation_id(),
        &[200],
        |_, _| true,
    )
}

pub(crate) fn search(response: RawResponse) -> Result<Parsed<PackageSearchPage>, RiftError> {
    exact_response(
        response,
        contract::Endpoint::Search.operation_id(),
        &[200],
        |_, _| true,
    )
}

pub(crate) fn exact_symbol(
    response: RawResponse,
) -> Result<Parsed<rift_protocol::symbol_read::ExactSymbolResult>, RiftError> {
    use rift_protocol::symbol_read::ExactSymbolResult;
    exact_response(
        response,
        contract::Endpoint::Symbols.operation_id(),
        &[200, 404, 503],
        |status, value| {
            matches!(
                (status, value),
                (200, ExactSymbolResult::Found { .. })
                    | (404, ExactSymbolResult::Missing { .. })
                    | (503, ExactSymbolResult::Unavailable { .. })
            )
        },
    )
}

/// The facets page a `/v1/facets` answer carries. A problem answering 404 states that the
/// global API holds no declaration of `symbol`, which the local read refuses the same way.
pub(crate) fn facets(
    response: RawResponse,
    symbol: &rift_protocol::read::SymbolId,
) -> Result<Parsed<rift_protocol::read::FacetsResult>, RiftError> {
    if response.status == reqwest::StatusCode::NOT_FOUND
        && crate::is_media(&response.meta, "application/problem+json")
    {
        return Err(rift_error::errors::server::read_symbol_not_found()
            .id(symbol.as_str())
            .error());
    }
    exact_response(
        response,
        contract::Endpoint::Facets.operation_id(),
        &[200],
        |_, _| true,
    )
}

pub(crate) fn source_declarations(
    response: RawResponse,
) -> Result<Parsed<rift_protocol::source_read::FindDeclarationsResult>, RiftError> {
    exact_response(
        response,
        contract::Endpoint::Declarations.operation_id(),
        &[200],
        |_, _| true,
    )
}

pub(crate) fn exact_response<T: serde::de::DeserializeOwned>(
    response: RawResponse,
    operation: &'static str,
    statuses: &[u16],
    accepts: impl FnOnce(u16, &T) -> bool,
) -> Result<Parsed<T>, RiftError> {
    let RawResponse { status, body, meta } = response;
    if statuses.contains(&status.as_u16()) && crate::is_media(&meta, "application/json") {
        let value: T = serde_json::from_slice(&body).map_err(|error| {
            failure::response_source(
                operation,
                "body",
                "global response decode failed",
                Some(status.as_u16()),
                error,
            )
        })?;
        if !accepts(status.as_u16(), &value) {
            return Err(failure::response_invalid(
                operation,
                "status",
                "unsupported global response status",
                Some(status.as_u16()),
            ));
        }
        return Ok(Parsed { value, meta });
    }
    if status == reqwest::StatusCode::OK {
        return Err(failure::response_invalid(
            operation,
            "content_type",
            &format!("invalid response media type: {:?}", meta.content_type),
            Some(status.as_u16()),
        ));
    }
    if matches!(
        status.as_u16(),
        400 | 401 | 403 | 406 | 413 | 415 | 429 | 500 | 502 | 503 | 504
    ) && crate::is_media(&meta, "application/problem+json")
    {
        let problem = serde_json::from_slice(&body).map_err(|error| {
            failure::response_source(
                operation,
                "body",
                "global response decode failed",
                Some(status.as_u16()),
                error,
            )
        })?;
        return Err(failure::remote(operation, &meta, Some(&problem)));
    }
    Err(failure::remote(operation, &meta, None))
}

pub(crate) async fn patterns(
    response: RawResponse,
) -> Result<Parsed<PackagePatternPage>, RiftError> {
    let operation = contract::Endpoint::Patterns.operation_id();
    let (response, meta) = generated_response(response, operation)?;
    let status = meta.status;
    let response = SearchPackagePatternsRequest::parse_response(response)
        .await
        .map_err(|error| {
            failure::response_source(
                operation,
                "body",
                "global response decode failed",
                Some(status),
                error,
            )
        })?;
    match response {
        SearchPackagePatternsResponse::Ok(value) => Ok(Parsed { value, meta }),
        SearchPackagePatternsResponse::BadRequest(problem)
        | SearchPackagePatternsResponse::Unauthorized(problem)
        | SearchPackagePatternsResponse::Forbidden(problem)
        | SearchPackagePatternsResponse::NotAcceptable(problem)
        | SearchPackagePatternsResponse::ContentTooLarge(problem)
        | SearchPackagePatternsResponse::UnsupportedMediaType(problem)
        | SearchPackagePatternsResponse::TooManyRequests(problem)
        | SearchPackagePatternsResponse::InternalServerError(problem)
        | SearchPackagePatternsResponse::BadGateway(problem)
        | SearchPackagePatternsResponse::ServiceUnavailable(problem)
        | SearchPackagePatternsResponse::GatewayTimeout(problem) => {
            Err(failure::remote(operation, &meta, Some(&problem)))
        }
        SearchPackagePatternsResponse::Unknown => Err(failure::remote(operation, &meta, None)),
    }
}

fn generated_response(
    response: RawResponse,
    operation: &'static str,
) -> Result<(reqwest::Response, ResponseMeta), RiftError> {
    let RawResponse { status, body, meta } = response;
    let response = http::Response::builder()
        .status(status)
        .body(body)
        .map(reqwest::Response::from)
        .map_err(|error| {
            failure::response_source(
                operation,
                "status",
                "global response construction failed",
                Some(status.as_u16()),
                error,
            )
        })?;
    Ok((response, meta))
}
