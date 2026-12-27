//! Every integration test of this crate, as one executable: one link, and each shared
//! helper module compiled once. A test file is a module here; a file missing from this list
//! is not compiled.

mod config_cli;
mod configure_cli;
mod end_to_end;
mod index_cli;
mod logs_cli;
mod mcp_proxy;
mod mcp_stdio_wire;
mod output_cli;
mod server_cli;
mod update_cli;

mod engine_fixture;
#[path = "../../rift-mcp/tests/global_api.rs"]
#[allow(
    dead_code,
    reason = "the shared surface fixture uses a subset of the global API"
)]
mod global_api;
mod harness;
#[path = "../../rift-mcp/tests/hermetic_search.rs"]
mod hermetic_search;
mod live_engine_gate;
mod rust_engine;
#[path = "../../rift-mcp/tests/serving_port.rs"]
mod serving_port;
mod test_case;
#[path = "../../rift-mcp/tests/workspace_client.rs"]
#[allow(
    dead_code,
    reason = "shared fixture helpers serve several integration suites"
)]
mod workspace_client;
