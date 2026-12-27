//! A file past `[search.text] max_chunk` or past a limit of `[providers.syntax]` is never
//! dropped under the default `split`: its text answers in chunks, and a file the syntax
//! provider refuses for its size, its syntax tree or its facts is held as text alone. Under
//! `skip`, the text index leaves a file past `max_chunk` out, and a file past `max_file`
//! leaves the index.

use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;

use rift_core::{LanguageFileSelections, SourceVisibility, TextFileInclusion};
use rift_index::{
    LastCapture, TextSourceFile, WorkspaceIndex, WorkspaceIndexLimits, WorkspaceIndexWarning,
    capture_changes_with_languages,
};
use rift_protocol::configuration::LargeFileStrategy;
use rift_ranking::DocumentKind;
use rift_syntax::SyntaxLimits;
use tempfile::TempDir;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// The smallest chunk bound the configuration accepts.
const CHUNK_BYTES_MAX: u64 = 1_024;

/// A syntax source bound small enough that `big.rs` passes it.
const SOURCE_BYTES_MAX: usize = 2_048;

/// A Rust file past both bounds: several kilobytes of one declaration per line.
fn big_source() -> String {
    (0..120).fold(String::new(), |mut source, index| {
        let _ = writeln!(
            source,
            "pub const BEACON_{index:03}: u32 = {index}; // lantern"
        );
        source
    })
}

/// Writes a small parsed file, `big.rs`, and a text file past the chunk bound.
fn tree() -> TestResult<TempDir> {
    let tree = TempDir::new()?;
    std::fs::write(tree.path().join("lib.rs"), "pub fn beacon() {}\n")?;
    std::fs::write(tree.path().join("big.rs"), big_source())?;
    std::fs::write(
        tree.path().join("long.txt"),
        "a line of plain filler text\n".repeat(50),
    )?;
    Ok(tree)
}

fn limits(strategy: LargeFileStrategy) -> TestResult<WorkspaceIndexLimits> {
    Ok(WorkspaceIndexLimits::default()
        .with_syntax(SyntaxLimits::new(SOURCE_BYTES_MAX, 250_000, 512)?)
        .with_large_files(strategy))
}

fn inclusion(strategy: LargeFileStrategy) -> TextFileInclusion {
    TextFileInclusion::new(vec!["**".to_owned()], CHUNK_BYTES_MAX).with_large_files(strategy)
}

fn build(root: &Path, strategy: LargeFileStrategy) -> TestResult<WorkspaceIndex> {
    Ok(WorkspaceIndex::build_with_languages(
        root,
        limits(strategy)?,
        &SourceVisibility::default(),
        &inclusion(strategy),
        &LanguageFileSelections::default(),
    )?)
}

/// The paths the index's text documents belong to, one entry per row.
fn text_rows(index: &WorkspaceIndex) -> Vec<String> {
    index
        .index_documents()
        .iter()
        .filter(|document| document.kind() == DocumentKind::TextFile)
        .filter_map(|document| document.project_path().map(|path| path.as_str().to_owned()))
        .collect()
}

/// Under `split`, a file past `max_file` is held as text the provider does not parse:
/// its text answers in chunk rows, no declaration of it is indexed, and its warning says
/// the text is held. A capture of the tree agrees with the index on every file key.
#[test]
fn split_holds_a_file_past_max_file_as_unparsed_text_in_chunks() -> TestResult {
    let tree = tree()?;
    let index = build(tree.path(), LargeFileStrategy::Split)?;
    let big = rift_core::ProjectPath::new("big.rs")?;
    assert!(
        index.file(&big).is_none(),
        "the provider parsed nothing of big.rs"
    );
    assert!(index.text_file(&big).is_some(), "big.rs is held as text");
    let [warning] = index.warnings() else {
        return Err(format!("one warning names big.rs: {:?}", index.warnings()).into());
    };
    assert!(warning.holds_text(), "{warning:?}");
    assert_eq!(warning.path(), &big);
    let rows = text_rows(&index);
    assert!(
        rows.iter().filter(|path| *path == "big.rs").count() > 1,
        "big.rs answers in chunk rows: {rows:?}"
    );
    assert!(rows.iter().filter(|path| *path == "long.txt").count() > 1);
    assert!(
        index
            .index_documents()
            .iter()
            .all(|document| !document.identity().as_str().contains("BEACON_")),
        "no declaration of big.rs is indexed"
    );
    let (captured, _) = capture_changes_with_languages(
        tree.path(),
        limits(LargeFileStrategy::Split)?,
        &SourceVisibility::default(),
        (
            &inclusion(LargeFileStrategy::Split),
            &LanguageFileSelections::default(),
        ),
        &index,
        &LastCapture::default(),
    )?;
    assert!(
        captured.is_current(),
        "a capture reads the held text as the build did: {captured:?}"
    );
    Ok(())
}

/// Under `skip`, a file past `max_chunk` keeps no text row and leaves text search, while a
/// declaration it holds still answers, and a file past `max_file` leaves the index as a
/// file past the per-file byte bound.
#[test]
fn skip_leaves_files_past_the_chunk_bound_out_of_text_search() -> TestResult {
    let tree = tree()?;
    std::fs::write(
        tree.path().join("wide.rs"),
        "pub fn wide() {}\n".to_owned() + &"// filler comment line\n".repeat(60),
    )?;
    let index = build(tree.path(), LargeFileStrategy::Skip)?;
    let skipped: Vec<&str> = index
        .skipped_text_files()
        .map(|file| file.path().as_str())
        .collect();
    assert_eq!(skipped, ["long.txt", "wide.rs"]);
    let searched: Vec<&str> = index
        .searched_text_files()
        .map(|file| file.path().as_str())
        .collect();
    assert_eq!(searched, ["lib.rs"]);
    assert_eq!(text_rows(&index), ["lib.rs"]);
    let wide = rift_core::ProjectPath::new("wide.rs")?;
    assert!(
        index.file(&wide).is_some(),
        "a declaration of a skipped file still answers"
    );
    assert!(
        matches!(index.warnings(), [WorkspaceIndexWarning::FileTooLarge { path, error }]
        if path.as_str() == "big.rs"
            && error.slug() == rift_error::errors::index::workspace_file_too_large::SLUG),
        "a file past max_file leaves index with warning and registered error"
    );
    assert!(
        index.chunked_text_files().is_empty(),
        "nothing is split under skip"
    );
    Ok(())
}

/// Small files whose facts take more work than `max_syntax_elements` allows: imports nested
/// so deep that each level repeats the path above it, and one long group of imports.
#[test]
fn files_past_the_bound_of_their_facts_are_held_as_text_beside_the_others() -> TestResult {
    const ELEMENTS_MAX: usize = 2_000;
    let tree = TempDir::new()?;
    std::fs::write(tree.path().join("lib.rs"), "pub fn beacon() {}\n")?;
    let nested = format!("use {}b{};\n", "a::{".repeat(80), "}".repeat(80));
    std::fs::write(tree.path().join("nested.rs"), nested)?;
    let names = (0..700).fold(String::new(), |mut names, name| {
        let _ = write!(names, "n{name}, ");
        names
    });
    std::fs::write(
        tree.path().join("flat.rs"),
        format!("use a::{{{names}}};\n"),
    )?;
    let limits = WorkspaceIndexLimits::default()
        .with_syntax(SyntaxLimits::new(1 << 20, ELEMENTS_MAX, 512)?)
        .with_large_files(LargeFileStrategy::Split);
    let index = WorkspaceIndex::build_with_languages(
        tree.path(),
        limits,
        &SourceVisibility::default(),
        &inclusion(LargeFileStrategy::Split),
        &LanguageFileSelections::default(),
    )?;
    assert!(
        index
            .file(&rift_core::ProjectPath::new("lib.rs")?)
            .is_some()
    );
    assert_eq!(index.warnings().len(), 2, "{:?}", index.warnings());
    for name in ["flat.rs", "nested.rs"] {
        let path = rift_core::ProjectPath::new(name)?;
        assert!(index.file(&path).is_none(), "{name} has no declarations");
        assert!(index.text_file(&path).is_some(), "{name} is held as text");
        assert!(text_rows(&index).iter().any(|row| row == name), "{name}");
        let warning = index
            .warnings()
            .iter()
            .find(|warning| warning.path() == &path)
            .ok_or("the warning names the file")?;
        assert!(warning.holds_text(), "{warning:?}");
        assert!(
            warning.reason().contains("syntax element bound"),
            "{warning:?}"
        );
    }
    let (captured, _) = capture_changes_with_languages(
        tree.path(),
        limits,
        &SourceVisibility::default(),
        (
            &inclusion(LargeFileStrategy::Split),
            &LanguageFileSelections::default(),
        ),
        &index,
        &LastCapture::default(),
    )?;
    assert!(captured.is_current(), "{captured:?}");
    Ok(())
}

/// An edit that takes a file past the bound of its facts leaves none of its declarations or
/// edges, and the edit that takes it back brings them again, each as a whole build answers.
#[test]
fn an_edit_past_the_bound_of_the_facts_and_back_answers_as_a_whole_build() -> TestResult {
    const TARGET: &str = "pub fn target() {}\n";
    let tree = TempDir::new()?;
    let source = tree.path().join("src");
    std::fs::create_dir(&source)?;
    std::fs::write(
        tree.path().join("Cargo.toml"),
        "[package]\nname = \"sample\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )?;
    let mut modules = "pub mod flat;\npub mod user;\n".to_owned();
    for filler in 0..6 {
        let _ = writeln!(modules, "pub mod f{filler};");
        std::fs::write(source.join(format!("f{filler}.rs")), "pub fn kept() {}\n")?;
    }
    std::fs::write(source.join("lib.rs"), modules)?;
    std::fs::write(source.join("flat.rs"), TARGET)?;
    std::fs::write(
        source.join("user.rs"),
        "pub fn caller() {\n    crate::flat::target();\n}\n",
    )?;
    let limits = WorkspaceIndexLimits::default()
        .with_syntax(SyntaxLimits::new(1 << 20, 2_000, 512)?)
        .with_large_files(LargeFileStrategy::Split);
    let build = || {
        WorkspaceIndex::build_with_languages(
            tree.path(),
            limits,
            &SourceVisibility::default(),
            &inclusion(LargeFileStrategy::Split),
            &LanguageFileSelections::default(),
        )
    };
    let names = (0..700).map(|name| format!("n{name}")).collect::<Vec<_>>();
    let past = format!("{TARGET}use a::{{{}}};\n", names.join(", "));
    let flat = rift_core::ProjectPath::new("src/flat.rs")?;
    let mut held = Arc::new(build()?);
    let uses = held.static_use_count();
    for (text, declares) in [(past.as_str(), false), (TARGET, true)] {
        std::fs::write(source.join("flat.rs"), text)?;
        let (captured, _) = capture_changes_with_languages(
            tree.path(),
            limits,
            &SourceVisibility::default(),
            (
                &inclusion(LargeFileStrategy::Split),
                &LanguageFileSelections::default(),
            ),
            &held,
            &LastCapture::default(),
        )?;
        let edited = held.edited_cancellable(&captured.into_changes(), &|| false)?;
        let whole = build()?;
        for index in [&edited, &whole] {
            assert_eq!(index.file(&flat).is_some(), declares);
            assert_eq!(
                index.text_file(&flat).map(TextSourceFile::content),
                Some(text)
            );
            assert_eq!(index.symbols("target")?.len(), usize::from(declares));
            assert_eq!(index.warnings().len(), usize::from(!declares));
            assert_eq!(index.static_use_count() == uses, declares);
        }
        assert_eq!(edited.static_use_count(), whole.static_use_count());
        assert_eq!(edited.warnings(), whole.warnings());
        held = Arc::new(edited);
    }
    Ok(())
}

/// A file whose syntax tree is past `max_syntax_elements` or `max_depth` is held as text: a
/// word of it answers, none of its declarations do, and its warning names the limit. An edit
/// over the limit, one above it, and one back under it each answer as a whole build does.
#[test]
fn an_edit_past_a_bound_of_the_syntax_tree_and_back_answers_as_a_whole_build() -> TestResult {
    const BELOW: &str = "pub fn target() {}\n";
    let wide = |word: &str| format!("{BELOW}// {word}\n{}", "pub fn filler() {}\n".repeat(1_000));
    let deep = |word: &str| {
        format!(
            "{BELOW}// {word}\npub const DEEP: i32 = {}1{};\n",
            "(".repeat(100),
            ")".repeat(100)
        )
    };
    let limits = WorkspaceIndexLimits::default()
        .with_syntax(SyntaxLimits::new(1 << 20, 2_000, 64)?)
        .with_large_files(LargeFileStrategy::Split);
    let edited_file = rift_core::ProjectPath::new("edited.rs")?;
    for (first, second, key) in [
        (wide("lantern"), wide("harbor"), "max_syntax_elements"),
        (deep("lantern"), deep("harbor"), "max_depth"),
    ] {
        let tree = TempDir::new()?;
        std::fs::write(tree.path().join("lib.rs"), "pub mod edited;\n")?;
        std::fs::write(tree.path().join("edited.rs"), BELOW)?;
        let build = || {
            WorkspaceIndex::build_with_languages(
                tree.path(),
                limits,
                &SourceVisibility::default(),
                &inclusion(LargeFileStrategy::Split),
                &LanguageFileSelections::default(),
            )
        };
        let mut held = Arc::new(build()?);
        for (text, past) in [
            (first.as_str(), true),
            (second.as_str(), true),
            (BELOW, false),
        ] {
            std::fs::write(tree.path().join("edited.rs"), text)?;
            let (captured, _) = capture_changes_with_languages(
                tree.path(),
                limits,
                &SourceVisibility::default(),
                (
                    &inclusion(LargeFileStrategy::Split),
                    &LanguageFileSelections::default(),
                ),
                &held,
                &LastCapture::default(),
            )?;
            let edited = held.edited_cancellable(&captured.into_changes(), &|| false)?;
            let whole = build()?;
            for index in [&edited, &whole] {
                assert_eq!(index.file(&edited_file).is_some(), !past, "{key}");
                assert_eq!(
                    index.text_file(&edited_file).map(TextSourceFile::content),
                    Some(text),
                    "{key}"
                );
                assert_eq!(index.symbols("target")?.len(), usize::from(!past), "{key}");
                let found = |word: &str| {
                    index.index_documents().iter().any(|document| {
                        document.kind() == DocumentKind::TextFile
                            && document.content().contains(word)
                    })
                };
                for word in ["lantern", "harbor"] {
                    assert_eq!(found(word), text.contains(word), "{key}: {word}");
                }
                let named = index
                    .warnings()
                    .iter()
                    .map(|warning| (warning.path(), warning.syntax_limit_key()))
                    .collect::<Vec<_>>();
                let expected = past.then_some((&edited_file, Some(key)));
                assert_eq!(named, Vec::from_iter(expected));
            }
            assert_eq!(edited.warnings(), whole.warnings(), "{key}");
            assert_eq!(edited.index_documents(), whole.index_documents(), "{key}");
            held = Arc::new(edited);
        }
    }
    Ok(())
}
