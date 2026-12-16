use super::*;

fn catalog_value() -> serde_json::Value {
    let mut capabilities: serde_json::Value =
        serde_json::from_str(&capabilities_json()).expect("capabilities");
    capabilities["supported_package_managers"] = json!([]);
    capabilities["supported_features"] = json!(["sources"]);
    capabilities["required_search_fields"] = json!([]);
    json!({"capabilities": capabilities, "namespaces": [
        {"namespace":"git","features":["sources"],"packages":2,"symbols":7,"edges":3},
        {"namespace":"stdlib","features":["sources"],"packages":1,"symbols":5,"edges":0}
    ]})
}

fn catalog() -> Stats {
    serde_json::from_value(catalog_value()).expect("catalog")
}

#[test]
fn catalog_discovery_accepts_repositories_and_runtimes_without_packages_or_search() {
    let value = catalog();
    validate_stats(&value).expect("source catalog");
    assert_eq!(value.namespaces[0].symbols, 7);
    assert_eq!(value.namespaces[1].edges, 0);
    let mut empty = value;
    empty.namespaces.clear();
    empty.capabilities.supported_features.clear();
    validate_stats(&empty).expect("empty catalog");
}

#[test]
fn catalog_refuses_ambiguous_names_unadvertised_features_and_excess_rows() {
    let value = catalog();
    for kind in 0..7 {
        let mut invalid = value.clone();
        match kind {
            0 => invalid.namespaces[0].namespace.clear(),
            1 => invalid.namespaces[0].namespace = "x".repeat(129),
            2 => invalid.namespaces.swap(0, 1),
            3 => invalid.namespaces[1].namespace = "git".to_owned(),
            4 => invalid.namespaces[0].features.push("symbols".to_owned()),
            5 => invalid.namespaces[0].features.push("sources".to_owned()),
            _ => invalid.namespaces = vec![value.namespaces[0].clone(); 33],
        }
        assert_registered_field(
            &validate_stats(&invalid).expect_err("invalid catalog"),
            "rift.client.response_invalid",
            "namespaces",
        );
    }
}

#[test]
fn catalog_capability_lists_accept_bounds_and_refuse_duplicates() {
    let mut value = catalog().capabilities;
    value.supported_package_managers = (0..32).map(|i| format!("manager{i}")).collect();
    validate_capabilities(&value).expect("manager bound");
    value.supported_package_managers.push("overflow".to_owned());
    assert!(validate_capabilities(&value).is_err());
    value.supported_package_managers.clear();
    value.supported_features.push("sources".to_owned());
    assert!(validate_capabilities(&value).is_err());
}

#[test]
fn catalog_feature_discovery_refuses_unadvertised_reads_before_transport() {
    let value = catalog().capabilities;
    assert_registered_field(
        &validate_search_request_for_capabilities(&search_request(), 10, &value)
            .expect_err("search not advertised"),
        "rift.client.configuration_invalid",
        "feature",
    );
    assert!(require_feature(&value, Feature::Symbols).is_err());
    assert!(require_feature(&value, Feature::Sources).is_ok());
}

#[tokio::test]
async fn catalog_discovery_caches_capabilities_and_refuses_unadvertised_transport() {
    let server = FixtureServer::start(FixtureMode::Catalog(catalog_value()))
        .await
        .expect("catalog server");
    let client = GlobalClient::new_with_token(server.config(), Some("catalog-token".to_owned()))
        .expect("client");
    let answer = client.stats().await.expect("catalog read");
    assert_eq!(answer.namespaces[0].namespace, "git");
    client.capabilities().await.expect("cached capabilities");
    client
        .search_packages(&search_request(), 10, 1)
        .await
        .expect_err("search not advertised");
    client
        .symbols_with_evidence(&symbol_request())
        .await
        .expect_err("symbols not advertised");
    assert_eq!(server.state.requests.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn malformed_catalog_is_refused_before_capabilities_are_cached() {
    let mut value = catalog_value();
    value["namespaces"][0]["features"] = json!(["search"]);
    let server = FixtureServer::start(FixtureMode::Catalog(value))
        .await
        .expect("catalog server");
    let client = GlobalClient::new_with_token(server.config(), Some("catalog-token".to_owned()))
        .expect("client");
    assert_registered_field(
        &client.stats().await.expect_err("catalog features disagree"),
        "rift.client.response_invalid",
        "namespaces",
    );
    assert!(client.fresh_capabilities().await.is_none());
}

pub(super) const INDEXING_PROGRESS: &str = "the index is still indexing 12 of 20 files after 10000ms; resend the request once indexing finishes";

#[tokio::test]
async fn remote_readiness_failure_keeps_the_shared_type_and_indexing_progress() {
    let (server, client) = operation_client(OperationFixture::Readiness).await;
    for endpoint in [
        crate::contract::Endpoint::Search,
        crate::contract::Endpoint::Symbols,
    ] {
        let error = operation_failure(&client, endpoint)
            .await
            .expect("readiness refusal");
        assert_eq!(error.slug().as_str(), "rift.server.read_unavailable");
        assert_eq!(error_text_field(&error, "detail"), INDEXING_PROGRESS);
        assert_eq!(
            error_text_field(&error, "operation"),
            endpoint.operation_id()
        );
    }
    assert_eq!(server.state.requests.load(Ordering::SeqCst), 3);
}
