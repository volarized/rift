use super::{OperationFixture, StatusCode, assert_registered_field, operation_client};
use rift_protocol::mcp_symbol::SymbolsRequest;
use serde_json::{Value, json};

const OTHER_RESOLVER: &str = "rift://source?namespace=local&path=typeshed-0123456789abcdef0123456789abcdef01234567/stdlib/json/__init__.pyi";
const UNPINNED: &str =
    "rift://source?namespace=stdlib&runtime=cpython&path=typeshed-main/stdlib/json/__init__.pyi";
const OTHER_PATH: &str = "rift://source?namespace=stdlib&runtime=cpython&path=typeshed-0123456789abcdef0123456789abcdef01234567/stubs/json/__init__.pyi";

#[tokio::test]
async fn runtime_candidates_keep_the_selected_release_and_source() {
    let request:SymbolsRequest=serde_json::from_value(json!({"fqdn":"rift://symbol/python/json#dumps","revision":"rift://revision/stdlib/cpython@3.13.0"})).expect("request");
    let value = json!({"revision":"rift://revision/stdlib/cpython@3.13.0","symbols":[{"fqdn":"rift://symbol/python/json#dumps","candidates":[{"symbol":{"fqdn":"rift://symbol/python/json#dumps","name":"dumps","kind":"function"},"sources":[{"uri":"rift://source?namespace=stdlib&runtime=cpython&revision=3.13.0&path=json/__init__.py#0-5","language":"python","origin":{"location":"stdlib","source_kind":"authored","runtime":{"runtime":"cpython","version":"3.13.0"}}}]}],"pagination":{"page":1,"pages":1,"max_results":10,"total":1}}]});
    let (_server, client) = operation_client(OperationFixture::ExactSymbol(value.clone())).await;
    let answer = client
        .symbols_with_evidence(&request)
        .await
        .expect("runtime candidate")
        .value;
    assert_eq!(serde_json::to_value(answer).expect("answer"), value);
    let mut wrong = value;
    wrong["revision"] = json!("rift://revision/stdlib/cpython@3.12.0");
    let (_server, client) = operation_client(OperationFixture::ExactSymbol(wrong)).await;
    assert_registered_field(
        &client
            .symbols_with_evidence(&request)
            .await
            .expect_err("selected revision"),
        "rift.client.response_invalid",
        "body",
    );
}

const STUB_SOURCE: &str = "rift://source?namespace=stdlib&runtime=cpython&revision=3.13.0&path=typeshed-0123456789abcdef0123456789abcdef01234567/stdlib/json/__init__.pyi";

fn syntax_element_response(unit: &str) -> Value {
    json!({"contents":[{"uri":STUB_SOURCE,"mimeType":"text/plain","text":"dumps"}],
        "syntax":[{"index":0,"unit":unit,"kind":"identifier","language":"python","range":{"start":0,"end":5}}]})
}

#[tokio::test]
async fn runtime_syntax_read_accepts_only_the_selected_pinned_typeshed_stub() {
    use rift_protocol::source_bytes::{
        ReadSourceParams, ReadSourceResult, SourceContent, SourceInclude,
    };
    let mut request = ReadSourceParams::bytes(
        rift_protocol::identity::SourceAddress::parse(STUB_SOURCE).expect("runtime source"),
    );
    request.include.insert(SourceInclude::Syntax);
    let (_server, client) = operation_client(OperationFixture::Sources(
        syntax_element_response(STUB_SOURCE),
        StatusCode::OK,
    ))
    .await;
    let answer = client
        .read_source_with_evidence(&request)
        .await
        .map(|read| read.value)
        .expect("Typeshed syntax source");
    let ReadSourceResult::Read(read) = answer else {
        panic!("source bytes")
    };
    assert_eq!(
        read.syntax.expect("syntax")[0].unit.to_string(),
        STUB_SOURCE
    );
    let [SourceContent::Text { text, .. }] = read.contents.as_slice() else {
        panic!("text bytes")
    };
    assert_eq!(text, "dumps");
    for (field, value) in [
        ("/syntax/0/unit", json!(OTHER_RESOLVER)),
        ("/syntax/0/unit", json!(UNPINNED)),
        ("/syntax/0/unit", json!(OTHER_PATH)),
        ("/syntax/0/language", json!("rust")),
        (
            "/syntax/0/unit",
            json!(STUB_SOURCE.replace("cpython", "pypy")),
        ),
        (
            "/contents/0/uri",
            json!(STUB_SOURCE.replace("3.13.0", "3.12.0")),
        ),
    ] {
        let mut invalid = syntax_element_response(STUB_SOURCE);
        *invalid.pointer_mut(field).expect("fixture field") = value;
        let (_server, client) =
            operation_client(OperationFixture::Sources(invalid, StatusCode::OK)).await;
        let error = client
            .read_source_with_evidence(&request)
            .await
            .map(|read| read.value)
            .expect_err(field);
        assert_registered_field(&error, "rift.client.response_invalid", "body");
    }
}
