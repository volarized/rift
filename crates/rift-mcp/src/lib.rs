//! Model Context Protocol transport boundary.

mod blocking;
mod checkout_watch;
mod collection_gate;
mod memory;
/// Test holds on collection turns, for suites that serve a repository in their own process.
#[cfg(any(test, feature = "fixtures"))]
pub use collection_gate::test_hold;
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the proxy routes each call by its worktree; reads take the commit, package and profile once the tools take the context"
    )
)]
mod context;
#[cfg(test)]
mod context_selection;
mod election;
mod failure;
mod feedback;
pub use failure::{wire_code_for_error, wire_code_for_slug};
mod global;
mod history;
mod http;
mod identity;
mod index_compact;
pub mod index_management;
mod index_prune;
mod index_sync;
pub mod logs;
mod metrics;
mod output;
mod parameters;
mod peers;
mod proxy;
pub mod repository;
mod repository_http;
mod resource;
pub mod schema;
mod served_jobs;
mod server;
mod server_settings;
pub mod skill;
mod skills;
mod spawn;
mod storage;
mod stored_answers;
pub mod telemetry;
mod transport;
mod validation;
mod worktree_activity;
mod worktree_indexing;

pub use election::{
    ElectedServer, ElectionGuard, ElectionRecord, RegisteredServer, SERVER_ELECTION_FILE_NAME,
    ServerPresence, StaleReason, StopMark, claim, claim_foreground, claim_with_owner,
    clear_stop_mark, document_path, election_claim_blocked, election_record, mark_stop, probe,
    probe_registered_server, probe_state_directory, probe_with_owner, read_server_registration,
    read_serving, serve_elected, serve_elected_with_storage, serve_elected_with_storage_for_owner,
    serve_repository_elected, stop_marked, validate_workspace_lock,
};
pub use failure::{McpErrorExt, McpErrorFailExt, McpFailure};
pub use http::WorkspaceRefusal;
pub use http::{
    DeferredDatabaseShutdown, HttpServer, STOP_REQUEST_TIMEOUT, StopRequestFailure, TokenCheck,
    request_status, request_stop, serve_http, stop_stage,
};
pub use identity::{BuildCheckout, product_identity_of};
pub use index_compact::{read_index_compact, request_index_compact};
pub use index_prune::{PruneStatus, read_index_prune, request_index_prune, request_project_prune};
pub use index_sync::{read_index_sync, request_index_sync};
pub use logs::logs_configuration;
pub use output::OutputPolicy;
pub use proxy::{forward_budget, serve_proxy};
pub use repository_http::ServerRestart;
pub use served_jobs::JobRequestFailure;
pub use server::RiftMcp;
pub use spawn::{
    ExitedServer, PRESENCE_POLL_INTERVAL, SERVER_STDERR_FILE_NAME, START_POLL_ATTEMPT_COUNT,
    START_SPAWN_COUNT_MAX, START_WAIT_MAX, SpawnPollOutcome, SpawnedServer, StartExit, StartSpawns,
    StartedServer, StartupFailure, spawn_detached_server, spawn_detached_server_with_owner,
    spawn_replacement_server, stderr_file_path,
};
pub use storage::request_storage_refusal;
pub use storage::{WorkspaceStorage, workspace_state_directory};

/// Compile-time marker for MCP-layer ownership.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct McpLayer;

#[cfg(test)]
use rift_server::serve_python_engine;
#[cfg(test)]
#[path = "../../rift-server/tests/internal_python_engine.rs"]
mod internal_python_engine;
