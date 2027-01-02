use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use rift_core::{ProjectPath, SourceVisibility, TextFileInclusion};
use rift_history::Repository;
use rift_history::fixture::{commit_all, commit_settled, init};
use rift_protocol::identity::SymbolNamespace;
use rift_ranking::{ParsedQuery, QueryPhase};

use crate::repository_generation::{HistoryMatch, RepositoryLexicalBounds, RepositoryView};
use crate::{WorkspaceIndex, WorkspaceIndexLimits};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const HTML: &str = r#"<p id="lamp"></p>"#;

fn component(target: &str) -> String {
    format!(
        "import {{ Component }} from '@angular/core';\n@Component({{ templateUrl: '{target}' }})\nexport class Beacon {{}}\n"
    )
}

fn sync(root: &Path) -> Result<(WorkspaceIndex, RepositoryView)> {
    sync_window(root, 16)
}

fn sync_window(root: &Path, commits: usize) -> Result<(WorkspaceIndex, RepositoryView)> {
    let visibility = SourceVisibility::default();
    let index = WorkspaceIndex::build(
        root,
        WorkspaceIndexLimits::default(),
        &visibility,
        &TextFileInclusion::default(),
    )?;
    assert!(index.publish_repository_generation(
        "policy",
        RepositoryLexicalBounds {
            unit_bytes_max: 65_536
        },
        false,
        None,
        (&visibility, commits),
        &|| false,
    )?);
    let view = index
        .content_cache()
        .repository_view(&SymbolNamespace::Local, "policy")?
        .ok_or("repository")?;
    Ok((index, view))
}

fn fill(index: &WorkspaceIndex, view: &RepositoryView) -> Result<u64> {
    let parses = &index.content_cache().html_parses;
    let before = parses.load(Ordering::Relaxed);
    let fill =
        index.fill_commit_history(&SourceVisibility::default(), view, (65_536, None), &|| {
            false
        })?;
    assert!(fill.unfilled.is_empty(), "{fill:?}");
    Ok(parses.load(Ordering::Relaxed) - before)
}

fn lamp(view: &RepositoryView, path: &str) -> Result<Vec<HistoryMatch>> {
    let read = view.pin_generation(view.head()?.ok_or("published")?.id)?;
    Ok(read.search_history(
        &ParsedQuery::parse("lamp")?,
        QueryPhase::Broad,
        Some(&ProjectPath::new(path)?),
    )?)
}

fn ordinary(view: &RepositoryView, path: &str, commit: &str) -> Result {
    let hits = lamp(view, path)?;
    let paragraph = hits
        .iter()
        .find(|hit| hit.declaration().qualified_name() == "p#lamp")
        .ok_or_else(|| format!("missing paragraph in {path}: {hits:?}"))?;
    assert_eq!(paragraph.commit(), commit);
    assert_eq!(
        paragraph.declaration().language().identity_segment(),
        "html"
    );
    Ok(())
}

#[test]
fn removed_component_and_template_keep_the_checkout_reading() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root);
    let html = root.join("view.html");
    let ts = root.join("view.ts");
    fs::write(&html, HTML)?;
    fs::write(&ts, component("./view.html"))?;
    commit_settled(root, "component", [&html, &ts]);
    let (index, view) = sync(root)?;
    let file = index
        .file(&ProjectPath::new("view.html")?)
        .ok_or("template")?;
    assert_eq!(file.syntax().language().identity_segment(), "html:angular");
    assert!(file.syntax().symbols().is_empty());
    assert_eq!(fill(&index, &view)?, 0);
    fs::remove_file(html)?;
    fs::remove_file(ts)?;
    commit_all(root, "remove both files");
    let (index, view) = sync(root)?;
    assert_eq!(fill(&index, &view)?, 1);
    assert!(lamp(&view, "view.html")?.is_empty());
    let rows = view.read("template declarations", |db| {
        db.query_row(
            "SELECT count(*) FROM repo_history_documents d
            JOIN repo_history_versions v ON v.id=d.version WHERE v.path='view.html'",
            [],
            |row| row.get::<_, i64>(0),
        )
    })?;
    assert_eq!(rows, 0);
    Ok(())
}

#[test]
fn deleting_only_the_component_makes_the_unchanged_html_declare_symbols() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root);
    fs::write(root.join("view.html"), HTML)?;
    fs::write(root.join("view.ts"), component("./view.html"))?;
    commit_all(root, "component");
    fs::remove_file(root.join("view.ts"))?;
    commit_all(root, "delete just the component");
    let plain = Repository::open(root)?.resolve("HEAD")?.commit_id();
    fs::remove_file(root.join("view.html"))?;
    commit_all(root, "remove the page");
    let (index, view) = sync(root)?;
    assert_eq!(fill(&index, &view)?, 2);
    ordinary(&view, "view.html", &plain)
}

#[test]
fn moving_template_url_changes_both_targets_even_when_the_checkout_serves_their_blobs() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root);
    let ts = root.join("view.ts");
    let pages = ["left.html", "right.html"].map(|name| root.join(name));
    for page in &pages {
        fs::write(page, HTML)?;
    }
    fs::write(&ts, component("./left.html"))?;
    commit_settled(root, "use left", &pages);
    let left = Repository::open(root)?.resolve("HEAD")?.commit_id();
    fs::write(&ts, component("./right.html"))?;
    commit_settled(root, "use right", [&ts]);
    let (index, view) = sync(root)?;
    assert_eq!(fill(&index, &view)?, 2);
    ordinary(&view, "right.html", &left)?;
    assert!(lamp(&view, "left.html")?.is_empty());
    assert_eq!(fill(&index, &view)?, 0);
    Ok(())
}

#[test]
fn unchanged_readings_reuse_rows_across_edits_and_multiple_owners() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root);
    let ts = root.join("view.ts");
    let html = root.join("view.html");
    fs::write(&html, HTML)?;
    commit_settled(root, "ordinary HTML", [&html]);
    let plain = Repository::open(root)?.resolve("HEAD")?.commit_id();
    fs::write(&ts, component("./view.html"))?;
    commit_all(root, "add a component");
    let (index, view) = sync(root)?;
    assert_eq!(fill(&index, &view)?, 1);
    ordinary(&view, "view.html", &plain)?;

    fs::write(root.join("other.rs"), "fn ordinary() {}")?;
    commit_all(root, "unrelated edit");
    fs::write(root.join("other.ts"), component("./view.html"))?;
    commit_all(root, "a second owner");
    fs::remove_file(ts)?;
    commit_all(root, "one owner remains");
    let (index, view) = sync(root)?;
    assert_eq!(fill(&index, &view)?, 0);
    ordinary(&view, "view.html", &plain)?;

    // Once the template leaves the checkout, all four commits share one
    // unfilled version. Publishing it parses the HTML just once.
    fs::remove_file(html)?;
    commit_all(root, "remove template");
    let (index, view) = sync(root)?;
    assert_eq!(fill(&index, &view)?, 1);
    ordinary(&view, "view.html", &plain)
}

#[test]
fn a_package_boundary_separates_an_unchanged_component_and_template() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root);
    fs::create_dir(root.join("markup"))?;
    fs::write(root.join("view.ts"), component("./markup/view.html"))?;
    commit_all(root, "component before template");
    fs::write(root.join("markup/view.html"), HTML)?;
    commit_all(root, "template appears");
    let manifest = root.join("markup/package.json");
    fs::write(&manifest, "{}")?;
    commit_all(root, "new package");
    let separated = Repository::open(root)?.resolve("HEAD")?.commit_id();
    fs::remove_file(manifest)?;
    commit_all(root, "shared package again");
    fs::remove_file(root.join("markup/view.html"))?;
    commit_all(root, "remove template");
    let (index, view) = sync(root)?;
    assert_eq!(fill(&index, &view)?, 3);
    ordinary(&view, "markup/view.html", &separated)
}

#[test]
fn same_blob_with_another_reading_cannot_answer_for_an_unfilled_version() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root);
    let html = root.join("view.html");
    fs::write(&html, HTML)?;
    commit_settled(root, "paragraph", [&html]);
    fs::write(&html, format!("{HTML}\n"))?;
    commit_settled(root, "same paragraph", [&html]);
    let latest = Repository::open(root)?.resolve("HEAD")?.commit_id();
    let (index, view) = sync(root)?;
    assert_eq!(fill(&index, &view)?, 1);

    // The second commit has no stored rows yet. The checkout still holds its
    // bytes, but cannot tell us whether it declared the paragraph.
    fs::write(root.join("view.ts"), component("./view.html"))?;
    commit_all(root, "turn the paragraph into a template");
    let (index, view) = sync(root)?;
    assert!(lamp(&view, "view.html")?.is_empty());
    assert_eq!(fill(&index, &view)?, 1);
    ordinary(&view, "view.html", &latest)
}

#[test]
fn the_oldest_commit_fills_the_plain_file_it_inherited_after_a_trim() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root);
    let html = root.join("view.html");
    fs::write(&html, HTML)?;
    commit_settled(root, "A: plain HTML", [&html]);
    let other = root.join("other.rs");
    fs::write(&other, "fn unrelated() {}")?;
    commit_settled(root, "B: inherit the file", [&other]);
    let oldest = Repository::open(root)?.resolve("HEAD")?.commit_id();
    let (index, view) = sync_window(root, 2)?;
    assert_eq!(fill(&index, &view)?, 0);
    let ts = root.join("view.ts");
    fs::write(&ts, component("./view.html"))?;
    commit_settled(root, "C: claim the template", [&ts]);
    let (index, view) = sync_window(root, 2)?;
    let inherited = view.commit(&oldest)?.ok_or("oldest")?.id;
    assert!(
        view.unfilled_versions()?.iter().any(|file| {
            file.generation == inherited && file.path == "view.html" && !file.angular
        })
    );
    assert_eq!(fill(&index, &view)?, 1);
    ordinary(&view, "view.html", &oldest)?;
    assert!(
        lamp(&view, "view.html")?
            .iter()
            .all(|hit| hit.generation() == inherited)
    );
    Ok(())
}

#[test]
fn trimming_keeps_filled_declarations_on_the_last_inheriting_commit() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root);
    let html = root.join("view.html");
    fs::write(&html, HTML)?;
    commit_settled(root, "plain HTML", [&html]);
    let other = root.join("other.rs");
    for name in ["first", "second"] {
        fs::write(&other, format!("fn {name}() {{}}"))?;
        commit_all(root, name);
    }
    let repo = Repository::open(root)?;
    let oldest = repo.resolve("HEAD")?.commit_id();
    let ts = root.join("view.ts");
    fs::write(&ts, component("./view.html"))?;
    commit_settled(root, "claim the template", [&ts, &other]);
    let tip = repo.resolve("HEAD")?.commit_id();
    let (index, view) = sync(root)?;
    assert_eq!(fill(&index, &view)?, 1);
    ordinary(&view, "view.html", &oldest)?;
    assert_eq!(
        view.retain_commits(&[oldest.clone(), tip].into_iter().collect())?,
        2
    );
    ordinary(&view, "view.html", &oldest)?;
    assert_eq!(fill(&index, &view)?, 0);
    assert!(crate::WorkspaceContentCache::compact_repository(root)?);
    ordinary(&view, "view.html", &oldest)?;
    assert_eq!(fill(&index, &view)?, 0);
    Ok(())
}

// Count SQLite instructions on the reader for the actual Git delta. Setup,
// initial publication, the independent history fill and writes are outside it.
fn lookup_steps(
    index: &WorkspaceIndex,
    view: &RepositoryView,
    previous: super::ResolvedRevision,
) -> Result<(usize, super::CommitTemplates)> {
    let head = view.commit(&previous.commit_id())?.ok_or("parent")?;
    let mut size = view.generation_size(head.id)?;
    let revision = Repository::open(index.root())?.resolve("HEAD")?;
    let paths = super::RevisionPaths::build(index.root(), &SourceVisibility::default())?;
    let steps = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&steps);
    view.read("count instructions", |db| {
        db.progress_handler(
            1,
            Some(move || {
                observed.fetch_add(1, Ordering::Relaxed);
                false
            }),
        )
    })?;
    let delta = index.commit_changes(
        &super::CommitWindow::new(view),
        Some(&(previous, head)),
        &revision,
        &paths,
        &mut size,
        &|| false,
    );
    view.read("stop counting instructions", |db| {
        db.progress_handler(0, None::<fn() -> bool>)
    })?;
    Ok((steps.load(Ordering::Relaxed), delta?.1))
}

#[test]
fn a_manifest_visits_only_current_references_crossing_its_boundary() -> Result {
    let measure = |n: usize| -> Result<usize> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        init(root);
        fs::create_dir(root.join("src"))?;
        fs::write(root.join("view.html"), HTML)?;
        fs::write(root.join("src/kept.ts"), component("../view.html"))?;
        for i in 0..n {
            fs::write(
                root.join(format!("src/c{i}.ts")),
                component(&format!("../old{i}.html")),
            )?;
        }
        commit_all(root, "point outside");
        for i in 0..n {
            fs::write(
                root.join(format!("src/c{i}.ts")),
                component("./inside.html"),
            )?;
        }
        commit_all(root, "move inside");
        let (index, view) = sync(root)?;
        let before = Repository::open(root)?.resolve("HEAD")?;
        fs::write(root.join("src/package.json"), "{}")?;
        commit_all(root, "new boundary");
        let (steps, edits) = lookup_steps(&index, &view, before)?;
        assert_eq!(edits.inherited.len(), 1);
        assert!(!edits.inherited[&ProjectPath::new("view.html")?]);
        Ok(steps)
    };
    let small = measure(4)?;
    let large = measure(128)?;
    assert!(
        small > 0 && large < 2 * small,
        "4 links: {small}, 128 links: {large}"
    );
    Ok(())
}

#[test]
fn one_surviving_component_answers_for_a_shared_template() -> Result {
    let measure = |n: usize| -> Result<usize> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        init(root);
        fs::write(root.join("view.html"), HTML)?;
        for i in 0..n {
            fs::write(root.join(format!("c{i}.ts")), component("./view.html"))?;
        }
        commit_all(root, "share one file");
        let (index, view) = sync(root)?;
        let before = Repository::open(root)?.resolve("HEAD")?;
        fs::remove_file(root.join("c0.ts"))?;
        commit_all(root, "remove the first owner");
        let (steps, edits) = lookup_steps(&index, &view, before)?;
        assert!(edits.inherited.is_empty());
        Ok(steps)
    };
    let small = measure(4)?;
    let large = measure(128)?;
    assert!(
        small > 0 && large < 2 * small,
        "4 owners: {small}, 128 owners: {large}"
    );
    Ok(())
}

#[test]
fn two_kept_commits_bound_lookups_without_compaction() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root);
    fs::write(root.join("view.html"), HTML)?;
    let ts = root.join("view.ts");
    fs::write(&ts, component("./view.html"))?;
    commit_all(root, "first component");
    let (index, view) = sync_window(root, 2)?;
    let repo = Repository::open(root)?;
    let mut early = 0;
    for i in 1..=16 {
        let before = repo.resolve("HEAD")?;
        fs::write(&ts, format!("{}// edit {i}\n", component("./view.html")))?;
        commit_all(root, "edit the component");
        if i == 3 || i == 16 {
            let (steps, edits) = lookup_steps(&index, &view, before)?;
            assert!(edits.inherited.is_empty());
            if i == 3 {
                early = steps;
            } else {
                assert!(
                    early > 0 && steps < 2 * early,
                    "third edit: {early}, sixteenth: {steps}"
                );
            }
        }
        index.seed_repository_generations(&SourceVisibility::default(), 2, &view, &|| false)?;
    }
    Ok(())
}
