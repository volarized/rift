use super::{OperationFixture, StatusCode, assert_registered_field, operation_client};
use rift_protocol::symbol_read::ExactSymbolParams;
use serde_json::{Value, json};

const ID: &str = "rift://symbol/python/json/dumps";
const RELEASE: &str = "rift://revision/stdlib/cpython@3.13.0";
const IMPLEMENTATION: &str = "rift://source?namespace=stdlib&runtime=cpython&path=json/__init__.py";
const STUB: &str = "rift://source?namespace=stdlib&runtime=cpython&path=typeshed-0123456789abcdef0123456789abcdef01234567/stdlib/json/__init__.pyi";
const OTHER_RESOLVER: &str = "rift://source?namespace=local&path=typeshed-0123456789abcdef0123456789abcdef01234567/stdlib/json/__init__.pyi";
const UNPINNED: &str =
    "rift://source?namespace=stdlib&runtime=cpython&path=typeshed-main/stdlib/json/__init__.pyi";
const OTHER_PATH: &str = "rift://source?namespace=stdlib&runtime=cpython&path=typeshed-0123456789abcdef0123456789abcdef01234567/stubs/json/__init__.pyi";

fn declaration(origin: &Value, unit: &str) -> Value {
    json!({
        "origin": origin, "unit": unit, "range": {"start":0,"end":5}, "line":1,
        "signature_indices":[], "type_indices":[], "documentation_indices":[],
    })
}

fn symbol_response() -> Value {
    let runtime = json!({
        "location":"stdlib", "source_kind":"authored",
        "runtime":{"runtime":"cpython", "version":"3.13.0"},
    });
    let external = json!({"location":"external", "source_kind":"authored"});
    json!({
        "outcome":"found", "revision":RELEASE, "pagination":{"page":1,"pages":1,"max_results":10,"total":2},
        "symbol":{"fqdn":ID,"name":"dumps","kind":"function","language":"python","origin":runtime},
        "declarations":[declaration(&runtime, IMPLEMENTATION), declaration(&external, STUB)],
    })
}

/// Puts the declarations in the source address order a valid answer keeps, so a refusal names
/// the mutated field rather than the order.
fn sort_declarations(answer: &mut Value) {
    answer["declarations"]
        .as_array_mut()
        .expect("fixture declarations")
        .sort_by(|left, right| left["unit"].as_str().cmp(&right["unit"].as_str()));
}

#[tokio::test]
async fn runtime_declarations_include_only_the_pinned_typeshed_stub() {
    let request: ExactSymbolParams = serde_json::from_value(
        json!({"fqdn":ID,"revision":RELEASE,"context":{"kind":"runtime","runtime":"cpython"}}),
    )
    .expect("exact runtime request");
    let expected = symbol_response();
    let (_server, client) = operation_client(OperationFixture::ExactSymbol(expected.clone())).await;
    let answer = client
        .symbol_with_evidence(&request)
        .await
        .map(|read| read.value)
        .expect("paired declarations");
    assert_eq!(serde_json::to_value(answer).expect("answer"), expected);

    let mut reversed = expected.clone();
    reversed["declarations"]
        .as_array_mut()
        .expect("fixture contributions")
        .reverse();
    let (_server, client) = operation_client(OperationFixture::ExactSymbol(reversed)).await;
    let error = client
        .symbol_with_evidence(&request)
        .await
        .map(|read| read.value)
        .expect_err("reversed contribution order");
    assert_registered_field(&error, "rift.client.response_invalid", "body");

    for (field, value) in [
        ("/declarations/1/unit", json!(OTHER_RESOLVER)),
        ("/declarations/1/unit", json!(UNPINNED)),
        ("/declarations/1/unit", json!(OTHER_PATH)),
        (
            "/declarations/1/origin",
            expected["symbol"]["origin"].clone(),
        ),
        ("/revision", json!("rift://revision/stdlib/cpython@3.12.0")),
        ("/symbol/fqdn", json!("rift://symbol/python/json/loads")),
    ] {
        let mut invalid = expected.clone();
        *invalid.pointer_mut(field).expect("fixture field") = value;
        sort_declarations(&mut invalid);
        let (_server, client) = operation_client(OperationFixture::ExactSymbol(invalid)).await;
        let error = client
            .symbol_with_evidence(&request)
            .await
            .map(|read| read.value)
            .expect_err(field);
        assert_registered_field(&error, "rift.client.response_invalid", "body");
    }

    let other_id = "rift://symbol/python/json/dumps";
    let other_release = "rift://revision/stdlib/pypy@3.13.0";
    let other_request: ExactSymbolParams =
        serde_json::from_value(json!({"fqdn":other_id,"revision":other_release,"context":{"kind":"runtime","runtime":"pypy"}}))
            .expect("different runtime request");
    let mut other = expected;
    other["revision"] = json!(other_release);
    other["symbol"]["fqdn"] = json!(other_id);
    other["symbol"]["origin"]["runtime"]["runtime"] = json!("pypy");
    other["declarations"][0]["origin"] = other["symbol"]["origin"].clone();
    other["declarations"][0]["unit"] =
        json!("rift://source?namespace=stdlib&runtime=pypy&path=json/__init__.py");
    sort_declarations(&mut other);
    let (_server, client) = operation_client(OperationFixture::ExactSymbol(other)).await;
    let error = client
        .symbol_with_evidence(&other_request)
        .await
        .map(|read| read.value)
        .expect_err("unrelated runtime with stub");
    assert_registered_field(&error, "rift.client.response_invalid", "body");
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
