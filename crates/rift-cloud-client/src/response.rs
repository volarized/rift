//! Generated response decoding after bounded body collection.

use rift_error::RiftError;

use crate::{
    PackagePatternPage, PackageSearchPage, RawResponse, ResponseMeta, Stats, contract, failure,
};

/// One decoded answer, with the publication evidence a published operation returns beside
/// it, or `()` for an operation that reports none.
pub(crate) struct Parsed<T, E = ()> {
    pub(crate) value: T,
    pub(crate) meta: ResponseMeta,
    pub(crate) evidence: E,
}

type Published<T> = Parsed<T, rift_protocol::context::PublicationEvidence>;

pub(crate) fn stats(response: RawResponse) -> Result<Parsed<Stats>, RiftError> {
    exact_response(
        response,
        contract::Endpoint::Stats.operation_id(),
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

pub(crate) fn edges(
    response: RawResponse,
) -> Result<Published<rift_protocol::mcp_edges::EdgesResult>, RiftError> {
    published_response(response, contract::Endpoint::Edges.operation_id())
}

pub(crate) fn symbols(
    response: RawResponse,
) -> Result<Published<rift_protocol::mcp_symbol::SymbolsResult>, RiftError> {
    published_response(response, contract::Endpoint::Symbols.operation_id())
}

pub(crate) fn source_declarations(
    response: RawResponse,
) -> Result<Published<rift_protocol::source_read::FindDeclarationsResult>, RiftError> {
    published_response(response, contract::Endpoint::Sources.operation_id())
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
        return Ok(Parsed {
            value,
            meta,
            evidence: (),
        });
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
        // HTTP status determines the failure even when problem details are malformed.
        let problem = serde_json::from_slice(&body).ok();
        return Err(failure::remote(operation, &meta, problem.as_ref()));
    }
    Err(failure::remote(operation, &meta, None))
}

/// The pattern page a `/v1/search` answer carries for a request naming `pattern`.
pub(crate) fn patterns(response: RawResponse) -> Result<Parsed<PackagePatternPage>, RiftError> {
    exact_response(
        response,
        contract::Endpoint::Search.operation_id(),
        &[200],
        |_, _| true,
    )
}

pub(crate) fn source_bytes(
    response: RawResponse,
) -> Result<Published<rift_protocol::source_bytes::ReadSourceResult>, RiftError> {
    published_response(response, contract::Endpoint::Sources.operation_id())
}

/// The covering evidence a locator, source or position answer carries beside its value,
/// removed from `wire` so the value decodes alone. Search and adjacency models carry their
/// revision fields in their own types.
fn publication_evidence(
    wire: &mut serde_json::Value,
    operation: &'static str,
    status: u16,
) -> Result<rift_protocol::context::PublicationEvidence, RiftError> {
    use rift_protocol::context::PublicationEvidence;
    let fields = wire.as_object_mut();
    let analyzer = fields
        .as_ref()
        .and_then(|fields| fields.get("analyzer_revision"));
    let corpus = fields
        .as_ref()
        .and_then(|fields| fields.get("corpus_revision"));
    let evidence = match (analyzer, corpus) {
        (Some(serde_json::Value::String(analyzer)), Some(serde_json::Value::String(corpus))) => {
            PublicationEvidence::new(analyzer, corpus).map_err(|_| {
                failure::response_invalid(
                    operation,
                    "corpus_revision",
                    "publication evidence failed validation",
                    Some(status),
                )
            })?
        }
        _ => {
            return Err(failure::response_invalid(
                operation,
                "corpus_revision",
                "publication evidence requires both revision fields",
                Some(status),
            ));
        }
    };
    if let Some(fields) = wire.as_object_mut() {
        fields.remove("analyzer_revision");
        fields.remove("corpus_revision");
    }
    Ok(evidence)
}

fn published_response<T: serde::de::DeserializeOwned>(
    response: RawResponse,
    operation: &'static str,
) -> Result<Published<T>, RiftError> {
    let mut parsed = exact_response::<serde_json::Value>(response, operation, &[200], |_, _| true)?;
    let evidence = publication_evidence(&mut parsed.value, operation, parsed.meta.status)?;
    let value = serde_json::from_value(parsed.value).map_err(|error| {
        failure::response_source(
            operation,
            "body",
            "global response decode failed",
            Some(parsed.meta.status),
            error,
        )
    })?;
    Ok(Parsed {
        value,
        evidence,
        meta: parsed.meta,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rift_protocol::context::{PublicationAgreement, SelectionUnavailable};
    use serde_json::json;

    #[test]
    fn http_refusals_keep_their_typed_status_without_problem_fields() {
        for (status, slug) in [
            (400, rift_error::errors::client::request_invalid::SLUG),
            (
                403,
                rift_error::errors::client::remote_permission_denied::SLUG,
            ),
            (429, rift_error::errors::client::remote_unavailable::SLUG),
            (500, rift_error::errors::client::remote_failed::SLUG),
            (503, rift_error::errors::client::remote_unavailable::SLUG),
        ] {
            for media in ["application/json", "application/problem+json", "text/plain"] {
                let mut response =
                    published(json!({"status":status,"title":"Service Unavailable"}));
                response.status = reqwest::StatusCode::from_u16(status).expect("HTTP status");
                response.meta.status = status;
                response.meta.content_type = Some(media.into());
                let error = stats(response).err().expect("typed HTTP refusal");
                assert_eq!(error.slug(), slug);
            }
        }
    }

    #[test]
    fn publication_evidence_keeps_empty_results_and_refuses_inventory_changes() {
        let mut agreement = PublicationAgreement::default();
        for (corpus, expected) in [
            ("corpus-v1", Ok(())),
            ("corpus-v1", Ok(())),
            ("corpus-v2", Err(SelectionUnavailable::Stale)),
        ] {
            for field in ["symbols", "results"] {
                let mut wire = json!({
                    "analyzer_revision": "analyzer-v1", "corpus_revision": corpus,
                    (field): []
                });
                let evidence =
                    publication_evidence(&mut wire, "symbols", 200).expect("operation evidence");
                assert_eq!(agreement.observe(&evidence), expected);
                assert_eq!(wire, json!({ (field): [] }));
            }
        }
    }

    #[test]
    fn publication_evidence_requires_a_valid_pair_from_the_operation() {
        for mut wire in [
            json!({"analyzer_revision":"analyzer-v1"}),
            json!({"corpus_revision":"corpus-v1"}),
            json!({"analyzer_revision":"", "corpus_revision":"corpus-v1"}),
            json!({"analyzer_revision":null, "corpus_revision":"corpus-v1"}),
            json!({"analyzer_revision":"analyzer-v1", "corpus_revision":4}),
            json!({"symbols": []}),
            json!([]),
        ] {
            assert!(publication_evidence(&mut wire, "sources", 200).is_err());
        }
    }
    fn published(value: serde_json::Value) -> RawResponse {
        let mut value = value;
        value["analyzer_revision"] = json!("analyzer-v1");
        value["corpus_revision"] = json!("corpus-v1");
        RawResponse {
            status: reqwest::StatusCode::OK,
            body: serde_json::to_vec(&value).expect("wire body"),
            meta: ResponseMeta {
                status: 200,
                content_type: Some("application/json".into()),
                etag: None,
                cache_control: None,
                www_authenticate: None,
                retry_after: None,
                rate_limit_limit: None,
                rate_limit_remaining: None,
                rate_limit_reset: None,
            },
        }
    }

    #[test]
    fn locator_source_and_position_decoders_retain_operation_evidence_for_empty_results() {
        let expected = rift_protocol::context::PublicationEvidence::new("analyzer-v1", "corpus-v1")
            .expect("publication");
        let answer = symbols(published(
            json!({"revision":"rift://revision/cargo/demo@1.0.0","symbols":[]}),
        ))
        .expect("locator miss");
        assert!(answer.value.symbols.is_empty());
        assert_eq!(answer.evidence, expected);
        let answer = source_declarations(published(json!({"results":[]}))).expect("position miss");
        assert!(answer.value.results.is_empty());
        assert_eq!(answer.evidence, expected);
        let answer = source_bytes(published(json!({
            "outcome":"unavailable", "reason":"no_results_found"
        })))
        .expect("source refusal");
        assert!(matches!(
            answer.value,
            rift_protocol::source_bytes::ReadSourceResult::Unavailable(_)
        ));
        assert_eq!(answer.evidence, expected);
    }
}
