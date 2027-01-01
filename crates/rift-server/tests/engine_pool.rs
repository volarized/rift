//! Integration tests: the engine pool against real minimal processes.
//!
//! Every engine table in `process_lifecycle.rs` resolves a plain `sh -c`
//! script: spawn-once, reuse, restart, and shutdown are each proven by a
//! canned sequence of framed answers, never by a scripted engine binary
//! that speaks a misbehavior grid. A scenario needing an engine to decide,
//! from its own protocol state, whether an answer is settled - the
//! provisional-answer absorption and the empty-answer resend policy - has
//! no such fixture here: it needs an engine that can be asked an unbounded
//! number of times and answer differently once it has "settled," which a
//! fixed canned sequence cannot express, and no real language engine can
//! be told to behave that way on command. That coverage is not this
//! suite's to add; it lands wherever the absorption policy itself is
//! reworked next.

#![cfg(unix)]

use std::path::Path;
use std::sync::Arc;

use lsp_types::Position;
use process_lifecycle::{
    absent_program, absolute_program, answers, answers_initialize_then_exits,
    answers_initialize_then_hangs, dies_once_then_answers, gated_then_answers, null_response,
    ok_response, refused_response, retrying,
};
use rift_core::ProjectPath;
use rift_error::{RiftError, errors};
use rift_lsp::session::EngineSession;
use rift_protocol::configuration::{Duration, LspConfiguration};
use rift_protocol::map::LspState;
use rift_protocol::read::Language;
use rift_protocol::retry::RestartPolicy;
use rift_server::{EnginePool, LspProcessKey};

#[path = "process_lifecycle.rs"]
mod process_lifecycle;

type ProcessTables = (
    std::collections::BTreeMap<LspProcessKey, LspConfiguration>,
    std::collections::BTreeMap<String, LspProcessKey>,
);

/// The accepted process definitions and language bindings `entries` name.
fn tables_of(entries: Vec<(&str, process_lifecycle::ProcessFixture)>) -> ProcessTables {
    let mut definitions = std::collections::BTreeMap::new();
    let mut bindings = std::collections::BTreeMap::new();
    for (name, fixture) in entries {
        let key = LspProcessKey::named(name);
        definitions.insert(key.clone(), fixture.configuration);
        for language in fixture.languages {
            bindings.insert(language, key.clone());
        }
    }
    (definitions, bindings)
}

fn pool_of(
    workspace: &Path,
    entries: Vec<(&str, process_lifecycle::ProcessFixture)>,
) -> EnginePool {
    let (definitions, bindings) = tables_of(entries);
    EnginePool::new(workspace, definitions, bindings)
}

fn language(name: &str) -> Language {
    Language {
        name: name.to_owned(),
        dialect: None,
    }
}

fn read_deadline() -> tokio::time::Instant {
    tokio::time::Instant::now() + std::time::Duration::from_secs(30)
}

fn document() -> ProjectPath {
    ProjectPath::new("src/lib.rs").expect("fixture path is valid")
}

fn start_position() -> Position {
    Position {
        line: 0,
        character: 3,
    }
}

/// One reference request through the pool for `name`. Opening the document
/// first gives a restarted engine the source the request addresses.
async fn references_through(pool: &EnginePool, name: &str) -> Result<(), RiftError> {
    let slot = pool
        .engine_for(&language(name))
        .expect("the language is served");
    let target = document();
    slot.request(
        move |session: &mut EngineSession| {
            let target = target.clone();
            Box::pin(async move {
                session
                    .open(&target, "rust", "fn beacon() {}\n".to_owned())
                    .await?;
                session
                    .references(&target, start_position())
                    .await
                    .map(|_locations| ())
            })
        },
        read_deadline(),
    )
    .await
}

#[tokio::test]
async fn first_request_spawns_and_later_requests_reuse_one_session() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let responses = vec![ok_response(1), ok_response(2)];
    let pool = pool_of(
        workspace.path(),
        vec![("fake", answers(&responses, &["rust", "python"]))],
    );
    references_through(&pool, "rust")
        .await
        .expect("the first request serves");
    references_through(&pool, "python")
        .await
        .expect("a second language served by the same engine reuses it");
    pool.shutdown().await;
}

#[tokio::test]
async fn dead_engine_is_restarted_within_the_budget_and_a_death_past_it_surfaces() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let mut dies = answers_initialize_then_exits(&["rust"]);
    dies.restart = RestartPolicy {
        attempts: 1,
        ..RestartPolicy::default()
    };
    let pool = pool_of(workspace.path(), vec![("fake", dies)]);
    let error = references_through(&pool, "rust")
        .await
        .expect_err("the engine dies on both attempts");
    assert_eq!(error.slug(), errors::lsp::engine_connection_closed::SLUG);
    assert!(
        error
            .context()
            .any(|(key, value)| { key == "method" && value == "textDocument/references" })
    );
    pool.shutdown().await;
}

/// A budget spent inside its window refuses the next request's start.
#[tokio::test]
async fn restart_budget_spent_inside_the_window_refuses_the_next_start() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let mut dies = answers_initialize_then_exits(&["rust"]);
    dies.restart = RestartPolicy {
        attempts: 1,
        ..RestartPolicy::default()
    };
    let pool = pool_of(workspace.path(), vec![("fake", dies)]);
    references_through(&pool, "rust")
        .await
        .expect_err("the engine dies on both attempts");
    let refused = references_through(&pool, "rust")
        .await
        .expect_err("the spent budget refuses another start");
    assert_eq!(refused.slug(), errors::lsp::engine_ended::SLUG);
    pool.shutdown().await;
}

/// An engine that stopped answering is restarted, not merely reported.
#[tokio::test]
async fn engine_that_stopped_answering_is_restarted_within_the_budget() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let mut deaf = answers_initialize_then_hangs(&["rust"]);
    deaf.timeouts.request = Duration::from_millis(1_000);
    deaf.restart = RestartPolicy {
        attempts: 1,
        ..RestartPolicy::default()
    };
    let pool = pool_of(workspace.path(), vec![("fake", deaf)]);
    let error = references_through(&pool, "rust")
        .await
        .expect_err("neither engine answers");
    assert_eq!(error.slug(), errors::lsp::engine_timed_out::SLUG);
    assert!(
        error
            .context()
            .any(|(key, value)| { key == "method" && value == "textDocument/references" })
    );
    assert!(
        error
            .context()
            .any(|(key, value)| { key == "timeout_ms" && value == "1000" })
    );
    pool.shutdown().await;
}

/// A start that never succeeds spends the budget like any other restart.
#[tokio::test]
async fn failed_starts_spend_the_restart_budget() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let mut absent = absent_program(&["rust"]);
    absent.restart = RestartPolicy {
        attempts: 1,
        ..RestartPolicy::default()
    };
    let pool = pool_of(workspace.path(), vec![("fake", absent)]);
    let error = references_through(&pool, "rust")
        .await
        .expect_err("the program cannot be started");
    assert_eq!(error.slug(), errors::lsp::engine_launch_failed::SLUG);
    assert!(std::error::Error::source(&error).is_some());
    let cause = std::error::Error::source(&error)
        .expect("spawn error")
        .to_string();
    for detail in [
        "rift_absent_engine",
        cause.as_str(),
        "[lsp.fake]",
        "rift.toml",
    ] {
        assert!(error.to_string().contains(detail), "{error}");
    }
    let refused = references_through(&pool, "rust")
        .await
        .expect_err("the spent budget refuses another start");
    assert_eq!(refused.slug(), errors::lsp::engine_launch_failed::SLUG);
    assert_eq!(refused.to_string(), error.to_string());
    assert_eq!(rift_error::causes(&refused), rift_error::causes(&error));
}

/// A restart that left the window stops counting against the budget.
#[tokio::test(start_paused = true)]
async fn restart_budget_frees_once_its_window_passes() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let mut absent = absent_program(&["rust"]);
    absent.restart = RestartPolicy {
        attempts: 1,
        window: Duration::from_millis(1_000),
    };
    let pool = pool_of(workspace.path(), vec![("fake", absent)]);
    let failed = references_through(&pool, "rust")
        .await
        .expect_err("the program cannot be started");
    assert_eq!(failed.slug(), errors::lsp::engine_launch_failed::SLUG);
    assert!(std::error::Error::source(&failed).is_some());
    let refused = references_through(&pool, "rust")
        .await
        .expect_err("the spent budget refuses another start");
    assert_eq!(refused.slug(), errors::lsp::engine_launch_failed::SLUG);
    assert_eq!(refused.to_string(), failed.to_string());
    assert_eq!(rift_error::causes(&refused), rift_error::causes(&failed));
    tokio::time::advance(std::time::Duration::from_secs(1)).await;
    let freed = references_through(&pool, "rust")
        .await
        .expect_err("the program still cannot be started");
    assert_eq!(freed.slug(), errors::lsp::engine_launch_failed::SLUG);
    assert!(std::error::Error::source(&freed).is_some());
}

/// A configuration fault surfaces at once instead of restarting.
#[tokio::test]
async fn a_configuration_fault_surfaces_without_restarting() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let mut absolute = absolute_program(&["rust"]);
    absolute.restart = RestartPolicy {
        attempts: 1,
        ..RestartPolicy::default()
    };
    let pool = pool_of(workspace.path(), vec![("fake", absolute)]);
    for _ in 0..2 {
        let error = references_through(&pool, "rust")
            .await
            .expect_err("the program is refused");
        assert_eq!(error.slug(), errors::lsp::engine_program_absolute::SLUG);
        assert!(
            error
                .context()
                .any(|(key, value)| { key == "program" && value == "/usr/bin/rift_absent_engine" })
        );
    }
}

/// One slot's held lock never stalls another engine.
///
/// The gated engine parks inside its start, holding its slot's lock for
/// the whole test; the second engine serves anyway, and the first
/// completes once its gate opens.
#[tokio::test]
async fn a_request_held_in_one_slot_leaves_other_engines_serving() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let gate = workspace.path().join("start.gate");
    let made = std::process::Command::new("mkfifo")
        .arg(&gate)
        .status()
        .expect("mkfifo runs");
    assert!(made.success(), "mkfifo must create the gate");
    let gated = gated_then_answers(&gate, &[ok_response(1)], &["rust"]);
    let free = answers(&[ok_response(1)], &["python"]);
    let pool = Arc::new(pool_of(
        workspace.path(),
        vec![("gated", gated), ("free", free)],
    ));
    let (issued_sender, mut issued) = tokio::sync::mpsc::channel::<()>(1);
    let held = tokio::spawn({
        let pool = Arc::clone(&pool);
        async move {
            issued_sender.send(()).await.expect("the test listens");
            references_through(&pool, "rust").await
        }
    });
    issued.recv().await.expect("the held request was issued");
    references_through(&pool, "python")
        .await
        .expect("the second engine serves while the first slot is held");
    let idle = LspProcessKey::named("free");
    assert_ne!(pool.state_for_key(&idle), Some(LspState::Stopped));
    pool.shutdown_idle().await;
    assert_eq!(pool.state_for_key(&idle), Some(LspState::Stopped));
    references_through(&pool, "python")
        .await
        .expect("a new request reopens the idle engine");
    tokio::task::spawn_blocking(move || std::fs::write(&gate, b"go\n"))
        .await
        .expect("the gate writer joins")
        .expect("the gate opens");
    held.await
        .expect("the held task joins")
        .expect("the released request serves");
    pool.shutdown().await;
}

#[tokio::test]
async fn refusal_leaves_the_engine_serving_without_a_restart() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let responses = vec![
        refused_response(1, -32602, "position is outside the document"),
        refused_response(2, -32602, "position is outside the document"),
        null_response(3),
        null_response(4),
    ];
    let pool = pool_of(
        workspace.path(),
        vec![("fake", retrying(answers(&responses, &["rust"]), 2))],
    );
    let refusal = references_through(&pool, "rust")
        .await
        .expect_err("the engine refuses the position");
    assert_eq!(refusal.slug(), errors::lsp::engine_refused_terminal::SLUG);
    assert!(
        refusal
            .context()
            .any(|(key, value)| { key == "method" && value == "textDocument/references" })
    );
    assert!(
        refusal
            .context()
            .any(|(key, value)| { key == "code" && value == "-32602" })
    );
    assert!(
        refusal.context().any(|(key, value)| {
            key == "message" && value == "position is outside the document"
        })
    );
    let slot = pool
        .engine_for(&language("rust"))
        .expect("the language is served");
    let target = document();
    slot.request(
        move |session: &mut EngineSession| {
            let target = target.clone();
            Box::pin(async move {
                session
                    .references(&target, start_position())
                    .await
                    .map(|_verdict| ())
            })
        },
        read_deadline(),
    )
    .await
    .expect("the refusal left the engine serving");
    pool.shutdown().await;
}

#[tokio::test]
async fn shutdown_walks_every_running_engine() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let pool = pool_of(
        workspace.path(),
        vec![
            ("a", answers(&[ok_response(1)], &["rust"])),
            ("b", answers(&[ok_response(1)], &["python"])),
        ],
    );
    references_through(&pool, "rust")
        .await
        .expect("the first engine serves");
    references_through(&pool, "python")
        .await
        .expect("the second engine serves");
    let started_at = std::time::Instant::now();
    pool.shutdown().await;
    assert!(
        started_at.elapsed() < std::time::Duration::from_secs(10),
        "shutdown must walk every running engine without stalling on any one"
    );
}

#[tokio::test]
async fn unserved_language_answers_no_engine() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let pool = pool_of(
        workspace.path(),
        vec![("fake", answers(&[ok_response(1)], &["rust"]))],
    );
    assert!(pool.engine_for(&language("go")).is_none());
    pool.shutdown().await;
}

/// Two requests race on an empty slot; the spawn is gated by a FIFO the
/// test controls, so both requests are provably in flight before any
/// engine finishes initializing. Both racers target the same language, so
/// the one spawned engine answers both requests it is asked for in order.
#[tokio::test]
async fn concurrent_requests_on_an_empty_slot_spawn_one_engine() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let gate = workspace.path().join("start.gate");
    let made = std::process::Command::new("mkfifo")
        .arg(&gate)
        .status()
        .expect("mkfifo runs");
    assert!(made.success(), "mkfifo must create the gate");
    let gated = gated_then_answers(&gate, &[ok_response(1), ok_response(2)], &["rust"]);
    let pool = Arc::new(pool_of(workspace.path(), vec![("fake", gated)]));
    let (issued_sender, mut issued) = tokio::sync::mpsc::channel::<()>(2);
    let mut racers = Vec::new();
    for _ in 0..2 {
        let pool = Arc::clone(&pool);
        let issued_sender = issued_sender.clone();
        racers.push(tokio::spawn(async move {
            issued_sender.send(()).await.expect("the test listens");
            references_through(&pool, "rust").await
        }));
    }
    for _ in 0..2 {
        issued.recv().await.expect("both requests were issued");
    }
    // Both requests are in flight and the spawned engine is parked on the
    // gate; opening and closing the write end releases it.
    tokio::task::spawn_blocking(move || std::fs::write(&gate, b"go\n"))
        .await
        .expect("the gate writer joins")
        .expect("the gate opens");
    for racer in racers {
        racer
            .await
            .expect("the request task joins")
            .expect("the request serves");
    }
    pool.shutdown().await;
}

/// A refusal the engine invites again is absorbed: the resend answers, and
/// the caller never learns the first attempt happened.
#[tokio::test]
async fn a_retryable_refusal_is_absorbed_and_the_resend_answers() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let responses = vec![
        refused_response(1, -32802, "server cancelled the request"),
        ok_response(2),
    ];
    let pool = pool_of(
        workspace.path(),
        vec![("fake", retrying(answers(&responses, &["rust"]), 3))],
    );
    references_through(&pool, "rust")
        .await
        .expect("the resend answers");
    pool.shutdown().await;
}

/// A refusal can precede the engine's settled verdict. The slot retries it
/// under the same bound as an empty answer and returns the latest engine
/// words when every attempt refuses.
#[tokio::test]
async fn a_verdict_refusal_retries_and_returns_the_latest_engine_words() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let responses = vec![
        refused_response(1, -32602, "engine is still loading"),
        refused_response(2, -32602, "position is outside the document"),
    ];
    let pool = pool_of(
        workspace.path(),
        vec![("fake", retrying(answers(&responses, &["rust"]), 2))],
    );
    let error = references_through(&pool, "rust")
        .await
        .expect_err("the engine refuses the position");
    assert_eq!(error.slug(), errors::lsp::engine_refused_terminal::SLUG);
    assert!(
        error
            .context()
            .any(|(key, value)| { key == "method" && value == "textDocument/references" })
    );
    assert!(
        error
            .context()
            .any(|(key, value)| key == "code" && value == "-32602")
    );
    assert!(
        error.context().any(|(key, value)| {
            key == "message" && value == "position is outside the document"
        })
    );
    pool.shutdown().await;
}

/// An engine that dies mid-request is replaced inside its restart budget
/// and the operation runs on the replacement, so the caller sees the
/// answer and never the death.
#[tokio::test]
async fn an_engine_that_dies_mid_request_is_replaced_before_the_caller_sees_it() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let marker = workspace.path().join("restarted.marker");
    let mut dies_once = dies_once_then_answers(&marker, &[ok_response(1)], &["rust"]);
    dies_once.restart = RestartPolicy {
        attempts: 1,
        ..RestartPolicy::default()
    };
    let pool = pool_of(workspace.path(), vec![("fake", dies_once)]);
    references_through(&pool, "rust")
        .await
        .expect("the replacement answers the same operation");
    pool.shutdown().await;
}

/// A replacement pool that reuses one slot leaves that engine running, and
/// the slot it does not reuse is ended and reports `stopped`.
#[tokio::test]
async fn shutdown_replaced_by_ends_only_the_engines_the_replacement_drops() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let (definitions, bindings) = tables_of(vec![
        (
            "kept",
            answers(&[ok_response(1), ok_response(2)], &["rust"]),
        ),
        ("dropped", answers(&[ok_response(1)], &["python"])),
    ]);
    let pool = EnginePool::new(workspace.path(), definitions.clone(), bindings.clone());
    references_through(&pool, "rust")
        .await
        .expect("the reused engine serves");
    references_through(&pool, "python")
        .await
        .expect("the dropped engine serves");

    let dropped = LspProcessKey::named("dropped");
    let mut retimed = definitions;
    retimed
        .get_mut(&dropped)
        .expect("the dropped definition")
        .timeouts
        .request = Duration::from_millis(5_000);
    let replacement = pool.reconfigure(workspace.path(), retimed, bindings);
    pool.shutdown_replaced_by(&replacement).await;

    assert_eq!(
        pool.state_for_key(&dropped),
        Some(LspState::Stopped),
        "an engine the replacement does not share is ended"
    );
    assert_ne!(
        pool.state_for_key(&LspProcessKey::named("kept")),
        Some(LspState::Stopped),
        "a shared slot is one allocation, so ending it would end the replacement's engine too"
    );
    references_through(&replacement, "rust")
        .await
        .expect("the shared engine keeps serving through the replacement pool");
    replacement.shutdown().await;
}

/// A server that spawns but refuses initialize has no session to answer any method.
/// Its refusal stays with that server when another process in the pool fails too.
#[tokio::test]
async fn each_server_keeps_its_own_start_failure() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let mut broken = answers(&[], &["rust"]);
    let refusal = refused_response(0, -32603, "toolchain unavailable");
    broken.command = Some(
        rift_protocol::configuration::CommandInput::ProgramAndArguments(vec![
            "sh".to_owned(),
            "-c".to_owned(),
            format!("printf '%s' '{refusal}'; sleep 0.2"),
        ]),
    );
    broken.restart.attempts = 0;
    let mut absent = absent_program(&["python"]);
    absent.restart.attempts = 0;
    let pool = pool_of(
        workspace.path(),
        vec![("first", broken), ("second", absent)],
    );
    for _ in 0..2 {
        let rust = references_through(&pool, "rust")
            .await
            .expect_err("initialize refused");
        assert_eq!(rust.slug(), errors::lsp::engine_launch_failed::SLUG);
        for detail in [
            "server sh",
            "initialize",
            "toolchain unavailable",
            "[lsp.first]",
        ] {
            assert!(rust.to_string().contains(detail), "{rust}");
        }
        let python = references_through(&pool, "python")
            .await
            .expect_err("missing program");
        assert!(python.to_string().contains("[lsp.second]"), "{python}");
        assert!(
            python.to_string().contains("rift_absent_engine"),
            "{python}"
        );
    }
    pool.shutdown().await;
}
