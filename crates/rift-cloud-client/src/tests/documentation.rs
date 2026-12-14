use super::*;
use serde_json::{Value, json};

fn capabilities() -> Capabilities {
    let mut value: Capabilities = serde_json::from_str(&capabilities_json()).expect("capabilities");
    value.supported_features.extend([
        "documentation_search".to_owned(),
        "symbol_documentation".to_owned(),
    ]);
    value.documentation_revision = Some("0123abcd".to_owned());
    value
}

fn hit() -> Value {
    let owner = json!({"source":{"kind":"package","unit":"rift://source/cargo/demo/~/README.md"}});
    json!({
        "documentation_revision":"0123abcd",
        "block":{"identity":"1".repeat(64),"source":owner,"content_digest":"2".repeat(64),
            "range":{"start":0,"end":40},"line":1,"kind":"prose"},
        "source":{"identity":owner,"revision":"3".repeat(64),"content_digest":"4".repeat(64),
            "origin":{"location":"dependency","package":package_json("demo"),"source_kind":"authored"},
            "format":"markdown","media_type":"text/markdown","selection":"package_archive","byte_length":40}
    })
}

pub(super) fn page() -> Value {
    let mut value = search_page_json("demo", None, "analyzer-v1", "first");
    value["documentation_revision"] = json!("0123abcd");
    value["items"] = json!([{"hit":{"target":"documentation","documentation":hit()},
        "unit":"rift://source/cargo/demo/~/README.md","range":{"start":0,"end":40},"line":1,
        "source":"guide","matched_by":["content","documentation","ranked"]}]);
    value
}

fn stored_pages() -> (Value, Value) {
    let mut search = page();
    search["items"][0]["hit"]["documentation"]["documentation_revision"] = json!("abcdef01");
    let mut current = search["items"][0].clone();
    current["unit"] = json!("rift://source/cargo/other/~/README.md");
    current["hit"]["documentation"]["documentation_revision"] = json!("0123abcd");
    current["hit"]["documentation"]["block"]["identity"] = json!("6".repeat(64));
    current["hit"]["documentation"]["source"]["origin"]["package"] = package_json("other");
    current["hit"]["documentation"]["source"]["identity"]["source"]["unit"] =
        json!("rift://source/cargo/other/~/README.md");
    current["hit"]["documentation"]["block"]["source"] =
        current["hit"]["documentation"]["source"]["identity"].clone();
    search["items"]
        .as_array_mut()
        .expect("documentation items")
        .push(current);

    let mut symbols = symbol_result_json("demo", "first");
    symbols["symbols"][0]["candidates"][0]["sources"][0]["documentation"] =
        json!([{"format":"markdown","text":"guide"}]);
    (search, symbols)
}

fn mixed_search_request() -> PackageSearchRequest {
    let mut request = request();
    let mut other = package_request();
    other.name = "other".to_owned();
    request.packages = Some(vec![package_request(), other]);
    request
}

fn mixed_symbol_request() -> SymbolsParams {
    let mut request = symbol_request();
    request
        .include
        .insert(rift_protocol::symbol_read::SymbolSourceInclude::Documentation);
    request
}

#[tokio::test]
async fn native_http_reads_preserve_old_and_current_documentation() {
    let (search, symbols) = stored_pages();
    let mut expected_search: PackageSearchPage =
        serde_json::from_value(search.clone()).expect("stored search");
    expected_search.pagination =
        rift_protocol::read::Pagination::new(1, 20, expected_search.items.len() as u64);
    let (_server, client) = operation_client(OperationFixture::Documentation {
        search,
        symbols: symbols.clone(),
    })
    .await;
    assert_eq!(
        client
            .search_packages(&mixed_search_request(), 20, 1)
            .await
            .expect("stored search"),
        expected_search
    );
    let actual =
        canonical_symbol_response(symbols.clone(), &mixed_symbol_request(), SOURCE_BYTES_MAX)
            .await
            .expect("source documentation");
    let expected: SymbolsResult = serde_json::from_value(symbols).expect("candidate response");
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn native_http_all_search_keeps_lexical_source_beside_stored_documentation() {
    let (mut search, symbols) = stored_pages();
    let mut lexical = search_page_json("demo", None, "analyzer-v1", "first")["items"][0].clone();
    lexical["source"] = json!("demo");
    search["items"]
        .as_array_mut()
        .expect("search items")
        .push(lexical);
    let mut expected: PackageSearchPage =
        serde_json::from_value(search.clone()).expect("mixed target page");
    let (_server, client) =
        operation_client(OperationFixture::Documentation { search, symbols }).await;
    let mut request = mixed_search_request();
    request.target = Some(PackageSearchRequestTarget::All);
    let actual = client
        .search_packages(&request, 20, 1)
        .await
        .expect("lexical and documentation reads");
    expected.pagination = rift_protocol::read::Pagination::new(1, 20, expected.items.len() as u64);
    assert_eq!(actual, expected);
    for item in actual.items {
        domain::search_hit_identity(&item).expect("candidate identity");
        assert!(item.source.is_some());
    }
}

#[tokio::test]
async fn native_http_stored_documentation_refuses_foreign_origins_and_invalid_revisions() {
    for (pointer, replacement, field) in [
        (
            "/items/0/hit/documentation/source/origin/package/name",
            json!("foreign"),
            "documentation",
        ),
        (
            "/items/0/hit/documentation/documentation_revision",
            json!("invalid"),
            "documentation",
        ),
        (
            "/documentation_revision",
            json!("abcdef01"),
            "documentation_revision",
        ),
        (
            "/items/0/hit/documentation/block/range/end",
            json!(41),
            "documentation",
        ),
    ] {
        let (mut search, symbols) = stored_pages();
        *search.pointer_mut(pointer).expect("stored field") = replacement;
        let (_server, client) =
            operation_client(OperationFixture::Documentation { search, symbols }).await;
        assert_registered_field(
            &client
                .search_packages(&mixed_search_request(), 20, 1)
                .await
                .expect_err("stored documentation refusal"),
            "rift.client.response_invalid",
            field,
        );
    }
}

#[tokio::test]
async fn candidate_documentation_checks_target_and_metadata_format() {
    let (_, original) = stored_pages();
    for (pointer, value) in [
        ("/symbols/0/fqdn", json!("rift://symbol/rust/other")),
        (
            "/symbols/0/candidates/0/sources/0/documentation/0/format",
            json!("invalid"),
        ),
    ] {
        let mut answer = original.clone();
        *answer.pointer_mut(pointer).expect("field") = value;
        assert!(
            canonical_symbol_response(answer, &mixed_symbol_request(), SOURCE_BYTES_MAX)
                .await
                .is_err()
        );
    }
}

fn request() -> PackageSearchRequest {
    let mut value = search_request();
    value.target = Some(PackageSearchRequestTarget::Documentation);
    value.include = Some(crate::PackageSearchRequestInclude {
        source: Some(true),
        providers: None,
    });
    value
}

fn refuses_search(value: Value, field: &'static str) {
    let value = serde_json::from_value(value).expect("generated page");
    assert_registered_field(
        &validate_search_page(&request(), &capabilities(), &value, SOURCE_BYTES_MAX)
            .expect_err("documentation refusal"),
        "rift.client.response_invalid",
        field,
    );
}

#[test]
fn documentation_pages_validate_identity_fields_and_requested_source() {
    let value: PackageSearchPage = serde_json::from_value(page()).expect("generated page");
    validate_search_page(&request(), &capabilities(), &value, SOURCE_BYTES_MAX)
        .expect("valid documentation page");
    domain::search_hit_identity(&value.items[0]).expect("candidate identity");
    assert_eq!(
        value.items[0].matched_by,
        [
            rift_protocol::read::MatchedField::Content,
            rift_protocol::read::MatchedField::Documentation,
            rift_protocol::read::MatchedField::Ranked
        ]
    );
    let mut without_source = request();
    without_source.include = None;
    assert_registered_field(
        &validate_search_page(&without_source, &capabilities(), &value, SOURCE_BYTES_MAX)
            .expect_err("unrequested documentation source refusal"),
        "rift.client.response_invalid",
        "source",
    );
    assert!(
        validate_search_page(&search_request(), &capabilities(), &value, SOURCE_BYTES_MAX).is_err()
    );
    let mut no_feature = capabilities();
    no_feature
        .supported_features
        .retain(|feature| feature != "documentation_search");
    assert!(validate_search_page(&request(), &no_feature, &value, SOURCE_BYTES_MAX).is_err());
}

#[test]
fn discovery_documentation_accepts_omitted_or_empty_package_selection() {
    let value: PackageSearchPage = serde_json::from_value(page()).expect("documentation page");
    for packages in [None, Some(Vec::new())] {
        let mut request = request();
        request.packages = packages;
        validate_search_page(&request, &capabilities(), &value, SOURCE_BYTES_MAX)
            .expect("discovery documentation");
    }
    let mut request = request();
    let mut other = package_request();
    other.name = "other".to_owned();
    request.packages = Some(vec![other]);
    assert_registered_field(
        &validate_search_page(&request, &capabilities(), &value, SOURCE_BYTES_MAX)
            .expect_err("registered refusal"),
        "rift.client.response_invalid",
        "package",
    );
}

#[test]
fn documentation_pages_refuse_foreign_packages_and_invalid_metadata() {
    for (pointer, replacement, field) in [
        (
            "/items/0/hit/documentation/source/origin/package/name",
            json!("other"),
            "documentation",
        ),
        (
            "/items/0/hit/documentation/documentation_revision",
            json!("invalid"),
            "documentation",
        ),
        ("/items/0/matched_by", json!([]), "documentation"),
        (
            "/documentation_revision",
            json!("abcdef01"),
            "documentation_revision",
        ),
        ("/analyzer_revision", json!(""), "revision"),
        (
            "/warnings",
            json!([{"code":"source_unavailable","detail":""}]),
            "warnings",
        ),
    ] {
        let mut value = page();
        *value.pointer_mut(pointer).expect("fixture field") = replacement;
        refuses_search(value, field);
    }
    let mut duplicate = page();
    let item = duplicate["items"][0].clone();
    duplicate["items"].as_array_mut().expect("items").push(item);
    refuses_search(duplicate, "duplicate_item");
    let mut symbol = search_page_json("demo", None, "analyzer-v1", "first");
    symbol["documentation_revision"] = json!("0123abcd");
    refuses_search(symbol, "target");
}

#[test]
fn documentation_excerpt_bound_covers_total_page() {
    let maximum = rift_protocol::documentation::DOCUMENTATION_EXCERPT_BYTES_MAX as usize;
    let bytes = maximum / 2 + 1;
    let mut value = page();
    value["items"][0]["hit"]["documentation"]["block"]["range"]["end"] = json!(bytes);
    value["items"][0]["hit"]["documentation"]["source"]["byte_length"] = json!(bytes);
    value["items"][0]["range"]["end"] = json!(bytes);
    value["items"][0]["source"] = json!("x".repeat(bytes));
    let mut second = value["items"][0].clone();
    second["hit"]["documentation"]["block"]["identity"] = json!("6".repeat(64));
    value["items"].as_array_mut().expect("items").push(second);
    refuses_search(value, "source");
}

#[tokio::test]
async fn symbol_documentation_requires_requested_metadata() {
    let (_, value) = stored_pages();
    canonical_symbol_response(value.clone(), &mixed_symbol_request(), SOURCE_BYTES_MAX)
        .await
        .expect("metadata");
    assert!(
        canonical_symbol_response(value, &symbol_request(), SOURCE_BYTES_MAX)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn symbol_answer_carrying_declaration_source_is_refused() {
    let request = symbol_request();
    canonical_symbol_response(
        symbol_result_json("demo", "first"),
        &request,
        SOURCE_BYTES_MAX,
    )
    .await
    .expect("declaration without source");
    for field in ["source", "source_complete", "syntax_element"] {
        let mut value = symbol_result_json("demo", "first");
        value["symbols"][0]["candidates"][0]["sources"][0][field] = json!("demo");
        assert!(
            canonical_symbol_response(value, &request, SOURCE_BYTES_MAX)
                .await
                .is_err(),
            "{field}"
        );
    }
}

#[test]
fn documentation_capabilities_require_matching_revision() {
    for revision in [None, Some("invalid".to_owned())] {
        let mut value = capabilities();
        value.documentation_revision = revision;
        assert_registered_field(
            &validate_capabilities(&value).expect_err("documentation revision refusal"),
            "rift.client.response_invalid",
            "documentation_revision",
        );
    }
}
