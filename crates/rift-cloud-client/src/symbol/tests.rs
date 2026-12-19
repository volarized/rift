use super::validate_request;
use rift_protocol::mcp_symbol::{SymbolsRequest, SymbolsResult};
use serde_json::{Value, json};

fn request() -> SymbolsRequest {
    serde_json::from_value(json!({"fqdn":"rift://symbol/rust/demo#Beacon","max_results":2}))
        .expect("request")
}
fn response() -> Value {
    json!({"revision":"rift://revision/cargo/demo@1.0.0","symbols":[{"fqdn":"rift://symbol/rust/demo#Beacon","candidates":[{"symbol":{"fqdn":"rift://symbol/rust/demo#Beacon","name":"Beacon","kind":"struct"},"sources":[{"uri":"rift://source?namespace=cargo&registry=crates.io&package=demo&revision=1.0.0&path=src/lib.rs#0-12","language":"rust","origin":{"location":"dependency","source_kind":"authored","package":{"manager":"cargo","registry":"crates.io","name":"demo","version":"1.0.0"}}}]}],"pagination":{"page":1,"pages":1,"max_results":2,"total":1}}]})
}
fn valid(value: Value, request: &SymbolsRequest) -> bool {
    serde_json::from_value::<SymbolsResult>(value)
        .is_ok_and(|answer| answer.is_valid_for_request(request))
}

#[test]
fn candidate_pages_keep_source_metadata_and_logical_addresses() {
    assert!(valid(response(), &request()));
}
#[test]
fn candidate_selection_checks_source_and_full_binding() {
    let mut request = request();
    request.source=Some(rift_protocol::identity::SourceAddress::parse("rift://source?namespace=cargo&registry=crates.io&package=demo&revision=1.0.0&path=other.rs").expect("source"));
    assert!(!valid(response(), &request));
    request.source = None;
    request.binding = Some(serde_json::from_value(json!({"module":"reader"})).expect("binding"));
    assert!(!valid(response(), &request));
    let mut selected = response();
    selected["symbols"][0]["candidates"][0]["binding"] = json!({"module":"reader"});
    assert!(valid(selected, &request));
}
#[test]
fn candidates_refuse_unrequested_metadata_and_wrong_addresses() {
    for (pointer, value) in [
        ("/symbols/0/fqdn", json!("rift://symbol/rust/other")),
        (
            "/symbols/0/candidates/0/symbol/fqdn",
            json!("rift://symbol/rust/other"),
        ),
        ("/symbols/0/pagination/total", json!(3)),
        ("/symbols/0/candidates/0/sources", json!([])),
    ] {
        let mut answer = response();
        *answer.pointer_mut(pointer).expect("field") = value;
        assert!(!valid(answer, &request()), "{pointer}");
    }
    let mut answer = response();
    answer["symbols"][0]["candidates"][0]["sources"][0]["documentation"] =
        json!([{"format":"markdown","text":"guide"}]);
    assert!(!valid(answer.clone(), &request()));
    let mut selected = request();
    selected
        .include
        .insert(rift_protocol::symbol_read::SymbolSourceInclude::Documentation);
    assert!(valid(answer, &selected));
}
#[test]
fn empty_selections_keep_request_order() {
    let request:SymbolsRequest=serde_json::from_value(json!({"fqdn":["rift://symbol/rust/demo#Missing","rift://symbol/rust/demo#Unanswered"],"max_results":2})).expect("request");
    let mut answer = json!({"revision":"rift://revision/cargo/demo@1.0.0","symbols":[{"fqdn":"rift://symbol/rust/demo#Missing","candidates":[],"pagination":{"page":1,"pages":0,"max_results":2,"total":0}},{"fqdn":"rift://symbol/rust/demo#Unanswered","candidates":[],"pagination":{"page":1,"pages":0,"max_results":2,"total":0}}]});
    assert!(valid(answer.clone(), &request));
    answer["symbols"].as_array_mut().expect("batch").reverse();
    assert!(!valid(answer, &request));
}
#[test]
fn candidate_request_enforces_one_based_pages_and_bounds() {
    let mut request = request();
    assert!(validate_request(&request).is_ok());
    request.page = 0;
    assert!(validate_request(&request).is_err());
    request.page = 1;
    request.max_results = 0;
    assert!(validate_request(&request).is_err());
    request.max_results = 10001;
    assert!(validate_request(&request).is_err());
}
#[test]
fn candidate_results_keep_fileless_sources() {
    let mut value = response();
    value["symbols"][0]["candidates"][0]["sources"][0]["uri"] = json!(
        "rift://source?namespace=cargo&registry=crates.io&package=demo&revision=1.0.0&key=intrinsic.Beacon"
    );
    assert!(valid(value, &request()));
}
