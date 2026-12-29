//! Hand-authored wire models for the Rift MCP surface.
//!
//! The Rust models in [`read`] are the single source of truth for what the
//! Rift MCP server accepts and returns. The server derives its request and
//! response schemas from these types, and the same derivation is exported
//! into the docs, so the served surface and the documented surface cannot
//! drift apart.

pub mod address_list;
pub mod canonical;
pub mod change;
mod retained_size;
pub use retained_size::{
    btree_material_bytes, retained_arc_material, retained_arc_slice_material, retained_bytes,
    retained_map_material, retained_sequence_material, retained_value_material,
    retained_vector_material,
};
pub mod configuration;
pub mod context;
pub mod dependencies;
pub mod diagnostic;
pub mod documentation;
pub mod edge_read;
pub mod error;
pub mod feedback;
pub mod file_identity;
pub mod identity;
pub mod index;
pub mod language;
pub mod lock;
pub mod map;
pub mod mcp_edges;
pub mod mcp_flows;
mod mcp_projection;
pub mod mcp_sources;
pub mod mcp_symbol;
pub mod message;
pub mod occurrence;
pub mod producer;
pub mod query;
pub mod read;
pub mod retry;
pub mod revision;
pub mod schema;
pub mod search;
pub mod search_read;
pub mod source;
pub mod source_bytes;
pub mod source_read;
pub mod symbol_read;

mod edge_projection;
mod stored_edge;
