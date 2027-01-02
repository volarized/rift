//! Integration tests: the session over an in-process transport and over a
//! real minimal process.
//!
//! Exchange-level scenarios - capability negotiation, refusals,
//! correlation, progress, and the empty-answer resend policy - run
//! `EngineSession::start_over_transport` against a scripted engine sharing
//! the other half of a `tokio::io::duplex` pair: the test owns both ends of
//! the byte stream and no process is involved (`exchange.rs`).
//! Process-lifecycle scenarios - a startup that never answers, a shutdown
//! that never ends, a connection that closes mid-request - keep a real `sh`
//! process whose only behavior is answering, or refusing to answer, one
//! fixed `initialize` response (`process_lifecycle.rs`).
//!
//! Byte-level framing misbehavior (garbage bytes, an oversized
//! announcement) is proven directly against `framing::Framing` in that
//! module's own unit tests; the two tests here prove only that the session
//! turns such a framing refusal into the right registered error, writing the
//! misbehaving bytes straight onto the duplex with no scripted engine
//! behind them.

#![cfg(unix)]

#[path = "edges/mod.rs"]
mod edge_tests;
mod exchange;
mod process_lifecycle;

use std::collections::BTreeMap;
use std::future::Future;
use std::path::Path;
use std::time::{Duration, Instant};

use exchange::{ScriptedEngine, full_capabilities, zero_range};
use lsp_types::{FileChangeType, Position};
use rift_core::ProjectPath;
use rift_error::{RiftError, errors};
use rift_lsp::RustMacroDeclarationKind::{Function, Parameter, Static};
use rift_lsp::capabilities::PositionEncoding;
use rift_lsp::session::{EngineLaunch, EngineReadiness, EngineSession};
use rift_lsp::uri::TreeRoot;
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, DuplexStream};

/// One JSON-RPC diagnostic with the given message.
fn diagnostic(message: &str) -> Value {
    json!({"range": zero_range(), "message": message})
}

fn path(value: &str) -> ProjectPath {
    ProjectPath::new(value).expect("fixture path is valid")
}

/// Quiet a scripted engine's work record holds before the session calls it
/// ready.
///
/// Short enough to wait out in a test, long enough that the gap between two
/// of the scripted engine's own tokens falls inside it: a test that asserts
/// `Ready` waits this out and then runs one more exchange, because
/// settlement is read past, never observed from outside.
const SETTLE_DELAY: Duration = Duration::from_millis(50);

/// A launch for `start_over_transport`: `program`, `arguments`, and
/// `environment` are never read over a transport that is already
/// connected.
fn transport_launch() -> EngineLaunch {
    EngineLaunch {
        program: String::new(),
        arguments: Vec::new(),
        environment: BTreeMap::new(),
        initialization_options: None,
        startup_timeout: Duration::from_secs(5),
        request_timeout: Duration::from_secs(5),
        settle_delay: SETTLE_DELAY,
        stderr_capture_bytes: 4_096,
    }
}

/// Starts a session over one half of a fresh duplex pair, handing the other
/// half to `script`. Returns the workspace, the start result, and the
/// script's join handle, which the caller awaits after driving its own
/// assertions.
async fn begin<F, Fut>(
    launch: EngineLaunch,
    script: F,
) -> (
    tempfile::TempDir,
    Result<EngineSession, RiftError>,
    tokio::task::JoinHandle<()>,
)
where
    F: FnOnce(ScriptedEngine<DuplexStream>) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let (client, engine_side) = tokio::io::duplex(64 * 1024);
    let engine_task = tokio::spawn(script(ScriptedEngine::new(engine_side)));
    let workspace = tempfile::tempdir().expect("tempdir");
    let result =
        EngineSession::start_over_transport(launch, workspace.path(), client, tokio::io::empty())
            .await;
    (workspace, result, engine_task)
}

/// [`begin`] with the shared transport launch, asserting the handshake
/// succeeds.
async fn started<F, Fut>(
    script: F,
) -> (
    tempfile::TempDir,
    EngineSession,
    tokio::task::JoinHandle<()>,
)
where
    F: FnOnce(ScriptedEngine<DuplexStream>) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let (workspace, result, engine_task) = begin(transport_launch(), script).await;
    (
        workspace,
        result.expect("the scripted engine completes the handshake"),
        engine_task,
    )
}

/// Joins the script task, propagating a panic inside the script as a panic
/// in the test.
async fn join(engine_task: tokio::task::JoinHandle<()>) {
    engine_task.await.expect("the scripted engine task joins");
}

// ---------------------------------------------------------------------
// Exchange-level: capability negotiation, requests, and refusals.
// ---------------------------------------------------------------------

#[tokio::test]
async fn document_open_reads_engine_output_when_both_directions_fill() {
    let (_workspace, mut session, task) = started(|mut engine| async move {
        engine.handshake(full_capabilities()).await;
        engine
            .notify(
                "window/logMessage",
                json!({"type": 4, "message": "x".repeat(128 << 10)}),
            )
            .await;
        for id in [19, 20] {
            engine
                .send(&json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": "workspace/configuration",
                    "params": {"items": [{"section": "rust-analyzer"}]},
                }))
                .await;
        }
        let open = engine.next_message().await;
        assert_eq!(open["method"], "textDocument/didOpen");
        assert_eq!(
            open["params"]["textDocument"]["text"]
                .as_str()
                .expect("source text")
                .len(),
            128 << 10
        );
        for id in [19, 20] {
            let reply = engine.next_raw_message().await;
            assert_eq!(reply["id"], id);
            assert_eq!(reply["result"], json!([null]));
        }
        engine
            .notify(
                "textDocument/publishDiagnostics",
                json!({
                    "uri": open["params"]["textDocument"]["uri"],
                    "version": open["params"]["textDocument"]["version"],
                    "diagnostics": [],
                }),
            )
            .await;
        let (id, _) = engine.expect_request("shutdown").await;
        engine.respond(&id, Value::Null).await;
        engine.expect_request("exit").await;
    })
    .await;
    let document = path("src/lib.rs");
    session
        .open(&document, "rust", "x".repeat(128 << 10))
        .await
        .expect("both directions make progress");
    assert!(session.is_open(&document));
    session
        .read_output(
            tokio::time::Instant::now() + Duration::from_secs(2),
            |session| session.published_diagnostics_version(&document).is_some(),
        )
        .await
        .expect("queued requests keep their order");
    assert!(session.published_diagnostics_version(&document).is_some());
    session.shutdown().await;
    join(task).await;
}

#[tokio::test(start_paused = true)]
async fn readiness_reads_past_a_quiet_boundary_that_elapsed_during_document_open() {
    for progress in [false, true] {
        let (_workspace, mut session, task) = started(move |mut engine| async move {
            engine.handshake(full_capabilities()).await;
            engine
                .send(&json!({
                    "jsonrpc": "2.0",
                    "id": 19,
                    "method": "workspace/configuration",
                    "params": {"items": [{"section": "python"}]},
                }))
                .await;
            if progress {
                engine.begin_progress().await;
            }
            tokio::time::sleep(SETTLE_DELAY * 2).await;
            engine.expect_request("textDocument/didOpen").await;
            let reply = engine.next_raw_message().await;
            assert_eq!(reply["id"], 19);
            assert_eq!(reply["result"], json!([null]));
            if progress {
                let reply = engine.next_raw_message().await;
                assert_eq!(reply["id"], 80);
                tokio::time::sleep(SETTLE_DELAY * 2).await;
                engine.end_progress().await;
            }
            let (id, _) = engine.expect_request("shutdown").await;
            engine.respond(&id, Value::Null).await;
            engine.expect_request("exit").await;
        })
        .await;
        session
            .open(&path("source.py"), "python", "x".repeat(128 << 10))
            .await
            .expect("the document opens while the client drains engine output");
        assert!(!session.walk_is_quiet());
        let start = tokio::time::Instant::now();
        let until = start + Duration::from_secs(1);
        Box::pin(session.read_output(until, |session| {
            session.walk_is_quiet() && session.walk_readiness() != EngineReadiness::Analyzing
        }))
        .await
        .expect("reading confirms the transport is quiet");
        let settled = tokio::time::Instant::now();
        assert!(
            settled < until,
            "ready as soon as the transport reads quiet"
        );
        assert!(session.walk_is_quiet());
        if progress {
            assert_eq!(session.walk_readiness(), EngineReadiness::Ready);
            assert!(settled >= start + SETTLE_DELAY * 3);
        } else {
            assert_eq!(session.walk_readiness(), EngineReadiness::Unconfirmed);
        }
        session.shutdown().await;
        join(task).await;
    }
}

#[tokio::test]
async fn invalid_and_partial_frames_refuse_an_open_blocked_on_input() {
    const MALFORMED: &[u8] = b"Invalid header\r\n\r\n";
    const PARTIAL: &[u8] = b"Content-Length: 42\r\n\r\n{";
    for (bytes, slug) in [
        (MALFORMED, errors::lsp::framing_header_malformed::SLUG),
        (PARTIAL, errors::lsp::engine_timed_out::SLUG),
    ] {
        let launch = EngineLaunch {
            request_timeout: Duration::from_secs(1),
            ..transport_launch()
        };
        let (_workspace, result, task) = begin(launch, move |mut engine| async move {
            engine.handshake(full_capabilities()).await;
            engine.send_bytes(bytes).await;
            std::future::pending::<()>().await;
        })
        .await;
        let mut session = result.expect("initial handshake");
        let document = path("src/lib.rs");
        let error = session
            .open(&document, "rust", "x".repeat(128 << 10))
            .await
            .expect_err("the engine never reads this document");
        assert_eq!(error.slug(), slug);
        assert!(!session.is_open(&document));
        assert!(!session.is_intact());
        task.abort();
        let _ = task.await;
    }
}

#[tokio::test]
async fn reference_batch_sends_every_request_before_reading_reversed_answers() {
    let (_workspace, mut session, task) = started(|mut engine| async move {
        engine.handshake(full_capabilities()).await;
        let first = engine.next_message().await;
        let second = engine.next_message().await;
        assert_eq!(first["method"], "textDocument/references");
        assert_eq!(second["method"], "textDocument/references");
        for request in [second, first] {
            engine.respond(&request["id"], json!([{
                "uri": request["params"]["textDocument"]["uri"],
                "range": {"start": request["params"]["position"], "end": request["params"]["position"]}
            }])).await;
        }
        let (id, _) = engine.expect_request("shutdown").await;
        engine.respond(&id, Value::Null).await;
        engine.expect_request("exit").await;
    }).await;
    let positions = [
        (path("first.rs"), Position::new(1, 2)),
        (path("second.rs"), Position::new(3, 4)),
    ];
    let answers = session
        .references_batch(&positions)
        .await
        .expect("batch answers");
    assert_eq!(answers.len(), 2);
    for (answer, (_, position)) in answers.iter().zip(&positions) {
        assert_eq!(answer[0].range.start, *position);
    }
    session.shutdown().await;
    join(task).await;
}

#[tokio::test(start_paused = true)]
async fn outgoing_batch_keeps_answers_before_the_caller_deadline() {
    let (_workspace, mut session, task) = started(|mut engine| async move {
        engine.handshake(call_hierarchy_capabilities()).await;
        engine.begin_progress().await;
        engine.end_progress().await;
        let mut requests = Vec::new();
        for _ in 0..3 {
            let (id, params) = engine.expect_request("callHierarchy/outgoingCalls").await;
            requests.push((id, params));
        }
        for position in [2, 0] {
            let (id, params) = &requests[position];
            engine
                .respond(
                    id,
                    json!([{
                        "to": params["item"], "fromRanges": [zero_range()]
                    }]),
                )
                .await;
        }
        let cancel = engine.next_message().await;
        assert_eq!(cancel["method"], "$/cancelRequest");
        assert_eq!(cancel["params"]["id"], requests[1].0);
        engine.respond(&requests[1].0, Value::Null).await;
        let (id, _) = engine
            .expect_request("textDocument/prepareCallHierarchy")
            .await;
        engine.respond(&id, prepared_item()).await;
        let (id, _) = engine.expect_request("shutdown").await;
        engine.respond(&id, Value::Null).await;
        engine.expect_request("exit").await;
    })
    .await;
    let items = (0..3)
        .map(|position| {
            let mut item = prepared_item()[0].clone();
            item["name"] = json!(format!("item{position}"));
            serde_json::from_value(item).expect("hierarchy item")
        })
        .collect();
    session.set_deadline(Some(tokio::time::Instant::now() + Duration::from_secs(1)));
    let answers = session
        .outgoing_calls_batch(items)
        .await
        .expect("partial batch answers");
    assert_eq!(answers.len(), 3);
    let expected = [0, 2].map(|position| {
        let mut item = prepared_item()[0].clone();
        item["name"] = json!(format!("item{position}"));
        rift_lsp::BatchAnswer::Answered(
            serde_json::from_value::<Vec<lsp_types::CallHierarchyOutgoingCall>>(json!([{
                "to": item, "fromRanges": [zero_range()]
            }]))
            .expect("outgoing calls"),
        )
    });
    assert_eq!(
        answers,
        vec![
            expected[0].clone(),
            rift_lsp::BatchAnswer::Expired,
            expected[1].clone()
        ]
    );
    assert!(session.is_intact());
    assert!(!session.is_ended());
    session.set_deadline(None);
    assert_eq!(
        session
            .prepare_call_hierarchy(&path("next.rs"), Position::new(0, 0))
            .await
            .expect("following request"),
        serde_json::from_value::<Vec<lsp_types::CallHierarchyItem>>(prepared_item())
            .expect("prepared items")
    );
    session.shutdown().await;
    join(task).await;
}

#[tokio::test(start_paused = true)]
async fn outgoing_batch_retains_response_errors_before_the_deadline() {
    for (response, expected) in [
        (
            json!({"result": {"invalid": true}}),
            errors::lsp::engine_result_invalid::SLUG,
        ),
        (
            json!({"error": {"code": -32603, "message": "refused"}}),
            errors::lsp::engine_refused_terminal::SLUG,
        ),
        (
            json!({"error": {"code": -32802, "message": "cancelled"}}),
            errors::lsp::engine_refused_retryable::SLUG,
        ),
    ] {
        let (_workspace, mut session, task) = started(|mut engine| async move {
            engine.handshake(call_hierarchy_capabilities()).await;
            let (answered, _) = engine.expect_request("callHierarchy/outgoingCalls").await;
            let (pending, _) = engine.expect_request("callHierarchy/outgoingCalls").await;
            let mut response = response;
            response["jsonrpc"] = json!("2.0");
            response["id"] = answered;
            engine.send(&response).await;
            let cancel = engine.next_message().await;
            assert_eq!(cancel["method"], "$/cancelRequest");
            assert_eq!(cancel["params"]["id"], pending);
            let (id, _) = engine.expect_request("shutdown").await;
            engine.respond(&id, Value::Null).await;
            engine.expect_request("exit").await;
        })
        .await;
        session.set_deadline(Some(tokio::time::Instant::now() + Duration::from_secs(1)));
        let item =
            serde_json::from_value::<lsp_types::CallHierarchyItem>(prepared_item()[0].clone())
                .expect("item");
        let error = session
            .outgoing_calls_batch(vec![item.clone(), item])
            .await
            .expect_err("response failure survives timeout");
        assert_eq!(error.slug(), expected);
        assert!(session.is_intact());
        session.set_deadline(None);
        session.shutdown().await;
        join(task).await;
    }
}

#[tokio::test]
async fn outgoing_batch_empty_answers_are_answered_slots() {
    let (_workspace, mut session, task) = started(|mut engine| async move {
        engine.handshake(call_hierarchy_capabilities()).await;
        let (first, _) = engine.expect_request("callHierarchy/outgoingCalls").await;
        let (second, _) = engine.expect_request("callHierarchy/outgoingCalls").await;
        engine.respond(&second, json!([])).await;
        engine.respond(&first, Value::Null).await;
        let (id, _) = engine.expect_request("shutdown").await;
        engine.respond(&id, Value::Null).await;
        engine.expect_request("exit").await;
    })
    .await;
    let item = serde_json::from_value::<lsp_types::CallHierarchyItem>(prepared_item()[0].clone())
        .expect("item");
    assert_eq!(
        session
            .outgoing_calls_batch(vec![item.clone(), item])
            .await
            .expect("complete answers"),
        vec![
            rift_lsp::BatchAnswer::Answered(Vec::new()),
            rift_lsp::BatchAnswer::Answered(Vec::new())
        ]
    );
    session.shutdown().await;
    join(task).await;
}

#[tokio::test(start_paused = true)]
async fn outgoing_batch_session_failures_remain_errors() {
    for (failure, expected) in [
        (0, errors::lsp::engine_timed_out::SLUG),
        (1, errors::lsp::engine_connection_closed::SLUG),
        (2, errors::lsp::engine_message_unreadable::SLUG),
    ] {
        let (_workspace, mut session, task) = started(move |mut engine| async move {
            engine.handshake(call_hierarchy_capabilities()).await;
            engine.expect_request("callHierarchy/outgoingCalls").await;
            if failure == 1 {
                return;
            }
            if failure == 2 {
                engine.send_bytes(b"Content-Length: 1\r\n\r\n{").await;
            }
            tokio::time::sleep(Duration::from_secs(10)).await;
        })
        .await;
        let item = serde_json::from_value(prepared_item()[0].clone()).expect("item");
        let error = session
            .outgoing_calls_batch(vec![item])
            .await
            .expect_err("session failure");
        assert_eq!(error.slug(), expected);
        assert!(session.is_ended());
        join(task).await;
    }
}

#[tokio::test]
async fn an_oversized_reference_batch_keeps_the_session_for_the_next_request() {
    let (_workspace, mut session, task) = started(|mut engine| async move {
        engine.handshake(full_capabilities()).await;
        let (id, _) = engine.expect_request("textDocument/references").await;
        engine.respond(&id, json!([])).await;
        let (id, _) = engine.expect_request("shutdown").await;
        engine.respond(&id, Value::Null).await;
        assert_eq!(engine.next_message().await["method"], "exit");
    })
    .await;
    let positions = vec![
        (path("first.rs"), Position::new(0, 0));
        rift_lsp::correlation::PENDING_REQUESTS_MAX + 1
    ];
    let error = session
        .references_batch(&positions)
        .await
        .expect_err("oversized group");
    assert_eq!(
        error.slug(),
        errors::lsp::correlation_pending_requests_exceeded::SLUG
    );
    assert!(!session.is_ended());
    assert!(
        session
            .references(&path("first.rs"), Position::new(0, 0))
            .await
            .expect("following request")
            .is_empty()
    );
    session.shutdown().await;
    join(task).await;
}

#[tokio::test]
async fn a_cancelled_reference_batch_discards_its_answers_before_the_next_request() {
    let (ready, received) = tokio::sync::oneshot::channel();
    let (_workspace, mut session, task) = started(|mut engine| async move {
        engine.handshake(full_capabilities()).await;
        let first = engine.next_message().await;
        let second = engine.next_message().await;
        ready.send(()).expect("the caller still waits");
        let next = engine.next_message().await;
        for request in [second, first, next] {
            engine.respond(&request["id"], json!([])).await;
        }
        let (id, _) = engine.expect_request("shutdown").await;
        engine.respond(&id, Value::Null).await;
        assert_eq!(engine.next_message().await["method"], "exit");
    })
    .await;
    let positions = [
        (path("first.rs"), Position::new(0, 0)),
        (path("second.rs"), Position::new(0, 0)),
    ];
    {
        let batch = session.references_batch(&positions);
        tokio::pin!(batch);
        tokio::select! {
            answer = &mut batch => panic!("the engine holds both responses: {answer:?}"),
            ready = received => ready.expect("both requests reached the engine"),
        }
    }
    assert!(session.is_intact());
    assert!(
        session
            .references(&path("next.rs"), Position::new(0, 0))
            .await
            .expect("following request")
            .is_empty()
    );
    session.shutdown().await;
    join(task).await;
}

#[tokio::test]
async fn a_cancelled_full_batch_leaves_room_for_the_next_request() {
    let (ready, received) = tokio::sync::oneshot::channel();
    let (resume, resumed) = tokio::sync::oneshot::channel();
    let (_workspace, mut session, task) = started(|mut engine| async move {
        engine.handshake(full_capabilities()).await;
        let mut requests = Vec::new();
        for _ in 0..rift_lsp::correlation::PENDING_REQUESTS_MAX {
            requests.push(engine.next_message().await);
        }
        ready.send(()).expect("the caller still waits");
        resumed.await.expect("the caller cancelled the full batch");
        for request in requests {
            engine.respond(&request["id"], json!([])).await;
        }
        let (id, _) = engine.expect_request("textDocument/references").await;
        engine.respond(&id, json!([])).await;
        let (id, _) = engine.expect_request("shutdown").await;
        engine.respond(&id, Value::Null).await;
        engine.expect_request("exit").await;
    })
    .await;
    let positions =
        vec![(path("first.rs"), Position::new(0, 0)); rift_lsp::correlation::PENDING_REQUESTS_MAX];
    {
        let batch = session.references_batch(&positions);
        tokio::pin!(batch);
        tokio::select! {
            answer = &mut batch => panic!("the engine holds its responses: {answer:?}"),
            ready = received => ready.expect("the full batch reached the engine"),
        }
    }
    resume.send(()).expect("the engine still waits");
    assert!(
        session
            .references(&path("next.rs"), Position::new(0, 0))
            .await
            .expect("following request")
            .is_empty()
    );
    session.shutdown().await;
    join(task).await;
}

/// The happy-path script: negotiates the full capability grid, publishes
/// diagnostics for the opened document and one outside the root, answers
/// every operation the flagship test drives, then shuts down cleanly.
async fn happy_engine_script(mut engine: ScriptedEngine<DuplexStream>) {
    engine.handshake(full_capabilities()).await;
    let opened = engine.next_message().await;
    assert_eq!(opened["method"], json!("textDocument/didOpen"));
    let document_uri = opened["params"]["textDocument"]["uri"]
        .as_str()
        .expect("uri")
        .to_owned();
    engine
        .notify(
            "textDocument/publishDiagnostics",
            json!({
                "uri": document_uri,
                "diagnostics": [diagnostic("published diagnostic")],
            }),
        )
        .await;
    engine
        .notify(
            "textDocument/publishDiagnostics",
            json!({"uri": "file:///rift-elsewhere/out.rs", "diagnostics": []}),
        )
        .await;
    let (id, params) = engine.expect_request("textDocument/references").await;
    assert_eq!(
        params["context"]["includeDeclaration"],
        json!(true),
        "the reference request asks the engine to name the declaration itself"
    );
    engine.respond(&id, json!([])).await;
    let (id, _params) = engine.expect_request("textDocument/diagnostic").await;
    engine
        .respond(
            &id,
            json!({"kind": "full", "items": [diagnostic("pulled diagnostic")]}),
        )
        .await;
    let closed = engine.next_message().await;
    assert_eq!(closed["method"], json!("textDocument/didClose"));
    let (id, _params) = engine.expect_request("shutdown").await;
    engine.respond(&id, Value::Null).await;
    let ended = engine.next_message().await;
    assert_eq!(ended["method"], json!("exit"));
}

#[tokio::test]
async fn happy_engine_negotiates_references_and_serves_diagnostics() {
    let (workspace, mut session, engine_task) = started(happy_engine_script).await;

    let record = session.capabilities();
    assert_eq!(record.position_encoding, PositionEncoding::Utf8);
    assert!(record.references);
    assert!(record.pull_diagnostics);
    assert_eq!(record.diagnostic_identifier.as_deref(), Some("scripted"));
    assert_eq!(
        session.root(),
        &TreeRoot::new(workspace.path()).expect("the root converts")
    );

    let document = path("src/lib.rs");
    session
        .open(&document, "rust", "fn a() {}\n".to_owned())
        .await
        .expect("didOpen is sent");
    let references = session
        .references(
            &document,
            Position {
                line: 0,
                character: 3,
            },
        )
        .await
        .expect("references answers");
    assert!(
        references.is_empty(),
        "the scripted engine names no location, the declaration's own included"
    );

    assert!(
        session.published_diagnostics(&path("out.rs")).is_none(),
        "a publish outside the root is never retained"
    );

    let published = session
        .published_diagnostics(&document)
        .expect("the didOpen publish was retained");
    assert_eq!(published.len(), 1);
    assert_eq!(published[0].message, "published diagnostic");
    assert_eq!(
        session.published_diagnostics_version(&document),
        None,
        "the scripted publish names no version, so none is retained"
    );

    let pulled = session
        .pull_diagnostics(&document)
        .await
        .expect("diagnostic pull answers");
    assert_eq!(pulled.len(), 1);
    assert_eq!(pulled[0].message, "pulled diagnostic");

    session.close(&document).await.expect("didClose is sent");
    let stderr = session.shutdown().await;
    assert_eq!(stderr.total_bytes, 0);
    join(engine_task).await;
}

/// A publish naming a version is retained under it, and a later publish
/// for the same document overwrites both the diagnostics and the version.
#[tokio::test]
async fn published_diagnostics_version_tracks_the_latest_publish() {
    let (_workspace, mut session, engine_task) = started(|mut engine| async move {
        engine.handshake(full_capabilities()).await;
        let opened = engine.next_message().await;
        assert_eq!(opened["method"], json!("textDocument/didOpen"));
        let uri = opened["params"]["textDocument"]["uri"]
            .as_str()
            .expect("uri")
            .to_owned();
        engine
            .notify(
                "textDocument/publishDiagnostics",
                json!({"uri": uri, "diagnostics": [diagnostic("first")], "version": 3}),
            )
            .await;
        let (id, _params) = engine.expect_request("textDocument/diagnostic").await;
        engine
            .respond(&id, json!({"kind": "full", "items": []}))
            .await;
        engine
            .notify(
                "textDocument/publishDiagnostics",
                json!({"uri": uri, "diagnostics": [diagnostic("second")], "version": 7}),
            )
            .await;
        let (id, _params) = engine.expect_request("textDocument/diagnostic").await;
        engine
            .respond(&id, json!({"kind": "full", "items": []}))
            .await;
    })
    .await;

    let document = path("src/lib.rs");
    session
        .open(&document, "rust", "fn a() {}\n".to_owned())
        .await
        .expect("didOpen is sent");

    session
        .pull_diagnostics(&document)
        .await
        .expect("the first pull answers, reading the queued publish along the way");
    assert_eq!(session.published_diagnostics_version(&document), Some(3));

    session
        .pull_diagnostics(&document)
        .await
        .expect("the second pull answers, reading the newer publish along the way");
    assert_eq!(
        session.published_diagnostics_version(&document),
        Some(7),
        "a later publish overwrites the version its predecessor named"
    );
    assert_eq!(
        session
            .published_diagnostics(&document)
            .expect("the second publish was retained")[0]
            .message,
        "second"
    );

    join(engine_task).await;
}

#[tokio::test]
async fn engine_without_capabilities_gets_typed_refusals_before_any_request() {
    let (_workspace, mut session, engine_task) = started(|mut engine| async move {
        engine.handshake(json!({})).await;
        let (id, _params) = engine.expect_request("shutdown").await;
        engine.respond(&id, Value::Null).await;
        let exit = engine.next_message().await;
        assert_eq!(exit["method"], json!("exit"));
    })
    .await;
    assert_eq!(
        session.capabilities().position_encoding,
        PositionEncoding::Utf16
    );
    let document = path("src/lib.rs");
    let refusal = session
        .references(
            &document,
            Position {
                line: 0,
                character: 0,
            },
        )
        .await
        .expect_err("request was never advertised");
    assert_eq!(refusal.slug(), errors::lsp::engine_capability_absent::SLUG);
    assert!(
        refusal
            .context()
            .any(|(key, value)| key == "capability" && value == "textDocument/references")
    );
    let item: lsp_types::CallHierarchyItem = serde_json::from_value(json!({
        "name": "beacon",
        "kind": 12,
        "uri": "file:///src/lib.rs",
        "range": zero_range(),
        "selectionRange": zero_range(),
    }))
    .expect("a call hierarchy item");
    let origin = Position {
        line: 0,
        character: 0,
    };
    for absent in [
        session.pull_diagnostics(&document).await.err(),
        session.references(&document, origin).await.err(),
        session
            .prepare_call_hierarchy(&document, origin)
            .await
            .err(),
        session.outgoing_calls(item).await.err(),
    ] {
        let error = absent.expect("the capability gate refuses");
        assert_eq!(error.slug(), errors::lsp::engine_capability_absent::SLUG);
    }
    session.shutdown().await;
    join(engine_task).await;
}

#[tokio::test]
async fn unoffered_position_encoding_fails_the_start() {
    let (_workspace, result, engine_task) = begin(transport_launch(), |mut engine| async move {
        let (id, _params) = engine.expect_request("initialize").await;
        engine
            .respond(&id, json!({"capabilities": {"positionEncoding": "utf-32"}}))
            .await;
    })
    .await;
    let error = result.expect_err("utf-32 was never offered");
    assert_eq!(
        error.slug(),
        errors::lsp::capabilities_position_encoding_unsupported::SLUG
    );
    join(engine_task).await;
}

#[tokio::test]
async fn garbage_bytes_fail_the_start_with_a_framing_error() {
    let (client, mut engine_side) = tokio::io::duplex(64 * 1024);
    let engine_task = tokio::spawn(async move {
        engine_side
            .write_all(b"these bytes are not a base-protocol frame\r\n\r\n")
            .await
            .expect("the duplex writes");
    });
    let workspace = tempfile::tempdir().expect("tempdir");
    let error = EngineSession::start_over_transport(
        transport_launch(),
        workspace.path(),
        client,
        tokio::io::empty(),
    )
    .await
    .expect_err("garbage is refused");
    assert_eq!(error.slug(), errors::lsp::framing_header_malformed::SLUG);
    join(engine_task).await;
}

#[tokio::test]
async fn oversized_announcement_fails_the_start_as_limit_exceeded() {
    let (client, mut engine_side) = tokio::io::duplex(64 * 1024);
    let announced = rift_lsp::framing::MESSAGE_BYTES_MAX + 1;
    let engine_task = tokio::spawn(async move {
        engine_side
            .write_all(format!("Content-Length: {announced}\r\n\r\n").as_bytes())
            .await
            .expect("the duplex writes");
    });
    let workspace = tempfile::tempdir().expect("tempdir");
    let error = EngineSession::start_over_transport(
        transport_launch(),
        workspace.path(),
        client,
        tokio::io::empty(),
    )
    .await
    .expect_err("the announcement crosses the bound");
    assert_eq!(error.slug(), errors::lsp::framing_message_too_long::SLUG);
    assert!(
        error.context().any(|(key, value)| key == "limit"
            && value == rift_lsp::framing::MESSAGE_BYTES_MAX.to_string())
    );
    join(engine_task).await;
}

#[tokio::test]
async fn result_outside_the_method_shape_is_typed_and_non_fatal() {
    let (_workspace, mut session, engine_task) = started(|mut engine| async move {
        engine.handshake(full_capabilities()).await;
        let (id, _params) = engine.expect_request("textDocument/references").await;
        engine.respond(&id, json!(42)).await;
        let (id, _params) = engine.expect_request("textDocument/references").await;
        engine
            .respond(
                &id,
                json!([{"uri": "file:///lib.rs", "range": zero_range()}]),
            )
            .await;
        let (id, _params) = engine.expect_request("shutdown").await;
        engine.respond(&id, Value::Null).await;
        engine.next_message().await;
    })
    .await;
    let document = path("src/lib.rs");
    let error = session
        .references(
            &document,
            Position {
                line: 0,
                character: 0,
            },
        )
        .await
        .expect_err("a number is not a location list");
    assert_eq!(error.slug(), errors::lsp::engine_result_invalid::SLUG);
    session
        .references(
            &document,
            Position {
                line: 0,
                character: 0,
            },
        )
        .await
        .expect("an invalid result leaves the engine serving");
    session.shutdown().await;
    join(engine_task).await;
}

/// A refusal's words are bounded and escaped before a read shows them (#2114).
#[tokio::test]
async fn refused_references_request_is_typed_and_leaves_the_session_serving() {
    let (_workspace, mut session, engine_task) = started(|mut engine| async move {
        engine.handshake(full_capabilities()).await;
        let (id, _params) = engine.expect_request("textDocument/references").await;
        let message = format!("cannot build\n\u{1b}[31m\u{202e}{}", "x".repeat(400));
        engine.refuse(&id, -32602, &message).await;
        let (id, _params) = engine.expect_request("textDocument/references").await;
        engine
            .respond(
                &id,
                json!([{"uri": "file:///lib.rs", "range": zero_range()}]),
            )
            .await;
        let (id, _params) = engine.expect_request("shutdown").await;
        engine.respond(&id, Value::Null).await;
        engine.next_message().await;
    })
    .await;
    let document = path("src/lib.rs");
    let refusal = session
        .references(
            &document,
            Position {
                line: 0,
                character: 0,
            },
        )
        .await
        .expect_err("the engine refuses the position");
    assert_eq!(refusal.slug(), errors::lsp::engine_refused_terminal::SLUG);
    assert!(
        refusal
            .context()
            .any(|(key, value)| key == "code" && value == "-32602")
    );
    assert!(refusal.context().any(|(key, value)| key == "message"
        && value
            == format!(
                "cannot build\\n\\u{{1b}}[31m\\u{{202e}}{}...",
                "x".repeat(168)
            )));
    session
        .references(
            &document,
            Position {
                line: 0,
                character: 0,
            },
        )
        .await
        .expect("a refusal leaves the engine serving");
    session.shutdown().await;
    join(engine_task).await;
}

/// A server cancellation is a refusal the caller may resend: the typed
/// error carries the code, classifies as temporarily unavailable, and
/// leaves the engine serving the next request.
#[tokio::test]
async fn cancelled_references_request_is_a_retryable_refusal() {
    let (_workspace, mut session, engine_task) = started(|mut engine| async move {
        engine.handshake(full_capabilities()).await;
        let (id, _params) = engine.expect_request("textDocument/references").await;
        engine
            .refuse(&id, -32802, "server cancelled the request")
            .await;
        let (id, _params) = engine.expect_request("textDocument/references").await;
        engine
            .respond(
                &id,
                json!([{"uri": "file:///lib.rs", "range": zero_range()}]),
            )
            .await;
        let (id, _params) = engine.expect_request("shutdown").await;
        engine.respond(&id, Value::Null).await;
        engine.next_message().await;
    })
    .await;
    let document = path("src/lib.rs");
    let refusal = session
        .references(
            &document,
            Position {
                line: 0,
                character: 0,
            },
        )
        .await
        .expect_err("the engine cancels the request");
    assert_eq!(refusal.slug(), errors::lsp::engine_refused_retryable::SLUG);
    assert!(
        refusal
            .context()
            .any(|(key, value)| key == "code" && value == "-32802")
    );
    assert!(
        refusal
            .context()
            .any(|(key, value)| key == "message" && value == "server cancelled the request")
    );
    session
        .references(
            &document,
            Position {
                line: 0,
                character: 0,
            },
        )
        .await
        .expect("a cancellation leaves the engine serving");
    session.shutdown().await;
    join(engine_task).await;
}

#[tokio::test]
async fn payload_without_an_envelope_ends_the_session() {
    let (_workspace, mut session, engine_task) = started(|mut engine| async move {
        engine.handshake(full_capabilities()).await;
        let (_id, _params) = engine.expect_request("textDocument/references").await;
        engine.send(&json!({"jsonrpc": "2.0"})).await;
    })
    .await;
    let error = session
        .references(
            &path("src/lib.rs"),
            Position {
                line: 0,
                character: 0,
            },
        )
        .await
        .expect_err("the payload fits no envelope");
    assert_eq!(error.slug(), errors::lsp::engine_message_unreadable::SLUG);
    session.shutdown().await;
    join(engine_task).await;
}

/// A message the wait between two attempts cannot read ends the session there, as it
/// does inside an exchange.
#[tokio::test]
async fn payload_without_an_envelope_during_a_wait_ends_the_session() {
    let (_workspace, mut session, engine_task) = started(|mut engine| async move {
        engine.handshake(full_capabilities()).await;
        engine.send(&json!({"jsonrpc": "2.0"})).await;
    })
    .await;
    let until = tokio::time::Instant::now() + Duration::from_secs(30);
    let error = Box::pin(session.read_output(until, |_session| false))
        .await
        .expect_err("the payload fits no envelope");
    assert_eq!(error.slug(), errors::lsp::engine_message_unreadable::SLUG);
    assert!(session.is_ended(), "an unreadable message ends the session");
    session.shutdown().await;
    join(engine_task).await;
}

/// An engine that closes its side while the session waits between two attempts ends the
/// session, and the wait reports the closed connection.
#[tokio::test]
async fn engine_closing_its_side_during_a_wait_ends_the_session() {
    let (_workspace, mut session, engine_task) = started(|mut engine| async move {
        engine.handshake(full_capabilities()).await;
    })
    .await;
    join(engine_task).await;
    let until = tokio::time::Instant::now() + Duration::from_secs(30);
    let error = Box::pin(session.read_output(until, |_session| false))
        .await
        .expect_err("the engine closed its side");
    assert!(
        error.slug() == errors::lsp::engine_connection_closed::SLUG,
        "{error}"
    );
    assert!(session.is_ended(), "a closed connection ends the session");
    session.shutdown().await;
}

/// The engine delays its answer past the caller's own cancellation, and a
/// later request on the same session settles and discards it.
#[tokio::test]
async fn cancelled_request_response_is_discarded_by_the_next_call() {
    let (_workspace, mut session, engine_task) = started(|mut engine| async move {
        engine.handshake(full_capabilities()).await;
        let (id, _params) = engine.expect_request("textDocument/references").await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        engine.respond(&id, json!([])).await;
        let (id, _params) = engine.expect_request("textDocument/references").await;
        engine
            .respond(
                &id,
                json!([{"uri": "file:///lib.rs", "range": zero_range()}]),
            )
            .await;
        let (id, _params) = engine.expect_request("shutdown").await;
        engine.respond(&id, Value::Null).await;
        engine.next_message().await;
    })
    .await;
    let document = path("src/lib.rs");
    let cancelled = tokio::time::timeout(
        Duration::from_millis(50),
        session.references(
            &document,
            Position {
                line: 0,
                character: 0,
            },
        ),
    )
    .await;
    assert!(
        cancelled.is_err(),
        "the caller cancels before the delayed answer"
    );
    assert!(
        session.is_intact(),
        "a request dropped while it waits for its answer leaves the session intact"
    );
    let until = tokio::time::Instant::now() + Duration::from_millis(250);
    Box::pin(session.read_output(until, |_session| false))
        .await
        .expect("reading between requests leaves the stale response for the next exchange");
    assert!(tokio::time::Instant::now() >= until);
    let prepared = session
        .references(
            &document,
            Position {
                line: 0,
                character: 0,
            },
        )
        .await
        .expect("the stale request response is settled and discarded");
    assert!(!prepared.is_empty());
    session.shutdown().await;
    join(engine_task).await;
}

/// The session records each document it opened and has not closed, and
/// `close_open_documents` sends `didClose` for exactly those, once: a document
/// already closed is not closed again, and a second call sends nothing.
#[tokio::test]
async fn open_documents_are_recorded_and_closed_once_on_request() {
    let (_workspace, mut session, engine_task) = started(|mut engine| async move {
        engine.handshake(full_capabilities()).await;
        let mut methods_and_uris = Vec::new();
        for _message in 0..4 {
            let message = engine.next_message().await;
            methods_and_uris.push((
                message["method"].as_str().expect("method").to_owned(),
                message["params"]["textDocument"]["uri"]
                    .as_str()
                    .expect("uri")
                    .rsplit('/')
                    .next()
                    .expect("file name")
                    .to_owned(),
            ));
        }
        assert_eq!(
            methods_and_uris,
            [
                ("textDocument/didOpen".to_owned(), "a.rs".to_owned()),
                ("textDocument/didOpen".to_owned(), "b.rs".to_owned()),
                ("textDocument/didClose".to_owned(), "a.rs".to_owned()),
                ("textDocument/didClose".to_owned(), "b.rs".to_owned()),
            ]
        );
        let (id, _params) = engine.expect_request("textDocument/references").await;
        engine.respond(&id, json!([])).await;
        let (id, _params) = engine.expect_request("shutdown").await;
        engine.respond(&id, Value::Null).await;
        engine.next_message().await;
    })
    .await;
    let (first, second) = (path("src/a.rs"), path("src/b.rs"));
    session
        .open(&first, "rust", "fn a() {}\n".to_owned())
        .await
        .expect("didOpen is sent");
    session
        .open(&second, "rust", "fn b() {}\n".to_owned())
        .await
        .expect("didOpen is sent");
    session.close(&first).await.expect("didClose is sent");
    session
        .close_open_documents()
        .await
        .expect("the one document still open is closed");
    session
        .close_open_documents()
        .await
        .expect("nothing is left to close");
    assert!(session.is_intact());
    session
        .references(
            &second,
            Position {
                line: 0,
                character: 3,
            },
        )
        .await
        .expect("the next message the engine reads is this request");
    session.shutdown().await;
    join(engine_task).await;
}

/// A frame dropped while it is being written to an engine that stopped reading
/// leaves the session not intact: the engine may hold part of the frame.
#[tokio::test]
async fn a_frame_dropped_mid_write_leaves_the_session_not_intact() {
    let (_workspace, mut session, engine_task) = started(|mut engine| async move {
        engine.handshake(full_capabilities()).await;
        std::future::pending::<()>().await;
    })
    .await;
    assert!(session.is_intact(), "the handshake left no frame in flight");
    let document = path("src/lib.rs");
    let cut = tokio::time::timeout(
        Duration::from_millis(200),
        session.open(&document, "rust", "x".repeat(1 << 20)),
    )
    .await;
    assert!(
        cut.is_err(),
        "the full transport holds the write past the timer"
    );
    assert!(
        !session.is_intact(),
        "a frame cut mid-write leaves the session not intact"
    );
    engine_task.abort();
}

/// Every opened document remains recorded and can be closed.
#[tokio::test]
async fn every_opened_document_is_recorded_and_closed() {
    let (_workspace, mut session, engine_task) = started(|mut engine| async move {
        engine.handshake(full_capabilities()).await;
        for _document in 0..65 {
            let opened = engine.next_message().await;
            assert_eq!(
                opened["method"],
                json!("textDocument/didOpen"),
                "{opened:#}"
            );
        }
        for _document in 0..65 {
            assert_eq!(
                engine.next_message().await["method"],
                json!("textDocument/didClose")
            );
        }
    })
    .await;
    for index in 0..64 {
        let document = path(&format!("src/f{index}.rs"));
        session
            .open(&document, "rust", String::new())
            .await
            .expect("didOpen is sent");
    }
    assert!(session.is_intact(), "every open document is on record");
    session
        .open(&path("src/past.rs"), "rust", String::new())
        .await
        .expect("every didOpen is sent");
    assert!(session.is_intact(), "every document remains recorded");
    session
        .close_open_documents()
        .await
        .expect("all documents close");
    join(engine_task).await;
}

/// Five server-initiated requests, each answered per the routing policy:
/// configuration, registration, progress creation, diagnostic refresh, and an unserved probe.
/// The request answers only after every one of them settles.
#[tokio::test]
async fn server_initiated_requests_are_routed_before_the_response() {
    let (_workspace, mut session, engine_task) = started(|mut engine| async move {
        engine.handshake(full_capabilities()).await;
        let opened = engine.next_message().await;
        assert_eq!(opened["method"], json!("textDocument/didOpen"));
        let (request_id, params) = engine.expect_request("textDocument/references").await;
        let uri = params["textDocument"]["uri"]
            .as_str()
            .expect("uri")
            .to_owned();

        engine
            .send(&json!({
                "jsonrpc": "2.0", "id": 90, "method": "workspace/configuration",
                "params": {"items": [{}, {}]},
            }))
            .await;
        let configuration = engine.next_raw_message().await;
        assert_eq!(configuration["result"], json!([null, null]));
        engine
            .send(&json!({
                "jsonrpc": "2.0", "id": 91, "method": "client/registerCapability",
                "params": {"registrations": []},
            }))
            .await;
        let registered = engine.next_raw_message().await;
        assert_eq!(registered["result"], Value::Null);
        engine
            .send(&json!({
                "jsonrpc": "2.0", "id": 92, "method": "window/workDoneProgress/create",
                "params": {"token": "probe"},
            }))
            .await;
        let progress = engine.next_raw_message().await;
        assert_eq!(progress["result"], Value::Null);
        engine
            .send(&json!({
                "jsonrpc": "2.0", "id": 93, "method": "workspace/diagnostic/refresh",
                "params": null,
            }))
            .await;
        let refresh = engine.next_raw_message().await;
        assert_eq!(refresh["result"], Value::Null);
        engine
            .send(&json!({"jsonrpc": "2.0", "id": 94, "method": "engine/probe", "params": null}))
            .await;
        let unserved = engine.next_raw_message().await;
        assert_eq!(unserved["error"]["code"], json!(-32601));

        let sibling = format!("{uri}.sibling");
        engine
            .respond(
                &request_id,
                json!([{ "uri": uri, "range": zero_range() }, { "uri": sibling, "range": zero_range() }]),
            )
            .await;
        let (id, _params) = engine.expect_request("textDocument/diagnostic").await;
        engine
            .respond(&id, json!({"kind": "unchanged", "resultId": "1"}))
            .await;
        let (id, _params) = engine.expect_request("shutdown").await;
        engine.respond(&id, Value::Null).await;
        engine.next_message().await;
    })
    .await;
    let document = path("src/lib.rs");
    session
        .open(&document, "rust", "fn a() {}\n".to_owned())
        .await
        .expect("didOpen is sent");
    // The scripted engine dies unless configuration, registration,
    // progress, refresh, and the unserved probe are each answered per the routing
    // policy before the request itself answers.
    let locations = session
        .references(
            &document,
            Position {
                line: 0,
                character: 3,
            },
        )
        .await
        .expect("the request answers after the server requests");
    assert_eq!(locations.len(), 2);
    assert_eq!(
        session.diagnostic_refresh_revision(),
        1,
        "diagnostic refresh invalidates earlier pull evidence"
    );
    let unchanged = session
        .pull_diagnostics(&document)
        .await
        .expect("an unchanged report answers");
    assert!(unchanged.is_empty(), "an unchanged report carries no items");
    session.shutdown().await;
    join(engine_task).await;
}

/// The standard-error drain runs concurrently with the exchange: a flood on
/// one stream never stalls a request answered on the other.
#[tokio::test]
async fn stderr_flood_is_drained_bounded_while_the_request_answers() {
    use tokio::io::AsyncReadExt as _;

    let (client, engine_side) = tokio::io::duplex(64 * 1024);
    let engine_task = tokio::spawn(async move {
        let mut engine = ScriptedEngine::new(engine_side);
        engine.handshake(full_capabilities()).await;
        let opened = engine.next_message().await;
        assert_eq!(opened["method"], json!("textDocument/didOpen"));
        let (id, _params) = engine.expect_request("textDocument/references").await;
        let location = json!({"uri": "file:///lib.rs", "range": zero_range()});
        engine.respond(&id, json!([location])).await;
        let (id, _params) = engine.expect_request("shutdown").await;
        engine.respond(&id, Value::Null).await;
        engine.next_message().await;
    });
    let workspace = tempfile::tempdir().expect("tempdir");
    let flood = tokio::io::repeat(b'f').take(1 << 20);
    let mut session =
        EngineSession::start_over_transport(transport_launch(), workspace.path(), client, flood)
            .await
            .expect("the scripted engine completes the handshake");
    let document = path("src/lib.rs");
    session
        .open(&document, "rust", "fn a() {}\n".to_owned())
        .await
        .expect("didOpen is sent");
    session
        .references(
            &document,
            Position {
                line: 0,
                character: 0,
            },
        )
        .await
        .expect("the request answers after the flood");
    let stderr = session.shutdown().await;
    assert_eq!(stderr.captured_bytes, 4_096);
    assert!(
        stderr.total_bytes >= 1 << 20,
        "total {}",
        stderr.total_bytes
    );
    assert!(stderr.truncated);
    join(engine_task).await;
}

/// The session reads the engine's `$/progress` traffic and answers whether
/// work is outstanding.
///
/// The engine mints its token and begins work right after the handshake, so
/// nothing is outstanding until a later exchange pumps those messages: the
/// first pull reads the create request, answers it, reads the begin, and
/// then answers with no items - the shape a loading engine produces. The
/// `didOpen` before it adds a report, and the request ends the token.
///
/// The end alone does not settle the engine: a language server empties its
/// outstanding work between load phases. The session reads as analyzing
/// until one exchange reads the engine quiet a whole settle delay past that
/// end.
#[tokio::test]
async fn work_done_progress_decides_whether_the_engine_is_analyzing() {
    let (_workspace, mut session, engine_task) = started(|mut engine| async move {
        engine.handshake(full_capabilities()).await;
        engine.begin_progress().await;
        let opened = engine.next_message().await;
        assert_eq!(opened["method"], json!("textDocument/didOpen"));
        engine.report_progress().await;
        let (id, _params) = engine.expect_request("textDocument/diagnostic").await;
        engine
            .respond(&id, json!({"kind": "full", "items": []}))
            .await;
        let (id, _params) = engine.expect_request("textDocument/references").await;
        engine.end_progress().await;
        let location = json!({"uri": "file:///lib.rs", "range": zero_range()});
        engine.respond(&id, json!([location])).await;
        let (id, _params) = engine.expect_request("textDocument/references").await;
        engine.respond(&id, json!([location])).await;
        let (id, _params) = engine.expect_request("shutdown").await;
        engine.respond(&id, Value::Null).await;
        engine.next_message().await;
    })
    .await;
    let document = path("src/lib.rs");
    assert!(
        !session.is_analyzing(),
        "a session that has read no progress is never analyzing"
    );

    session
        .open(&document, "rust", "fn a() {}\n".to_owned())
        .await
        .expect("didOpen is sent");
    let pulled = session
        .pull_diagnostics(&document)
        .await
        .expect("the loading engine answers its pull");
    assert!(pulled.is_empty(), "a loading engine reports nothing yet");
    assert!(
        session.is_analyzing(),
        "the begin and report the pull consumed leave the token outstanding"
    );

    session
        .references(
            &document,
            Position {
                line: 0,
                character: 3,
            },
        )
        .await
        .expect("the request answers");
    assert!(
        session.is_analyzing(),
        "the end the request consumed retires the token, and the record has \
         not yet been read quiet for the settle delay"
    );

    tokio::time::sleep(SETTLE_DELAY).await;
    session
        .references(
            &document,
            Position {
                line: 0,
                character: 3,
            },
        )
        .await
        .expect("the request answers again");
    assert!(
        !session.is_analyzing(),
        "a later exchange reads the engine quiet one settle delay past its \
         last token"
    );
    session.shutdown().await;
    join(engine_task).await;
}

/// An engine that never ends its progress keeps reading as analyzing, so
/// every answer it gives stays provisional.
#[tokio::test]
async fn progress_that_never_ends_keeps_the_engine_analyzing() {
    let (_workspace, mut session, engine_task) = started(|mut engine| async move {
        engine.handshake(full_capabilities()).await;
        engine.begin_progress().await;
        for _probe in 0..3 {
            let (id, _params) = engine.expect_request("textDocument/diagnostic").await;
            engine
                .respond(&id, json!({"kind": "full", "items": []}))
                .await;
        }
        let (id, _params) = engine.expect_request("shutdown").await;
        engine.respond(&id, Value::Null).await;
        engine.next_message().await;
    })
    .await;
    let document = path("src/lib.rs");
    for _pull in 0..3 {
        let pulled = session
            .pull_diagnostics(&document)
            .await
            .expect("the loading engine answers its pull");
        assert!(pulled.is_empty());
        assert!(session.is_analyzing());
    }
    session.shutdown().await;
    join(engine_task).await;
}

/// Capabilities of an engine that serves call hierarchy, for the request-timeout tests.
fn call_hierarchy_capabilities() -> Value {
    json!({"positionEncoding": "utf-8", "callHierarchyProvider": true})
}

/// A transport launch whose request timeout is `request_timeout`.
fn launch_with_request_timeout(request_timeout: Duration) -> EngineLaunch {
    EngineLaunch {
        request_timeout,
        ..transport_launch()
    }
}

/// One call hierarchy item the scripted engine prepares.
fn prepared_item() -> Value {
    json!([{
        "name": "a",
        "kind": 12,
        "uri": "file:///lib.rs",
        "range": zero_range(),
        "selectionRange": zero_range(),
    }])
}

/// An engine that announced work and keeps reporting it is working: a request it has not
/// answered within `request_timeout` is cancelled and reported as analyzing, and the session
/// stays for the next request, which the same engine answers.
#[tokio::test]
async fn a_request_waiting_on_announced_work_keeps_the_session() {
    let (_workspace, started, engine_task) = begin(
        launch_with_request_timeout(Duration::from_millis(200)),
        |mut engine| async move {
            engine.handshake(call_hierarchy_capabilities()).await;
            let (first, _params) = engine
                .expect_request("textDocument/prepareCallHierarchy")
                .await;
            engine.begin_progress().await;
            for _report in 0..6 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                engine.report_progress().await;
            }
            engine.respond(&first, prepared_item()).await;
            let cancel = engine.next_message().await;
            assert_eq!(cancel["method"], "$/cancelRequest", "{cancel:#}");
            assert_eq!(cancel["params"]["id"], first, "{cancel:#}");
            let (second, _params) = engine
                .expect_request("textDocument/prepareCallHierarchy")
                .await;
            engine.end_progress().await;
            engine.respond(&second, prepared_item()).await;
            let (id, _params) = engine.expect_request("shutdown").await;
            engine.respond(&id, Value::Null).await;
            engine.next_message().await;
        },
    )
    .await;
    let mut session = started.expect("the scripted engine completes the handshake");
    let document = path("src/lib.rs");
    let sent = Instant::now();
    let error = session
        .prepare_call_hierarchy(&document, Position::new(0, 3))
        .await
        .expect_err("the working engine answers after the request timeout");
    let waited = sent.elapsed();
    assert_eq!(error.slug(), errors::lsp::engine_analyzing::SLUG, "{error}");
    assert!(
        waited >= Duration::from_millis(200) && waited < Duration::from_millis(600),
        "the request ends at its timeout, not at the engine's answer: {waited:?}"
    );
    assert!(
        !session.is_ended() && session.is_intact(),
        "a working engine keeps its session"
    );
    tokio::time::sleep(Duration::from_millis(600)).await;
    let items = session
        .prepare_call_hierarchy(&document, Position::new(0, 3))
        .await
        .expect("the same engine answers the next request");
    assert_eq!(items.len(), 1);
    session.shutdown().await;
    join(engine_task).await;
}

/// An engine that announced nothing and sent nothing for the whole request timeout is
/// silent: the request ends the session.
#[tokio::test]
async fn a_request_to_a_silent_engine_ends_the_session_at_its_timeout() {
    let (_workspace, started, engine_task) = begin(
        launch_with_request_timeout(Duration::from_millis(200)),
        |mut engine| async move {
            engine.handshake(call_hierarchy_capabilities()).await;
            engine
                .expect_request("textDocument/prepareCallHierarchy")
                .await;
            tokio::time::sleep(Duration::from_millis(400)).await;
        },
    )
    .await;
    let mut session = started.expect("the scripted engine completes the handshake");
    let error = session
        .prepare_call_hierarchy(&path("src/lib.rs"), Position::new(0, 3))
        .await
        .expect_err("the silent engine never answers");
    assert_eq!(error.slug(), errors::lsp::engine_timed_out::SLUG, "{error}");
    assert!(session.is_ended(), "a silent engine ends its session");
    join(engine_task).await;
}

/// A deadline shorter than the request timeout ends the wait at the deadline: the request is
/// cancelled and reported as analyzing, and the session stays intact for the next request.
#[tokio::test]
async fn a_request_deadline_cuts_the_wait_and_keeps_the_session() {
    let (_workspace, started, engine_task) = begin(
        launch_with_request_timeout(Duration::from_secs(5)),
        |mut engine| async move {
            engine.handshake(call_hierarchy_capabilities()).await;
            let (first, _params) = engine
                .expect_request("textDocument/prepareCallHierarchy")
                .await;
            let cancel = engine.next_message().await;
            assert_eq!(cancel["method"], "$/cancelRequest", "{cancel:#}");
            assert_eq!(cancel["params"]["id"], first, "{cancel:#}");
            engine.respond(&first, Value::Null).await;
            let (second, _params) = engine
                .expect_request("textDocument/prepareCallHierarchy")
                .await;
            engine.respond(&second, prepared_item()).await;
            let (id, _params) = engine.expect_request("shutdown").await;
            engine.respond(&id, Value::Null).await;
            engine.next_message().await;
        },
    )
    .await;
    let mut session = started.expect("the scripted engine completes the handshake");
    let document = path("src/lib.rs");
    let sent = Instant::now();
    session.set_deadline(Some(
        tokio::time::Instant::now() + Duration::from_millis(300),
    ));
    let error = session
        .prepare_call_hierarchy(&document, Position::new(0, 3))
        .await
        .expect_err("the engine does not answer before the deadline");
    let waited = sent.elapsed();
    assert_eq!(error.slug(), errors::lsp::engine_analyzing::SLUG, "{error}");
    assert!(
        waited >= Duration::from_millis(300) && waited < Duration::from_secs(5),
        "the wait ends at the deadline: {waited:?}"
    );
    assert!(!session.is_ended() && session.is_intact());
    session.set_deadline(None);
    let items = session
        .prepare_call_hierarchy(&document, Position::new(0, 3))
        .await
        .expect("the next request is answered on the same session");
    assert_eq!(items.len(), 1);
    session.shutdown().await;
    join(engine_task).await;
}

/// Diagnostic reports use their own settlement record. They do not set
/// the semantic empty-answer state.
#[tokio::test]
async fn an_announced_engine_diagnostic_does_not_set_semantic_empty_answer() {
    let (_workspace, mut session, engine_task) = started(|mut engine| async move {
        engine.handshake(full_capabilities()).await;
        engine.begin_progress().await;
        let (id, _params) = engine.expect_request("textDocument/diagnostic").await;
        engine
            .respond(&id, json!({"kind": "full", "items": []}))
            .await;
        let (id, _params) = engine.expect_request("shutdown").await;
        engine.respond(&id, Value::Null).await;
        engine.next_message().await;
    })
    .await;
    let document = path("src/lib.rs");
    let pulled = session
        .pull_diagnostics(&document)
        .await
        .expect("the loading engine answers its pull");
    assert!(pulled.is_empty(), "a loading engine reports nothing yet");
    assert_eq!(
        session.readiness(),
        EngineReadiness::Analyzing,
        "the begin the pull consumed announces work still outstanding"
    );
    assert!(
        !session.latest_answer_is_empty(),
        "diagnostic settlement owns this empty report"
    );
    session.shutdown().await;
    join(engine_task).await;
}

/// An engine that has announced no work of its own answers `references`
/// with an empty list - the answer of an engine with nothing pointing at
/// the declaration, and of one that has not indexed the file yet.
///
/// Every empty references answer remains unconfirmed until engine
/// announces work. Engine slot retry policy supplies bound.
#[tokio::test]
async fn an_empty_references_answer_from_an_unannounced_engine_stays_unconfirmed() {
    let (_workspace, mut session, engine_task) = started(|mut engine| async move {
        engine.handshake(full_capabilities()).await;
        for _attempt in 0..2 {
            let (id, _params) = engine.expect_request("textDocument/references").await;
            engine.respond(&id, json!([])).await;
        }
        let (id, _params) = engine.expect_request("shutdown").await;
        engine.respond(&id, Value::Null).await;
        engine.next_message().await;
    })
    .await;
    let document = path("src/lib.rs");
    let position = Position {
        line: 0,
        character: 3,
    };
    assert_eq!(session.readiness(), EngineReadiness::Unconfirmed);

    let first = session
        .references(&document, position)
        .await
        .expect("references answers");
    assert!(first.is_empty(), "the engine names nothing");
    assert!(
        session.latest_answer_is_empty(),
        "empty answer from unconfirmed engine remains provisional"
    );

    let second = session
        .references(&document, position)
        .await
        .expect("references answers again");
    assert!(second.is_empty());
    assert!(
        session.latest_answer_is_empty(),
        "configured retry policy, not session state, bounds resends"
    );
    session.shutdown().await;
    join(engine_task).await;
}

/// Readiness moves through its three states in the order the protocol
/// traffic proves them: unconfirmed before any progress, analyzing while a
/// token is outstanding or the record's quiet is younger than the settle
/// delay, ready once an exchange has read that quiet out.
#[tokio::test]
async fn readiness_moves_from_unconfirmed_through_analyzing_to_ready() {
    let (_workspace, mut session, engine_task) = started(|mut engine| async move {
        engine.handshake(full_capabilities()).await;
        let (id, _params) = engine.expect_request("textDocument/references").await;
        engine.begin_progress().await;
        engine.respond(&id, json!([])).await;
        let (id, _params) = engine.expect_request("textDocument/references").await;
        engine.end_progress().await;
        engine.respond(&id, json!([])).await;
        let (id, _params) = engine.expect_request("textDocument/references").await;
        engine.respond(&id, json!([])).await;
        let (id, _params) = engine.expect_request("shutdown").await;
        engine.respond(&id, Value::Null).await;
        engine.next_message().await;
    })
    .await;
    let document = path("src/lib.rs");
    let position = Position {
        line: 0,
        character: 3,
    };
    assert_eq!(
        session.readiness(),
        EngineReadiness::Unconfirmed,
        "no progress has been read yet"
    );

    session
        .references(&document, position)
        .await
        .expect("references answers");
    assert_eq!(
        session.readiness(),
        EngineReadiness::Analyzing,
        "the begin this exchange read leaves work outstanding"
    );

    session
        .references(&document, position)
        .await
        .expect("references answers again");
    assert_eq!(
        session.readiness(),
        EngineReadiness::Analyzing,
        "the end this exchange read retires the only outstanding token, and \
         an engine between two of its phases empties its record the same way"
    );

    tokio::time::sleep(SETTLE_DELAY).await;
    session
        .references(&document, position)
        .await
        .expect("references answers a third time");
    assert_eq!(
        session.readiness(),
        EngineReadiness::Ready,
        "this exchange read the engine quiet one settle delay past its last \
         token"
    );

    let matched = session
        .notify_changed_paths(&[(document.clone(), FileChangeType::CHANGED)])
        .await
        .expect("an unregistered path needs no notification");
    assert!(matched.is_empty(), "the engine registered no watcher");
    assert_eq!(
        session.readiness(),
        EngineReadiness::Ready,
        "a batch no registered watcher matched leaves readiness standing"
    );

    session.shutdown().await;
    join(engine_task).await;
}

/// A batch that matched a registered watcher reaches the engine and resets
/// readiness; one that matched none sends nothing and leaves readiness standing.
#[tokio::test]
async fn only_a_batch_a_registered_watcher_matched_resets_readiness() {
    let (_workspace, mut session, engine_task) = started(|mut engine| async move {
        engine.handshake(full_capabilities()).await;
        engine
            .send(&json!({
                "jsonrpc": "2.0",
                "id": "register-watched-files",
                "method": "client/registerCapability",
                "params": {
                    "registrations": [{
                        "id": "watch-rust",
                        "method": "workspace/didChangeWatchedFiles",
                        "registerOptions": {"watchers": [{"globPattern": "**/*.rs"}]}
                    }]
                }
            }))
            .await;
        let (id, _params) = engine.expect_request("textDocument/references").await;
        engine.begin_progress().await;
        engine.end_progress().await;
        engine.respond(&id, json!([])).await;
        let (id, _params) = engine.expect_request("textDocument/references").await;
        engine.respond(&id, json!([])).await;
        let notified = engine.next_message().await;
        assert_eq!(
            notified["method"],
            json!("workspace/didChangeWatchedFiles"),
            "{notified:#}"
        );
        let (id, _params) = engine.expect_request("shutdown").await;
        engine.respond(&id, Value::Null).await;
        engine.next_message().await;
    })
    .await;
    let document = path("src/lib.rs");
    let position = Position {
        line: 0,
        character: 3,
    };
    session
        .references(&document, position)
        .await
        .expect("references answers");
    tokio::time::sleep(SETTLE_DELAY).await;
    session
        .references(&document, position)
        .await
        .expect("references answers again");
    assert_eq!(session.readiness(), EngineReadiness::Ready);

    let unmatched = session
        .notify_changed_paths(&[(path("README.md"), FileChangeType::CHANGED)])
        .await
        .expect("an unmatched batch sends nothing");
    assert!(unmatched.is_empty());
    assert_eq!(
        session.readiness(),
        EngineReadiness::Ready,
        "no registered watcher matched, so the engine was told nothing"
    );

    let matched = session
        .notify_changed_paths(&[(document.clone(), FileChangeType::CHANGED)])
        .await
        .expect("the notification sends");
    assert_eq!(matched, vec![document]);
    assert_eq!(
        session.readiness(),
        EngineReadiness::Unconfirmed,
        "the engine was told of a change, so earlier readiness no longer stands"
    );

    session.shutdown().await;
    join(engine_task).await;
}

/// A provisional answer - given while work is still outstanding - is
/// retried until the engine settles: a caller that discards every answer
/// read while `is_analyzing()` holds and keeps asking converges on the
/// engine's real verdict, not the provisional one.
///
/// `EngineSession` records only whether the engine was analyzing; the
/// resend loop is the caller's, exactly as `EngineSlot::request` runs it.
/// This proves the primitive that loop retries on. The wait between
/// attempts stands in for `lsp.retry`'s own delay, which is what carries a
/// caller past the settle delay.
#[tokio::test]
async fn a_provisional_answer_is_retried_until_the_engine_settles() {
    let (_workspace, mut session, engine_task) = started(|mut engine| async move {
        engine.handshake(full_capabilities()).await;
        engine.begin_progress().await;
        for _provisional in 0..2 {
            let (id, _params) = engine.expect_request("textDocument/references").await;
            engine
                .respond(
                    &id,
                    json!([{"uri": "file:///workspace/lib.rs", "range": zero_range()}]),
                )
                .await;
        }
        let (id, _params) = engine.expect_request("textDocument/references").await;
        engine.end_progress().await;
        engine.respond(&id, json!([])).await;
        let (id, _params) = engine.expect_request("textDocument/references").await;
        engine.respond(&id, json!([])).await;
        let (id, _params) = engine.expect_request("shutdown").await;
        engine.respond(&id, Value::Null).await;
        engine.next_message().await;
    })
    .await;
    let document = path("src/lib.rs");
    let position = Position {
        line: 0,
        character: 3,
    };
    let mut settled = None;
    for attempt in 0..4 {
        if attempt > 0 {
            tokio::time::sleep(SETTLE_DELAY).await;
        }
        let answer = session
            .references(&document, position)
            .await
            .expect("references answers");
        if !session.is_analyzing() {
            settled = Some(answer);
            break;
        }
    }
    let settled = settled.expect("the engine settles inside the attempt bound");
    assert!(
        settled.is_empty(),
        "the settled answer must be the engine's real verdict, not one of the provisional \
         locations it answered while analyzing: {settled:#?}"
    );
    session.shutdown().await;
    join(engine_task).await;
}

/// An engine whose progress never ends stays analyzing forever. A caller
/// that gives up after its own attempt bound reports the budget it spent -
/// the shape `EngineSlot::request` reports through
/// a registered analyzing error once its own retry table is exhausted.
#[tokio::test]
async fn an_engine_that_never_settles_lets_a_caller_report_its_spent_budget() {
    const ATTEMPTS_MAX: u64 = 3;
    let (_workspace, mut session, engine_task) = started(|mut engine| async move {
        engine.handshake(full_capabilities()).await;
        engine.begin_progress().await;
        for _attempt in 0..ATTEMPTS_MAX {
            let (id, _params) = engine.expect_request("textDocument/references").await;
            engine.respond(&id, json!([])).await;
        }
        let (id, _params) = engine.expect_request("shutdown").await;
        engine.respond(&id, Value::Null).await;
        engine.next_message().await;
    })
    .await;
    let document = path("src/lib.rs");
    let position = Position {
        line: 0,
        character: 3,
    };
    for _attempt in 1..=ATTEMPTS_MAX {
        session
            .references(&document, position)
            .await
            .expect("references answers");
        assert!(
            session.is_analyzing(),
            "the engine never ends the progress it began"
        );
    }
    let exhausted = errors::lsp::engine_analyzing()
        .attempts(ATTEMPTS_MAX)
        .error();
    assert!(
        exhausted
            .context()
            .any(|(key, value)| key == "attempts" && value == ATTEMPTS_MAX.to_string())
    );
    assert!(
        exhausted
            .to_string()
            .contains(&format!("after {ATTEMPTS_MAX} attempts")),
        "{exhausted}"
    );
    session.shutdown().await;
    join(engine_task).await;
}

/// A recorded warm start of rust-analyzer 1.98.1 on this repository: every
/// `$/progress` begin and end, in milliseconds from the engine's start.
const RUST_ANALYZER_WARM_START: &[(u64, bool, &str)] = &[
    (20, true, "rustAnalyzer/Fetching"),
    (400, false, "rustAnalyzer/Fetching"),
    (420, true, "rustAnalyzer/Building CrateGraph"),
    (440, false, "rustAnalyzer/Building CrateGraph"),
    (440, true, "rustAnalyzer/Roots Scanned"),
    (450, true, "rustAnalyzer/Fetching"),
    (730, false, "rustAnalyzer/Roots Scanned"),
    (950, false, "rustAnalyzer/Fetching"),
    (950, true, "rustAnalyzer/Fetching"),
    (1320, false, "rustAnalyzer/Fetching"),
    (1320, true, "rustAnalyzer/Building CrateGraph"),
    (1340, false, "rustAnalyzer/Building CrateGraph"),
    (1340, true, "rustAnalyzer/Building compile-time-deps"),
    (1340, true, "rustAnalyzer/Loading proc-macros"),
    (1350, false, "rustAnalyzer/Loading proc-macros"),
    (1670, false, "rustAnalyzer/Building compile-time-deps"),
    (1670, true, "rustAnalyzer/Building CrateGraph"),
    (1750, false, "rustAnalyzer/Building CrateGraph"),
    (1750, true, "rustAnalyzer/Roots Scanned"),
    (1770, true, "rustAnalyzer/Loading proc-macros"),
    (1950, false, "rustAnalyzer/Loading proc-macros"),
    (1960, false, "rustAnalyzer/Roots Scanned"),
    (2070, true, "rustAnalyzer/Fetching"),
    (2460, false, "rustAnalyzer/Fetching"),
    (2460, true, "rustAnalyzer/cachePriming"),
    (7970, false, "rustAnalyzer/cachePriming"),
    (8160, true, "rust-analyzer/flycheck/0"),
    (8710, false, "rust-analyzer/flycheck/0"),
];

/// A scripted engine that sends [`RUST_ANALYZER_WARM_START`]'s progress at its
/// own times from the end of the handshake, and answers every references
/// request with no location, until shutdown.
async fn warm_start_script(mut engine: ScriptedEngine<DuplexStream>) {
    engine.handshake(full_capabilities()).await;
    let start = tokio::time::Instant::now();
    let mut events = RUST_ANALYZER_WARM_START.iter().peekable();
    loop {
        let next = events
            .peek()
            .map(|(at, _, _)| start + Duration::from_millis(*at));
        tokio::select! {
            () = tokio::time::sleep_until(next.unwrap_or(start)), if next.is_some() => {
                let Some((_, begin, token)) = events.next() else { continue };
                let kind = if *begin { "begin" } else { "end" };
                engine
                    .notify(
                        "$/progress",
                        json!({"token": token, "value": {"kind": kind, "title": token}}),
                    )
                    .await;
            }
            message = engine.next_message() => match message["method"].as_str() {
                Some("textDocument/references") => engine.respond(&message["id"], json!([])).await,
                Some("shutdown") => {
                    engine.respond(&message["id"], Value::Null).await;
                    engine.next_message().await;
                    return;
                }
                _ => {}
            },
        }
    }
}

/// The time from the engine's start at which a walk on the default retry
/// schedule (250 ms doubling to a 2 s cap, `lsp.retry`) first reads the
/// engine ready, waiting between attempts by sleeping or by reading output.
async fn walk_ready_at(read_between_attempts: bool) -> Duration {
    let launch = EngineLaunch {
        settle_delay: Duration::from_millis(500),
        ..transport_launch()
    };
    let (_workspace, result, engine_task) = begin(launch, warm_start_script).await;
    let mut session = result.expect("the scripted engine completes the handshake");
    let start = tokio::time::Instant::now();
    let document = path("src/lib.rs");
    let position = Position {
        line: 0,
        character: 3,
    };
    let mut wait = Duration::from_millis(250);
    let mut ready_at = None;
    for _attempt in 0..32 {
        session
            .references(&document, position)
            .await
            .expect("references answers");
        if session.walk_readiness() == EngineReadiness::Ready {
            ready_at = Some(start.elapsed());
            break;
        }
        if read_between_attempts {
            session
                .read_output(tokio::time::Instant::now() + wait, |session| {
                    session.walk_readiness() == EngineReadiness::Ready
                })
                .await
                .expect("the engine output reads");
        } else {
            tokio::time::sleep(wait).await;
        }
        wait = (wait * 2).min(Duration::from_secs(2));
    }
    session.shutdown().await;
    join(engine_task).await;
    ready_at.expect("the walk reads ready inside the attempt bound")
}

/// Sleeping between attempts stamps the `cachePriming` end when the 9.75 s
/// attempt reads it, so the walk reads ready one attempt later, at 11.75 s.
/// Reading output during the wait stamps the end at 7.97 s, wakes one settle
/// delay later, and the next attempt reads ready at 8.47 s, before the
/// `cargo check` a walk skips has ended.
#[tokio::test(start_paused = true)]
async fn reading_output_between_attempts_reads_rust_analyzer_ready_at_cache_priming_end() {
    // Boxed: the helper's future measures 10,544 bytes, near `clippy::large_futures`.
    let slept = Box::pin(walk_ready_at(false)).await;
    let read = Box::pin(walk_ready_at(true)).await;
    eprintln!("walk ready from the engine's start: sleeping {slept:?}, reading output {read:?}");
    assert_eq!(slept, Duration::from_millis(11_750));
    assert_eq!(read, Duration::from_millis(8_470));
}

/// Each registered watcher receives its requested create, change, or delete event.
#[tokio::test]
async fn notify_changed_paths_matches_only_the_engines_registered_watchers() {
    let (_workspace, mut session, engine_task) = started(|mut engine| async move {
        engine.handshake(full_capabilities()).await;
        engine
            .send(&json!({
                "jsonrpc": "2.0",
                "id": "register-watched-files",
                "method": "client/registerCapability",
                "params": {
                    "registrations": [{
                        "id": "watch-rust",
                        "method": "workspace/didChangeWatchedFiles",
                        "registerOptions": {
                            "watchers": [
                                {"globPattern": "**/*.rs", "kind": 1},
                                {"globPattern": "**/*.rs", "kind": 2},
                                {"globPattern": "**/*.rs", "kind": 4}
                            ]
                        }
                    }]
                }
            }))
            .await;
        let (id, _params) = engine.expect_request("textDocument/references").await;
        engine.respond(&id, json!([])).await;
        let notified = engine.next_message().await;
        assert_eq!(
            notified["method"],
            json!("workspace/didChangeWatchedFiles"),
            "{notified:#}"
        );
        let changes = notified["params"]["changes"]
            .as_array()
            .expect("changes is an array");
        assert_eq!(changes.len(), 3, "{notified:#}");
        assert_eq!(changes[0]["type"], json!(1), "created: {notified:#}");
        assert_eq!(changes[1]["type"], json!(2), "changed: {notified:#}");
        assert_eq!(changes[2]["type"], json!(3), "deleted: {notified:#}");
        assert!(
            changes[0]["uri"]
                .as_str()
                .unwrap_or_default()
                .ends_with("new.rs")
                && changes[1]["uri"]
                    .as_str()
                    .unwrap_or_default()
                    .ends_with("lib.rs")
                && changes[2]["uri"]
                    .as_str()
                    .unwrap_or_default()
                    .ends_with("old.rs"),
            "{notified:#}"
        );
        let (id, _params) = engine.expect_request("shutdown").await;
        engine.respond(&id, Value::Null).await;
        engine.next_message().await;
    })
    .await;
    let position = Position {
        line: 0,
        character: 3,
    };
    session
        .references(&path("src/lib.rs"), position)
        .await
        .expect("references answers");

    let changed = [
        (path("src/new.rs"), lsp_types::FileChangeType::CREATED),
        (path("src/lib.rs"), lsp_types::FileChangeType::CHANGED),
        (path("src/old.rs"), lsp_types::FileChangeType::DELETED),
        (path("README.md"), lsp_types::FileChangeType::CREATED),
    ];
    let matched = session
        .notify_changed_paths(&changed)
        .await
        .expect("the notification sends");
    assert_eq!(
        matched,
        vec![path("src/new.rs"), path("src/lib.rs"), path("src/old.rs")],
        "the engine receives one ordered batch filtered by path and event kind"
    );

    session.shutdown().await;
    join(engine_task).await;
}

/// A `client/registerCapability` call the session cannot read as a
/// registration - malformed top-level params, a registration for a
/// different method, one missing `registerOptions`, or one whose
/// `registerOptions` will not parse as
/// `DidChangeWatchedFilesRegistrationOptions` - contributes no watcher, and
/// the session still answers every one of them: a malformed registration
/// costs the engine no capability it would otherwise have. A later valid
/// registration in the same batch is unaffected, proving each bad entry is
/// skipped rather than aborting the whole registration.
#[tokio::test]
async fn malformed_watched_file_registrations_are_skipped_without_losing_the_valid_one() {
    let (_workspace, mut session, engine_task) = started(|mut engine| async move {
        engine.handshake(full_capabilities()).await;
        // Top-level params that will not parse as `RegistrationParams` at
        // all: `registrations` must be an array.
        engine
            .send(&json!({
                "jsonrpc": "2.0",
                "id": "unparsable-params",
                "method": "client/registerCapability",
                "params": {"registrations": "not-an-array"},
            }))
            .await;
        // One well-formed batch mixing three bad entries with one valid
        // one, in order: wrong method, missing `registerOptions`,
        // unparsable `registerOptions`, then a real watcher.
        engine
            .send(&json!({
                "jsonrpc": "2.0",
                "id": "mixed-batch",
                "method": "client/registerCapability",
                "params": {
                    "registrations": [
                        {
                            "id": "wrong-method",
                            "method": "workspace/didChangeConfiguration",
                        },
                        {
                            "id": "missing-options",
                            "method": "workspace/didChangeWatchedFiles",
                        },
                        {
                            "id": "bad-options",
                            "method": "workspace/didChangeWatchedFiles",
                            "registerOptions": {"watchers": "not-an-array"},
                        },
                        {
                            "id": "good",
                            "method": "workspace/didChangeWatchedFiles",
                            "registerOptions": {
                                "watchers": [{"globPattern": "**/*.rs"}],
                            },
                        },
                    ],
                },
            }))
            .await;
        let (id, _params) = engine.expect_request("textDocument/references").await;
        engine.respond(&id, json!([])).await;
        let notified = engine.next_message().await;
        assert_eq!(
            notified["method"],
            json!("workspace/didChangeWatchedFiles"),
            "{notified:#}"
        );
        let (id, _params) = engine.expect_request("shutdown").await;
        engine.respond(&id, Value::Null).await;
        engine.next_message().await;
    })
    .await;
    let document = path("src/lib.rs");
    let position = Position {
        line: 0,
        character: 3,
    };
    // Pumps the exchange loop that reads both registration calls before
    // the notification is sent below.
    session
        .references(&document, position)
        .await
        .expect("references answers");

    let matched = session
        .notify_changed_paths(&[
            (document.clone(), lsp_types::FileChangeType::CHANGED),
            (path("src/notes.md"), lsp_types::FileChangeType::CHANGED),
        ])
        .await
        .expect("the notification sends");
    assert_eq!(
        matched,
        vec![document],
        "only the path the surviving valid watcher covers is matched"
    );

    session.shutdown().await;
    join(engine_task).await;
}

/// A watched-file registration past the session's retained-watcher bound
/// (64) is dropped: the record already holds enough patterns to match
/// against, so a batch registering 65 watchers keeps only the first 64 and
/// drops the rest, whatever glob they name.
#[tokio::test]
async fn watched_file_watchers_past_the_bound_are_dropped() {
    let watchers_max = 64_usize;
    let (_workspace, mut session, engine_task) = started(move |mut engine| async move {
        engine.handshake(full_capabilities()).await;
        let mut watchers: Vec<Value> = (0..watchers_max)
            .map(|_| json!({"globPattern": "**/*.rs"}))
            .collect();
        watchers.push(json!({"globPattern": "**/*.md"}));
        watchers.push(json!({"globPattern": "**/*.txt"}));
        engine
            .send(&json!({
                "jsonrpc": "2.0",
                "id": "oversized-batch",
                "method": "client/registerCapability",
                "params": {
                    "registrations": [{
                        "id": "watch-many",
                        "method": "workspace/didChangeWatchedFiles",
                        "registerOptions": {"watchers": watchers},
                    }],
                },
            }))
            .await;
        let (id, _params) = engine.expect_request("textDocument/references").await;
        engine.respond(&id, json!([])).await;
        let notified = engine.next_message().await;
        assert_eq!(
            notified["method"],
            json!("workspace/didChangeWatchedFiles"),
            "{notified:#}"
        );
        let (id, _params) = engine.expect_request("shutdown").await;
        engine.respond(&id, Value::Null).await;
        engine.next_message().await;
    })
    .await;
    let document = path("src/lib.rs");
    let position = Position {
        line: 0,
        character: 3,
    };
    session
        .references(&document, position)
        .await
        .expect("references answers");

    let matched = session
        .notify_changed_paths(&[
            (document.clone(), lsp_types::FileChangeType::CHANGED),
            (path("src/notes.md"), lsp_types::FileChangeType::CHANGED),
            (path("src/readme.txt"), lsp_types::FileChangeType::CHANGED),
        ])
        .await
        .expect("the notification sends");
    assert_eq!(
        matched,
        vec![document],
        "the 65th and 66th watchers never landed once the bound was reached"
    );

    session.shutdown().await;
    join(engine_task).await;
}

/// The launch's `initialization_options` reach the engine's `initialize`
/// parameters exactly when configured, and are absent when they are not.
#[tokio::test]
async fn initialization_options_ride_the_initialize_params_exactly_when_configured() {
    let mut with_options = transport_launch();
    with_options.initialization_options = Some(json!({ "engine": "scripted" }));
    let (_workspace, result, engine_task) = begin(with_options, |mut engine| async move {
        let (id, params) = engine.expect_request("initialize").await;
        assert_eq!(
            params["initializationOptions"],
            json!({ "engine": "scripted" }),
            "the configured options must ride the request"
        );
        engine.respond(&id, json!({"capabilities": {}})).await;
        engine.read_initialized().await;
        let (id, _params) = engine.expect_request("shutdown").await;
        engine.respond(&id, Value::Null).await;
        engine.next_message().await;
    })
    .await;
    result.expect("the handshake completes").shutdown().await;
    join(engine_task).await;

    let (_workspace, result, engine_task) = begin(transport_launch(), |mut engine| async move {
        let (id, params) = engine.expect_request("initialize").await;
        assert!(
            params["initializationOptions"].is_null(),
            "no options were configured: {params:#}"
        );
        engine.respond(&id, json!({"capabilities": {}})).await;
        engine.read_initialized().await;
        let (id, _params) = engine.expect_request("shutdown").await;
        engine.respond(&id, Value::Null).await;
        engine.next_message().await;
    })
    .await;
    result.expect("the handshake completes").shutdown().await;
    join(engine_task).await;
}

/// The outside-root engine answers its fixed escape URI verbatim; the
/// session relays it unchanged.
#[tokio::test]
async fn outside_root_engine_answers_its_escape_uri() {
    let (_workspace, mut session, engine_task) = started(|mut engine| async move {
        engine.handshake(full_capabilities()).await;
        let opened = engine.next_message().await;
        assert_eq!(opened["method"], json!("textDocument/didOpen"));
        let (id, _params) = engine.expect_request("textDocument/references").await;
        engine
            .respond(
                &id,
                json!([{ "uri": "file:///rift-elsewhere/out.rs", "range": zero_range() }]),
            )
            .await;
        let (id, _params) = engine.expect_request("shutdown").await;
        engine.respond(&id, Value::Null).await;
        engine.next_message().await;
    })
    .await;
    let target = path("lib.rs");
    session
        .open(&target, "rust", "pub fn beacon() {}\n".to_owned())
        .await
        .expect("didOpen is sent");
    let locations = session
        .references(
            &target,
            Position {
                line: 0,
                character: 7,
            },
        )
        .await
        .expect("request answers");
    assert_eq!(locations[0].uri.as_str(), "file:///rift-elsewhere/out.rs");
    session.shutdown().await;
    join(engine_task).await;
}

/// A transport session's `Debug` rendering names no process: `child_pid`
/// stays `None`, because `start_over_transport` never spawns one.
#[tokio::test]
async fn debug_of_a_transport_session_names_no_process() {
    let (_workspace, session, engine_task) = started(|mut engine| async move {
        engine.handshake(full_capabilities()).await;
        let (id, _params) = engine.expect_request("shutdown").await;
        engine.respond(&id, Value::Null).await;
        engine.next_message().await;
    })
    .await;
    let rendered = format!("{session:?}");
    assert!(
        rendered.contains("child_pid: None"),
        "a transport session names no process: {rendered}"
    );
    session.shutdown().await;
    join(engine_task).await;
}

// ---------------------------------------------------------------------
// Process lifecycle: exit, hang, and crash of a real minimal process.
//
// Each fixture in `process_lifecycle.rs` is a plain `sh -c` script; none of
// it speaks a scripted misbehavior grid, only exit, hang, or a fixed
// handshake answer.
// ---------------------------------------------------------------------

/// A launch naming `program`, otherwise identical to [`transport_launch`],
/// for the two tests that must fail before any process exists.
fn launch_naming(program: &str) -> EngineLaunch {
    EngineLaunch {
        program: program.to_owned(),
        arguments: Vec::new(),
        environment: BTreeMap::new(),
        initialization_options: None,
        startup_timeout: Duration::from_secs(5),
        request_timeout: Duration::from_secs(5),
        settle_delay: SETTLE_DELAY,
        stderr_capture_bytes: 4_096,
    }
}

#[tokio::test]
async fn silent_engine_is_killed_at_the_startup_timeout() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let mut silent = process_lifecycle::never_responds();
    silent.startup_timeout = Duration::from_millis(300);
    let started_at = Instant::now();
    let error = EngineSession::start(silent, workspace.path())
        .await
        .expect_err("the engine never answers");
    assert_eq!(error.slug(), errors::lsp::engine_timed_out::SLUG);
    let elapsed = started_at.elapsed();
    assert!(
        elapsed < Duration::from_secs(5),
        "the kill must not wait out the engine: {elapsed:?}"
    );
}

#[tokio::test]
async fn lingering_engine_is_killed_at_the_shutdown_timeout() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let session = EngineSession::start(process_lifecycle::answers_then_hangs(), workspace.path())
        .await
        .expect("the engine answers initialize and then hangs");
    let started_at = Instant::now();
    session.shutdown().await;
    let elapsed = started_at.elapsed();
    assert!(
        elapsed < Duration::from_secs(20),
        "the shutdown kill must not wait out the engine: {elapsed:?}"
    );
}

/// An engine that answers `shutdown` properly, unlike
/// [`lingering_engine_is_killed_at_the_shutdown_timeout`]'s engine, which
/// never does and so ends the session from the shutdown request's own
/// timeout. Answering `shutdown` keeps the session unended past that
/// point, so the wait on the still-running child overstays
/// `EngineSession::shutdown`'s own timeout and kills it there instead.
#[tokio::test]
async fn engine_that_answers_shutdown_but_never_exits_is_killed_after_the_wait() {
    let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
        .install()
        .expect("recorder");
    let workspace = tempfile::tempdir().expect("tempdir");
    let session = EngineSession::start(
        process_lifecycle::answers_shutdown_but_never_exits(),
        workspace.path(),
    )
    .await
    .expect("the engine answers initialize");
    let started_at = Instant::now();
    session.shutdown().await;
    let elapsed = started_at.elapsed();
    assert!(
        elapsed < Duration::from_secs(10),
        "the post-shutdown kill must not wait out the engine: {elapsed:?}"
    );
    drop(recorder);
    let records = drain.queued_records();
    let spawned = records
        .iter()
        .find(|record| record.message() == "engine child spawned")
        .expect("spawn is recorded");
    let fields: Value = serde_json::from_str(spawned.fields()).expect("record fields");
    let pid = &fields["pid"];
    for stream in ["stdin", "stdout", "stderr"] {
        assert_eq!(fields[stream], "piped");
    }
    let wait = records
        .iter()
        .find(|record| record.message() == "engine.child.wait")
        .expect("wait closes");
    let fields: Value = serde_json::from_str(wait.fields()).expect("record fields");
    assert_eq!(fields["pid"], *pid);
    assert_eq!(fields["error.type"], "timeout");
    let exited = records
        .iter()
        .find(|record| record.message() == "engine child exited")
        .expect("exit is recorded");
    let fields: Value = serde_json::from_str(exited.fields()).expect("record fields");
    assert_eq!(fields["pid"], *pid);
}

/// A spawned session's `Debug` rendering names its child's pid, and
/// `ended` flips from `false` to `true` once a error ends the session in
/// place.
#[tokio::test]
async fn debug_of_a_spawned_session_names_its_pid_and_flips_ended_after_an_error() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let mut hanging = process_lifecycle::answers_then_hangs();
    hanging.request_timeout = Duration::from_millis(300);
    let mut session = EngineSession::start(hanging, workspace.path())
        .await
        .expect("the engine answers initialize and then hangs");
    let before = format!("{session:?}");
    assert!(
        before.contains("child_pid: Some("),
        "a spawned session names its child's pid: {before}"
    );
    assert!(
        before.contains("ended: false"),
        "a session that has not ended reports so: {before}"
    );
    let document = path("src/lib.rs");
    let error = session
        .references(
            &document,
            Position {
                line: 0,
                character: 0,
            },
        )
        .await
        .expect_err("the hanging engine never answers the request");
    assert_eq!(error.slug(), errors::lsp::engine_timed_out::SLUG);
    let after = format!("{session:?}");
    assert!(
        after.contains("ended: true"),
        "the timed-out request ends the session in place: {after}"
    );
    session.shutdown().await;
}

#[tokio::test]
async fn engine_exit_mid_request_ends_the_session() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let mut session =
        EngineSession::start(process_lifecycle::answers_then_exits(), workspace.path())
            .await
            .expect("the engine answers initialize before it exits");
    let document = path("src/lib.rs");
    let error = session
        .references(
            &document,
            Position {
                line: 0,
                character: 0,
            },
        )
        .await
        .expect_err("the engine exits instead of answering");
    assert_eq!(error.slug(), errors::lsp::engine_connection_closed::SLUG);
    let ended = session
        .references(
            &document,
            Position {
                line: 0,
                character: 0,
            },
        )
        .await
        .expect_err("the session refuses after its engine ended");
    assert_eq!(ended.slug(), errors::lsp::engine_ended::SLUG);
    session.shutdown().await;
}

#[tokio::test]
async fn engine_death_between_operations_closes_the_connection() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let mut session =
        EngineSession::start(process_lifecycle::answers_then_exits(), workspace.path())
            .await
            .expect("the engine answers initialize before it exits");
    let document = path("src/lib.rs");
    let mut refusal = None;
    for _ in 0..1_000 {
        match session.open(&document, "rust", "probe".to_owned()).await {
            Ok(()) => {}
            Err(error) => {
                refusal = Some(error);
                break;
            }
        }
    }
    let error = refusal.expect("the dead engine's pipe refuses within the bound");
    assert_eq!(error.slug(), errors::lsp::engine_connection_closed::SLUG);
    session.shutdown().await;
}

#[tokio::test]
async fn missing_program_fails_the_launch_with_a_typed_error() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let error = EngineSession::start(
        launch_naming("rift-engine-that-does-not-exist"),
        workspace.path(),
    )
    .await
    .expect_err("the program cannot be found");
    assert_eq!(error.slug(), errors::lsp::engine_launch_failed::SLUG);
}

#[tokio::test]
async fn empty_and_absolute_programs_are_refused_before_spawning() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let refused = EngineSession::start(launch_naming(""), workspace.path())
        .await
        .expect_err("an empty program is refused");
    assert_eq!(refused.slug(), errors::lsp::engine_program_empty::SLUG);
    let refused = EngineSession::start(launch_naming("/usr/bin/rift-engine"), workspace.path())
        .await
        .expect_err("an absolute executable path is refused");
    assert_eq!(refused.slug(), errors::lsp::engine_program_absolute::SLUG);
    assert!(
        refused
            .context()
            .any(|(key, value)| key == "program" && value == "/usr/bin/rift-engine")
    );
}

#[tokio::test]
async fn notification_write_to_a_non_reading_engine_times_out() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let mut deaf = process_lifecycle::answers_then_hangs();
    deaf.request_timeout = Duration::from_millis(300);
    let mut session = EngineSession::start(deaf, workspace.path())
        .await
        .expect("the handshake completes before the engine goes deaf");
    let error = session
        .open(&path("src/lib.rs"), "rust", "x".repeat(1 << 20))
        .await
        .expect_err("the full pipe must not stall the session");
    assert_eq!(error.slug(), errors::lsp::engine_timed_out::SLUG);
    session.shutdown().await;
}

#[tokio::test]
async fn engine_inherits_the_server_environment() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let session = EngineSession::start(process_lifecycle::reports_environment(), workspace.path())
        .await
        .expect("the engine answers initialize");
    let stderr = session.shutdown().await;
    let home = std::env::var("HOME").expect("HOME is set in the test environment");
    assert!(
        stderr.text.contains(&format!("HOME={home}")),
        "the engine must see the inherited HOME: {}",
        stderr.text
    );
}

#[tokio::test]
async fn overlay_entries_win_over_the_inherited_environment() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let mut overlaid = process_lifecycle::reports_environment();
    overlaid
        .environment
        .insert("HOME".to_owned(), "/rift/overlay".to_owned());
    overlaid
        .environment
        .insert("RIFT_ENGINE_PROBE".to_owned(), "42".to_owned());
    let session = EngineSession::start(overlaid, workspace.path())
        .await
        .expect("the engine answers initialize");
    let stderr = session.shutdown().await;
    assert!(
        stderr.text.contains("HOME=/rift/overlay"),
        "{}",
        stderr.text
    );
    assert!(
        stderr.text.contains("RIFT_ENGINE_PROBE=42"),
        "{}",
        stderr.text
    );
}

#[tokio::test]
async fn workspace_root_without_a_name_still_initializes() {
    let session = EngineSession::start(process_lifecycle::answers_then_exits(), Path::new("/"))
        .await
        .expect("the filesystem root serves as a workspace root");
    session.shutdown().await;
}

const BAD_RUST_DECLARATION_TOKENS: [[u32; 5]; 19] = [
    [0, 3, 4, 1, 2],   // Overlap with the preceding declaration.
    [1, 0, 0, 1, 2],   // Empty declaration.
    [1, 0, 0, 2, 2],   // Empty string marked as a declaration.
    [5, 0, 0, 2, 0],   // Empty unmarked string on a nonempty line.
    [10, 0, 0, 2, 0],  // Empty string outside the source.
    [0, 5, 0, 2, 1],   // Macro string before the line end.
    [1, 0, 0, 2, 3],   // Macro string marked as a declaration.
    [0, 7, 0, 2, 8],   // Attribute string before the line end.
    [1, 0, 0, 2, 9],   // String with both attribute and macro modifiers.
    [1, 0, 0, 2, 12],  // Attribute string marked as a declaration.
    [1, 0, 0, 1, 8],   // Empty variable with the attribute modifier.
    [10, 0, 0, 2, 8],  // Attribute string outside the source.
    [1, 0, 0, 2, 256], // String with a modifier outside the legend.
    [5, 2, 0, 3, 16],  // Documentation comment before the line end.
    [5, 0, 0, 3, 0],   // Empty ordinary comment on a nonempty line.
    [6, 1, 0, 3, 16],  // Documentation comment past an empty line.
    [1, 0, 0, 3, 17],  // Comment marked as documentation and macro.
    [1, 0, 0, 3, 18],  // Documentation comment marked as a definition.
    [10, 0, 0, 3, 16], // Documentation comment outside the source.
];

async fn answer_rust_declaration_requests(mut engine: ScriptedEngine<DuplexStream>) {
    engine
        .handshake(json!({
            "semanticTokensProvider": {
                "full": true,
                "legend": {
                    "tokenTypes": ["parameter", "variable", "string", "comment", "function", "const", "method", "static"],
                    "tokenModifiers": ["macro", "definition", "declaration", "attribute", "documentation", "constant", "associated", "trait"]
                }
            }
        }))
        .await;
    assert_eq!(
        engine.next_message().await["method"],
        "textDocument/didOpen"
    );
    let (id, params) = engine
        .expect_request("textDocument/semanticTokens/full")
        .await;
    assert!(
        params["textDocument"]["uri"]
            .as_str()
            .unwrap_or_default()
            .ends_with("/lib.rs")
    );
    let tokens = [
        [0, 4, 5, 0, 4],
        [0, 6, 4, 4, 5],
        [0, 4, 0, 2, 1],
        [1, 0, 0, 2, 0],
        [1, 0, 0, 2, 1],
        [1, 0, 0, 2, 8],
        [1, 1, 4, 2, 8],
        [0, 4, 0, 2, 8],
        [1, 1, 5, 1, 2],
        [0, 6, 5, 0, 5],
        [1, 0, 0, 3, 0],
        [1, 0, 0, 3, 16],
        [1, 1, 6, 3, 16],
        [0, 6, 0, 3, 16],
        [1, 1, 5, 1, 2],
        [1, 0, 3, 5, 37],
        [0, 4, 5, 5, 101],
        [0, 6, 3, 5, 36],
        [0, 4, 3, 5, 5],
        [0, 4, 3, 5, 45],
        [0, 4, 3, 5, 33],
        [1, 0, 5, 6, 197],
        [0, 6, 8, 6, 69],
        [0, 9, 6, 6, 133],
        [0, 7, 5, 6, 196],
        [0, 6, 4, 6, 193],
        [1, 0, 4, 7, 5],
    ];
    engine.respond(&id, json!({"data": tokens.concat()})).await;
    for bad_token in BAD_RUST_DECLARATION_TOKENS {
        let (id, _) = engine
            .expect_request("textDocument/semanticTokens/full")
            .await;
        let data = [0, 4, 5, 0, 4]
            .into_iter()
            .chain(bad_token)
            .collect::<Vec<_>>();
        engine.respond(&id, json!({"data": data})).await;
    }
    assert_eq!(
        engine.next_message().await["method"],
        "textDocument/didClose"
    );
    let (id, _) = engine.expect_request("shutdown").await;
    engine.respond(&id, Value::Null).await;
    engine.expect_request("exit").await;
}

#[tokio::test]
async fn rust_declarations_require_the_open_version_and_decode_the_negotiated_legend() {
    const SOURCE: &str = concat!(
        "é🪿 alpha beta\r\n\r\n\r\n\r\n hold\r\n gamma delta",
        "\r\n\r\n\r\n fenced\r\n after\r\nTOP FIELD RAW NOT TAG USE",
        "\r\ntrait inherent orphan plain used\r\nword",
    );
    let (_workspace, mut session, task) = started(answer_rust_declaration_requests).await;

    let file = path("lib.rs");
    assert_eq!(
        session
            .rust_declarations(&file, session.document_version(), SOURCE)
            .await
            .expect("unopened fallback"),
        None
    );
    session
        .open(&file, "rust", SOURCE.to_owned())
        .await
        .expect("open exact source");
    assert_eq!(
        session
            .rust_declarations(&file, session.document_version() - 1, SOURCE)
            .await
            .expect("stale version fallback"),
        None
    );
    let observations = session
        .rust_declarations(&file, session.document_version(), SOURCE)
        .await
        .expect("answered")
        .expect("valid full answer");
    assert_eq!(observations.path(), &file);
    assert_eq!(observations.version(), session.document_version());
    let bindings = observations
        .tokens()
        .iter()
        .map(|token| {
            let start = usize::try_from(token.range.start()).expect("start");
            let end = usize::try_from(token.range.end()).expect("end");
            (&SOURCE[start..end], token.kind)
        })
        .collect::<Vec<_>>();
    assert_eq!(
        bindings,
        [
            ("alpha", rift_lsp::RustDeclarationKind::Parameter),
            ("gamma", rift_lsp::RustDeclarationKind::Local),
            ("after", rift_lsp::RustDeclarationKind::Local),
        ]
    );
    let macro_bindings = observations
        .macro_tokens()
        .iter()
        .map(|token| {
            let start = usize::try_from(token.range.start()).expect("start");
            let end = usize::try_from(token.range.end()).expect("end");
            (&SOURCE[start..end], token.kind)
        })
        .collect::<Vec<_>>();
    let expected = [("beta", Function), ("delta", Parameter), ("word", Static)];
    assert_eq!(macro_bindings, expected);
    let constants = observations
        .macro_constants()
        .iter()
        .map(|token| {
            let start = usize::try_from(token.range.start()).expect("start");
            let end = usize::try_from(token.range.end()).expect("end");
            (&SOURCE[start..end], token.associated)
        })
        .collect::<Vec<_>>();
    assert_eq!(constants, [("TOP", false), ("FIELD", true)]);
    let methods = observations.macro_trait_methods();
    assert_eq!(methods.len(), 1);
    let start = usize::try_from(methods[0].start()).expect("start");
    let end = usize::try_from(methods[0].end()).expect("end");
    assert_eq!(&SOURCE[start..end], "trait");
    for _ in BAD_RUST_DECLARATION_TOKENS {
        assert_eq!(
            session
                .rust_declarations(&file, session.document_version(), SOURCE)
                .await
                .expect("malformed token fallback"),
            None
        );
    }
    session.close(&file).await.expect("close");
    assert_eq!(
        session
            .rust_declarations(&file, session.document_version(), SOURCE)
            .await
            .expect("closed fallback"),
        None
    );
    session.shutdown().await;
    join(task).await;
}

#[tokio::test]
async fn rust_declarations_skip_an_engine_without_full_tokens() {
    let (_workspace, mut session, task) = started(|mut engine| async move {
        engine.handshake(json!({
            "semanticTokensProvider": {
                "range": true,
                "legend": { "tokenTypes": ["variable"], "tokenModifiers": ["macro", "declaration"] }
            }
        })).await;
        assert_eq!(
            engine.next_message().await["method"],
            "textDocument/didOpen"
        );
        let (id, _) = engine.expect_request("shutdown").await;
        engine.respond(&id, Value::Null).await;
        engine.expect_request("exit").await;
    })
    .await;
    let file = path("lib.rs");
    session
        .open(&file, "rust", "let value = 1;".to_owned())
        .await
        .expect("open");
    assert_eq!(
        session
            .rust_declarations(&file, session.document_version(), "let value = 1;")
            .await
            .expect("unsupported fallback"),
        None
    );
    session.shutdown().await;
    join(task).await;
}

#[tokio::test]
async fn rust_macro_expansions_require_the_open_version() {
    let (_workspace, mut session, task) = started(|mut engine| async move {
        engine.handshake(full_capabilities()).await;
        assert_eq!(
            engine.next_message().await["method"],
            "textDocument/didOpen"
        );
        let (id, _) = engine.expect_request("rust-analyzer/expandMacro").await;
        engine
            .respond(&id, json!({"name":"choose", "expansion":"fn chosen() {}"}))
            .await;
        assert_eq!(
            engine.next_message().await["method"],
            "textDocument/didClose"
        );
        let (id, _) = engine.expect_request("shutdown").await;
        engine.respond(&id, Value::Null).await;
        engine.expect_request("exit").await;
    })
    .await;
    let file = path("lib.rs");
    let positions = [Position {
        line: 0,
        character: 0,
    }];
    assert!(
        session
            .rust_macro_expansions(&file, 0, &positions)
            .await
            .expect("unopened")
            .is_none()
    );
    session
        .open(&file, "rust", "choose!();".to_owned())
        .await
        .expect("open");
    let version = session.document_version();
    assert!(
        session
            .rust_macro_expansions(&file, version - 1, &positions)
            .await
            .expect("stale")
            .is_none()
    );
    let answers = session
        .rust_macro_expansions(&file, version, &positions)
        .await
        .expect("request")
        .expect("current version");
    assert_eq!(answers.len(), 1);
    assert_eq!(
        answers[0].as_ref().expect("expansion").expansion,
        "fn chosen() {}"
    );
    session.close(&file).await.expect("close");
    assert!(
        session
            .rust_macro_expansions(&file, version, &positions)
            .await
            .expect("closed")
            .is_none()
    );
    session.shutdown().await;
    join(task).await;
}
