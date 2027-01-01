//! Every integration test of this crate, as one executable: one link, and each shared
//! helper module compiled once. A test file is a module here; a file missing from this list
//! is not compiled.

mod extensions;
mod framework_reuse;
mod frameworks;
mod jvm;
mod package_syntax;
mod python_stack;
mod rust_configuration;
mod static_analysis_incremental;
mod whitespace_sources;

#[cfg(feature = "collector")]
#[path = "../src/test_capture.rs"]
mod test_capture;
