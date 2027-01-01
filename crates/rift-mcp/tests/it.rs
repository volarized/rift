//! Every integration test of this crate, as one executable: one link, and each shared
//! helper module compiled once. A test file is a module here; a file missing from this list
//! is not compiled.

mod additional_languages;
mod body_matches;
mod configuration_admission;
mod documentation_selection;
mod edge_query;
mod embedded_python;
mod engine_facts;
mod error_contract;
mod flow_search;
mod global_routing;
mod history_store;
mod http_serve;
mod index_bounds;
mod map_resource;
mod search_change;
mod search_traversal;
mod skills_extension;
mod source_exclusion;
mod sources_tool;
mod surface_validation;
#[cfg(not(windows))]
mod worktree_indexing;

mod announced_work;
mod fake_engine;
mod global_api;
mod hermetic_search;
#[path = "../../rift-lsp/tests/live_engine_gate.rs"]
mod live_engine_gate;
#[path = "python_runtime/environment.rs"]
mod python_runtime_environment;
mod serving_port;
#[cfg(unix)]
#[path = "../../rift-lsp/tests/typescript_install.rs"]
mod typescript_install;
mod workspace_client;
mod worktree_overlay;

#[cfg(test)]
use rift_server::serve_python_engine;
#[cfg(test)]
#[path = "../../rift-server/tests/internal_python_engine.rs"]
mod internal_python_engine;
