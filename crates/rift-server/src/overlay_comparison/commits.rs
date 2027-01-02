//! The commit a checkout stands on, read over the index of the edited checkout: beside a whole
//! build of a clean checkout of it, and beside the snapshot built from the repository alone.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Barrier};
use std::time::Duration;

use rift_core::{
    FileIdentity, LanguageFileSelections, ProjectPath, SourceVisibility, TextFileInclusion,
};
use rift_error::{ErrorSlug, RiftError, errors};
use rift_history::{GitSourceState, Repository, TreeFile};
use rift_index::{
    DocumentationProjection, EarlierTree, RevisionPaths, SnapshotDocumentation, WorkspaceIndex,
    WorkspaceIndexLimits,
};
use rift_protocol::configuration::HistoryConfiguration;
use rift_protocol::identity::SymbolNamespace;
use rift_protocol::read::RevisionId;
use rift_provider::NormalizedTarget;
use rift_ranking::DocumentIdentity;

use super::{
    ANGULAR, Answers, Language, PYTHON, PYTHON_FOLLOWERS, Part, Queries, RUST, RUST_FOLLOWERS,
    Searches, TYPESCRIPT, TYPESCRIPT_FOLLOWERS, TestResult, assert_none_differ, differences,
    foreign_syntax, tree_answers, tree_of,
};
use crate::engine_read::captured_graph_references;
use crate::overlay_fixture::{Edit, LinkedWorktree, whole_index, whole_index_within};
use crate::read::{CommitRules, ReadService, SourceStateSelection};

/// Edits of the manifest and of the crate root at once.
const MANIFEST_EDITS: &[Edit] = &[
    (
        "Cargo.toml",
        Some("[package]\nname = \"lantern\"\nversion = \"2.0.0\"\nedition = \"2021\"\n"),
    ),
    (
        "src/lib.rs",
        Some("pub mod area;\npub mod shape;\npub fn root() -> u32 {\n    area::scale()\n}\n"),
    ),
];

/// Compares the commit over the edited main checkout with the worktree, a clean checkout of it.
fn compare_commit(language: &Language, part: Part) -> TestResult {
    let files = tree_of(language);
    let checkouts = LinkedWorktree::of(&[("main", files.as_slice())])?;
    let clean = tree_answers(&checkouts.whole()?, language.flow)?;
    let mut differing = Vec::new();
    for (edit, edits) in &language.edits[part.compared_evenly(language.edits.len())] {
        checkouts.edit_main(edits)?;
        let commit = checkouts.commit_over(checkouts.main_index()?)?;
        let commit = tree_answers(&commit, language.flow)?;
        let state = format!("the commit under main with {edit}");
        differing.extend(differences(&state, &commit, &clean));
        checkouts.restore_main(&files, edits)?;
    }
    assert_none_differ(&differing);
    Ok(())
}

in_parts! {
    a_rust_commit_over_an_edited_checkout_reads_as_a_clean_one:
        compare_commit(&RUST) in first second third fourth;
    a_python_commit_over_an_edited_checkout_reads_as_a_clean_one:
        compare_commit(&PYTHON) in first second third fourth;
    a_typescript_commit_over_an_edited_checkout_reads_as_a_clean_one:
        compare_commit(&TYPESCRIPT) in first second third;
    an_angular_commit_over_an_edited_checkout_reads_as_a_clean_one:
        compare_commit(&ANGULAR) in first second third;
}

/// A package that names its entry without an extension: the file is the entry only while no
/// file is at the path as it is written.
const PACKAGE: Language = Language {
    files: &[
        (
            "package.json",
            "{\"name\": \"beacon\", \"version\": \"1.0.0\", \"type\": \"module\", \"main\": \"lib/entry\"}\n",
        ),
        (
            "lib/entry.js",
            "export function lit() {\n  return 1;\n}\nexport function dark() {\n  return lit();\n}\n",
        ),
        (
            "lib/user.js",
            "import { lit } from './entry.js';\nexport function user() {\n  return lit();\n}\n",
        ),
    ],
    flow: ("user", "lit"),
    edits: &[
        ("no edit", &[]),
        (
            "an edited entry",
            &[(
                "lib/entry.js",
                Some("export function lit() {\n  return 2;\n}\nexport function dim() {}\n"),
            )],
        ),
        ("a removed entry", &[("lib/entry.js", None)]),
        (
            "an edited manifest",
            &[(
                "package.json",
                Some(
                    "{\"name\": \"beacon\", \"version\": \"2.0.0\", \"type\": \"module\", \"main\": \"lib/entry\"}\n",
                ),
            )],
        ),
    ],
};

#[test]
fn a_commit_keeps_its_package_entry_across_checkout_edits() -> TestResult {
    compare_commit(&PACKAGE, Part::WHOLE)
}

/// Prepare the first commit with local edits to the package, then commit only
/// an unrelated file. The second commit can reuse the first one's placements.
fn compare_package_heads(files: &[(&'static str, &'static str)], edits: &[Edit]) -> TestResult {
    let checkouts = LinkedWorktree::of(&[("package", files)])?;
    checkouts.edit_main(edits)?;
    let base = checkouts.main_index()?;
    let first = checkouts.commit_over(Arc::clone(&base))?;
    let (_, committed) = checkouts.committed("HEAD")?;
    let earlier = EarlierTree {
        index: first.index(),
        committed: Some(&committed),
    };
    let clean = checkouts.whole()?;
    let mut differing = differences(
        "the first commit",
        &tree_answers(&first, PACKAGE.flow)?,
        &tree_answers(&clean, PACKAGE.flow)?,
    );

    checkouts.edit_main(&[("x.py", Some("x = 1\n"))])?;
    let root = base.root();
    rift_history::fixture::git(root, &["add", "x.py"]);
    rift_history::fixture::git(root, &["commit", "-q", "-m", "another source"]);
    let next = checkouts.commit_after(base, &[earlier])?;
    let answered = tree_answers(&next, PACKAGE.flow)?;
    checkouts.restore_main(files, edits)?;
    let clean_next = checkouts.whole_main()?;
    differing.extend(differences(
        "the next commit",
        &answered,
        &tree_answers(&clean_next, PACKAGE.flow)?,
    ));
    assert_none_differ(&differing);
    for (prepared, whole) in [(&first, &clean), (&next, &clean_next)] {
        assert_eq!(
            prepared.index().build_path_requests(),
            whole.index().build_path_requests()
        );
    }
    Ok(())
}

#[test]
fn both_commits_use_their_own_package_main() -> TestResult {
    compare_package_heads(
        &[
            (
                "package.json",
                r#"{"name":"beacon","version":"1.0.0","type":"module","main":"lib/entry"}"#,
            ),
            ("lib/entry.js", "export function lit() { return 1; }\n"),
        ],
        &[
            (
                "package.json",
                Some(
                    r#"{"name":"beacon","version":"1.0.0","type":"module","main":"lib/entry.js"}"#,
                ),
            ),
            (
                "lib/entry.js",
                Some("export function lit() { return 2; }\n"),
            ),
        ],
    )
}

#[test]
fn both_commits_use_their_own_package_exports() -> TestResult {
    compare_package_heads(
        &[
            (
                "package.json",
                r#"{"name":"beacon","version":"1.0.0","type":"module","exports":"./lib/entry.js"}"#,
            ),
            ("lib/entry.js", "export function lit() { return 1; }\n"),
            ("lib/other.js", "export function dark() { return 2; }\n"),
        ],
        &[(
            "package.json",
            Some(
                r#"{"name":"beacon","version":"1.0.0","type":"module","exports":"./lib/other.js"}"#,
            ),
        )],
    )
}

#[test]
fn both_commits_use_their_own_package_types() -> TestResult {
    compare_package_heads(
        &[
            (
                "package.json",
                r#"{"name":"beacon","version":"1.0.0","types":"lib/entry"}"#,
            ),
            ("lib/entry.d.ts", "export declare function lit(): number;\n"),
        ],
        &[(
            "package.json",
            Some(r#"{"name":"beacon","version":"1.0.0","types":"lib/entry.d.ts"}"#),
        )],
    )
}

#[test]
fn both_commits_use_their_own_nested_package_main() -> TestResult {
    compare_package_heads(
        &[
            (
                "package.json",
                r#"{"name":"beacon","version":"1.0.0","main":"index.js"}"#,
            ),
            ("index.js", "module.exports = require('./sub');\n"),
            ("sub/package.json", r#"{"main":"missing"}"#),
            (
                "sub/index.js",
                "exports.lit = function lit() { return 1; };\n",
            ),
            (
                "user.js",
                "var i = require('./index');\nfunction user() { i.lit(); }\n",
            ),
        ],
        &[("sub/package.json", Some(r#"{"main":"index.js"}"#))],
    )
}

#[test]
fn a_commit_counts_only_its_own_package_entry_paths() -> TestResult {
    let checkouts = LinkedWorktree::of(&[("package", PACKAGE.files)])?;
    let clean = checkouts.main_index()?;
    let paths = clean.build_path_requests();
    assert!(paths.contains(&rift_protocol::read::ProjectPath("lib/entry".to_owned())));
    let limits = WorkspaceIndexLimits::new(PACKAGE.files.len() + paths.len(), 1024, 4096, 8)?;
    checkouts.edit_main(&[(
        "package.json",
        Some(r#"{"name":"beacon","version":"1.0.0","type":"module","main":"lib/other"}"#),
    )])?;
    let base = Arc::new(whole_index_within(clean.root(), limits)?);
    assert_eq!(base.build_path_requests().len(), paths.len());
    let commit = checkouts.index_after("HEAD", base, &[], limits)?;
    assert_eq!(commit.build_path_requests(), paths);
    Ok(())
}

#[test]
fn both_commits_fall_back_to_the_index_under_a_missing_entry_folder() -> TestResult {
    compare_package_heads(
        &[
            (
                "package.json",
                r#"{"name":"beacon","version":"1.0.0","type":"module","main":"dist/entry.js"}"#,
            ),
            ("index.js", "export function lit() { return 1; }\n"),
        ],
        &[(
            "package.json",
            Some(r#"{"name":"beacon","version":"1.0.0","type":"module","main":"index.js"}"#),
        )],
    )
}

#[test]
fn a_commit_ignores_a_checkout_only_package_entry_in_a_tracked_folder() -> TestResult {
    let mut files = PACKAGE.files.to_vec();
    files.push((".gitignore", "lib/entry\n"));
    let checkouts = LinkedWorktree::of(&[("package", &files)])?;
    checkouts.edit_main(&[("lib/entry", Some("module.exports = {};\n"))])?;
    let base = checkouts.main_index()?;
    let path = rift_protocol::read::ProjectPath("lib/entry".to_owned());
    let file = Some(Some(rift_index::ArchiveMemberKind::File));
    assert_eq!(base.build_paths().get(&path).copied(), file);
    let commit = checkouts.commit_over(Arc::clone(&base))?;
    assert_eq!(commit.index().build_paths().get(&path), Some(&None));
    assert_eq!(base.build_paths().get(&path).copied(), file);
    compare_entry(&commit, &checkouts.whole()?)
}

fn compare_entry(commit: &ReadService, clean: &ReadService) -> TestResult {
    assert_none_differ(&differences(
        "the committed package entry",
        &tree_answers(commit, PACKAGE.flow)?,
        &tree_answers(clean, PACKAGE.flow)?,
    ));
    Ok(())
}

#[test]
fn a_commit_ignores_a_checkout_only_package_entry_in_node_modules() -> TestResult {
    let files = [
        (
            "package.json",
            r#"{"name":"beacon","version":"1.0.0","type":"module","main":"node_modules/p/index.js"}"#,
        ),
        ("index.js", "export function lit() { return 1; }\n"),
        (".gitignore", "node_modules/\n"),
    ];
    let checkouts = LinkedWorktree::of(&[("package", &files)])?;
    checkouts.edit_main(&[("node_modules/p/index.js", Some("module.exports = {};\n"))])?;
    compare_entry(
        &checkouts.commit_over(checkouts.main_index()?)?,
        &checkouts.whole()?,
    )
}

#[cfg(unix)]
#[test]
fn a_commit_observes_its_package_entry_link_after_local_deletion() -> TestResult {
    let checkouts = LinkedWorktree::of(&[("package", PACKAGE.files)])?;
    let link = checkouts.main_index()?.root().join("lib/entry");
    std::os::unix::fs::symlink("entry.js", &link)?;
    checkouts.commit_main("an entry link");
    let clean = checkouts.whole_main()?;
    std::fs::remove_file(link)?;
    compare_entry(&checkouts.commit_over(checkouts.main_index()?)?, &clean)
}

#[test]
fn a_commit_ignores_a_checkout_only_package_entry_below_a_gitlink() -> TestResult {
    use rift_history::fixture::git;
    let files = [
        (
            "package.json",
            r#"{"name":"beacon","version":"1.0.0","type":"module","main":"child/index.js"}"#,
        ),
        ("index.js", "export function lit() { return 1; }\n"),
    ];
    let checkouts = LinkedWorktree::of(&[("package", &files)])?;
    let main = checkouts.main_index()?.root().to_path_buf();
    let commit = Repository::open(&main)?.resolve("HEAD")?.commit_id();
    let entry = format!("160000,{commit},child");
    git(&main, &["update-index", "--add", "--cacheinfo", &entry]);
    git(&main, &["commit", "-q", "-m", "record the child"]);
    let clean = checkouts.whole_main()?;
    git(
        &main,
        &["worktree", "add", "-q", "--detach", "child", &commit],
    );
    compare_entry(&checkouts.commit_over(checkouts.main_index()?)?, &clean)
}

/// Pages the commit under a checkout adds to its base, more than any edit changes files. So a
/// tree that differs from the commit by one edit is nearer to it than the base.
const PAGES: &[Edit] = &[
    ("docs/page_a.md", Some("# A\n")),
    ("docs/page_b.md", Some("# B\n")),
    ("docs/page_c.md", Some("# C\n")),
    ("docs/page_d.md", Some("# D\n")),
    ("docs/page_e.md", Some("# E\n")),
    ("docs/page_f.md", Some("# F\n")),
];

/// A main checkout whose commit differs from the index it was first built whole as.
struct Committed {
    checkouts: LinkedWorktree,
    /// The files of the commit.
    files: Vec<(&'static str, &'static str)>,
    base: Arc<WorkspaceIndex>,
    main: ReadService,
}

impl Committed {
    /// Commits [`PAGES`] and the first edit of `language` that changes a file.
    fn new(language: &Language) -> TestResult<Self> {
        let mut files = tree_of(language);
        let checkouts = LinkedWorktree::of(&[("main", files.as_slice())])?;
        let main = checkouts.whole_main()?;
        let base = main.workspace_index_handle();
        let mut edits = language.edits.iter().filter(|(_, edits)| !edits.is_empty());
        let (_, first) = edits.next().ok_or("an edit changes a file")?;
        for edits in [PAGES, *first] {
            checkouts.edit_main(edits)?;
            files.retain(|(path, _)| edits.iter().all(|(edited, _)| edited != path));
            let written = edits.iter();
            files.extend(written.filter_map(|(path, text)| Some((*path, (*text)?))));
        }
        checkouts.commit_main("the first edit");
        let main = checkouts.edited_main(&main)?;
        Ok(Self {
            checkouts,
            files,
            base,
            main,
        })
    }

    /// Whether `edits` leave another tree than the commit.
    fn differs_after(&self, edits: &[Edit]) -> bool {
        edits.iter().any(|(edited, text)| {
            let held = self.files.iter().find(|(path, _)| path == edited);
            held.map(|(_, held)| *held) != *text
        })
    }

    /// The commit laid over the base after `earlier`.
    fn head_after(&self, earlier: &[EarlierTree<'_>]) -> TestResult<ReadService> {
        self.checkouts.commit_after(Arc::clone(&self.base), earlier)
    }
}

/// The tree of `checkout` as one an index of a commit can follow.
fn uncommitted(checkout: &ReadService) -> EarlierTree<'_> {
    EarlierTree {
        index: checkout.index(),
        committed: None,
    }
}

/// Compares a commit that follows the edges of another tree with a whole build of a clean
/// checkout of it, and with the commit read over the base alone. First the checkout holds each
/// of `edits` over the commit, so that nothing of the edit may show in it. Then the edit is
/// committed too, and that commit follows the one before.
fn compare_successors(
    language: &Language,
    edits: &[(&'static str, &'static [Edit])],
) -> TestResult {
    let committed = Committed::new(language)?;
    let checkouts = &committed.checkouts;
    let before = stated_answers(&checkouts.whole_main()?, language.flow)?;
    let first = committed.head_after(&[])?;
    let (_, files) = checkouts.committed("HEAD")?;
    let first = EarlierTree {
        index: first.index(),
        committed: Some(&files),
    };
    let mut differing = Vec::new();
    for (edit, edits) in edits {
        if !committed.differs_after(edits) {
            continue;
        }
        checkouts.edit_main(edits)?;
        let edited = checkouts.edited_main(&committed.main)?;
        let edited = uncommitted(&edited);
        let head = committed.head_after(&[edited])?;
        let state = format!("the commit under {edit}");
        let head = stated_answers(&head, language.flow)?;
        differing.extend(differences(&state, &head, &before));

        checkouts.commit_main(edit);
        let clean = stated_answers(&checkouts.whole_main()?, language.flow)?;
        for (state, earlier) in [
            ("after no other tree", None),
            ("after the commit before", Some(first)),
            ("after the edited checkout", Some(edited)),
        ] {
            let head = committed.head_after(earlier.as_slice())?;
            let state = format!("the commit of {edit} {state}");
            let head = stated_answers(&head, language.flow)?;
            differing.extend(differences(&state, &head, &clean));
        }
        checkouts.restore_main(&committed.files, edits)?;
        checkouts.commit_main("the edit taken back");
    }
    assert_none_differ(&differing);
    Ok(())
}

/// [`compare_successors`] with every edit of `language`.
fn compare_every_successor(language: &Language, part: Part) -> TestResult {
    let edits = &language.edits[part.compared_evenly(language.edits.len())];
    compare_successors(language, edits)
}

/// [`compare_successors`] with the edits of `language` that take a name from the files that
/// use it.
fn compare_lost_names(language: &Language, part: Part) -> TestResult {
    let takes = |edit: &str| {
        let words = ["renamed", "removed", "goes"];
        words.iter().any(|word| edit.contains(word))
    };
    let edits = language.edits.iter().filter(|(edit, _)| takes(edit));
    let edits = edits.copied().collect::<Vec<_>>();
    compare_successors(language, &edits[part.compared_evenly(edits.len())])
}

in_parts! {
    a_rust_commit_after_another_tree_reads_as_a_clean_one:
        compare_every_successor(&RUST) in first second third fourth fifth sixth;
    a_python_commit_after_another_tree_reads_as_a_clean_one:
        compare_every_successor(&PYTHON) in first second third fourth fifth sixth;
    a_typescript_commit_after_another_tree_reads_as_a_clean_one:
        compare_every_successor(&TYPESCRIPT) in first second third fourth;
    an_angular_commit_after_another_tree_reads_as_a_clean_one:
        compare_every_successor(&ANGULAR) in first second third fourth;
    a_package_commit_after_another_tree_reads_as_a_clean_one:
        compare_every_successor(&PACKAGE) in first second;
    a_rust_commit_after_a_tree_with_other_names_reads_as_a_clean_one:
        compare_lost_names(&RUST_FOLLOWERS) in first second;
    a_python_commit_after_a_tree_with_other_names_reads_as_a_clean_one:
        compare_lost_names(&PYTHON_FOLLOWERS) in first second;
    a_typescript_commit_after_a_tree_with_other_names_reads_as_a_clean_one:
        compare_lost_names(&TYPESCRIPT_FOLLOWERS) in first second;
}

#[test]
fn a_commit_under_an_edited_manifest_reads_as_a_clean_one() -> TestResult {
    compare_successors(
        &RUST,
        &[("an edited manifest and crate root", MANIFEST_EDITS)],
    )
}

/// The files the static resolution runs again while `read` reads a commit.
fn resolved_again<T>(read: impl FnOnce() -> TestResult<Option<T>>) -> TestResult<usize> {
    let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
        .capture("rift_analysis=info")
        .install()?;
    read()?.ok_or("the checkout stands on the commit")?;
    let records = drain.queued_records();
    let passes = records
        .iter()
        .filter(|record| record.operation() == "analysis.static_replay");
    let mut resolved = 0;
    for pass in passes {
        let fields: serde_json::Value = serde_json::from_str(pass.fields())?;
        let files = fields["recomputed_files"].as_str();
        resolved += files.ok_or("resolved file count")?.parse::<usize>()?;
    }
    Ok(resolved)
}

/// The commit of an edit the checkout already resolved resolves fewer files than over the base
/// alone, where the files that use the renamed name follow it again.
#[test]
fn a_commit_of_a_resolved_edit_resolves_fewer_files() -> TestResult {
    for language in [&RUST_FOLLOWERS, &PYTHON_FOLLOWERS, &TYPESCRIPT_FOLLOWERS] {
        let committed = Committed::new(language)?;
        let mut edits = language.edits.iter();
        let renaming = edits.find(|(edit, _)| edit.contains("renamed"));
        let (edit, edits) = renaming.ok_or("an edit renames a name")?;
        committed.checkouts.edit_main(edits)?;
        let edited = committed.checkouts.edited_main(&committed.main)?;
        committed.checkouts.commit_main(edit);
        let over_base = resolved_again(|| committed.head_after(&[]).map(Some))?;
        let limits = WorkspaceIndexLimits::default();
        let after_edited = resolved_again(|| in_memory(&edited, limits))?;
        assert!(
            after_edited < over_base,
            "{edit}: {after_edited} files after the edited checkout, {over_base} over the base"
        );
    }
    Ok(())
}

/// The first comparison after a commit adds a Python file. Two tracked modules are
/// absent from the checkout index, but the startup comparison already placed both.
#[test]
fn a_new_commit_keeps_the_modules_prepared_at_startup() -> TestResult {
    let mut files = tree_of(&TYPESCRIPT);
    files.extend([
        ("made/value.ts", "export function value() { return 1; }\n"),
        ("made/index.ts", "export * from './value';\n"),
    ]);
    let checkouts =
        LinkedWorktree::of(&[("main", &files), ("ignored", &[(".gitignore", "made/\n")])])?;
    let main = checkouts.whole_main()?;
    let limits = WorkspaceIndexLimits::default();
    in_memory(&main, limits)?.ok_or("the initial comparison")?;
    checkouts.edit_main(&[("new.py", Some("def added():\n    return 1\n"))])?;
    checkouts.commit_main("another source");
    checkouts.edit_main(&[("new.py", Some("def edited():\n    return 2\n"))])?;
    let edited = checkouts.edited_main(&main)?;

    let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
        .capture("rift_analysis=info")
        .install()?;
    let after = in_memory(&edited, limits)?.ok_or("the comparison after the commit")?;
    drop(recorder);
    let records = drain.queued_records();
    let mut placements = Vec::new();
    let mut carried = 0;
    for record in &records {
        match record.operation() {
            "analysis.ecmascript_placements" => {
                let fields: serde_json::Value = serde_json::from_str(record.fields())?;
                placements.push(fields["kept"] == "true");
            }
            "analysis.captured_admission" => {
                let fields: serde_json::Value = serde_json::from_str(record.fields())?;
                if fields["files"] == "3" {
                    let count = fields["carried_files"].as_str().ok_or("carried files")?;
                    carried += count.parse::<usize>()?;
                }
            }
            _ => {}
        }
    }
    assert_eq!((placements, carried), (vec![true], 2));
    let answered = tree_answers(&after, TYPESCRIPT.flow)?;
    let whole = tree_answers(&from_repository(&main)?, TYPESCRIPT.flow)?;
    assert_none_differ(&differences("the new commit", &answered, &whole));
    Ok(())
}

#[test]
fn comparing_a_new_commit_resolves_no_files_until_a_graph_read() -> TestResult {
    let checkouts = LinkedWorktree::of(&[("main", &tree_of(&TYPESCRIPT))])?;
    let main = checkouts.whole_main()?;
    let limits = main.workspace_limits();
    in_memory(&main, limits)?.ok_or("first commit")?;
    checkouts.edit_main(&[("new.py", Some("def added(): return 1\n"))])?;
    checkouts.commit_main("another source");
    checkouts.edit_main(&[("new.py", Some("def edited(): return 2\n"))])?;
    let edited = checkouts.edited_main(&main)?;
    edited.expect_first_comparison(
        SourceVisibility::default(),
        TextFileInclusion::default(),
        LanguageFileSelections::default(),
    );
    let ask = serde_json::from_value(serde_json::json!({"from": {"revision":"HEAD"}}))?;
    let resolved = resolved_again(|| {
        edited.prepare_commit(&|| false)?;
        let root = edited.index().root();
        let delta = crate::change::local_change(root, &ask, (&edited).into(), limits, &|| false)?;
        assert!(!delta.changes.is_empty());
        Ok(Some(()))
    })?;
    assert_eq!(resolved, 0);
    let full = in_memory(&edited, limits)?.ok_or("graph")?;
    let repeated = in_memory(&edited, limits)?.ok_or("shared graph")?;
    assert!(std::ptr::eq(full.index(), repeated.index()));
    let clean = tree_answers(&from_repository(&main)?, TYPESCRIPT.flow)?;
    let actual = tree_answers(&full, TYPESCRIPT.flow)?;
    assert_none_differ(&differences("the graph after change", &actual, &clean));
    Ok(())
}

/// The files of [`RUST`] with one that is not text and one the next commit ignores.
fn with_unindexed_files() -> TestResult<LinkedWorktree> {
    let mut files = tree_of(&RUST);
    files.push(("docs/image.png", "\0image"));
    files.push(("made/out.rs", "pub fn made() -> u32 {\n    1\n}\n"));
    let ignored: &[(&str, &str)] = &[(".gitignore", "made/\n")];
    LinkedWorktree::of(&[("main", files.as_slice()), ("ignored", ignored)])
}

/// Takes the blobs `files` name at `paths` out of the repository of the checkout at `root`.
fn hide_blobs(root: &Path, files: &[TreeFile], paths: &[&str]) -> TestResult {
    for path in paths {
        let file = files.iter().find(|file| file.path() == *path);
        let id = file.ok_or("the commit holds the file")?.blob_id();
        let (folder, name) = id.split_at(2);
        let object = root.join(".git/objects").join(folder).join(name);
        std::fs::rename(&object, object.with_extension("hidden"))?;
    }
    Ok(())
}

/// A commit takes each file whose blob the commit before names from there: one the base
/// holds, one the checkout ignores and one that is not text. The repository lacks their
/// blobs, so the commit cannot be read without the one before. It is read as a comparison of
/// the checkout reads it, and both snapshots name it in their addresses.
#[test]
fn a_commit_reads_no_blob_the_one_before_named() -> TestResult {
    const USER: &str =
        "use crate::shape::Shape;\npub fn user(shape: &Shape) -> u32 {\n    shape.area()\n}\n";
    let checkouts = with_unindexed_files()?;
    let main = checkouts.whole_main()?;
    let base = main.workspace_index_handle();
    let limits = WorkspaceIndexLimits::default();
    assert!(in_memory(&main, limits)?.is_some());
    let (_, files) = checkouts.committed("HEAD")?;
    checkouts.edit_main(&[("src/user.rs", Some(USER))])?;
    checkouts.commit_main("an edit");
    let edited = checkouts.edited_main(&main)?;
    let alone = checkouts.commit_over(Arc::clone(&base))?;
    let whole = tree_answers(&from_repository(&main)?, RUST.flow)?;

    let hidden = ["src/shape.rs", "made/out.rs", "docs/image.png"];
    hide_blobs(main.index().root(), &files, &hidden)?;
    assert!(checkouts.commit_over(base).is_err());
    let after = in_memory(&edited, limits)?.ok_or("the checkout stands on the commit")?;
    let state = "a commit after the one before";
    let answered = tree_answers(&after, RUST.flow)?;
    assert_none_differ(&differences(state, &answered, &whole));
    assert_eq!(after.index().warnings(), alone.index().warnings());
    let image = ProjectPath::new("docs/image.png")?;
    let mut warned = after.index().warnings().iter();
    assert!(warned.any(|warning| *warning.path() == image));
    Ok(())
}

/// A file at whose path the commit before names another blob is read, also when that one left
/// it out.
#[test]
fn a_commit_reads_the_blobs_the_one_before_did_not_name() -> TestResult {
    let checkouts = with_unindexed_files()?;
    let main = checkouts.whole_main()?;
    let limits = WorkspaceIndexLimits::default();
    assert!(in_memory(&main, limits)?.is_some());
    checkouts.edit_main(&[
        ("made/out.rs", Some("pub fn remade() -> u32 {\n    2\n}\n")),
        ("docs/image.png", Some("text now\n")),
        ("docs/guide.md", Some("\0binary now")),
    ])?;
    checkouts.commit_main("other bytes");
    let edited = checkouts.edited_main(&main)?;
    let alone = checkouts.commit_over(main.workspace_index_handle())?;
    let after = in_memory(&edited, limits)?.ok_or("the checkout stands on the commit")?;
    let whole = tree_answers(&from_repository(&main)?, RUST.flow)?;
    let state = "a commit of other bytes";
    let answered = tree_answers(&after, RUST.flow)?;
    assert_none_differ(&differences(state, &answered, &whole));
    assert_eq!(after.index().warnings(), alone.index().warnings());
    Ok(())
}

/// A file the commit before read counts against the limit of files as one read now does.
#[test]
fn a_commit_past_the_file_limit_is_refused_after_the_one_before() -> TestResult {
    const LATER: &str = "def later():\n    return 3\n";
    let files: &[(&str, &str)] = &[
        ("first.py", "def first():\n    return 1\n"),
        ("second.py", "def second():\n    return 2\n"),
    ];
    let checkouts = LinkedWorktree::of(&[("main", files)])?;
    let main = checkouts.whole_main()?;
    let limits = WorkspaceIndexLimits::new(2, 1024, 4096, 8)?;
    let base = Arc::new(whole_index_within(main.index().root(), limits)?);

    checkouts.edit_main(&[("second.py", None), ("third.py", Some(LATER))])?;
    checkouts.commit_main("another second file");
    let first = checkouts.index_after("HEAD", Arc::clone(&base), &[], limits)?;
    let (_, files) = checkouts.committed("HEAD")?;
    let first = EarlierTree {
        index: &first,
        committed: Some(&files),
    };
    checkouts.edit_main(&[("second.py", Some("def second():\n    return 2\n"))])?;
    checkouts.commit_main("three files");
    let refusal = |built: TestResult<()>| -> TestResult<ErrorSlug> {
        let error = built.err().ok_or("three files are past the limit")?;
        let error = error.downcast_ref::<RiftError>().ok_or("a named refusal")?;
        Ok(error.slug())
    };
    let whole = refusal(from_repository_within(&main, limits).map(drop))?;
    assert_eq!(whole, errors::index::workspace_too_many_files::SLUG);
    let (alone, after): (&[EarlierTree<'_>], _) = (&[], [first]);
    for earlier in [alone, after.as_slice()] {
        let built = checkouts.index_after("HEAD", Arc::clone(&base), earlier, limits);
        assert_eq!(refusal(built.map(drop))?, whole);
    }
    Ok(())
}

/// The snapshot of `HEAD` read over the index in memory of `current`.
fn in_memory(
    current: &ReadService,
    limits: WorkspaceIndexLimits,
) -> TestResult<Option<ReadService>> {
    Ok(current.at_commit_in_memory(
        &head(),
        limits,
        &SourceVisibility::default(),
        (
            &TextFileInclusion::default(),
            &LanguageFileSelections::default(),
        ),
        HistoryConfiguration::default(),
        &|| false,
    )?)
}

fn head() -> SourceStateSelection {
    SourceStateSelection {
        revision: Some(RevisionId("HEAD".to_owned())),
        cached: false,
        submodule: None,
    }
}

/// The snapshot of `HEAD` built from the repository alone.
fn from_repository(current: &ReadService) -> TestResult<ReadService> {
    from_repository_within(current, WorkspaceIndexLimits::default())
}

/// As [`from_repository`], under `limits`.
fn from_repository_within(
    current: &ReadService,
    limits: WorkspaceIndexLimits,
) -> TestResult<ReadService> {
    Ok(ReadService::at_source_state(
        (current.index().root(), SymbolNamespace::Local),
        &head(),
        limits,
        &SourceVisibility::default(),
        (
            &TextFileInclusion::default(),
            &LanguageFileSelections::default(),
        ),
        HistoryConfiguration::default(),
        (
            current.index().content_cache().clone(),
            SnapshotDocumentation::LeftOut,
        ),
        (&|| false, &|| {}),
        &|_| Ok(()),
    )?)
}

/// Every read of symbols, edges and flows at `HEAD`, before and after a new commit, from the
/// main checkout and from a worktree over its index.
#[test]
fn reads_at_the_checked_out_commit_answer_from_memory() -> TestResult {
    let files = tree_of(&RUST);
    let checkouts = LinkedWorktree::of(&[("main", files.as_slice())])?;
    let mut differing = Vec::new();
    let mut compare = |state: &str, current: &ReadService| -> TestResult {
        let held = in_memory(current, WorkspaceIndexLimits::default())?;
        let held = held.ok_or("the checkout stands on the commit")?;
        differing.extend(differences(
            state,
            &tree_answers(&held, RUST.flow)?,
            &tree_answers(&from_repository(current)?, RUST.flow)?,
        ));
        Ok(())
    };
    let base = checkouts.main_index()?;
    let main = checkouts.whole_main()?;
    compare("no edit", &main)?;

    let worktree = checkouts.overlay_on(base)?;
    checkouts.edit(MANIFEST_EDITS)?;
    compare("an edited worktree", &checkouts.edited(&worktree)?)?;

    checkouts.edit_main(MANIFEST_EDITS)?;
    let edited = checkouts.edited_main(&main)?;
    compare("an edited main checkout", &edited)?;

    checkouts.commit_main("the edits");
    compare("a new commit", &checkouts.edited_main(&edited)?)?;
    assert_none_differ(&differing);
    Ok(())
}

/// The publications of one base read a commit once, and one built whole reads it anew.
#[test]
fn the_publications_of_a_base_share_the_commit() -> TestResult {
    let files = tree_of(&RUST);
    let checkouts = LinkedWorktree::of(&[("main", files.as_slice())])?;
    let limits = WorkspaceIndexLimits::default();
    let index = |service: &ReadService| -> TestResult<_> {
        let held = in_memory(service, limits)?.ok_or("the checkout stands on the commit")?;
        Ok(held.workspace_index_handle())
    };
    let main = checkouts.whole_main()?;
    let held = index(&main)?;
    checkouts.edit_main(MANIFEST_EDITS)?;
    let edited = checkouts.edited_main(&main)?;
    assert!(Arc::ptr_eq(&held, &index(&edited)?));
    assert!(!Arc::ptr_eq(&held, &index(&checkouts.whole_main()?)?));
    let others = limits.with_read_bounds(8)?;
    assert!(
        in_memory(&edited, others)?.is_none(),
        "the index in memory was built under other bounds"
    );
    Ok(())
}

/// Git names the blob of a file it once converted, also after the rule that converted it is
/// gone. The checkout then holds other bytes than the commit, and Git converts none of them.
#[test]
fn a_file_converted_under_a_removed_rule_is_read_from_the_commit() -> TestResult {
    let checkouts = LinkedWorktree::of(&[(
        "main",
        &[
            (".gitattributes", "*.rs text eol=crlf\n"),
            (
                "Cargo.toml",
                "[package]\nname = \"beacon\"\nversion = \"1.0.0\"\nedition = \"2021\"\n",
            ),
            (
                "src/lib.rs",
                "pub fn lit() {\r\n    dark();\r\n}\r\npub fn dark() {}\r\n",
            ),
        ],
    )])?;
    checkouts.edit_main(&[(".gitattributes", Some("*.rs -text\n"))])?;
    let main = checkouts.whole_main()?;
    let path = ProjectPath::new("src/lib.rs")?;
    let captured = main.index().captured_file_identity(&path);
    assert!(
        matches!(captured, Some(FileIdentity::Blob { .. })),
        "Git names the blob of the converted file: {captured:?}"
    );
    let held = in_memory(&main, WorkspaceIndexLimits::default())?;
    let held = held.ok_or("the checkout stands on the commit")?;
    let flow = ("lit", "dark");
    assert_none_differ(&differences(
        "a removed rule",
        &tree_answers(&held, flow)?,
        &tree_answers(&from_repository(&main)?, flow)?,
    ));
    Ok(())
}

/// A worktree can outlive the checkout whose index it lies over.
#[test]
fn a_base_without_a_repository_leaves_the_commit_to_the_repository() -> TestResult {
    let files = tree_of(&RUST);
    let checkouts = LinkedWorktree::of(&[("main", files.as_slice())])?;
    let unversioned = tempfile::tempdir()?;
    for (path, text) in &files {
        let path = unversioned.path().join(path);
        std::fs::create_dir_all(path.parent().ok_or("a file has a folder")?)?;
        std::fs::write(path, text)?;
    }
    let worktree = checkouts.overlay_on(Arc::new(whole_index(unversioned.path())?))?;
    assert!(in_memory(&worktree, WorkspaceIndexLimits::default())?.is_none());
    Ok(())
}

/// The files that differ between the checkout and its commit in [`CommitReads`]: more than the
/// 32 that a build reads before it parses them on several workers.
const DIFFERING: usize = 40;

/// How long the test waits for one answer before it counts the read as blocked for good.
const ANSWERED_WITHIN: Duration = Duration::from_secs(30);

/// The stack of a worker that serves reads, which can hold one build inside another.
const WORKER_STACK_BYTES: usize = 8 * 1024 * 1024;

type HeadRead = Result<Arc<WorkspaceIndex>, String>;

/// Reads of `HEAD` and of the current tree on a pool of two workers. An answer that does not
/// come fails the test, which joins no worker.
struct CommitReads {
    current: Arc<ReadService>,
    pool: rayon::ThreadPool,
    heads: (Sender<HeadRead>, Receiver<HeadRead>),
    others: (Sender<String>, Receiver<String>),
    _checkouts: LinkedWorktree,
}

impl CommitReads {
    const WORKERS: usize = 2;

    fn new() -> TestResult<Self> {
        let source = |number: usize, answer: usize| {
            format!("pub fn lamp_{number}() -> usize {{\n    {answer}\n}}\n")
        };
        let root = (0..DIFFERING)
            .map(|number| format!("pub mod lamp_{number};\n"))
            .chain(["pub fn lit() -> usize {\n    lamp_1::lamp_1()\n}\n".to_owned()])
            .collect::<String>();
        let manifest = "[package]\nname = \"beacon\"\nversion = \"1.0.0\"\nedition = \"2021\"\n";
        let mut files = vec![
            ("Cargo.toml".to_owned(), manifest.to_owned()),
            ("src/lib.rs".to_owned(), root),
        ];
        files.extend(
            (0..DIFFERING).map(|number| (format!("src/lamp_{number}.rs"), source(number, 1))),
        );
        let committed = files
            .iter()
            .map(|(path, text)| (path.as_str(), text.as_str()))
            .collect::<Vec<_>>();
        let checkouts = LinkedWorktree::of(&[("main", committed.as_slice())])?;
        let main = checkouts.main_index()?.root().to_path_buf();
        for number in 0..DIFFERING {
            let path = main.join(format!("src/lamp_{number}.rs"));
            std::fs::write(path, source(number, 2))?;
        }
        Ok(Self {
            current: Arc::new(checkouts.whole_main()?),
            pool: rayon::ThreadPoolBuilder::new()
                .num_threads(Self::WORKERS)
                .stack_size(WORKER_STACK_BYTES)
                .build()?,
            heads: mpsc::channel(),
            others: mpsc::channel(),
            _checkouts: checkouts,
        })
    }

    /// Queues a read of `HEAD` that begins with `first`.
    fn read_head(&self, first: impl FnOnce() + Send + 'static) {
        let (current, answer) = (Arc::clone(&self.current), self.heads.0.clone());
        self.pool.spawn(move || {
            first();
            let read = in_memory(&current, WorkspaceIndexLimits::default())
                .and_then(|held| held.ok_or_else(|| "the checkout left the commit".into()))
                .map(|held| held.workspace_index_handle());
            let _ = answer.send(read.map_err(|error| error.to_string()));
        });
    }

    /// Queues a read of `HEAD` that runs `during` inside its build of the commit.
    fn build_head(&self, during: impl Fn() + Send + 'static) {
        let (current, answer) = (Arc::clone(&self.current), self.heads.0.clone());
        self.pool.spawn(move || {
            let read = head_built_with(&current, &during);
            let _ = answer.send(read.map_err(|error| error.to_string()));
        });
    }

    /// Queues a read of the current tree that begins with `first`.
    fn read_current(&self, first: impl FnOnce() + Send + 'static) {
        let (current, answer) = (Arc::clone(&self.current), self.others.0.clone());
        self.pool.spawn(move || {
            first();
            let _ = answer.send(map_of(&current));
        });
    }

    /// Requires an answer of each queued read: `heads` of `HEAD`, all of one tree that reads as
    /// the snapshot built from the repository, and `others` of the current tree.
    fn assert_answered(&self, heads: usize, others: usize) -> TestResult {
        let answer = || -> TestResult<Arc<WorkspaceIndex>> {
            Ok(self.heads.1.recv_timeout(ANSWERED_WITHIN)??)
        };
        let first = answer()?;
        for _ in 1..heads {
            assert!(Arc::ptr_eq(&first, &answer()?), "the reads share one tree");
        }
        let current = map_of(&self.current);
        for _ in 0..others {
            assert_eq!(self.others.1.recv_timeout(ANSWERED_WITHIN)?, current);
        }
        let held = in_memory(&self.current, WorkspaceIndexLimits::default())?;
        let held = held.ok_or("the checkout stands on the commit")?;
        assert!(Arc::ptr_eq(&first, &held.workspace_index_handle()));
        let flow = ("lit", "lamp_1");
        assert_none_differ(&differences(
            "a commit read by several workers",
            &tree_answers(&held, flow)?,
            &tree_answers(&from_repository(&self.current)?, flow)?,
        ));
        Ok(())
    }
}

/// The map of the tree `service` serves.
fn map_of(service: &ReadService) -> String {
    serde_json::to_string(&service.workspace_map()).unwrap_or_else(|error| error.to_string())
}

/// The index of `HEAD` in memory, with `during` run by the build where it lists the files.
fn head_built_with(current: &ReadService, during: &dyn Fn()) -> TestResult<Arc<WorkspaceIndex>> {
    let root = current.index().root();
    let repository = Repository::open(root)?;
    let head = repository.resolve("HEAD")?;
    let commit = head.commit_id();
    let selected = repository.select_source(GitSourceState::Commit(head), None)?;
    let rules = CommitRules {
        limits: WorkspaceIndexLimits::default(),
        visibility: SourceVisibility::default(),
        inclusion: TextFileInclusion::default(),
        languages: LanguageFileSelections::default(),
    };
    let visible = RevisionPaths::build(root, &rules.visibility)?;
    let files = || {
        during();
        selected.files(&|path| visible.includes(path))
    };
    let index = current.commit_index_until((&selected, &commit), &rules, &files, &|| false)?;
    Ok(index.ok_or("the checkout stands on the commit")?)
}

/// A worker that waits for a part of its build takes on the reads queued behind it. Those that
/// ask for the same commit answer on that worker, inside the build it has not finished.
#[test]
fn reads_taken_on_inside_a_build_of_the_commit_answer() -> TestResult {
    let reads = CommitReads::new()?;
    // Reads of the current tree hold every other worker until the build has taken on the
    // queue, so no other worker takes a read off it.
    let gate = Arc::new(Barrier::new(CommitReads::WORKERS));
    for _ in 1..CommitReads::WORKERS {
        let gate = Arc::clone(&gate);
        reads.read_current(move || {
            gate.wait();
            gate.wait();
        });
    }
    gate.wait();
    let (building, is_building) = mpsc::channel();
    let (queued, is_queued) = mpsc::channel::<()>();
    reads.build_head(move || {
        let _ = building.send(());
        let _ = is_queued.recv();
        while let Some(rayon::Yield::Executed) = rayon::yield_now() {}
        gate.wait();
    });
    is_building.recv_timeout(ANSWERED_WITHIN)?;
    reads.read_head(|| {});
    reads.read_current(|| {});
    reads.read_head(|| {});
    queued.send(())?;
    reads.assert_answered(3, CommitReads::WORKERS)
}

/// Reads that ask for one commit at the same time all answer, and share one tree.
#[test]
fn reads_that_ask_for_a_commit_at_once_share_one_tree() -> TestResult {
    let reads = CommitReads::new()?;
    let start = Arc::new(Barrier::new(CommitReads::WORKERS + 1));
    for _ in 0..CommitReads::WORKERS {
        let start = Arc::clone(&start);
        reads.read_head(move || {
            start.wait();
        });
    }
    for _ in 0..CommitReads::WORKERS {
        reads.read_current(|| {});
        reads.read_head(|| {});
    }
    start.wait();
    reads.assert_answered(2 * CommitReads::WORKERS, CommitReads::WORKERS)
}

/// The kinds of edits a commit is compared after in everything it answers. The edited files
/// carry documentation, and other files use their names.
const RUST_COMMITS: Language = Language {
    edits: &[
        (
            "an edited documented file",
            &[(
                "src/area.rs",
                Some(
                    "use crate::shape::{Named, Shape};\n/// Measures twice.\nimpl Shape {\n    pub fn area(&self) -> u32 {\n        scale() * self.side\n    }\n}\nimpl Named for Shape {\n    fn name(&self) -> u32 {\n        self.area() + 1\n    }\n}\n/// The scale of a shape.\npub fn scale() -> u32 {\n    shade()\n}\n/// A note on shades.\npub fn shade() -> u32 {\n    3\n}\n",
                ),
            )],
        ),
        ("a deleted file", &[("src/plain.rs", None)]),
        (
            "a renamed file",
            &[
                ("src/area.rs", None),
                (
                    "src/region.rs",
                    Some(
                        "use crate::shape::Shape;\n/// Measures.\nimpl Shape {\n    pub fn area(&self) -> u32 {\n        self.side * scale()\n    }\n}\n/// The scale of a shape.\npub fn scale() -> u32 {\n    2\n}\n",
                    ),
                ),
                (
                    "src/lib.rs",
                    Some(
                        "#[path = \"region.rs\"]\npub mod area;\npub mod outer;\n#[path = \"odd/place.rs\"]\npub mod placed;\npub mod plain;\npub mod shape;\npub mod user;\npub mod fill_a;\npub mod fill_b;\npub mod fill_c;\npub mod fill_d;\npub mod fill_e;\npub mod fill_f;\npub mod fill_g;\npub mod fill_h;\npub mod fill_i;\npub mod fill_j;\n",
                    ),
                ),
            ],
        ),
        ("an edited manifest and crate root", MANIFEST_EDITS),
    ],
    ..RUST
};

const PYTHON_COMMITS: Language = Language {
    edits: &[
        (
            "an edited documented file",
            &[(
                "beacon/shape.py",
                Some(
                    "class Shape:\n    \"\"\"A shape with sides.\"\"\"\n\n    def side(self):\n        return shade()\n\n\ndef area():\n    \"\"\"Measures.\"\"\"\n    return scale()\n\n\ndef scale():\n    return shade()\n\n\ndef shade():\n    \"\"\"A note on shades.\"\"\"\n    return 3\n",
                ),
            )],
        ),
        ("a deleted file", &[("beacon/plain.py", None)]),
        (
            "a renamed file",
            &[
                ("beacon/shape.py", None),
                (
                    "beacon/form.py",
                    Some(
                        "class Shape:\n    \"\"\"A shape.\"\"\"\n\n    def side(self):\n        return scale()\n\n\ndef area():\n    return scale()\n\n\ndef scale():\n    return 2\n",
                    ),
                ),
                (
                    "beacon/__init__.py",
                    Some("from .form import Shape, area\n"),
                ),
            ],
        ),
        (
            "an edited manifest",
            &[(
                "pyproject.toml",
                Some("[project]\nname = \"lantern\"\nversion = \"2.0.0\"\n"),
            )],
        ),
    ],
    ..PYTHON
};

const TYPESCRIPT_COMMITS: Language = Language {
    edits: &[
        (
            "an edited documented file",
            &[(
                "src/shape.ts",
                Some(
                    "/** A shape with sides. */\nexport interface Shape {\n  side: number;\n  name: string;\n}\n/** Measures. */\nexport function area(shape: Shape): number {\n  return scale() * shape.side;\n}\nexport function scale(): number {\n  return shade();\n}\n/** A note on shades. */\nexport function shade(): number {\n  return 3;\n}\n",
                ),
            )],
        ),
        ("a deleted file", &[("src/plain.ts", None)]),
        (
            "a renamed file",
            &[
                ("src/shape.ts", None),
                (
                    "src/form.ts",
                    Some(
                        "/** A shape. */\nexport interface Shape {\n  side: number;\n  name: string;\n}\nexport function area(shape: Shape): number {\n  return shape.side * scale();\n}\nexport function scale(): number {\n  return 2;\n}\n",
                    ),
                ),
                (
                    "src/index.ts",
                    Some("export * from './form';\nexport { plain as simple } from './plain';\n"),
                ),
            ],
        ),
        (
            "an edited manifest",
            &[(
                "package.json",
                Some("{\"name\": \"lantern\", \"version\": \"2.0.0\"}\n"),
            )],
        ),
    ],
    ..TYPESCRIPT
};

/// The syntax of a component and of its template is read again under the framework.
const ANGULAR_COMMITS: Language = Language {
    edits: &[
        (
            "an edited component and template",
            &[
                (
                    "src/page.ts",
                    Some(
                        "import { Component } from '@angular/core';\nimport { scale } from './scale';\n/** Shows a page. */\n@Component({ selector: 'app-page', templateUrl: './page.html' })\nexport class Page {\n  title = 'page';\n  note = 'a note';\n  size(): number {\n    return scale() + 1;\n  }\n}\n",
                    ),
                ),
                (
                    "src/page.html",
                    Some("<h1 (click)=\"size()\">{{ title }} {{ note }}</h1>\n"),
                ),
            ],
        ),
        (
            "a component that stops owning an unchanged template",
            &[(
                "src/page.ts",
                Some(
                    "import { Component } from '@angular/core';\n@Component({ selector: 'app-page', template: '<i>{{ title }}</i>' })\nexport class Page {\n  title = 'page';\n}\n",
                ),
            )],
        ),
        (
            "a component that starts owning an unchanged template",
            &[(
                "src/loose.ts",
                Some(
                    "import { Component } from '@angular/core';\n@Component({ selector: 'app-loose', templateUrl: './loose.html' })\nexport class Loose {\n  note = 'loose';\n}\n",
                ),
            )],
        ),
    ],
    ..ANGULAR
};

/// Everything a commit answers: what [`stated_answers`] reads, and the searches of `queries`.
fn commit_answers(
    service: &ReadService,
    flow: (&str, &str),
    (searches, queries): (&Searches, &Queries),
) -> TestResult<Answers> {
    let mut answers = stated_answers(service, flow)?;
    searches.publish(service)?;
    answers.push(("search", searches.rows(service, &queries.0)?));
    Ok(answers)
}

/// What [`tree_answers`] reads, the references to each symbol, the documentation, and the
/// files held and left out.
fn stated_answers(service: &ReadService, flow: (&str, &str)) -> TestResult<Answers> {
    let index = service.index();
    let mut answers = tree_answers(service, flow)?;
    answers.push(("references", reference_rows(service)?));
    answers.push(("documentation", documentation_rows(index)?));
    let files = index.text_files();
    let files = files.map(|file| (file.path().as_str(), file.executable(), file.content()));
    answers.push(("files", files.map(|file| format!("{file:?}")).collect()));
    let left_out = index.warnings().iter();
    let mut left_out = left_out
        .map(|warning| {
            let reason = std::mem::discriminant(warning);
            format!("{} {reason:?}", warning.path().as_str())
        })
        .collect::<Vec<_>>();
    left_out.sort();
    answers.push(("files left out", left_out));
    Ok(answers)
}

/// The captured references to each symbol `service` declares or uses that has some, and each
/// refusal and answer that lacks a file.
fn reference_rows(service: &ReadService) -> TestResult<Vec<String>> {
    let index = service.index();
    let mut targets = BTreeSet::new();
    for file in index.files() {
        for position in 0..file.syntax().symbols().len() {
            targets.extend(index.symbol_fqdn_at(file.path(), position)?);
        }
    }
    for used in index.static_uses() {
        if let NormalizedTarget::Symbol(target) = used.target {
            targets.insert(target);
        }
    }
    let mut rows = Vec::new();
    for target in &targets {
        let references = match captured_graph_references(service, target, false) {
            Ok(references) => references,
            Err(refusal) => {
                rows.push(format!("{} {refusal}", target.as_str()));
                continue;
            }
        };
        let mut found = Vec::new();
        for occurrence in &references.occurrences {
            found.push(serde_json::to_string(occurrence)?);
        }
        found.sort();
        if !found.is_empty() || !references.complete {
            let complete = references.complete;
            rows.push(format!(
                "{} complete: {complete} {found:?}",
                target.as_str()
            ));
        }
    }
    Ok(rows)
}

/// The documentation blocks `index` answers with, with their sources, and its warnings.
fn documentation_rows(index: &WorkspaceIndex) -> TestResult<Vec<String>> {
    let layer = index.documentation_layer();
    let layer = layer.map_err(ToString::to_string)?;
    let projection = DocumentationProjection::default().with_layer(layer);
    let below = index.base().map(|base| base.index().documentation());
    let mut rows = vec![format!(
        "{} blocks, {} mappings",
        layer.block_count(),
        layer.mapping_count()
    )];
    for collection in std::iter::once(index.documentation()).chain(below) {
        for block in &collection.index().blocks {
            let identity = DocumentIdentity::for_documentation_block(&block.identity.0)?;
            if let Some(hit) = projection.hit(&identity) {
                rows.push(serde_json::to_string(&(&hit.block, &hit.source))?);
            }
        }
    }
    let warnings = index.documentation_warnings();
    rows.extend(warnings.map(|warning| format!("{warning:?}")));
    rows.sort();
    rows.dedup();
    Ok(rows)
}

/// A file nested deeper than its parser reads. It is of another language than `language`, so
/// that what the tree lacks says nothing of the compared files.
fn unparsed_file(language: &Language) -> (&'static str, String) {
    let (open, close) = ("(".repeat(600), ")".repeat(600));
    let mut files = language.files.iter();
    let is_rust = files.any(|(path, _)| *path == "Cargo.toml");
    if is_rust {
        ("beside/deep.py", format!("deep = {open}1{close}\n"))
    } else {
        (
            "beside/deep.rs",
            format!("pub fn deep() {{ {open}1{close}; }}\n"),
        )
    }
}

/// Compares everything a commit answers with a whole build of a clean checkout of it.
///
/// The commit of an edit is read over the index the checkout had before the edit, alone and
/// after the edited checkout, which already resolved the same tree. The next commit is read
/// under an edit of the same files that is not committed. The commit before both is read over
/// the index of the last one.
fn compare_every_answer(language: &Language, part: Part) -> TestResult {
    const PAGE: &[Edit] = &[(
        "docs/more.md",
        Some("# More\n\nThe harbour holds a second lantern.\n"),
    )];
    let committed = tree_of(language);
    let (deep, text) = unparsed_file(language);
    let mut files: Vec<(&str, &str)> = committed.clone();
    files.extend([("docs/image.png", "\0image"), (deep, text.as_str())]);
    let searches = Searches::new()?;
    let mut differing = Vec::new();
    for (edit, edits) in &language.edits[part.compared_evenly(language.edits.len())] {
        let checkouts = LinkedWorktree::of(&[("the tree", files.as_slice())])?;
        let main = checkouts.whole_main()?;
        checkouts.edit_main(edits)?;
        let edited = checkouts.edited_main(&main)?;
        let mut queries = Queries::new();
        queries.learn(&main);
        queries.learn(&edited);
        let answers =
            |service: &ReadService| commit_answers(service, language.flow, (&searches, &queries));
        let before = answers(&main)?;
        assert!(foreign_syntax(main.index()).is_empty());
        for read in ["references", "documentation", "files left out"] {
            let mut held = before.iter().filter(|(held, _)| *held == read);
            let is_compared = held.any(|(_, rows)| !rows.is_empty());
            assert!(is_compared, "the tree has no {read}");
        }

        checkouts.commit_main(edit);
        let clean = answers(&checkouts.whole_main()?)?;
        for (state, earlier) in [
            ("alone", None),
            ("after the edited checkout", Some(uncommitted(&edited))),
        ] {
            let base = main.workspace_index_handle();
            let commit = checkouts.commit_after(base, earlier.as_slice())?;
            let state = format!("the commit of {edit} {state}");
            differing.extend(differences(&state, &answers(&commit)?, &clean));
        }

        checkouts.edit_main(PAGE)?;
        checkouts.commit_main("a page");
        let last = checkouts.main_index()?;
        let commit = checkouts.revision_over("HEAD~2", Arc::clone(&last))?;
        let state = format!("the commit two before, with {edit} since");
        differing.extend(differences(&state, &answers(&commit)?, &before));

        let clean = answers(&checkouts.whole_main()?)?;
        checkouts.restore_main(&committed, edits)?;
        let commit = checkouts.commit_over(checkouts.main_index()?)?;
        let state = format!("the commit under main with {edit} taken back");
        differing.extend(differences(&state, &answers(&commit)?, &clean));
    }
    assert_none_differ(&differing);
    Ok(())
}

in_parts! {
    a_rust_commit_answers_everything_as_a_clean_checkout:
        compare_every_answer(&RUST_COMMITS) in first second third fourth;
    a_python_commit_answers_everything_as_a_clean_checkout:
        compare_every_answer(&PYTHON_COMMITS) in first second third fourth;
    a_typescript_commit_answers_everything_as_a_clean_checkout:
        compare_every_answer(&TYPESCRIPT_COMMITS) in first second third fourth;
    an_angular_commit_answers_everything_as_a_clean_checkout:
        compare_every_answer(&ANGULAR_COMMITS) in first second third;
}

#[test]
fn refused_lookup_in_a_commit_is_retried_on_the_next_read() -> TestResult {
    let files = [
        (
            "package.json",
            r#"{"name":"app","version":"1.0.0","type":"module"}"#,
        ),
        (
            "run.ts",
            "function leaf() {} export function run() { leaf(); }",
        ),
    ];
    let checkouts = LinkedWorktree::of(&[("main", &files)])?;
    checkouts.edit_main(&[("run.ts", Some("export function run() {}"))])?;
    let main = checkouts.whole_main()?;
    let read = || in_memory(&main, WorkspaceIndexLimits::default());
    let calls_leaf = |service: &ReadService| {
        service.index().static_uses().any(|used| {
            used.kind == rift_protocol::read::EdgeKind::Calls
                && matches!(used.target, NormalizedTarget::Symbol(target)
                    if target.as_str().ends_with("#leaf"))
        })
    };
    let first = rift_analysis::ResolutionBudget::new(1, || false)
        .enter(read)?
        .ok_or("commit under the edited checkout")?;
    assert!(!calls_leaf(&first));
    let second = read()?.ok_or("read the commit again")?;
    assert!(calls_leaf(&second));
    let third = read()?.ok_or("reuse the complete commit")?;
    assert!(Arc::ptr_eq(
        &second.workspace_index_handle(),
        &third.workspace_index_handle()
    ));
    Ok(())
}

#[test]
fn a_prepared_limited_commit_is_delivered_before_a_retry() -> TestResult {
    let files = [
        (
            "package.json",
            r#"{"name":"app","version":"1.0.0","type":"module"}"#,
        ),
        (
            "run.ts",
            "function leaf() {} export function run() { leaf(); }",
        ),
    ];
    let checkouts = LinkedWorktree::of(&[("main", &files)])?;
    checkouts.edit_main(&[("run.ts", Some("export function run() {}"))])?;
    let main = checkouts.whole_main()?;
    main.expect_first_comparison(
        SourceVisibility::default(),
        TextFileInclusion::default(),
        LanguageFileSelections::default(),
    );
    rift_analysis::ResolutionBudget::new(1, || false).enter(|| main.prepare_commit(&|| false))?;
    let read = || in_memory(&main, WorkspaceIndexLimits::default());
    let first = read()?.ok_or("prepared commit")?;
    assert!(
        first.index().has_limited_lookups(),
        "use the finished preparation"
    );
    let next = read()?.ok_or("commit read again")?;
    assert!(!next.index().has_limited_lookups());
    assert!(next.index().static_uses().any(|used| {
        used.kind == rift_protocol::read::EdgeKind::Calls
            && matches!(used.target, NormalizedTarget::Symbol(target) if target.as_str().ends_with("#leaf"))
    }));
    Ok(())
}
