//! Fixture configuration keeps package context on manifest pins by disabling
//! standard library version probes from the machine's installed toolchain.
//! Unit tests declare the same table in `server.rs`.

/// The table that disables version probes for one fixture workspace.
pub(crate) const HERMETIC_TABLES: &str = "[dependencies]\nresolution = \"static\"\n";
