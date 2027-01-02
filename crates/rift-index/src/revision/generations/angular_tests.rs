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

fn count(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<usize> {
    usize::try_from(row.get::<_, i64>(column)?).map_err(|_| rusqlite::Error::InvalidQuery)
}

const COMPONENTS: usize = super::SEED_BATCH_FILES + 1;

fn many_templates(root: &Path) -> Result<(WorkspaceIndex, RepositoryView)> {
    init(root);
    for id in 0..COMPONENTS {
        fs::write(
            root.join(format!("item{id}.ts")),
            component(&format!("./item{id}.html")),
        )?;
        fs::write(root.join(format!("item{id}.html")), HTML)?;
    }
    commit_all(root, "components");
    let index = WorkspaceIndex::build(
        root,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
    )?;
    let view = index
        .content_cache()
        .for_workspace(root)?
        .repository_view(&SymbolNamespace::Local, "policy")?
        .ok_or("repository")?;
    Ok((index, view))
}

#[test]
fn template_analysis_gives_saves_turns_after_reading_the_blobs() -> Result {
    let tmp = tempfile::tempdir()?;
    let (index, view) = many_templates(tmp.path())?;
    let revision = Repository::open(tmp.path())?.resolve("HEAD")?;
    let paths = super::RevisionPaths::build(tmp.path(), &SourceVisibility::default())?;
    let commits = super::CommitWindow::new(&view);
    let mut files = super::CommitFiles::default();
    let mut turns = 0;
    let templates = loop {
        if let Some(done) =
            index.commit_batch(&commits, None, &revision, &paths, &mut files, &|| false)?
        {
            break done;
        }
        if files.read == 2 * COMPONENTS {
            turns += 1;
        }
    };
    assert_eq!(templates.components.len(), COMPONENTS);
    assert_eq!(templates.angular.len(), COMPONENTS);
    assert!(
        turns >= 3,
        "component and target walks took only {turns} breaks"
    );
    Ok(())
}

fn save_and_search(index: &WorkspaceIndex, view: &RepositoryView) -> Result {
    use crate::repository_generation::{BusyWait, GenerationChange, GenerationFile, LexicalRows};

    let wait = BusyWait::new(&|| false);
    let mut checkout = view
        .stage((None, None), ("start", None), 1, &wait)?
        .ok_or("stage")?;
    let path = ProjectPath::new("saved.rs")?;
    let source = "pub fn savedbeacon() {}";
    let key = crate::test_capture(source);
    let rows = index.committed_lexical_rows(
        &[super::CommittedFile {
            path: &path,
            source,
            file_key: key.clone(),
            angular: false,
            executable: false,
        }],
        65_536,
        &|| false,
    )?;
    let saved = GenerationChange {
        path: &path,
        file: Some(GenerationFile {
            lexical: Some(LexicalRows::Encoded(&rows[&path])),
            ..GenerationFile::source(source, key, false)
        }),
    };
    assert!(checkout.replace(&[saved], index.revision(), &wait)?);
    assert!(checkout.expose_edit(&wait)?);
    let read = view
        .pin_edit(&index.tree_revision())?
        .ok_or("visible edit")?;
    let hits = read.search_lexical(
        &ParsedQuery::parse("savedbeacon")?,
        QueryPhase::Precise,
        None,
    )?;
    assert!(!hits.matches().is_empty());
    Ok(())
}

#[test]
fn a_save_is_searchable_while_commit_paths_and_template_links_are_private() -> Result {
    let tmp = tempfile::tempdir()?;
    let (index, view) = many_templates(tmp.path())?;
    let visibility = SourceVisibility::default();
    let oid = Repository::open(tmp.path())?.resolve("HEAD")?.commit_id();
    let mut saved = false;
    let mut linked = false;
    let mut between = || {
        assert!(view.commit(&oid)?.is_none());
        let (id, paths, links) = view.read("observe private commit", |db| {
            db.query_row(
                "SELECT coalesce(max(g.id),0),count(p.path),count(t.template)
                 FROM repo_stages s JOIN repo_generations g ON g.id=s.generation
                 LEFT JOIN repo_paths p ON p.generation=g.id
                 LEFT JOIN repo_component_templates t ON t.generation=g.id AND t.path=p.path
                 WHERE g.git_commit=?1",
                [&oid],
                |row| Ok((row.get::<_, i64>(0)?, count(row, 1)?, count(row, 2)?)),
            )
        })?;
        if paths != 0 {
            assert!(view.inventory(id, 2 * COMPONENTS).is_err());
        }
        if paths > 0 && paths < 2 * COMPONENTS && !saved {
            save_and_search(&index, &view).expect("search while a commit is staged");
            saved = true;
            return Ok(true);
        }
        if links > 0 && links < COMPONENTS {
            assert_eq!(paths, 2 * COMPONENTS);
            linked = true;
        }
        Ok(false)
    };
    crate::repository_generation::complete(index.seed_in_turns(
        &visibility,
        1,
        &view,
        || false,
        &mut between,
    ))?;
    assert!(saved, "no save turn between path writes");
    assert!(linked, "no save turn between template link writes");
    let head = view.commit(&oid)?.ok_or("published commit")?;
    assert_eq!(
        view.inventory(head.id, 2 * COMPONENTS)?.len(),
        2 * COMPONENTS
    );
    let counts = view.read("check all links and targets", |db| {
        db.query_row(
            "SELECT (SELECT count(*) FROM repo_component_templates WHERE generation=?1),
                    (SELECT count(*) FROM repo_paths WHERE generation=?1 AND angular)",
            [head.id],
            |row| Ok((count(row, 0)?, count(row, 1)?)),
        )
    })?;
    assert_eq!(counts, (COMPONENTS, COMPONENTS));
    Ok(())
}

#[test]
fn replacing_a_root_can_stop_between_link_removals_and_resume() -> Result {
    let tmp = tempfile::tempdir()?;
    let (index, view) = many_templates(tmp.path())?;
    let visibility = SourceVisibility::default();
    let seed = || index.seed_repository_generations(&visibility, 1, &view, &|| false);
    let first = seed()?.ok_or("first root")?;
    fs::remove_file(tmp.path().join("item0.ts"))?;
    commit_all(tmp.path(), "remove one owner");
    let oid = Repository::open(tmp.path())?.resolve("HEAD")?.commit_id();
    let links = || {
        view.read("check active template links", |db| {
            db.query_row(
                "SELECT count(*) FROM repo_template_links WHERE manifest=''",
                [],
                |row| count(row, 0),
            )
        })
    };
    let stopped = std::cell::Cell::new(false);
    let interrupted = crate::repository_generation::complete(index.seed_in_turns(
        &visibility,
        1,
        &view,
        || stopped.get(),
        &mut || {
            let remaining = links()?;
            if remaining > 0 && remaining < COMPONENTS {
                assert!(view.commit(&oid)?.is_none());
                assert_eq!(
                    view.inventory(first.id, 2 * COMPONENTS)?.len(),
                    2 * COMPONENTS
                );
                stopped.set(true);
            }
            Ok(false)
        },
    ))
    .expect_err("cancel during the reset");
    assert_eq!(
        interrupted.slug(),
        rift_error::errors::index::workspace_cancelled::SLUG
    );
    assert!(stopped.get());
    assert!(view.commit(&oid)?.is_none());
    let tip = seed()?.ok_or("new root")?;
    assert_eq!(view.commit(&oid)?, Some(tip.clone()));
    assert_eq!(links()?, COMPONENTS - 1);
    assert_eq!(
        view.inventory(tip.id, 2 * COMPONENTS)?.len(),
        2 * COMPONENTS - 1
    );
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
    let mut files = super::CommitFiles {
        admitted: view.generation_size(head.id)?,
        ..super::CommitFiles::default()
    };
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
    let commits = super::CommitWindow::new(view);
    let prior = (previous, head);
    let delta = loop {
        match index.commit_batch(
            &commits,
            Some(&prior),
            &revision,
            &paths,
            &mut files,
            &|| false,
        ) {
            Ok(None) => files.clear_replaced(&commits, &|| false)?,
            other => break other,
        }
    };
    view.read("stop counting instructions", |db| {
        db.progress_handler(0, None::<fn() -> bool>)
    })?;
    Ok((steps.load(Ordering::Relaxed), delta?.ok_or("templates")?))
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

fn remove_shared_owners(root: &Path) -> Result<(WorkspaceIndex, RepositoryView)> {
    init(root);
    fs::write(root.join("shared.html"), HTML)?;
    for i in 0..COMPONENTS {
        fs::write(root.join(format!("c{i}.ts")), component("./shared.html"))?;
    }
    commit_all(root, "shared template");
    let index = WorkspaceIndex::build(
        root,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
    )?;
    let view = index
        .content_cache()
        .for_workspace(root)?
        .repository_view(&SymbolNamespace::Local, "policy")?
        .ok_or("repository")?;
    index.seed_repository_generations(&SourceVisibility::default(), 2, &view, &|| false)?;
    for i in 0..COMPONENTS {
        fs::remove_file(root.join(format!("c{i}.ts")))?;
    }
    commit_all(root, "remove all owners");
    Ok((index, view))
}

fn owners(view: &RepositoryView) -> std::result::Result<usize, rift_error::RiftError> {
    view.read("check shared template owners", |db| {
        db.query_row(
            "SELECT count(*) FROM repo_template_links WHERE manifest='' AND template='shared.html'",
            [],
            |row| count(row, 0),
        )
    })
}

#[test]
fn shared_owners_leave_in_turns_before_the_template_lookup() -> Result {
    let tmp = tempfile::tempdir()?;
    let (index, view) = remove_shared_owners(tmp.path())?;
    let oid = Repository::open(tmp.path())?.resolve("HEAD")?.commit_id();
    let mut before_write = Vec::new();
    crate::repository_generation::complete(index.seed_in_turns(
        &SourceVisibility::default(),
        2,
        &view,
        || false,
        &mut || {
            let preparing = view.read("check private commit", |db| {
                db.prepare("SELECT 1 FROM repo_generations WHERE git_commit=?1")?
                    .exists([&oid])
            })?;
            let left = owners(&view)?;
            if !preparing && before_write.last() != Some(&left) {
                before_write.push(left);
                if (1..COMPONENTS).contains(&left) {
                    save_and_search(&index, &view).expect("search while owners leave");
                    return Ok(true);
                }
            }
            Ok(false)
        },
    ))?;
    assert_eq!(before_write.first(), Some(&COMPONENTS));
    assert_eq!(before_write.last(), Some(&0));
    assert!(
        before_write
            .windows(2)
            .all(|pair| pair[0] - pair[1] <= super::SEED_BATCH_FILES)
    );
    let tip = view.commit(&oid)?.ok_or("published")?;
    let angular = view.read("check the inherited page", |db| {
        db.query_row(
            "SELECT angular FROM repo_paths WHERE generation=?1 AND path='shared.html'",
            [tip.id],
            |row| row.get::<_, bool>(0),
        )
    })?;
    assert!(!angular);
    Ok(())
}

#[test]
fn restoring_pending_owners_yields_to_a_save_and_survives_another_stop() -> Result {
    let tmp = tempfile::tempdir()?;
    let (index, view) = remove_shared_owners(tmp.path())?;
    let visibility = SourceVisibility::default();
    let stop = std::cell::Cell::new(false);
    let cancel = || stop.get();
    crate::repository_generation::complete(index.seed_in_turns(
        &visibility,
        2,
        &view,
        cancel,
        &mut || {
            stop.set(owners(&view)? == 0);
            Ok(false)
        },
    ))
    .expect_err("stop after removing the links");
    assert_eq!(owners(&view)?, 0);
    // Reuse the published parent as the tip, without another removal.
    rift_history::fixture::git(tmp.path(), &["reset", "--hard", "HEAD^"]);
    stop.set(false);
    let retry = crate::repository_generation::complete(index.seed_in_turns(
        &visibility,
        2,
        &view,
        cancel,
        &mut || {
            if owners(&view)? == super::SEED_BATCH_FILES {
                save_and_search(&index, &view).expect("search during restoration");
                stop.set(true);
                return Ok(true);
            }
            Ok(false)
        },
    ));
    assert!(stop.get(), "all owners restored in one write turn");
    retry.expect_err("cancel after the save");
    index.seed_repository_generations(&visibility, 2, &view, &|| false)?;
    assert_eq!(owners(&view)?, COMPONENTS);
    Ok(())
}
