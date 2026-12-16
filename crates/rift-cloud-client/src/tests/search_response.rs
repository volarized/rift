use super::*;

#[tokio::test]
async fn generated_search_operation_preserves_the_shared_refusal() {
    use rift_protocol::search_read::SearchUnavailable;
    use rift_protocol::symbol_read::SymbolUnavailableReason;
    let value = json!({
        "outcome":"unavailable", "reason":"no_results_found",
        "view":{"id":"held.search", "expires_at":"2099-01-01T00:00:00Z"}
    });
    for media in ["application/json", "Application/JSON; charset=utf-8"] {
        let server = FixtureServer::start(FixtureMode::SearchRefusal(value.clone(), Some(media)))
            .await
            .expect("search fixture");
        let response = reqwest::Client::new()
            .post(format!("{}/v1/search", server.endpoint))
            .send()
            .await
            .expect("HTTP response");
        let SearchPackagesResponse::ServiceUnavailableSearchUnavailable(unavailable) =
            SearchPackagesRequest::parse_response(response)
                .await
                .expect("typed response")
        else {
            panic!("a JSON refusal must retain its shared search type");
        };
        let expected: SearchUnavailable = serde_json::from_value(value.clone()).expect("refusal");
        assert_eq!(unavailable, expected);
        assert!(matches!(
            unavailable,
            SearchUnavailable::Unavailable {
                reason: SymbolUnavailableReason::NoResultsFound,
                ..
            }
        ));
    }
}

#[tokio::test]
async fn generated_search_operation_distinguishes_problem_media_and_invalid_media() {
    for media in [
        Some("application/problem+json"),
        Some("Application/Problem+JSON; charset=utf-8"),
    ] {
        let value: serde_json::Value =
            serde_json::from_str(&problem_json(StatusCode::SERVICE_UNAVAILABLE))
                .expect("problem fixture");
        let server = FixtureServer::start(FixtureMode::SearchRefusal(value, media))
            .await
            .expect("search fixture");
        let response = reqwest::Client::new()
            .post(format!("{}/v1/search", server.endpoint))
            .send()
            .await
            .expect("HTTP response");
        assert!(
            matches!(SearchPackagesRequest::parse_response(response).await.expect("problem"),
            SearchPackagesResponse::ServiceUnavailableProblemDetails(problem) if problem.status == 503)
        );
    }
    for media in [None, Some("application/jsonl"), Some("text/plain")] {
        let server = FixtureServer::start(FixtureMode::SearchRefusal(
            json!({"outcome":"unavailable", "reason":"no_results_found"}),
            media,
        ))
        .await
        .expect("search fixture");
        let response = reqwest::Client::new()
            .post(format!("{}/v1/search", server.endpoint))
            .send()
            .await
            .expect("HTTP response");
        assert!(matches!(
            SearchPackagesRequest::parse_response(response)
                .await
                .expect("unknown media"),
            SearchPackagesResponse::Unknown
        ));
    }
}
