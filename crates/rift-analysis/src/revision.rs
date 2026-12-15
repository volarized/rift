//! Analyzer build revision and the source identities recorded beside it.

mod manifest;
#[cfg(test)]
mod serial;

use std::path::PathBuf;

use rift_protocol::read::DerivationRevision;

pub use manifest::{ManifestError, render_analyzer_manifest};

const ANALYZER_REVISION: &str = env!("RIFT_ANALYZER_REVISION");

/// The path the exporter writes the manifest to, relative to the repository root.
#[must_use]
pub fn analyzer_manifest_path() -> PathBuf {
    PathBuf::from("crates/rift-analysis/analyzer-manifest.json")
}

/// The origin and serial assigned to this analyzer build.
#[must_use]
pub fn analyzer_revision() -> DerivationRevision {
    DerivationRevision(ANALYZER_REVISION.to_owned())
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_consumer_observes_the_same_recorded_build_revision() {
        let first = super::analyzer_revision();
        assert_eq!(first, super::analyzer_revision());
        assert!(rift_protocol::revision::Revision::tree(&first.0).is_ok());
    }
}
