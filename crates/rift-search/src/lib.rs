//! Lexical search for Rift.
//!
//! The search tier answers a query through the full-text ranking over the
//! index database, and the graph queries the `sparql` module evaluates.

pub mod flow;
mod index;
pub mod sparql;

pub use index::{SearchIndex, StoreRanking};
pub use rift_index::RevisionScoped;

/// Compile-time marker for search-layer ownership.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchLayer;
