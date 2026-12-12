//! Generated response decoding after bounded body collection.

use rift_error::RiftError;

use crate::{
    ContextResponse, PackagePatternPage, PackageSearchPage, RawResponse, ResponseMeta, Stats,
    contract, failure,
};

pub(crate) struct Parsed<T> {
    pub(crate) value: T,
    pub(crate) meta: ResponseMeta,
    pub(crate) evidence: Option<rift_protocol::context::PublicationEvidence>,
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

pub(crate) fn exact_symbols(
    response: RawResponse,
) -> Result<Parsed<rift_protocol::symbol_read::ExactSymbolsResult>, RiftError> {
    published_response(response, contract::Endpoint::Symbols.operation_id())
}

pub(crate) fn source_declarations(
    response: RawResponse,
) -> Result<Parsed<rift_protocol::source_read::FindDeclarationsResult>, RiftError> {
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
            evidence: None,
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
) -> Result<Parsed<rift_protocol::source_bytes::ReadSourceResult>, RiftError> {
    published_response(response, contract::Endpoint::Sources.operation_id())
}

fn publication_evidence(
    wire: &mut serde_json::Value,
    operation: &'static str,
    status: u16,
) -> Result<Option<rift_protocol::context::PublicationEvidence>, RiftError> {
    use rift_protocol::context::PublicationEvidence;
    let Some(fields) = wire.as_object_mut() else {
        return Ok(None);
    };
    // Search and adjacency models retain their own required revision fields. Locator,
    // source and position results can supply the same covering evidence beside their value.
    let analyzer = fields.get("analyzer_revision");
    let corpus = fields.get("corpus_revision");
    let evidence = match (analyzer, corpus) {
        (None, None) => return Ok(None),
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
    fields.remove("analyzer_revision");
    fields.remove("corpus_revision");
    Ok(Some(evidence))
}

fn published_response<T: serde::de::DeserializeOwned>(
    response: RawResponse,
    operation: &'static str,
) -> Result<Parsed<T>, RiftError> {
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
                let evidence = publication_evidence(&mut wire, "symbols", 200)
                    .expect("operation evidence")
                    .expect("present evidence");
                assert_eq!(agreement.observe(Some(&evidence)), expected);
                assert_eq!(wire, json!({ (field): [] }));
            }
        }
        assert_eq!(
            agreement.observe(None),
            Err(SelectionUnavailable::InsufficientCoverage)
        );
    }

    #[test]
    fn publication_evidence_requires_a_valid_pair_from_the_operation() {
        for mut wire in [
            json!({"analyzer_revision":"analyzer-v1"}),
            json!({"corpus_revision":"corpus-v1"}),
            json!({"analyzer_revision":"", "corpus_revision":"corpus-v1"}),
            json!({"analyzer_revision":null, "corpus_revision":"corpus-v1"}),
            json!({"analyzer_revision":"analyzer-v1", "corpus_revision":4}),
        ] {
            assert!(publication_evidence(&mut wire, "sources", 200).is_err());
        }
        let mut old_peer = json!({"symbols": []});
        assert_eq!(
            publication_evidence(&mut old_peer, "symbols", 200).expect("old peer"),
            None
        );
        assert_eq!(old_peer, json!({"symbols": []}));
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
        let answer = exact_symbols(published(json!({"symbols":[]}))).expect("locator miss");
        assert!(answer.value.symbols.is_empty());
        assert_eq!(answer.evidence, Some(expected.clone()));
        let answer = source_declarations(published(json!({"results":[]}))).expect("position miss");
        assert!(answer.value.results.is_empty());
        assert_eq!(answer.evidence, Some(expected.clone()));
        let answer = source_bytes(published(json!({
            "outcome":"unavailable", "reason":"insufficient_coverage"
        })))
        .expect("source refusal");
        assert!(matches!(
            answer.value,
            rift_protocol::source_bytes::ReadSourceResult::Unavailable(_)
        ));
        assert_eq!(answer.evidence, Some(expected));
    }
}
