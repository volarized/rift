//! Changes in a project whose `Cargo.toml` has a syntax error.

use std::collections::BTreeSet;

use rift_protocol::identity::SourceTarget;

use super::*;

/// The symbols of the crate keep their addresses, so none of them is removed or added.
#[test]
fn a_syntax_error_in_a_manifest_changes_only_the_manifest() -> TestResult {
    const MANIFEST: &str = "[package]\nname = 'kit'\nversion = '0.1.0'\nedition = '2021'\n";
    let fixture = Fixture::baseline(&[
        ("Cargo.toml", MANIFEST),
        (
            "src/lib.rs",
            "pub mod a;\npub fn root() -> i32 { a::leaf() }\n",
        ),
        ("src/a.rs", "pub fn leaf() -> i32 { 1 }\n"),
    ])?;
    let sides = "<<<<<<< one\nversion = '1'\n=======\nversion = '2'\n>>>>>>> two";
    for edited in [
        format!("{MANIFEST}[dependencies]\nserde =\n"),
        MANIFEST.replace("version = '0.1.0'", sides),
        MANIFEST.replace("name = 'kit'", "name ="),
    ] {
        fs::write(fixture.directory.path().join("Cargo.toml"), &edited)?;
        let current = ReadService::build(
            fixture.directory.path(),
            fixture.limits,
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;
        let answer = all_uncommitted(&current)?;
        assert!(
            matches!(answer.warnings.as_slice(),
                [ReadWarning::ManifestSyntax { path, line }] if path == "Cargo.toml" && *line > 1
            ),
            "{answer:?}"
        );
        let changed = answer.changes.iter();
        let sources = changed.flat_map(|change| change.before.iter().chain(&change.after));
        let paths = sources
            .filter_map(|side| match side.source.target() {
                SourceTarget::Path(path) => Some(path.as_str()),
                _ => None,
            })
            .collect::<BTreeSet<_>>();
        assert_eq!(paths, BTreeSet::from(["Cargo.toml"]), "{edited}");
    }
    Ok(())
}
