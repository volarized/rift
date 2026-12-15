//! Records source identities and advances the revision of this analyzer build.

use std::path::{Path, PathBuf};

#[path = "src/revision/manifest.rs"]
#[allow(
    unreachable_pub,
    reason = "the library re-exports the renderer and its error"
)]
mod manifest;

#[path = "src/revision/serial.rs"]
mod serial;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let root = crate_dir
        .parent()
        .and_then(Path::parent)
        .ok_or("the analyzer crate has no workspace root")?;
    println!("cargo::rerun-if-changed=build.rs");
    for path in std::iter::once(manifest::LOCKFILE_PATH).chain(manifest::ANALYZED_SOURCES) {
        println!("cargo::rerun-if-changed={}", root.join(path).display());
    }

    let document = manifest::render_analyzer_manifest(root)?;
    let output = PathBuf::from(std::env::var_os("OUT_DIR").ok_or("Cargo did not set OUT_DIR")?);
    std::fs::write(output.join("analyzer-manifest.json"), document)?;
    let revision = serial::next_build_revision(&output.join("analyzer-build-revision"), || {
        let mut origin = [0; 8];
        getrandom::fill(&mut origin).map_err(std::io::Error::other)?;
        Ok(origin)
    })?;
    println!("cargo::rustc-env=RIFT_ANALYZER_REVISION={revision}");
    Ok(())
}
