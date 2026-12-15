use super::*;
use rift_protocol::identity::SourceAddress;
use rift_protocol::source_bytes::{
    ReadSourceParams, ReadSourceResult, SourceContent, SourceInclude,
};
use serde_json::{Value, json};

const UNIT: &str =
    "rift://source?namespace=cargo&registry=crates.io&package=demo&revision=1.0.0&path=src/lib.rs";
const URI: &str = "rift://source?namespace=cargo&registry=crates.io&package=demo&revision=1.0.0&path=src/lib.rs#26-44";

pub(super) fn source_request() -> ReadSourceParams {
    let mut request = ReadSourceParams::bytes(SourceAddress::parse(URI).expect("source address"));
    request.include.insert(SourceInclude::Syntax);
    request
}

pub(super) fn source_response_json() -> Value {
    json!({
        "contents": [{"uri":URI,"mimeType":"text/plain","text":"pub fn beacon() {}"}],
        "syntax": [
            {"index":0,"unit":UNIT,"language":"rust","kind":"function_item","kinds":["declaration","definition"],"range":{"start":26,"end":44}},
            {"index":2,"parent":0,"unit":UNIT,"language":"rust","kind":"identifier","range":{"start":33,"end":39}},
            {"index":4,"parent":0,"unit":UNIT,"language":"rust","kind":"block","range":{"start":42,"end":44}}
        ]
    })
}

pub(super) fn single_syntax_element_response_json(source_bytes: usize) -> Value {
    json!({
        "contents":[{"uri":UNIT,"mimeType":"text/plain","text":"x".repeat(source_bytes)}],
        "syntax":[{"index":0,"unit":UNIT,"language":"rust","kind":"function_item","range":{"start":0,"end":source_bytes}}]
    })
}

async fn source_answer(
    value: Value,
    request: &ReadSourceParams,
) -> Result<ReadSourceResult, RiftError> {
    let (_server, client) =
        operation_client(OperationFixture::Sources(value, StatusCode::OK)).await;
    client
        .read_source_with_evidence(request)
        .await
        .map(|read| read.value)
}

#[tokio::test]
async fn source_read_sends_only_the_selected_address_and_requested_syntax() {
    let (server, client) = operation_client(OperationFixture::Sources(
        source_response_json(),
        StatusCode::OK,
    ))
    .await;
    let answer = client
        .read_source_with_evidence(&source_request())
        .await
        .map(|read| read.value)
        .expect("source bytes and syntax");
    let expected: ReadSourceResult =
        serde_json::from_value(source_response_json()).expect("source response");
    assert_eq!(answer, expected);
    let ReadSourceResult::Read(read) = answer else {
        panic!("source bytes")
    };
    assert!(
        read.syntax
            .expect("syntax")
            .iter()
            .all(|element| element.unit.to_string() == UNIT)
    );
    assert_eq!(
        server.state.last_path.lock().await.as_deref(),
        Some("/rift/rest/v1/sources")
    );
    let log = server.state.request_log.lock().await;
    let sent: Value =
        serde_json::from_slice(&log.last().expect("source request").body).expect("request JSON");
    assert_eq!(sent, json!({"uri":URI,"include":["syntax"]}));
}

#[tokio::test]
async fn omitted_null_and_empty_source_include_read_bytes_without_syntax() {
    for value in [
        json!({"uri":URI}),
        json!({"uri":URI,"include":null}),
        json!({"uri":URI,"include":[]}),
    ] {
        let mut response = source_response_json();
        response
            .as_object_mut()
            .expect("source response")
            .remove("syntax");
        let (server, client) =
            operation_client(OperationFixture::Sources(response.clone(), StatusCode::OK)).await;
        let request: ReadSourceParams =
            serde_json::from_value(value).expect("optional source include");
        let answer = client
            .read_source_with_evidence(&request)
            .await
            .map(|read| read.value)
            .expect("source bytes without syntax");
        assert_eq!(
            serde_json::to_value(answer).expect("source result"),
            response
        );
        let log = server.state.request_log.lock().await;
        let sent: Value = serde_json::from_slice(&log.last().expect("source request").body)
            .expect("request JSON");
        let expected = json!({"uri":URI});
        assert_eq!(sent, expected);
    }
}

#[tokio::test]
async fn source_requests_outside_the_served_form_refuse_before_any_request() {
    let (server, client) = operation_client(OperationFixture::Sources(
        source_response_json(),
        StatusCode::OK,
    ))
    .await;
    for uri in [
        "rift://source?namespace=local&path=src/lib.rs",
        "rift://source?namespace=cargo&registry=crates.io&package=demo&path=src/lib.rs",
        "rift://source?namespace=cargo&package=demo&revision=1.0.0&path=src/lib.rs",
        "rift://source?namespace=cargo&registry=crates.io&revision=1.0.0&path=src/lib.rs",
        "rift://source?namespace=git&host=example.com&repository=demo&revision=main&path=src/lib.rs",
    ] {
        let request = ReadSourceParams::bytes(SourceAddress::parse(uri).expect("address shape"));
        let error = client
            .read_source_with_evidence(&request)
            .await
            .map(|read| read.value)
            .expect_err("refused selection");
        assert_registered_field(&error, "rift.client.request_invalid", "uri");
    }
    for field in ["page", "max_results"] {
        let mut request = json!({"uri":URI});
        request[field] = json!(0);
        assert!(serde_json::from_value::<ReadSourceParams>(request).is_err());
    }
    assert_eq!(server.state.requests.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn one_source_read_refuses_a_list_before_any_request() {
    let (server, _client) = operation_client(OperationFixture::Sources(
        source_response_json(),
        StatusCode::OK,
    ))
    .await;
    assert!(serde_json::from_value::<ReadSourceParams>(json!({"uri":[URI,UNIT]})).is_err());
    assert_eq!(server.state.requests.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_source_the_release_does_not_hold_reports_unavailable() {
    let value = json!({"outcome":"unavailable","reason":"exact_release"});
    let result = source_answer(value.clone(), &source_request())
        .await
        .expect("typed unavailable");
    assert_eq!(serde_json::to_value(result).expect("typed result"), value);
}

#[tokio::test]
async fn unavailable_source_results_refuse_unknown_fields_and_reasons() {
    for value in [
        json!({"outcome":"unavailable","reason":"no_results_found","uri":UNIT}),
        json!({"outcome":"unavailable","reason":"unknown"}),
    ] {
        let error = source_answer(value, &source_request())
            .await
            .expect_err("invalid refusal");
        assert_registered_field(&error, "rift.client.response_invalid", "body");
    }
}

#[tokio::test]
async fn a_result_count_past_the_advertised_bound_and_a_disabled_client_refuse() {
    let (server, client) = operation_client(OperationFixture::Sources(
        source_response_json(),
        StatusCode::OK,
    ))
    .await;
    let mut request = super::symbol_request();
    request.max_results = rift_protocol::symbol_read::SYMBOL_MAX_RESULTS + 1;
    let error = client
        .symbols_with_evidence(&request)
        .await
        .map(|read| read.value)
        .expect_err("result count past the bound");
    assert_registered_field(&error, "rift.client.request_invalid", "max_results");
    assert_eq!(server.state.last_path.lock().await.as_deref(), None);
    let disabled = GlobalClient::new(Config {
        enabled: false,
        ..Config::default()
    })
    .expect("disabled client");
    let error = disabled
        .read_source_with_evidence(&source_request())
        .await
        .map(|read| read.value)
        .expect_err("disabled client");
    assert_registered_field(&error, "rift.client.configuration_invalid", "enabled");
}

#[tokio::test]
async fn a_global_api_without_the_sources_feature_refuses_before_the_read() {
    let (server, client) = operation_client(OperationFixture::Declarations).await;
    let error = client
        .read_source_with_evidence(&source_request())
        .await
        .map(|read| read.value)
        .expect_err("unadvertised feature");
    assert_registered_field(&error, "rift.client.configuration_invalid", "feature");
    assert_eq!(server.state.requests.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn sources_breaking_the_contract_refuse_as_invalid_responses() {
    type Mutation = (&'static str, fn(&mut Value));
    let mutations: [Mutation; 11] = [
        ("unknown source field", |answer| {
            answer["declaration"] = json!(0);
        }),
        ("unknown syntax field", |answer| {
            answer["syntax"][1]["declaration"] = json!(0);
        }),
        ("syntax outside the selected range", |answer| {
            answer["syntax"][1]["range"]["start"] = json!(1);
        }),
        ("project source", |answer| {
            answer["syntax"][1]["unit"] = json!("rift://source?namespace=local&path=src/lib.rs");
        }),
        ("another package", |answer| {
            answer["syntax"][1]["unit"] = json!(UNIT.replace("package=demo", "package=other"));
        }),
        ("another file", |answer| {
            answer["contents"][0]["uri"] = json!(URI.replace("lib.rs", "other.rs"));
        }),
        ("short source", |answer| {
            answer["contents"][0]["text"] = json!("pub fn beacon() {");
        }),
        ("duplicate content", |answer| {
            let entry = answer["contents"][0].clone();
            answer["contents"]
                .as_array_mut()
                .expect("contents")
                .push(entry);
        }),
        ("missing contents", |answer| *answer = json!({"syntax":[]})),
        ("empty contents", |answer| answer["contents"] = json!([])),
        ("over the source bound", |answer| {
            answer["contents"][0]["text"] = json!("x".repeat(SOURCE_BYTES_MAX + 1));
        }),
    ];
    for (case, mutate) in mutations {
        let mut value = source_response_json();
        mutate(&mut value);
        let error = source_answer(value, &source_request())
            .await
            .expect_err(case);
        assert_registered_field(&error, "rift.client.response_invalid", "body");
    }
}

#[tokio::test]
async fn a_syntax_element_over_the_source_bound_refuses_and_one_at_it_passes() {
    let mut request = source_request();
    request.uri = SourceAddress::parse(UNIT).expect("file address");
    let answer = source_answer(
        single_syntax_element_response_json(SOURCE_BYTES_MAX),
        &request,
    )
    .await
    .expect("source at the byte bound");
    let ReadSourceResult::Read(read) = answer else {
        panic!("source read")
    };
    assert_eq!(read.contents.len(), 1);
    let error = source_answer(
        single_syntax_element_response_json(SOURCE_BYTES_MAX + 1),
        &request,
    )
    .await
    .expect_err("source past the byte bound");
    assert_registered_field(&error, "rift.client.response_invalid", "body");
}

#[tokio::test]
async fn a_page_over_the_advertised_declaration_bound_refuses() {
    let (_server, client) =
        operation_client(OperationFixture::Sources(Value::Null, StatusCode::OK)).await;
    let advertised = client
        .capabilities()
        .await
        .expect("capabilities")
        .bounds
        .page_limit_max;
    let count = usize::try_from(advertised).expect("bound fits usize") + 1;
    let mut value = super::symbol_result_json("demo", "beacon");
    let candidate = value["symbols"][0]["candidates"][0].clone();
    value["symbols"][0]["candidates"] = json!(vec![candidate; count]);
    value["symbols"][0]["pagination"]["total"] = json!(count);
    let (_server, client) = operation_client(OperationFixture::ExactSymbol(value)).await;
    let error = client
        .symbols_with_evidence(&super::symbol_request())
        .await
        .map(|read| read.value)
        .expect_err("page over the declaration bound");
    assert_registered_field(&error, "rift.client.response_invalid", "body");
}

#[tokio::test]
async fn an_answer_at_another_release_than_the_requested_one_refuses() {
    let mut request = source_request();
    request.uri = SourceAddress::parse(&URI.replace("revision=1.0.0", "revision=2.0.0"))
        .expect("selected release");
    let error = source_answer(source_response_json(), &request)
        .await
        .expect_err("another release");
    assert_registered_field(&error, "rift.client.response_invalid", "body");
}

#[tokio::test]
async fn sources_select_the_bytes_of_one_registry_at_a_shared_release_coordinate() {
    for (endpoint, text) in [
        ("crates.io", "pub fn beacon() { first(); }"),
        ("mirror.example", "pub fn beacon() { second(); }"),
    ] {
        let uri = UNIT.replace("crates.io", endpoint);
        let request = ReadSourceParams::bytes(SourceAddress::parse(&uri).expect("selected origin"));
        let value = json!({"contents":[{"uri":uri,"mimeType":"text/plain","text":text}]});
        let answer = source_answer(value, &request)
            .await
            .expect("selected registry bytes");
        let ReadSourceResult::Read(read) = answer else {
            panic!("source bytes")
        };
        let [
            SourceContent::Text {
                uri: returned,
                text: bytes,
                ..
            },
        ] = read.contents.as_slice()
        else {
            panic!("text bytes")
        };
        assert_eq!(returned.selector("revision"), Some("1.0.0"));
        assert_eq!(returned.selector("registry"), Some(endpoint));
        assert_eq!(returned.to_string(), uri);
        assert_eq!(bytes, text);
    }
    let mut request = source_request();
    request.uri =
        SourceAddress::parse(&URI.replace("crates.io", "mirror.example")).expect("mirror");
    let error = source_answer(source_response_json(), &request)
        .await
        .expect_err("other registry");
    assert_registered_field(&error, "rift.client.response_invalid", "body");
}

#[tokio::test]
async fn source_publications_cover_bytes_and_refusals_and_reject_inventory_changes() {
    use rift_protocol::context::{PublicationAgreement, PublicationEvidence, SelectionUnavailable};
    let mut agreement = PublicationAgreement::default();
    for (mut value, corpus, expected) in [
        (source_response_json(), "corpus-v1", Ok(())),
        (
            json!({"outcome":"unavailable","reason":"exact_release"}),
            "corpus-v1",
            Ok(()),
        ),
        (
            source_response_json(),
            "corpus-v2",
            Err(SelectionUnavailable::Stale),
        ),
    ] {
        value["analyzer_revision"] = json!("analyzer-v1");
        value["corpus_revision"] = json!(corpus);
        let (server, client) =
            operation_client(OperationFixture::Sources(value, StatusCode::OK)).await;
        let answer = client
            .read_source_with_evidence(&source_request())
            .await
            .expect("source operation");
        assert_eq!(
            answer.evidence,
            PublicationEvidence::new("analyzer-v1", corpus).expect("publication")
        );
        assert_eq!(agreement.observe(&answer.evidence), expected);
        assert_eq!(
            server.state.last_path.lock().await.as_deref(),
            Some("/rift/rest/v1/sources")
        );
    }
}

#[tokio::test]
async fn invalid_source_publication_evidence_refuses_bytes_and_unavailable_results() {
    for value in [
        source_response_json(),
        json!({"outcome":"unavailable","reason":"exact_release"}),
    ] {
        for (analyzer, corpus) in [
            (Some(json!("a")), None),
            (None, Some(json!("c"))),
            (Some(json!("")), Some(json!("c"))),
            (Some(json!(1)), Some(json!("c"))),
        ] {
            let mut answer = value.clone();
            if let Some(analyzer) = analyzer {
                answer["analyzer_revision"] = analyzer;
            }
            if let Some(corpus) = corpus {
                answer["corpus_revision"] = corpus;
            }
            let (_server, client) =
                operation_client(OperationFixture::Sources(answer, StatusCode::OK)).await;
            let error = client
                .read_source_with_evidence(&source_request())
                .await
                .expect_err("evidence refusal");
            assert_registered_field(&error, "rift.client.response_invalid", "corpus_revision");
        }
    }
}

#[tokio::test]
async fn source_without_an_answer_returns_a_typed_unavailable_result() {
    let value = json!({"outcome":"unavailable","reason":"no_results_found"});
    let result = source_answer(value.clone(), &source_request())
        .await
        .expect("typed unavailable");
    assert_eq!(serde_json::to_value(result).expect("source result"), value);
}

#[tokio::test]
async fn source_ranges_preserve_utf8_bytes_crlf_and_empty_eof() {
    for (fragment, text) in [("4-10", "😀\r\n"), ("10-10", "")] {
        let uri = format!("{UNIT}#{fragment}");
        let request = ReadSourceParams::bytes(SourceAddress::parse(&uri).expect("source range"));
        let value = json!({"contents":[{"uri":uri,"mimeType":"text/plain","text":text}]});
        let result = source_answer(value.clone(), &request)
            .await
            .expect("exact source bytes");
        assert_eq!(serde_json::to_value(result).expect("source result"), value);
    }
}

#[tokio::test]
async fn bytes_and_position_reads_require_one_publication_including_misses() {
    use rift_protocol::context::{PublicationAgreement, SelectionUnavailable};
    use rift_protocol::source_read::{FindDeclarationsParams, PositionEncoding, SourcePosition};

    let request = ReadSourceParams::bytes(SourceAddress::parse(UNIT).expect("source unit"));
    let mut bytes =
        json!({"contents":[{"uri":UNIT,"mimeType":"text/plain","text":"// comment\n"}]});
    bytes["analyzer_revision"] = json!("analyzer-v1");
    bytes["corpus_revision"] = json!("corpus-v1");
    let (_source_server, source_client) =
        operation_client(OperationFixture::Sources(bytes, StatusCode::OK)).await;
    let bytes = source_client
        .read_source_with_evidence(&request)
        .await
        .expect("source bytes");
    let mut agreement = PublicationAgreement::default();
    agreement
        .observe(&bytes.evidence)
        .expect("source publication");
    let position = SourcePosition {
        unit: request.uri,
        line: 0,
        character: 7,
    };
    let request = FindDeclarationsParams {
        position_encoding: PositionEncoding::Utf8,
        positions: vec![position.clone()],
    };
    for (corpus, expected) in [
        ("corpus-v1", Ok(())),
        ("corpus-v2", Err(SelectionUnavailable::Stale)),
    ] {
        let response = json!({
            "results":[{"outcome":"missing","position":position}],
            "analyzer_revision":"analyzer-v1", "corpus_revision":corpus
        });
        let (_position_server, position_client) = operation_client(
            OperationFixture::SourceDeclarations(response, StatusCode::OK),
        )
        .await;
        let positions = position_client
            .find_declarations_with_evidence(&request)
            .await
            .expect("position miss");
        assert_eq!(agreement.observe(&positions.evidence), expected);
    }
}

#[tokio::test]
async fn source_reads_send_importer_package_repository_and_runtime_selections() {
    let context = json!({
        "packages":[{"manager":"cargo","registry":"crates.io","name":"demo","version":"1.0.0"}],
        "repositories":[{"host":"github.com","repository":"acme/demo","revision":"main"}],
        "runtimes":[{"runtime":"cpython","version":"3.12.9"}]
    });
    let selection: crate::ReadContext = serde_json::from_value(context.clone()).expect("context");
    let (server, client) = operation_client(OperationFixture::Sources(
        json!({"contents":[{"uri":UNIT,"mimeType":"text/plain","text":"source"}]}),
        StatusCode::OK,
    ))
    .await;
    let selected = client
        .with_read_context(selection)
        .expect("importer selection");
    let request = ReadSourceParams::bytes(SourceAddress::parse(UNIT).expect("source"));
    selected
        .read_source_with_evidence(&request)
        .await
        .expect("source answer");
    let requests = server.state.request_log.lock().await;
    let stats = requests
        .iter()
        .find(|sent| sent.path.ends_with("/stats"))
        .expect("catalog capabilities");
    assert_eq!(stats.method, reqwest::Method::GET);
    let source = requests
        .iter()
        .find(|sent| sent.path.ends_with("/sources"))
        .expect("source request");
    let body: Value = serde_json::from_slice(&source.body).expect("source body");
    assert_eq!(body["context"], context);
    let conflict = serde_json::to_vec(&json!({"context":{"runtimes":[{"runtime":"node"}]}}))
        .expect("conflicting request");
    selected
        .contextual_body(Some(conflict))
        .await
        .expect_err("conflicting contexts are refused");
    for (owner, expected) in [
        (
            rift_protocol::identity::SymbolNamespace::registry_package(
                "cargo",
                "crates.io",
                "demo",
            )
            .expect("package owner"),
            json!({"packages":[{"manager":"cargo","registry":"crates.io","name":"demo","version":"1.0.0"}]}),
        ),
        (
            rift_protocol::identity::SymbolNamespace::Runtime {
                runtime: "cpython".into(),
            },
            json!({"runtimes":[{"runtime":"cpython","version":"3.12.9"}]}),
        ),
    ] {
        let request = serde_json::to_vec(&json!({"context":owner})).expect("selected namespace");
        let body = selected
            .contextual_body(Some(request))
            .await
            .expect("namespace projection")
            .expect("body");
        let body: Value = serde_json::from_slice(&body).expect("HTTP owner context");
        assert_eq!(body["context"], expected);
    }
}
