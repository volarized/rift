//! Every integration test of this crate, as one executable: one link, and each shared
//! helper module compiled once. A test file is a module here; a file missing from this list
//! is not compiled.

use rift_index::WorkspaceIndex;

#[path = "support/occurrences.rs"]
mod occurrence_support;

mod corpus_anyhow;
mod corpus_bytes;
mod corpus_express;
mod corpus_fastify;
mod corpus_hashbrown;
mod corpus_hono;
mod corpus_indexmap;
mod corpus_ky;
mod corpus_once_cell;
mod corpus_python;
mod corpus_semver;
mod corpus_serde_json;
mod corpus_smallvec;
mod corpus_url;
mod corpus_yargs;
mod corpus_zod;
mod frameworks;
mod javascript_static;
mod large_files;
mod lexical_search_index;
mod lexical_store_oracle;
mod python_leading_whitespace;
mod python_static;
mod retrieval_quality;
mod rust_static;
mod toasty_sqlite_compatibility;
mod trigram_index;
mod whitespace_sources;
