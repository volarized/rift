//! Syntax parts keep declarations and references under both text search strategies.

use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;

use rift_core::{LanguageFileSelections, SourceVisibility, TextFileInclusion};
use rift_index::{
    LastCapture, TextSourceFile, WorkspaceIndex, WorkspaceIndexLimits,
    capture_changes_with_languages,
};
use rift_protocol::configuration::LargeFileStrategy;
use rift_protocol::read::EdgeKind;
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

fn limits() -> TestResult<WorkspaceIndexLimits> {
    Ok(
        WorkspaceIndexLimits::default().with_syntax(SyntaxLimits::new(
            SOURCE_BYTES_MAX,
            250_000,
            512,
        )?),
    )
}

fn inclusion(strategy: LargeFileStrategy) -> TextFileInclusion {
    TextFileInclusion::new(vec!["**".to_owned()], CHUNK_BYTES_MAX).with_large_files(strategy)
}

fn build(root: &Path, strategy: LargeFileStrategy) -> TestResult<WorkspaceIndex> {
    Ok(WorkspaceIndex::build_with_languages(
        root,
        limits()?,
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

#[test]
fn split_indexes_declarations_and_text_chunks_across_syntax_parts() -> TestResult {
    let tree = tree()?;
    let index = build(tree.path(), LargeFileStrategy::Split)?;
    let big = rift_core::ProjectPath::new("big.rs")?;
    assert_eq!(
        index.file(&big).ok_or("parsed")?.syntax().symbols().len(),
        120
    );
    assert_eq!(
        index.text_file(&big).map(TextSourceFile::content),
        Some(big_source().as_str())
    );
    assert!(index.warnings().is_empty());
    let rows = text_rows(&index);
    assert!(
        rows.iter().filter(|path| *path == "big.rs").count() > 1,
        "big.rs answers in chunk rows: {rows:?}"
    );
    assert!(rows.iter().filter(|path| *path == "long.txt").count() > 1);
    for name in ["BEACON_000", "BEACON_119"] {
        assert_eq!(index.symbols(name)?.len(), 1);
    }
    let (captured, _) = capture_changes_with_languages(
        tree.path(),
        limits()?,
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

/// Skipping text chunks keeps declarations on both sides of a syntax boundary.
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
    assert_eq!(skipped, ["big.rs", "long.txt", "wide.rs"]);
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
    assert!(index.warnings().is_empty());
    assert_eq!(index.symbols("BEACON_119")?.len(), 1);
    assert!(
        index.chunked_text_files().is_empty(),
        "nothing is split under skip"
    );
    Ok(())
}

/// Small files whose facts take more work than `max_syntax_elements` allows: imports nested
/// so deep that each level repeats the path above it, and one long group of imports.
#[test]
fn import_groups_and_nested_imports_survive_part_boundaries() -> TestResult {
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
    let limits =
        WorkspaceIndexLimits::default().with_syntax(SyntaxLimits::new(1 << 20, ELEMENTS_MAX, 512)?);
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
    assert!(index.warnings().is_empty(), "{:?}", index.warnings());
    for (name, count) in [("flat.rs", 700), ("nested.rs", 1)] {
        let path = rift_core::ProjectPath::new(name)?;
        let facts = index
            .file(&path)
            .ok_or("parsed")?
            .syntax()
            .static_facts()
            .ok_or("facts")?;
        assert_eq!(facts.rust_uses().len(), count);
        assert!(index.text_file(&path).is_some(), "{name} is held as text");
        assert!(text_rows(&index).iter().any(|row| row == name), "{name}");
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

/// The call from a neighbouring file survives a change in the number of parts.
#[test]
fn an_edit_past_the_bound_of_the_facts_and_back_answers_as_a_whole_build() -> TestResult {
    const TARGET: &str = "pub fn target() {}\n";
    const USER: &str = "pub fn caller() {\n    crate::flat::target();\n}\n";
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
    std::fs::write(source.join("user.rs"), USER)?;
    let limits =
        WorkspaceIndexLimits::default().with_syntax(SyntaxLimits::new(1 << 20, 2_000, 512)?);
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
    let initial = held.static_use_count();
    let expected = [(
        "src/user.rs",
        USER,
        "caller",
        "target",
        "crate::flat::target",
    )];
    verify_calls(&held, &expected)?;
    for text in [past.as_str(), TARGET] {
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
            assert!(index.file(&flat).is_some());
            assert_eq!(
                index.text_file(&flat).map(TextSourceFile::content),
                Some(text)
            );
            assert_eq!(index.symbols("target")?.len(), 1);
            assert!(index.warnings().is_empty());
            verify_calls(index, &expected)?;
            if text == TARGET {
                assert_eq!(index.static_use_count(), initial);
            }
        }
        assert_eq!(edited.static_use_count(), whole.static_use_count());
        assert_eq!(edited.warnings(), whole.warnings());
        held = Arc::new(edited);
    }
    Ok(())
}

/// Crossing either limit in either direction agrees with a cold build.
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
    let limits =
        WorkspaceIndexLimits::default().with_syntax(SyntaxLimits::new(1 << 20, 2_000, 64)?);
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
                assert!(index.file(&edited_file).is_some(), "{key}");
                assert_eq!(
                    index.text_file(&edited_file).map(TextSourceFile::content),
                    Some(text),
                    "{key}"
                );
                assert_eq!(index.symbols("target")?.len(), 1, "{key}");
                let extra = if key == "max_depth" { "DEEP" } else { "filler" };
                assert_eq!(!index.symbols(extra)?.is_empty(), past, "{key}");
                let found = |word: &str| {
                    index.index_documents().iter().any(|document| {
                        document.kind() == DocumentKind::TextFile
                            && document.content().contains(word)
                    })
                };
                for word in ["lantern", "harbor"] {
                    assert_eq!(found(word), text.contains(word), "{key}: {word}");
                }
                assert!(index.warnings().is_empty(), "{key}");
            }
            assert_eq!(edited.warnings(), whole.warnings(), "{key}");
            assert_eq!(edited.index_documents(), whole.index_documents(), "{key}");
            held = Arc::new(edited);
        }
    }
    Ok(())
}

fn published_calls(
    index: &WorkspaceIndex,
    caller: &str,
) -> TestResult<rift_provider::OccurrencePublication> {
    use rift_protocol::{
        context::{LocalContext, ResolverInputs},
        identity::SourceAddress,
        read::TraversalDirection,
    };
    let context = LocalContext::capture(
        SourceAddress::parse(
            "rift://source?namespace=local&project=fixture&worktree=main&path=fixture.rs",
        )?,
        ResolverInputs::default(),
    )
    .expect("local context");
    let request = serde_json::from_value(serde_json::json!({ "fqdn": caller }))?;
    Ok(index
        .occurrence_publication(
            &context,
            &request,
            &[TraversalDirection::Out],
            &rift_index::ProviderClaims::default(),
        )
        .expect("outgoing publication"))
}

/// Compare both source spans per resolved call. An occurrence at the name and
/// one at the expression share the same owner, target and physical call site.
fn verify_calls(index: &WorkspaceIndex, expected: &[(&str, &str, &str, &str, &str)]) -> TestResult {
    use super::occurrence_support::{owned_occurrences, owner, path};
    use std::collections::BTreeMap;

    let identity = |name: &str| -> TestResult<String> {
        let matches = index.symbols(name)?;
        let [declaration] = matches.as_slice() else {
            panic!("expected one declaration of {name}");
        };
        Ok(index
            .assembled_symbol(*declaration)?
            .identity()
            .expect("symbol address")
            .as_str()
            .to_owned())
    };
    let site = |edge: &rift_protocol::occurrence::StoredOccurrence| {
        let range = edge.source.range().expect("call site");
        (
            path(&edge.source).to_owned(),
            owner(edge).as_str().to_owned(),
            edge.target.candidate.owner.as_str().to_owned(),
            range.start,
            range.end,
        )
    };
    let mut wanted = BTreeMap::new();
    let mut published = BTreeMap::new();
    let mut expressions = BTreeMap::new();
    for &(file, text, caller, target, written) in expected {
        let declaration = text.find(caller).expect("caller");
        let offset = text[declaration..]
            .find(&format!("{written}()"))
            .expect("call");
        let start = u64::try_from(declaration + offset)?;
        let end = start + u64::try_from(written.len())?;
        let from = identity(caller)?;
        let to = identity(target)?;
        let unit = rift_core::SourceUnitId::for_project(&rift_core::ProjectPath::new(file)?)
            .expect("unit");
        assert_eq!(
            index
                .static_uses()
                .filter(|row| row.kind == EdgeKind::Calls
                    && row.source.unit() == &unit
                    && row.callee == Some(rift_syntax::ByteRange { start, end }))
                .count(),
            1
        );
        for row in published_calls(index, &from)?
            .records()
            .iter()
            .filter(|edge| edge.kinds.contains(&EdgeKind::Calls))
        {
            *published.entry(site(row)).or_insert(0_usize) += 1;
        }
        expressions.insert(
            (file.to_owned(), from.clone(), to.clone(), start, end + 2),
            1_usize,
        );
        for end in [end, end + 2] {
            wanted.insert(
                (file.to_owned(), from.clone(), to.clone(), start, end),
                1_usize,
            );
        }
    }
    assert_eq!(published, wanted);
    // The full inventory has one expression per call. The per-symbol
    // publication above also records the exact token for each expression.
    let mut actual = BTreeMap::new();
    for edge in owned_occurrences(index)
        .iter()
        .filter(|edge| edge.kinds.contains(&EdgeKind::Calls))
    {
        *actual.entry(site(edge)).or_insert(0_usize) += 1;
    }
    assert_eq!(actual, expressions);
    assert_eq!(
        index
            .static_uses()
            .filter(|row| row.kind == EdgeKind::Calls)
            .count(),
        expected.len()
    );
    Ok(())
}

/// 250,200 numeric literals, over five MiB in two statements. The left-associated sum
/// crosses the depth boundary without relying on deeply nested Python parentheses.
fn large_program(path: &str) -> String {
    let line = "0,                   ".repeat(100) + "\n";
    let items = line.repeat(1_251);
    let sum = "1 + ".repeat(600) + "1";
    let function = |name: &str, body: &str| match path {
        "lib.rs" => format!("pub fn {name}() {{ {body} }}\n"),
        "entry.ts" => format!("export function {name}() {{ {body} }}\n"),
        _ => format!("def {name}():\n    {body}\n"),
    };
    let array = |name: &str| match path {
        "lib.rs" => format!("const {name}: &[u32] = &[\n{items}];\n"),
        "entry.ts" => format!("const {name} = [\n{items}];\n"),
        _ => format!("{name} = [\n{items}]\n"),
    };
    let deep = match path {
        "lib.rs" => format!("const DEEP: u32 = {sum};\n"),
        "entry.ts" => format!("const DEEP = {sum};\n"),
        _ => format!("DEEP = {sum}\n"),
    };
    let empty = if path == "app.py" { "pass" } else { "" };
    function("start_old", "south();")
        + &function("north", empty)
        + &array("FIRST")
        + &function("middle_old", "north();")
        + &deep
        + &array("SECOND")
        + &function("south", empty)
        + &function("finish_old", "north();")
}

#[test]
fn edits_across_all_three_syntax_limits_publish_within_one_second() -> TestResult {
    for (name, manifest, metadata) in [
        (
            "lib.rs",
            "Cargo.toml",
            "[package]\nname='fixture'\nversion='0.1.0'\n[lib]\npath='lib.rs'\n",
        ),
        (
            "entry.ts",
            "package.json",
            r#"{"name":"fixture","version":"1.0.0"}"#,
        ),
        (
            "app.py",
            "pyproject.toml",
            "[project]\nname='fixture'\nversion='1.0.0'\n",
        ),
    ] {
        edit_large_pair(name, manifest, metadata)?;
    }
    Ok(())
}

fn edit_large_pair(name: &str, manifest: &str, metadata: &str) -> TestResult {
    use std::time::{Duration, Instant};
    let (names, mut texts) = large_pair(name);
    let directory = TempDir::new()?;
    let root = directory.path();
    std::fs::write(root.join(manifest), metadata)?;
    for (file, text) in names.iter().zip(&texts) {
        assert!(text.len() > 5 << 20);
        std::fs::write(root.join(file), text)?;
    }
    let limits = WorkspaceIndexLimits::default();
    let visibility = SourceVisibility::default();
    let inclusion = TextFileInclusion::default();
    let languages = LanguageFileSelections::default();
    let mut index = Arc::new(WorkspaceIndex::build_with_languages(
        root,
        limits,
        &visibility,
        &inclusion,
        &languages,
    )?);
    let original = [
        [
            ("start_old", "south"),
            ("middle_old", "north"),
            ("finish_old", "north"),
        ],
        [
            ("alpha_old", "west"),
            ("beta_old", "east"),
            ("gamma_old", "east"),
        ],
    ];
    let replacements = [
        ["start_new", "middle_updated", "finish_new"],
        ["alpha_new", "beta_updated", "gamma_new"],
    ];
    let mut calls = original;
    for position in [0, 1, 2, 2, 1, 0] {
        for file in 0..2 {
            let name = names[file];
            let path = rift_core::ProjectPath::new(name)?;
            let (old, callee) = calls[file][position];
            let new = if old == original[file][position].0 {
                replacements[file][position]
            } else {
                original[file][position].0
            };
            texts[file] = texts[file].replacen(old, new, 1);
            calls[file][position] = (new, callee);
            let started = Instant::now();
            std::fs::write(root.join(name), &texts[file])?;
            let (capture, _) = capture_changes_with_languages(
                root,
                limits,
                &visibility,
                (&inclusion, &languages),
                &index,
                &LastCapture::default(),
            )?;
            index = Arc::new(index.edited_cancellable(&capture.into_changes(), &|| false)?);
            assert!(
                index.warnings().is_empty(),
                "{name}: {:?}",
                index.warnings()
            );
            let hits = index.text_matches(new, 2)?;
            assert!(
                matches!(hits.as_slice(), [(file, _, line)] if file.path() == &path && line.contains(new))
            );
            assert!(index.symbols(old)?.is_empty());
            let mut expected = Vec::new();
            for i in 0..2 {
                let path = rift_core::ProjectPath::new(names[i])?;
                assert_eq!(
                    index.text_file(&path).map(TextSourceFile::content),
                    Some(texts[i].as_str())
                );
                for (caller, target) in calls[i] {
                    expected.push((names[i], texts[i].as_str(), caller, target, target));
                }
            }
            verify_calls(&index, &expected)?;
            let elapsed = started.elapsed();
            eprintln!(
                "edit {name} {new} {:.3} ms",
                elapsed.as_secs_f64() * 1_000.0
            );
            assert!(
                elapsed < Duration::from_secs(1),
                "{name}: {new} took {elapsed:?}"
            );
        }
    }
    assert_eq!(calls, original);
    Ok(())
}

fn large_pair(name: &str) -> ([&str; 2], [String; 2]) {
    let twin = match name {
        "lib.rs" => "twin.rs",
        "entry.ts" => "twin.ts",
        _ => "twin.py",
    };
    let names = [name, twin];
    let first = large_program(name);
    let second = first
        .replace("start_old", "alpha_old")
        .replace("middle_old", "beta_old")
        .replace("finish_old", "gamma_old")
        .replace("north", "east")
        .replace("south", "west");
    let mut texts = [first, second];
    if name == "lib.rs" {
        texts[0].push_str("pub mod twin;\n");
    }
    (names, texts)
}
