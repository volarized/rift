use super::*;
use rift_protocol::read::Pagination;
use serde_json::json;

const ID: &str = "rift://symbol/rust/demo#open";
const RELEASE: &str = "rift://revision/cargo/demo@1.0.0";

fn found() -> ExactSymbolResult {
    serde_json::from_value(json!({
        "outcome": "found", "revision": RELEASE,
        "symbol": {"fqdn": ID, "registry": "crates.io", "language": "rust", "name": "open", "kind": "function", "origin": {"source_kind": "synthetic"}},
        "pagination": {"page": 1, "pages": 1, "max_results": 100, "total": 1},
        "declarations": [{"origin": {"source_kind": "synthetic"}, "path":"src/lib.rs", "range":{"start":0,"end":1}, "line":1, "signature_indices": [], "type_indices": [], "documentation_indices": []}]
    })).expect("remote answer")
}

#[test]
fn remote_symbol_pages_refuse_inconsistent_counts_identity_revision_and_outcome() {
    let identity = SymbolAddress::parse(ID).expect("symbol");
    let revision = Revision::parse(RELEASE).expect("release");
    let expected = Pagination::new(1, 100, 1);
    assert_eq!(
        accept_page(&found(), &identity, &revision, &expected).expect("page"),
        1
    );
    let mut forged = serde_json::to_value(found()).expect("answer");
    for (field, value) in [
        ("pages", json!(u64::MAX)),
        ("max_results", json!(1)),
        ("total", json!(2)),
        ("page", json!(2)),
    ] {
        let mut page = forged.clone();
        page["pagination"][field] = value;
        let page = serde_json::from_value(page).expect("remote page");
        let error =
            accept_page(&page, &identity, &revision, &expected).expect_err("pagination mismatch");
        assert_eq!(error.slug().as_str(), "rift.client.response_invalid");
    }
    let later = Pagination::new(2, 100, 101);
    forged["pagination"] = serde_json::to_value(&later).expect("later page");
    let page = serde_json::from_value(forged.clone()).expect("same revision");
    assert_eq!(
        accept_page(&page, &identity, &revision, &later).expect("later page"),
        1
    );
    forged["revision"] = json!("rift://revision/cargo/demo@2.0.0");
    let other = serde_json::from_value(forged).expect("other revision");
    assert!(accept_page(&other, &identity, &revision, &later).is_err());
    let other = SymbolAddress::parse("rift://symbol/rust/demo#other").expect("other symbol");
    assert!(accept_page(&found(), &other, &revision, &expected).is_err());
    let unavailable = ExactSymbolResult::Unavailable {
        fqdn: identity.clone(),
        revision: Some(revision.clone()),
        reason: SymbolUnavailableReason::ReadFailed,
        warnings: Vec::new(),
    };
    assert!(accept_page(&unavailable, &identity, &revision, &expected).is_err());
}

#[tokio::test]
async fn remote_symbol_collection_checks_page_count_and_exact_declaration_total() {
    let client = rift_cloud_client::GlobalClient::new(rift_cloud_client::Config {
        enabled: false,
        ..rift_cloud_client::Config::default()
    })
    .expect("client without network");
    let identity = SymbolAddress::parse(ID).expect("symbol");
    let exact = ExactSymbolsParams {
        context: rift_protocol::identity::SymbolNamespace::Package {
            manager: "cargo".into(),
            registry: "crates.io".into(),
            name: "demo".into(),
        },
        fqdn: SymbolFqdns::one(identity.clone()),
        registry: None,
        revision: Some(Revision::parse(RELEASE).expect("release")),
        include: SymbolInclude::default(),
        page: 1,
        max_results: 100,
    };
    let deadline = crate::server::RequestDeadline::starting(std::time::Duration::from_secs(1));
    let read =
        |first| super::super::release_symbol_pages(&client, deadline, &exact, &identity, first);
    assert_eq!(read(found()).await.expect("complete collection").len(), 1);
    let mut inflated = found();
    if let ExactSymbolResult::Found { pagination, .. } = &mut inflated {
        pagination.pages = u64::MAX;
    }
    let error = read(inflated)
        .await
        .expect_err("refused before follow-up request");
    let crate::server::ToolFailure::Registered(failure, _) = error else {
        panic!("typed remote refusal")
    };
    assert_eq!(
        failure.registered().slug().as_str(),
        "rift.client.response_invalid"
    );
    let mut missing = found();
    if let ExactSymbolResult::Found { declarations, .. } = &mut missing {
        declarations.clear();
    }
    let error = read(missing).await.expect_err("declaration total mismatch");
    let crate::server::ToolFailure::Registered(failure, _) = error else {
        panic!("typed remote refusal")
    };
    assert_eq!(
        failure.registered().slug().as_str(),
        "rift.client.response_invalid"
    );
}

fn remote_found(page: u64) -> serde_json::Value {
    let mut answer = serde_json::to_value(found()).expect("answer");
    let origin = json!({"location": "dependency", "source_kind": "authored", "package": {
        "manager": "cargo", "registry": "crates.io", "name": "demo", "version": "1.0.0"
    }});
    answer["symbol"]["origin"] = origin.clone();
    answer["declarations"][0]["origin"] = origin;
    answer["declarations"][0]
        .as_object_mut()
        .expect("declaration")
        .remove("path");
    answer["declarations"][0]["unit"] =
        json!("rift://source?namespace=cargo&package=demo&path=src/lib.rs");
    answer["declarations"][0]["range"] = json!({"start":page, "end":page+1});
    answer["pagination"] = json!({"page":page,"pages":2,"max_results":1,"total":2});
    answer
}

async fn remote_client(
    answer: serde_json::Value,
) -> Result<
    (
        rift_cloud_client::GlobalClient,
        tokio::task::JoinHandle<std::io::Result<()>>,
    ),
    Box<dyn std::error::Error>,
> {
    let app = axum::Router::new()
        .route("/rift/v1/context", axum::routing::post(|| async {
            let answer = crate::global::tests::context_answer(json!({
                "available_exact": [], "resolved_requirements": [],
                "missing_exact": [], "missing_requirements": []
            }));
            ([("content-type", "application/json")], answer.to_string())
        }))
        .route("/rift/v1/symbols", axum::routing::post(move |bytes: axum::body::Bytes| async move {
        let request: serde_json::Value = serde_json::from_slice(&bytes).expect("page request");
        assert_eq!(request["page"], 2);
        assert_eq!(request["revision"], RELEASE);
        ([("content-type", "application/json")], json!({"symbols":[answer],"analyzer_revision":"analyzer-v1","corpus_revision":"corpus-v1"}).to_string())
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}/rift", listener.local_addr()?);
    let service = tokio::spawn(async move { axum::serve(listener, app).await });
    let client = rift_cloud_client::GlobalClient::new(rift_cloud_client::Config {
        endpoint,
        attempts: 1,
        ..rift_cloud_client::Config::default()
    })?;
    Ok((client, service))
}

#[tokio::test]
async fn remote_symbol_followup_pages_keep_the_pinned_release_and_total()
-> Result<(), Box<dyn std::error::Error>> {
    for fault in [None, Some("revision"), Some("total")] {
        let mut answer = remote_found(2);
        match fault {
            Some("revision") => answer["revision"] = json!("rift://revision/cargo/demo@2.0.0"),
            Some("total") => {
                answer["pagination"]["total"] = json!(3);
                answer["pagination"]["pages"] = json!(3);
            }
            _ => {}
        }
        let (client, service) = remote_client(answer).await?;
        let identity = SymbolAddress::parse(ID)?;
        let exact = ExactSymbolsParams {
            context: rift_protocol::identity::SymbolNamespace::Package {
                manager: "cargo".into(),
                registry: "crates.io".into(),
                name: "demo".into(),
            },
            fqdn: SymbolFqdns::one(identity.clone()),
            registry: None,
            revision: Some(Revision::parse(RELEASE)?),
            include: SymbolInclude::default(),
            page: 1,
            max_results: 1,
        };
        let deadline = crate::server::RequestDeadline::starting(std::time::Duration::from_secs(5));
        let first = serde_json::from_value(remote_found(1))?;
        let result =
            super::super::release_symbol_pages(&client, deadline, &exact, &identity, first).await;
        service.abort();
        service.await.expect_err("fixture stopped");
        if fault.is_none() {
            assert_eq!(result?.len(), 2);
        } else {
            let crate::server::ToolFailure::Registered(failure, _) =
                result.expect_err("remote mismatch")
            else {
                panic!("typed remote refusal")
            };
            assert_eq!(
                failure.registered().slug().as_str(),
                "rift.client.response_invalid"
            );
        }
    }
    Ok(())
}
