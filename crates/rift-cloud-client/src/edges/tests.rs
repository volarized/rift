use super::{OperationFixture, operation_client};
use serde_json::{Value, json};
const SEED: &str = "rift://symbol/rust/demo#entry";
const TARGET: &str = "rift://symbol/rust/demo#helper";
const SOURCE: &str = "rift://source?namespace=cargo&registry=crates.io&package=demo&revision=1.0.0&path=src/lib.rs#0-100";
pub(crate) fn request() -> rift_protocol::mcp_edges::EdgesRequest {
    serde_json::from_value(
        json!({"fqdn":SEED,"direction":"out","revision":"rift://revision/cargo/demo@1.0.0"}),
    )
    .expect("occurrence request")
}
fn page() -> Value {
    json!({"revision":"rift://revision/cargo/demo@1.0.0","analyzer_revision":"analyzer-v1","corpus_revision":"corpus-v1","symbols":[{"fqdn":SEED,"candidates":[{"sources":[SOURCE],"edges":[{"from":SOURCE,"to":TARGET,"kind":"call","kinds":["calls"],"entries":[{"range":{"start":10,"end":16},"derivation":"resolution"},{"range":{"start":20,"end":26},"derivation":"resolution"}]}]}],"pagination":{"page":1,"pages":1,"max_results":10,"total":1}}]})
}
async fn read(
    value: Value,
) -> Result<rift_protocol::mcp_edges::EdgesResult, rift_error::RiftError> {
    let (_server, client) = operation_client(OperationFixture::Edges {
        pages: vec![value],
        advertised: true,
    })
    .await;
    client
        .edges_with_evidence(&request())
        .await
        .map(|read| read.value)
}
#[tokio::test]
async fn cached_edge_capability_does_not_retry_an_unsupported_operation() {
    let (server,client)=operation_client(OperationFixture::EdgeRefusal{value:json!({"type":"about:blank","title":"Service unavailable","detail":"Service unavailable","status":503,"code":"rift.server.read_unsupported"}),problem:true}).await;
    client.capabilities().await.expect("capabilities");
    assert_eq!(
        client
            .edges_with_evidence(&request())
            .await
            .expect_err("unsupported")
            .slug()
            .as_str(),
        "rift.server.read_unsupported"
    );
    assert_eq!(
        server
            .state
            .request_log
            .lock()
            .await
            .iter()
            .filter(|request| request.path.ends_with("/edges"))
            .count(),
        1
    );
}
#[tokio::test]
async fn failed_edge_reads_return_one_typed_error() {
    let (_server, client) = operation_client(OperationFixture::EdgeRefusal {
        value: json!({"type":"about:blank", "title":"Service unavailable", "detail":"read deadline elapsed", "status":503, "code":"rift.server.read_unavailable"}),
        problem: true,
    }).await;
    let error = client
        .edges_with_evidence(&request())
        .await
        .expect_err("failed read");
    assert_eq!(
        error.slug(),
        rift_error::errors::server::read_unavailable::SLUG
    );
}

#[tokio::test]
async fn occurrence_pages_preserve_parallel_records_and_original_selection() {
    let (server, client) = operation_client(OperationFixture::Edges {
        pages: vec![page()],
        advertised: true,
    })
    .await;
    let result = client
        .edges_with_evidence(&request())
        .await
        .expect("occurrences");
    let value = serde_json::to_value(result.value).expect("result");
    assert_eq!(
        value["symbols"][0]["candidates"][0]["edges"][0]["entries"]
            .as_array()
            .expect("entries")
            .len(),
        2
    );
    let requests = server.state.request_log.lock().await;
    let body = &requests
        .iter()
        .find(|request| request.path.ends_with("/edges"))
        .expect("edge request")
        .body;
    let body: Value = serde_json::from_slice(body).expect("body");
    assert_eq!(body["fqdn"], SEED);
    assert_eq!(body["direction"], "out");
    assert_eq!(body["revision"], "rift://revision/cargo/demo@1.0.0");
}
#[tokio::test]
async fn occurrence_pages_require_selected_sources_and_independent_entries() {
    for pointer in [
        "/symbols/0/candidates/0/sources",
        "/symbols/0/candidates/0/edges/0/entries",
    ] {
        let mut value = page();
        *value.pointer_mut(pointer).expect("field") = json!([]);
        assert!(read(value).await.is_err(), "{pointer}");
    }
}
#[tokio::test]
async fn edge_failure_never_exposes_a_batch_with_a_changed_address() {
    let mut value = page();
    value["symbols"][0]["fqdn"] = json!(TARGET);
    assert!(read(value).await.is_err());
}
#[tokio::test]
async fn edge_capability_refusals_are_explicit() {
    let (_server, client) = operation_client(OperationFixture::Edges {
        pages: vec![page()],
        advertised: false,
    })
    .await;
    assert!(client.edges_with_evidence(&request()).await.is_err());
}
#[tokio::test]
async fn empty_candidate_adjacency_and_missing_candidates_stay_distinct() {
    let mut value = page();
    value["symbols"][0]["candidates"][0]["edges"] = json!([]);
    assert_eq!(serde_json::to_value(read(value).await.expect("empty adjacency")).expect("value")["symbols"][0]["candidates"].as_array().expect("candidate").len(),1);
    let mut value = page();
    value["symbols"][0]["candidates"] = json!([]);
    value["symbols"][0]["pagination"] = json!({"page":1,"pages":0,"max_results":10,"total":0});
    assert_eq!(
        serde_json::to_value(read(value).await.expect("absence")).expect("value")["symbols"][0]["candidates"],
        json!([])
    );
}
#[tokio::test]
async fn candidate_pages_follow_the_selected_window() {
    let mut value = page();
    value["symbols"][0]["pagination"]["page"] = json!(2);
    assert!(read(value).await.is_err());
}
#[tokio::test]
async fn merged_edge_providers_are_requested_and_default_edges_omit_them() {
    let mut value = page();
    value["symbols"][0]["candidates"][0]["edges"][0]["providers"] = json!(["engine", "static"]);
    let (_server, client) = operation_client(OperationFixture::Edges {
        pages: vec![value],
        advertised: true,
    })
    .await;
    let mut selected = request();
    selected.include = Some(rift_protocol::mcp_edges::EdgesInclude { providers: true });
    let answer = client
        .edges_with_evidence(&selected)
        .await
        .expect("providers");
    assert_eq!(
        serde_json::to_value(answer.value).expect("value")["symbols"][0]["candidates"][0]["edges"]
            [0]["providers"],
        json!(["engine", "static"])
    );
    let default = read(page()).await.expect("default occurrences");
    let rift_protocol::mcp_edges::SymbolEdgesResult { candidates, .. } = &default.symbols[0];
    assert!(candidates[0].edges[0].providers.is_empty());
}
#[tokio::test]
async fn occurrence_pages_refuse_singular_wire_provider() {
    let mut value = page();
    value["symbols"][0]["candidates"][0]["edges"][0]["provider"] = json!("static");
    assert!(read(value).await.is_err());
}
#[tokio::test]
async fn occurrence_pages_require_publication_evidence() {
    for key in ["analyzer_revision", "corpus_revision"] {
        let mut value = page();
        value.as_object_mut().expect("page").remove(key);
        assert!(read(value).await.is_err());
    }
}

#[tokio::test]
async fn edge_subject_batches_respect_the_advertised_bound() {
    let (server, client) = operation_client(OperationFixture::EdgeBounds {
        pages: vec![page()],
        bounds: rift_protocol::edge_read::EdgeBounds {
            max_ids: 1,
            max_kinds: 16,
            max_edges: 100,
            max_occurrences: 100,
            max_symbols: 100,
            max_sources: 100,
        },
        page_limit_min: 1,
        page_limit_max: 100,
    })
    .await;
    let mut selected = request();
    selected.fqdn = serde_json::from_value(json!([SEED, TARGET])).expect("addresses");
    assert!(client.edges_with_evidence(&selected).await.is_err());
    assert_eq!(
        server
            .state
            .request_log
            .lock()
            .await
            .iter()
            .filter(|request| request.path.ends_with("/edges"))
            .count(),
        0
    );
}

#[tokio::test]
async fn occurrence_candidates_require_the_entire_selected_binding() {
    let mut value = page();
    value["symbols"][0]["candidates"][0]["binding"] = json!({"mode":"import","condition":"node"});
    let (_server, client) = operation_client(OperationFixture::Edges {
        pages: vec![value],
        advertised: true,
    })
    .await;
    let mut selected = request();
    selected.binding =
        Some(serde_json::from_value(json!({"mode":"import","condition":"node"})).expect("binding"));
    assert!(client.edges_with_evidence(&selected).await.is_ok());
    selected.binding =
        Some(serde_json::from_value(json!({"mode":"import"})).expect("partial binding"));
    assert!(client.edges_with_evidence(&selected).await.is_err());
}

#[tokio::test]
async fn repository_edge_references_answer_with_the_selected_commit() {
    let mut value = page();
    let commit = "0123456789abcdef0123456789abcdef01234567";
    value["revision"] = json!(format!("rift://revision/git/{commit}"));
    let source = format!(
        "rift://source?namespace=git&host=example.com&repository=acme/demo&revision={commit}&path=src/lib.rs#0-100"
    );
    value["symbols"][0]["candidates"][0]["sources"] = json!([source]);
    value["symbols"][0]["candidates"][0]["edges"][0]["from"] = json!(source);
    let (_server, client) = operation_client(OperationFixture::Edges {
        pages: vec![value],
        advertised: true,
    })
    .await;
    let client=client.with_read_context(serde_json::from_value(json!({"repositories":[{"host":"example.com","repository":"acme/demo","revision":"HEAD"}]})).expect("repository context")).expect("context");
    let mut selected = request();
    selected.revision = Some(
        rift_protocol::revision::Revision::parse("rift://revision/git/HEAD").expect("reference"),
    );
    assert!(client.edges_with_evidence(&selected).await.is_ok());
    selected.revision = Some(
        rift_protocol::revision::Revision::parse(
            "rift://revision/git/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        )
        .expect("other commit"),
    );
    assert!(client.edges_with_evidence(&selected).await.is_err());
}

#[tokio::test]
async fn raw_edge_pages_retain_every_original_record() {
    let mut answer = page();
    let source = SOURCE.replace("0-100", "0-1000");
    answer["symbols"][0]["candidates"][0]["sources"] = json!([source]);
    answer["symbols"][0]["candidates"][0]["edges"][0]["from"] = json!(source);
    answer["symbols"][0]["candidates"][0]["edges"][0]["entries"] = Value::Array(
        (0..101)
            .map(|start| json!({"range":{"start":start,"end":start+1},"derivation":"resolution"}))
            .collect(),
    );
    let answer = read(answer).await.expect("all original records");
    let rift_protocol::mcp_edges::SymbolEdgesResult { candidates, .. } = &answer.symbols[0];
    assert_eq!(candidates[0].edges[0].entries.len(), 101);
}

#[tokio::test]
async fn edge_source_owner_matches_the_selected_source() {
    let mut request = request();
    request.source =
        Some(rift_protocol::identity::SourceAddress::parse(SOURCE).expect("selected source"));
    for (source, accepted) in [
        (SOURCE.to_owned(), true),
        (SOURCE.replace("package=demo", "package=other"), false),
    ] {
        let mut value = page();
        value["symbols"][0]["candidates"][0]["sources"] = json!([source]);
        value["symbols"][0]["candidates"][0]["edges"][0]["from"] = json!(source);
        let (_server, client) = operation_client(OperationFixture::Edges {
            pages: vec![value],
            advertised: true,
        })
        .await;
        assert_eq!(client.edges_with_evidence(&request).await.is_ok(), accepted);
    }
}
