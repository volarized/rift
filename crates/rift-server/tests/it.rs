//! Every integration test of this crate, as one executable: one link, and each shared
//! helper module compiled once. A test file is a module here; a file missing from this list
//! is not compiled.

mod engine_pool;
mod local_index_oracle;
mod symbol_alternatives;
