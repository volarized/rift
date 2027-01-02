mod manifests;
mod rust_errors;

use std::error::Error;
use std::fs;

use rift_error::errors;
use rift_history::fixture::{commit_all, commit_settled, git, init, merge_conflict};
use rift_protocol::configuration::HistoryConfiguration;
use rift_protocol::read::ProjectPath as WireProjectPath;
use serde_json::{Value, json};

use super::*;
use crate::overlay_fixture::{Edit, LinkedWorktree, TREES};
use rift_protocol::read::{ReadWarning, ResultOrder, SearchHit, SourceAddress};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

mod sparse;

/// As [`super::local_change`], for a caller that waits for the whole answer.
fn whole_change(
    root: &Path,
    params: &ChangeSelection,
    current: &ReadService,
    limits: WorkspaceIndexLimits,
) -> Result<ChangeResult, RiftError> {
    super::local_change(root, params, current.into(), limits, &|| false)
}

/// As [`whole_change`], for a caller that asks for no entries of whole files.
fn local_change(
    root: &Path,
    params: &ChangeSelection,
    current: &ReadService,
    limits: WorkspaceIndexLimits,
) -> Result<ChangeResult, RiftError> {
    whole_change(root, params, current, limits).map(without_files)
}

/// `answer` without the entries of whole files: neither the page nor the total holds those of
/// the page.
fn without_files(mut answer: ChangeResult) -> ChangeResult {
    let listed = answer.changes.len();
    answer.changes.retain(|change| !is_of_a_file(change));
    answer.pagination.total -= (listed - answer.changes.len()) as u64;
    answer
}

/// Whether `change` is about a whole file: its sources name no range.
fn is_of_a_file(change: &ContributionChange) -> bool {
    let side = change.after.as_ref().or(change.before.as_ref());
    side.is_some_and(|side| side.source.range().is_none())
}

/// As [`super::search_change`], for a caller that waits for the whole answer.
fn search_change(
    root: &Path,
    params: (&SearchParams, SearchRows),
    selection: &ChangeSelection,
    current: &ReadService,
    limits: WorkspaceIndexLimits,
) -> Result<SearchResult, RiftError> {
    super::search_change(root, params, selection, current.into(), limits, &|| false)
}

/// One comparison over a fixture whose base revision carries the tag
/// `baseline`: `files` is written and committed on top of it, and whatever
/// `removed` names is deleted first.
struct Fixture {
    directory: tempfile::TempDir,
    limits: WorkspaceIndexLimits,
}

impl Fixture {
    /// Commits `base` as the tagged baseline, then writes `head` over it,
    /// deleting whatever `removed` names first, and commits that.
    fn revisions(
        base: &[(&str, &str)],
        head: &[(&str, &str)],
        removed: &[&str],
    ) -> TestResult<Self> {
        Self::baseline(base)?.head(head, removed)
    }

    /// Commits `base` as the tagged baseline.
    fn baseline(base: &[(&str, &str)]) -> TestResult<Self> {
        let directory = tempfile::tempdir()?;
        write_all(directory.path(), base)?;
        init(directory.path());
        commit_settled(
            directory.path(),
            "baseline",
            base.iter().map(|(path, _)| path),
        );
        git(directory.path(), &["tag", "baseline"]);
        Ok(Self {
            directory,
            limits: WorkspaceIndexLimits::default(),
        })
    }

    /// The same fixture under tighter index bounds.
    const fn under(mut self, limits: WorkspaceIndexLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Writes `head`, deletes `removed`, and commits the result.
    fn head(self, head: &[(&str, &str)], removed: &[&str]) -> TestResult<Self> {
        for path in removed {
            fs::remove_file(self.directory.path().join(path))?;
        }
        write_all(self.directory.path(), head)?;
        commit_all(self.directory.path(), "head");
        Ok(self)
    }

    /// Answers the comparison `params` asks for over this fixture, against a
    /// current index built from the working tree as it stands.
    fn search(&self, params: &serde_json::Value) -> Result<SearchResult, RiftError> {
        self.search_with_visibility(params, &SourceVisibility::default())
    }

    /// Uses the same source visibility for the current index and the comparison.
    fn search_with_visibility(
        &self,
        params: &serde_json::Value,
        visibility: &SourceVisibility,
    ) -> Result<SearchResult, RiftError> {
        let params: SearchParams =
            serde_json::from_value(params.clone()).expect("test parameters must deserialize");
        let change = params.change.clone().expect("the test names a change");
        let root = self.directory.path();
        let inclusion = TextFileInclusion::default();
        let history = HistoryConfiguration::default();
        let current = ReadService::build(root, self.limits, visibility, &inclusion, history)?;
        let params = (&params, SearchRows::Page);
        search_change(root, params, &change, &current, self.limits)
    }

    /// The comparison of `baseline` against `HEAD`, with no other criteria.
    fn baseline_to_head(&self) -> Result<SearchResult, RiftError> {
        self.search(
            &json!({"change": {"from": {"revision": "baseline"}, "to": {"revision": "HEAD"}}}),
        )
    }
}

fn write_all(root: &std::path::Path, files: &[(&str, &str)]) -> TestResult {
    for (name, source) in files {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap_or(root))?;
        fs::write(path, source)?;
    }
    Ok(())
}

/// One hit's declaration name, its change kind, and the two paths it names.
type ChangeRow = (String, String, Option<String>, Option<String>);

/// Every hit's declaration name, its change kind, and the two paths it names,
/// in the order the answer carries them.
fn changes(answer: &SearchResult) -> Vec<ChangeRow> {
    let wire = serde_json::to_value(answer).expect("a result serializes");
    wire["results"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(|hit| {
            (
                text(&hit["hit"]["symbol"]["name"]),
                text(&hit["change"]["kind"]),
                changed_path(&hit["change"]["before"]),
                changed_path(&hit["change"]["after"]),
            )
        })
        .collect()
}

/// One wire string, read as the payload spells it.
fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

#[test]
fn change_reports_an_added_declaration_as_introduced() -> TestResult {
    let base = [("src/lib.rs", "pub fn kept() {}\n")];
    let head = [("src/added.rs", "pub fn added() {}\n")];
    let fixture = Fixture::revisions(&base, &head, &[])?;

    let answer = fixture.baseline_to_head()?;

    assert_eq!(
        changes(&answer),
        [(
            "added".to_owned(),
            "added".to_owned(),
            None,
            Some("src/added.rs".to_owned())
        )]
    );
    Ok(())
}

#[test]
fn change_names_the_line_where_each_side_of_a_moved_declaration_begins() -> TestResult {
    let base = [("src/lib.rs", "pub fn first() {}\n\npub fn moved() {}\n")];
    let head = [(
        "src/lib.rs",
        "pub fn first() {}\n\n// note\n// more\npub fn moved() { 1; }\n",
    )];
    let fixture = Fixture::revisions(&base, &head, &[])?;

    let answer = fixture.baseline_to_head()?;

    let wire = serde_json::to_value(&answer)?;
    let moved = wire["results"]
        .as_array()
        .and_then(|hits| {
            hits.iter()
                .find(|hit| hit["hit"]["symbol"]["name"] == "moved")
        })
        .ok_or("the moved declaration is a hit")?;
    assert_eq!(moved["change"]["before"]["line"], 3, "{moved}");
    assert_eq!(moved["change"]["after"]["line"], 5, "{moved}");
    Ok(())
}

#[test]
fn a_comparison_scans_each_file_once_for_the_lines_of_all_its_declarations() -> TestResult {
    let source = |body: &str| {
        (0..200)
            .map(|row| format!("pub fn row_{row}() {{\n    {body}\n}}\n"))
            .collect::<Vec<_>>()
            .concat()
    };
    let (base, head) = (source("1;"), source("2;"));
    let fixture = Fixture::revisions(&[("src/lib.rs", &base)], &[("src/lib.rs", &head)], &[])?;
    let scanned = || crate::file_lines::SCANNED_TEXTS.get();

    let before = scanned();
    let answer = fixture.search(&json!({
        "change": {"from": {"revision": "baseline"}, "to": {"revision": "HEAD"}},
        "max_results": 100
    }))?;
    assert_eq!(
        scanned() - before,
        3,
        "each side once for its rows, and the head once for the hits"
    );
    assert_eq!(answer.results.len(), 100);
    for hit in &answer.results {
        let change = hit
            .change
            .as_ref()
            .ok_or("a comparison hit has its change")?;
        let after = change.after.as_ref().ok_or("the head side")?;
        let start = after.source.range().ok_or("a declaration range")?.start;
        let line = rift_core::line::line_number_at(&head, start);
        assert_eq!((hit.line, after.line), (Some(line), Some(line)));
    }
    Ok(())
}

#[test]
fn change_reports_a_removed_declaration_from_its_base_side() -> TestResult {
    let base = [
        ("src/lib.rs", "pub fn kept() {}\n"),
        ("src/gone.rs", "pub fn gone() {}\n"),
    ];
    let fixture = Fixture::revisions(&base, &[], &["src/gone.rs"])?;

    let answer = fixture.search(&json!({
        "change": {"from": {"revision": "baseline"}, "to": {"revision": "HEAD"}},
        "include": {"source": true}
    }))?;

    assert_eq!(
        changes(&answer),
        [(
            "gone".to_owned(),
            "removed".to_owned(),
            Some("src/gone.rs".to_owned()),
            None
        )]
    );
    let hit = &answer.results[0];
    assert_eq!(hit.path, Some(WireProjectPath("src/gone.rs".to_owned())));
    assert_eq!(hit.source.as_deref(), Some("pub fn gone() {}"));
    assert_eq!(hit.line, Some(1));
    Ok(())
}

#[test]
fn change_reports_modified_contributions_for_interface_body_and_annotation_edits() -> TestResult {
    let base = [
        ("src/signature.rs", "pub fn shifted() {}\n"),
        ("src/body.rs", "pub fn worked() {\n    let x = 1;\n}\n"),
        (
            "src/decorators.rs",
            "/// One.\npub fn documented() {\n    let x = 1;\n}\n",
        ),
    ];
    let head = [
        ("src/signature.rs", "pub fn shifted(flag: bool) {}\n"),
        ("src/body.rs", "pub fn worked() {\n    let x = 2;\n}\n"),
        (
            "src/decorators.rs",
            "/// Two.\npub fn documented() {\n    let x = 1;\n}\n",
        ),
    ];
    let fixture = Fixture::revisions(&base, &head, &[])?;

    let answer = fixture.baseline_to_head()?;

    assert_eq!(
        changes(&answer),
        [
            (
                "worked".to_owned(),
                "modified".to_owned(),
                Some("src/body.rs".to_owned()),
                Some("src/body.rs".to_owned())
            ),
            (
                "documented".to_owned(),
                "modified".to_owned(),
                Some("src/decorators.rs".to_owned()),
                Some("src/decorators.rs".to_owned())
            ),
            (
                "shifted".to_owned(),
                "modified".to_owned(),
                Some("src/signature.rs".to_owned()),
                Some("src/signature.rs".to_owned())
            ),
        ]
    );
    Ok(())
}

/// A path both revisions index, where the head revision adds one declaration
/// and drops another, answers one `introduced` hit beside one `removed` hit.
#[test]
fn change_reports_a_declaration_added_and_one_dropped_inside_one_path() -> TestResult {
    let base = [("src/lib.rs", "pub fn kept() {}\npub fn dropped() {}\n")];
    let head = [("src/lib.rs", "pub fn kept() {}\npub fn arrived() {}\n")];
    let fixture = Fixture::revisions(&base, &head, &[])?;

    let answer = fixture.baseline_to_head()?;

    assert_eq!(
        changes(&answer),
        [
            (
                "arrived".to_owned(),
                "added".to_owned(),
                None,
                Some("src/lib.rs".to_owned())
            ),
            (
                "dropped".to_owned(),
                "removed".to_owned(),
                Some("src/lib.rs".to_owned()),
                None
            ),
        ]
    );
    Ok(())
}

/// A file both revisions changed outside every declaration answers no hit,
/// even though the comparison read and parsed it.
#[test]
fn change_reports_no_hit_for_a_file_whose_declarations_stand() -> TestResult {
    let base = [("src/lib.rs", "pub fn kept() {}\n")];
    let head = [("src/lib.rs", "// a leading comment\npub fn kept() {}\n")];
    let fixture = Fixture::revisions(&base, &head, &[])?;

    let answer = fixture.baseline_to_head()?;

    assert!(answer.results.is_empty(), "{answer:?}");
    assert!(answer.warnings.is_empty(), "{answer:?}");
    Ok(())
}

/// The pointer git-lfs 3.8.0 writes for a file holding `binary payload of unedited\n`.
const LFS_POINTER: &str = "version https://git-lfs.github.com/spec/v1\noid sha256:84479338e39d2628d302e12c4dfc313cb10e7c1c2aa907b3a8b5a1b24fb61bf2\nsize 27\n";

/// Every hit's row, sorted, so a test states the set a comparison answers.
fn sorted_changes(answer: &SearchResult) -> Vec<ChangeRow> {
    let mut rows = changes(answer);
    rows.sort();
    rows
}

fn row(name: &str, kind: &str, base: Option<&str>, head: Option<&str>) -> ChangeRow {
    (
        name.to_owned(),
        kind.to_owned(),
        base.map(str::to_owned),
        head.map(str::to_owned),
    )
}

/// The changes of the functions of `PYTHON_SOURCE` and of an added `fresh`. An edited Python file
/// lists its module as well, whose text is the whole file.
fn function_changes(answer: &SearchResult) -> Vec<ChangeRow> {
    let mut rows = sorted_changes(answer);
    rows.retain(|(name, ..)| ["fresh", "one", "two"].contains(&name.as_str()));
    rows
}

/// Compares committed declarations in their working form with captured saved bytes.
#[test]
fn change_against_the_working_tree_answers_every_uncommitted_edit() -> TestResult {
    let crlf = "pub fn kept() {\n    let x = 1;\n}\npub fn edited() {\n    let x = 1;\n}\n";
    let base = [
        (
            ".gitattributes",
            "*.bin filter=lfs diff=lfs merge=lfs -text\n",
        ),
        ("assets/model.bin", LFS_POINTER),
        ("src/staged.rs", "pub fn staged() {\n    let x = 1;\n}\n"),
        ("src/unstaged.rs", "pub fn unstaged() {}\n"),
        ("src/deleted.rs", "pub fn deleted() {}\n"),
        (
            "src/renamed.rs",
            "pub fn travelled() {\n    let x = 1;\n}\n",
        ),
        ("src/crlf.rs", crlf),
    ];
    let fixture = Fixture::baseline(&base)?;
    let root = fixture.directory.path();
    git(root, &["config", "core.autocrlf", "true"]);
    // What a checkout under `core.autocrlf=true` leaves: every text file in CRLF.
    let checked_out: Vec<(&str, String)> = base[2..]
        .iter()
        .map(|(path, text)| (*path, text.replace('\n', "\r\n")))
        .collect();
    for (path, text) in &checked_out {
        fs::write(root.join(path), text)?;
    }
    let edits = [
        ("src/staged.rs", "pub fn staged() {\n    let x = 2;\n}\n"),
        ("src/unstaged.rs", "pub fn unstaged(flag: bool) {}\n"),
        (
            "src/crlf.rs",
            "pub fn kept() {\n    let x = 1;\n}\npub fn edited() {\n    let x = 2;\n}\n",
        ),
        ("src/untracked.rs", "pub fn untracked() {}\n"),
        ("src/excluded.rs", "pub fn excluded() {}\n"),
    ];
    for (path, text) in edits {
        fs::write(root.join(path), text.replace('\n', "\r\n"))?;
    }
    git(root, &["add", "src/staged.rs"]);
    fs::remove_file(root.join("src/deleted.rs"))?;
    git(root, &["mv", "src/renamed.rs", "src/moved.rs"]);
    fs::write(root.join(".git/info/exclude"), "src/excluded.rs\n")?;

    let answer = fixture.search(&json!({
        "change": {"from": {"revision": "baseline"}, "to": {}}
    }))?;

    assert_eq!(
        sorted_changes(&answer),
        [
            row("deleted", "removed", Some("src/deleted.rs"), None),
            row(
                "edited",
                "modified",
                Some("src/crlf.rs"),
                Some("src/crlf.rs")
            ),
            row(
                "staged",
                "modified",
                Some("src/staged.rs"),
                Some("src/staged.rs")
            ),
            row(
                "travelled",
                "modified",
                Some("src/renamed.rs"),
                Some("src/moved.rs")
            ),
            row(
                "unstaged",
                "modified",
                Some("src/unstaged.rs"),
                Some("src/unstaged.rs")
            ),
            row("untracked", "added", None, Some("src/untracked.rs")),
        ]
    );
    assert!(answer.warnings.is_empty(), "{:?}", answer.warnings);
    Ok(())
}

/// Repository exclusions apply to working-tree comparisons unless source visibility
/// disables them or force-includes the path.
#[test]
fn change_against_the_working_tree_follows_repository_excludes_and_source_controls() -> TestResult {
    let fixture = Fixture::baseline(&[("src/lib.rs", "pub fn kept() {}\n")])?;
    let root = fixture.directory.path();
    fs::write(root.join("src/excluded.rs"), "pub fn excluded() {}\n")?;
    fs::write(root.join(".git/info/exclude"), "src/excluded.rs\n")?;
    let params = json!({
        "change": {"from": {"revision": "baseline"}, "to": {}}
    });

    for (visibility, included) in [
        (SourceVisibility::default(), false),
        (SourceVisibility::new(Vec::new(), Vec::new(), false), true),
        (
            SourceVisibility::default().with_force_include(vec!["src/excluded.rs".to_owned()]),
            true,
        ),
    ] {
        let answer = fixture.search_with_visibility(&params, &visibility)?;
        let expected = if included {
            vec![row("excluded", "added", None, Some("src/excluded.rs"))]
        } else {
            Vec::new()
        };
        assert_eq!(sorted_changes(&answer), expected, "{visibility:?}");
        assert!(answer.warnings.is_empty(), "{answer:?}");
    }
    Ok(())
}

/// An excluded saved path yields no removal and logs the missing source evidence.
#[test]
fn excluded_saved_path_logs_missing_evidence_without_reporting_a_removal() -> TestResult {
    let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
    let base = [
        ("src/lib.rs", "pub fn kept() {}\n"),
        ("generated/out.rs", "pub fn generated() {}\n"),
    ];
    let fixture = Fixture::baseline(&base)?;
    let root = fixture.directory.path();
    fs::write(root.join(".gitignore"), "generated/\n")?;
    let grown = "pub fn generated(flag: bool) {}\n";
    fs::write(root.join("generated/out.rs"), grown)?;

    let answer = fixture.search(&json!({
        "change": {"from": {"revision": "baseline"}, "to": {}}
    }))?;

    assert_eq!(changes(&answer), []);
    assert_operator_warning(&mut drain, "change.compare");
    Ok(())
}

/// Pages contribution changes across the complete selected path inventory.
#[test]
fn change_pages_the_selected_contributions_across_many_paths() -> TestResult {
    let fixture = Fixture::baseline(&[("src/lib.rs", "pub fn kept() {}\n")])?;
    let root = fixture.directory.path();
    let paths_max = 512_usize;
    for index in 0..=paths_max {
        fs::write(root.join(format!("added{index}.rs")), "pub fn added() {}\n")?;
    }

    let answer = fixture.search(&json!({
        "change": {"from": {"revision": "baseline"}, "to": {}},
        "max_results": 1
    }))?;

    assert_eq!(answer.pagination.total, (paths_max + 1) as u64);
    assert_eq!(answer.results.len(), 1);
    assert!(answer.warnings.is_empty(), "{answer:?}");
    Ok(())
}

/// Built-in working forms compare declarations; external filters and unreadable
/// saved encodings leave their contribution changes unestablished.
#[test]
fn change_compares_captured_source_bytes_under_git_attributes() -> TestResult {
    let utf16 =
        |text: &str| -> Vec<u8> { text.encode_utf16().flat_map(u16::to_le_bytes).collect() };
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let baseline = [
        (
            ".gitattributes",
            "assets/*.md filter=lfs diff=lfs merge=lfs -text\n\
                 src/shout.rs filter=upper\n\
                 docs/notes.md working-tree-encoding=UTF-16LE\n",
        ),
        ("assets/diagram.md", LFS_POINTER),
        ("assets/unedited.md", LFS_POINTER),
        ("src/lib.rs", "pub fn kept() {}\n"),
        ("src/shout.rs", "pub fn shout() {}\n"),
    ];
    write_all(root, &baseline)?;
    fs::create_dir_all(root.join("docs"))?;
    fs::write(root.join("docs/notes.md"), utf16("# Notes\n"))?;
    init(root);
    commit_all(root, "baseline");
    git(root, &["tag", "baseline"]);
    let fixture = Fixture {
        directory,
        limits: WorkspaceIndexLimits::default(),
    };
    let root = fixture.directory.path();
    let edited = [
        ("assets/diagram.md", "# Diagram\n\n## Edited\n"),
        ("assets/unedited.md", "binary payload of unedited\n"),
        ("src/lib.rs", "pub fn kept(flag: bool) {}\n"),
        ("src/shout.rs", "pub fn shout(loud: bool) {}\n"),
    ];
    write_all(root, &edited)?;
    fs::write(root.join("docs/notes.md"), utf16("# Notes\n\n## Added\n"))?;

    let answer = fixture.search(&json!({
        "change": {"from": {"revision": "baseline"}, "to": {}}
    }))?;

    assert_eq!(
        sorted_changes(&answer),
        [
            row("Diagram", "added", None, Some("assets/diagram.md")),
            row("Edited", "added", None, Some("assets/diagram.md")),
            row("kept", "modified", Some("src/lib.rs"), Some("src/lib.rs")),
        ]
    );
    assert!(
        matches!(answer.warnings.as_slice(), [ReadWarning::SourceUnavailable { unit:Some(unit), .. }] if unit.as_str() == "rift://source?namespace=local&path=docs/notes.md"),
        "{answer:?}"
    );
    Ok(())
}

/// Commits `source` as the root of a package and answers the folder of its repository.
fn committed(source: &str) -> TestResult<(tempfile::TempDir, PathBuf)> {
    const MANIFEST: &str = "[package]\nname = 'beacon'\nversion = '1.0.0'\n";
    let directory = tempfile::tempdir()?;
    let root = fs::canonicalize(directory.path())?;
    write_all(&root, &[("Cargo.toml", MANIFEST), ("src/lib.rs", source)])?;
    init(&root);
    commit_all(&root, "baseline");
    Ok((directory, root))
}

/// The names of what the saved files of `current` change against `HEAD`, for a question that was
/// `asked` at this time.
fn changed_when_asked(
    asked: SystemTime,
    root: &Path,
    current: &ReadService,
) -> Result<Vec<String>, RiftError> {
    let head = LocalState {
        revision: Some("HEAD".into()),
        ..LocalState::default()
    };
    let selection = ChangeSelection {
        from: head,
        ..ChangeSelection::default()
    };
    let reads = ComparedReads {
        asked,
        ..current.into()
    };
    let limits = current.workspace_limits();
    let answer = super::local_change(root, &selection, reads, limits, &|| false)?;
    let names = answer.changes.iter().filter_map(|change| {
        let side = change.after.as_ref().or(change.before.as_ref())?;
        Some(side.fqdn.as_ref()?.as_str().rsplit('#').next()?.to_owned())
    });
    Ok(names.collect())
}

/// As [`changed_when_asked`], for a question asked long after every file was written.
fn changed_since_head(root: &Path, current: &ReadService) -> Result<Vec<String>, RiftError> {
    let asked = SystemTime::now() + std::time::Duration::from_secs(3600);
    changed_when_asked(asked, root, current)
}

fn assert_names_beacon(names: &[String]) {
    assert!(names.iter().any(|name| name == "beacon"), "{names:?}");
    assert!(names.iter().all(|name| name != "lantern"), "{names:?}");
}

fn assert_files_moved(compared: &Result<Vec<String>, RiftError>) {
    let slug = errors::index::workspace_changed_during_capture::SLUG;
    assert!(
        compared.as_ref().is_err_and(|error| error.slug() == slug),
        "{compared:?}"
    );
}

/// The rules that convert the compared files are those of the published state. Attributes that
/// were saved, edited or removed after it end the comparison, until the next publication.
#[test]
fn attributes_saved_after_the_published_state_end_a_comparison() -> TestResult {
    let (_directory, root) = committed("pub fn beacon() {}\n")?;
    fs::write(root.join("src/lib.rs"), "pub fn beacon(lit: bool) {}\n")?;
    let attributes = root.join("src/.gitattributes");
    for text in [Some("*.rs ident\n"), Some("*.rs text\n"), None] {
        let current = published(&root)?;
        assert_names_beacon(&changed_since_head(&root, &current)?);
        match text {
            Some(text) => fs::write(&attributes, text)?,
            None => fs::remove_file(&attributes)?,
        }
        assert_files_moved(&changed_since_head(&root, &current));
    }
    assert_names_beacon(&changed_since_head(&root, &published(&root)?)?);
    Ok(())
}

/// Neither a later save nor `git add` moves the state a comparison reads.
#[test]
fn a_later_save_ends_no_comparison_of_the_published_state() -> TestResult {
    let (_directory, root) = committed("pub fn beacon() {}\n")?;
    fs::write(root.join("src/lib.rs"), "pub fn beacon(lit: bool) {}\n")?;
    let current = published(&root)?;
    fs::write(root.join("src/lib.rs"), "pub fn lantern() {}\n")?;
    git(&root, &["add", "src/lib.rs"]);
    assert_names_beacon(&changed_since_head(&root, &current)?);
    Ok(())
}

/// What Git's index stores decides how a file with CRLF is converted, so it has to be the file
/// that the published state holds.
#[test]
fn a_file_converted_by_its_index_entry_is_the_published_one() -> TestResult {
    let (_directory, root) = committed("pub fn beacon() {}\r\n")?;
    git(&root, &["config", "core.autocrlf", "true"]);
    fs::write(root.join("src/lib.rs"), "pub fn beacon(lit: bool) {}\r\n")?;
    let current = published(&root)?;
    assert_names_beacon(&changed_since_head(&root, &current)?);
    fs::write(root.join("src/lib.rs"), "pub fn lantern() {}\r\n")?;
    assert_files_moved(&changed_since_head(&root, &current));
    Ok(())
}

/// A file whose conversion asked no index entry can be saved beside one whose did.
#[test]
fn a_later_save_beside_a_file_converted_by_its_index_entry_ends_nothing() -> TestResult {
    let (_directory, root) = committed("pub fn beacon() {}\n")?;
    git(&root, &["config", "core.autocrlf", "true"]);
    fs::write(root.join("src/before.rs"), "pub fn earlier() {}\r\n")?;
    fs::write(root.join("src/lib.rs"), "pub fn beacon(lit: bool) {}\n")?;
    let current = published(&root)?;
    fs::write(root.join("src/lib.rs"), "pub fn lantern() {}\n")?;
    assert_names_beacon(&changed_since_head(&root, &current)?);
    Ok(())
}

/// The attribute file above a path that `HEAD` alone holds decides nothing about a saved file,
/// though the disk has one there under another spelling where case does not count.
#[test]
fn attributes_of_a_folder_that_changed_its_spelling_end_no_comparison() -> TestResult {
    let (_directory, root) = committed("pub fn beacon() {}\n")?;
    fs::rename(root.join("src"), root.join("Src"))?;
    fs::write(root.join("Src/lib.rs"), "pub fn beacon(lit: bool) {}\n")?;
    fs::write(root.join("Src/.gitattributes"), "*.rs text\n")?;
    let current = published(&root)?;
    assert_names_beacon(&changed_since_head(&root, &current)?);
    Ok(())
}

/// Where case does not count, Git also reads an attribute file with another spelling. The
/// published state holds it under that one, and nothing moved.
#[test]
fn attributes_with_another_spelling_end_no_comparison() -> TestResult {
    let (_directory, root) = committed("pub fn beacon() {}\n")?;
    fs::write(root.join("src/lib.rs"), "pub fn beacon(lit: bool) {}\n")?;
    fs::write(root.join("src/.GitAttributes"), "*.rs text\n")?;
    let current = published(&root)?;
    assert_names_beacon(&changed_since_head(&root, &current)?);
    Ok(())
}

/// The attributes below a link that took the place of a folder of `HEAD` decide nothing: Git and
/// the index read no file there.
#[cfg(unix)]
#[test]
fn attributes_below_a_link_end_no_comparison() -> TestResult {
    let (_directory, root) = committed("pub fn beacon() {}\n")?;
    fs::rename(root.join("src"), root.join("other"))?;
    fs::write(root.join("other/lib.rs"), "pub fn beacon(lit: bool) {}\n")?;
    fs::write(root.join("other/.gitattributes"), "*.rs text\n")?;
    std::os::unix::fs::symlink("other", root.join("src"))?;
    let current = published(&root)?;
    assert_names_beacon(&changed_since_head(&root, &current)?);
    Ok(())
}

/// A folder with the name of an attribute file is none, for Git as for a comparison.
#[test]
fn a_folder_named_as_an_attribute_file_ends_no_comparison() -> TestResult {
    let (_directory, root) = committed("pub fn beacon() {}\n")?;
    fs::write(root.join("src/lib.rs"), "pub fn beacon(lit: bool) {}\n")?;
    fs::create_dir(root.join("src/.gitattributes"))?;
    let current = published(&root)?;
    assert_names_beacon(&changed_since_head(&root, &current)?);
    Ok(())
}

/// No published state tells when the rules outside the project moved. Rules written since the
/// question was asked end the comparison only when a converted file moved too.
#[test]
fn rules_outside_the_project_that_moved_with_a_file_end_a_comparison() -> TestResult {
    let (_directory, root) = committed("pub fn beacon() {}\n")?;
    fs::write(root.join("src/lib.rs"), "pub fn beacon(lit: bool) {}\n")?;
    let asked = SystemTime::now();
    let current = published(&root)?;
    fs::create_dir_all(root.join(".git/info"))?;
    fs::write(root.join(".git/info/attributes"), "*.rs text\n")?;
    assert_names_beacon(&changed_when_asked(asked, &root, &current)?);

    fs::write(root.join("src/lib.rs"), "pub fn lantern() {}\n")?;
    assert_files_moved(&changed_when_asked(asked, &root, &current));
    assert_names_beacon(&changed_since_head(&root, &current)?);
    Ok(())
}

/// Rules that no published state holds stay the same ones from the first conversion to the last.
#[test]
fn rules_that_move_during_the_conversions_end_a_comparison() -> TestResult {
    let (_directory, root) = committed("pub fn beacon() {}\n")?;
    let current = published(&root)?;
    let policy = current.source_policy_handle().ok_or("the source policy")?;
    let paths = std::collections::BTreeSet::from(["src/lib.rs".to_owned()]);
    let forms = stored_forms::StoredForms::of(
        (&root, SystemTime::now()),
        paths.iter().map(String::as_str),
    )?;
    let read = || -> Result<Vec<String>, RiftError> {
        let saved = stored_forms::SavedFiles {
            index: current.index(),
            policy: &policy,
            is_published: true,
        };
        let forms = forms.read(saved, &paths, None)?;
        Ok(forms.into_keys().collect())
    };
    assert_eq!(read()?, Vec::<String>::new());
    fs::create_dir_all(root.join(".git/info"))?;
    fs::write(root.join(".git/info/attributes"), "*.rs text\n")?;
    assert_files_moved(&read());
    Ok(())
}

/// A saved file beyond the byte bound records a source warning.
#[test]
fn change_against_the_working_tree_names_a_changed_file_the_current_index_left_out() -> TestResult {
    let base = [
        ("src/lib.rs", "pub fn kept() {}\n"),
        ("src/grown.rs", "pub fn grown() {}\n"),
    ];
    let limits = WorkspaceIndexLimits::new(64, 512, 262_144, 8)?;
    let fixture = Fixture::baseline(&base)?.under(limits);
    let root = fixture.directory.path();
    let grown = format!("pub fn grown() {{\n    // {}\n}}\n", "x".repeat(2_048));
    fs::write(root.join("src/grown.rs"), grown)?;

    let answer = fixture.search(&json!({
        "change": {"from": {"revision": "baseline"}, "to": {}}
    }))?;

    assert_eq!(sorted_changes(&answer), []);
    assert!(
        matches!(
            answer.warnings.as_slice(),
            [ReadWarning::SourceUnavailable { unit: Some(unit), .. }]
                if unit.as_str() == "rift://source?namespace=local&path=src/grown.rs"
        ),
        "{answer:?}"
    );
    Ok(())
}

/// A folder the process cannot read tells nothing of its files, so none is reported removed
/// and a warning names the folder.
#[cfg(unix)]
#[test]
fn change_against_the_working_tree_removes_no_file_of_a_closed_folder() -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;

    let base = [
        ("src/lib.rs", "pub fn kept() {}\n"),
        ("src/gone.rs", "pub fn gone() {}\n"),
        ("src/pkg/inner.rs", "pub fn inner() {}\n"),
    ];
    let fixture = Fixture::baseline(&base)?;
    let root = fixture.directory.path();
    let folder = root.join("src/pkg");
    fs::remove_file(root.join("src/gone.rs"))?;
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o000))?;
    let answer = fixture.search(&json!({
        "change": {"from": {"revision": "baseline"}, "to": {}}
    }));
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o755))?;

    let answer = answer?;
    assert_eq!(
        sorted_changes(&answer),
        [row("gone", "removed", Some("src/gone.rs"), None)]
    );
    let [
        ReadWarning::SourceUnavailable {
            unit: Some(unit),
            detail,
        },
    ] = answer.warnings.as_slice()
    else {
        return Err(format!("one warning names the folder: {answer:?}").into());
    };
    assert_eq!(unit.as_str(), "rift://source?namespace=local&path=src/pkg");
    assert_eq!(
        detail,
        "src/pkg cannot be read: permission denied, so its files are absent from the index; \
         give the server permission to read the folder, and they are read without a restart"
    );
    Ok(())
}

/// A saved file closed to the server is not removed: its declarations are not known. The answer
/// names it, and so does the log, in the served checkout and in another worktree, for a file
/// the commit holds and for one it does not.
#[cfg(unix)]
#[test]
fn a_closed_file_is_named_and_none_of_its_declarations_is_removed() -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;

    let checkouts = LinkedWorktree::of(&[("first", COMMITTED)])?;
    let added = [("pkg/fresh.py", Some("def fresh():\n    return 1\n"))];
    checkouts.edit(&added)?;
    let main = checkouts.whole_main()?;
    let linked = checkouts.whole()?.index().root().to_path_buf();
    for closed in ["pkg/lamp.py", "pkg/fresh.py"] {
        let file = linked.join(closed);
        fs::set_permissions(&file, fs::Permissions::from_mode(0o000))?;
        let own = checkouts.whole()?;
        let worktree = linked.to_str().ok_or("checkout")?;
        for (service, to) in [(&own, json!({})), (&main, json!({"worktree": worktree}))] {
            let params: SearchParams = serde_json::from_value(
                json!({"change": {"from": {"revision": "HEAD"}, "to": to}}),
            )?;
            let selection = params.change.clone().ok_or("a comparison")?;
            let (root, limits) = (service.index().root(), service.workspace_limits());
            let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
            let answer = local_change(root, &selection, service, limits)?;
            assert!(
                answer
                    .changes
                    .iter()
                    .all(|change| change.kind != ChangeKind::Removed),
                "{closed}: {answer:?}"
            );
            let records = drain.queued_records();
            assert!(
                records.iter().any(|record| record.level() == "warn"
                    && record.operation() == "change.compare"
                    && record.fields().contains(closed)),
                "{closed}: {records:?}"
            );
            let hits = search_change(
                root,
                (&params, SearchRows::Page),
                &selection,
                service,
                limits,
            )?;
            let named = serde_json::to_string(&hits.warnings)?;
            assert!(named.contains(closed), "{closed}: {named}");
        }
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644))?;
    }
    Ok(())
}

/// A closed folder of another worktree that Cargo looks for targets in leaves the comparison an
/// answer: its files are not reported removed, and a warning names each such folder.
#[cfg(unix)]
#[test]
fn another_worktree_with_closed_target_folders_is_compared_without_them() -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;

    const CLOSED: [&str; 2] = ["src/bin", "tests"];
    let fixture = Fixture::baseline(&[
        (
            "Cargo.toml",
            "[package]\nname = \"beacon\"\nversion = \"1.0.0\"\nedition = \"2021\"\n",
        ),
        ("src/lib.rs", "pub fn kept() {}\n"),
        ("src/bin/tool.rs", "fn main() {}\n"),
        ("tests/it.rs", "mod common;\n"),
        ("tests/common/mod.rs", "pub fn shared() {}\n"),
    ])?;
    let folder = tempfile::tempdir()?;
    let checkout = folder.path().canonicalize()?.join("checkout");
    let checkout_name = checkout.to_str().ok_or("checkout")?;
    git(
        fixture.directory.path(),
        &["worktree", "add", "-b", "other", checkout_name],
    );
    fs::write(
        checkout.join("src/lib.rs"),
        "pub fn kept() {}\npub fn fresh() {}\n",
    )?;
    for closed in CLOSED {
        fs::set_permissions(checkout.join(closed), fs::Permissions::from_mode(0o000))?;
    }
    let answer = fixture.search(&json!({
        "change": {"from": {"revision": "HEAD"}, "to": {"worktree": checkout_name}}
    }));
    for closed in CLOSED {
        fs::set_permissions(checkout.join(closed), fs::Permissions::from_mode(0o755))?;
    }

    let answer = answer?;
    assert_eq!(
        sorted_changes(&answer),
        [row("fresh", "added", None, Some("src/lib.rs"))]
    );
    let warnings = answer
        .warnings
        .iter()
        .map(|warning| match warning {
            ReadWarning::SourceUnavailable {
                unit: Some(unit),
                detail,
            } => Ok((unit.as_str().to_owned(), detail.clone())),
            other => Err(format!("a warning names no folder: {other:?}")),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let expected = CLOSED.map(|closed| {
        (
            format!("rift://source?namespace=local&path={closed}"),
            format!(
                "{closed} cannot be read: permission denied, so its files are absent from the \
                 index; give the server permission to read the folder, and they are read without \
                 a restart"
            ),
        )
    });
    assert_eq!(warnings, expected);
    Ok(())
}

/// Bounds warnings for oversized saved sources and counts the remaining files.
#[test]
fn change_against_the_working_tree_names_at_most_the_source_warning_bound() -> TestResult {
    let filtered: Vec<(String, String)> = (0..9)
        .map(|index| {
            (
                format!("src/f{index:02}.rs"),
                format!("pub fn f{index:02}() {{}}\n"),
            )
        })
        .collect();
    let mut base: Vec<(&str, &str)> = filtered
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect();
    base.push(("src/a_grown.rs", "pub fn grown() {}\n"));
    let limits = WorkspaceIndexLimits::new(64, 512, 262_144, 8)?;
    let fixture = Fixture::baseline(&base)?.under(limits);
    let root = fixture.directory.path();
    for (path, _) in &filtered {
        fs::write(
            root.join(path),
            format!("pub fn edited() {{ /* {} */ }}\n", "x".repeat(2_048)),
        )?;
    }
    let grown = format!("pub fn grown() {{\n    // {}\n}}\n", "x".repeat(2_048));
    fs::write(root.join("src/a_grown.rs"), grown)?;

    let answer = fixture.search(&json!({
        "change": {"from": {"revision": "baseline"}, "to": {}}
    }))?;

    let units: Vec<Option<&str>> = answer
        .warnings
        .iter()
        .map(|warning| match warning {
            ReadWarning::SourceUnavailable { unit, .. } => unit.as_ref().map(SourceAddress::as_str),
            other => panic!("only source_unavailable is expected: {other:?}"),
        })
        .collect();
    let mut expected: Vec<Option<String>> = vec![Some(
        "rift://source?namespace=local&path=src/a_grown.rs".to_owned(),
    )];
    expected.extend((0..7).map(|index| {
        Some(format!(
            "rift://source?namespace=local&path=src/f{index:02}.rs"
        ))
    }));
    expected.push(None);
    let expected: Vec<Option<&str>> = expected.iter().map(Option::as_deref).collect();
    assert_eq!(units, expected);
    let Some(ReadWarning::SourceUnavailable { detail, .. }) = answer.warnings.last() else {
        panic!("the answer must end in the counting warning: {answer:?}");
    };
    assert!(
        detail.starts_with("2 more files are absent from the index"),
        "{detail}"
    );
    Ok(())
}

#[test]
fn change_pairs_a_declaration_moved_between_paths() -> TestResult {
    let base = [("src/from.rs", "pub fn travelled() {}\n")];
    let head = [("src/to.rs", "pub fn travelled() {}\n")];
    let fixture = Fixture::revisions(&base, &head, &["src/from.rs"])?;

    let answer = fixture.baseline_to_head()?;

    assert_eq!(
        changes(&answer),
        [(
            "travelled".to_owned(),
            "modified".to_owned(),
            Some("src/from.rs".to_owned()),
            Some("src/to.rs".to_owned())
        )]
    );
    assert_eq!(
        answer.results[0].path,
        Some(WireProjectPath("src/to.rs".to_owned())),
        "a moved hit reads its head side"
    );
    Ok(())
}

#[test]
fn change_orders_two_moved_declarations_of_one_symbol_before_paging() -> TestResult {
    let source = "pub struct Task;\nimpl Task {}\n";
    let fixture = Fixture::revisions(
        &[("src/task.rs", source)],
        &[("src/job.rs", source)],
        &["src/task.rs"],
    )?;
    let answer = fixture.baseline_to_head()?;
    assert_eq!(
        changes(&answer),
        vec![row("Task", "modified", Some("src/task.rs"), Some("src/job.rs")); 2]
    );
    let starts = |hits: &[SearchHit]| {
        hits.iter()
            .map(|hit| hit.range.as_ref().expect("declaration range").start)
            .collect::<Vec<_>>()
    };
    assert_eq!(starts(&answer.results), [0, 17]);

    for order in [
        ResultOrder::Relevance,
        ResultOrder::Path,
        ResultOrder::Identity,
    ] {
        for (page, start) in [(1, 0), (2, 17)] {
            let answer = fixture.search(&json!({
                "change": {"from": {"revision": "baseline"}, "to": {"revision": "HEAD"}},
                "order": order,
                "max_results": 1,
                "page": page
            }))?;
            assert_eq!(starts(&answer.results), [start], "{order:?} page {page}");
        }
    }

    let limits = WorkspaceIndexLimits::default().with_read_bounds(64)?;
    let answer = fixture.under(limits).baseline_to_head()?;
    assert_eq!(starts(&answer.results), [0, 17]);
    assert_eq!(answer.pagination.total, 2);
    Ok(())
}

#[test]
fn change_orders_identical_ranges_in_different_paths_by_path() -> TestResult {
    let declaration = "pub struct Task;\n";
    let implementation = "impl Task {    }\n";
    let fixture = Fixture::revisions(
        &[
            ("src/old_type.rs", declaration),
            ("src/old_impl.rs", implementation),
        ],
        &[
            ("src/new_type.rs", declaration),
            ("src/new_impl.rs", implementation),
        ],
        &["src/old_type.rs", "src/old_impl.rs"],
    )?;
    let answer = fixture.baseline_to_head()?;
    let hits = answer.results;
    let [implementation, declaration] = hits.as_slice() else {
        panic!("two moved declarations: {hits:#?}");
    };
    assert_eq!(implementation.range, declaration.range);

    assert_eq!(
        hits.iter().map(|hit| hit.path.as_ref()).collect::<Vec<_>>(),
        [
            Some(&WireProjectPath("src/new_impl.rs".to_owned())),
            Some(&WireProjectPath("src/new_type.rs".to_owned())),
        ]
    );
    Ok(())
}

/// Two removals sharing one addition's name, kind, and bytes pair with
/// nothing: each declaration is removed or added at its own path.
#[test]
fn a_move_from_several_places_lists_each_declaration_apart() -> TestResult {
    let base = [
        ("src/first.rs", "pub fn travelled() {}\n"),
        ("src/second.rs", "pub fn travelled() {}\n"),
    ];
    let head = [("src/third.rs", "pub fn travelled() {}\n")];
    let removed = ["src/first.rs", "src/second.rs"];
    let fixture = Fixture::revisions(&base, &head, &removed)?;

    let answer = fixture.baseline_to_head()?;

    assert_eq!(
        changes(&answer),
        [
            row("travelled", "removed", Some("src/first.rs"), None),
            row("travelled", "removed", Some("src/second.rs"), None),
            row("travelled", "added", None, Some("src/third.rs")),
        ]
    );
    Ok(())
}

/// The saved files, two commits and the history name a function that two modules lose and a
/// third one gains the same way: by the address it has in each of them.
#[test]
fn a_move_from_several_places_names_each_address_in_every_comparison() -> TestResult {
    const TRAVELLED: &str = "pub fn travelled() {}\n";
    let fixture = Fixture::baseline(&[
        (
            "Cargo.toml",
            "[package]\nname = \"beacon\"\nversion = \"1.0.0\"\nedition = \"2021\"\n",
        ),
        ("src/lib.rs", "pub mod first;\npub mod second;\n"),
        ("src/first.rs", TRAVELLED),
        ("src/second.rs", TRAVELLED),
    ])?;
    let root = fixture.directory.path();
    for path in ["src/first.rs", "src/second.rs"] {
        fs::remove_file(root.join(path))?;
    }
    write_all(
        root,
        &[
            ("src/lib.rs", "pub mod third;\n"),
            ("src/third.rs", TRAVELLED),
        ],
    )?;
    let address = |module: &str| Some(format!("rift://symbol/rust/beacon/{module}#travelled"));
    let listed = |to: Value| -> TestResult<Vec<NamedChange>> {
        let mut rows = Vec::new();
        for path in ["src/first.rs", "src/second.rs", "src/third.rs"] {
            let selection = json!({"from": {"revision": "baseline"}, "to": to});
            let named = named_changes(root, selection, path)?;
            rows.extend(named.into_iter().filter(|(_, before, after)| {
                [before, after]
                    .into_iter()
                    .flatten()
                    .any(|name| name.ends_with("#travelled"))
            }));
        }
        Ok(rows)
    };
    let expected = [
        (ChangeKind::Removed, address("first"), None),
        (ChangeKind::Removed, address("second"), None),
        (ChangeKind::Added, None, address("third")),
    ];
    assert_eq!(listed(json!({}))?, expected, "the saved files");
    commit_all(root, "head");
    assert_eq!(
        listed(json!({"revision": "HEAD"}))?,
        expected,
        "two commits"
    );
    let recorded = recorded_names(&fixture)?;
    for (_, before, after) in expected {
        let named = (before, after);
        assert!(recorded.contains(&named), "{named:?}: {recorded:?}");
    }
    Ok(())
}

/// A file moves, and the type in it and its implementation change in the same step: each part
/// is paired with the one it was, for the saved files, two commits and the history.
#[test]
fn a_moved_file_keeps_the_parts_of_a_type_that_changed() -> TestResult {
    let fixture = Fixture::baseline(&[
        (
            "Cargo.toml",
            "[package]\nname = \"beacon\"\nversion = \"1.0.0\"\nedition = \"2021\"\n",
        ),
        ("src/lib.rs", "pub mod task;\n"),
        ("src/task.rs", "pub struct Task;\n\nimpl Task {}\n"),
    ])?;
    let root = fixture.directory.path();
    fs::remove_file(root.join("src/task.rs"))?;
    write_all(
        root,
        &[(
            "src/task/mod.rs",
            "pub struct Task {}\n\nimpl Task { }\n\nimpl Clone for Task {}\n",
        )],
    )?;
    let name = Some("rift://symbol/rust/beacon/task#Task".to_owned());
    let expected = [
        (ChangeKind::Modified, None, name.clone()),
        (ChangeKind::Modified, None, name.clone()),
        (ChangeKind::Added, None, name.clone()),
    ];
    let saved = json!({"from": {"revision": "baseline"}, "to": {}});
    assert_eq!(named_changes(root, saved, "src/task/mod.rs")?, expected);
    commit_all(root, "head");
    let commits = json!({"from": {"revision": "baseline"}, "to": {"revision": "HEAD"}});
    assert_eq!(named_changes(root, commits, "src/task/mod.rs")?, expected);
    assert_eq!(
        recorded_names(&fixture)?,
        [
            (name.clone(), name.clone()),
            (name.clone(), name.clone()),
            (None, name)
        ]
    );
    Ok(())
}

/// One part of a type leaves a file, and two changed ones join the type in the file that held
/// it before: nothing tells which of the two it was, so each is listed on its own.
#[test]
fn parts_that_join_a_type_in_its_own_file_are_listed_apart() -> TestResult {
    let fixture = Fixture::baseline(&[
        (
            "Cargo.toml",
            "[package]\nname = \"beacon\"\nversion = \"1.0.0\"\nedition = \"2021\"\n",
        ),
        ("src/lib.rs", "pub mod board;\npub mod jobs;\n"),
        ("src/board.rs", "pub struct Task;\n"),
        ("src/jobs.rs", "impl crate::board::Task {}\n"),
    ])?;
    let root = fixture.directory.path();
    write_all(
        root,
        &[
            (
                "src/board.rs",
                "pub struct Task;\n\nimpl Task {}\n\nimpl Clone for Task {}\n",
            ),
            ("src/jobs.rs", ""),
        ],
    )?;
    let name = Some("rift://symbol/rust/beacon/board#Task".to_owned());
    assert_eq!(
        uncommitted(root, "src/jobs.rs")?,
        [(ChangeKind::Removed, name.clone(), None)]
    );
    assert_eq!(
        uncommitted(root, "src/board.rs")?,
        [
            (ChangeKind::Added, None, name.clone()),
            (ChangeKind::Added, None, name),
        ]
    );
    Ok(())
}

/// An addition sharing a removed declaration's name but written differently
/// is its own declaration, not the removed one relocated.
#[test]
fn change_never_pairs_a_same_named_declaration_written_differently() -> TestResult {
    let base = [("src/from.rs", "pub fn travelled() {}\n")];
    let head = [("src/to.rs", "pub fn travelled(flag: bool) {}\n")];
    let fixture = Fixture::revisions(&base, &head, &["src/from.rs"])?;

    let answer = fixture.baseline_to_head()?;

    assert_eq!(
        changes(&answer),
        [
            (
                "travelled".to_owned(),
                "removed".to_owned(),
                Some("src/from.rs".to_owned()),
                None
            ),
            (
                "travelled".to_owned(),
                "added".to_owned(),
                None,
                Some("src/to.rs".to_owned())
            ),
        ]
    );
    Ok(())
}

/// A changed path whose bytes are not UTF-8 joins neither side's index, so it
/// contributes no declaration while every other changed path answers.
#[test]
fn change_answers_the_rest_when_one_changed_blob_is_not_utf8() -> TestResult {
    let base = [("src/lib.rs", "pub fn kept() {}\n")];
    let fixture = Fixture::baseline(&base)?;
    let root = fixture.directory.path();
    fs::write(root.join("src/binary.rs"), [0xff, 0xfe])?;
    fs::write(root.join("src/added.rs"), "pub fn added() {}\n")?;
    commit_all(root, "head");

    let answer = fixture.baseline_to_head()?;

    assert_eq!(
        changes(&answer),
        [(
            "added".to_owned(),
            "added".to_owned(),
            None,
            Some("src/added.rs".to_owned())
        )]
    );
    Ok(())
}

/// Git stores names that no project path can spell. Such a file is in no answer, and every
/// other changed path answers.
#[test]
fn change_answers_the_rest_when_a_commit_holds_a_name_no_project_path_spells() -> TestResult {
    let fixture = Fixture::baseline(&[("src/lib.rs", "pub fn kept() {}\n")])?;
    let root = fixture.directory.path();
    for (branch, name) in [("before", "beacon"), ("after", "maple")] {
        let source = format!("pub fn {name}() {{}}\n");
        let files: [(&[u8], &str); 4] = [
            (b"back\\slash.rs", &source),
            (b"tab\there.rs", &source),
            (b"evil-\xff.rs", &source),
            (b"plain.rs", &source),
        ];
        let branch = format!("refs/heads/{branch}");
        rift_history::fixture::commit_raw_paths(root, &files, &branch);
    }

    let answer = fixture.search(&json!({
        "change": {"from": {"revision": "before"}, "to": {"revision": "after"}}
    }))?;

    let changed = changes(&answer);
    assert!(!changed.is_empty());
    for (_, _, before, after) in &changed {
        for path in [before, after].into_iter().flatten() {
            assert_eq!(path, "plain.rs");
        }
    }
    Ok(())
}

/// A commit can hold a name in decomposed Unicode. Its file is compared under the composed one.
#[test]
fn change_names_a_file_with_a_decomposed_name_by_its_composed_path() -> TestResult {
    let fixture = Fixture::baseline(&[("src/lib.rs", "pub fn kept() {}\n")])?;
    let root = fixture.directory.path();
    for (branch, source) in [
        ("before", "pub fn beacon() {}\n"),
        ("after", "pub fn beacon() {}\npub fn maple() {}\n"),
    ] {
        let files = [("cafe\u{301}.rs".as_bytes(), source)];
        let branch = format!("refs/heads/{branch}");
        rift_history::fixture::commit_raw_paths(root, &files, &branch);
    }

    let answer = fixture.search(&json!({
        "change": {"from": {"revision": "before"}, "to": {"revision": "after"}}
    }))?;

    assert_eq!(
        changes(&answer),
        [(
            "maple".to_owned(),
            "added".to_owned(),
            None,
            Some("caf\u{e9}.rs".to_owned())
        )]
    );
    Ok(())
}

/// A commit can hold two files whose names differ in their Unicode form alone. The one that
/// the other commit holds too is the same file there, and the other came or went.
#[test]
fn change_takes_no_file_for_another_one_with_the_same_name_in_another_form() -> TestResult {
    let fixture = Fixture::baseline(&[("src/lib.rs", "pub fn kept() {}\n")])?;
    let root = fixture.directory.path();
    let decomposed = ("cafe\u{301}.rs".as_bytes(), "pub fn beacon() {}\n");
    let composed = ("caf\u{e9}.rs".as_bytes(), "pub fn maple() {}\n");
    let commit = rift_history::fixture::commit_raw_paths;
    commit(root, &[decomposed], "refs/heads/one");
    commit(root, &[decomposed, composed], "refs/heads/both");

    for (from, to, kind) in [("one", "both", "added"), ("both", "one", "removed")] {
        let answer = fixture.search(&json!({
            "change": {"from": {"revision": from}, "to": {"revision": to}}
        }))?;
        let changes = changes(&answer);
        let named: Vec<_> = changes
            .iter()
            .map(|change| (&*change.0, &*change.1))
            .collect();
        assert_eq!(named, [("maple", kind)], "{from} to {to}");
    }
    Ok(())
}

#[test]
fn a_stored_name_is_ignored_only_while_the_unserved_file_is_there() -> TestResult {
    let directory = tempfile::tempdir()?;
    let file = tempfile::NamedTempFile::new_in(directory.path())?;
    let regular = file.as_file().metadata()?.file_type();
    let folder = directory.path().metadata()?.file_type();
    let path = "caf\u{e9}.rs";
    let stored = "cafe\u{301}.rs";
    for (names, ignored) in [
        (vec![stored], true),
        (vec![path, stored], false),
        (vec![path], false),
        (vec![], false),
    ] {
        assert_eq!(
            ignored_saved_file(path, stored, true, |name| names
                .contains(&name)
                .then_some(regular)),
            ignored,
            "{names:?}"
        );
    }
    let directory_entry = |name: &str| (name == stored).then_some(folder);
    assert!(!ignored_saved_file(path, stored, true, directory_entry));
    Ok(())
}

/// Linux and Windows keep the two Unicode forms of a name apart and do not serve the decomposed
/// spelling on an exact lookup of the composed one. An unedited file is still no change.
#[test]
fn change_finds_no_change_in_a_clean_checkout_with_a_decomposed_name() -> TestResult {
    let fixture = Fixture::baseline(&[("src/lib.rs", "pub fn kept() {}\n")])?;
    let root = fixture.directory.path();
    rift_history::fixture::git(root, &["config", "core.precomposeUnicode", "false"]);
    fs::write(root.join("cafe\u{301}.rs"), "pub fn beacon() {}\n")?;
    commit_all(root, "add a file with a decomposed name");

    let answer = fixture.search(&json!({
        "change": {"from": {"revision": "HEAD"}, "to": {}}
    }))?;

    assert!(changes(&answer).is_empty(), "{answer:?}");
    let saved = root.join("cafe\u{301}.rs");
    fs::remove_file(&saved)?;
    fs::create_dir(saved)?;
    let removed = fixture.search(&json!({
        "change": {"from": {"revision": "HEAD"}, "to": {}}
    }))?;
    assert_eq!(
        changes(&removed),
        [(
            "beacon".to_owned(),
            "removed".to_owned(),
            Some("caf\u{e9}.rs".to_owned()),
            None
        )]
    );
    Ok(())
}

/// `paths` narrows which changed paths are compared, through the same glob
/// engine every other selector uses.
#[test]
fn change_compares_only_the_paths_the_selector_keeps() -> TestResult {
    let base = [("src/lib.rs", "pub fn kept() {}\n")];
    let head = [
        ("src/added.rs", "pub fn added() {}\n"),
        ("other/added.rs", "pub fn elsewhere() {}\n"),
    ];
    let fixture = Fixture::revisions(&base, &head, &[])?;

    let answer = fixture.search(&json!({
        "change": {"from": {"revision": "baseline"}, "to": {"revision": "HEAD"}},
        "paths": {"include": ["src/**"]}
    }))?;

    assert_eq!(
        changes(&answer),
        [(
            "added".to_owned(),
            "added".to_owned(),
            None,
            Some("src/added.rs".to_owned())
        )]
    );
    Ok(())
}

/// A comparison answers declarations, and a file search answers text.
#[test]
fn change_with_a_file_target_refuses_as_an_invalid_request() -> TestResult {
    let fixture = Fixture::baseline(&[("src/lib.rs", "pub fn kept() {}\n")])?
        .head(&[("src/added.rs", "pub fn added() {}\n")], &[])?;

    let error = fixture
        .search(&json!({
            "change": {"from": {"revision": "baseline"}, "to": {"revision": "HEAD"}},
            "target": "file"
        }))
        .expect_err("a file search beside change must refuse");

    assert_eq!(error.slug(), errors::server::read_invalid::SLUG);
    assert!(
        error
            .context()
            .any(|(key, value)| key == "field" && value == "target")
    );
    Ok(())
}

/// `head` defaults to `HEAD`, and a comparison of one revision against itself
/// answers nothing.
#[test]
fn change_of_one_revision_against_itself_answers_nothing() -> TestResult {
    let fixture = Fixture::baseline(&[("src/lib.rs", "pub fn kept() {}\n")])?;

    let answer = fixture
        .search(&json!({"change": {"from": {"revision": "HEAD"}, "to": {"revision": "HEAD"}}}))?;

    assert!(answer.results.is_empty(), "{answer:?}");
    Ok(())
}

/// A changed blob past the per-file byte bound joins neither side's index,
/// so it contributes no declaration while the changed path beside it answers.
#[test]
fn change_answers_the_rest_when_one_changed_blob_is_oversized() -> TestResult {
    let oversized = format!("pub fn oversized() {{\n    // {}\n}}\n", "x".repeat(2_048));
    let base = [("src/lib.rs", "pub fn kept() {}\n")];
    let head = [
        ("src/added.rs", "pub fn added() {}\n"),
        ("src/oversized.rs", oversized.as_str()),
    ];
    let limits = WorkspaceIndexLimits::new(64, 512, 262_144, 8)?;
    let fixture = Fixture::revisions(&base, &head, &[])?.under(limits);

    let answer = fixture.baseline_to_head()?;

    assert_eq!(
        changes(&answer),
        [(
            "added".to_owned(),
            "added".to_owned(),
            None,
            Some("src/added.rs".to_owned())
        )]
    );
    Ok(())
}

/// Files without declarations do not consume the contribution result bound.
#[test]
fn change_compares_contributions_beside_many_nondeclaration_files() -> TestResult {
    let fixture = Fixture::baseline(&[("src/lib.rs", "pub fn kept() {}\n")])?;
    // The tree entries sort `added.rs` ahead of the `noise` directory, so the
    // one declaration this comparison can answer is compared before the
    // budget is spent on the rest.
    let root = fixture.directory.path();
    fs::write(root.join("added.rs"), "pub fn added() {}\n")?;
    fs::create_dir_all(root.join("noise"))?;
    let noise_files = 512;
    for index in 0..noise_files {
        fs::write(root.join(format!("noise/{index:04}.txt")), "prose\n")?;
    }
    commit_all(root, "head");

    let answer = fixture.baseline_to_head()?;

    assert_eq!(
        changes(&answer),
        [(
            "added".to_owned(),
            "added".to_owned(),
            None,
            Some("added.rs".to_owned())
        )]
    );
    assert!(answer.warnings.is_empty(), "{answer:?}");
    Ok(())
}

/// Paging visits every change beyond the workspace result bound.
#[test]
fn change_pages_the_full_result_set() -> TestResult {
    let base = [("src/lib.rs", "pub fn kept() {}\n")];
    let head = [("src/added.rs", "pub fn first() {}\npub fn second() {}\n")];
    let limits = WorkspaceIndexLimits::new(64, 1_000_000, 262_144, 8)?;
    let fixture = Fixture::revisions(&base, &head, &[])?.under(limits);

    let mut all = Vec::new();
    for number in 1..=2 {
        let answer = fixture.search(&json!({"change":{"from":{"revision":"baseline"},"to":{"revision":"HEAD"}},"max_results":1,"page":number}))?;
        assert_eq!(answer.pagination.total, 2);
        assert_eq!(answer.results.len(), 1);
        assert!(answer.warnings.is_empty(), "{answer:?}");
        all.extend(changes(&answer));
    }
    assert_eq!(
        all.iter()
            .map(|row| row.0.as_str())
            .collect::<std::collections::BTreeSet<_>>(),
        std::collections::BTreeSet::from(["first", "second"])
    );
    Ok(())
}

#[test]
fn change_includes_declarations_across_depth_bands() -> TestResult {
    let deep = format!(
        "pub fn deep() -> i32 {{ {open}1{close} }}\n",
        open = "(".repeat(600),
        close = ")".repeat(600),
    );
    let base = [("src/lib.rs", "pub fn kept() {}\n")];
    let head = [
        ("src/added.rs", "pub fn added() {}\n"),
        ("src/deep.rs", deep.as_str()),
    ];
    let fixture = Fixture::revisions(&base, &head, &[])?;

    let answer = fixture.baseline_to_head()?;

    assert_eq!(
        changes(&answer),
        [
            (
                "added".to_owned(),
                "added".to_owned(),
                None,
                Some("src/added.rs".to_owned())
            ),
            (
                "deep".to_owned(),
                "added".to_owned(),
                None,
                Some("src/deep.rs".to_owned())
            )
        ]
    );
    assert!(answer.warnings.is_empty(), "{answer:?}");
    Ok(())
}

/// Index bounds tight enough that a file three folders deep crosses them.
fn shallow_limits() -> TestResult<WorkspaceIndexLimits> {
    let limits = WorkspaceIndexLimits::new(10_000, 1 << 20, 64 << 20, 2)?;
    Ok(limits)
}

/// A base side whose changed path crosses the index's directory depth bound
/// refuses the comparison rather than answering the head side alone.
#[test]
fn change_refuses_a_base_side_past_the_directory_depth_bound() -> TestResult {
    let base = [
        ("src/lib.rs", "pub fn kept() {}\n"),
        ("a/b/c/deep.rs", "pub fn deep() {}\n"),
    ];
    let fixture = Fixture::baseline(&base)?.under(shallow_limits()?);
    let root = fixture.directory.path();
    fs::remove_dir_all(root.join("a"))?;
    commit_all(root, "head");

    let error = fixture
        .baseline_to_head()
        .expect_err("the base side crosses the depth bound");

    assert_eq!(error.slug(), errors::index::workspace_too_deep::SLUG);
    assert!(
        error
            .context()
            .any(|(key, value)| { key == "path" && value == "a/b/c/deep.rs" })
    );
    assert!(
        error
            .context()
            .any(|(key, value)| { key == "field" && value == "source.directory_depth" })
    );
    assert!(
        error
            .context()
            .any(|(key, value)| key == "observed" && value == "3")
    );
    assert!(
        error
            .context()
            .any(|(key, value)| key == "maximum" && value == "2")
    );
    Ok(())
}

/// A committed head side whose changed path crosses the index's directory depth
/// bound refuses the comparison once the base side is indexed.
#[test]
fn change_refuses_a_head_side_past_the_directory_depth_bound() -> TestResult {
    let base = [("src/lib.rs", "pub fn kept() {}\n")];
    let fixture = Fixture::baseline(&base)?.under(shallow_limits()?);
    let root = fixture.directory.path();
    write_all(root, &[("a/b/c/deep.rs", "pub fn deep() {}\n")])?;
    commit_all(root, "head");
    // The working tree no longer holds the file, so the current index builds.
    fs::remove_dir_all(root.join("a"))?;

    let error = fixture
        .baseline_to_head()
        .expect_err("the head side crosses the depth bound");

    assert_eq!(error.slug(), errors::index::workspace_too_deep::SLUG);
    assert!(
        error
            .context()
            .any(|(key, value)| { key == "path" && value == "a/b/c/deep.rs" })
    );
    assert!(
        error
            .context()
            .any(|(key, value)| { key == "field" && value == "source.directory_depth" })
    );
    assert!(
        error
            .context()
            .any(|(key, value)| key == "observed" && value == "3")
    );
    assert!(
        error
            .context()
            .any(|(key, value)| key == "maximum" && value == "2")
    );
    Ok(())
}

/// A comparison answers declarations, and a commit search answers commits.
#[test]
fn change_with_a_commit_target_refuses_as_an_invalid_request() -> TestResult {
    let fixture = Fixture::baseline(&[("src/lib.rs", "pub fn kept() {}\n")])?;
    let request = json!({"target": "commit", "query": "kept", "change": {"from": {"revision": "baseline"}, "to": {"revision": "HEAD"}}});

    let error = fixture
        .search(&request)
        .expect_err("a commit search beside change must refuse");

    assert_eq!(error.slug(), errors::server::read_invalid::SLUG);
    assert!(
        error
            .context()
            .any(|(key, value)| key == "field" && value == "change")
    );
    assert!(error.context().any(|(key, value)| {
        key == "violation"
            && value == "a comparison answers declarations, and a commit search answers commits"
    }));
    Ok(())
}

/// `change` names both sides itself, so `rev` has nothing left to address.
#[test]
fn change_beside_rev_refuses_as_an_invalid_request() -> TestResult {
    let fixture = Fixture::baseline(&[("src/lib.rs", "pub fn kept() {}\n")])?;

    let error = fixture
        .search(&json!({"change": {"from": {"revision": "baseline"}, "to": {"revision": "HEAD"}}, "revision": "main"}))
        .expect_err("change beside rev must refuse");

    assert_eq!(error.slug(), errors::server::read_invalid::SLUG);
    assert!(
        error
            .context()
            .any(|(key, value)| key == "field" && value == "change")
    );
    assert!(
        error.context().any(|(key, value)| {
            key == "violation" && value == "change names its own revisions"
        })
    );
    Ok(())
}

/// A lexical query and a comparison select different result sets.
#[test]
fn change_beside_query_refuses_as_an_invalid_request() -> TestResult {
    let fixture = Fixture::baseline(&[("src/lib.rs", "pub fn kept() {}\n")])?;

    let error = fixture
        .search(&json!({"change": {"from": {"revision": "baseline"}, "to": {"revision": "HEAD"}}, "query": "kept"}))
        .expect_err("change beside query must refuse");

    assert_eq!(error.slug(), errors::server::read_invalid::SLUG);
    assert!(
        error
            .context()
            .any(|(key, value)| key == "field" && value == "change")
    );
    assert!(error.context().any(|(key, value)| {
        key == "violation" && value == "query and change select different result sets"
    }));
    Ok(())
}

/// Package facts are served for the current tree alone, so a scope past
/// `local` refuses beside a comparison of two committed revisions.
#[test]
fn change_beside_a_scope_past_local_refuses_as_an_invalid_request() -> TestResult {
    let fixture = Fixture::baseline(&[("src/lib.rs", "pub fn kept() {}\n")])?;

    for scope in ["global", "all"] {
        let error = fixture
            .search(&json!({"change": {"from": {"revision": "baseline"}, "to": {"revision": "HEAD"}}, "scope": scope}))
            .expect_err("change beside a wider scope must refuse");
        assert_eq!(error.slug(), errors::server::read_invalid::SLUG);
        assert!(
            error
                .context()
                .any(|(key, value)| key == "field" && value == "scope")
        );
        assert!(
            error
                .context()
                .any(|(key, value)| key == "violation" && value == crate::read::LOCAL_SCOPE_NEEDED)
        );
    }
    Ok(())
}

/// Every search order preserves the shared comparison's path and range order.
#[test]
fn change_orders_every_requested_order_deterministically() -> TestResult {
    let base = [("src/b.rs", "pub fn second() {}\n")];
    let head = [
        ("src/a.rs", "pub fn first() {}\n"),
        ("src/b.rs", "pub fn second(flag: bool) {}\n"),
    ];
    let fixture = Fixture::revisions(&base, &head, &[])?;

    for order in ["relevance", "path", "identity"] {
        let answer = fixture.search(&json!({"change": {"from": {"revision": "baseline"}, "to": {"revision": "HEAD"}}, "order": order}))?;
        let names: Vec<String> = changes(&answer).into_iter().map(|hit| hit.0).collect();
        assert_eq!(names, ["first", "second"], "order={order}");
    }
    Ok(())
}

/// A comparison ranks nothing, so no hit carries a score even when
/// `include` names one.
#[test]
fn change_hits_carry_no_score() -> TestResult {
    let fixture = Fixture::baseline(&[("src/lib.rs", "pub fn kept() {}\n")])?
        .head(&[("src/added.rs", "pub fn added() {}\n")], &[])?;

    let answer = fixture.search(&json!({
        "change": {"from": {"revision": "baseline"}, "to": {"revision": "HEAD"}},
        "include": {"score": true}
    }))?;

    assert!(answer.results[0].score.is_none(), "{answer:?}");
    assert_eq!(answer.results[0].matched_by, [MatchedField::Change]);
    Ok(())
}

#[test]
fn change_refuses_a_revision_that_resolves_to_nothing() -> TestResult {
    let fixture = Fixture::baseline(&[("src/lib.rs", "pub fn kept() {}\n")])?;

    let error = fixture
        .search(&json!({"change": {"from": {"revision": "no-such-branch"}, "to": {"revision": "HEAD"}}}))
        .expect_err("an unknown revision must refuse");

    assert_eq!(error.slug(), errors::history::revision_unknown::SLUG);
    assert!(
        error
            .context()
            .any(|(key, value)| { key == "rev" && value == "no-such-branch" })
    );
    Ok(())
}

#[test]
fn change_refuses_a_workspace_with_no_repository() -> TestResult {
    let fixture = Fixture {
        directory: tempfile::tempdir()?,
        limits: WorkspaceIndexLimits::default(),
    };

    let error = fixture
        .baseline_to_head()
        .expect_err("a workspace with no repository must refuse");

    assert_eq!(error.slug(), errors::history::unversioned::SLUG);
    let canonical = fs::canonicalize(fixture.directory.path())?;
    assert!(
        error
            .context()
            .any(|(key, value)| { key == "workspace" && value == canonical.display().to_string() })
    );
    Ok(())
}

#[test]
fn change_refuses_conflicting_source_states() -> TestResult {
    let fixture = Fixture::baseline(&[("src/lib.rs", "pub fn kept() {}\n")])?;

    let error = fixture
        .search(&json!({"change": {"from": {"revision": "HEAD", "cached": true}}}))
        .expect_err("two selected Git states must refuse");

    assert_eq!(error.slug(), errors::server::read_invalid::SLUG);
    assert!(
        error
            .context()
            .any(|(key, value)| { key == "field" && value == "change.from" })
    );
    assert!(
        error
            .context()
            .any(|(key, value)| { key == "violation" && value == "invalid_source" })
    );
    Ok(())
}

/// An ancestry suffix on `base` names the same commit the tag does: `HEAD~1` and
/// `HEAD^` both reach the baseline one commit below `HEAD`.
#[test]
fn change_resolves_an_ancestry_suffix_on_the_base() -> TestResult {
    let base = [("src/lib.rs", "pub fn kept() {}\n")];
    let head = [("src/lib.rs", "pub fn kept() {}\npub fn added() {}\n")];
    let fixture = Fixture::revisions(&base, &head, &[])?;
    let expected = sorted_changes(&fixture.baseline_to_head()?);

    for base in ["HEAD~1", "HEAD^", "HEAD~"] {
        let answer = fixture
            .search(&json!({"change": {"from": {"revision": base}, "to": {"revision": "HEAD"}}}))?;
        assert_eq!(sorted_changes(&answer), expected, "base {base}");
    }
    assert_eq!(expected, [row("added", "added", None, Some("src/lib.rs"))]);
    let error = fixture
        .search(
            &json!({"change": {"from": {"revision": "HEAD~1/src"}, "to": {"revision": "HEAD"}}}),
        )
        .expect_err("an unresolved Source revision must refuse");
    assert_eq!(error.slug(), errors::history::revision_unknown::SLUG);
    assert!(
        error
            .context()
            .any(|(key, value)| key == "rev" && value == "HEAD~1/src")
    );
    Ok(())
}

/// The base revision of the impact fixture: `watched`, the declaration a later
/// revision widens, with `calls_watched` calling it; and, in a file of its own, an
/// unrelated declaration spelled the same, with a caller of its own.
const IMPACT_BASE: &[(&str, &str)] = &[
    (
        "lib.rs",
        "pub fn watched() {}\npub fn calls_watched() {\n    watched();\n}\n",
    ),
    (
        "other.rs",
        "pub fn watched() {}\npub fn calls_legacy() {\n    watched();\n}\n",
    ),
];

/// The head revision of the impact fixture: `watched` takes a parameter, and its
/// caller's bytes are the base revision's.
const IMPACT_HEAD: &[(&str, &str)] = &[(
    "lib.rs",
    "pub fn watched(flag: bool) {}\npub fn calls_watched() {\n    watched();\n}\n",
)];

/// A walk needs references a language engine resolves, and an engine session serves
/// the current tree; the walk from a comparison's changed declarations is not served,
/// so the server refuses the pairing instead of answering a walk that could follow no
/// edge.
#[test]
fn change_refuses_a_traversal_riding_beside_it() -> TestResult {
    let fixture = Fixture::revisions(IMPACT_BASE, IMPACT_HEAD, &[])?;

    let error = fixture
        .search(&json!({
            "change": {"from": {"revision": "baseline"}, "to": {"revision": "HEAD"}},
            "traversal": {"direction": "in", "kinds": ["calls"]}
        }))
        .expect_err("a walk beside a comparison must refuse");

    assert_eq!(error.slug(), errors::server::read_unsupported::SLUG);
    assert!(error.context().any(|(key, value)| {
        key == "capability" && value == "edge traversal beside a comparison"
    }));
    Ok(())
}

fn changed_path(identity: &Value) -> Option<String> {
    let source =
        rift_protocol::identity::SourceAddress::parse(identity["source"].as_str()?).ok()?;
    match source.target() {
        rift_protocol::identity::SourceTarget::Path(path) => Some(path.clone()),
        _ => None,
    }
}

fn contribution_fixture() -> TestResult<tempfile::TempDir> {
    let root = tempfile::tempdir()?;
    write_all(
        root.path(),
        &[
            (
                "Cargo.toml",
                "[package]\nname='beacon'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
            ),
            ("lib.rs", "pub fn beacon() -> u8 { 1 }\n"),
        ],
    )?;
    init(root.path());
    commit_settled(root.path(), "initial", ["Cargo.toml", "lib.rs"]);
    Ok(root)
}

fn published(root: &Path) -> Result<ReadService, RiftError> {
    ReadService::build(
        root,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
        HistoryConfiguration::default(),
    )
}

#[test]
fn shared_comparison_distinguishes_head_cached_and_saved_contributions() -> TestResult {
    let root = contribution_fixture()?;
    fs::write(root.path().join("lib.rs"), "pub fn beacon() -> u8 { 2 }\n")?;
    git(root.path(), &["add", "lib.rs"]);
    fs::write(root.path().join("lib.rs"), "pub fn beacon() -> u8 { 3 }\n")?;
    let current = published(root.path())?;
    for (from, to) in [
        (
            LocalState {
                revision: Some("HEAD".into()),
                ..Default::default()
            },
            LocalState {
                cached: true,
                ..Default::default()
            },
        ),
        (
            LocalState {
                cached: true,
                ..Default::default()
            },
            LocalState::default(),
        ),
    ] {
        let answer = local_change(
            root.path(),
            &ChangeSelection {
                from,
                to,
                ..Default::default()
            },
            &current,
            current.workspace_limits(),
        )?;
        let changed = answer
            .changes
            .iter()
            .find(|row| {
                row.after.as_ref().is_some_and(|identity| {
                    identity
                        .fqdn
                        .as_ref()
                        .is_some_and(|fqdn| fqdn.as_str().ends_with("#beacon"))
                })
            })
            .expect("changed contribution");
        assert_eq!(changed.kind, ChangeKind::Modified);
        assert!(changed.before.is_some());
    }
    Ok(())
}

#[test]
fn shared_comparison_detects_a_manifest_binding_change_without_source_edits() -> TestResult {
    let root = contribution_fixture()?;
    fs::write(
        root.path().join("Cargo.toml"),
        "[package]\nname='beacon'\nversion='1.0.0'\n[lib]\nname='selected'\npath='lib.rs'\n",
    )?;
    let current = published(root.path())?;
    let repository = Repository::open(root.path())?;
    let head = repository.resolve("HEAD")?;
    let selected = repository.select_source(rift_history::GitSourceState::Commit(head), None)?;
    let blob = selected.entry("lib.rs")?.ok_or("committed source")?.blob();
    assert!(
        matches!(current.index().captured_file_identity(&rift_core::ProjectPath::new("lib.rs".to_owned())?), Some(rift_core::FileIdentity::Blob { id, .. }) if id == blob)
    );
    let answer = local_change(
        root.path(),
        &ChangeSelection {
            from: LocalState {
                revision: Some("HEAD".into()),
                ..Default::default()
            },
            to: LocalState::default(),
            ..Default::default()
        },
        &current,
        current.workspace_limits(),
    )?;
    let changed = answer.changes.iter().find(|row| row.after.as_ref().is_some_and(|identity| matches!(identity.source.target(), rift_protocol::identity::SourceTarget::Path(path) if path == "lib.rs"))).ok_or("rebound contribution")?;
    assert_eq!(changed.kind, ChangeKind::Modified);
    assert_ne!(
        changed.before.as_ref().ok_or("before")?.fqdn,
        changed.after.as_ref().ok_or("after")?.fqdn
    );

    Ok(())
}

#[test]
fn binding_dependents_follow_authored_module_routes_across_directories() -> TestResult {
    let root = tempfile::tempdir()?;
    write_all(
        root.path(),
        &[
            (
                "Cargo.toml",
                "[package]\nname='routes'\nversion='1.0.0'\n[lib]\npath='src/lib.rs'\n",
            ),
            ("src/lib.rs", "pub mod router;\n"),
            (
                "src/router.rs",
                "#[path=\"elsewhere/shared.rs\"] pub mod old;\n",
            ),
            ("src/elsewhere/shared.rs", "pub fn beacon() {}\n"),
            ("unused.rs", "pub fn unrelated() {}\n"),
        ],
    )?;
    init(root.path());
    commit_all(root.path(), "capture authored module route");
    fs::write(
        root.path().join("src/router.rs"),
        "#[path=\"elsewhere/shared.rs\"] pub mod selected;\n",
    )?;
    let current = published(root.path())?;
    let dependents = current
        .index()
        .binding_dependents("src/router.rs")
        .collect::<Vec<_>>();
    assert_eq!(dependents, ["src/elsewhere/shared.rs"]);
    let result = local_change(
        root.path(),
        &ChangeSelection {
            from: LocalState {
                revision: Some("HEAD".into()),
                ..Default::default()
            },
            to: LocalState::default(),
            ..Default::default()
        },
        &current,
        current.workspace_limits(),
    )?;
    let rebound = result.changes.iter().find(|row| row.after.as_ref().is_some_and(|identity| {
        matches!(identity.source.target(), rift_protocol::identity::SourceTarget::Path(path) if path == "src/elsewhere/shared.rs")
    })).ok_or("rebound shared source")?;
    assert_eq!(rebound.kind, ChangeKind::Modified);
    assert_ne!(
        rebound.before.as_ref().ok_or("before")?.fqdn,
        rebound.after.as_ref().ok_or("after")?.fqdn
    );

    Ok(())
}

#[test]
fn uncovered_removal_emits_an_operator_warning() -> TestResult {
    let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
    let root = contribution_fixture()?;
    fs::write(root.path().join(".gitignore"), "lib.rs\n")?;
    fs::remove_file(root.path().join("lib.rs"))?;
    let current = published(root.path())?;
    let answer = whole_change(
        root.path(),
        &ChangeSelection {
            from: LocalState {
                revision: Some("HEAD".into()),
                ..Default::default()
            },
            to: LocalState::default(),
            ..Default::default()
        },
        &current,
        current.workspace_limits(),
    )?;
    assert_operator_warning(&mut drain, "change.compare");
    let [ignore_file] = answer.changes.as_slice() else {
        return Err(format!("the entry of `.gitignore` alone: {answer:?}").into());
    };
    let written = changed_path(&serde_json::to_value(&ignore_file.after)?);
    assert_eq!(written.as_deref(), Some(".gitignore"));
    Ok(())
}

#[test]
fn distinct_repositories_never_pair_provider_local_references() -> TestResult {
    let root = contribution_fixture()?;
    let other = contribution_fixture()?;
    fs::write(
        root.path().join("rift.toml"),
        format!("[projects]\nother = '{}'\n", other.path().display()),
    )?;
    let current = published(root.path())?;
    let answer = local_change(
        root.path(),
        &ChangeSelection {
            max_results: Some(100),
            from: LocalState {
                revision: Some("HEAD".into()),
                ..Default::default()
            },
            to: LocalState {
                project: Some("other".into()),
                cached: true,
                ..Default::default()
            },
            ..Default::default()
        },
        &current,
        current.workspace_limits(),
    )?;
    assert_eq!(answer.changes.len(), 12);
    assert!(
        answer
            .changes
            .iter()
            .all(|change| change.before.is_some() ^ change.after.is_some())
    );

    assert!(
        answer
            .changes
            .iter()
            .any(|change| change.kind == ChangeKind::Added
                && change.before.is_none()
                && change.after.is_some())
    );
    assert!(
        answer
            .changes
            .iter()
            .any(|change| change.kind == ChangeKind::Removed
                && change.before.is_some()
                && change.after.is_none())
    );
    Ok(())
}

#[test]
fn local_tool_and_sparql_producer_expose_the_same_comparison() -> TestResult {
    let root = contribution_fixture()?;
    git(root.path(), &["config", "core.autocrlf", "true"]);
    fs::write(root.path().join("lib.rs"), "pub fn beacon() -> u8 { 2 }\n")?;
    fs::write(
        root.path().join("a.rs"),
        "pub fn zebra() {}\npub fn alpha() {}\n",
    )?;
    fs::write(root.path().join("z.rs"), "pub fn last() {}\n")?;
    let current = published(root.path())?;
    let params: SearchParams = serde_json::from_value(
        json!({"change":{"from":{"revision":"HEAD"},"to":{}}, "scope":"local"}),
    )?;
    let selection = params.change.as_ref().expect("selection");
    let tool = local_change(
        root.path(),
        &ChangeSelection {
            from: selection.from.clone(),
            to: selection.to.clone(),
            ..Default::default()
        },
        &current,
        current.workspace_limits(),
    )?;
    assert_eq!(tool.changes.len(), 4, "{tool:?}");
    let retrieval = search_change(
        root.path(),
        (&params, SearchRows::Page),
        selection,
        &current,
        current.workspace_limits(),
    )?;
    assert_eq!(
        tool.changes,
        retrieval
            .results
            .into_iter()
            .filter_map(|row| row.change)
            .collect::<Vec<_>>()
    );

    Ok(())
}

#[test]
fn shared_comparison_accepts_git_clean_lf_worktree_with_autocrlf() -> TestResult {
    let root = contribution_fixture()?;
    let source = "pub fn beacon() -> u8 {\n    1\n}\n";
    fs::write(root.path().join("lib.rs"), source)?;
    commit_all(root.path(), "multiline declaration");
    git(root.path(), &["config", "core.autocrlf", "true"]);
    fs::write(root.path().join("lib.rs"), source)?;
    fs::OpenOptions::new()
        .write(true)
        .open(root.path().join("lib.rs"))?
        .set_times(fs::FileTimes::new().set_modified(
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000),
        ))?;
    let current = published(root.path())?;
    assert!(matches!(
        current
            .index()
            .captured_file_identity(&ProjectPath::new("lib.rs".to_owned())?),
        Some(FileIdentity::Stat(_))
    ));
    let git_diff = std::process::Command::new("git")
        .current_dir(root.path())
        .args(["diff", "--quiet"])
        .status()?;
    assert!(git_diff.success(), "Git must report the LF worktree clean");
    for selection in [
        json!({"from":{"revision":"HEAD"},"to":{}}),
        json!({"from":{},"to":{"revision":"HEAD"}}),
        json!({"from":{"cached":true},"to":{}}),
    ] {
        let selection = serde_json::from_value(selection)?;
        let answer = whole_change(
            root.path(),
            &selection,
            &current,
            current.workspace_limits(),
        )?;
        assert!(answer.changes.is_empty(), "{answer:?}");
    }
    fs::write(root.path().join("lib.rs"), source.replace("    1", "    2"))?;
    let current = published(root.path())?;
    let selection = serde_json::from_value(json!({"from":{"revision":"HEAD"},"to":{}}))?;
    let answer = local_change(
        root.path(),
        &selection,
        &current,
        current.workspace_limits(),
    )?;
    assert_eq!(answer.changes.len(), 1, "{answer:?}");
    assert_eq!(answer.changes[0].kind, ChangeKind::Modified);
    Ok(())
}

#[test]
fn shared_comparison_pairs_a_cached_rename_by_blob_identity() -> TestResult {
    let root = contribution_fixture()?;
    git(root.path(), &["mv", "lib.rs", "renamed.rs"]);
    fs::write(
        root.path().join("Cargo.toml"),
        "[package]\nname='beacon'\nversion='1.0.0'\n[lib]\npath='renamed.rs'\n",
    )?;
    git(root.path(), &["add", "Cargo.toml"]);
    let current = published(root.path())?;
    let answer = local_change(
        root.path(),
        &ChangeSelection {
            from: LocalState {
                revision: Some("HEAD".into()),
                ..Default::default()
            },
            to: LocalState {
                cached: true,
                ..Default::default()
            },
            ..Default::default()
        },
        &current,
        current.workspace_limits(),
    )?;
    let row = answer
        .changes
        .iter()
        .find(|row| {
            row.after.as_ref().is_some_and(|identity| {
                identity
                    .fqdn
                    .as_ref()
                    .is_some_and(|fqdn| fqdn.as_str().ends_with("#beacon"))
            })
        })
        .expect("renamed contribution");
    assert_eq!(row.kind, ChangeKind::Modified);
    assert_ne!(
        row.before.as_ref().expect("before").source.target(),
        row.after.as_ref().expect("after").source.target()
    );
    Ok(())
}

#[test]
fn each_project_resolves_its_own_saved_repository() -> TestResult {
    let root = contribution_fixture()?;
    let other = contribution_fixture()?;
    fs::write(
        root.path().join("rift.toml"),
        format!("[projects]\nother = '{}'\n", other.path().display()),
    )?;
    let current = published(root.path())?;
    let answer = local_change(
        root.path(),
        &ChangeSelection {
            max_results: Some(100),
            from: LocalState::default(),
            to: LocalState {
                project: Some("other".into()),
                ..Default::default()
            },
            ..Default::default()
        },
        &current,
        current.workspace_limits(),
    )?;
    let declarations = answer.changes.iter().filter(|row| {
        row.after.as_ref().or(row.before.as_ref()).is_some_and(|identity| {
            matches!(identity.source.target(), rift_protocol::identity::SourceTarget::Path(path) if path == "lib.rs")
        })
    }).collect::<Vec<_>>();
    assert_eq!(declarations.len(), 2);
    assert_eq!(declarations[0].kind, ChangeKind::Removed);
    assert!(declarations[0].after.is_none());
    assert_eq!(declarations[1].kind, ChangeKind::Added);
    assert!(declarations[1].before.is_none());
    assert_eq!(
        declarations[1]
            .after
            .as_ref()
            .ok_or("after identity")?
            .source
            .selector("project"),
        Some("other")
    );

    Ok(())
}

#[test]
fn submodule_sides_keep_distinct_repository_and_source_identities() -> TestResult {
    let root = contribution_fixture()?;
    let first = contribution_fixture()?;
    let second = contribution_fixture()?;
    for (name, child) in [("first", &first), ("second", &second)] {
        git(
            root.path(),
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                child.path().to_str().ok_or("child path")?,
                name,
            ],
        );
    }
    commit_all(root.path(), "capture child repositories");
    let current = published(root.path())?;
    for (revision, cached) in [(Some("HEAD".into()), false), (None, false), (None, true)] {
        let answer = local_change(
            root.path(),
            &ChangeSelection {
                max_results: Some(100),
                from: LocalState {
                    revision: Some("HEAD".into()),
                    submodule: Some("first".into()),
                    ..Default::default()
                },
                to: LocalState {
                    revision,
                    cached,
                    submodule: Some("second".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
            &current,
            current.workspace_limits(),
        )?;
        let declarations = answer.changes.iter().filter(|row| {
            row.after.as_ref().or(row.before.as_ref()).is_some_and(|identity| {
                matches!(identity.source.target(), rift_protocol::identity::SourceTarget::Path(path) if path == "lib.rs")
            })
        }).collect::<Vec<_>>();
        assert_eq!(declarations.len(), 2);
        assert_eq!(declarations[0].kind, ChangeKind::Removed);
        assert_eq!(declarations[1].kind, ChangeKind::Added);
        assert_eq!(
            declarations[0]
                .before
                .as_ref()
                .ok_or("before identity")?
                .source
                .selector("submodule"),
            Some("first")
        );
        assert_eq!(
            declarations[1]
                .after
                .as_ref()
                .ok_or("after identity")?
                .source
                .selector("submodule"),
            Some("second")
        );
    }
    Ok(())
}

/// `[source]` patterns name paths of the workspace inside a submodule too: one they exclude is
/// refused, and in another only the files they exclude there are left out.
#[test]
fn source_patterns_name_workspace_paths_inside_a_selected_submodule() -> TestResult {
    const EXCLUDING: &str = "[source]\nexclude = ['vendor/**', 'src/**', 'libs/*/src/hidden.rs']\n";
    let sources = [
        ("src/hidden.rs", "pub fn hidden() {}\n"),
        ("src/kept.rs", "pub fn kept() {}\n"),
    ];
    let fixture = Fixture::baseline(&[("rift.toml", EXCLUDING), ("src/own.rs", "")])?;
    let root = fixture.directory.path();
    let child = Fixture::baseline(&sources)?;
    let origin = child.directory.path().to_str().ok_or("child path")?;
    let submodules = ["vendor/lib", "libs/[open]"];
    for name in submodules {
        let adding = ["-c", "protocol.file.allow=always", "submodule", "add", "-q"];
        git(root, &[&adding[..], &[origin, name]].concat());
    }
    commit_all(root, "add children");
    git(root, &["tag", "added"]);
    for name in submodules {
        for (path, source) in sources {
            let grown = format!("{source}pub fn fresh() {{}}\n");
            fs::write(root.join(name).join(path), grown)?;
        }
        commit_all(&root.join(name), "grow");
    }
    commit_all(root, "move children");

    let current = published(root)?;
    let compared = |submodule: &str, to: Value| -> TestResult<Result<ChangeResult, RiftError>> {
        let mut to = to;
        to["submodule"] = json!(submodule);
        let from = json!({"revision": "added", "submodule": submodule});
        let selection = serde_json::from_value(json!({"from": from, "to": to}))?;
        let limits = current.workspace_limits();
        Ok(local_change(root, &selection, &current, limits))
    };
    for to in [
        json!({}),
        json!({"cached": true}),
        json!({"revision": "HEAD"}),
    ] {
        let refused = compared("vendor/lib", to.clone())?.expect_err("an excluded submodule");
        assert_eq!(
            refused.slug(),
            errors::server::read_source_unavailable::SLUG,
            "{to}"
        );
        let answer = compared("libs/[open]", to.clone())??;
        let mut paths = std::collections::BTreeSet::new();
        for change in &answer.changes {
            assert_ne!(change.kind, ChangeKind::Removed, "{to}: {change:?}");
            for side in [&change.before, &change.after].into_iter().flatten() {
                paths.extend(changed_path(&serde_json::to_value(side)?));
            }
        }
        assert_eq!(
            paths.into_iter().collect::<Vec<_>>(),
            ["src/kept.rs"],
            "{to}"
        );
    }
    Ok(())
}

/// A name that a module re-exports is a change of that module, although it declares nothing
/// there. A re-export of every name of a module names none, so the log tells of it once, and
/// the declarations beside the re-exports are listed.
#[test]
fn a_re_exported_name_is_a_change_of_the_module_that_offers_it() -> TestResult {
    const BEFORE: &str = "export { kept } from './kept';
export { gone } from './parts';
export { moved } from './parts';
import { passed } from './parts';
export { passed };
export * from './kept';
";
    const AFTER: &str = "export { kept } from './kept';
export { moved } from './kept';
export { fresh as renamed } from './parts';
import { passed } from './kept';
export { passed };
export * as parts from './parts';
export * from './parts';
export function own() {}
";
    let functions = |names: &[&str]| -> String {
        let written = names
            .iter()
            .map(|name| format!("export function {name}() {{}}\n"));
        written.collect()
    };
    let kept = functions(&["kept", "moved", "passed"]);
    let parts = functions(&["gone", "moved", "passed", "fresh"]);
    let base = [
        (
            "package.json",
            "{\"name\": \"beacon\", \"version\": \"1.0.0\"}\n",
        ),
        ("src/kept.ts", kept.as_str()),
        ("src/parts.ts", parts.as_str()),
        ("src/index.ts", BEFORE),
    ];
    let fixture = Fixture::revisions(&base, &[("src/index.ts", AFTER)], &[])?;
    let index = Some("src/index.ts");

    for to in [json!({"revision": "HEAD"}), json!({})] {
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("rift_server=warn")
            .install()?;
        let answer = fixture.search(&json!({
            "change": {"from": {"revision": "baseline"}, "to": to}
        }))?;
        drop(recorder);

        assert_eq!(
            sorted_changes(&answer),
            [
                row("gone", "removed", index, None),
                row("moved", "modified", index, index),
                row("own", "added", None, index),
                row("parts", "added", None, index),
                row("passed", "modified", index, index),
                row("renamed", "added", None, index),
            ],
            "{to}"
        );
        let wire = serde_json::to_value(&answer)?;
        let hits = wire["results"].as_array().ok_or("hits")?;
        let moved = hits
            .iter()
            .find(|hit| hit["hit"]["symbol"]["name"] == "moved")
            .ok_or("the name that moved")?;
        assert_eq!(moved["line"], 2, "{to}: {moved}");
        assert_eq!(moved["change"]["before"]["line"], 3, "{to}: {moved}");
        let records = drain.queued_records();
        let told = |operation: &str| {
            let records = records.iter();
            records
                .filter(|record| record.operation() == operation)
                .count()
        };
        assert_eq!(told("change.reexports"), 1, "{to}");
        assert_eq!(
            told("change.compare"),
            0,
            "{to}: every declaration is known"
        );
    }
    Ok(())
}

/// The default export of an imported name is a re-export. Whether an import, an export or one
/// name in the braces takes a type alone is part of what is written.
#[test]
fn a_re_export_changes_with_its_default_name_and_its_type() -> TestResult {
    const CASES: [(&str, &str, &str, Option<&str>); 9] = [
        (
            "src/default.ts",
            "import { one } from './a';\nexport default one;\n",
            "import { two } from './b';\nexport default two;\n",
            Some("default"),
        ),
        (
            "src/default_of_default.ts",
            "import thing from './a';\nexport default thing;\n",
            "import thing from './b';\nexport default thing;\n",
            Some("default"),
        ),
        (
            "src/import_statement.ts",
            "import type { Thing } from './a';\nexport { Thing };\n",
            "import { Thing } from './a';\nexport { Thing };\n",
            Some("Thing"),
        ),
        (
            "src/import_name.ts",
            "import { type Thing } from './a';\nexport { Thing };\n",
            "import { Thing } from './a';\nexport { Thing };\n",
            Some("Thing"),
        ),
        (
            "src/import_namespace.ts",
            "import type * as things from './a';\nexport { things };\n",
            "import * as things from './a';\nexport { things };\n",
            Some("things"),
        ),
        (
            "src/export_statement.ts",
            "export type { Thing } from './a';\n",
            "export { Thing } from './a';\n",
            Some("Thing"),
        ),
        (
            "src/export_name.ts",
            "export { type Thing } from './a';\n",
            "export { Thing } from './a';\n",
            Some("Thing"),
        ),
        (
            "src/same.ts",
            "import type { Thing } from './a';\nexport { Thing };\n",
            "import { type Thing } from './a';\nexport { Thing };\n",
            None,
        ),
        (
            "src/everything.ts",
            "export * from './a';\n",
            "export type * from './a';\n",
            None,
        ),
    ];
    let mut base = vec![
        (
            "package.json",
            "{\"name\": \"beacon\", \"version\": \"1.0.0\"}\n",
        ),
        (
            "src/a.ts",
            "export class Thing {}\nexport function one() {}\nexport default function first() {}\n",
        ),
        (
            "src/b.ts",
            "export function two() {}\nexport default function second() {}\n",
        ),
    ];
    base.extend(CASES.map(|(file, before, ..)| (file, before)));
    let head = CASES.map(|(file, _, after, _)| (file, after));
    let fixture = Fixture::revisions(&base, &head, &[])?;
    let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
        .capture("rift_server=warn")
        .install()?;
    let answer = fixture.search(&json!({
        "change": {"from": {"revision": "baseline"}, "to": {"revision": "HEAD"}}
    }))?;
    drop(recorder);

    let mut expected = CASES
        .iter()
        .filter_map(|&(file, .., name)| Some(row(name?, "modified", Some(file), Some(file))))
        .collect::<Vec<_>>();
    expected.sort();
    assert_eq!(sorted_changes(&answer), expected);
    let records = drain.queued_records();
    let told = records
        .iter()
        .filter(|record| record.operation() == "change.reexports")
        .collect::<Vec<_>>();
    assert_eq!(told.len(), 1, "{records:?}");
    let fields: serde_json::Value = serde_json::from_str(told[0].fields())?;
    assert_eq!(fields["example"], "src/everything.ts");
    Ok(())
}

/// A `pub use` offers names as an export statement does: each name of a group is one, a
/// restricted visibility is part of what is written, and a private `use` offers none.
#[test]
fn a_name_that_a_rust_pub_use_offers_is_a_change() -> TestResult {
    const MODULES: &str = "mod shapes;
pub mod prelude {
    pub use crate::shapes::one;
    pub use crate::shapes::four;
}
";
    let before = format!("{MODULES}pub use shapes::{{one, three}};\nuse shapes::five;\n");
    let after = format!(
        "{}pub use shapes::{{one, two as second}};
pub(crate) use shapes::three;
use shapes::six;
pub use shapes::*;
pub fn own() {{}}
",
        MODULES.replace("    pub use crate::shapes::one;\n", "")
    );
    let shapes = ["one", "two", "three", "four", "five", "six"]
        .map(|name| format!("pub fn {name}() {{}}\n"))
        .concat();
    let base = [
        (
            "Cargo.toml",
            "[package]\nname = \"beacon\"\nversion = \"1.0.0\"\n",
        ),
        ("src/shapes.rs", shapes.as_str()),
        ("src/lib.rs", before.as_str()),
    ];
    let fixture = Fixture::revisions(&base, &[("src/lib.rs", &after)], &[])?;
    let library = Some("src/lib.rs");

    for to in [json!({"revision": "HEAD"}), json!({})] {
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("rift_server=warn")
            .install()?;
        let answer = fixture.search(&json!({
            "change": {"from": {"revision": "baseline"}, "to": to}
        }))?;
        drop(recorder);

        assert_eq!(
            sorted_changes(&answer),
            [
                row("one", "removed", library, None),
                row("own", "added", None, library),
                row("prelude", "modified", library, library),
                row("second", "added", None, library),
                row("three", "modified", library, library),
            ],
            "{to}: the name leaves the inline module alone"
        );
        let records = drain.queued_records();
        let told = |operation: &str| {
            let records = records.iter();
            records
                .filter(|record| record.operation() == operation)
                .count()
        };
        assert_eq!(told("change.reexports"), 1, "{to}");
        assert_eq!(
            told("change.compare"),
            0,
            "{to}: every declaration is known"
        );
    }
    Ok(())
}

/// Rust offers one name twice, a type of one module and a function of another. Each is compared
/// with the one that is written alike, whatever their order is.
#[test]
fn a_name_of_two_modules_is_paired_by_what_is_written() -> TestResult {
    const MODULES: &str = "mod others;\nmod types;\nmod values;\n";
    let library = Some("src/lib.rs");
    let before = format!("{MODULES}pub use types::Thing;\npub use values::Thing;\n");
    let base = [
        (
            "Cargo.toml",
            "[package]\nname = \"beacon\"\nversion = \"1.0.0\"\n",
        ),
        ("src/others.rs", "pub struct Thing {}\n"),
        ("src/types.rs", "pub struct Thing {}\n"),
        ("src/values.rs", "pub fn Thing() {}\n"),
        ("src/lib.rs", before.as_str()),
    ];
    for (uses, kind) in [
        ("pub use values::Thing;\npub use types::Thing;\n", None),
        ("pub use values::Thing;\n", Some(("removed", None))),
        (
            "pub use values::Thing;\npub use others::Thing;\n",
            Some(("modified", library)),
        ),
    ] {
        let after = format!("{MODULES}{uses}");
        let fixture = Fixture::revisions(&base, &[("src/lib.rs", &after)], &[])?;
        let answer = fixture.search(&json!({
            "change": {"from": {"revision": "baseline"}, "to": {"revision": "HEAD"}}
        }))?;
        let expected = kind.map(|(kind, head)| row("Thing", kind, library, head));
        assert_eq!(
            sorted_changes(&answer),
            expected.into_iter().collect::<Vec<_>>(),
            "{uses}"
        );
        let wire = serde_json::to_value(&answer)?;
        for hit in wire["results"].as_array().ok_or("hits")? {
            assert_eq!(hit["change"]["before"]["line"], 4, "the type: {hit}");
        }
    }
    Ok(())
}

#[test]
fn each_worktree_profile_keeps_a_reusable_source_selection() -> TestResult {
    let root = contribution_fixture()?;
    write_all(
        root.path(),
        &[
            ("rift.toml", "[profiles.docs]\nroot = 'docs'\n"),
            (
                "docs/Cargo.toml",
                "[package]\nname='beacon'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
            ),
            ("docs/lib.rs", "pub fn beacon() -> u8 { 2 }\n"),
        ],
    )?;
    commit_all(root.path(), "capture profile");
    let linked = tempfile::tempdir()?;
    let checkout = linked.path().join("checkout");
    git(
        root.path(),
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "second",
            checkout.to_str().ok_or("worktree path")?,
        ],
    );
    let checkout = checkout.canonicalize()?;
    fs::write(
        checkout.join("docs/lib.rs"),
        "pub fn beacon() -> u8 { 3 }\n",
    )?;
    let current = published(root.path())?;
    let from = LocalState {
        revision: Some("HEAD".into()),
        profile: Some("docs".into()),
        ..Default::default()
    };
    let to = LocalState {
        worktree: Some(checkout.to_str().ok_or("checkout")?.into()),
        profile: Some("docs".into()),
        ..Default::default()
    };
    let answer = local_change(
        root.path(),
        &ChangeSelection {
            from,
            to: to.clone(),
            ..Default::default()
        },
        &current,
        current.workspace_limits(),
    )?;

    assert_eq!(answer.changes.len(), 1);
    let changed = &answer.changes[0];
    assert_eq!(changed.kind, ChangeKind::Modified);
    let before = &changed.before.as_ref().ok_or("before identity")?.source;
    let after = &changed.after.as_ref().ok_or("after identity")?.source;
    assert_eq!(before.selector("profile"), Some("docs"));
    assert_eq!(after.selector("profile"), Some("docs"));
    assert_eq!(after.selector("worktree"), checkout.to_str());
    let selected = LocalState {
        worktree: after.selector("worktree").map(str::to_owned),
        ..to
    };
    let side = selected_side(root.path(), &selected, &current, current.workspace_limits())?;
    assert_eq!(side.index.index().root(), checkout.join("docs"));
    assert_eq!(
        side.index
            .index()
            .file(&ProjectPath::new("lib.rs")?)
            .ok_or("selected file")?
            .source(),
        "pub fn beacon() -> u8 { 3 }\n"
    );
    Ok(())
}

#[test]
fn unavailable_side_selectors_name_the_unavailable_source() -> TestResult {
    let root = contribution_fixture()?;
    let current = published(root.path())?;
    let outside = tempfile::tempdir()?;
    for selection in [
        LocalState {
            project: Some("missing".into()),
            ..Default::default()
        },
        LocalState {
            profile: Some("missing".into()),
            ..Default::default()
        },
        LocalState {
            worktree: Some(outside.path().to_str().ok_or("outside path")?.into()),
            ..Default::default()
        },
        LocalState {
            worktree: Some("missing/worktree".into()),
            ..Default::default()
        },
    ] {
        let error = selected_side(
            root.path(),
            &selection,
            &current,
            current.workspace_limits(),
        )
        .err()
        .ok_or("unavailable selection must refuse")?;
        assert_eq!(error.slug(), errors::server::read_source_unavailable::SLUG);
        assert!(
            error
                .context()
                .any(|(key, value)| key == "path" && !value.is_empty())
        );
    }
    Ok(())
}

fn selected_side<'a>(
    root: &Path,
    selector: &LocalState,
    current: &'a ReadService,
    limits: WorkspaceIndexLimits,
) -> Result<Side<'a>, RiftError> {
    let (root, settings) = crate::local_source_root(root, selector)?;
    let selected = SelectedSide::configured(
        root,
        &settings,
        selector,
        current.into(),
        limits,
        None,
        &|| false,
    )?;
    let paths = selected.identities.keys().cloned().collect();
    selected.read(current.into(), limits, &paths, false, &|| false)
}

#[test]
fn a_conflicted_cached_path_leaves_other_path_additions_complete() -> TestResult {
    let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
    let root = contribution_fixture()?;
    git(root.path(), &["checkout", "-b", "other"]);
    fs::write(root.path().join("lib.rs"), "pub fn beacon() -> u8 { 2 }\n")?;
    commit_all(root.path(), "edit other");
    git(root.path(), &["checkout", "main"]);
    fs::write(root.path().join("lib.rs"), "pub fn beacon() -> u8 { 3 }\n")?;
    commit_all(root.path(), "edit main");
    merge_conflict(root.path(), "other");
    fs::write(root.path().join("new.rs"), "pub fn introduced() {}\n")?;
    git(root.path(), &["add", "new.rs"]);
    let current = published(root.path())?;
    let answer = local_change(
        root.path(),
        &ChangeSelection {
            from: LocalState {
                revision: Some("HEAD".into()),
                ..Default::default()
            },
            to: LocalState {
                cached: true,
                ..Default::default()
            },
            ..Default::default()
        },
        &current,
        current.workspace_limits(),
    )?;
    assert_operator_warning(&mut drain, "change.compare");
    assert!(answer.changes.iter().any(|change| change.kind == ChangeKind::Added && change.after.as_ref().is_some_and(|identity| matches!(identity.source.target(), rift_protocol::identity::SourceTarget::Path(path) if path == "new.rs"))));

    Ok(())
}

fn assert_operator_warning(drain: &mut rift_tracing::LogDrain, operation: &str) {
    let records = drain.queued_records();
    assert!(
        records
            .iter()
            .any(|record| record.operation() == operation && record.level() == "warn"),
        "{records:?}"
    );
}

/// Paging established additions keeps uncertain removals out of every page.
#[test]
fn uncertain_changes_do_not_consume_a_result_page() -> TestResult {
    let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
    let fixture = Fixture::revisions(
        &[("a.rs", "pub fn before() {}\n")],
        &[
            ("a.rs", "\0unparsed"),
            ("z.rs", "pub fn added() {}\n"),
            ("zz.rs", "pub fn another() {}\n"),
        ],
        &[],
    )?;
    let limits = WorkspaceIndexLimits::new(64, 1_000_000, 262_144, 8)?;
    let current = published(fixture.directory.path())?;
    let answer = local_change(
        fixture.directory.path(),
        &ChangeSelection {
            max_results: Some(1),
            // The first page holds the entry of `a.rs` itself.
            page: 2,
            from: LocalState {
                revision: Some("baseline".into()),
                ..Default::default()
            },
            to: LocalState {
                revision: Some("HEAD".into()),
                ..Default::default()
            },
        },
        &current,
        limits,
    )?;
    assert_eq!(answer.changes.len(), 1);
    assert_eq!(answer.changes[0].kind, ChangeKind::Added);
    assert_eq!(
        changed_path(&serde_json::to_value(&answer.changes[0].after)?),
        Some("z.rs".to_owned())
    );
    assert_eq!(answer.pagination.total, 3);
    assert_eq!(answer.pagination.pages, 3);
    assert_operator_warning(&mut drain, "change.compare");
    Ok(())
}

/// Warnings from unchanged source paths do not accompany a selected comparison.
#[test]
fn change_ignores_warnings_from_unchanged_unrelated_files() -> TestResult {
    let fixture = Fixture::baseline(&[
        ("lib.rs", "pub fn before() {}\n"),
        ("unrelated.rs", "\0binary"),
    ])?;
    fs::write(
        fixture.directory.path().join("lib.rs"),
        "pub fn before() { let grown = 1; }\n",
    )?;
    let answer = fixture.search(&json!({"change":{"from":{"revision":"baseline"},"to":{}}}))?;
    assert_eq!(answer.results.len(), 1);
    assert!(answer.warnings.is_empty(), "{answer:?}");
    Ok(())
}

/// Emitted identities replay committed, staged and saved bytes under their own context.
#[test]
fn change_identities_round_trip_project_worktree_profile_and_git_states() -> TestResult {
    let root = contribution_fixture()?;
    let project = contribution_fixture()?;
    fs::write(
        root.path().join("rift.toml"),
        format!("[projects]\nother = '{}'\n", project.path().display()),
    )?;
    write_all(
        project.path(),
        &[
            ("rift.toml", "[profiles.docs]\nroot = 'docs'\n"),
            (
                "docs/Cargo.toml",
                "[package]\nname='beacon'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
            ),
            ("docs/lib.rs", "pub fn beacon() -> u8 { 1 }\n"),
        ],
    )?;
    commit_all(project.path(), "capture profile");
    let linked = tempfile::tempdir()?;
    let checkout = linked.path().join("checkout");
    git(
        project.path(),
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "other",
            checkout.to_str().ok_or("worktree")?,
        ],
    );
    let checkout = checkout.canonicalize()?;
    fs::write(
        checkout.join("docs/lib.rs"),
        "pub fn beacon() -> u8 { 2 }\n",
    )?;
    git(&checkout, &["add", "docs/lib.rs"]);
    fs::write(
        checkout.join("docs/lib.rs"),
        "pub fn beacon() -> u8 { 3 }\n",
    )?;
    let committed = LocalState {
        project: Some("other".into()),
        profile: Some("docs".into()),
        revision: Some("HEAD".into()),
        ..Default::default()
    };
    let cached = LocalState {
        project: Some("other".into()),
        profile: Some("docs".into()),
        worktree: Some(checkout.to_str().ok_or("worktree")?.into()),
        cached: true,
        ..Default::default()
    };
    let saved = LocalState {
        cached: false,
        ..cached.clone()
    };
    let current = published(root.path())?;
    for (from, to, before, after) in [
        (
            committed,
            cached.clone(),
            "pub fn beacon() -> u8 { 1 }",
            "pub fn beacon() -> u8 { 2 }",
        ),
        (
            cached,
            saved,
            "pub fn beacon() -> u8 { 2 }",
            "pub fn beacon() -> u8 { 3 }",
        ),
    ] {
        let answer = local_change(
            root.path(),
            &ChangeSelection {
                from,
                to,
                ..Default::default()
            },
            &current,
            current.workspace_limits(),
        )?;
        let change = answer.changes.iter().find(|change| change.after.as_ref().is_some_and(|identity| matches!(identity.source.target(), rift_protocol::identity::SourceTarget::Path(path) if path == "lib.rs"))).ok_or("changed declaration")?;
        assert_eq!(change.kind, ChangeKind::Modified);
        for (identity, expected) in [
            (change.before.as_ref().ok_or("before")?, before),
            (change.after.as_ref().ok_or("after")?, after),
        ] {
            assert_replayed_change_source(&current, identity, expected)?;
        }
    }
    Ok(())
}

fn assert_replayed_change_source(
    current: &ReadService,
    identity: &ChangeIdentity,
    expected: &str,
) -> TestResult {
    use rift_protocol::source_bytes::{ReadSourceParams, ReadSourceResult, SourceContent};
    let policy = current.source_policy().ok_or("source policy")?;
    let cache = current.workspace_index().content_cache();
    let ReadSourceResult::Read(read) = current.read_source(
        &ReadSourceParams::bytes(identity.source.clone()),
        policy,
        cache,
    )?
    else {
        return Err("readable change source".into());
    };
    let [SourceContent::Text { uri, text, .. }] = read.contents.as_slice() else {
        return Err("one source text".into());
    };
    assert_eq!(text, expected);
    assert_eq!(uri, &identity.source);
    let ReadSourceResult::Read(replayed) =
        current.read_source(&ReadSourceParams::bytes(uri.clone()), policy, cache)?
    else {
        return Err("replayed change source".into());
    };
    assert_eq!(replayed.contents, read.contents);
    Ok(())
}

#[test]
fn deleted_module_declarations_rebind_unchanged_sources_on_both_committed_sides() -> TestResult {
    let fixture = Fixture::revisions(
        &[
            (
                "Cargo.toml",
                "[package]\nname='routes'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
            ),
            ("lib.rs", "pub mod foo;\n"),
            ("foo.rs", "pub fn beacon() {}\n"),
        ],
        &[("lib.rs", "pub fn other() {}\n")],
        &[],
    )?;
    let current = published(fixture.directory.path())?;
    let answer = local_change(
        fixture.directory.path(),
        &ChangeSelection {
            from: LocalState {
                revision: Some("baseline".into()),
                ..Default::default()
            },
            to: LocalState {
                revision: Some("HEAD".into()),
                ..Default::default()
            },
            ..Default::default()
        },
        &current,
        current.workspace_limits(),
    )?;
    let row = answer.changes.iter().find(|row| row.before.as_ref().is_some_and(|identity| {
        matches!(identity.source.target(), rift_protocol::identity::SourceTarget::Path(path) if path == "foo.rs")
    })).ok_or("unchanged module contribution must be compared")?;
    assert_eq!(row.kind, ChangeKind::Modified);
    assert!(row.before.as_ref().ok_or("before")?.fqdn.is_some());
    assert!(row.after.as_ref().ok_or("after")?.fqdn.is_none());
    Ok(())
}

#[test]
fn changed_package_metadata_rebinds_unchanged_committed_typescript() -> TestResult {
    let fixture = Fixture::revisions(
        &[
            (
                "package.json",
                r#"{"name":"before","version":"1.0.0","types":"index.ts"}"#,
            ),
            ("index.ts", "export function beacon() {}\n"),
        ],
        &[(
            "package.json",
            r#"{"name":"after","version":"1.0.0","types":"index.ts"}"#,
        )],
        &[],
    )?;
    let current = published(fixture.directory.path())?;
    let answer = local_change(
        fixture.directory.path(),
        &ChangeSelection {
            from: LocalState {
                revision: Some("baseline".into()),
                ..Default::default()
            },
            to: LocalState {
                revision: Some("HEAD".into()),
                ..Default::default()
            },
            ..Default::default()
        },
        &current,
        current.workspace_limits(),
    )?;
    let row = answer.changes.iter().find(|row| row.after.as_ref().is_some_and(|identity| {
        matches!(identity.source.target(), rift_protocol::identity::SourceTarget::Path(path) if path == "index.ts")
    })).ok_or("package metadata must rebind the unchanged entry")?;
    assert_eq!(row.kind, ChangeKind::Modified);
    assert_ne!(
        row.before.as_ref().ok_or("before")?.fqdn,
        row.after.as_ref().ok_or("after")?.fqdn
    );
    Ok(())
}

/// The kind of one change, and the public names of its declaration before and after.
type NamedChange = (ChangeKind, Option<String>, Option<String>);
/// The path and the text of each file of a tree.
type TreeFiles<'text> = &'text [(&'text str, &'text str)];

/// The changes from the last commit to the saved files of `root` that name the source at
/// `path`.
fn uncommitted(root: &Path, path: &str) -> TestResult<Vec<NamedChange>> {
    named_changes(root, json!({"from": {"revision": "HEAD"}, "to": {}}), path)
}

/// The changes between the two states of `selection` that name the source at `path`.
fn named_changes(root: &Path, selection: Value, path: &str) -> TestResult<Vec<NamedChange>> {
    let current = published(root)?;
    let selection = serde_json::from_value(selection)?;
    let answer = local_change(root, &selection, &current, current.workspace_limits())?;
    let names = |side: Option<&ChangeIdentity>| {
        let side = side?;
        let source = serde_json::to_value(side).ok()?;
        let name = side.fqdn.as_ref().map(ToString::to_string);
        (changed_path(&source).as_deref() == Some(path)).then_some(name)
    };
    let mut rows = Vec::new();
    for change in &answer.changes {
        let (before, after) = (names(change.before.as_ref()), names(change.after.as_ref()));
        if before.is_some() || after.is_some() {
            rows.push((change.kind, before.flatten(), after.flatten()));
        }
    }
    Ok(rows)
}

const PYTHON_PROJECT: &str = "[project]\nname = 'beacon'\nversion = '0.1.0'\n";
/// Installs `lib/a.py` and `lib/b.py` as the modules `a` and `b`, while no `setup.py` stands
/// beside the manifest.
const PYTHON_MODULES: &str = "[build-system]\nrequires = ['setuptools==80.9.0']\n\
    build-backend = 'setuptools.build_meta'\n\
    [tool.setuptools]\npy-modules = ['a', 'b']\npackage-dir = { '' = 'lib' }\n";
const PYTHON_SOURCE: &str = "def one():\n    return 1\n\n\ndef two():\n    return 2\n";

/// The files above a Python source that name its module are read at the commit as well, so an
/// edit taken back leaves nothing.
#[test]
fn a_python_edit_taken_back_leaves_no_change_wherever_the_project_lies() -> TestResult {
    const FRESH: &str = "\n\ndef fresh():\n    return 3\n";
    let trees: [(TreeFiles<'_>, &str); 5] = [
        (
            &[
                ("part/pyproject.toml", PYTHON_PROJECT),
                ("part/a.py", PYTHON_SOURCE),
            ],
            "part/a.py",
        ),
        (
            &[("pyproject.toml", PYTHON_PROJECT), ("a.py", PYTHON_SOURCE)],
            "a.py",
        ),
        (
            &[
                ("pyproject.toml", PYTHON_PROJECT),
                ("src/a.py", PYTHON_SOURCE),
            ],
            "src/a.py",
        ),
        (
            &[
                ("part/pyproject.toml", PYTHON_MODULES),
                ("part/lib/a.py", PYTHON_SOURCE),
                ("part/lib/b.py", PYTHON_SOURCE),
            ],
            "part/lib/a.py",
        ),
        (
            &[
                (
                    "pyproject.toml",
                    "[build-system]\nrequires = ['pdm-backend']\n\
                     build-backend = 'pdm.backend'\n[tool.pdm.build]\npackage-dir = 'lib'\n",
                ),
                ("lib/beacon/__init__.py", ""),
                ("lib/beacon/a.py", PYTHON_SOURCE),
            ],
            "lib/beacon/a.py",
        ),
    ];
    for (tree, path) in trees {
        let fixture = Fixture::baseline(tree)?;
        let root = fixture.directory.path();
        let written = fs::read_to_string(root.join(path))?;
        fs::write(root.join(path), format!("{written}{FRESH}"))?;
        let edited = uncommitted(root, path)?;
        let added = edited
            .iter()
            .filter(|(kind, ..)| *kind == ChangeKind::Added)
            .map(|(.., after)| {
                after
                    .as_deref()
                    .is_some_and(|name| name.ends_with("#fresh"))
            })
            .collect::<Vec<_>>();
        assert_eq!(added, [true], "{path}: {edited:?}");
        assert!(
            edited
                .iter()
                .all(|(_, before, after)| before.is_none() || before == after),
            "{path}: {edited:?}"
        );
        fs::write(root.join(path), &written)?;
        let left = uncommitted(root, path)?;
        assert!(left.is_empty(), "{path}: {left:?}");
    }
    Ok(())
}

/// A package with one Angular component and the template it names.
const COMPONENT_TREE: TreeFiles<'static> = &[
    (
        "package.json",
        "{\"name\": \"beacon\", \"version\": \"1.0.0\"}\n",
    ),
    (
        "src/page.ts",
        "import { Component } from '@angular/core';\n\
         @Component({ selector: 'app-page', templateUrl: './page.html' })\n\
         export class Page {\n  title = 'page';\n}\n",
    ),
    ("src/page.html", "<h1 (click)=\"size()\">{{ title }}</h1>\n"),
];

/// Both sides read a template under the component that names it, which the edit left alone. An
/// Angular template declares nothing, so neither its edit nor its removal changes a
/// declaration.
#[test]
fn an_edited_template_is_compared_under_its_unchanged_component() -> TestResult {
    let fixture = Fixture::baseline(COMPONENT_TREE)?;
    let root = fixture.directory.path();
    let template = root.join("src/page.html");
    let changes = |from: &str, to: Value| -> TestResult<_> {
        let current = published(root)?;
        let selection = serde_json::from_value(json!({"from": {"revision": from}, "to": to}))?;
        Ok(local_change(root, &selection, &current, current.workspace_limits())?.changes)
    };
    fs::write(&template, "<h2>{{ title }}</h2>\n")?;
    let edited = changes("HEAD", json!({}))?;
    assert!(edited.is_empty(), "saved: {edited:?}");
    commit_all(root, "head");
    let committed = changes("baseline", json!({"revision": "HEAD"}))?;
    assert!(committed.is_empty(), "committed: {committed:?}");
    fs::remove_file(&template)?;
    let removed = changes("HEAD", json!({}))?;
    assert!(removed.is_empty(), "removed: {removed:?}");
    Ok(())
}

/// The component no edit touched is read for its template alone. The entry file that names it
/// for the package is not read with it, and still no declaration of it is listed.
#[test]
fn an_unchanged_component_is_not_compared_with_its_edited_template() -> TestResult {
    let [_, component, template] = COMPONENT_TREE else {
        return Err("a package file, a component and its template".into());
    };
    let fixture = Fixture::baseline(&[
        (
            "package.json",
            "{\"name\": \"beacon\", \"version\": \"1.0.0\", \"exports\": \"./src/index.ts\"}\n",
        ),
        ("src/index.ts", "export { Page } from './page';\n"),
        *component,
        *template,
    ])?;
    let root = fixture.directory.path();
    fs::write(root.join("src/page.html"), "<h2>{{ title }}</h2>\n")?;
    let current = published(root)?;
    let selection = serde_json::from_value(json!({"from": {"revision": "HEAD"}, "to": {}}))?;
    let answer = local_change(root, &selection, &current, current.workspace_limits())?;
    assert!(answer.changes.is_empty(), "{answer:?}");
    Ok(())
}

/// The committed side holds the template an edited component names, so what the edit adds to
/// the component is known to be new.
#[test]
fn an_edited_component_names_the_declarations_it_gained() -> TestResult {
    let fixture = Fixture::baseline(COMPONENT_TREE)?;
    let root = fixture.directory.path();
    let component = root.join("src/page.ts");
    let written = fs::read_to_string(&component)?;
    fs::write(
        &component,
        format!("{written}export function fresh(): number {{\n  return 3;\n}}\n"),
    )?;
    let edited = uncommitted(root, "src/page.ts")?;
    let [(ChangeKind::Added, None, Some(name))] = edited.as_slice() else {
        return Err(format!("one added function: {edited:?}").into());
    };
    assert!(name.ends_with("#fresh"), "{name}");
    Ok(())
}

/// A component can name a file that `[source]` excludes. Nothing of that file is compared,
/// though the component is.
#[test]
fn a_template_the_source_policy_excludes_is_not_compared_with_its_component() -> TestResult {
    let component = |title: &str| {
        format!(
            "import {{ Component }} from '@angular/core';\n\
             @Component({{ selector: 'app-page', templateUrl: '../markup/page.html' }})\n\
             export class Page {{\n  title = '{title}';\n}}\n"
        )
    };
    let (before, after) = (component("page"), component("sheet"));
    let fixture = Fixture::revisions(
        &[
            ("rift.toml", "[source]\nexclude = ['markup/**']\n"),
            ("pages/package.json", "{\"name\": \"pages\"}\n"),
            ("pages/page.ts", before.as_str()),
            ("markup/package.json", "{\"name\": \"markup\"}\n"),
            ("markup/page.html", "<h1 id=\"top\">one</h1>\n"),
        ],
        &[
            ("pages/page.ts", after.as_str()),
            ("markup/page.html", "<h1 id=\"top\">two</h1>\n"),
        ],
        &[],
    )?;
    let root = fixture.directory.path();
    let current = published(root)?;
    let selection = serde_json::from_value(
        json!({"from": {"revision": "baseline"}, "to": {"revision": "HEAD"}}),
    )?;
    let answer = local_change(root, &selection, &current, current.workspace_limits())?;
    let wire = serde_json::to_value(&answer)?.to_string();
    assert!(wire.contains("pages/page.ts"), "{wire}");
    assert!(!wire.contains("markup/"), "{wire}");
    Ok(())
}

/// A template only known at run time leaves no declaration of its component out, so the
/// comparison still tells which ones are new and which are gone.
#[test]
fn a_component_with_an_unknown_template_names_its_changed_declarations() -> TestResult {
    const COMPONENT: &str = "import { Component } from '@angular/core';\n\
         @Component({ selector: 'app-page', template: selected })\n\
         export class Page {\n  title = 'page';\n}\n";
    let old = format!("{COMPONENT}export function old(): number {{\n  return 1;\n}}\n");
    let fixture = Fixture::baseline(&[("package.json", "{}\n"), ("src/page.ts", old.as_str())])?;
    let root = fixture.directory.path();
    fs::write(
        root.join("src/page.ts"),
        format!("{COMPONENT}export function fresh(): string {{\n  return 'new';\n}}\n"),
    )?;
    let mut kinds = uncommitted(root, "src/page.ts")?
        .into_iter()
        .map(|(kind, ..)| kind)
        .collect::<Vec<_>>();
    kinds.sort_by_key(|kind| *kind != ChangeKind::Removed);
    assert_eq!(kinds, [ChangeKind::Removed, ChangeKind::Added]);
    Ok(())
}

/// A template no component names is ordinary markup, whose elements and attributes are
/// declarations: they come with the edit of the component that named it.
#[test]
fn a_template_its_component_lets_go_declares_its_markup() -> TestResult {
    let fixture = Fixture::baseline(COMPONENT_TREE)?;
    let root = fixture.directory.path();
    fs::write(root.join("src/page.ts"), "export class Page {}\n")?;
    let kinds = uncommitted(root, "src/page.html")?
        .into_iter()
        .map(|(kind, ..)| kind)
        .collect::<Vec<_>>();
    assert_eq!(kinds, [ChangeKind::Added, ChangeKind::Added]);
    Ok(())
}

/// The committed side names an implementation by its type, whose file no edit touched, as the
/// index of the saved files does.
#[test]
fn an_edited_implementation_is_named_by_its_type_in_an_unchanged_file() -> TestResult {
    const HELD: &str = "rift://symbol/rust/beacon/shape#Held";
    const METHOD: &str = "    pub fn held(&self) -> u32 {\n        self.side\n    }\n";
    const FRESH: &str = "    pub fn fresh(&self) -> u32 {\n        3\n    }\n";
    for (library, written) in [
        ("pub mod held;\npub mod shape;\n", "impl crate::shape::Held"),
        (
            "pub mod held;\npub mod shape;\n",
            "use crate::shape::Held;\nimpl Held",
        ),
        (
            "pub mod held;\npub mod shape;\npub use shape::Held;\n",
            "impl crate::Held",
        ),
    ] {
        let source = format!("{written} {{\n{METHOD}}}\n");
        let fixture = Fixture::baseline(&[
            (
                "Cargo.toml",
                "[package]\nname = \"beacon\"\nversion = \"1.0.0\"\nedition = \"2021\"\n",
            ),
            ("src/lib.rs", library),
            ("src/shape.rs", "pub struct Held {\n    pub side: u32,\n}\n"),
            ("src/held.rs", source.as_str()),
        ])?;
        let root = fixture.directory.path();
        let named = |member: &str| Some(format!("{HELD}{member}"));
        fs::write(
            root.join("src/held.rs"),
            format!("{written} {{\n{METHOD}{FRESH}}}\n"),
        )?;
        let mut edited = uncommitted(root, "src/held.rs")?;
        edited.sort_by(|left, right| left.2.cmp(&right.2));
        assert_eq!(
            edited,
            [
                (ChangeKind::Modified, named(""), named("")),
                (ChangeKind::Added, None, named("/fresh")),
            ],
            "{written}"
        );
        fs::write(root.join("src/held.rs"), "")?;
        let mut removed = uncommitted(root, "src/held.rs")?;
        removed.sort_by(|left, right| left.1.cmp(&right.1));
        assert_eq!(
            removed,
            [
                (ChangeKind::Removed, named(""), None),
                (ChangeKind::Removed, named("/held"), None),
            ],
            "{written}"
        );
    }
    Ok(())
}

/// The module files below an edited one are compared with it. The committed side names their
/// implementations by a type that no edit touched either, so none of them is a change.
#[test]
fn an_implementation_below_an_edited_module_is_no_change() -> TestResult {
    let fixture = Fixture::baseline(&[
        (
            "Cargo.toml",
            "[package]\nname = \"beacon\"\nversion = \"1.0.0\"\nedition = \"2021\"\n",
        ),
        ("src/lib.rs", "pub mod outer;\npub mod shape;\n"),
        ("src/shape.rs", "pub struct Held {\n    pub side: u32,\n}\n"),
        ("src/outer.rs", "pub mod held;\n"),
        (
            "src/outer/held.rs",
            "impl crate::shape::Held {\n    pub fn held(&self) -> u32 {\n        self.side\n    }\n}\n",
        ),
    ])?;
    let root = fixture.directory.path();
    fs::write(
        root.join("src/outer.rs"),
        "pub mod held;\npub fn fresh() {}\n",
    )?;
    let below = uncommitted(root, "src/outer/held.rs")?;
    assert!(below.is_empty(), "{below:?}");
    let edited = uncommitted(root, "src/outer.rs")?;
    let [(ChangeKind::Added, None, Some(name))] = edited.as_slice() else {
        return Err(format!("one added function: {edited:?}").into());
    };
    assert_eq!(name, "rift://symbol/rust/beacon/outer#fresh");
    Ok(())
}

/// The layouts of a package whose edited module lies below a crate root that is no library:
/// the manifest beside the package, the files no edit touches, the edited module, and the
/// module path an index of the whole tree gives it.
const TARGET_MODULES: [(&str, TreeFiles<'static>, &str, Option<&str>); 9] = [
    (
        "",
        &[("src/main.rs", "mod step;\nfn main() {}\n")],
        "src/step.rs",
        Some("beacon/step"),
    ),
    (
        "",
        &[
            ("src/lib.rs", "pub fn library() {}\n"),
            ("src/main.rs", "mod step;\nfn main() {}\n"),
        ],
        "src/step.rs",
        Some("beacon/step"),
    ),
    (
        "",
        &[("src/bin/other.rs", "mod step;\nfn main() {}\n")],
        "src/bin/step/mod.rs",
        Some("other/step"),
    ),
    (
        "",
        &[("src/bin/other/main.rs", "mod step;\nfn main() {}\n")],
        "src/bin/other/step.rs",
        Some("other/step"),
    ),
    (
        "[[bin]]\nname = \"tool\"\npath = \"tools/run.rs\"\n",
        &[("tools/run.rs", "mod step;\nfn main() {}\n")],
        "tools/step.rs",
        Some("tool/step"),
    ),
    (
        "",
        &[("tests/it.rs", "mod common;\n")],
        "tests/common/mod.rs",
        Some("it/common"),
    ),
    // Each of the two tests has an address of its own for the module, so a change names none.
    (
        "",
        &[
            ("tests/it.rs", "mod common;\n"),
            ("tests/other.rs", "mod common;\n"),
        ],
        "tests/common/mod.rs",
        None,
    ),
    // Cargo builds the module as a test of its own as well.
    (
        "",
        &[("tests/it.rs", "mod helper;\n")],
        "tests/helper.rs",
        None,
    ),
    // The modules of such a module lie in the folder named after it, where no root looks.
    (
        "",
        &[
            ("tests/it.rs", "mod helper;\n"),
            ("tests/helper.rs", "mod x;\n"),
            ("tests/helper/x.rs", "mod y;\n"),
        ],
        "tests/helper/x/y.rs",
        Some("it/helper/x/y"),
    ),
];

/// Both sides of a comparison, and the history, name a module by the crate roots that hold
/// it, as an index of the whole tree does, though no edit touched those roots.
#[test]
fn an_edited_module_is_named_by_the_unchanged_roots_of_its_targets() -> TestResult {
    const PACKAGE: &str = "[package]\nname = \"beacon\"\nversion = \"1.0.0\"\nedition = \"2021\"\n";
    const BEFORE: &str = "pub fn one() -> u8 {\n    1\n}\n\npub fn two() -> u8 {\n    2\n}\n\n\
        pub struct Held;\n\nimpl Held {\n    pub fn size(&self) -> u8 {\n        4\n    }\n}\n";
    let after = BEFORE.replace("    2\n", "    22\n");
    for (targets, roots, path, module) in TARGET_MODULES {
        let manifest = format!("{PACKAGE}{targets}");
        let mut files = vec![("Cargo.toml", manifest.as_str()), (path, BEFORE)];
        files.extend(roots);
        let fixture = Fixture::baseline(&files)?;
        let root = fixture.directory.path();
        let name = module.map(|module| format!("rift://symbol/rust/{module}#two"));
        let expected = [(ChangeKind::Modified, name.clone(), name.clone())];
        fs::write(root.join(path), &after)?;
        assert_eq!(uncommitted(root, path)?, expected, "{roots:?}: saved");
        commit_all(root, "head");
        let revisions = json!({"from": {"revision": "baseline"}, "to": {"revision": "HEAD"}});
        let committed = named_changes(root, revisions, path)?;
        assert_eq!(committed, expected, "{roots:?}: committed");
        let recorded = recorded_names(&fixture)?;
        assert_eq!(recorded, [(name.clone(), name)], "{roots:?}: recorded");
    }
    Ok(())
}

/// The addresses before and after each change the history records from `baseline` to `HEAD`.
fn recorded_names(fixture: &Fixture) -> TestResult<Vec<(Option<String>, Option<String>)>> {
    let root = fixture.directory.path();
    let repository = Repository::open(root)?;
    let before = repository.resolve("baseline")?;
    let after = repository.resolve("HEAD")?;
    // As the history task lists them: the commit can hold the state folder of an earlier read.
    let visible = rift_index::RevisionPaths::build(root, &SourceVisibility::default())?;
    let blobs = repository.changed_blobs(Some(&before), &after, &|path| visible.includes(path))?;
    let (records, ..) = committed_changes(
        root,
        (Some(&before), &after, blobs.blobs()),
        fixture.limits,
        (
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
            &LanguageFileSelections::default(),
        ),
        &rift_index::WorkspaceContentCache::default(),
        &|_, _| Ok(()),
        &|| false,
    )?;
    let name = |side: &Option<SymbolAddress>| side.as_ref().map(ToString::to_string);
    Ok(records
        .iter()
        .map(|record| (name(&record.before), name(&record.after)))
        .collect())
}

/// Each side names a module by the project files it holds itself: an edited manifest, and a
/// `setup.py` that only the saved files have.
#[test]
fn each_side_of_a_change_names_a_module_by_its_own_project_files() -> TestResult {
    let tree = [
        ("pyproject.toml", PYTHON_MODULES),
        ("lib/a.py", PYTHON_SOURCE),
        ("lib/b.py", PYTHON_SOURCE),
    ];
    let edits: [(&str, &str, bool); 3] = [
        ("pyproject.toml", PYTHON_PROJECT, true),
        (
            "setup.py",
            "from setuptools import setup\n\nsetup()\n",
            true,
        ),
        (
            "pyproject.toml",
            &format!("# A comment.\n{PYTHON_MODULES}"),
            false,
        ),
    ];
    for (edited, text, is_renamed) in edits {
        let fixture = Fixture::baseline(&tree)?;
        let root = fixture.directory.path();
        fs::write(root.join(edited), text)?;
        // The same text at another time, so the comparison reads the file.
        fs::write(root.join("lib/a.py"), PYTHON_SOURCE)?;
        let changes = uncommitted(root, "lib/a.py")?;
        assert_eq!(!changes.is_empty(), is_renamed, "{edited}: {changes:?}");
        let is_module = |side: Option<&str>, module: &str, name: &str| {
            side.is_some_and(|side| side.ends_with(&format!("/{module}#{name}")))
        };
        for name in ["one", "two"] {
            let renamed = changes.iter().any(|(kind, before, after)| {
                *kind == ChangeKind::Modified
                    && is_module(before.as_deref(), "a", name)
                    && !is_module(before.as_deref(), "lib/a", name)
                    && is_module(after.as_deref(), "lib/a", name)
            });
            assert_eq!(renamed, is_renamed, "{edited}: {changes:?}");
        }
        fs::write(root.join(edited), PYTHON_MODULES)?;
        if edited != "pyproject.toml" {
            fs::remove_file(root.join(edited))?;
        }
        let left = uncommitted(root, "lib/a.py")?;
        assert!(left.is_empty(), "{edited}: {left:?}");
    }
    Ok(())
}

/// A package file and a listed module that `[source]` excludes are named by no change, and the
/// visible modules keep one name on both sides.
#[test]
fn a_change_names_no_python_context_the_source_policy_excludes() -> TestResult {
    const LISTED: &str = "[build-system]\nrequires = ['setuptools==80.9.0']\n\
        build-backend = 'setuptools.build_meta'\n\
        [tool.setuptools]\npy-modules = ['a', 'hidden']\npackage-dir = { '' = 'lib' }\n";
    const EXCLUDING: &str =
        "[source]\nexclude = ['kit/lib/hidden.py', 'kit/lib/pkg/__init__.py']\n";
    let fixture = Fixture::baseline(&[
        ("rift.toml", EXCLUDING),
        ("kit/pyproject.toml", LISTED),
        ("kit/lib/a.py", PYTHON_SOURCE),
        ("kit/lib/hidden.py", PYTHON_SOURCE),
        ("kit/lib/pkg/__init__.py", PYTHON_SOURCE),
        ("kit/lib/pkg/inner.py", PYTHON_SOURCE),
    ])?;
    let root = fixture.directory.path();
    let grown = format!("{PYTHON_SOURCE}\n\ndef fresh():\n    return 3\n");
    for path in [
        "kit/lib/a.py",
        "kit/lib/hidden.py",
        "kit/lib/pkg/__init__.py",
        "kit/lib/pkg/inner.py",
    ] {
        fs::write(root.join(path), &grown)?;
    }
    let excluded = ["kit/lib/hidden.py", "kit/lib/pkg/__init__.py"];
    let visibility = SourceVisibility::new(
        Vec::new(),
        excluded.iter().map(ToString::to_string).collect(),
        true,
    );
    let params = json!({"change": {"from": {"revision": "HEAD"}, "to": {}}});
    let answer = fixture.search_with_visibility(&params, &visibility)?;
    assert_eq!(
        function_changes(&answer),
        [
            row("fresh", "added", None, Some("kit/lib/a.py")),
            row("fresh", "added", None, Some("kit/lib/pkg/inner.py")),
        ]
    );
    let written = serde_json::to_string(&answer)?;
    for path in excluded {
        assert!(!written.contains(path), "{written}");
    }
    Ok(())
}

/// A glob character in a path of another worktree stands for itself, so the file is compared.
#[test]
fn another_worktree_compares_a_file_whose_folder_is_named_like_a_pattern() -> TestResult {
    let fixture = Fixture::baseline(&[("app/[id]/a.py", PYTHON_SOURCE)])?;
    let folder = tempfile::tempdir()?;
    let checkout = folder.path().canonicalize()?.join("checkout");
    let checkout_name = checkout.to_str().ok_or("checkout")?;
    git(
        fixture.directory.path(),
        &["worktree", "add", "-b", "other", checkout_name],
    );
    fs::write(
        checkout.join("app/[id]/a.py"),
        format!("{PYTHON_SOURCE}\n\ndef fresh():\n    return 3\n"),
    )?;
    let answer = fixture.search(&json!({
        "change": {"from": {"revision": "HEAD"}, "to": {"worktree": checkout_name}}
    }))?;
    assert_eq!(
        function_changes(&answer),
        [row("fresh", "added", None, Some("app/[id]/a.py"))]
    );
    Ok(())
}

/// Each change of `answer` without the checkout its sides are read from.
fn placed_changes(answer: &ChangeResult) -> TestResult<Vec<Value>> {
    let side = |identity: &ChangeIdentity| -> TestResult<Value> {
        let range = identity
            .source
            .range()
            .map(|range| (range.start, range.end));
        Ok(json!({
            "path": changed_path(&serde_json::to_value(identity)?),
            "range": range,
            "line": identity.line,
            "fqdn": identity.fqdn,
            "binding": identity.binding,
        }))
    };
    let sides = |change: &ContributionChange| -> TestResult<Value> {
        let before = change.before.as_ref().map(side).transpose()?;
        let after = change.after.as_ref().map(side).transpose()?;
        Ok(json!({"kind": change.kind, "before": before, "after": after}))
    };
    let mut placed = answer
        .changes
        .iter()
        .map(sides)
        .collect::<Result<Vec<_>, _>>()?;
    placed.sort_by_key(Value::to_string);
    Ok(placed)
}

const TYPESCRIPT: &[(&str, &str)] = &[
    (
        "web/tsconfig.json",
        "{\"compilerOptions\": {\"baseUrl\": \".\"}}\n",
    ),
    (
        "web/base.ts",
        "export class Base {\n  size(): number {\n    return 1;\n  }\n}\n",
    ),
    (
        "web/lamp.ts",
        "import { Base } from './base';\nexport class Lamp extends Base {}\n",
    ),
];

const TYPESCRIPT_EDITS: &[Edit] = &[
    (
        "web/base.ts",
        Some("export class Base {\n  size(): number {\n    return 2;\n  }\n  depth() {}\n}\n"),
    ),
    (
        "web/lamp.ts",
        Some(
            "import { Base } from './base';\nexport class Lamp extends Base {\n  size() {\n    return 3;\n  }\n}\n",
        ),
    ),
];

/// The saved files of another worktree are read for their declarations, and no use between
/// them is resolved. The changes are the ones that worktree tells of itself, whose index
/// resolved every use.
#[test]
fn another_worktree_is_read_without_its_uses() -> TestResult {
    let resolves = "analysis.static_resolution";
    let mut trees = Vec::new();
    for (tree, edits) in TREES {
        trees.push((*tree, LinkedWorktree::new(edits)?, edits.is_empty()));
    }
    let typescript = LinkedWorktree::of(&[("first", TYPESCRIPT)])?;
    typescript.edit(TYPESCRIPT_EDITS)?;
    trees.push(("TypeScript classes", typescript, false));

    let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
        .capture("rift_analysis=info,rift_index=info,rift_server=info")
        .install()?;
    let mut operations = || {
        let records = drain.queued_records();
        let named = records.iter().map(|record| record.operation().to_owned());
        named.collect::<Vec<_>>()
    };
    for (tree, checkouts, unchanged) in &trees {
        let main = checkouts.whole_main()?;
        operations();
        let own = checkouts.whole()?;
        assert!(operations().iter().any(|name| name == resolves), "{tree}");
        let worktree = own.index().root().to_str().ok_or("checkout")?;
        let limits = main.workspace_limits();
        let (saved, head) = (json!({}), json!({"revision": "HEAD"}));
        let other = json!({"worktree": worktree});
        for (from, to, own_from, own_to) in [
            (&saved, &other, &head, &saved),
            (&other, &saved, &saved, &head),
        ] {
            let selection = serde_json::from_value(json!({"from": own_from, "to": own_to}))?;
            let expected = local_change(own.index().root(), &selection, &own, limits)?;
            assert_eq!(expected.changes.is_empty(), *unchanged, "{tree}");
            let selection = serde_json::from_value(json!({"from": from, "to": to}))?;
            operations();
            let answer = local_change(main.index().root(), &selection, &main, limits)?;
            let read = operations();
            assert!(
                !read.iter().any(|name| name == resolves),
                "{tree}: {read:?}"
            );
            if !unchanged {
                assert!(read.iter().any(|name| name == "index.discover"), "{tree}");
            }
            assert_eq!(
                placed_changes(&answer)?,
                placed_changes(&expected)?,
                "{tree}"
            );
        }
    }
    Ok(())
}

/// `reads` beside the configuration its checkout has now.
fn captured(reads: ReadService) -> TestResult<ComparedCheckout> {
    let configuration = crate::load_configuration(reads.index().root())?;
    let reads = std::sync::Arc::new(reads);
    Ok(ComparedCheckout {
        reads,
        configuration,
    })
}

/// The saved files of a checkout are compared under the configuration they were captured with,
/// whatever its `rift.toml` says by then.
#[test]
fn captured_files_are_compared_under_their_own_configuration() -> TestResult {
    let checkouts = LinkedWorktree::of(&[("first", COMMITTED)])?;
    checkouts.edit(&[("pkg/lamp.py", None)])?;
    let main = captured(checkouts.whole_main()?)?;
    let others = [captured(checkouts.whole()?)?];
    let (root, linked) = (main.reads.index().root(), others[0].reads.index().root());
    let worktree = linked.to_str().ok_or("checkout")?;
    let selection = serde_json::from_value(json!({"to": {"worktree": worktree}}))?;
    let limits = main.reads.workspace_limits();
    let compare = || {
        let reads = ComparedReads::beside(&main, &others, SystemTime::now());
        super::local_change(root, &selection, reads, limits, &|| false)
    };
    let expected = placed_changes(&compare()?)?;
    assert!(!expected.is_empty());
    for later in ["[source]\nexclude = ['pkg/**']\n", "no configuration"] {
        for checkout in [root, linked] {
            fs::write(checkout.join("rift.toml"), later)?;
        }
        assert_eq!(placed_changes(&compare()?)?, expected, "{later}");
    }
    Ok(())
}

/// The saved files of another worktree come from the state that worktree publishes, when it
/// is at hand: no file of it is read, and the changes are the ones it tells of itself.
#[test]
fn another_worktree_answers_from_its_published_state() -> TestResult {
    for (tree, edits) in TREES {
        let checkouts = LinkedWorktree::new(edits)?;
        let main = checkouts.whole_main()?;
        let limits = main.workspace_limits();
        let main = captured(main)?;
        let others = [captured(checkouts.whole()?)?];
        let own = &others[0].reads;
        let worktree = own.index().root().to_str().ok_or("checkout")?;
        let selection = serde_json::from_value(json!({"from": {"revision": "HEAD"}, "to": {}}))?;
        let root = own.index().root();
        let expected =
            super::local_change(root, &selection, own.as_ref().into(), limits, &|| false)?;

        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("rift_index=info")
            .install()?;
        let selection = serde_json::from_value(json!({"to": {"worktree": worktree}}))?;
        let answer = super::local_change(
            main.reads.index().root(),
            &selection,
            ComparedReads::beside(&main, &others, SystemTime::now()),
            limits,
            &|| false,
        )?;
        let records = drain.queued_records();
        let discovered = records
            .iter()
            .filter(|record| record.operation() == "index.discover");
        assert_eq!(discovered.count(), 0, "{tree}");
        assert_eq!(
            placed_changes(&answer)?,
            placed_changes(&expected)?,
            "{tree}"
        );
    }
    Ok(())
}

/// A manifest outside `[source].include` names no module of another worktree, as it names none
/// at the commit.
#[test]
fn another_worktree_reads_no_manifest_the_source_policy_leaves_out() -> TestResult {
    let fixture = Fixture::baseline(&[
        ("rift.toml", "[source]\ninclude = ['**/*.py']\n"),
        ("part/pyproject.toml", PYTHON_PROJECT),
        ("part/a.py", PYTHON_SOURCE),
    ])?;
    let folder = tempfile::tempdir()?;
    let checkout = folder.path().canonicalize()?.join("checkout");
    let checkout_name = checkout.to_str().ok_or("checkout")?;
    git(
        fixture.directory.path(),
        &["worktree", "add", "-b", "other", checkout_name],
    );
    fs::write(
        checkout.join("part/a.py"),
        format!("{PYTHON_SOURCE}\n\ndef fresh():\n    return 3\n"),
    )?;
    let visibility = SourceVisibility::new(vec!["**/*.py".to_owned()], Vec::new(), true);
    let params = json!({
        "change": {"from": {"revision": "HEAD"}, "to": {"worktree": checkout_name}}
    });
    let answer = fixture.search_with_visibility(&params, &visibility)?;
    assert_eq!(
        function_changes(&answer),
        [row("fresh", "added", None, Some("part/a.py"))]
    );
    Ok(())
}

#[test]
fn history_compares_binding_dependents_of_a_changed_cargo_manifest() -> TestResult {
    super::EXPANDED_COMPARISONS.with(|count| count.set(0));
    let fixture = Fixture::revisions(
        &[
            (
                "Cargo.toml",
                "[package]\nname='before'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
            ),
            ("lib.rs", "pub mod foo;\n"),
            ("foo.rs", "pub fn beacon() {}\n"),
        ],
        &[(
            "Cargo.toml",
            "[package]\nname='after'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
        )],
        &[],
    )?;
    let repository = Repository::open(fixture.directory.path())?;
    let before = repository.resolve("baseline")?;
    let after = repository.resolve("HEAD")?;
    let blobs = repository.changed_blobs(Some(&before), &after, &|_| true)?;
    let (changes, covered, _) = committed_changes(
        fixture.directory.path(),
        (Some(&before), &after, blobs.blobs()),
        fixture.limits,
        (
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
            &LanguageFileSelections::default(),
        ),
        &rift_index::WorkspaceContentCache::default(),
        &|_, _| Ok(()),
        &|| false,
    )?;
    super::EXPANDED_COMPARISONS.with(|count| assert_eq!(count.get(), 1));
    assert!(covered);
    assert!(changes.iter().any(|change| matches!((&change.before, &change.after), (Some(before), Some(after)) if before != after && before.to_string().contains("beacon") && after.to_string().contains("beacon"))));
    Ok(())
}

/// The tool pages every established contribution from the selected repository states.
#[test]
fn local_change_pages_the_full_comparison() -> TestResult {
    let fixture = Fixture::revisions(
        &[("lib.rs", "pub fn kept() {}\n")],
        &[("added.rs", "pub fn first() {}\npub fn second() {}\n")],
        &[],
    )?;
    let root = fixture.directory.path();
    let current = ReadService::build(
        root,
        fixture.limits,
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
        HistoryConfiguration::default(),
    )?;
    let mut sources = std::collections::BTreeSet::new();
    for number in 1..=2 {
        let params = serde_json::from_value(
            json!({"from":{"revision":"baseline"},"to":{"revision":"HEAD"},"max_results":1,"page":number}),
        )?;
        let answer = local_change(root, &params, &current, fixture.limits)?;
        assert_eq!(answer.pagination.total, 2);
        assert_eq!(answer.pagination.pages, 2);
        assert_eq!(answer.changes.len(), 1);
        assert_eq!(answer.changes[0].kind, ChangeKind::Added);
        sources.insert(
            answer.changes[0]
                .after
                .as_ref()
                .ok_or("added source")?
                .source
                .to_string(),
        );
    }
    assert_eq!(sources.len(), 2);
    Ok(())
}

#[test]
fn change_retains_every_matching_declaration() -> TestResult {
    let fixture = Fixture::revisions(
        &[("src/lib.rs", "pub fn kept() {}\n")],
        &[("src/added.rs", "pub fn first() {}\npub fn second() {}\n")],
        &[],
    )?
    .under(WorkspaceIndexLimits::new(64, 1_000_000, 262_144, 8)?);
    let current = published(fixture.directory.path())?;
    let answer = local_change(
        fixture.directory.path(),
        &ChangeSelection {
            from: LocalState {
                revision: Some("baseline".into()),
                ..Default::default()
            },
            to: LocalState {
                revision: Some("HEAD".into()),
                ..Default::default()
            },
            ..Default::default()
        },
        &current,
        fixture.limits,
    )?;
    let ranges = answer
        .changes
        .iter()
        .filter_map(|change| change.after.as_ref())
        .map(|identity| {
            identity
                .source
                .range()
                .map(|range| (range.start, range.end))
        })
        .collect::<Vec<_>>();
    assert_eq!(ranges, [Some((0, 17)), Some((18, 36))], "{answer:?}");
    assert!(
        answer
            .changes
            .iter()
            .all(|change| change.kind == ChangeKind::Added)
    );
    Ok(())
}

/// A worktree served over its main checkout's index compares as a whole build of the same
/// tree does, for the files it shares with main and for its own.
#[test]
fn a_layered_worktree_compares_as_a_whole_build_does() -> TestResult {
    let params: SearchParams =
        serde_json::from_value(json!({"change": {"from": {"revision": "HEAD~1"}, "to": {}}}))?;
    let selection = params
        .change
        .clone()
        .ok_or("the parameters name a change")?;
    let answers = |service: &ReadService| -> TestResult<(ChangeResult, Value)> {
        let (root, limits) = (service.index().root(), service.workspace_limits());
        let params = (&params, SearchRows::Page);
        let hits = search_change(root, params, &selection, service, limits)?;
        Ok((
            local_change(root, &selection, service, limits)?,
            serde_json::to_value(hits)?,
        ))
    };
    for (tree, edits) in TREES {
        let worktree = LinkedWorktree::new(edits)?;
        let (layered, layered_hits) = answers(&worktree.overlay()?)?;
        let (whole, whole_hits) = answers(&worktree.whole()?)?;
        assert!(
            whole
                .changes
                .iter()
                .any(|change| change.kind == ChangeKind::Modified),
            "{tree}: the last commit changed files the worktree shares with main"
        );
        assert_eq!(
            serde_json::to_value(&layered)?,
            serde_json::to_value(&whole)?,
            "{tree}"
        );
        assert_eq!(layered_hits, whole_hits, "{tree}");
    }
    Ok(())
}

/// A crate and scripts, in a commit that a second one changes. A worktree is served over the
/// index of its main checkout only while an edit reaches at most half of the files: most of
/// these scripts are files that no edit reaches.
const COMMITTED: &[(&str, &str)] = &[
    (
        "Cargo.toml",
        "[package]\nname = \"beacon\"\nversion = \"1.0.0\"\nedition = \"2021\"\n",
    ),
    (
        "src/lib.rs",
        "pub mod area;\npub mod shape;\npub fn lit() -> u32 {\n    area::scale()\n}\npub fn dark() {}\n",
    ),
    (
        "src/area.rs",
        "use crate::shape::Shape;\nimpl Shape {\n    pub fn area(&self) -> u32 {\n        self.side * scale()\n    }\n}\npub fn scale() -> u32 {\n    2\n}\n",
    ),
    (
        "src/shape.rs",
        "pub struct Shape {\n    pub side: u32,\n}\n",
    ),
    ("pkg/lamp.py", "def lamp():\n    return 1\n"),
    ("pkg/one.py", "def one():\n    return 1\n"),
    ("pkg/two.py", "def two():\n    return 2\n"),
    ("pkg/three.py", "def three():\n    return 3\n"),
    ("pkg/four.py", "def four():\n    return 4\n"),
    ("pkg/five.py", "def five():\n    return 5\n"),
    ("pkg/six.py", "def six():\n    return 6\n"),
];

const COMMITTED_NEXT: &[(&str, &str)] = &[("pkg/lamp.py", "def lamp():\n    return 2\n")];

const CRATE_ROOT_EDIT: &[Edit] = &[(
    "src/lib.rs",
    Some(
        "pub mod area;\npub mod shape;\npub fn lit() -> u32 {\n    area::scale() + 1\n}\npub fn dim() {}\n",
    ),
)];

const EDITS_OF_A_COMMIT: &[(&str, &[Edit])] = &[
    ("a crate root", CRATE_ROOT_EDIT),
    (
        "a manifest",
        &[
            (
                "Cargo.toml",
                Some("[package]\nname = \"beacon\"\nversion = \"2.0.0\"\nedition = \"2021\"\n"),
            ),
            (
                "src/shape.rs",
                Some("pub struct Shape {\n    pub side: u32,\n    pub depth: u32,\n}\n"),
            ),
        ],
    ),
    (
        "a removed and an added file",
        &[
            ("pkg/lamp.py", None),
            ("pkg/torch.py", Some("def torch():\n    return 1\n")),
        ],
    ),
];

/// Compares `service` with the commits around it twice: with the commit it stands on built
/// from the repository, which bounds other than those of its index call for, and with that
/// commit read from the index in memory.
fn assert_memory_compares_as_built(state: &str, service: &ReadService) -> TestResult {
    let root = service.index().root();
    let limits = service.workspace_limits();
    let others = limits.with_read_bounds(8)?;
    assert_ne!(limits, others);
    for selection in [
        json!({"from": {"revision": "HEAD"}, "to": {}}),
        json!({"from": {}, "to": {"revision": "HEAD"}}),
    ] {
        let case = format!("{state}: {selection}");
        let selection = serde_json::from_value(selection)?;
        let built = local_change(root, &selection, service, others)?;
        assert_eq!(service.commits_in_memory(), 0, "{case}");
        let held = local_change(root, &selection, service, limits)?;
        assert_eq!(service.commits_in_memory(), 1, "{case}");
        assert!(!built.changes.is_empty(), "{case}");
        assert_eq!(
            serde_json::to_value(&held)?,
            serde_json::to_value(&built)?,
            "{case}"
        );
    }
    Ok(())
}

/// The checkouts of `commits` with `edits` on top, each served from another kind of index: a
/// worktree over the index of its main checkout, that main checkout after the edits, and a
/// whole index of the edited main checkout itself.
fn edited_checkouts(
    commits: &[(&str, TreeFiles<'_>)],
    edits: &[Edit],
) -> TestResult<(LinkedWorktree, [(&'static str, ReadService); 3])> {
    let checkouts = LinkedWorktree::of(commits)?;
    checkouts.edit(edits)?;
    let worktree = checkouts.overlay_on(checkouts.main_index()?)?;
    let main = checkouts.whole_main()?;
    checkouts.edit_main(edits)?;
    let edited = checkouts.edited_main(&main)?;
    let whole = checkouts.whole_main()?;
    let services = [
        ("a worktree", worktree),
        ("main", edited),
        ("a whole index", whole),
    ];
    Ok((checkouts, services))
}

#[test]
fn a_commit_in_memory_compares_as_a_built_one_does() -> TestResult {
    let commits = [("first", COMMITTED), ("second", COMMITTED_NEXT)];
    for (edit, edits) in EDITS_OF_A_COMMIT {
        let (_checkouts, services) = edited_checkouts(&commits, edits)?;
        for (state, service) in &services {
            assert_memory_compares_as_built(&format!("{state} with {edit}"), service)?;
        }
    }
    Ok(())
}

/// A comparison ends at its next look once nobody waits for it, whichever way its sides are
/// read, and leaves nothing behind that a later one would read.
#[test]
fn a_comparison_ends_when_nobody_waits_for_it() -> TestResult {
    let checkouts = LinkedWorktree::of(&[("first", COMMITTED), ("second", COMMITTED_NEXT)])?;
    let main = checkouts.whole_main()?;
    checkouts.edit_main(CRATE_ROOT_EDIT)?;
    checkouts.edit(&[("pkg/lamp.py", Some("def lamp():\n    return 3\n"))])?;
    let edited = checkouts.edited_main(&main)?;
    let linked = checkouts.whole()?;
    let worktree = linked.index().root().to_str().ok_or("checkout")?;
    let (root, limits) = (edited.index().root(), edited.workspace_limits());
    for (from, sides) in [
        (json!({"revision": "HEAD~1"}), "a commit built"),
        (json!({"worktree": worktree}), "another worktree"),
        (json!({"revision": "HEAD"}), "a commit in memory"),
    ] {
        let params: SearchParams =
            serde_json::from_value(json!({"change": {"from": from, "to": {}}}))?;
        let selection = params.change.clone().ok_or("a comparison")?;
        let rows = (&params, SearchRows::Page);
        let reads = ComparedReads::from(&edited);
        let changes = super::local_change(root, &selection, reads, limits, &|| true);
        let hits = super::search_change(root, rows, &selection, reads, limits, &|| true);
        for answer in [changes.map(drop), hits.map(drop)] {
            let refused = answer.expect_err("nobody waits").slug();
            let ends = [
                errors::server::read_cancelled::SLUG,
                errors::index::workspace_cancelled::SLUG,
            ];
            assert!(ends.contains(&refused), "{sides}: {refused}");
        }
        assert_eq!(edited.commits_in_memory(), 0, "{sides}");
        let answer = local_change(root, &selection, &edited, limits)?;
        assert!(!answer.changes.is_empty(), "{sides}");
    }
    Ok(())
}

/// A changed file whose declarations all have new names.
fn replaced_declarations(count: usize) -> TestResult<Fixture> {
    use std::fmt::Write as _;

    let mut before = String::new();
    let mut after = String::new();
    for i in 0..count {
        writeln!(before, "pub fn before_{i}() -> usize {{ {i} }}")?;
        writeln!(after, "pub fn after_{i}() -> usize {{ {i} }}")?;
    }
    Fixture::revisions(&[("src/lib.rs", &before)], &[("src/lib.rs", &after)], &[])
}

#[test]
fn comparison_memory_checks_coverage_once_per_path_on_each_side() -> TestResult {
    let mut lookups = Vec::new();
    for count in [32, 512] {
        let fixture = replaced_declarations(count)?;
        let root = fixture.directory.path();
        let current = published(root)?;
        let selection = serde_json::from_value(
            json!({"from": {"revision": "baseline"}, "to": {"revision": "HEAD"}}),
        )?;
        let sides = Comparison::open(root, &selection, (&current).into(), fixture.limits, &|| {
            false
        })?;
        let before = sides.before.rows(&|| false)?;
        let after = sides.after.rows(&|| false)?;
        let calls = std::cell::Cell::new(0);
        let covered = |_: &Row<'_>| {
            calls.set(calls.get() + 1);
            true
        };
        let changes = compare((&before.rows, &after.rows), true, covered, covered, &|| {
            false
        })?;
        for kind in [ChangeKind::Removed, ChangeKind::Added] {
            assert_eq!(
                changes.iter().filter(|row| row.kind == Some(kind)).count(),
                count
            );
        }
        let bytes = (before.rows.capacity() + after.rows.capacity()) * size_of::<Row<'_>>();
        eprintln!(
            "{count} declarations per side, {bytes} bytes of rows, {} lookups",
            calls.get()
        );
        lookups.push(calls.get());
    }
    assert_eq!(lookups, [2, 2]);
    Ok(())
}

#[test]
fn comparison_memory_reserves_the_rows_before_matching() -> TestResult {
    let fixture = replaced_declarations(32)?;
    let root = fixture.directory.path();
    let current = published(root)?;
    let selection = serde_json::from_value(
        json!({"from": {"revision": "baseline"}, "to": {"revision": "HEAD"}}),
    )?;
    let charge = |bytes, _| {
        assert!(bytes >= 64 * size_of::<Row<'_>>());
        errors::core::server_memory_limit().fail()
    };
    let reads = ComparedReads::from(&current).with_listing(&charge);
    let sides = Comparison::open(root, &selection, reads, fixture.limits, &|| false)?;
    let checks = std::cell::Cell::new(0);
    let result = sides.changes(&|| {
        checks.set(checks.get() + 1);
        false
    });
    let error = result.err().ok_or("compared without reserving the rows")?;
    assert_eq!(error.slug(), errors::core::server_memory_limit::SLUG);
    assert!(checks.get() < 32, "already walking the declarations");
    Ok(())
}

#[test]
fn comparison_budget_only_reserves_established_changes() -> TestResult {
    use std::fmt::Write as _;
    let mut text = String::new();
    for i in 0..64 {
        writeln!(text, "pub fn old_{i}() {{}}")?;
    }
    let fixture = Fixture::revisions(
        &[("a.rs", &text)],
        &[("a.rs", "\0unparsed"), ("z.rs", "pub fn added() {}\n")],
        &[],
    )?;
    let root = fixture.directory.path();
    let current = published(root)?;
    let selection = serde_json::from_value(
        json!({"from": {"revision": "baseline"}, "to": {"revision": "HEAD"}}),
    )?;
    let charges = std::sync::Mutex::new(Vec::new());
    let charge = |bytes, _| {
        charges.lock().expect("charges").push(bytes);
        Ok(())
    };
    let reads = ComparedReads::from(&current).with_listing(&charge);
    let sides = Comparison::open(root, &selection, reads, fixture.limits, &|| false)?;
    let answer = sides.answer(fixture.limits.file_bytes_max(), &|| false)?;
    assert!(!answer.complete);
    assert_eq!(
        answer
            .changes
            .iter()
            .filter(|change| !is_of_a_file(change))
            .count(),
        1
    );
    let charges = charges.into_inner().expect("charges");
    let last = *charges.last().ok_or("missing answer reservation")?;
    assert!(
        last < 8 * size_of::<rift_history_store::ContributionRecord>(),
        "{charges:?}"
    );
    Ok(())
}

#[test]
fn comparison_budget_reuses_the_sort_space_for_one_edit() -> TestResult {
    let mut text = String::new();
    for i in 0..128 {
        use std::fmt::Write as _;
        writeln!(text, "pub fn value_{i}() -> usize {{ {i} }}")?;
    }
    let changed = text.replace("{ 7 }", "{ 0 }");
    let fixture = Fixture::revisions(&[("a.rs", &text)], &[("a.rs", &changed)], &[])?;
    let root = fixture.directory.path();
    let current = published(root)?;
    let selection = serde_json::from_value(
        json!({"from": {"revision": "baseline"}, "to": {"revision": "HEAD"}}),
    )?;
    let space = std::sync::Mutex::new(None);
    let charge = |bytes: usize, release: usize| {
        let mut available = space.lock().expect("allowance");
        let left = available.get_or_insert(bytes);
        *left = left
            .saturating_add(release)
            .checked_sub(bytes)
            .ok_or_else(|| errors::core::server_memory_limit().error())?;
        Ok(())
    };
    let reads = ComparedReads::from(&current).with_listing(&charge);
    let sides = Comparison::open(root, &selection, reads, fixture.limits, &|| false)?;
    let answer = sides.answer(fixture.limits.file_bytes_max(), &|| false)?;
    assert_eq!(answer.changes.len(), 1);
    assert_eq!(answer.changes[0].kind, ChangeKind::Modified);
    Ok(())
}

#[test]
fn comparison_budget_places_lines_one_file_at_a_time() -> TestResult {
    use crate::file_lines::PEAK_LINE_TABLES;
    let text = format!("{}pub fn added() {{}}\r\n", "\r\n".repeat(10_000));
    let fixture = Fixture::revisions(
        &[("keep.rs", "")],
        &[("a.rs", &text), ("b.rs", &text), ("c.rs", &text)],
        &[],
    )?;
    PEAK_LINE_TABLES.set(0);
    let answer = fixture.baseline_to_head()?;
    assert_eq!(answer.results.len(), 3);
    for hit in answer.results {
        assert_eq!(hit.line, Some(10_001));
        assert_eq!(
            hit.change
                .and_then(|change| change.after)
                .and_then(|side| side.line),
            Some(10_001)
        );
    }
    assert!(
        PEAK_LINE_TABLES.get() <= 1,
        "held {} tables",
        PEAK_LINE_TABLES.get()
    );
    Ok(())
}

#[test]
fn comparison_budget_builds_hits_only_for_the_selected_page() -> TestResult {
    let fixture = Fixture::revisions(
        &[("keep.rs", "")],
        &[
            ("a.rs", "pub fn a() {}\n"),
            ("b.rs", "pub fn b() {}\n"),
            ("c.rs", "pub fn c() {}\n"),
        ],
        &[],
    )?;
    let scanned = || crate::file_lines::SCANNED_TEXTS.get();
    let start = scanned();
    let answer = fixture.search(&json!({
        "change": {"from": {"revision":"baseline"}, "to": {"revision":"HEAD"}},
        "include": {"source": true}, "max_results": 1, "page": 2
    }))?;
    assert_eq!(answer.pagination.total, 3);
    assert_eq!(answer.results.len(), 1);
    assert_eq!(
        answer.results[0].source.as_deref().map(str::trim),
        Some("pub fn b() {}")
    );
    assert_eq!(scanned() - start, 4, "three declarations, one hit");
    Ok(())
}

/// A comparison whose sides are read already ends too: at each declaration it reads, and at
/// each one it compares.
#[test]
fn a_comparison_ends_while_it_compares_declarations() -> TestResult {
    const DECLARATIONS: usize = 20;
    let text = |value: usize| {
        let one = |name| format!("pub fn beacon_{name}() -> usize {{\n    {value}\n}}\n");
        (0..DECLARATIONS).map(one).collect::<String>()
    };
    let (before, after) = (text(1), text(2));
    let fixture = Fixture::revisions(&[("src/lib.rs", &before)], &[("src/lib.rs", &after)], &[])?;
    let root = fixture.directory.path();
    let current = published(root)?;
    let selection = serde_json::from_value(
        json!({"from": {"revision": "baseline"}, "to": {"revision": "HEAD"}}),
    )?;
    let limits = current.workspace_limits();
    let compared = Comparison::open(root, &selection, (&current).into(), limits, &|| false)?;
    let looks = std::cell::Cell::new(0);
    let answer = |looks_max: usize| {
        looks.set(0);
        let cancelled = || looks.replace(looks.get() + 1) >= looks_max;
        compared
            .changes(&cancelled)
            .map(|(rows, _)| rows.changes.len())
    };
    assert_eq!(answer(usize::MAX)?, DECLARATIONS);
    let looks_all = looks.get();
    // Both sides are read, and every pair is compared.
    assert!(looks_all >= 3 * DECLARATIONS, "{looks_all}");
    for looks_max in 0..looks_all {
        let refused = answer(looks_max).expect_err("nobody waits").slug();
        assert_eq!(refused, errors::server::read_cancelled::SLUG);
        assert_eq!(looks.get(), looks_max + 1, "it ends at that look");
    }
    Ok(())
}

/// Re-exports end a comparison too: at each name of a side, at each one compared, and at each
/// one a search answers.
#[test]
fn a_comparison_ends_while_it_compares_re_exports() -> TestResult {
    use std::sync::atomic::{AtomicUsize, Ordering};
    const NAMES: usize = 40;
    let text = |module: &str| {
        let one = |name| format!("export {{ beacon{name} }} from './{module}';\n");
        (0..NAMES).map(one).collect::<String>()
    };
    let (before, after) = (text("one"), text("two"));
    let fixture = Fixture::revisions(
        &[("src/index.ts", &before)],
        &[("src/index.ts", &after)],
        &[],
    )?;
    let root = fixture.directory.path();
    let current = published(root)?;
    let limits = current.workspace_limits();
    let change = json!({"from": {"revision": "baseline"}, "to": {"revision": "HEAD"}});
    let params: SearchParams = serde_json::from_value(json!({"change": change}))?;
    let selection = params.change.clone().ok_or("a comparison")?;
    let compared = Comparison::open(root, &selection, (&current).into(), limits, &|| false)?;
    let looks = AtomicUsize::new(0);
    let answer = |looks_max: usize| {
        looks.store(0, Ordering::SeqCst);
        let cancelled = || looks.fetch_add(1, Ordering::SeqCst) >= looks_max;
        compared.changes(&cancelled).map(|(_, names)| names.len())
    };
    assert_eq!(answer(usize::MAX)?, NAMES);
    let looks_all = looks.load(Ordering::SeqCst);
    assert!(looks_all >= 3 * NAMES, "{looks_all}");
    for looks_max in 0..looks_all {
        let refused = answer(looks_max).expect_err("nobody waits").slug();
        assert_eq!(refused, errors::server::read_cancelled::SLUG);
        let looks = looks.load(Ordering::SeqCst);
        assert_eq!(looks, looks_max + 1, "it ends at that look");
    }

    let count = || {
        looks.fetch_add(1, Ordering::SeqCst);
        false
    };
    let reads = ComparedReads::from(&current);
    let mut counted = Vec::new();
    // The first answer reads what the later ones hold.
    for _answer in 0..2 {
        looks.store(0, Ordering::SeqCst);
        super::local_change(root, &selection, reads, limits, &count)?;
        counted.push(looks.swap(0, Ordering::SeqCst));
    }
    let rows = (&params, SearchRows::Page);
    super::search_change(root, rows, &selection, reads, limits, &count)?;
    let (searched, listed) = (looks.load(Ordering::SeqCst), counted[1]);
    // A list looks once more at each compared file, which is one here.
    assert!(searched + 1 >= listed + NAMES, "{searched} {listed}");
    Ok(())
}

/// The files whose declarations a comparison of `HEAD` with the saved files of `service`
/// reads under `limits`.
fn compared_files(service: &ReadService, limits: WorkspaceIndexLimits) -> TestResult<Vec<String>> {
    let selection = serde_json::from_value(json!({"from": {"revision": "HEAD"}, "to": {}}))?;
    let compared = Comparison::open(
        service.index().root(),
        &selection,
        service.into(),
        limits,
        &|| false,
    )?;
    let (rows, _) = compared.changes(&|| false)?;
    let mut files = rows
        .before
        .rows
        .iter()
        .chain(&rows.after.rows)
        .map(|row| row.matched.file.path().as_str().to_owned())
        .collect::<Vec<_>>();
    files.sort();
    files.dedup();
    Ok(files)
}

/// An edit of a crate root brings the files of its modules into the comparison. Both sides
/// read them from one index in memory, so the edited file alone is compared.
#[test]
fn files_both_sides_read_from_one_index_are_not_compared() -> TestResult {
    let commits = [("first", COMMITTED), ("second", COMMITTED_NEXT)];
    let (_checkouts, services) = edited_checkouts(&commits, CRATE_ROOT_EDIT)?;
    for (state, service) in &services {
        let limits = service.workspace_limits();
        let built = compared_files(service, limits.with_read_bounds(8)?)?;
        assert_eq!(service.commits_in_memory(), 0, "{state}");
        assert_eq!(
            built,
            ["src/area.rs", "src/lib.rs", "src/shape.rs"],
            "{state}"
        );
        let held = compared_files(service, limits)?;
        assert_eq!(service.commits_in_memory(), 1, "{state}");
        assert_eq!(held, ["src/lib.rs"], "{state}");
    }
    Ok(())
}

/// The crate root and the module `area` of [`COMMITTED`].
const DARK_IN_ROOT: &[(&str, &str)] = &[COMMITTED[1], COMMITTED[2]];

/// [`DARK_IN_ROOT`] with the function `dark` in the module instead of the root.
const DARK_IN_AREA: &[(&str, &str)] = &[
    (
        "src/lib.rs",
        "pub mod area;\npub mod shape;\npub fn lit() -> u32 {\n    area::scale()\n}\n",
    ),
    (
        "src/area.rs",
        "use crate::shape::Shape;\nimpl Shape {\n    pub fn area(&self) -> u32 {\n        self.side * scale()\n    }\n}\npub fn scale() -> u32 {\n    2\n}\npub fn dark() {}\n",
    ),
];

/// A declaration moves between an edited crate root and the file of one of its modules, which
/// the comparison leaves out while no edit touches it.
#[test]
fn a_declaration_moved_to_or_from_a_module_file_is_one_change() -> TestResult {
    const ROOT: &str = "rift://symbol/rust/beacon#dark";
    const AREA: &str = "rift://symbol/rust/beacon/area#dark";
    for (committed, saved, from, to) in [
        (DARK_IN_ROOT, DARK_IN_AREA, ROOT, AREA),
        (DARK_IN_AREA, DARK_IN_ROOT, AREA, ROOT),
    ] {
        let second = [COMMITTED_NEXT, committed].concat();
        let commits = [("first", COMMITTED), ("second", second.as_slice())];
        let edits = saved.iter().map(|(path, text)| (*path, Some(*text)));
        let (_checkouts, services) = edited_checkouts(&commits, &edits.collect::<Vec<_>>())?;
        for (state, service) in &services {
            let case = format!("{state}: {from} to {to}");
            assert_memory_compares_as_built(&case, service)?;
            let answer = uncommitted_changes(service)?;
            let [change] = answer.changes.as_slice() else {
                return Err(format!("{case}: one change: {answer:?}").into());
            };
            assert_eq!(change.kind, ChangeKind::Modified, "{case}");
            assert_eq!(address(change.before.as_ref()), Some(from), "{case}");
            assert_eq!(address(change.after.as_ref()), Some(to), "{case}");
        }
    }
    Ok(())
}

/// The changes from `HEAD` to the saved files of `service`.
fn uncommitted_changes(service: &ReadService) -> TestResult<ChangeResult> {
    all_uncommitted(service).map(without_files)
}

/// As [`uncommitted_changes`], with the entries of whole files.
fn all_uncommitted(service: &ReadService) -> TestResult<ChangeResult> {
    let selection = serde_json::from_value(json!({"from": {"revision": "HEAD"}, "to": {}}))?;
    let (root, limits) = (service.index().root(), service.workspace_limits());
    Ok(whole_change(root, &selection, service, limits)?)
}

/// A commit holds files that the rules of the checkout ignore. They are not compared, so the
/// commit is not read until another file changes, and only an edited one is logged.
#[test]
fn an_ignored_file_is_not_compared_and_logged_once_edited() -> TestResult {
    let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
    let mut files = COMMITTED.to_vec();
    files.push(("made/kept.rs", "pub fn kept() {}\n"));
    files.push(("made/out.rs", "pub fn made() -> u32 {\n    1\n}\n"));
    let ignored: &[(&str, &str)] = &[(".gitignore", "made/\n")];
    let checkouts = LinkedWorktree::of(&[("first", files.as_slice()), ("ignored", ignored)])?;
    let clean = checkouts.whole_main()?;
    assert!(all_uncommitted(&clean)?.changes.is_empty());
    assert_eq!(clean.commits_in_memory(), 0);
    assert_eq!(compare_warnings(&mut drain), Vec::<String>::new());

    checkouts.edit_main(&[
        ("made/out.rs", Some("pub fn remade() -> u32 {\n    2\n}\n")),
        ("pkg/lamp.py", None),
    ])?;
    let edited = checkouts.edited_main(&clean)?;
    let changes = all_uncommitted(&edited)?.changes;
    assert!(!changes.is_empty());
    for change in &changes {
        assert_eq!(change.kind, ChangeKind::Removed);
        let source = &change.before.as_ref().ok_or("a removed source")?.source;
        assert!(source.to_string().contains("pkg/lamp.py"), "{source}");
    }
    let warnings = compare_warnings(&mut drain);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    let fields: Value = serde_json::from_str(&warnings[0])?;
    assert_eq!(fields["files"], "1");
    assert_eq!(fields["example"], "made/out.rs");
    Ok(())
}

/// A file that moved out of an ignored folder is gone from there, so it is still compared and
/// shows as one moved declaration.
#[test]
fn a_file_moved_out_of_an_ignored_folder_is_still_paired() -> TestResult {
    let glow = "def glow():\n    return 7\n";
    let mut files = COMMITTED.to_vec();
    files.push(("made/glow.py", glow));
    let ignored: &[(&str, &str)] = &[(".gitignore", "made/\n")];
    let checkouts = LinkedWorktree::of(&[("first", files.as_slice()), ("ignored", ignored)])?;
    let clean = checkouts.whole_main()?;
    checkouts.edit_main(&[("made/glow.py", None), ("pkg/glow.py", Some(glow))])?;
    let edited = checkouts.edited_main(&clean)?;
    let changes = uncommitted_changes(&edited)?.changes;
    let source = |side: Option<&ChangeIdentity>| side.map(|side| side.source.to_string());
    let moved = changes
        .iter()
        .find(|change| {
            source(change.after.as_ref()).is_some_and(|after| after.contains("pkg/glow.py"))
        })
        .ok_or("the moved declaration")?;
    let before = source(moved.before.as_ref()).ok_or("its place in the commit")?;
    assert!(before.contains("made/glow.py"), "{before}");
    Ok(())
}

/// A registry setting is held for dependency resolution alone. Identical settings
/// must not trigger a commit build or fill the first page with spurious removals.
#[test]
fn unchanged_registry_settings_do_not_open_a_comparison() -> TestResult {
    let mut files = COMMITTED.to_vec();
    files.extend([(".npmrc", "audit=false\n"), ("pkg/.npmrc", "fund=false\n")]);
    let checkouts = LinkedWorktree::of(&[("first", files.as_slice())])?;
    let clean = checkouts.whole_main()?;
    assert!(all_uncommitted(&clean)?.changes.is_empty());
    assert_eq!(clean.commits_in_memory(), 0);

    checkouts.edit_main(&[("pkg/.npmrc", Some("fund=true\n"))])?;
    let edited = checkouts.edited_main(&clean)?;
    let result = all_uncommitted(&edited)?;
    let [change] = result.changes.as_slice() else {
        return Err(format!("one registry setting changed: {result:?}").into());
    };
    assert_eq!(change.kind, ChangeKind::Modified);
    let path = changed_path(&serde_json::to_value(&change.after)?);
    assert_eq!(path.as_deref(), Some("pkg/.npmrc"));
    Ok(())
}

/// No search answers from a lockfile, and it is compared once it was edited alone.
#[test]
fn an_unedited_lockfile_is_not_compared() -> TestResult {
    let mut files = COMMITTED.to_vec();
    files.push(("Cargo.lock", "version = 4\n"));
    let checkouts = LinkedWorktree::of(&[("first", files.as_slice())])?;
    let clean = checkouts.whole_main()?;
    assert!(all_uncommitted(&clean)?.changes.is_empty());
    assert_eq!(clean.commits_in_memory(), 0);

    checkouts.edit_main(&[("Cargo.lock", Some("version = 4\n# edited\n"))])?;
    let edited = checkouts.edited_main(&clean)?;
    uncommitted_changes(&edited)?;
    assert_eq!(edited.commits_in_memory(), 1);
    Ok(())
}

/// The fields of each warning a comparison logged since the last call.
fn compare_warnings(drain: &mut rift_tracing::LogDrain) -> Vec<String> {
    drain
        .queued_records()
        .iter()
        .filter(|record| record.operation() == "change.compare" && record.level() == "warn")
        .map(|record| record.fields().to_owned())
        .collect()
}

fn address(side: Option<&ChangeIdentity>) -> Option<&str> {
    side?.fqdn.as_ref().map(SymbolAddress::as_str)
}

/// A renamed package and a renamed module give declarations of files that no edit touched
/// other addresses. The two sides hold such a file apart, so it stays compared.
#[test]
fn a_file_that_an_edit_of_another_one_places_elsewhere_is_compared() -> TestResult {
    let commits = [("first", COMMITTED), ("second", COMMITTED_NEXT)];
    let cases: [(&str, &[Edit], &[&str]); 2] = [
        (
            "a renamed package",
            &[(
                "Cargo.toml",
                Some("[package]\nname = \"lantern\"\nversion = \"1.0.0\"\nedition = \"2021\"\n"),
            )],
            &["src/area.rs", "src/lib.rs", "src/shape.rs"],
        ),
        (
            "a renamed module",
            &[(
                "src/lib.rs",
                Some(
                    "#[path = \"area.rs\"]\npub mod zone;\npub mod shape;\npub fn lit() -> u32 {\n    zone::scale()\n}\npub fn dark() {}\n",
                ),
            )],
            &["src/area.rs", "src/lib.rs"],
        ),
    ];
    for (edit, edits, expected) in cases {
        let (_checkouts, services) = edited_checkouts(&commits, edits)?;
        for (state, service) in &services {
            let case = format!("{state} with {edit}");
            assert_memory_compares_as_built(&case, service)?;
            let mut files = Vec::new();
            for change in uncommitted_changes(service)?.changes {
                files.extend(changed_path(&serde_json::to_value(&change.after)?));
            }
            // The keys of an edited manifest are declarations as well.
            files.retain(|path| path != "Cargo.toml");
            files.sort();
            files.dedup();
            assert_eq!(files, expected, "{case}");
        }
    }
    Ok(())
}

/// A build output that Git ignores decides the module of its source. A commit built from the
/// repository cannot tell of it, so two commits are compared under one reading: the
/// declarations a commit left alone are no change.
#[test]
fn commits_of_which_one_is_in_memory_are_read_alike() -> TestResult {
    let checkouts = LinkedWorktree::of(&[
        (
            "first",
            &[
                (".gitignore", "dist/\n"),
                (
                    "package.json",
                    "{\"name\": \"beacon\", \"version\": \"1.0.0\", \"main\": \"dist/main.js\"}\n",
                ),
                (
                    "src/main.ts",
                    "export function lit() {\n  return 1;\n}\nexport function dark() {}\n",
                ),
            ],
        ),
        (
            "second",
            &[(
                "src/main.ts",
                "export function lit() {\n  return 2;\n}\nexport function dark() {}\n",
            )],
        ),
    ])?;
    checkouts.edit_main(&[("dist/main.js", Some("exports.lit = () => 2;\n"))])?;
    let service = checkouts.whole_main()?;
    let selection = serde_json::from_value(
        json!({"from": {"revision": "HEAD~1"}, "to": {"revision": "HEAD"}}),
    )?;
    let root = service.index().root();
    let answer = local_change(root, &selection, &service, service.workspace_limits())?;
    assert_eq!(answer.changes.len(), 1, "{answer:?}");
    assert_eq!(answer.changes[0].kind, ChangeKind::Modified);
    assert_eq!(service.commits_in_memory(), 0);
    Ok(())
}

#[test]
fn a_new_commit_is_compared_from_memory() -> TestResult {
    let checkouts = LinkedWorktree::of(&[("first", COMMITTED), ("second", COMMITTED_NEXT)])?;
    let main = checkouts.whole_main()?;
    checkouts.edit_main(CRATE_ROOT_EDIT)?;
    let edited = checkouts.edited_main(&main)?;
    assert_memory_compares_as_built("an edit", &edited)?;

    checkouts.commit_main("third");
    checkouts.edit_main(&[(
        "src/shape.rs",
        Some("pub struct Shape {\n    pub side: u64,\n}\n"),
    )])?;
    let next = checkouts.edited_main(&edited)?;
    assert_memory_compares_as_built("an edit after a commit", &next)
}

/// The id of the commit the checkout of `service` stands on.
fn checked_out(service: &ReadService) -> TestResult<String> {
    let repository = rift_history::Repository::open(service.index().root())?;
    Ok(repository.resolve("HEAD")?.commit_id())
}

/// The commit a checkout stands on is prepared once a comparison read one: after the checkout
/// took a new base, and after a commit. Nobody pays for it before.
#[test]
fn a_commit_is_prepared_after_the_first_comparison() -> TestResult {
    let checkouts = LinkedWorktree::of(&[("first", COMMITTED), ("second", COMMITTED_NEXT)])?;
    let main = checkouts.whole_main()?;
    checkouts.edit_main(CRATE_ROOT_EDIT)?;
    let edited = checkouts.edited_main(&main)?;
    let second = checked_out(&edited)?;
    assert!(!edited.owes_commit(&second));
    edited.prepare_commit(&|| false)?;
    assert_eq!(edited.commits_in_memory(), 0, "nobody compared yet");
    let read = uncommitted_changes(&edited)?;
    assert!(!read.changes.is_empty());

    let folded = std::sync::Arc::new(edited.index().folded(&|| false)?);
    let rebased = checkouts.rebased_main(&edited, &folded)?;
    assert!(rebased.owes_commit(&second));
    rebased.prepare_commit(&|| false)?;
    assert_eq!(rebased.commits_in_memory(), 1);
    assert!(!rebased.owes_commit(&second));
    let prepared = uncommitted_changes(&rebased)?;
    assert_eq!(
        serde_json::to_value(&prepared)?,
        serde_json::to_value(&read)?
    );

    checkouts.commit_main("third");
    let third = checked_out(&rebased)?;
    assert!(rebased.owes_commit(&third));
    rebased.prepare_commit(&|| false)?;
    assert!(!rebased.owes_commit(&third));
    assert_eq!(rebased.commits_in_memory(), 1, "the former commit left");
    assert!(all_uncommitted(&rebased)?.changes.is_empty());
    Ok(())
}

/// A comparison that arrives while the commit is prepared waits for it and finds it held. One
/// under way builds what it needs, so the preparation waits for its end.
#[test]
fn a_comparison_waits_for_the_commit_under_preparation() -> TestResult {
    const WAIT_MAX: std::time::Duration = std::time::Duration::from_secs(30);
    let checkouts = LinkedWorktree::of(&[("first", COMMITTED), ("second", COMMITTED_NEXT)])?;
    let main = checkouts.whole_main()?;
    checkouts.edit_main(CRATE_ROOT_EDIT)?;
    let edited = checkouts.edited_main(&main)?;
    uncommitted_changes(&edited)?;
    let folded = std::sync::Arc::new(edited.index().folded(&|| false)?);
    let rebased = checkouts.rebased_main(&edited, &folded)?;
    let runtime = tokio::runtime::Builder::new_current_thread().build()?;

    let comparing = runtime.block_on(rebased.comparing());
    let asked = std::sync::atomic::AtomicUsize::new(0);
    let third = || asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 2;
    assert!(rebased.prepare_commit(&third).is_err());
    assert_eq!(asked.into_inner(), 3, "it waits for the comparison");
    assert_eq!(rebased.commits_in_memory(), 0);
    drop(comparing);

    assert!(rebased.prepare_commit(&|| true).is_err());
    assert_eq!(rebased.commits_in_memory(), 0, "the build was cancelled");

    // The build goes on once the comparison waits for it, and is cancelled when none comes.
    let (begun, begins) = std::sync::mpsc::channel();
    let until = std::time::Instant::now() + WAIT_MAX;
    let is_alone = || {
        let _ = begun.send(());
        while !rebased.is_comparison_waiting() {
            if std::time::Instant::now() > until {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        false
    };
    std::thread::scope(|scope| -> TestResult {
        let preparing = scope.spawn(|| rebased.prepare_commit(&is_alone));
        begins.recv_timeout(WAIT_MAX)?;
        let _comparing = runtime.block_on(rebased.comparing());
        assert_eq!(rebased.commits_in_memory(), 1);
        preparing.join().map_err(|_| "the preparation panicked")??;
        Ok(())
    })
}

/// The comparison a preparation waited for can have read the commit under other rules than the
/// one before it. The preparation reads it under those, as the next comparison will.
#[test]
fn a_commit_is_prepared_under_the_rules_of_the_last_comparison() -> TestResult {
    let checkouts = LinkedWorktree::of(&[("first", COMMITTED), ("second", COMMITTED_NEXT)])?;
    let main = checkouts.whole_main()?;
    checkouts.edit_main(CRATE_ROOT_EDIT)?;
    let edited = checkouts.edited_main(&main)?;
    uncommitted_changes(&edited)?;
    let folded = std::sync::Arc::new(edited.index().folded(&|| false)?);
    let rebased = checkouts.rebased_main(&edited, &folded)?;
    let runtime = tokio::runtime::Builder::new_current_thread().build()?;

    let comparing = std::sync::Mutex::new(Some(runtime.block_on(rebased.comparing())));
    let ends_under_other_rules = || {
        let ended = comparing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if ended.is_some() {
            rebased.expect_comparisons(CommitRules {
                limits: rebased.workspace_limits(),
                visibility: SourceVisibility::default()
                    .with_force_include(vec!["src/excluded.rs".to_owned()]),
                inclusion: TextFileInclusion::default(),
                languages: LanguageFileSelections::default(),
            });
        }
        drop(ended);
        false
    };
    rebased.prepare_commit(&ends_under_other_rules)?;
    assert!(!rebased.owes_commit(&checked_out(&rebased)?));
    Ok(())
}

/// The rules a comparison read a commit under stay in force while those of the checkout are
/// recorded again unchanged, and end once those change.
#[test]
fn the_rules_of_a_comparison_stay_until_those_of_the_checkout_change() -> TestResult {
    let checkouts = LinkedWorktree::of(&[("first", COMMITTED), ("second", COMMITTED_NEXT)])?;
    let main = checkouts.whole_main()?;
    let head = checked_out(&main)?;
    let visible =
        |path: &str| SourceVisibility::default().with_force_include(vec![path.to_owned()]);
    let follow = |visibility: SourceVisibility| {
        main.expect_first_comparison(
            visibility,
            TextFileInclusion::default(),
            LanguageFileSelections::default(),
        );
    };
    let compared = || {
        main.expect_comparisons(CommitRules {
            limits: main.workspace_limits(),
            visibility: visible("src/excluded.rs"),
            inclusion: TextFileInclusion::default(),
            languages: LanguageFileSelections::default(),
        });
    };
    follow(SourceVisibility::default());
    compared();
    follow(SourceVisibility::default());
    main.prepare_commit(&|| false)?;
    compared();
    assert!(
        main.holds_commit(&head),
        "read under the rules compared last"
    );

    follow(visible("src/other.rs"));
    assert!(main.owes_commit(&head));
    main.prepare_commit(&|| false)?;
    assert!(main.holds_commit(&head));
    compared();
    assert!(
        main.owes_commit(&head),
        "read under the rules of the checkout"
    );
    Ok(())
}

/// Git holds the files of this checkout with other line endings than the checkout, so the
/// bytes in memory are not the committed ones.
#[test]
fn a_checkout_with_converted_line_endings_is_compared_from_memory() -> TestResult {
    let root = tempfile::tempdir()?;
    init(root.path());
    git(root.path(), &["config", "core.autocrlf", "true"]);
    let write = |files: &[(&str, &str)]| -> TestResult {
        for (path, text) in files {
            write_all(root.path(), &[(*path, text.replace('\n', "\r\n").as_str())])?;
        }
        Ok(())
    };
    for (message, files) in [("first", COMMITTED), ("second", COMMITTED_NEXT)] {
        write(files)?;
        commit_settled(root.path(), message, files.iter().map(|(path, _)| path));
    }
    let clean = published(root.path())?;
    let selection = serde_json::from_value(json!({"from": {"revision": "HEAD"}, "to": {}}))?;
    let answer = whole_change(root.path(), &selection, &clean, clean.workspace_limits())?;
    assert!(answer.changes.is_empty(), "{answer:?}");
    assert_eq!(clean.commits_in_memory(), 0, "no file is compared");

    for (path, text) in CRATE_ROOT_EDIT {
        write(&[(*path, text.ok_or("the edit writes the file")?)])?;
    }
    assert_memory_compares_as_built("converted line endings", &published(root.path())?)
}

/// Replacing a folder proves removal below it for commits and for the index.
#[cfg(unix)]
#[test]
fn a_folder_replaced_by_a_link_keeps_its_removed_declarations() -> TestResult {
    for gitlink in [false, true] {
        let fixture = Fixture::baseline(&[("a/x.rs", "pub fn f() {}\n")])?;
        let root = fixture.directory.path();
        fs::rename(root.join("a"), root.join("b"))?;
        fs::write(root.join("b/x.rs"), "pub fn changed() {}\n")?;
        if gitlink {
            let id = Repository::open(root)?.resolve("HEAD")?.commit_id();
            git(root, &["rm", "--cached", "a/x.rs"]);
            let entry = format!("160000,{id},a");
            git(root, &["update-index", "--add", "--cacheinfo", &entry]);
            git(root, &["add", "b"]);
        } else {
            std::os::unix::fs::symlink("b", root.join("a"))?;
            git(root, &["add", "-A"]);
        }
        git(root, &["commit", "-q", "-m", "replace folder"]);
        for to in [json!({"revision":"HEAD"}), json!({"cached":true})] {
            let answer = fixture.search(&json!({"change":{
                "from":{"revision":"baseline"}, "to":to
            }}))?;
            let rows = changes(&answer);
            assert!(
                rows.iter().any(|row| row.0 == "f" && row.1 == "removed"),
                "{rows:?}"
            );
            let reversed = fixture.search(&json!({"change":{
                "from":to, "to":{"revision":"baseline"}
            }}))?;
            assert!(
                changes(&reversed)
                    .iter()
                    .any(|row| row.0 == "f" && row.1 == "added")
            );
        }
    }
    Ok(())
}

/// Cargo target discovery below a replaced source folder sees an empty directory.
#[cfg(unix)]
#[test]
fn a_rust_source_link_ends_no_manifest_comparison() -> TestResult {
    for gitlink in [false, true] {
        let fixture = Fixture::baseline(&[
            (
                "crates/app/Cargo.toml",
                "[package]\nname = \"app\"\nversion = \"1.0.0\"\n",
            ),
            ("crates/app/src/lib.rs", "pub fn f() {}\n"),
        ])?;
        let root = fixture.directory.path();
        fs::rename(root.join("crates/app/src"), root.join("shared"))?;
        // An identical declaration under another path would be a move.
        fs::write(root.join("shared/lib.rs"), "pub fn changed() {}\n")?;
        if gitlink {
            let id = Repository::open(root)?.resolve("HEAD")?.commit_id();
            git(root, &["rm", "--cached", "crates/app/src/lib.rs"]);
            let entry = format!("160000,{id},crates/app/src");
            git(root, &["update-index", "--add", "--cacheinfo", &entry]);
        } else {
            std::os::unix::fs::symlink("../../shared", root.join("crates/app/src"))?;
            git(root, &["add", "crates/app/src"]);
        }
        fs::write(
            root.join("crates/app/Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"2.0.0\"\n",
        )?;
        git(root, &["add", "crates/app/Cargo.toml", "shared"]);
        git(root, &["commit", "-q", "-m", "change manifest"]);
        git(root, &["tag", "replaced"]);
        fs::write(
            root.join("crates/app/Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"3.0.0\"\n",
        )?;
        git(root, &["add", "crates/app/Cargo.toml"]);
        git(root, &["commit", "-q", "-m", "later checkout"]);
        for to in [json!({"revision":"replaced"}), json!({"cached":true})] {
            let answer = fixture.search(&json!({"change":{
                "from":{"revision":"baseline"}, "to":to
            }}))?;
            let rows = changes(&answer);
            assert!(
                rows.contains(&row("f", "removed", Some("crates/app/src/lib.rs"), None)),
                "{rows:?}"
            );
        }
    }
    Ok(())
}

/// Recorded gitlinks need no initialized child or child object to establish commit rows.
#[test]
fn submodule_commit_rows_use_the_outer_inventory_and_page_every_row() -> TestResult {
    let fixture = Fixture::baseline(&[("lib.rs", "pub fn kept() {}\n")])?;
    let root = fixture.directory.path();
    let old = "1111111111111111111111111111111111111111";
    let new = "2222222222222222222222222222222222222222";
    for number in 0..50 {
        let path = format!("vendor/child{number}");
        git(
            root,
            &["update-index", "--add", "--cacheinfo", "160000", old, &path],
        );
    }
    git(root, &["commit", "-qm", "record children"]);
    git(root, &["tag", "children"]);
    git(
        root,
        &[
            "update-index",
            "--cacheinfo",
            "160000",
            new,
            "vendor/child0",
        ],
    );
    git(root, &["update-index", "--force-remove", "vendor/child1"]);
    git(
        root,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "160000",
            new,
            "vendor/added",
        ],
    );
    git(root, &["commit", "-qm", "move children"]);
    let current = published(root)?;
    let mut kinds = Vec::new();
    for number in 1..=3 {
        let selection = serde_json::from_value(json!({
            "from": {"revision": "children"}, "to": {"revision": "HEAD"},
            "max_results": 1, "page": number,
        }))?;
        let answer = local_change(root, &selection, &current, fixture.limits)?;
        assert_eq!(answer.pagination.total, 3);
        assert_eq!(answer.pagination.pages, 3);
        assert_eq!(answer.changes.len(), 1);
        let row = &answer.changes[0];
        let child = row.submodule.as_ref().ok_or("child commit row")?;
        kinds.push(row.kind);
        let wire = serde_json::to_value(rift_protocol::change::ChangeToolResult::from(
            answer.clone(),
        ))?;
        assert_eq!(wire["changes"][0]["submodule"]["path"], child.path);
        match row.kind {
            ChangeKind::Added => {
                assert_eq!((&child.before, child.after.as_deref()), (&None, Some(new)));
            }
            ChangeKind::Removed => {
                assert_eq!((child.before.as_deref(), &child.after), (Some(old), &None));
            }
            ChangeKind::Modified => assert_eq!(
                (child.before.as_deref(), child.after.as_deref()),
                (Some(old), Some(new))
            ),
            ChangeKind::Unreadable => return Err("a readable child commit".into()),
        }
    }
    assert_eq!(
        kinds,
        [ChangeKind::Added, ChangeKind::Modified, ChangeKind::Removed]
    );
    Ok(())
}

/// What `root` publishes under its own configuration.
fn configured(root: &Path, limits: WorkspaceIndexLimits) -> TestResult<ReadService> {
    let configuration = crate::load_configuration(root)?;
    Ok(ReadService::build(
        root,
        limits,
        &SourceVisibility::from(&configuration.source),
        &TextFileInclusion::from(&configuration),
        HistoryConfiguration::default(),
    )?)
}

/// The folder need not match an include pattern; a visible file below it is sufficient.
#[test]
fn submodule_rows_apply_outer_rules_without_a_saved_side() -> TestResult {
    for (configuration, expected) in [
        ("[source]\ninclude = ['**/*.rs']\n", 1),
        ("[source]\ninclude = ['src/**', '**/*.{rs,py}']\n", 1),
        ("[source]\ninclude = ['vendor/*.rs']\n", 0),
        ("[source]\nexclude = ['vendor/**']\n", 0),
    ] {
        let fixture = Fixture::baseline(&[("rift.toml", configuration), ("lib.rs", "")])?;
        let root = fixture.directory.path();
        git(
            root,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                "160000",
                "1111111111111111111111111111111111111111",
                "vendor/child",
            ],
        );
        git(root, &["commit", "-qm", "record child"]);
        let current = configured(root, fixture.limits)?;
        let selection = serde_json::from_value(json!({
            "from": {"revision": "baseline"}, "to": {"revision": "HEAD"},
        }))?;
        let answer = whole_change(root, &selection, &current, fixture.limits)?;
        assert_eq!(answer.pagination.total, expected, "{configuration}");
        assert_eq!(answer.changes.len() as u64, expected);
    }
    Ok(())
}

/// No publication for the named checkout may leave its ignored gitlink visible.
#[test]
fn submodule_rows_apply_named_worktree_and_profile_rules_without_publication() -> TestResult {
    for profile in [false, true] {
        let configuration = if profile {
            "[profiles.docs]\nroot = 'docs'\n"
        } else {
            ""
        };
        let fixture = Fixture::baseline(&[("rift.toml", configuration), ("docs/own.py", "")])?;
        let root = fixture.directory.path();
        let path = if profile {
            "docs/vendor/lib"
        } else {
            "vendor/lib"
        };
        git(
            root,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                "160000",
                "1111111111111111111111111111111111111111",
                path,
            ],
        );
        git(root, &["commit", "-qm", "record child"]);
        let linked = tempfile::tempdir()?;
        git(
            root,
            &[
                "worktree",
                "add",
                "--detach",
                "-q",
                linked.path().to_str().ok_or("worktree path")?,
            ],
        );
        let rules = if profile {
            linked.path().join("docs/.gitignore")
        } else {
            linked.path().join(".gitignore")
        };
        fs::write(rules, "vendor/\n")?;
        let current = published(root)?;
        let side = |revision: &str| LocalState {
            revision: Some(revision.into()),
            worktree: Some(linked.path().to_string_lossy().into_owned()),
            profile: profile.then(|| "docs".into()),
            ..Default::default()
        };
        let answer = whole_change(
            root,
            &ChangeSelection {
                from: side("baseline"),
                to: side("HEAD"),
                ..Default::default()
            },
            &current,
            fixture.limits,
        )?;
        let wire = serde_json::to_string(&answer)?;
        assert!(!wire.contains("vendor"), "profile: {profile}: {wire}");
        assert_eq!(without_files(answer).pagination.total, 0, "{wire}");
    }
    Ok(())
}

/// A folder that became a submodule loses its own declarations. The saved files of the submodule
/// are none of the outer project, whichever side they are on.
#[test]
fn a_folder_replaced_by_a_submodule_is_compared_without_the_files_inside() -> TestResult {
    let fixture = Fixture::baseline(&[("a/x.rs", "pub fn own() {}\n")])?;
    let child = Fixture::baseline(&[("x.rs", "pub fn inner() {}\n")])?;
    let root = fixture.directory.path();
    git(root, &["rm", "-rq", "a"]);
    let origin = child.directory.path().to_str().ok_or("child path")?;
    let adding = ["-c", "protocol.file.allow=always", "submodule", "add", "-q"];
    git(root, &[&adding[..], &[origin, "a"]].concat());
    let current = published(root)?;
    for (from, to, declaration, submodule) in [
        (
            json!({"revision": "baseline"}),
            json!({}),
            "removed",
            "added",
        ),
        (
            json!({}),
            json!({"revision": "baseline"}),
            "added",
            "removed",
        ),
    ] {
        let selection = serde_json::from_value(json!({"from": from, "to": to}))?;
        let answer = local_change(root, &selection, &current, fixture.limits)?;
        let rows = serde_json::to_value(&answer.changes)?;
        assert_eq!(answer.changes.len(), 2, "{rows}");
        assert_eq!(rows[0]["kind"], declaration);
        assert_eq!(answer.changes[0].submodule, None);
        assert_eq!(rows[1]["kind"], submodule);
        assert_eq!(rows[1]["submodule"]["path"], "a");
    }
    Ok(())
}

/// Adds a submodule with the files `child` at `path` to `root`, without a commit.
fn add_child(root: &Path, child: &[(&str, &str)], path: &str) -> TestResult<PathBuf> {
    let child = Fixture::baseline(child)?;
    let origin = child.directory.path().to_str().ok_or("child origin")?;
    let adding = ["-c", "protocol.file.allow=always", "submodule", "add", "-q"];
    git(root, &[&adding[..], &["-f", origin, path]].concat());
    Ok(root.join(path))
}

/// Requires that no answer names the submodule `vendor/child` that a commit adds beside the
/// files `outer`: neither between two commits nor for the live files, and the same with nothing
/// checked out. `rules` is an ignore file in the checkout of the submodule, whose rules are
/// unknown without it.
fn assert_unnamed(
    outer: &[(&str, &str)],
    rules: Option<&str>,
    limits: WorkspaceIndexLimits,
) -> TestResult {
    let fixture = Fixture::baseline(outer)?;
    let root = fixture.directory.path();
    let child = add_child(root, &[("lib.rs", "pub fn inner() {}\n")], "vendor/child")?;
    git(root, &["commit", "-qm", "record child"]);
    if let Some(rules) = rules {
        fs::write(child.join(".gitignore"), rules)?;
    }
    for is_checked_out in [true, false] {
        if !is_checked_out {
            if rules.is_some() {
                break;
            }
            git(root, &["submodule", "deinit", "-q", "-f", "vendor/child"]);
        }
        let current = configured(root, limits)?;
        for to in [json!({"revision": "HEAD"}), json!({})] {
            let selection =
                serde_json::from_value(json!({"from": {"revision": "baseline"}, "to": to}))?;
            let answer = whole_change(root, &selection, &current, limits)?;
            let wire = serde_json::to_string(&answer)?;
            assert!(!wire.contains("vendor"), "{is_checked_out}: {wire}");
            assert_eq!(without_files(answer).pagination.total, 0, "{wire}");
        }
    }
    Ok(())
}

#[test]
fn a_submodule_whose_files_the_outer_ignore_file_hides_is_not_named() -> TestResult {
    for rules in ["vendor/child/*\n", "vendor/child/**\n"] {
        assert_unnamed(
            &[(".gitignore", rules)],
            None,
            WorkspaceIndexLimits::default(),
        )?;
    }
    Ok(())
}

#[test]
fn a_submodule_whose_files_a_source_pattern_excludes_is_not_named() -> TestResult {
    let configuration = "[source]\nexclude = ['vendor/child/*']\n";
    let outer = [("rift.toml", configuration)];
    assert_unnamed(&outer, None, WorkspaceIndexLimits::default())
}

/// A negated pattern leaves the folder itself open.
#[test]
fn a_submodule_excluded_beside_a_negated_pattern_is_not_named() -> TestResult {
    let configuration = "[source]\nexclude = ['vendor/**', '!own/**']\n";
    let outer = [("rift.toml", configuration)];
    assert_unnamed(&outer, None, WorkspaceIndexLimits::default())
}

#[test]
fn a_submodule_that_ignores_all_its_files_is_not_named() -> TestResult {
    assert_unnamed(
        &[("own.rs", "")],
        Some("*\n"),
        WorkspaceIndexLimits::default(),
    )
}

/// Rift cannot tell what such an ignore file hides, so its folder is left out.
#[test]
fn a_submodule_with_a_too_large_ignore_file_is_not_named() -> TestResult {
    let limits = WorkspaceIndexLimits::default().with_workspace_bounds(100, 4096)?;
    let rules = "# a comment\n".repeat(1000);
    assert_unnamed(&[("own.rs", "")], Some(&rules), limits)
}

/// An outer project and its submodule at `path`, whose checkout is returned beside it.
fn child_at(path: &str) -> TestResult<(Fixture, PathBuf)> {
    let outer = Fixture::baseline(&[("own.py", "def own(): pass\n")])?;
    let root = outer.directory.path();
    let inner = [
        ("inner.py", "def innerone(): return 1\n"),
        ("other.py", "def other(): return 1\n"),
    ];
    let child = add_child(root, &inner, path)?;
    commit_all(root, "record child");
    Ok((outer, child))
}

/// Git's index has no plain entry for a submodule with a conflict.
#[test]
fn a_submodule_with_a_conflict_stays_one() -> TestResult {
    let (fixture, child) = child_at("vendored/lib")?;
    let root = fixture.directory.path();
    let edited = |name: &str| {
        fs::write(child.join("inner.py"), format!("def {name}(): return 1\n"))?;
        commit_all(&child, name);
        commit_all(root, name);
        TestResult::Ok(())
    };
    git(root, &["checkout", "-q", "-b", "other"]);
    git(&child, &["checkout", "-q", "-b", "other"]);
    edited("theirs")?;
    git(root, &["checkout", "-q", "-"]);
    git(&child, &["checkout", "-q", "-"]);
    edited("ours")?;
    merge_conflict(root, "other");
    let current = published(root)?;
    let selection = serde_json::from_value(json!({"from": {"revision": "HEAD"}}))?;
    let answer = whole_change(root, &selection, &current, fixture.limits)?;
    assert_eq!(answer.pagination.total, 0, "{answer:?}");
    Ok(())
}

/// As for Git, such a submodule is deleted, and a file in its place is one of the project.
#[test]
fn a_submodule_without_its_folder_is_removed() -> TestResult {
    for replacement in [None, Some("pub fn replacement() {}\n")] {
        let (fixture, child) = child_at("lib.rs")?;
        let root = fixture.directory.path();
        fs::remove_dir_all(&child)?;
        if let Some(text) = replacement {
            fs::write(&child, text)?;
        }
        let current = published(root)?;
        let selection = serde_json::from_value(json!({"from": {"revision": "HEAD"}}))?;
        let answer = local_change(root, &selection, &current, fixture.limits)?;
        let (last, others) = answer.changes.split_last().ok_or("a removed submodule")?;
        assert_eq!(last.kind, ChangeKind::Removed);
        assert_eq!(last.submodule.as_ref().ok_or("child row")?.path, "lib.rs");
        assert_eq!(!others.is_empty(), replacement.is_some(), "{others:?}");
    }
    Ok(())
}

/// The saved child's HEAD belongs to the request, even without another outer publication.
#[test]
fn saved_submodule_head_is_read_on_the_request() -> TestResult {
    let (fixture, child) = child_at("vendored/lib")?;
    let root = fixture.directory.path();
    let current = published(root)?;
    fs::write(child.join("inner.py"), "def innertwo(): return 1\n")?;
    commit_all(&child, "rename child function");
    let head = Repository::open(&child)?.resolve("HEAD")?.commit_id();
    let selection = serde_json::from_value(json!({"from": {"revision": "HEAD"}}))?;
    let answer = local_change(root, &selection, &current, fixture.limits)?;
    assert_eq!(answer.pagination.total, 1);
    assert_eq!(
        answer.changes[0]
            .submodule
            .as_ref()
            .ok_or("child row")?
            .after
            .as_deref(),
        Some(head.as_str())
    );
    commit_all(root, "record new child head");
    let answer = whole_change(root, &selection, &current, fixture.limits)?;
    assert_eq!(answer.pagination.total, 0);
    Ok(())
}

/// An outer request reports the edited child, while declarations remain a child comparison.
#[test]
fn saved_submodule_edit_has_one_typed_row() -> TestResult {
    let (fixture, child) = child_at("vendored/lib")?;
    fs::write(child.join("inner.py"), "def innertwo(): return 1\n")?;
    let root = fixture.directory.path();
    let current = published(root)?;
    let selection = serde_json::from_value(json!({"from": {"revision": "HEAD"}}))?;
    let answer = super::local_change(root, &selection, (&current).into(), fixture.limits, &|| {
        false
    })?;
    assert_eq!(answer.pagination.total, 1);
    let row = &answer.changes[0];
    let child = row.submodule.as_ref().ok_or("edited child row")?;
    assert_eq!(child.path, "vendored/lib");
    assert!(child.edited_files);
    assert_eq!(child.before, child.after);
    assert_eq!(row.kind, ChangeKind::Modified);
    Ok(())
}

/// A child's ignored tracked edit establishes no visible change under either set of rules.
#[test]
fn saved_submodule_edits_obey_outer_and_child_ignore_rules() -> TestResult {
    for child_rules in [false, true] {
        let (fixture, child) = child_at("vendored/lib")?;
        let root = fixture.directory.path();
        let (rules, text) = if child_rules {
            (child.join(".gitignore"), "inner.py\n")
        } else {
            (root.join(".gitignore"), "vendored/lib/inner.py\n")
        };
        fs::write(rules, text)?;
        if child_rules {
            commit_all(&child, "child rules");
        }
        commit_all(root, "outer rules");
        fs::write(child.join("inner.py"), "def hiddenedit(): return 2\n")?;
        let current = published(root)?;
        let selection = serde_json::from_value(json!({"from": {"revision": "HEAD"}}))?;
        let answer = whole_change(root, &selection, &current, fixture.limits)?;
        assert_eq!(answer.pagination.total, 0, "child rules: {child_rules}");
    }
    Ok(())
}

/// Linked checkouts can have recorded gitlinks and empty, uninitialized child folders.
#[test]
fn a_submodule_that_is_not_checked_out_holds_the_recorded_commit() -> TestResult {
    let (fixture, _child) = child_at("vendored/lib")?;
    let root = fixture.directory.path();
    let linked = root.join("linked");
    git(
        root,
        &[
            "worktree",
            "add",
            "--detach",
            "-q",
            linked.to_str().ok_or("linked path")?,
        ],
    );
    let current = published(&linked)?;
    let selection = serde_json::from_value(json!({"from": {"revision": "HEAD"}}))?;
    let answer = whole_change(&linked, &selection, &current, fixture.limits)?;
    assert_eq!(answer.pagination.total, 0);
    let selection = serde_json::from_value(json!({"from": {"revision": "baseline"}}))?;
    let answer = local_change(&linked, &selection, &current, fixture.limits)?;
    let recorded = answer.changes[0].submodule.as_ref().ok_or("child row")?;
    assert_eq!(answer.pagination.total, 1);
    assert_eq!((&recorded.before, recorded.edited_files), (&None, false));
    assert!(
        recorded.after.is_some(),
        "the commit that Git's index records"
    );
    Ok(())
}

/// The child owns line-ending conversion, even when the outer attributes differ.
#[test]
fn saved_submodule_uses_child_attributes_before_reporting_an_edit() -> TestResult {
    let (fixture, child) = child_at("vendored/lib")?;
    let root = fixture.directory.path();
    fs::write(child.join(".gitattributes"), "*.py text eol=crlf\n")?;
    commit_all(&child, "child attributes");
    fs::write(root.join(".gitattributes"), "*.py -text\n")?;
    commit_all(root, "record attributes");
    fs::write(child.join("inner.py"), "def innerone(): return 1\r\n")?;
    let current = published(root)?;
    let selection = serde_json::from_value(json!({"from": {"revision": "HEAD"}}))?;
    let answer = whole_change(root, &selection, &current, fixture.limits)?;
    assert_eq!(answer.pagination.total, 0);
    Ok(())
}

/// The repository now standing at the child path supplies its own HEAD.
#[test]
fn saved_submodule_uses_a_replacement_repository_head() -> TestResult {
    let (fixture, child) = child_at("vendored/lib")?;
    let root = fixture.directory.path();
    let current = published(root)?;
    fs::rename(&child, root.join("retained"))?;
    fs::create_dir(&child)?;
    init(&child);
    fs::write(child.join("new.py"), "def replacement(): pass\n")?;
    commit_all(&child, "replacement");
    let head = Repository::open(&child)?.resolve("HEAD")?.commit_id();
    let selection = serde_json::from_value(json!({"from": {"revision": "HEAD"}}))?;
    let answer = local_change(root, &selection, &current, fixture.limits)?;
    assert_eq!(answer.pagination.total, 1);
    assert_eq!(
        answer.changes[0]
            .submodule
            .as_ref()
            .ok_or("child row")?
            .after
            .as_deref(),
        Some(head.as_str())
    );
    Ok(())
}

/// Preparing an outer commit keeps the ordinary-file inventory used by comparisons.
#[test]
fn submodule_presence_preserves_prepared_outer_commit_reuse() -> TestResult {
    let (fixture, _child) = child_at("vendored/lib")?;
    let root = fixture.directory.path();
    fs::write(root.join("own.py"), "def ownchanged(): pass\n")?;
    let current = published(root)?;
    let selection = serde_json::from_value(json!({"from": {"revision": "HEAD"}}))?;
    local_change(root, &selection, &current, fixture.limits)?;
    current.prepare_commit(&|| false)?;
    let comparison =
        Comparison::open(root, &selection, (&current).into(), fixture.limits, &|| {
            false
        })?;
    assert!(matches!(comparison.before.index, SideIndex::Held(_)));
    Ok(())
}

/// Without arguments `change` compares the live files with themselves.
#[test]
fn an_edited_submodule_is_no_change_between_the_same_live_files() -> TestResult {
    let (fixture, child) = child_at("vendored/lib")?;
    let root = fixture.directory.path();
    fs::write(child.join("inner.py"), "def innertwo(): return 1\n")?;
    let current = published(root)?;
    let selection = serde_json::from_value(json!({"from": {}, "to": {}}))?;
    let answer = whole_change(root, &selection, &current, fixture.limits)?;
    assert_eq!(answer.pagination.total, 0, "{answer:?}");
    Ok(())
}

/// A file that Git does not track counts from the publication that holds it.
#[test]
fn an_untracked_file_of_a_submodule_counts_once_it_is_published() -> TestResult {
    let (fixture, child) = child_at("vendored/lib")?;
    let root = fixture.directory.path();
    let before = published(root)?;
    fs::write(child.join("added.py"), "def added(): return 1\n")?;
    let after = published(root)?;
    let selection = serde_json::from_value(json!({"from": {"revision": "HEAD"}}))?;
    for (current, expected) in [(&before, 0), (&after, 1)] {
        let answer = local_change(root, &selection, current, fixture.limits)?;
        assert_eq!(answer.pagination.total, expected, "{answer:?}");
    }
    Ok(())
}

/// The answer from `HEAD` to the live files of an outer project with the files `outer` and a
/// submodule at `vendor/lib`, whose file is `edited`, once the folder `closed` got `mode`.
#[cfg(unix)]
fn compared_beside_closed_child(
    outer: &[(&str, &str)],
    edited: bool,
    closed: &str,
    mode: u32,
) -> TestResult<ChangeResult> {
    use std::os::unix::fs::PermissionsExt as _;

    let outer = Fixture::baseline(outer)?;
    let root = outer.directory.path();
    let child = add_child(root, &[("src/inner.py", OWN)], "vendor/lib")?;
    commit_all(root, "record child");
    if edited {
        fs::write(child.join("src/inner.py"), "def own(): return 2\n")?;
    }
    let folder = root.join(closed);
    fs::set_permissions(&folder, fs::Permissions::from_mode(mode))?;
    let selection = serde_json::from_value(json!({"from": {"revision": "HEAD"}}))?;
    let answer =
        published(root).and_then(|current| whole_change(root, &selection, &current, outer.limits));
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o755))?;
    Ok(answer?)
}

/// What is checked out in a closed folder is not known, so the folder is named, also where it
/// holds nothing but the submodule, or a file beside it.
#[cfg(unix)]
#[test]
fn a_closed_folder_of_a_submodule_is_named_once_and_only_when_the_rules_show_it() -> TestResult {
    let alone = [("own.py", OWN)];
    let beside = [("vendor/own.py", OWN)];
    let ignored = [(".gitignore", "vendor/\n")];
    for mode in [0o000, 0o444] {
        for closed in ["vendor/lib", "vendor"] {
            for (outer, edited) in [(&alone, false), (&alone, true), (&beside, true)] {
                let answer = compared_beside_closed_child(outer, edited, closed, mode)?;
                assert_eq!(answer.changes.len(), 1, "{mode:o}: {answer:?}");
                assert_eq!(unreadable_rows(&answer), [("folder", closed)], "{mode:o}");
            }
            let hidden = compared_beside_closed_child(&ignored, true, closed, mode)?;
            assert!(hidden.changes.is_empty(), "{mode:o}: {hidden:?}");
        }
    }
    Ok(())
}

/// A folder closed inside a submodule shows no edit there.
#[cfg(unix)]
#[test]
fn a_closed_folder_inside_a_submodule_is_no_edit_of_it() -> TestResult {
    for mode in [0o000, 0o444] {
        let answer =
            compared_beside_closed_child(&[("own.py", OWN)], false, "vendor/lib/src", mode)?;
        assert!(answer.changes.is_empty(), "{mode:o}: {answer:?}");
    }
    Ok(())
}

#[test]
fn a_broken_submodule_is_logged_once_and_only_when_the_rules_show_it() -> TestResult {
    for (rules, expected) in [("", 1), ("vendored/lib/*\n", 0)] {
        let (fixture, _child) = child_at("vendored/lib")?;
        let root = fixture.directory.path();
        fs::write(root.join(".gitignore"), rules)?;
        commit_all(root, "rules");
        let current = published(root)?;
        fs::write(root.join(".git/modules/vendored/lib/HEAD"), "no commit\n")?;
        let selection = serde_json::from_value(json!({"from": {"revision": "HEAD"}}))?;
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        for _ in 0..2 {
            let answer = whole_change(root, &selection, &current, fixture.limits)?;
            assert_eq!(answer.pagination.total, 0, "{answer:?}");
        }
        let records = drain.queued_records();
        let named = records
            .iter()
            .filter(|record| record.fields().contains("vendored"));
        assert_eq!(named.count(), expected, "{records:?}");
    }
    Ok(())
}

const OWN: &str = "def own(): return 1\n";

/// The answer from `from` to the live files, once `prepare` changed the checkout and the file
/// at `closed` was closed. The baseline commit holds `other.py`, with a settled time.
#[cfg(unix)]
fn compared_with_closed(
    from: &Value,
    closed: &str,
    prepare: impl FnOnce(&Path) -> TestResult,
) -> TestResult<ChangeResult> {
    use std::os::unix::fs::PermissionsExt as _;

    let fixture = Fixture::baseline(&[("other.py", OWN)])?;
    let root = fixture.directory.path();
    prepare(root)?;
    fs::set_permissions(root.join(closed), fs::Permissions::from_mode(0o000))?;
    let current = published(root)?;
    let selection = serde_json::from_value(json!({"from": from}))?;
    Ok(whole_change(root, &selection, &current, fixture.limits)?)
}

#[cfg(unix)]
fn edit_other(root: &Path) -> TestResult {
    let text = format!("{OWN}def more(): return 2\n");
    Ok(fs::write(root.join("other.py"), text)?)
}

/// An edit that cannot be read must not look like no change.
#[cfg(unix)]
#[test]
fn an_edited_file_that_cannot_be_read_has_a_row() -> TestResult {
    let head = json!({"revision": "HEAD"});
    let answer = compared_with_closed(&head, "other.py", edit_other)?;
    assert_eq!(answer.pagination.total, 1);
    let wire = serde_json::to_value(rift_protocol::change::ChangeToolResult::from(answer))?;
    let row = json!({"kind": "unreadable", "unreadable_file": "other.py"});
    assert_eq!(wire["changes"], json!([row]));
    let answer = compared_with_closed(&json!({}), "other.py", edit_other)?;
    assert_eq!(
        answer.pagination.total, 0,
        "the same live files: {answer:?}"
    );
    Ok(())
}

/// The log still names the file: its content is not read.
#[cfg(unix)]
#[test]
fn an_unchanged_file_that_cannot_be_read_has_no_row() -> TestResult {
    let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
    let head = json!({"revision": "HEAD"});
    let answer = compared_with_closed(&head, "other.py", |_| Ok(()))?;
    assert_eq!(answer.pagination.total, 0, "{answer:?}");
    let records = drain.queued_records();
    assert!(
        records
            .iter()
            .any(|record| record.operation() == "change.compare"
                && record.fields().contains("other.py")),
        "{records:?}"
    );
    Ok(())
}

/// Without a stat record that tells more than size and time, nothing shows the file unchanged.
#[cfg(unix)]
#[test]
fn a_closed_file_without_a_usable_stat_record_has_a_row() -> TestResult {
    let head = json!({"revision": "HEAD"});
    let minimal = compared_with_closed(&head, "other.py", |root| {
        git(root, &["config", "core.checkStat", "minimal"]);
        Ok(())
    })?;
    let zeroed = compared_with_closed(&head, "other.py", |root| {
        let blob = rift_history::fixture::hash_object(root, "other.py");
        let entry = format!("100644,{blob},other.py");
        git(root, &["update-index", "--cacheinfo", &entry]);
        Ok(())
    })?;
    for answer in [minimal, zeroed] {
        assert_eq!(answer.changes.len(), 1, "{answer:?}");
        assert_eq!(answer.changes[0].kind, ChangeKind::Unreadable);
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_new_file_that_cannot_be_read_is_added_and_an_ignored_one_is_not_named() -> TestResult {
    let head = json!({"revision": "HEAD"});
    let answer = compared_with_closed(&head, "fresh.py", |root| {
        Ok(fs::write(root.join("fresh.py"), OWN)?)
    })?;
    assert_eq!(answer.pagination.total, 1, "{answer:?}");
    assert_eq!(answer.changes[0].kind, ChangeKind::Added);
    let named = answer.changes[0].unreadable_file.as_deref();
    assert_eq!(named, Some("fresh.py"));
    let answer = compared_with_closed(&head, "other.py", |root| {
        edit_other(root)?;
        Ok(fs::write(root.join(".gitignore"), "other.py\n")?)
    })?;
    assert_eq!(answer.pagination.total, 1, "`.gitignore`: {answer:?}");
    assert!(!serde_json::to_string(&answer)?.contains("other.py"));
    Ok(())
}

/// Git's index records such a file, and not which content it has.
#[cfg(unix)]
#[test]
fn an_unreadable_file_that_git_holds_no_content_for_is_not_added() -> TestResult {
    let staged = json!({"cached": true});
    let conflicted = compared_with_closed(&staged, "other.py", |root| {
        git(root, &["checkout", "-q", "-b", "side"]);
        fs::write(root.join("other.py"), "def own(): return 20\n")?;
        commit_all(root, "edit side");
        git(root, &["checkout", "-q", "main"]);
        fs::write(root.join("other.py"), "def own(): return 300\n")?;
        commit_all(root, "edit main");
        merge_conflict(root, "side");
        Ok(())
    })?;
    let intended = compared_with_closed(&staged, "fresh.py", |root| {
        fs::write(root.join("fresh.py"), OWN)?;
        git(root, &["add", "--intent-to-add", "fresh.py"]);
        Ok(())
    })?;
    for (answer, named) in [(conflicted, "other.py"), (intended, "fresh.py")] {
        assert_eq!(answer.changes.len(), 1, "{answer:?}");
        assert_eq!(answer.changes[0].kind, ChangeKind::Unreadable, "{named}");
        assert_eq!(answer.changes[0].unreadable_file.as_deref(), Some(named));
    }
    Ok(())
}

/// A file that the rules of one state leave out is not one that the other state added.
#[cfg(unix)]
#[test]
fn an_unreadable_file_that_one_state_excludes_has_no_row() -> TestResult {
    const EXCLUDING: &str = "[profiles.docs.source]\nexclude = ['other.py']\n";
    let docs = json!({"revision": "HEAD", "profile": "docs"});
    for (rules, expected) in [("", vec!["other.py"]), (EXCLUDING, vec![])] {
        let answer = compared_with_closed(&docs, "other.py", |root| {
            let configuration = format!("[profiles.docs]\nroot = 'docs'\n{rules}");
            let files = [
                ("rift.toml", configuration.as_str()),
                ("docs/other.py", OWN),
            ];
            write_all(root, &files)?;
            commit_all(root, "declare a profile");
            edit_other(root)
        })?;
        let named = answer
            .changes
            .iter()
            .filter_map(|change| change.unreadable_file.as_deref())
            .collect::<Vec<_>>();
        assert_eq!(named, expected, "{answer:?}");
    }
    Ok(())
}

/// The index of a linked worktree shows its closed file unchanged, as that of the main checkout
/// does. Where its folder is closed on the other side, that folder is named in its place.
#[cfg(unix)]
#[test]
fn a_closed_file_of_a_linked_worktree_is_compared_by_what_is_known() -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;

    let checkouts = LinkedWorktree::of(&[("first", COMMITTED)])?;
    let linked = checkouts.whole()?.index().root().to_path_buf();
    fs::set_permissions(
        linked.join("pkg/lamp.py"),
        fs::Permissions::from_mode(0o000),
    )?;
    let main = checkouts.whole_main()?;
    let to = json!({"worktree": linked.to_str().ok_or("checkout")?});
    let selection = serde_json::from_value(json!({"from": {"revision": "HEAD"}, "to": to}))?;
    let limits = main.workspace_limits();
    let unchanged = whole_change(main.index().root(), &selection, &main, limits)?;
    assert_eq!(unchanged.pagination.total, 0, "{unchanged:?}");

    let folder = main.index().root().join("pkg");
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o000))?;
    let selection = serde_json::from_value(json!({"from": {}, "to": to}))?;
    let answer = checkouts.whole_main().and_then(|main| {
        Ok(local_change(
            main.index().root(),
            &selection,
            &main,
            limits,
        )?)
    });
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o755))?;
    let answer = answer?;
    assert_eq!(unreadable_rows(&answer), [("folder", "pkg")], "{answer:?}");
    Ok(())
}

/// The unreadable rows of `answer`, which must have no other one that names a file or folder.
#[cfg(unix)]
fn unreadable_rows(answer: &ChangeResult) -> Vec<(&str, &str)> {
    let rows = answer.changes.iter().filter_map(|change| {
        let folder = change.unreadable_folder.as_deref();
        let file = change.unreadable_file.as_deref();
        let named = folder
            .map(|path| ("folder", path))
            .or_else(|| file.map(|path| ("file", path)))?;
        assert_eq!(change.kind, ChangeKind::Unreadable, "{change:?}");
        Some(named)
    });
    rows.collect()
}

/// The answers from `HEAD` to the live files of the checkout that answers and to those of a
/// linked worktree, each after `prepare` changed it and its folder `pkg` got `mode`. `HEAD` holds
/// `files`.
#[cfg(unix)]
fn compared_with_closed_folder(
    files: &[&str],
    mode: u32,
    prepare: impl Fn(&Path) -> TestResult,
) -> TestResult<[ChangeResult; 2]> {
    use std::os::unix::fs::PermissionsExt as _;

    let files = files.iter().map(|path| (*path, OWN)).collect::<Vec<_>>();
    let fixture = Fixture::baseline(&files)?;
    let root = fixture.directory.path();
    let parent = tempfile::tempdir()?;
    let linked = parent.path().canonicalize()?.join("linked");
    let name = linked.to_str().ok_or("checkout")?;
    git(root, &["worktree", "add", "-q", "--detach", name, "HEAD"]);
    let compared = |checkout: &Path, to: Value| -> TestResult<ChangeResult> {
        prepare(checkout)?;
        let folder = checkout.join("pkg");
        fs::set_permissions(&folder, fs::Permissions::from_mode(mode))?;
        let selection = serde_json::from_value(json!({"from": {"revision": "HEAD"}, "to": to}))?;
        let answer = published(root)
            .and_then(|current| whole_change(root, &selection, &current, fixture.limits));
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o755))?;
        Ok(answer?)
    };
    Ok([
        compared(&linked, json!({"worktree": name}))?,
        compared(root, json!({}))?,
    ])
}

/// A folder that cannot be listed, and one whose files cannot be looked at, has one row. A
/// folder that is gone has none: its files were removed.
#[cfg(unix)]
#[test]
fn a_folder_that_cannot_be_read_has_one_row_and_a_removed_one_has_none() -> TestResult {
    let files = ["pkg/inner.py", "pkg/deep/more.py", "gone/old.py"];
    for mode in [0o000, 0o444] {
        let answers = compared_with_closed_folder(&files, mode, |root| {
            fs::write(root.join("pkg/inner.py"), "def own(): return 2\n")?;
            Ok(fs::remove_dir_all(root.join("gone"))?)
        })?;
        for answer in answers {
            let rows = unreadable_rows(&answer);
            assert_eq!(rows, [("folder", "pkg")], "{mode:o}: {answer:?}");
            let others = answer
                .changes
                .iter()
                .filter(|change| change.unreadable_folder.is_none());
            for change in others.clone() {
                assert_eq!(change.kind, ChangeKind::Removed, "{mode:o}: {change:?}");
                let wire = serde_json::to_string(change)?;
                assert!(wire.contains("gone/old.py"), "{mode:o}: {wire}");
            }
            assert!(others.count() > 0, "{mode:o}: {answer:?}");
        }
    }
    Ok(())
}

/// A closed folder that still names its files hides the state of the folders in it. It alone is
/// named, also where an ignore file that cannot be read there hides one of them.
#[cfg(unix)]
#[test]
fn a_closed_folder_is_named_in_place_of_the_folders_in_it() -> TestResult {
    let files = [
        "pkg/left/one.py",
        "pkg/private/key.py",
        "pkg/right/deep/two.py",
    ];
    for mode in [0o000, 0o444] {
        let answers = compared_with_closed_folder(&files, mode, |root| {
            Ok(fs::write(root.join("pkg/.gitignore"), "private/\n")?)
        })?;
        for answer in answers {
            let rows = unreadable_rows(&answer);
            assert_eq!(rows, [("folder", "pkg")], "{mode:o}: {answer:?}");
            let wire = serde_json::to_string(&answer)?;
            assert!(!wire.contains("private"), "{mode:o}: {wire}");
        }
    }
    Ok(())
}

/// The `:change` service warns once of each closed folder that `change` names, also where Git's
/// index alone names a file in it.
#[cfg(unix)]
#[test]
fn the_change_service_warns_of_each_closed_folder_that_change_names() -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;

    let fixture = Fixture::baseline(&[("old/left/one.py", OWN), ("old/right/two.py", OWN)])?;
    let root = fixture.directory.path();
    fs::create_dir(root.join("fresh"))?;
    fs::write(root.join("fresh/new.py"), OWN)?;
    git(root, &["add", "fresh/new.py"]);
    let closed = ["fresh", "old"];
    for folder in closed {
        fs::set_permissions(root.join(folder), fs::Permissions::from_mode(0o444))?;
    }
    let answer = fixture.search(&json!({"change": {"from": {"revision": "HEAD"}, "to": {}}}));
    for folder in closed {
        fs::set_permissions(root.join(folder), fs::Permissions::from_mode(0o755))?;
    }
    let answer = answer?;
    let named = answer.warnings.iter().map(|warning| match warning {
        ReadWarning::SourceUnavailable { unit, .. } => unit.as_ref().map(ToString::to_string),
        _ => None,
    });
    let expected = closed.map(|folder| {
        let unit = format!("rift://source?namespace=local&path={folder}");
        Some(unit)
    });
    assert_eq!(named.collect::<Vec<_>>(), expected);
    Ok(())
}

/// A folder is named only for a file in it that is compared and that the rules show.
#[cfg(unix)]
#[test]
fn a_closed_folder_without_a_compared_file_the_rules_show_is_not_named() -> TestResult {
    for rules in ["pkg/\n", "pkg/**\n"] {
        let answers = compared_with_closed_folder(&["pkg/inner.py"], 0o000, |root| {
            Ok(fs::write(root.join(".gitignore"), rules)?)
        })?;
        for answer in answers {
            let wire = serde_json::to_string(&answer)?;
            assert!(!wire.contains("pkg"), "{rules}: {wire}");
        }
    }
    let empty = |is_staged: bool| {
        compared_with_closed_folder(&["other.py"], 0o000, move |root| {
            fs::create_dir(root.join("pkg"))?;
            fs::write(root.join("pkg/fresh.py"), OWN)?;
            if is_staged {
                git(root, &["add", "pkg/fresh.py"]);
            }
            Ok(())
        })
    };
    for answer in empty(false)? {
        assert!(answer.changes.is_empty(), "{answer:?}");
    }
    for answer in empty(true)? {
        let rows = unreadable_rows(&answer);
        assert_eq!(rows, [("folder", "pkg")], "{answer:?}");
    }
    Ok(())
}

/// The kind and the path of each entry for a whole file, from `from` to the state `to`. The
/// total counts them beside the others.
fn file_changes(
    current: &ReadService,
    from: &str,
    to: &Value,
) -> TestResult<Vec<(ChangeKind, String)>> {
    let selection = serde_json::from_value(json!({"from": {"revision": from}, "to": to}))?;
    let (root, limits) = (current.index().root(), current.workspace_limits());
    let answer = super::local_change(root, &selection, current.into(), limits, &|| false)?;
    assert_eq!(answer.pagination.total, answer.changes.len() as u64);
    let files = answer.changes.iter().filter(|change| is_of_a_file(change));
    files
        .map(|change| {
            let side = change.after.as_ref().or(change.before.as_ref());
            let path = changed_path(&serde_json::to_value(side)?).ok_or("a path")?;
            Ok((change.kind, path))
        })
        .collect()
}

/// The entries for whole files from `baseline` to the saved files of `root`, which are the same
/// once these are committed.
fn files_since_baseline(root: &Path) -> TestResult<Vec<(ChangeKind, String)>> {
    let saved = file_changes(&published(root)?, "baseline", &json!({}))?;
    commit_all(root, "head");
    let committed = file_changes(&published(root)?, "baseline", &json!({"revision": "HEAD"}))?;
    assert_eq!(saved, committed, "saved and committed");
    Ok(saved)
}

/// Files of which no symbol changes: a path, its text and the edited one.
const EDITED_OUTSIDE_SYMBOLS: &[(&str, &str, &str)] = &[
    ("Dockerfile", "FROM alpine:3.19\n", "FROM alpine:3.20\n"),
    ("beacon.toml", "lit = 1\n", "lit = 1\ndark = \n"),
    (
        "build.gradle.kts",
        "plugins {\n    kotlin(\"jvm\") version \"2.0.0\"\n}\n",
        "plugins {\n    kotlin(\"jvm\") version \"2.0.1\"\n}\n",
    ),
    (
        "go.mod",
        "module beacon\n\ngo 1.22\n",
        "module beacon\n\ngo 1.23\n",
    ),
    // Keep a change outside the declaration even if the damaged function
    // header is recovered as a symbol in its own right.
    (
        "lamp.kt",
        "fun lit() = 1\n",
        "fun lit() = 1\n// draft\nfun g(\n",
    ),
    (
        "main.go",
        "package main\n\nfunc main() {\n\tprintln(1)\n}\n",
        "package main\n\nfunc main() {\n\tprintln(2)\n}\n",
    ),
    ("note.txt", "one\n", "two\n"),
    ("stmt.ts", "console.log(1);\n", "console.log(2);\n"),
];

#[test]
fn an_edited_file_without_a_changed_symbol_has_an_entry() -> TestResult {
    let before = EDITED_OUTSIDE_SYMBOLS
        .iter()
        .map(|(path, before, _)| (*path, *before))
        .collect::<Vec<_>>();
    let fixture = Fixture::baseline(&before)?;
    let root = fixture.directory.path();
    let mut expected = Vec::new();
    for (path, _, after) in EDITED_OUTSIDE_SYMBOLS {
        fs::write(root.join(path), after)?;
        expected.push((ChangeKind::Modified, (*path).to_owned()));
        let listed = file_changes(&published(root)?, "baseline", &json!({}))?;
        assert_eq!(listed, expected, "{path}");
    }
    assert_eq!(files_since_baseline(root)?, expected);
    Ok(())
}

/// The bytes of a file without text are compared too, and one written again with the same bytes
/// has no entry.
#[test]
fn an_added_a_removed_and_a_binary_file_have_an_entry() -> TestResult {
    let fixture = Fixture::baseline(&[
        ("gone.txt", "gone\n"),
        ("image.bin", "\0one"),
        ("kept.log", "kept\n"),
        ("same.bin", "\0same"),
        ("same.txt", "same\n"),
    ])?;
    let root = fixture.directory.path();
    fs::remove_file(root.join("gone.txt"))?;
    // The rules hide one file that Git tracks and one that it does not.
    let edited = [
        (".gitignore", "*.log\n"),
        ("fresh.txt", "fresh\n"),
        ("hidden.log", "hidden\n"),
        ("image.bin", "\0two"),
        ("same.bin", "\0same"),
        ("same.txt", "same\n"),
    ];
    write_all(root, &edited)?;
    let expected = [
        (ChangeKind::Added, ".gitignore".to_owned()),
        (ChangeKind::Added, "fresh.txt".to_owned()),
        (ChangeKind::Removed, "gone.txt".to_owned()),
        (ChangeKind::Modified, "image.bin".to_owned()),
    ];
    assert_eq!(files_since_baseline(root)?, expected);
    Ok(())
}

/// An edited symbol shows its own text. What differs outside the listed symbols is shown by the
/// entry of the file, which stands before theirs.
#[test]
fn an_edit_beside_the_listed_symbols_has_an_entry_for_the_file() -> TestResult {
    const BEFORE: &str =
        "import { a } from './a';\n\nexport function one(): number {\n  return a;\n}\n";
    let edited = BEFORE.replace("return a;", "return a + 1;");
    let grown = format!("{edited}\n\nexport function two(): number {{\n  return 2;\n}}\n");
    let imported = edited.replace("{ a }", "{ a, b }");
    for (after, files, symbols) in [(&edited, 0, 1), (&grown, 0, 2), (&imported, 1, 1)] {
        let fixture = Fixture::baseline(&[
            ("a.ts", "export const a = 1;\nexport const b = 2;\n"),
            ("app.ts", BEFORE),
        ])?;
        let root = fixture.directory.path();
        fs::write(root.join("app.ts"), after)?;
        let answer = {
            let current = published(root)?;
            let selection = serde_json::from_value(json!({"from": {"revision": "HEAD"}}))?;
            let limits = fixture.limits;
            super::local_change(root, &selection, (&current).into(), limits, &|| false)?
        };
        let is_of_a_file = answer.changes.iter().map(is_of_a_file).collect::<Vec<_>>();
        let expected = [vec![true; files], vec![false; symbols]].concat();
        assert_eq!(is_of_a_file, expected, "{after}: {answer:?}");
    }
    Ok(())
}

#[test]
fn punctuation_inside_an_unlisted_statement_is_a_file_change() -> TestResult {
    let source = |value, text| {
        format!("export function one() {{ return {value}; }}\nconsole.log(\"{text}\");\n")
    };
    let fixture = Fixture::baseline(&[("app.ts", &source(1, "a,b"))])?;
    let root = fixture.directory.path();
    fs::write(root.join("app.ts"), source(2, "ab"))?;
    let current = published(root)?;
    let selection = serde_json::from_value(json!({"from": {"revision": "HEAD"}}))?;
    let limits = fixture.limits;
    let answer = super::local_change(root, &selection, (&current).into(), limits, &|| false)?;
    assert_eq!(answer.changes.len(), 2, "{answer:?}");
    assert!(is_of_a_file(&answer.changes[0]));
    assert!(!is_of_a_file(&answer.changes[1]));
    Ok(())
}

/// Line endings that Git converts are no change of a file without symbols.
#[test]
fn a_text_file_is_compared_in_the_form_git_stores() -> TestResult {
    let fixture = Fixture::baseline(&[("go.mod", "module beacon\n"), ("note.txt", "one\n")])?;
    let root = fixture.directory.path();
    git(root, &["config", "core.autocrlf", "true"]);
    let converted = [("go.mod", "module beacon\r\n"), ("note.txt", "two\r\n")];
    write_all(root, &converted)?;
    let listed = file_changes(&published(root)?, "HEAD", &json!({}))?;
    assert_eq!(listed, [(ChangeKind::Modified, "note.txt".to_owned())]);
    Ok(())
}

/// No bytes are compared where Git runs a program of its own. The length that Git recorded tells
/// of an edit, and the log names a file that has it still.
#[test]
fn a_filtered_file_with_another_length_has_an_entry() -> TestResult {
    let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
    let attributes = (".gitattributes", "*.dat filter=other\n");
    let fixture = Fixture::baseline(&[
        attributes,
        ("long.dat", "one\n"),
        ("same.dat", "one\n"),
        ("other.dat", "one\n"),
    ])?;
    let root = fixture.directory.path();
    write_all(
        root,
        &[
            ("long.dat", "three\n"),
            ("same.dat", "two\n"),
            ("other.dat", "six\n"),
        ],
    )?;
    let listed = file_changes(&published(root)?, "HEAD", &json!({}))?;
    assert_eq!(listed, [(ChangeKind::Modified, "long.dat".to_owned())]);
    let warnings = compare_warnings(&mut drain);
    for name in ["same.dat", "other.dat"] {
        assert!(
            warnings.iter().any(|fields| fields.contains(name)),
            "{warnings:?}"
        );
    }
    Ok(())
}

/// The index of a checkout names no file that neither a language nor the text selection takes.
/// Such a file is there all the same, and an edited one has its entry.
#[test]
fn a_file_the_text_selection_leaves_out_is_not_removed() -> TestResult {
    let fixture = Fixture::baseline(&[
        ("gone.go", "package gone\n"),
        ("kept.go", "package kept\n"),
        ("main.go", "package main\n"),
        ("rift.toml", "[search.text]\ninclude = ['docs/**']\n"),
    ])?;
    let root = fixture.directory.path();
    fs::remove_file(root.join("gone.go"))?;
    fs::write(root.join("main.go"), "package other\n")?;
    let listed = file_changes(&configured(root, fixture.limits)?, "HEAD", &json!({}))?;
    let expected = [
        (ChangeKind::Removed, "gone.go".to_owned()),
        (ChangeKind::Modified, "main.go".to_owned()),
    ];
    assert_eq!(listed, expected);
    Ok(())
}

/// A binary file is read for the answer. One that is saved again meanwhile, a log for one, has
/// its entry whatever its bytes are then, and the comparison ends with the first attempt.
#[test]
fn a_binary_file_saved_during_a_comparison_has_an_entry() -> TestResult {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    let fixture = Fixture::baseline(&[("image.bin", "\0one")])?;
    let root = fixture.directory.path();
    let image = root.join("image.bin");
    fs::write(&image, "\0two")?;
    let current = published(root)?;
    let selection = serde_json::from_value(json!({"from": {"revision": "HEAD"}}))?;
    let saves = AtomicU64::new(0);
    // Each save has the committed bytes and a time of its own.
    let save_again = || {
        let seconds = 1_000 + saves.fetch_add(1, Ordering::SeqCst);
        let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(seconds);
        let file =
            fs::write(&image, "\0one").and_then(|()| fs::File::options().write(true).open(&image));
        file.and_then(|file| file.set_modified(modified)).is_err()
    };
    let reads = (&current).into();
    let answer = super::local_change(root, &selection, reads, fixture.limits, &save_again)?;
    assert_eq!(answer.changes.len(), 1, "{answer:?}");
    assert_eq!(answer.changes[0].kind, ChangeKind::Modified);
    assert!(is_of_a_file(&answer.changes[0]), "{answer:?}");
    Ok(())
}

#[test]
fn change_reads_an_edit_of_a_decomposed_source_under_the_composed_path() -> TestResult {
    let fixture = Fixture::baseline(&[("src/lib.rs", "pub fn kept() {}\n")])?;
    let root = fixture.directory.path();
    git(root, &["config", "core.precomposeUnicode", "false"]);
    let stored = root.join("cafe\u{301}.rs");
    fs::write(&stored, "pub fn beacon() -> u8 { 1 }\n")?;
    commit_all(root, "add source");
    fs::write(&stored, "pub fn beacon() -> u8 { 123 }\n")?;
    let answer = fixture.search(&json!({
        "change": {"from": {"revision": "HEAD"}, "to": {}}
    }))?;
    let path = "caf\u{e9}.rs".to_owned();
    assert_eq!(
        changes(&answer),
        [(
            "beacon".to_owned(),
            "modified".to_owned(),
            Some(path.clone()),
            Some(path)
        )]
    );
    Ok(())
}

/// Where a file system keeps a name in decomposed Unicode, the file is found by that name alone.
#[test]
fn a_binary_file_with_a_decomposed_name_is_compared() -> TestResult {
    let stored = "e\u{301}.bin";
    let fixture = Fixture::baseline(&[(stored, "\0one")])?;
    let root = fixture.directory.path();
    let head = |current: &ReadService| file_changes(current, "HEAD", &json!({}));
    assert!(head(&published(root)?)?.is_empty());
    fs::write(root.join(stored), "\0three")?;
    let edited = (ChangeKind::Modified, "\u{e9}.bin".to_owned());
    let current = published(root)?;
    assert_eq!(head(&current)?, [edited]);
    let reverse = serde_json::from_value(json!({"from": {}, "to": {"revision": "HEAD"}}))?;
    let answer = whole_change(root, &reverse, &current, fixture.limits)?;
    assert_eq!(answer.changes.len(), 1, "{answer:?}");
    assert_eq!(answer.changes[0].kind, ChangeKind::Modified);
    assert!(is_of_a_file(&answer.changes[0]));
    fs::write(root.join(".gitignore"), "*.bin\n")?;
    commit_all(root, "ignore binary files");
    fs::write(root.join(stored), "\0another edit")?;
    assert!(head(&published(root)?)?.is_empty());
    Ok(())
}

#[test]
fn binary_files_of_two_checkouts_are_compared() -> TestResult {
    let files = [("image.bin", "\0one"), ("same.bin", "\0one")];
    let fixture = Fixture::baseline(&files)?;
    let root = fixture.directory.path();
    let parent = tempfile::tempdir()?;
    let linked = parent.path().canonicalize()?.join("linked");
    let name = linked.to_str().ok_or("checkout")?;
    git(root, &["worktree", "add", "-q", "--detach", name, "HEAD"]);
    write_all(root, &files)?;
    write_all(&linked, &[("image.bin", "\0two"), ("same.bin", "\0one")])?;
    let selection = serde_json::from_value(json!({"to": {"worktree": name}}))?;
    let current = published(root)?;
    let answer = super::local_change(root, &selection, (&current).into(), fixture.limits, &|| {
        false
    })?;
    assert_eq!(answer.changes.len(), 1, "{answer:?}");
    assert_eq!(answer.changes[0].kind, ChangeKind::Modified);
    assert!(is_of_a_file(&answer.changes[0]), "{answer:?}");
    Ok(())
}

#[test]
fn stored_answers_capture_the_effective_settings_for_the_whole_comparison() -> TestResult {
    let checkouts = LinkedWorktree::of(&[
        ("first", &[("lib.rs", "pub fn lantern() {}\n")]),
        ("second", &[("lib.rs", "pub fn candle() {}\n")]),
    ])?;
    let checkout = captured(checkouts.whole_main()?)?;
    let linked = checkouts.whole()?;
    let path = checkout.reads.index().root();
    let other = linked.index().root();
    let selection: ChangeSelection = serde_json::from_value(
        json!({"from":{"revision":"HEAD~1","worktree":other},"to":{"revision":"HEAD","worktree":other}}),
    )?;
    let pair = CommitPair::capture(path, selection.clone(), checkout.clone(), SystemTime::now())?;
    let direct = whole_change(
        path,
        &selection,
        &checkout.reads,
        checkout.reads.workspace_limits(),
    )?;
    assert!(!direct.changes.is_empty());
    fs::write(other.join("rift.toml"), "[source]\nexclude=['lib.rs']\n")?;
    assert!(!pair.current());
    let answer = pair.build(&|_, _| Ok(()), &|| false)?;
    assert_eq!(answer.changes, direct.changes);
    let next = CommitPair::capture(path, selection, checkout.clone(), SystemTime::now())?;
    assert_ne!(pair.key, next.key);
    assert!(next.build(&|_, _| Ok(()), &|| false)?.changes.is_empty());
    assert!(pair.build(&|_, _| Ok(()), &|| true).is_err());
    Ok(())
}

#[test]
fn stored_answers_leave_partial_comparisons_out() -> TestResult {
    let root = contribution_fixture()?;
    let path = root.path();
    fs::write(path.join("short.rs"), "pub fn small() {}\n")?;
    fs::write(
        path.join("long.rs"),
        format!("pub fn large() {{ {} }}\n", " ".repeat(8192)),
    )?;
    commit_all(path, "two additions");
    let limits = WorkspaceIndexLimits::new(100, 4096, 65_536, 30)?;
    let checkout = captured(configured(path, limits)?)?;
    let selection =
        serde_json::from_value(json!({"from":{"revision":"HEAD~1"},"to":{"revision":"HEAD"}}))?;
    let pair = CommitPair::capture(path, selection, checkout, SystemTime::now())?;
    let answer = pair.build(&|_, _| Ok(()), &|| false)?;
    assert!(!answer.complete);
    assert!(!answer.warnings.is_empty());
    assert!(!answer.changes.is_empty());
    Ok(())
}

#[test]
fn stored_answers_check_submodules_for_each_change_page() -> TestResult {
    let (outer, child) = child_at("vendor/child")?;
    let root = outer.directory.path();
    fs::write(child.join("inner.py"), "def second(): pass\n")?;
    commit_all(&child, "second");
    fs::write(root.join("own.py"), "def another(): pass\n")?;
    commit_all(root, "move child");
    let selection: ChangeSelection =
        serde_json::from_value(json!({"from":{"revision":"HEAD~1"},"to":{"revision":"HEAD"}}))?;
    let pair = CommitPair::capture(
        root,
        selection.clone(),
        captured(published(root)?)?,
        SystemTime::now(),
    )?;
    let answer = pair.build(&|_, _| Ok(()), &|| false)?;
    // A cached page only needs the captured gitlinks. The containing tree
    // can disappear without changing what the live child makes visible.
    let tree = rift_history::fixture::tree_id(root, "HEAD:vendor");
    fs::remove_file(rift_history::fixture::loose_object(root, &tree))?;
    let page = || -> Result<_, RiftError> {
        let mut page = CommitPage::change(&selection)?;
        page.select(&answer);
        let links = std::mem::take(&mut page.submodules);
        Ok(page.finish(pair.submodules(links, &|| false)?))
    };
    assert!(
        page()?
            .changes
            .iter()
            .any(|change| change.submodule.is_some())
    );
    git(&child, &["rm", "--cached", "-q", "inner.py", "other.py"]);
    let after = page()?;
    assert_eq!(after.changes, answer.changes);
    Ok(())
}

#[test]
fn stored_answers_pin_names_and_preserve_the_change_page() -> TestResult {
    let directory = contribution_fixture()?;
    let root = directory.path().canonicalize()?;
    fs::write(
        root.join("lib.rs"),
        "pub fn lantern() {}\npub fn candle() {}\n",
    )?;
    commit_all(&root, "two functions");
    let mut checkout = captured(published(&root)?)?;
    let limits = checkout.reads.workspace_limits();
    let selection: ChangeSelection = serde_json::from_value(json!({
        "from":{"revision":"HEAD~1"}, "to":{"revision":"HEAD"}, "page":2, "max_results":1
    }))?;
    let capture =
        |current| CommitPair::capture(&root, selection.clone(), current, SystemTime::now());
    let pair = capture(checkout.clone())?;
    assert_eq!(pair.key, capture(checkout.clone())?.key);
    let answer = pair.build(&|_, _| Ok(()), &|| false)?;
    let mut page = CommitPage::change(&selection)?;
    page.select(&answer);
    let links = std::mem::take(&mut page.submodules);
    assert_eq!(
        page.finish(pair.submodules(links, &|| false)?),
        whole_change(&root, &selection, &checkout.reads, limits)?
    );
    checkout.configuration.source.respect_gitignore =
        !checkout.configuration.source.respect_gitignore;
    assert_ne!(pair.key, capture(checkout)?.key);
    Ok(())
}

#[test]
fn change_compares_the_surviving_stored_file_with_its_own_name() -> TestResult {
    let fixture = Fixture::baseline(&[("lib.rs", "pub fn kept() {}\n")])?;
    let root = fixture.directory.path();
    let stored = "cafe\u{301}.rs";
    let kept = "pub fn beacon() {}\n";
    fs::write(root.join(stored), kept)?;
    rift_history::fixture::commit_raw_paths(
        root,
        &[
            (b"lib.rs".as_slice(), "pub fn kept() {}\n"),
            (stored.as_bytes(), kept),
            ("café.rs".as_bytes(), "pub fn maple() {}\n"),
        ],
        "refs/heads/both",
    );
    for (from, to, kind) in [
        (json!({"revision":"both"}), json!({}), "removed"),
        (json!({}), json!({"revision":"both"}), "added"),
    ] {
        let answer = fixture.search(&json!({"change":{"from":from,"to":to}}))?;
        let changes = changes(&answer);
        let names: Vec<_> = changes
            .iter()
            .map(|change| (&*change.0, &*change.1))
            .collect();
        assert_eq!(names, [("maple", kind)]);
    }
    Ok(())
}
