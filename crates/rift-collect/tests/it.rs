//! Every integration test of this crate, as one executable: one link, and each shared
//! helper module compiled once. A test file is a module here; a file missing from this list
//! is not compiled.

mod cli;
mod collection;
mod jvm;
mod jvm_bindings;

const CAPTURE: rift_core::FileIdentity = rift_core::FileIdentity::Blob {
    id: rift_core::GitBlobId::from_bytes([0; 20]),
    length: 0,
};
