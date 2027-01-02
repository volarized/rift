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

#[test]
fn discovery_builds_matchers_once_per_configuration() -> Result<(), Box<dyn std::error::Error>> {
    use rift_analysis::PathMatcher;
    use rift_core::{LanguageFileSelections, ProjectPath, SourceVisibility, TextFileInclusion};
    use rift_index::{
        LastCapture, WorkspaceIndexLimits, capture_visible_keys_with_languages_cancellable,
    };

    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let ignore = root.join(".gitignore");
    std::fs::write(&ignore, "one.rs\n")?;
    let limits = WorkspaceIndexLimits::default();
    let visibility = SourceVisibility::default();
    let text = TextFileInclusion::default();
    let languages = LanguageFileSelections::default();
    let published = rift_index::WorkspaceIndexPreparation::new(root, limits, &text, &languages)?
        .empty_snapshot()?;
    let capture = |visibility: &SourceVisibility, last: &LastCapture| {
        capture_visible_keys_with_languages_cancellable(
            root,
            limits,
            visibility,
            (&text, &languages),
            (&published, last),
            &|| false,
        )
    };
    let before = PathMatcher::builds();
    let (_, _, first) = capture(&visibility, &LastCapture::default())?;
    let built = PathMatcher::builds();
    assert!(built > before);

    // A selected-path recapture would miss these new files.
    std::fs::write(root.join("one.rs"), "pub fn one() {}\n")?;
    std::fs::write(root.join("two.rs"), "pub fn two() {}\n")?;
    let one = ProjectPath::new("one.rs")?;
    let two = ProjectPath::new("two.rs")?;
    let (found, _, second) = capture(&visibility, &first)?;
    assert!(found.get(&two).is_some());
    assert!(found.get(&one).is_none());
    assert_eq!(PathMatcher::builds(), built);

    let (fresh, _, _) = capture(&visibility, &LastCapture::default())?;
    assert!(fresh.get(&two).is_some());
    assert_eq!(PathMatcher::builds(), built);

    std::fs::write(&ignore, "two.rs\n")?;
    let (found, _, third) = capture(&visibility, &second)?;
    assert!(found.get(&one).is_some());
    assert!(found.get(&two).is_none());
    let rebuilt = PathMatcher::builds();
    assert!(rebuilt > built);

    let updated = visibility.with_force_include(vec!["two.rs".to_owned()]);
    let (found, _, _) = capture(&updated, &third)?;
    assert!(found.get(&two).is_some());
    assert!(PathMatcher::builds() > rebuilt);
    Ok(())
}

#[test]
fn a_stored_name_is_read_and_recaptured_under_one_composed_path()
-> Result<(), Box<dyn std::error::Error>> {
    use rift_core::{ProjectPath, SourceVisibility, TextFileInclusion};
    use rift_index::{WorkspaceIndexLimits, WorkspaceSourcePolicy, capture_changes};
    use std::fs;

    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let stored = root.join("cafe\u{301}.rs");
    let path = ProjectPath::new("caf\u{e9}.rs")?;
    fs::write(&stored, "pub fn first() {}")?;
    let limits = WorkspaceIndexLimits::default();
    let visibility = SourceVisibility::default();
    let text = TextFileInclusion::default();
    let build = || WorkspaceIndex::build(&root, limits, &visibility, &text);
    let index = build()?;
    let policy = WorkspaceSourcePolicy::build(&root, limits, &visibility, &text)?;
    assert_eq!(policy.project_path(&stored).as_ref(), Some(&path));
    assert_eq!(
        index.file(&path).expect("served source").source(),
        "pub fn first() {}"
    );
    assert_eq!(index.observed_record(&policy, &path)?, index.record(&path));
    fs::write(&stored, "pub fn edited() {}")?;
    assert_ne!(index.observed_record(&policy, &path)?, index.record(&path));
    assert_eq!(
        capture_changes(&root, limits, &visibility, &index)?
            .changes()
            .len(),
        1
    );
    let composed = root.join(path.as_str());
    if !composed.exists() {
        fs::write(&composed, "pub fn preferred() {}")?;
        let both = build()?;
        assert_eq!(both.files().len(), 1);
        assert_eq!(
            both.file(&path).expect("served source").source(),
            "pub fn preferred() {}"
        );
        assert_eq!(
            policy.source_bytes(path.as_str())?.0,
            b"pub fn preferred() {}"
        );
        fs::remove_file(composed)?;
    }
    assert_eq!(policy.source_bytes(path.as_str())?.0, b"pub fn edited() {}");
    Ok(())
}
