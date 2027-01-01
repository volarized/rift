use rift_core::FileKey;
use std::collections::BTreeSet;
use std::path::Path;

use rift_core::{ProjectPath, SourceVisibility, TextFileInclusion};
use rift_history::fixture::{commit_all, commit_settled, git, init};
use rift_protocol::identity::SymbolNamespace;
use rift_ranking::{ParsedQuery, QueryPhase};
use rusqlite::{Connection, params};

use super::{
    GenerationChange, GenerationFile, GenerationHead, LexicalRows, PublishResult, RepositoryView,
};
use crate::WorkspaceContentCache;

type TestResult = Result<(), Box<dyn std::error::Error>>;
fn context() -> &'static std::sync::Arc<rift_analysis::StaticReplayContext> {
    static CONTEXT: std::sync::LazyLock<std::sync::Arc<rift_analysis::StaticReplayContext>> =
        std::sync::LazyLock::new(|| {
            std::sync::Arc::new(rift_analysis::StaticReplayContext {
                language: rift_syntax::ShippedLanguage::JavaScript,
                bytes: std::sync::Arc::from(b"resolver inputs".as_slice()),
            })
        });
    &CONTEXT
}

fn view(root: &Path, policy: &str) -> Result<RepositoryView, Box<dyn std::error::Error>> {
    WorkspaceContentCache::default()
        .for_workspace(root)?
        .repository_view(&SymbolNamespace::Local, policy)?
        .ok_or_else(|| "missing repository".into())
}
fn put<'a>(path: &'a ProjectPath, text: &'a str) -> GenerationChange<'a> {
    put_key(path, text, crate::test_capture(text))
}
fn put_key<'a>(path: &'a ProjectPath, text: &'a str, key: FileKey) -> GenerationChange<'a> {
    GenerationChange {
        path,
        file: Some(GenerationFile {
            source: text,
            source_key: key,
            executable: false,
            angular: false,
            lexical: Some(LexicalRows::Encoded(b"[]")),
            lexical_context: Some("[true,false,false,null]".to_owned()),
            semantic: Some((context(), b"shared semantic facts")),
        }),
    }
}
fn published(result: PublishResult) -> GenerationHead {
    let PublishResult::Published(head) = result else {
        panic!("write conflicted")
    };
    head
}

fn add_detached_worktree(root: &Path, linked: &Path) -> TestResult {
    git(
        root,
        &[
            "worktree",
            "add",
            "--detach",
            linked.to_str().ok_or("fixture path")?,
        ],
    );
    Ok(())
}

fn remove_worktree(root: &Path, linked: &Path) -> TestResult {
    git(
        root,
        &["worktree", "remove", linked.to_str().ok_or("fixture path")?],
    );
    Ok(())
}

#[test]
fn removal_round_three_device_changes_keep_the_same_registration() -> TestResult {
    let directory = Path::new("worktrees/agent-a");
    let created = std::time::UNIX_EPOCH + std::time::Duration::from_nanos(123);
    let first = super::linked_id((16_777_232, 71), directory, created)?;
    let mounted = super::linked_id((16_777_240, 71), directory, created)?;
    assert_eq!(
        first, mounted,
        "a remount must preserve the checkout's identity"
    );
    assert_ne!(
        first,
        super::linked_id((16_777_232, 72), directory, created)?
    );
    assert_ne!(
        first,
        super::linked_id((16_777_232, 71), directory, std::time::UNIX_EPOCH)?
    );
    assert_ne!(
        first,
        super::linked_id((16_777_232, 71), Path::new("worktrees/codex-1"), created)?
    );
    Ok(())
}

#[test]
fn concurrent_openers_share_one_key_until_git_recreates_the_checkout() -> TestResult {
    let parent = tempfile::tempdir()?;
    let git = parent.path().join("agent-a");
    let register = || -> std::io::Result<()> {
        std::fs::create_dir(&git)?;
        std::fs::write(git.join("commondir"), "../..")
    };
    register()?;
    let first = std::thread::scope(|scope| {
        let other = scope.spawn(|| super::linked_numbers(&git));
        let first = super::linked_numbers(&git)?;
        assert_eq!(other.join().expect("second opener")?, first);
        Ok::<_, std::io::Error>(first)
    })?;
    std::fs::write(git.join("gitdir"), "agent-a/.git")?;
    assert_eq!(super::linked_numbers(&git)?, first);
    std::fs::rename(&git, parent.path().join("codex-1"))?;
    register()?;
    assert_ne!(super::linked_numbers(&git)?, first);
    Ok(())
}

#[test]
fn project_keys_keep_case_on_a_case_insensitive_volume() {
    let key = |project: &str| super::project_key(Path::new(project));
    assert_ne!(key("Docs"), key("docs"));
    assert_ne!(key("docs/api"), key("docsapi"));
}

#[test]
fn removal_round_three_the_project_key_is_stable_across_rust_releases() {
    #[cfg(unix)]
    let expected = 0x46b4_2b42_29cd_7a39_c564_e780_bb66_5a8b;
    #[cfg(windows)]
    let expected = 0x26fd_5abc_ffc4_c630_c335_797b_1f9b_3559;
    assert_eq!(super::project_key(Path::new("docs")), expected);
    assert_ne!(super::project_key(Path::new("Docs")), expected);
}

#[test]
fn removal_round_three_a_new_checkout_with_the_same_name_gets_a_new_registration() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    init(root);
    std::fs::write(root.join("lib.rs"), "pub fn example() {}")?;
    commit_all(root, "add source");
    let linked = root.join("agent-a");
    add_detached_worktree(root, &linked)?;
    let before = view(&linked, "index")?.registration;
    remove_worktree(root, &linked)?;
    add_detached_worktree(root, &linked)?;
    assert_ne!(before, view(&linked, "index")?.registration);
    Ok(())
}

#[test]
fn removal_round_two_a_standalone_build_leaves_existing_checkout_state_untouched() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    init(root);
    std::fs::write(root.join("lib.rs"), "pub fn example() {}")?;
    commit_all(root, "add source");
    let linked = root.join("agent-a");
    add_detached_worktree(root, &linked)?;
    let local = linked.join(".rift");
    std::fs::create_dir(&local)?;
    #[cfg(unix)]
    std::fs::File::open(&local)?.set_modified(std::time::SystemTime::UNIX_EPOCH)?;
    let listed = std::fs::metadata(&local)?.modified()?;
    let _index = crate::WorkspaceIndex::build(
        &linked,
        crate::WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
    )?;
    assert_eq!(std::fs::metadata(&local)?.modified()?, listed);
    std::fs::remove_dir(&local).expect("Git can remove the listed folder after a cold build");
    Ok(())
}

#[test]
fn a_cold_capture_replaces_postings_when_only_the_files_framework_context_changed() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root);
    std::fs::write(root.join("package.json"), r#"{"name":"fixture"}"#)?;
    std::fs::write(
        root.join("component.ts"),
        "import {Component} from '@angular/core'; @Component({templateUrl:'./view.html'}) export class View {}",
    )?;
    std::fs::write(root.join("view.html"), "<p>{{ title | uppercase }}</p>")?;
    commit_all(root, "base");
    let visibility = SourceVisibility::default();
    let build = || {
        crate::WorkspaceIndex::build(
            root,
            crate::WorkspaceIndexLimits::default(),
            &visibility,
            &TextFileInclusion::default(),
        )
    };
    let store = view(root, "context")?;
    let path = ProjectPath::new("view.html")?;
    build()?.publish_repository_generation(
        "context",
        super::RepositoryLexicalBounds {
            unit_bytes_max: 65_536,
        },
        false,
        None,
        (&visibility, 1),
        &|| false,
    )?;
    let before = store.head()?.expect("first checkout");
    let original = store.inventory(before.id, 32)?;
    assert!(original[&path].lexical_context.is_some());

    std::fs::write(root.join("component.ts"), "export class View {}")?;
    build()?.publish_repository_generation(
        "context",
        super::RepositoryLexicalBounds {
            unit_bytes_max: 65_536,
        },
        false,
        None,
        (&visibility, 1),
        &|| false,
    )?;
    let after = store.head()?.expect("cold checkout after component change");
    let current = store.inventory(after.id, 32)?;
    assert_eq!(original[&path].file_key, current[&path].file_key);
    assert_ne!(
        original[&path].lexical_context,
        current[&path].lexical_context
    );
    // The changed context republishes the path's projection in the new generation.
    let republished = store.read("count republished paths", |db| {
        db.query_row(
            "SELECT count(*) FROM repo_paths WHERE generation=?1 AND path=?2 AND lexical IS NOT NULL",
            params![after.id, path.as_str()],
            |r| r.get::<_, u32>(0),
        )
    })?;
    assert_eq!(republished, 1);
    assert_eq!(current, {
        WorkspaceContentCache::compact_repository(root)?;
        store.inventory(after.id, 32)?
    });
    Ok(())
}

/// A publication over the checkout the store already holds writes only the paths the
/// caller names as changed, and reaches the inventory a cold publication of the same tree
/// reaches. A lockfile search leaves out stays in both inventories by its file key.
#[test]
fn a_changed_path_publication_matches_a_cold_publication_of_the_same_tree() -> TestResult {
    let bounds = super::RepositoryLexicalBounds {
        unit_bytes_max: 65_536,
    };
    let visibility = SourceVisibility::default();
    let lock = r#"{"lockfileVersion":3,"packages":{}}"#;
    let tree = |root: &Path, opened: &str| -> TestResult {
        init(root);
        std::fs::write(root.join("package.json"), r#"{"name":"beacon"}"#)?;
        std::fs::write(root.join("package-lock.json"), lock)?;
        std::fs::write(root.join("open.ts"), opened)?;
        std::fs::write(root.join("close.ts"), "export function close() {}\n")?;
        commit_all(root, "base");
        Ok(())
    };
    let build = |root: &Path| {
        crate::WorkspaceIndex::build(
            root,
            crate::WorkspaceIndexLimits::default(),
            &visibility,
            &TextFileInclusion::default(),
        )
    };
    let publish =
        |index: &crate::WorkspaceIndex,
         profile: &str,
         changed: Option<(&crate::WorkspaceRevision, &BTreeSet<ProjectPath>)>| {
            index.publish_repository_generation(
                profile,
                bounds,
                false,
                changed,
                (&visibility, 1),
                &|| false,
            )
        };

    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("edited");
    std::fs::create_dir(&root)?;
    tree(&root, "export function open() {}\n")?;
    let first = build(&root)?;
    assert!(publish(&first, "changed", None)?);
    let store = view(&root, "changed")?;
    let before = store.head()?.expect("first checkout");
    let original = store.inventory(before.id, 32)?;
    let lockfile = ProjectPath::new("package-lock.json")?;
    assert_eq!(
        store
            .file(before.id, &lockfile)?
            .map(|stored| stored.source)
            .as_deref(),
        Some(lock)
    );

    let edited = "export function open(): number { return 1; }\n";
    std::fs::write(root.join("open.ts"), edited)?;
    let second = build(&root)?;
    let opened = ProjectPath::new("open.ts")?;
    let changed = BTreeSet::from([opened.clone()]);
    assert!(publish(
        &second,
        "changed",
        Some((first.revision(), &changed))
    )?);
    let after = store.head()?.expect("edited checkout");
    assert_ne!(after.id, before.id);
    assert_eq!(after.commit, before.commit);
    assert_ne!(after.revision, before.revision);
    let current = store.inventory(after.id, 32)?;
    assert_ne!(current[&opened].file_key, original[&opened].file_key);
    let close = ProjectPath::new("close.ts")?;
    assert_eq!(current[&close], original[&close]);

    assert!(publish(&build(&root)?, "cold", None)?);
    let cold = view(&root, "cold")?;
    let cold_head = cold.head()?.expect("cold checkout");
    // The two roots are unversioned, so each keys a file by its own stat record: they
    // agree on the paths and on everything each stores for them except the keys, which
    // the stored semantic replay records.
    let cold_inventory = cold.inventory(cold_head.id, 32)?;
    assert!(current.keys().eq(cold_inventory.keys()));
    for (path, entry) in &current {
        assert_eq!(
            entry.lexical_context, cold_inventory[path].lexical_context,
            "{path}"
        );
        let stored = store.file(after.id, path)?.expect("stored warm file");
        let cold_stored = cold.file(cold_head.id, path)?.expect("stored cold file");
        assert_eq!(
            stored.semantic.is_some(),
            cold_stored.semantic.is_some(),
            "{path}"
        );
        assert_eq!(
            stored_rows(Some(stored)),
            stored_rows(Some(cold_stored)),
            "{path}"
        );
    }
    Ok(())
}

/// A switch between branches moves `HEAD` and the files that differ. The publication that
/// names them writes their rows alone, and serves what one of the whole tree serves.
#[test]
fn a_switch_writes_the_files_that_differ_between_the_branches() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root);
    for name in ["edited", "kept", "removed"] {
        std::fs::write(
            root.join(format!("{name}.rs")),
            format!("pub fn {name}() {{}}\n"),
        )?;
    }
    // Settled, the file no switch writes names its blob in every build below. Where the racy
    // rule counts whole seconds, it would else be keyed by its stat until Git wrote a later
    // index.
    commit_settled(root, "base", ["kept.rs"]);
    git(root, &["switch", "-q", "-c", "feature"]);
    std::fs::write(root.join("edited.rs"), "pub fn edited_on_feature() {}\n")?;
    std::fs::write(root.join("added.rs"), "pub fn added() {}\n")?;
    std::fs::remove_file(root.join("removed.rs"))?;
    commit_all(root, "change the sources");
    git(root, &["switch", "-q", "main"]);

    let bounds = super::RepositoryLexicalBounds {
        unit_bytes_max: 65_536,
    };
    let visibility = SourceVisibility::default();
    let build = || {
        crate::WorkspaceIndex::build(
            root,
            crate::WorkspaceIndexLimits::default(),
            &visibility,
            &TextFileInclusion::default(),
        )
    };
    let publish =
        |index: &crate::WorkspaceIndex,
         policy: &str,
         changed: Option<(&crate::WorkspaceRevision, &BTreeSet<ProjectPath>)>| {
            index.publish_repository_generation(
                policy,
                bounds,
                false,
                changed,
                (&visibility, 1),
                &|| false,
            )
        };
    let differing = ["added.rs", "edited.rs", "removed.rs"]
        .into_iter()
        .map(ProjectPath::new)
        .collect::<Result<BTreeSet<_>, _>>()?;
    let mut served = build()?;
    assert!(publish(&served, "switched", None)?);
    let store = view(root, "switched")?;
    for branch in ["feature", "main"] {
        git(root, &["switch", "-q", branch]);
        let index = build()?;
        assert!(publish(
            &index,
            "switched",
            Some((served.revision(), &differing))
        )?);
        let head = store.head()?.expect("switched checkout");
        let commit = rift_history::Repository::open(root)?.resolve("HEAD")?;
        assert_eq!(head.commit, Some(commit.commit_id()), "{branch}");
        let written = store.read("read written paths", |db| {
            db.prepare("SELECT path FROM repo_paths WHERE generation=?1 ORDER BY path")?
                .query_map([head.id], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })?;
        assert_eq!(written, ["added.rs", "edited.rs", "removed.rs"], "{branch}");

        let policy = format!("whole {branch}");
        assert!(publish(&index, &policy, None)?);
        let whole = view(root, &policy)?;
        let whole_head = whole.head()?.expect("whole checkout");
        let paths = store.inventory(head.id, 32)?;
        assert!(
            paths.keys().eq(whole.inventory(whole_head.id, 32)?.keys()),
            "{branch}"
        );
        for path in paths.keys() {
            assert_eq!(
                stored_rows(store.file(head.id, path)?),
                stored_rows(whole.file(whole_head.id, path)?),
                "{branch}: {path}"
            );
        }
        served = index;
    }
    Ok(())
}

// Capture witnesses name each checkout's files; derived rows describe their shared content.
fn stored_rows(
    file: Option<super::StoredFile>,
) -> Option<(String, bool, bool, Option<serde_json::Value>)> {
    file.map(|file| {
        let rows = file.semantic.map(|bytes| {
            let start = bytes
                .iter()
                .position(|byte| *byte == b'{')
                .expect("artifact payload");
            let artifact: serde_json::Value =
                serde_json::from_slice(&bytes[start..]).expect("artifact");
            artifact["entry"].clone()
        });
        (file.source, file.executable, file.lexical, rows)
    })
}

/// A checkout publishes every file's lexical units.
#[test]
fn a_checkout_publishes_every_lexical_unit() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root);
    std::fs::write(root.join("open.rs"), "pub fn open() {}\n")?;
    std::fs::write(root.join("close.rs"), "pub fn close() {}\n")?;
    commit_all(root, "base");
    let visibility = SourceVisibility::default();
    let index = crate::WorkspaceIndex::build(
        root,
        crate::WorkspaceIndexLimits::default(),
        &visibility,
        &TextFileInclusion::default(),
    )?;
    let published = index
        .publish_repository_generation(
            "bounded",
            super::RepositoryLexicalBounds {
                unit_bytes_max: 65_536,
            },
            false,
            None,
            (&visibility, 1),
            &|| false,
        )
        .map_err(|error| error.to_string())?;
    assert!(published);
    let store = view(root, "bounded")?;
    let generation = store.head()?.ok_or("published generation")?;
    let expected = index
        .index_documents()
        .into_iter()
        .map(|document| document.identity().clone())
        .collect::<BTreeSet<_>>();
    let found = store.search_lexical(
        generation.id,
        &ParsedQuery::parse("open close")?,
        QueryPhase::Broad,
        None,
    )?;
    assert_eq!(
        found
            .matches()
            .iter()
            .map(|matched| matched.identity().clone())
            .collect::<BTreeSet<_>>(),
        expected
    );
    Ok(())
}

#[test]
fn a_path_the_build_projected_again_keeps_the_rows_its_parent_holds() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root);
    std::fs::write(root.join("kept.rs"), "pub fn kept() {}\n")?;
    std::fs::write(root.join("back.rs"), "pub fn back() {}\n")?;
    commit_all(root, "base");
    let visibility = SourceVisibility::default();
    let bounds = super::RepositoryLexicalBounds {
        unit_bytes_max: 65_536,
    };
    let first = crate::WorkspaceIndex::build(
        root,
        crate::WorkspaceIndexLimits::default(),
        &visibility,
        &TextFileInclusion::default(),
    )?;
    first.publish_repository_generation("p", bounds, false, None, (&visibility, 1), &|| false)?;
    let store = view(root, "p")?;
    let before = store.head()?.expect("first checkout");

    // The file leaves the build and comes back untouched, as every file does for the
    // first build after a start: the build projects it again, and the parent already
    // holds its rows under the same content and context.
    let without = SourceVisibility::new(Vec::new(), vec!["back.rs".to_owned()], true);
    let back = ProjectPath::new("back.rs")?;
    let again = first.rescanned(&without)?.rescanned(&visibility)?;
    assert!(again.lexical_projection_changes().contains(&back));
    let db = Connection::open(&store.store.path)?;
    let stored = [rows(&db, "repo_generations")?, rows(&db, "repo_paths")?];
    let inventory = store.inventory(before.id, 32)?;
    again.publish_repository_generation("p", bounds, false, None, (&visibility, 1), &|| false)?;
    // The publication changes nothing over this checkout's own head, so the head takes
    // the new revision and the store gains no generation and no path row.
    let after = store.head()?.expect("second checkout");
    assert_eq!(after.id, before.id);
    assert_eq!(after.commit, before.commit);
    assert_eq!(after.revision, again.revision().to_string());
    assert_ne!(after.revision, before.revision);
    assert_eq!(
        [rows(&db, "repo_generations")?, rows(&db, "repo_paths")?],
        stored
    );
    assert_eq!(store.inventory(after.id, 32)?, inventory);

    // The next edit names that revision as its base and writes its own path alone.
    std::fs::write(root.join("kept.rs"), "pub fn kept() -> u8 { 1 }\n")?;
    let kept = ProjectPath::new("kept.rs")?;
    let edited = again.rescanned(&visibility)?;
    let changed = BTreeSet::from([kept]);
    edited.publish_repository_generation(
        "p",
        bounds,
        false,
        Some((again.revision(), &changed)),
        (&visibility, 1),
        &|| false,
    )?;
    let next = store.head()?.expect("edited checkout");
    assert_ne!(next.id, after.id);
    assert_eq!(
        [rows(&db, "repo_generations")?, rows(&db, "repo_paths")?],
        [stored[0] + 1, stored[1] + 1]
    );
    Ok(())
}

/// A source policy decides which files a checkout holds, never what a row of one holds. The
/// publication under another policy writes the files that change hands, over the head the
/// earlier one left, and serves what a store written under that policy alone serves.
#[test]
fn a_moved_source_policy_writes_the_files_that_change_hands() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root);
    for name in ["kept", "moved", "other"] {
        let source = format!("pub fn shared_{name}() {{}}\n");
        std::fs::write(root.join(format!("{name}.rs")), source)?;
    }
    commit_all(root, "base");
    let bounds = super::RepositoryLexicalBounds {
        unit_bytes_max: 65_536,
    };
    let everything = SourceVisibility::default();
    let narrowed = SourceVisibility::new(Vec::new(), vec!["moved.rs".to_owned()], true);
    let publish = |index: &crate::WorkspaceIndex,
                   policy: &str,
                   changed: Option<(&crate::WorkspaceRevision, &BTreeSet<ProjectPath>)>,
                   visibility: &SourceVisibility| {
        index.publish_repository_generation(
            policy,
            bounds,
            false,
            changed,
            (visibility, 1),
            &|| false,
        )
    };
    let store = view(root, "p")?;
    let db = Connection::open(&store.store.path)?;
    let written = |generation: i64| -> Result<Vec<String>, rusqlite::Error> {
        db.prepare("SELECT path FROM repo_paths WHERE generation=?1 ORDER BY path")?
            .query_map([generation], |row| row.get(0))?
            .collect()
    };
    let serves = |view: &RepositoryView,
                  generation: i64|
     -> Result<BTreeSet<String>, Box<dyn std::error::Error>> {
        let query = ParsedQuery::parse("shared kept moved other")?;
        Ok(view
            .search_lexical(generation, &query, QueryPhase::Broad, None)?
            .matches()
            .iter()
            .map(|matched| matched.identity().as_str().to_owned())
            .collect())
    };

    let first = crate::WorkspaceIndex::build(
        root,
        crate::WorkspaceIndexLimits::default(),
        &everything,
        &TextFileInclusion::default(),
    )?;
    assert!(publish(&first, "p", None, &everything)?);
    let moved = BTreeSet::from([ProjectPath::new("moved.rs")?]);
    let without = first.rescanned(&narrowed)?;
    let again = without.rescanned(&everything)?;
    for (step, (before, after, visibility)) in [
        (&first, &without, &narrowed),
        (&without, &again, &everything),
    ]
    .into_iter()
    .enumerate()
    {
        assert!(publish(
            after,
            "p",
            Some((before.revision(), &moved)),
            visibility
        )?);
        let head = store.head()?.expect("edited checkout");
        assert_eq!(written(head.id)?, ["moved.rs"], "step {step}");

        let policy = format!("alone-{step}");
        assert!(publish(after, &policy, None, visibility)?);
        let alone = view(root, &policy)?;
        let alone_head = alone.head()?.expect("new checkout");
        let mut inventory = store.whole_inventory(head.id)?;
        let mut expected = alone.whole_inventory(alone_head.id)?;
        // Replay facts are kept where a file was resolved, and serve no answer.
        for entry in inventory.values_mut().chain(expected.values_mut()) {
            entry.semantic = false;
        }
        assert_eq!(inventory, expected, "step {step}");
        let answered = serves(&store, head.id)?;
        assert_eq!(answered, serves(&alone, alone_head.id)?, "step {step}");
        assert!(answered.iter().any(|identity| identity.contains("kept.rs")));
        assert_eq!(
            answered
                .iter()
                .any(|identity| identity.contains("moved.rs")),
            step == 1
        );
    }

    // A start compares the whole tree with the head. The head holds more files than the
    // new policy's own bound admits, and still only the file that leaves is written.
    let narrow = crate::WorkspaceIndex::build(
        root,
        crate::WorkspaceIndexLimits::default().with_workspace_bounds(2, 1 << 20)?,
        &narrowed,
        &TextFileInclusion::default(),
    )?;
    assert!(publish(&narrow, "p", None, &narrowed)?);
    let head = store.head()?.expect("restarted checkout");
    assert_eq!(written(head.id)?, ["moved.rs"]);
    assert_eq!(store.whole_inventory(head.id)?.len(), 2);
    Ok(())
}

/// Two worktrees whose `[source]` tables differ share one store: each serves the files its own
/// table shows, also after the other one publishes again.
#[test]
fn worktrees_under_two_source_policies_serve_their_own_files() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("main");
    let linked = tmp.path().join("linked");
    std::fs::create_dir(&root)?;
    init(&root);
    for name in ["kept", "moved"] {
        let source = format!("pub fn shared_{name}() {{}}\n");
        std::fs::write(root.join(format!("{name}.rs")), source)?;
    }
    commit_all(&root, "base");
    add_detached_worktree(&root, &linked)?;
    let everything = SourceVisibility::default();
    let narrowed = SourceVisibility::new(Vec::new(), vec!["moved.rs".to_owned()], true);
    let publish = |root: &Path, visibility: &SourceVisibility| -> TestResult {
        let index = crate::WorkspaceIndex::build(
            root,
            crate::WorkspaceIndexLimits::default(),
            visibility,
            &TextFileInclusion::default(),
        )?;
        let bounds = super::RepositoryLexicalBounds {
            unit_bytes_max: 65_536,
        };
        let published = index.publish_repository_generation(
            "p",
            bounds,
            false,
            None,
            (visibility, 1),
            &|| false,
        )?;
        assert!(published);
        Ok(())
    };
    let serves = |root: &Path| -> Result<(BTreeSet<String>, usize), Box<dyn std::error::Error>> {
        let store = view(root, "p")?;
        let head = store.head()?.ok_or("a published checkout")?;
        let paths = store.whole_inventory(head.id)?;
        let query = ParsedQuery::parse("shared shared_moved shared_again")?;
        let found = store.search_lexical(head.id, &query, QueryPhase::Broad, None)?;
        let moved = found
            .matches()
            .iter()
            .filter(|matched| matched.identity().as_str().contains("moved.rs"))
            .count();
        let paths = paths.into_keys().map(|path| path.as_str().to_owned());
        Ok((paths.collect(), moved))
    };
    let both = BTreeSet::from(["kept.rs".to_owned(), "moved.rs".to_owned()]);
    let one = BTreeSet::from(["kept.rs".to_owned()]);

    publish(&root, &everything)?;
    publish(&linked, &narrowed)?;
    for step in 0..2 {
        let (paths, moved) = serves(&root)?;
        assert_eq!(paths, both, "main at step {step}");
        assert!(moved > 0, "main at step {step}");
        assert_eq!(
            serves(&linked)?,
            (one.clone(), 0),
            "worktree at step {step}"
        );
        std::fs::write(root.join("moved.rs"), "pub fn shared_again() {}\n")?;
        publish(&root, &everything)?;
        publish(&linked, &narrowed)?;
    }
    Ok(())
}

/// A commit is written once, with the files one source policy admits. A checkout whose
/// policy moved leaves the window of the new one to the next sync instead of writing it as
/// part of an edit.
#[test]
fn a_moved_source_policy_leaves_its_commit_window_to_the_next_sync() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root);
    std::fs::write(root.join("kept.rs"), "pub fn kept() {}\n")?;
    std::fs::write(root.join("moved.rs"), "pub fn moved() {}\n")?;
    commit_all(root, "base");
    let head_commit = || -> Result<String, Box<dyn std::error::Error>> {
        Ok(rift_history::Repository::open(root)?
            .resolve("HEAD")?
            .commit_id())
    };
    let everything = SourceVisibility::default();
    let narrowed = SourceVisibility::new(Vec::new(), vec!["moved.rs".to_owned()], true);
    let publish = |visibility: &SourceVisibility| -> Result<_, Box<dyn std::error::Error>> {
        let index = crate::WorkspaceIndex::build(
            root,
            crate::WorkspaceIndexLimits::default(),
            visibility,
            &TextFileInclusion::default(),
        )?;
        index.publish_repository_generation(
            "p",
            super::RepositoryLexicalBounds {
                unit_bytes_max: 65_536,
            },
            false,
            None,
            (visibility, 1),
            &|| false,
        )?;
        Ok(index)
    };
    let store = view(root, "p")?;
    let selected = store.selecting(&narrowed);
    publish(&everything)?;
    let base = head_commit()?;
    let whole = store.commit(&base)?.expect("the first window");

    std::fs::write(root.join("kept.rs"), "pub fn kept() -> u8 { 1 }\n")?;
    commit_all(root, "edit");
    let index = publish(&narrowed)?;
    let newest = head_commit()?;
    assert_eq!(selected.commit(&newest)?, None);

    index.seed_repository_generations(&narrowed, 1, &store, &|| false)?;
    let commit = selected.commit(&newest)?.expect("the synced window");
    let paths = |generation| -> Result<Vec<String>, rift_error::RiftError> {
        Ok(store
            .whole_inventory(generation)?
            .into_keys()
            .map(|path| path.as_str().to_owned())
            .collect())
    };
    assert_eq!(paths(commit.id)?, ["kept.rs"]);
    // Each policy retains its own window.
    assert_eq!(store.commit(&base)?, Some(whole.clone()));
    assert_eq!(paths(whole.id)?, ["kept.rs", "moved.rs"]);
    Ok(())
}

#[test]
fn a_seeded_commit_names_each_file_by_its_blob_id() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root);
    let source = "pub fn seeded() {}\n";
    std::fs::write(root.join("seeded.rs"), source)?;
    commit_all(root, "base");
    let visibility = SourceVisibility::default();
    crate::WorkspaceIndex::build(
        root,
        crate::WorkspaceIndexLimits::default(),
        &visibility,
        &TextFileInclusion::default(),
    )?
    .publish_repository_generation(
        "p",
        super::RepositoryLexicalBounds {
            unit_bytes_max: 65_536,
        },
        false,
        None,
        (&visibility, 1),
        &|| false,
    )?;
    let store = view(root, "p")?;
    let head = rift_history::Repository::open(root)?.resolve("HEAD")?;
    let seeded = store.commit(&head.commit_id())?.expect("seeded commit");
    let id = rift_history::fixture::hash_object(root, "seeded.rs");
    let mut bytes = [0_u8; 20];
    for (position, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&id[position * 2..position * 2 + 2], 16)?;
    }
    let identity = rift_core::FileIdentity::Blob {
        id: rift_core::GitBlobId::from_bytes(bytes),
        length: u64::try_from(source.len())?,
    };
    let path = ProjectPath::new("seeded.rs")?;
    assert_eq!(
        store.inventory(seeded.id, 32)?[&path].file_key,
        rift_core::FileKey::captured(std::path::Path::new(path.as_str()), identity)
    );
    Ok(())
}

#[test]
fn worktrees_read_the_same_commit_and_keep_separate_policy_scoped_changes() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("repo");
    std::fs::create_dir(&root)?;
    init(&root);
    std::fs::write(root.join("seed"), "first")?;
    commit_all(&root, "initial commit");
    let linked = tmp.path().join("linked");
    add_detached_worktree(&root, &linked)?;
    let a = ProjectPath::new("a.ts")?;
    let b = ProjectPath::new("b.ts")?;
    let main = view(&root, "p")?;
    let side = view(&linked, "p")?;
    let oid = rift_history::Repository::open(&root)?
        .resolve("HEAD")?
        .commit_id();
    let base = main.publish_commit(&oid, None, &[put(&a, "a"), put(&b, "b")])?;
    assert_eq!(side.commit(&oid)?, Some(base.clone()));
    let same = published(main.publish(None, Some(base.id), "main", Some(&oid), &[])?);
    let changes = [
        put(&a, "edited"),
        GenerationChange {
            path: &b,
            file: None,
        },
    ];
    let edit = published(side.publish(None, Some(base.id), "side", Some(&oid), &changes)?);
    assert_eq!(
        side.publish(None, Some(base.id), "side", Some(&oid), &changes)?,
        PublishResult::Published(edit.clone())
    );
    assert_eq!(main.file(same.id, &a)?.expect("file").source, "a");
    let edited = side.file(edit.id, &a)?.expect("file");
    assert_eq!(edited.source, "edited");
    assert!(edited.lexical);
    assert!(side.file(edit.id, &b)?.is_none());
    let entries = side.inventory(edit.id, 1)?;
    assert_eq!(entries.len(), 1);
    assert!(entries[&a].semantic);
    assert!(main.inventory(same.id, 1).is_err());
    let other = view(&root, "other-policy")?;
    assert!(other.head()?.is_none());
    assert!(other.commit(&oid)?.is_none());
    assert!(other.file(base.id, &a).is_err());
    assert!(
        other
            .publish(None, Some(base.id), "refused", None, &[])
            .is_err()
    );

    let moved = tmp.path().join("moved");
    git(
        &root,
        &[
            "worktree",
            "move",
            linked.to_str().ok_or("path")?,
            moved.to_str().ok_or("path")?,
        ],
    );
    assert_eq!(view(&moved, "p")?.head()?, Some(edit));
    remove_worktree(&root, &moved)?;
    add_detached_worktree(&root, &linked)?;
    assert!(view(&linked, "p")?.head()?.is_none());
    assert_eq!(
        Connection::open(&main.store.path)?.query_row(
            "SELECT count(*) FROM repo_payloads",
            [],
            |r| r.get::<_, i64>(0)
        )?,
        3
    );
    WorkspaceContentCache::compact_repository(&root)?;
    assert!(side.head()?.is_none());
    assert_eq!(main.head()?, Some(same));
    assert_eq!(main.commit(&oid)?, Some(base));
    assert_eq!(
        Connection::open(&main.store.path)?.query_row(
            "SELECT count(*) FROM repo_payloads",
            [],
            |r| r.get::<_, i64>(0)
        )?,
        2
    );
    Ok(())
}

/// A source past the large payload size that the store already holds is not written a
/// second time: the later path shares the stored copy.
#[test]
fn a_large_source_the_store_holds_is_shared_by_a_later_path() -> TestResult {
    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let store = view(tmp.path(), "large")?;
    let text = "// held\n".repeat(16 * 1024);
    assert!(text.len() >= 64 * 1024);
    let (first, second) = (
        ProjectPath::new("first.rs")?,
        ProjectPath::new("second.rs")?,
    );
    let file_key = crate::test_capture(&text);
    let base = published(store.publish(
        None,
        None,
        "first",
        None,
        &[put_key(&first, &text, file_key.clone())],
    )?);
    let next = published(store.publish(
        Some(base.id),
        Some(base.id),
        "second",
        None,
        &[put_key(&second, &text, file_key.clone())],
    )?);
    for path in [&first, &second] {
        let file = store.file(next.id, path)?.expect("stored path");
        assert_eq!(file.source, text);
    }
    let copies: u32 = Connection::open(&store.store.path)?.query_row(
        "SELECT count(*) FROM repo_payloads WHERE source_key=?1",
        [super::stored_key(&file_key)?],
        |row| row.get(0),
    )?;
    assert_eq!(copies, 1);
    Ok(())
}

#[test]
fn publication_rolls_back_derived_rows_and_uses_compare_and_swap_across_connections() -> TestResult
{
    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let a = ProjectPath::new("test.rs")?;
    let one = view(tmp.path(), "p")?;
    let two = view(tmp.path(), "p")?;
    let first = published(one.publish(None, None, "first", None, &[put(&a, "first")])?);
    let callback = |tx: &rusqlite::Transaction<'_>, generation: i64| {
        tx.execute_batch("CREATE TABLE staged_test(id INTEGER PRIMARY KEY)")?;
        tx.execute("INSERT INTO staged_test VALUES(?1)", [generation])?;
        Err(rusqlite::Error::InvalidQuery)
    };
    assert!(
        one.publish_with(
            Some(first.id),
            Some(first.id),
            "failed",
            None,
            &[put(&a, "failed")],
            callback
        )
        .is_err()
    );
    assert_eq!(two.head()?, Some(first.clone()));
    let db = Connection::open(&one.store.path)?;
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM sqlite_master WHERE name='staged_test'",
            [],
            |r| r.get::<_, i64>(0)
        )?,
        0
    );
    let barrier = std::sync::Barrier::new(2);
    let (left, right) = std::thread::scope(|scope| {
        let run = |view: &RepositoryView, text: &str| {
            barrier.wait();
            view.publish(Some(first.id), Some(first.id), text, None, &[put(&a, text)])
        };
        let writer = scope.spawn(move || run(&one, "one"));
        (run(&two, "two"), writer.join().expect("writer joined"))
    });
    assert!(matches!(
        (left?, right?),
        (PublishResult::Published(_), PublishResult::Conflict)
            | (PublishResult::Conflict, PublishResult::Published(_))
    ));
    assert_eq!(
        db.query_row("SELECT count(*) FROM repo_generations", [], |r| r
            .get::<_, i64>(0))?,
        2
    );
    assert!(
        two.publish(None, None, "duplicate", None, &[put(&a, "x"), put(&a, "y")])
            .is_err()
    );
    Ok(())
}

#[test]
fn compaction_folds_old_deltas_and_preserves_shared_commit_and_view_rows() -> TestResult {
    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let view = view(tmp.path(), "p")?;
    let a = ProjectPath::new("a")?;
    let b = ProjectPath::new("b")?;
    let base = view.publish_commit("original", None, &[put(&a, "a0"), put(&b, "b0")])?;
    let first = published(view.publish(None, Some(base.id), "one", None, &[put(&a, "a1")])?);
    let second = published(view.publish(
        Some(first.id),
        Some(first.id),
        "two",
        None,
        &[put(&a, "a2")],
    )?);
    let third = published(view.publish(
        Some(second.id),
        Some(second.id),
        "three",
        None,
        &[GenerationChange {
            path: &b,
            file: None,
        }],
    )?);
    let before = view.inventory(third.id, 5)?;
    assert_eq!(
        before[&a].lexical_context,
        Some("[true,false,false,null]".to_owned()),
    );
    assert!(WorkspaceContentCache::compact_repository(tmp.path())?);
    assert_eq!(view.inventory(third.id, 5)?, before);
    assert_eq!(view.file(base.id, &b)?.expect("base").source, "b0");
    assert!(view.inventory(first.id, 5).is_err());
    let db = Connection::open(&view.store.path)?;
    assert_eq!(
        db.query_row("SELECT count(*) FROM repo_generations", [], |r| r
            .get::<_, i64>(0))?,
        2
    );
    assert_eq!(view.retain_commits(&BTreeSet::new())?, 1);
    assert!(WorkspaceContentCache::compact_repository(tmp.path())?);
    assert!(view.commit("original")?.is_none());
    assert_eq!(view.inventory(third.id, 5)?, before);
    assert_eq!(
        db.query_row("SELECT count(*) FROM repo_paths", [], |r| r
            .get::<_, i64>(0))?,
        1
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM repo_payloads WHERE bytes=?1",
            params![b"a1"],
            |r| r.get::<_, i64>(0)
        )?,
        0
    );
    Ok(())
}

#[test]
fn compaction_returns_freed_pages_to_the_file_system() -> TestResult {
    // `PRAGMA auto_vacuum` answers from the header a connection last read, so every
    // observation opens its own connection.
    fn pages(path: &Path) -> Result<(i64, i64, i64), rusqlite::Error> {
        let db = Connection::open(path)?;
        Ok((
            db.pragma_query_value(None, "auto_vacuum", |row| row.get(0))?,
            db.pragma_query_value(None, "page_count", |row| row.get(0))?,
            db.pragma_query_value(None, "freelist_count", |row| row.get(0))?,
        ))
    }
    // Each edit replaces the file's payload, so only the last edit stays referenced.
    fn churn(
        view: &RepositoryView,
        path: &ProjectPath,
        round: usize,
        mut head: Option<i64>,
    ) -> Result<Option<i64>, Box<dyn std::error::Error>> {
        let base = view.publish_commit(&format!("base-{round}"), None, &[put(path, "seed")])?;
        let mut parent = Some(base.id);
        for edit in 0..24 {
            let text = format!("{round}-{edit}-").repeat(4_096);
            let next = published(view.publish(
                head,
                parent,
                &format!("edit-{round}-{edit}"),
                None,
                &[put(path, &text)],
            )?);
            head = Some(next.id);
            parent = head;
        }
        view.retain_commits(&BTreeSet::new())?;
        Ok(head)
    }

    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let view = view(tmp.path(), "p")?;
    let path = ProjectPath::new("large")?;
    let store = view.store.path.clone();
    assert_eq!(
        pages(&store)?.0,
        2,
        "a new store records incremental vacuum"
    );

    // A store written before that mode is rebuilt once and keeps the mode afterwards.
    let db = Connection::open(&store)?;
    db.pragma_update(None, "auto_vacuum", "NONE")?;
    db.execute_batch("VACUUM")?;
    drop(db);
    assert_eq!(pages(&store)?.0, 0);
    let head = churn(&view, &path, 0, None)?;
    let grown = pages(&store)?.1;
    assert!(WorkspaceContentCache::compact_repository(tmp.path())?);
    let (mode, rebuilt, free) = pages(&store)?;
    assert_eq!((mode, free), (2, 0));
    assert!(rebuilt < grown, "{rebuilt} pages after {grown}");

    churn(&view, &path, 1, head)?;
    let grown = pages(&store)?.1;
    assert!(WorkspaceContentCache::compact_repository(tmp.path())?);
    let (mode, truncated, free) = pages(&store)?;
    assert_eq!((mode, free), (2, 0));
    assert!(truncated < grown, "{truncated} pages after {grown}");
    Ok(())
}

/// The store and checkout location of the repository at `root`, opened per analyzer revision.
struct Revisions {
    store: std::path::PathBuf,
    location: super::Location,
    paths: Vec<ProjectPath>,
}

impl Revisions {
    fn new(root: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let repository = rift_history::Repository::open(root)?;
        Ok(Self {
            store: crate::repository_content::RepositoryContent::path(
                repository.common_directory(),
            ),
            location: super::Location::new(&repository)?,
            paths: (0..64)
                .map(|file| ProjectPath::new(format!("src/{file}.rs")))
                .collect::<Result<_, _>>()?,
        })
    }

    /// Opens the view of analyzer revision `analyzer` and publishes one commit seed and one
    /// checkout generation over it. Sources are equal across revisions; semantic facts differ.
    fn seed(
        &self,
        analyzer: &str,
    ) -> Result<(RepositoryView, GenerationHead), Box<dyn std::error::Error>> {
        let content =
            crate::repository_content::RepositoryContent::open_as(self.store.clone(), analyzer)?;
        let view = RepositoryView::open(
            std::sync::Arc::new(content),
            &self.location,
            &SymbolNamespace::Local,
            "p",
        )?;
        let sources = self
            .paths
            .iter()
            .map(|path| format!("fn {}() {{}}\n", path.as_str().len()).repeat(256))
            .collect::<Vec<_>>();
        let facts = self
            .paths
            .iter()
            .map(|path| format!("{analyzer}{}", path.as_str()).repeat(64))
            .collect::<Vec<_>>();
        let changes = self
            .paths
            .iter()
            .zip(&sources)
            .zip(&facts)
            .map(|((path, source), facts)| GenerationChange {
                path,
                file: Some(GenerationFile {
                    semantic: Some((context(), facts.as_bytes())),
                    ..GenerationFile::source(
                        source,
                        FileKey::released(
                            "repository-fixture".into(),
                            "1".into(),
                            path.as_str().into(),
                        ),
                        false,
                    )
                }),
            })
            .collect::<Vec<_>>();
        let commit = view.publish_commit("base", None, &changes)?;
        let head = published(view.publish(
            None,
            Some(commit.id),
            "tree",
            None,
            &[put_key(
                &self.paths[0],
                analyzer,
                FileKey::released(
                    "repository-checkout-fixture".into(),
                    analyzer.into(),
                    self.paths[0].as_str().into(),
                ),
            )],
        )?);
        Ok((view, head))
    }
}

fn pages(path: &Path) -> Result<i64, rusqlite::Error> {
    Connection::open(path)?.pragma_query_value(None, "page_count", |row| row.get(0))
}

fn rows(db: &Connection, table: &str) -> Result<i64, rusqlite::Error> {
    db.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
        row.get(0)
    })
}

#[test]
fn file_contents_and_saved_syntax_share_pages_after_rebuild() -> TestResult {
    let directory = tempfile::tempdir()?;
    let path = directory.path().canonicalize()?.join("index.db");
    let mut db = Connection::open(&path)?;
    db.execute_batch(
        "PRAGMA page_size=4096;
        CREATE TABLE repo_payloads(
        source_key TEXT PRIMARY KEY, bytes BLOB NOT NULL
    ) WITHOUT ROWID;
        CREATE TABLE source_syntax (inputs BLOB PRIMARY KEY, analyzer TEXT NOT NULL, facts_zstd BLOB NOT NULL) WITHOUT ROWID;
        CREATE INDEX source_syntax_analyzer ON source_syntax(analyzer);",
    )?;
    crate::repository_content::RepositoryContent::open(path.clone())?;

    // Two 1536-byte values fit on a page. Leave room for the indexes on the keys.
    for insert in [
        "INSERT INTO repo_payloads VALUES(?1, zeroblob(1536))",
        "INSERT INTO source_syntax VALUES(CAST(?1 AS BLOB), 'current', zeroblob(1536))",
    ] {
        let before = pages(&path)?;
        let tx = db.transaction()?;
        for key in 0..64 {
            tx.execute(insert, [key])?;
        }
        tx.commit()?;
        let added = pages(&path)? - before;
        assert!(added < 48, "{insert} used {added} pages for 64 rows");
        assert!(db.execute(insert, [0]).is_err());
        assert!(db.execute(insert, [None::<i32>]).is_err());
    }
    Ok(())
}

#[test]
fn a_new_analyzer_revision_retires_earlier_scopes_and_reuses_their_pages() -> TestResult {
    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let revisions = Revisions::new(tmp.path())?;
    let current = rift_analysis::analyzer_revision().0;
    let analyzers = [
        "0".repeat(current.len()),
        "1".repeat(current.len()),
        current,
    ];

    let empty = {
        let content = crate::repository_content::RepositoryContent::open_as(
            revisions.store.clone(),
            &analyzers[0],
        )?;
        drop(content);
        pages(&revisions.store)?
    };
    let (mut earlier, _) = revisions.seed(&analyzers[0])?;
    let seeded = pages(&revisions.store)?;
    let db = Connection::open(&revisions.store)?;
    let seed_rows = [
        rows(&db, "repo_generations")?,
        rows(&db, "repo_paths")?,
        rows(&db, "repo_semantic")?,
        rows(&db, "repo_payloads")?,
    ];
    assert!(
        seeded > empty,
        "{seeded} pages after a seed, {empty} before"
    );

    for analyzer in &analyzers[1..] {
        db.execute(
            "INSERT INTO source_syntax(inputs,analyzer,facts_zstd) VALUES(randomblob(32),?1,x'00')",
            [earlier.store.analyzer.as_str()],
        )?;
        let (view, head) = revisions.seed(analyzer)?;
        assert_eq!(view.head()?, Some(head));
        assert_eq!(
            earlier.head()?,
            None,
            "the earlier revision's checkout view is retired"
        );
        assert_eq!(
            earlier.commit("base")?,
            None,
            "its retained commit is retired"
        );
        assert_eq!(
            [
                rows(&db, "repo_generations")?,
                rows(&db, "repo_paths")?,
                rows(&db, "repo_semantic")?,
                rows(&db, "repo_payloads")?,
            ],
            seed_rows,
            "one revision's rows remain"
        );
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM repo_generations WHERE scope!=?1",
                [view.scope.as_ref()],
                |row| row.get::<_, i64>(0)
            )?,
            0
        );
        assert_eq!(
            rows(&db, "source_syntax")?,
            0,
            "syntax facts of the earlier revision"
        );
        assert_eq!(
            db.query_row(
                "SELECT group_concat(analyzer) FROM repo_scopes",
                [],
                |row| row.get::<_, String>(0)
            )?,
            *analyzer
        );
        let grown = pages(&revisions.store)? - seeded;
        assert!(
            grown * 4 < seeded - empty,
            "revision {analyzer} grew the store by {grown} pages; one seed takes {}",
            seeded - empty
        );
        earlier = view;
    }
    Ok(())
}

#[test]
fn compaction_retires_a_scope_an_earlier_revision_wrote_after_its_retirement() -> TestResult {
    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let revisions = Revisions::new(tmp.path())?;
    let current = rift_analysis::analyzer_revision().0;
    let (earlier, _) = revisions.seed(&"0".repeat(current.len()))?;
    let (view, head) = revisions.seed(&current)?;
    let retired = pages(&revisions.store)?;

    // A server of the earlier revision that keeps running seeds its scope again. Its first
    // write already committed, so it leaves the current revision's scope in place.
    let again = earlier.publish_commit("base", None, &[put(&revisions.paths[0], "again")])?;
    assert_eq!(earlier.commit("base")?, Some(again));
    assert_eq!(view.head()?, Some(head.clone()));

    assert!(WorkspaceContentCache::compact_repository(tmp.path())?);
    assert_eq!(earlier.commit("base")?, None);
    assert_eq!(view.head()?, Some(head));
    assert_eq!(
        view.commit("base")?.map(|commit| commit.revision),
        Some("base".to_owned())
    );
    let db = Connection::open(&revisions.store)?;
    assert_eq!(
        db.query_row(
            "SELECT group_concat(analyzer) FROM repo_scopes",
            [],
            |row| row.get::<_, String>(0)
        )?,
        current
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM repo_scopes WHERE analyzer IS NOT NULL",
            [],
            |row| row.get::<_, i64>(0)
        )?,
        1
    );
    assert!(pages(&revisions.store)? <= retired);
    Ok(())
}

/// Generations whose scope `analyzer` did not register.
fn unregistered(db: &Connection, analyzer: &str) -> Result<i64, rusqlite::Error> {
    db.query_row(
        "SELECT count(*) FROM repo_generations
         WHERE scope NOT IN (SELECT scope FROM repo_scopes WHERE analyzer=?1)",
        [analyzer],
        |row| row.get(0),
    )
}

#[test]
fn the_first_publish_retires_generations_no_revision_registered() -> TestResult {
    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let revisions = Revisions::new(tmp.path())?;
    let current = rift_analysis::analyzer_revision().0;
    let (earlier, _) = revisions.seed(&"0".repeat(current.len()))?;
    let db = Connection::open(&revisions.store)?;
    // A file written before scopes were registered holds the same rows and no registry.
    db.execute_batch("DROP TABLE repo_scopes")?;
    let seeded = rows(&db, "repo_generations")?;

    let (view, head) = revisions.seed(&current)?;
    assert_eq!(view.head()?, Some(head));
    assert_eq!(earlier.commit("base")?, None);
    assert_eq!(unregistered(&db, &current)?, 0);
    assert_eq!(rows(&db, "repo_generations")?, seeded);

    // A server built before the registry that keeps running writes unregistered rows again.
    // Its write does not retire the current revision, and the next handle retires it.
    earlier.publish_commit("unregistered", None, &[put(&revisions.paths[0], "again")])?;
    db.execute("DELETE FROM repo_scopes WHERE analyzer!=?1", [&current])?;
    assert_eq!(unregistered(&db, &current)?, 1);
    let (view, head) = revisions.seed(&current)?;
    assert_eq!(view.head()?, Some(head));
    assert_eq!(earlier.commit("unregistered")?, None);
    assert_eq!(unregistered(&db, &current)?, 0);
    Ok(())
}

#[test]
fn the_first_syntax_flush_retires_earlier_revisions() -> TestResult {
    use rift_syntax::{SyntaxLimits, SyntaxSource, registry};
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::the_first_syntax_flush_retires_earlier_revisions"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let revisions = Revisions::new(tmp.path())?;
    let current = rift_analysis::analyzer_revision().0;
    let (earlier, _) = revisions.seed(&"0".repeat(current.len()))?;

    let provider = registry::provider_for_extension("rs").ok_or("Rust provider")?;
    let path = ProjectPath::new("lib.rs")?;
    let source = "pub fn beacon() {}\n";
    let limits = SyntaxLimits::default();
    let facts = provider
        .analyze(
            SyntaxSource {
                path: &path,
                text: source,
                identity: Some(&fixture_file_key_1),
            },
            limits,
        )?
        .into_facts();
    let cache = WorkspaceContentCache::default().for_workspace(tmp.path())?;
    cache.remember(
        &FileKey::captured(
            &tmp.path().join(path.as_str()),
            rift_protocol::file_identity::FileIdentity::Blob {
                id: rift_protocol::file_identity::GitBlobId::from_bytes([7; 20]),
                length: u64::try_from(source.len())?,
            },
        ),
        (limits, 0),
        provider,
        &facts,
        2,
        false,
    );
    cache.flush_repository()?;

    assert_eq!(earlier.head()?, None);
    assert_eq!(earlier.commit("base")?, None);
    let db = Connection::open(&revisions.store)?;
    assert_eq!(rows(&db, "repo_generations")?, 0);
    assert_eq!(rows(&db, "repo_semantic")?, 0);
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM repo_scopes WHERE analyzer IS NOT NULL",
            [],
            |row| row.get::<_, i64>(0)
        )?,
        0
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM source_syntax WHERE analyzer=?1",
            [&current],
            |row| row.get::<_, i64>(0)
        )?,
        rows(&db, "source_syntax")?
    );
    assert_eq!(rows(&db, "source_syntax")?, 1);
    Ok(())
}

/// Compaction deletes the facts of a deleted file, and keeps those of a saved file the
/// checkout holds and those named by a Git blob.
#[test]
fn compaction_releases_the_facts_of_saved_files_no_generation_holds() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root);
    let source = "pub fn beacon() {}\n";
    let stat = rift_core::FileStat::of(&std::fs::metadata(root)?);
    let saved = |path: &ProjectPath| {
        let identity = rift_core::FileIdentity::Stat(stat);
        FileKey::captured(&root.join(path.as_str()), identity)
    };
    let (kept, deleted) = (
        ProjectPath::new("kept.rs")?,
        ProjectPath::new("deleted.rs")?,
    );
    let blob = FileKey::captured(
        Path::new("committed.rs"),
        rift_core::FileIdentity::Blob {
            id: rift_core::GitBlobId::from_bytes([7; 20]),
            length: u64::try_from(source.len())?,
        },
    );

    let provider = rift_syntax::registry::provider_for_extension("rs").ok_or("Rust provider")?;
    let limits = rift_syntax::SyntaxLimits::default();
    let facts = provider
        .analyze(
            rift_syntax::SyntaxSource {
                path: &kept,
                text: source,
                identity: Some(&blob),
            },
            limits,
        )?
        .into_facts();
    let cache = WorkspaceContentCache::default().for_workspace(root)?;
    for file in [&saved(&kept), &saved(&deleted), &blob] {
        cache.remember(file, (limits, 0), provider, &facts, 3, false);
    }
    cache.flush_repository()?;

    let store = view(root, "p")?;
    let files = [&kept, &deleted].map(|path| put_key(path, source, saved(path)));
    let first = published(store.publish(None, None, "first", None, &files)?);
    let deletion = GenerationChange {
        path: &deleted,
        file: None,
    };
    published(store.publish(Some(first.id), Some(first.id), "second", None, &[deletion])?);
    assert!(WorkspaceContentCache::compact_repository(root)?);

    let holds = |file: &FileKey| cache.holds_syntax(file, (limits, 0), provider);
    assert!(holds(&saved(&kept)));
    assert!(holds(&blob));
    assert!(!holds(&saved(&deleted)));
    Ok(())
}

#[test]
fn a_workspace_publication_under_a_new_revision_replaces_the_earlier_seed() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root);
    for file in 0..16 {
        std::fs::write(
            root.join(format!("{file}.rs")),
            format!("pub fn f{file}() {{}}\n").repeat(64),
        )?;
    }
    commit_all(root, "base");
    std::fs::write(root.join("0.rs"), "pub fn edited() {}\n")?;
    let visibility = SourceVisibility::default();
    let publish = || -> Result<bool, Box<dyn std::error::Error>> {
        Ok(crate::WorkspaceIndex::build(
            root,
            crate::WorkspaceIndexLimits::default(),
            &visibility,
            &TextFileInclusion::default(),
        )?
        .publish_repository_generation(
            "p",
            super::RepositoryLexicalBounds {
                unit_bytes_max: 65_536,
            },
            false,
            None,
            (&visibility, 1),
            &|| false,
        )?)
    };
    assert!(publish()?);
    let store = view(root, "p")?;
    let db = Connection::open(&store.store.path)?;
    let published = [
        rows(&db, "repo_generations")?,
        rows(&db, "repo_paths")?,
        rows(&db, "repo_lexical_projections")?,
    ];
    let pages_published = pages(&store.store.path)?;

    // The same rows as another analyzer revision would have written them.
    let earlier = "0".repeat(store.store.analyzer.as_str().len());
    db.execute_batch(&format!(
        "UPDATE repo_generations SET scope=zeroblob(32);
         UPDATE repo_views SET scope=zeroblob(32);
         UPDATE repo_commits SET scope=zeroblob(32);
         UPDATE repo_scopes SET scope=zeroblob(32), analyzer='{earlier}';"
    ))?;
    assert_eq!(store.head()?, None);

    assert!(publish()?);
    assert!(store.head()?.is_some());
    assert_eq!(
        [
            rows(&db, "repo_generations")?,
            rows(&db, "repo_paths")?,
            rows(&db, "repo_lexical_projections")?,
        ],
        published
    );
    assert_eq!(unregistered(&db, store.store.analyzer.as_str())?, 0);
    assert!(pages(&store.store.path)? <= pages_published + 8);
    Ok(())
}

/// A file is rewritten at its own size within the clock resolution of the file system, and
/// the server stops before it reads the file again. The store then holds the earlier bytes
/// under the very stat record the file has at the next start.
#[test]
fn a_restart_reads_a_file_whose_stat_names_other_stored_bytes() -> TestResult {
    use rift_protocol::file_identity::{FileIdentity, FileStat};

    const EARLIER: &str = "pub fn alpha() {}\n";
    const LATER: &str = "pub fn bravo() {}\n";
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    init(&root);
    std::fs::write(root.join("kept.rs"), "pub fn kept() {}\n")?;
    commit_all(&root, "base");
    let path = ProjectPath::new("lib.rs")?;
    let file = root.join(path.as_str());
    std::fs::write(&file, EARLIER)?;
    let visibility = SourceVisibility::default();
    let start = || -> Result<crate::WorkspaceIndex, Box<dyn std::error::Error>> {
        let index = crate::WorkspaceIndex::build_with_languages_cancellable_and_cache(
            &root,
            crate::WorkspaceIndexLimits::default(),
            &visibility,
            &TextFileInclusion::default(),
            &rift_core::LanguageFileSelections::default(),
            &WorkspaceContentCache::default().for_workspace(&root)?,
            &|| false,
        )?;
        index.publish_repository_generation(
            "p",
            super::RepositoryLexicalBounds {
                unit_bytes_max: 65_536,
            },
            false,
            None,
            (&visibility, 1),
            &|| false,
        )?;
        Ok(index)
    };
    let first = start()?;
    let stored = super::stored_key(first.file_key(&path).ok_or("the untracked file")?)?;
    drop(first);

    // No file system repeats every field of a stat record on demand, so the stored rows
    // take the record of the rewritten file instead.
    std::fs::write(&file, LATER)?;
    let repeated = FileKey::captured(
        &file,
        FileIdentity::Stat(FileStat::of(&std::fs::metadata(&file)?)),
    );
    let store = view(&root, "p")?;
    let db = Connection::open(&store.store.path)?;
    db.pragma_update(None, "foreign_keys", false)?;
    for statement in [
        "UPDATE repo_payloads SET source_key=?1 WHERE source_key=?2",
        "UPDATE repo_paths SET source=?1 WHERE source=?2",
    ] {
        assert_eq!(
            db.execute(statement, [&super::stored_key(&repeated)?, &stored])?,
            1
        );
    }

    let restarted = start()?;
    let key = restarted.file_key(&path).ok_or("the rewritten file")?;
    assert_eq!(key, &repeated.rewritten());
    let head = store.head()?.ok_or("the publication after the restart")?;
    let served = store.file(head.id, &path)?.ok_or("the stored file")?;
    assert_eq!(served.source, LATER);

    // The next start finds the bytes under the key they were stored with.
    assert_eq!(start()?.file_key(&path), Some(key));
    Ok(())
}

#[test]
fn semantic_lookup_shares_committed_candidates_only_within_the_same_project_and_policy()
-> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("main");
    std::fs::create_dir(&root)?;
    init(&root);
    std::fs::write(root.join("main.ts"), "export {}")?;
    commit_all(&root, "initial");
    let linked = tmp.path().join("linked");
    add_detached_worktree(&root, &linked)?;
    let main = view(&root, "configured")?;
    let side = view(&linked, "configured")?;
    let other = view(&linked, "other")?;
    let file = ProjectPath::new("main.ts")?;
    let elsewhere = ProjectPath::new("other.ts")?;
    let [file_key, other_file_key] = [1_u8, 2].map(|generation| {
        FileKey::released(
            "semantic-fixture".into(),
            generation.to_string(),
            "main.ts".into(),
        )
    });
    let lookup = |view: &RepositoryView| view.semantic_candidate(&file, &file_key, context());
    let replace = |bytes: &'static [u8]| GenerationChange {
        path: &file,
        file: Some(GenerationFile {
            source: "source",
            source_key: file_key.clone(),
            executable: false,
            angular: false,
            lexical: None,
            lexical_context: None,
            semantic: Some((context(), bytes)),
        }),
    };
    let base = main.publish_commit("base", None, &[replace(b"base")])?;
    let checked = WorkspaceContentCache::default()
        .for_workspace(&linked)?
        .with_repository_replay(&SymbolNamespace::Local, "configured")?;
    assert_eq!(
        checked
            .semantic_candidate(&file, &file_key, context())
            .as_deref(),
        Some(b"base".as_slice())
    );
    assert!(
        checked
            .for_workspace(&root)?
            .semantic_candidate(&file, &file_key, context())
            .is_none()
    );
    assert!(
        checked
            .for_workspace(tmp.path())?
            .semantic_candidate(&file, &file_key, context())
            .is_none()
    );
    assert!(
        checked
            .with_repository_replay(&SymbolNamespace::Local, "other")?
            .semantic_candidate(&file, &file_key, context())
            .is_none()
    );
    assert_eq!(lookup(&side)?.as_deref(), Some(b"base".as_slice()));
    assert!(
        side.semantic_candidate(&elsewhere, &file_key, context())?
            .is_none()
    );
    assert!(
        side.semantic_candidate(&file, &other_file_key, context())?
            .is_none()
    );
    assert!(lookup(&other)?.is_none());
    std::fs::create_dir(root.join("nested"))?;
    assert!(
        view(&root.join("nested"), "configured")?
            .semantic_candidate(&file, &file_key, context())?
            .is_none()
    );
    let _ = other.publish(None, None, "foreign", None, &[replace(b"foreign")])?;
    let head = published(side.publish(None, Some(base.id), "new", None, &[replace(b"new")])?);
    assert_eq!(lookup(&main)?.as_deref(), Some(b"new".as_slice()));
    let failed = side.publish_with(
        Some(head.id),
        Some(head.id),
        "failed seed",
        None,
        &[replace(b"failed")],
        |_, _| Err(rusqlite::Error::InvalidQuery),
    );
    assert!(failed.is_err());
    assert_eq!(lookup(&main)?.as_deref(), Some(b"new".as_slice()));
    remove_worktree(&root, &linked)?;
    WorkspaceContentCache::compact_repository(&root)?;
    assert_eq!(lookup(&main)?.as_deref(), Some(b"base".as_slice()));
    main.retain_commits(&BTreeSet::new())?;
    WorkspaceContentCache::compact_repository(&root)?;
    assert!(lookup(&main)?.is_none());
    Ok(())
}

#[test]
fn invalid_repository_payload_is_a_replay_cache_miss() -> TestResult {
    let root = tempfile::tempdir()?;
    init(root.path());
    let cache = WorkspaceContentCache::default()
        .for_workspace(root.path())?
        .with_repository_replay(&SymbolNamespace::Local, "policy")?;
    let view = cache
        .repository_view(&SymbolNamespace::Local, "policy")?
        .expect("Git view");
    let path = ProjectPath::new("lib.rs")?;
    let file_key = crate::test_capture("source");
    let base = view.publish_commit("base", None, &[put_key(&path, "source", file_key.clone())])?;
    assert!(
        cache
            .semantic_candidate(&path, &file_key, context())
            .is_some()
    );
    let db = Connection::open(&view.store.path)?;
    db.execute("UPDATE repo_semantic SET replay_zstd='invalid type'", [])?;
    let stored = view.file(base.id, &path)?.ok_or("source")?;
    assert_eq!(stored.source, "source");
    assert!(stored.semantic.is_none());
    assert!(
        view.semantic_candidate(&path, &file_key, context())
            .is_err()
    );
    assert!(
        cache
            .semantic_candidate(&path, &file_key, context())
            .is_none()
    );
    Ok(())
}

#[test]
fn matching_checkout_inherits_staged_rows_and_tombstones_and_reports_a_compacted_base() -> TestResult
{
    let fixture_file_key_1 =
        rift_core::FileKey::released("checkout".into(), "1".into(), "text".into());

    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("root");
    std::fs::create_dir(&root)?;
    init(&root);
    std::fs::write(root.join("seed"), "first")?;
    commit_all(&root, "initial");
    let linked = tmp.path().join("linked");
    add_detached_worktree(&root, &linked)?;
    let main = view(&root, "p")?;
    let side = view(&linked, "p")?;
    let remove = ProjectPath::new("remove")?;
    let keep = ProjectPath::new("keep")?;
    let entry = |path| GenerationChange {
        path,
        file: Some(GenerationFile {
            source: "text",
            source_key: fixture_file_key_1.clone(),
            executable: true,
            angular: false,
            lexical: Some(LexicalRows::Encoded(b"[]")),
            lexical_context: None,
            semantic: None,
        }),
    };
    let unstaged = published(main.publish(None, None, "initial", None, &[entry(&remove)])?);
    assert_eq!(side.matching_checkout("initial")?, None);
    assert_eq!(side.checkout_parent(None, None)?, None);
    let staged = published(main.publish_with(
        Some(unstaged.id),
        Some(unstaged.id),
        "edited",
        None,
        &[
            GenerationChange {
                path: &remove,
                file: None,
            },
            entry(&keep),
        ],
        crate::repository_lexical::mark_ready,
    )?);
    assert_eq!(main.matching_checkout("edited")?, None);
    assert_eq!(side.matching_checkout("other")?, None);
    assert_eq!(view(&linked, "other")?.matching_checkout("edited")?, None);
    assert_eq!(side.matching_checkout("edited")?, Some(staged.clone()));
    assert_eq!(
        side.checkout_parent(Some("side-commit"), None)?,
        Some(staged.clone())
    );
    assert_eq!(view(&linked, "other")?.checkout_parent(None, None)?, None);
    let child = published(side.publish_with(
        None,
        Some(staged.id),
        "edited",
        None,
        &[],
        crate::repository_lexical::mark_ready,
    )?);
    assert_eq!(side.inventory(child.id, 2)?, main.inventory(staged.id, 2)?);
    assert!(side.file(child.id, &remove)?.is_none());
    let count = side.read("count delta paths", |db| {
        db.query_row(
            "SELECT count(*) FROM repo_paths WHERE generation=?1",
            [child.id],
            |r| r.get::<_, u32>(0),
        )
    })?;
    assert_eq!(count, 0);
    let chosen = main.matching_checkout("edited")?.expect("linked head");
    // A publication with a change adds a generation; one with none would rename the head.
    let new = published(side.publish_with(
        Some(child.id),
        Some(child.id),
        "advanced",
        None,
        &[entry(&keep)],
        crate::repository_lexical::mark_ready,
    )?);
    assert!(WorkspaceContentCache::compact_repository(&root)?);
    assert_eq!(
        main.publish_with(
            Some(staged.id),
            Some(chosen.id),
            "edited",
            None,
            &[],
            |_, _| panic!("compacted parent ran callback")
        )?,
        PublishResult::Conflict
    );
    assert_eq!(main.matching_checkout("advanced")?, Some(new));
    remove_worktree(&root, &linked)?;
    assert_eq!(main.matching_checkout("advanced")?, None);
    assert_eq!(main.checkout_parent(None, None)?, None);
    Ok(())
}

#[test]
fn content_openers_of_a_fresh_wal_file_wait_out_a_slow_concurrent_opener() -> TestResult {
    use std::sync::Barrier;
    use std::time::Duration;

    use crate::repository_content::RepositoryContent;

    let tmp = tempfile::tempdir()?;
    let path = tmp.path().canonicalize()?.join("index");
    // Another opener of the same file, such as the history store, holds the write lock while
    // it creates its tables; on a slow disk that takes longer than one write waits.
    let slow = Connection::open(&path)?;
    let mode: String = slow.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
    assert_eq!(mode, "wal");
    slow.execute_batch("BEGIN IMMEDIATE; CREATE TABLE slow_opener(id INTEGER PRIMARY KEY);")?;
    let openers = 8;
    let barrier = Barrier::new(openers + 1);
    let opened = std::thread::scope(|scope| {
        let threads = (0..openers)
            .map(|_| {
                scope.spawn(|| {
                    barrier.wait();
                    RepositoryContent::open(path.clone()).map(drop)
                })
            })
            .collect::<Vec<_>>();
        barrier.wait();
        std::thread::sleep(Duration::from_millis(200));
        slow.execute_batch("COMMIT")?;
        threads
            .into_iter()
            .map(|thread| thread.join().expect("content opener"))
            .collect::<Result<Vec<_>, _>>()
            .map_err(Box::<dyn std::error::Error>::from)
    })?;
    assert_eq!(opened.len(), openers);
    Ok(())
}

#[test]
fn a_publication_counts_each_written_path_before_its_transaction_commits() -> TestResult {
    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let (a, b, gone) = (
        ProjectPath::new("a.rs")?,
        ProjectPath::new("b.rs")?,
        ProjectPath::new("gone.rs")?,
    );
    let first =
        published(view(tmp.path(), "p")?.publish(None, None, "first", None, &[put(&gone, "x")])?);
    // Four files under four steps: the row step alone moves one file once it finishes.
    let files = std::sync::Arc::new(crate::FileProgress::over(4));
    let counting =
        view(tmp.path(), "p")?.with_files(std::sync::Arc::clone(&files), crate::WriteStep::Rows);
    let changes = [
        put(&a, "a"),
        put(&b, "b"),
        GenerationChange {
            path: &gone,
            file: None,
        },
    ];
    let mut inside = None;
    published(counting.publish_with(
        Some(first.id),
        Some(first.id),
        "second",
        None,
        &changes,
        |_, _| {
            inside = Some(files.read());
            Ok(())
        },
    )?);
    assert_eq!(
        inside,
        Some((1, 4)),
        "each written path counts inside the transaction"
    );
    let again = std::sync::Arc::new(crate::FileProgress::over(4));
    let second = view(tmp.path(), "p")?
        .head()?
        .ok_or("the second publication is the head")?;
    view(tmp.path(), "p")?
        .with_files(std::sync::Arc::clone(&again), crate::WriteStep::Rows)
        .publish_with(
            Some(second.id),
            Some(first.id),
            "second",
            None,
            &changes,
            |_, _| Ok(()),
        )?;
    assert_eq!(
        again.read(),
        (1, 4),
        "a publication already current writes no row and finishes its step"
    );
    Ok(())
}

#[test]
fn a_workspace_publication_finishes_its_artifact_and_row_steps() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root);
    std::fs::write(root.join("lib.rs"), "pub fn amber() {}\n")?;
    std::fs::write(root.join("notes.md"), "# Notes\n")?;
    commit_all(root, "base");
    let visibility = SourceVisibility::default();
    let index = crate::WorkspaceIndex::build(
        root,
        crate::WorkspaceIndexLimits::default(),
        &visibility,
        &TextFileInclusion::default(),
    )?;
    let files = std::sync::Arc::new(crate::FileProgress::over(index.repository_file_count()));
    index.publish_repository_generation_on(
        "p",
        (
            super::RepositoryLexicalBounds {
                unit_bytes_max: 65_536,
            },
            super::PublicationWork::default(),
        ),
        false,
        None,
        (&visibility, 1),
        (&files, &|| false),
    )?;
    // Two of the four steps ran over every file: half of each file is written.
    let (done, total) = files.read();
    assert!(total >= 2, "{total}");
    assert_eq!(done, total / 2);
    Ok(())
}

#[test]
fn semantic_files_share_structural_contexts_and_select_their_exact_inputs() -> TestResult {
    use std::sync::Arc;
    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let view = view(tmp.path(), "contexts")?;
    let a = ProjectPath::new("a.ts")?;
    let b = ProjectPath::new("b.ts")?;
    let source = crate::test_capture("source");
    let change = |path, context, bytes| GenerationChange {
        path,
        file: Some(GenerationFile {
            semantic: Some((context, bytes)),
            ..GenerationFile::source("source", source.clone(), false)
        }),
    };
    let first = view.publish_commit(
        "first",
        None,
        &[
            change(&a, context(), b"a".as_slice()),
            change(&b, context(), b"b".as_slice()),
        ],
    )?;
    assert_eq!(
        view.semantic_candidate(&a, &source, context())?.as_deref(),
        Some(b"a".as_slice())
    );
    assert_eq!(
        view.semantic_candidate(&b, &source, context())?.as_deref(),
        Some(b"b".as_slice())
    );
    let db = Connection::open(&view.store.path)?;
    assert_eq!(rows(&db, "repo_semantic_contexts")?, 1);
    let changed = Arc::new(rift_analysis::StaticReplayContext {
        language: rift_syntax::ShippedLanguage::JavaScript,
        bytes: Arc::from(b"changed resolver inputs".as_slice()),
    });
    assert!(view.semantic_candidate(&a, &source, &changed)?.is_none());
    view.publish_commit(
        "second",
        Some(first.id),
        &[change(&a, &changed, b"new a".as_slice())],
    )?;
    let current = Arc::new(changed.as_ref().clone());
    assert_eq!(
        view.semantic_candidate(&a, &source, &current)?.as_deref(),
        Some(b"new a".as_slice())
    );
    assert_eq!(
        view.semantic_candidate(&a, &source, context())?.as_deref(),
        Some(b"a".as_slice())
    );
    assert_eq!(rows(&db, "repo_semantic_contexts")?, 2);
    Ok(())
}

#[test]
fn structural_scopes_share_seed_locks_and_keep_distinct_policies_independent() -> TestResult {
    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let policy = "selection".repeat(1024);
    let first = view(tmp.path(), &policy)?;
    let same = view(tmp.path(), &policy)?;
    let other = view(tmp.path(), "other selection")?;
    let wait = super::BusyWait::new(&|| false);
    assert_eq!(first.seed_scope(&wait)?, same.seed_scope(&wait)?);
    assert_ne!(first.seed_scope(&wait)?, other.seed_scope(&wait)?);
    let _first = first.claim_commit_seed(&|| false)?;
    let _other = other.claim_commit_seed(&|| false)?;
    Ok(())
}

#[test]
fn commit_seed_stops_waiting_for_a_database_writer_when_cancelled() -> TestResult {
    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let view = view(tmp.path(), "p")?;
    let locker = Connection::open(&view.store.path)?;
    locker.execute_batch("BEGIN IMMEDIATE")?;

    let error = view
        .claim_commit_seed(&|| true)
        .expect_err("a cancelled wait ends the commit seed");
    assert_eq!(
        error.slug(),
        rift_error::errors::index::workspace_cancelled::SLUG,
        "{error:?}"
    );
    locker.execute_batch("COMMIT")?;
    Ok(())
}

/// Bounds that write every file in a transaction of its own.
const ONE_FILE_PER_TRANSACTION: super::TransactionBounds = super::TransactionBounds {
    units_max: 1,
    bytes_max: usize::MAX,
};

/// What a reader finds in the published generation of `policy`: its stored files, its
/// document count and its ranking.
type Served = (
    std::collections::BTreeMap<ProjectPath, super::GenerationEntry>,
    Vec<Option<super::StoredFile>>,
    i64,
    Vec<crate::LexicalMatch>,
);

fn served(root: &Path, policy: &str) -> Result<Served, Box<dyn std::error::Error>> {
    let store = view(root, policy)?;
    let head = store.head()?.ok_or("published generation")?;
    let inventory = store.inventory(head.id, 64)?;
    let files = inventory
        .keys()
        .map(|path| store.file(head.id, path))
        .collect::<Result<_, _>>()?;
    let ranked = store.search_lexical(
        head.id,
        &ParsedQuery::parse("open close notes")?,
        QueryPhase::Broad,
        None,
    )?;
    Ok((
        inventory,
        files,
        documents(&store, head.id)?,
        ranked.into_matches(),
    ))
}

fn documents(store: &RepositoryView, generation: i64) -> Result<i64, rift_error::RiftError> {
    store.read("read document count", |db| {
        db.query_row(
            "SELECT documents FROM repo_generations WHERE id=?1",
            [generation],
            |row| row.get(0),
        )
    })
}

/// Counts the write turns a publication waits for: it gives its capacity back before each.
#[derive(Debug, Default)]
struct CountedTurns {
    transactions: std::sync::atomic::AtomicUsize,
    projections: std::sync::atomic::AtomicUsize,
}

impl super::WorkCapacity for CountedTurns {
    fn give_back(&self) {
        self.transactions
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    fn take(&self) -> Result<(), rift_error::RiftError> {
        self.projections
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}

impl crate::WorkspaceWorkers for rayon::ThreadPool {
    fn pool(&self) -> &rayon::ThreadPool {
        self
    }

    fn submit(&self, build: Box<dyn FnOnce() + Send>) {
        self.spawn(build);
    }
}

fn index_with_pressure(
    root: &Path,
    pressure: &std::sync::Arc<std::sync::atomic::AtomicUsize>,
) -> Result<crate::WorkspaceIndex, Box<dyn std::error::Error>> {
    use std::sync::Arc;

    let cache = WorkspaceContentCache::default().with_workers(
        Arc::new(rayon::ThreadPoolBuilder::new().num_threads(2).build()?),
        u64::MAX,
        Arc::clone(pressure),
        |_| Some(Box::new(())),
        || false,
        || Some(Box::new(())),
    );
    let index = crate::WorkspaceIndex::build_with_languages_cancellable_and_cache(
        root,
        crate::WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
        &rift_core::LanguageFileSelections::default(),
        &cache,
        &|| false,
    )?;
    Ok(index)
}

#[test]
fn a_joined_write_stops_between_files_and_rolls_back() -> TestResult {
    use std::sync::Arc;
    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    // Four equal steps over eight files give the row step two units.
    let files = Arc::new(crate::FileProgress::over(8));
    let view = view(tmp.path(), "joined")?.with_files(Arc::clone(&files), crate::WriteStep::Rows);
    let cancel = || files.read().0 >= 1;
    let wait = super::BusyWait::new(&cancel);
    let stage = view
        .stage((None, None), ("tree", None), 2, &wait)?
        .ok_or("stage")?;
    let a = ProjectPath::new("a.rs")?;
    let b = ProjectPath::new("b.rs")?;
    let error = stage
        .write(&[put(&a, "a"), put(&b, "b")], &wait)
        .expect_err("the first file cancelled the second");
    assert_eq!(
        error.slug(),
        rift_error::errors::index::workspace_cancelled::SLUG
    );
    assert_eq!(files.read(), (1, 8));
    let rows: i64 = view.read("count staged paths", |db| {
        db.query_row("SELECT count(*) FROM repo_paths", [], |row| row.get(0))
    })?;
    assert_eq!(rows, 0);
    assert!(view.head()?.is_none());
    Ok(())
}

#[test]
fn cancellation_before_publication_leaves_the_checkout_unchanged() -> TestResult {
    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let view = view(tmp.path(), "cancel")?;
    let cancelled = std::cell::Cell::new(false);
    let cancel = || cancelled.get();
    let wait = super::BusyWait::new(&cancel);
    let stage = view
        .stage((None, None), ("tree", None), 2, &wait)?
        .ok_or("stage")?;
    let a = ProjectPath::new("a.rs")?;
    let b = ProjectPath::new("b.rs")?;
    assert!(stage.write(&[put(&a, "a"), put(&b, "b")], &wait)?);
    let error = stage
        .publish(&wait, |_, _| {
            // The last rows are ready but the checkout has not advanced yet.
            cancelled.set(true);
            Ok(())
        })
        .expect_err("a cancelled generation must not become the head");
    assert_eq!(
        error.slug(),
        rift_error::errors::index::workspace_cancelled::SLUG
    );
    assert!(view.head()?.is_none());
    Ok(())
}

mod overlap {
    use super::super::{PublicationEdits, WorkCapacity};
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Barrier};

    #[derive(Debug)]
    struct Overlap {
        pool: rayon::ThreadPool,
        gate: Arc<Barrier>,
        lending: AtomicBool,
        projected: AtomicBool,
        files: Arc<crate::FileProgress>,
        edit: Arc<crate::WorkspaceIndex>,
        path: ProjectPath,
    }

    struct Permit(Arc<Barrier>);

    impl Drop for Permit {
        fn drop(&mut self) {
            self.0.wait();
        }
    }

    impl WorkCapacity for Overlap {
        fn take(&self) -> Result<(), rift_error::RiftError> {
            Ok(())
        }

        fn lend_projection(&self, bytes: usize) -> Option<(&rayon::ThreadPool, Box<dyn Send>)> {
            assert!(bytes > 1024 * 1024, "reserve the wider encoded rows");
            let gate = Arc::clone(&self.gate);
            self.pool.spawn(move || {
                gate.wait();
                gate.wait();
            });
            self.gate.wait();
            self.lending.store(true, Ordering::Release);
            Some((&self.pool, Box::new(Permit(Arc::clone(&self.gate)))))
        }

        fn give_back(&self) {
            if self.lending.swap(false, Ordering::AcqRel) {
                let before = self.files.read().0;
                self.gate.wait(); // let the worker start the next projection
                self.gate.wait(); // it has returned its permit
                assert_eq!(self.files.read().0, before + 1);
                self.projected.store(true, Ordering::Release);
            }
        }
    }

    impl PublicationEdits for Overlap {
        fn pending(
            &self,
            revision: &crate::WorkspaceRevision,
            _commit: Option<&str>,
        ) -> Option<(Arc<crate::WorkspaceIndex>, BTreeSet<ProjectPath>)> {
            (self.projected.load(Ordering::Acquire) && revision != self.edit.revision())
                .then(|| (Arc::clone(&self.edit), BTreeSet::from([self.path.clone()])))
        }
    }

    /// Hold the only projection worker until the writer asks for its database turn.
    /// A projected file counts as an artifact before any of the current rows commit.
    #[test]
    fn the_next_search_batch_is_prepared_during_the_write_and_yields_to_a_save() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        init(root);
        // The source fits one group. Its symbol rows occupy more than a MiB.
        let mut source = String::new();
        for n in 0..3_000 {
            use std::fmt::Write as _;
            writeln!(
                source,
                "fn read_the_next_document_from_the_workspace_{n}() {{}}"
            )?;
        }
        std::fs::write(root.join("a.rs"), source)?;
        commit_all(root, "first");
        std::fs::write(root.join("b.rs"), "fn before() {}")?;
        let pressure = Arc::default();
        let index = index_with_pressure(root, &pressure)?;
        let visibility = SourceVisibility::default();
        let store = view(root, "overlap")?;
        index.seed_repository_generations(&visibility, 1, &store, &|| false)?;
        std::fs::write(root.join("b.rs"), "fn close() {}")?;
        let probe = Arc::new(Overlap {
            pool: rayon::ThreadPoolBuilder::new().num_threads(1).build()?,
            gate: Arc::new(Barrier::new(2)),
            lending: AtomicBool::new(false),
            projected: AtomicBool::new(false),
            files: Arc::new(crate::FileProgress::over(8)),
            edit: Arc::new(index_with_pressure(root, &pressure)?),
            path: ProjectPath::new("b.rs")?,
        });
        let capacity: Arc<dyn WorkCapacity> = Arc::<Overlap>::clone(&probe);
        let work = crate::repository_generation::PublicationWork {
            capacity: Some(&capacity),
            edits: Some(&*probe),
            transaction: ONE_FILE_PER_TRANSACTION,
            ..crate::repository_generation::PublicationWork::default()
        };
        let bounds = crate::repository_generation::RepositoryLexicalBounds {
            unit_bytes_max: 65_536,
        };
        crate::workspace::RETAINED_BEFORE_EDIT.set(None);
        let written = index.publish_repository_generation_on(
            "overlap",
            (bounds, work),
            true,
            None,
            (&visibility, 1),
            (&probe.files, &|| false),
        )?;
        assert!(probe.projected.load(Ordering::Acquire));
        assert_eq!(written.as_ref(), Some(probe.edit.revision()));
        assert_eq!(crate::workspace::RETAINED_BEFORE_EDIT.get(), Some(0));
        probe.edit.publish_repository_generation_on(
            "fresh",
            (
                bounds,
                crate::repository_generation::PublicationWork::default(),
            ),
            true,
            None,
            (&visibility, 1),
            (&Arc::default(), &|| false),
        )?;
        assert_eq!(served(root, "overlap")?, served(root, "fresh")?);
        Ok(())
    }
}

#[test]
fn the_joined_write_releases_a_replaced_file_before_deriving_it_again() -> TestResult {
    use crate::workspace::RETAINED_BEFORE_EDIT;
    use std::fmt::Write as _;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Debug)]
    struct Edit {
        index: Arc<crate::WorkspaceIndex>,
        path: ProjectPath,
        commit: String,
        turns: Arc<CountedTurns>,
    }
    impl super::PublicationEdits for Edit {
        fn pending(
            &self,
            revision: &crate::WorkspaceRevision,
            commit: Option<&str>,
        ) -> Option<(Arc<crate::WorkspaceIndex>, BTreeSet<ProjectPath>)> {
            assert_eq!(commit, Some(self.commit.as_str()));
            if revision == self.index.revision() {
                return None;
            }
            // Both files were projected. Only the first fitted in the write.
            assert_eq!(self.turns.projections.load(Ordering::SeqCst), 2);
            Some((Arc::clone(&self.index), BTreeSet::from([self.path.clone()])))
        }
    }

    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root);
    std::fs::write(root.join("a.rs"), "fn first() {}")?;
    commit_all(root, "first");
    let mut source = String::new();
    for at in 0..8_000 {
        writeln!(source, "fn f{at:04}(){{}}")?;
    }
    std::fs::write(root.join("b.rs"), source)?;
    let pressure = Arc::new(AtomicUsize::new(0));
    let first = index_with_pressure(root, &pressure)?;
    let replacement = "fn replacement() {}";
    std::fs::write(root.join("b.rs"), replacement)?;
    // Import first so the save arrives between the two data writes.
    // A cold import would offer it a turn before either file was written.
    let store = view(root, "replace")?;
    let visibility = SourceVisibility::default();
    let seeded = first
        .seed_repository_generations(&visibility, 1, &store, &|| false)?
        .ok_or("seeded commit")?;
    let edit = Edit {
        commit: seeded.commit.ok_or("commit id")?,
        index: Arc::new(index_with_pressure(root, &pressure)?),
        path: ProjectPath::new("b.rs")?,
        turns: Arc::new(CountedTurns::default()),
    };
    pressure.store(1, Ordering::Release);
    RETAINED_BEFORE_EDIT.set(None);
    let capacity: Arc<dyn super::WorkCapacity> = Arc::<CountedTurns>::clone(&edit.turns);
    let work = super::PublicationWork {
        capacity: Some(&capacity),
        edits: Some(&edit),
        transaction: super::TransactionBounds {
            units_max: 16,
            bytes_max: usize::MAX,
        },
        ..super::PublicationWork::default()
    };
    let written = first.publish_repository_generation_on(
        "replace",
        (
            super::RepositoryLexicalBounds {
                unit_bytes_max: 65_536,
            },
            work,
        ),
        true,
        None,
        (&visibility, 1),
        (&Arc::default(), &|| false),
    )?;
    assert_eq!(written.as_ref(), Some(edit.index.revision()));
    assert_eq!(RETAINED_BEFORE_EDIT.get(), Some(0));
    assert_eq!(edit.turns.projections.load(Ordering::SeqCst), 3);
    let head = store.head()?.ok_or("head")?;
    assert_eq!(
        store
            .file(head.id, &edit.path)?
            .ok_or("replacement")?
            .source,
        replacement
    );
    Ok(())
}

/// A shortage of memory limits projection to one file at a time. Small
/// completed projections can still share a database transaction.
#[test]
fn pressure_keeps_projection_serial_but_commits_small_files_together() -> TestResult {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root);
    for n in 0..48 {
        std::fs::write(
            root.join(format!("unit{n}.rs")),
            format!("pub fn item{n}() {{}}\n"),
        )?;
    }
    commit_all(root, "add files");
    let visibility = SourceVisibility::default();
    let pressure = Arc::new(AtomicUsize::new(0));
    let index = index_with_pressure(root, &pressure)?;
    let publish = |policy, transaction| -> Result<_, rift_error::RiftError> {
        let turns = Arc::new(CountedTurns::default());
        let capacity: Arc<dyn super::WorkCapacity> = Arc::<CountedTurns>::clone(&turns);
        let published = index.publish_repository_generation_on(
            policy,
            (
                super::RepositoryLexicalBounds {
                    unit_bytes_max: 65_536,
                },
                super::PublicationWork {
                    capacity: Some(&capacity),
                    transaction,
                    ..super::PublicationWork::default()
                },
            ),
            false,
            None,
            (&visibility, 1),
            (&Arc::default(), &|| false),
        )?;
        assert!(published.is_some());
        Ok(turns)
    };
    publish("whole", super::TransactionBounds::default())?;
    pressure.store(1, Ordering::Release);
    let bounded = publish(
        "bounded",
        super::TransactionBounds {
            units_max: 16,
            bytes_max: 1024,
        },
    )?;
    let single = publish("single", ONE_FILE_PER_TRANSACTION)?;
    assert_eq!(bounded.projections.load(Ordering::SeqCst), 48);
    assert_eq!(served(root, "whole")?, served(root, "bounded")?);
    assert_eq!(served(root, "whole")?, served(root, "single")?);
    let turns = bounded.transactions.load(Ordering::SeqCst);
    assert!(
        (3..24).contains(&turns),
        "48 small files took {turns} write turns"
    );
    assert!(single.transactions.load(Ordering::SeqCst) >= 48);

    // With room for all rows, staging and publishing take the same turns.
    // The 48 data writes reduce to one, even across projection boundaries.
    let packed = publish("packed", super::TransactionBounds::default())?;
    assert_eq!(packed.projections.load(Ordering::SeqCst), 48);
    assert_eq!(served(root, "whole")?, served(root, "packed")?);
    assert_eq!(
        packed.transactions.load(Ordering::SeqCst) + 47,
        single.transactions.load(Ordering::SeqCst),
    );
    Ok(())
}

/// A wide transaction limit must not keep a whole tree of derived rows alive.
#[test]
fn the_writer_releases_projection_batches_before_the_last_file() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root);
    for n in 0..300 {
        std::fs::write(
            root.join(format!("unit{n}.rs")),
            format!("pub fn item{n}() {{}}\n"),
        )?;
    }
    commit_all(root, "add files");
    let visibility = SourceVisibility::default();
    let index = crate::WorkspaceIndex::build(
        root,
        crate::WorkspaceIndexLimits::default(),
        &visibility,
        &TextFileInclusion::default(),
    )?;
    let turns = std::sync::Arc::new(CountedTurns::default());
    let capacity: std::sync::Arc<dyn super::WorkCapacity> =
        std::sync::Arc::<CountedTurns>::clone(&turns);
    assert!(
        index
            .publish_repository_generation_on(
                "bounded",
                (
                    super::RepositoryLexicalBounds {
                        unit_bytes_max: 65_536
                    },
                    super::PublicationWork {
                        capacity: Some(&capacity),
                        ..super::PublicationWork::default()
                    }
                ),
                false,
                None,
                (&visibility, 1),
                (&std::sync::Arc::default(), &|| false),
            )?
            .is_some()
    );
    assert!(turns.transactions.load(std::sync::atomic::Ordering::SeqCst) >= 4);
    assert_eq!(
        turns.projections.load(std::sync::atomic::Ordering::SeqCst),
        2
    );
    let store = view(root, "bounded")?;
    let head = store.head()?.ok_or("published")?;
    assert_eq!(store.inventory(head.id, 300)?.len(), 300);
    Ok(())
}

/// A first index, an edit with a removal, and a full rewrite answer the same whether each
/// is written in one transaction or staged file by file.
#[test]
fn a_staged_publication_answers_as_one_transaction_does() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root);
    std::fs::write(root.join("open.rs"), "pub fn open() {}\n")?;
    std::fs::write(root.join("close.rs"), "pub fn close() {}\n")?;
    std::fs::write(root.join("notes.md"), "# Notes\n\nopen and close\n")?;
    commit_all(root, "base");
    let visibility = SourceVisibility::default();
    let publish = |refresh: bool| -> Result<(), Box<dyn std::error::Error>> {
        let index = crate::WorkspaceIndex::build(
            root,
            crate::WorkspaceIndexLimits::default(),
            &visibility,
            &TextFileInclusion::default(),
        )?;
        let mut turns = Vec::new();
        for (policy, transaction) in [
            ("whole", super::TransactionBounds::default()),
            ("staged", ONE_FILE_PER_TRANSACTION),
        ] {
            let taken = std::sync::Arc::new(CountedTurns::default());
            let capacity: std::sync::Arc<dyn super::WorkCapacity> =
                std::sync::Arc::<CountedTurns>::clone(&taken);
            assert!(
                index
                    .publish_repository_generation_on(
                        policy,
                        (
                            super::RepositoryLexicalBounds {
                                unit_bytes_max: 65_536,
                            },
                            super::PublicationWork {
                                capacity: Some(&capacity),
                                transaction,
                                ..super::PublicationWork::default()
                            },
                        ),
                        refresh,
                        None,
                        (&visibility, 1),
                        (&std::sync::Arc::default(), &|| false),
                    )?
                    .is_some()
            );
            turns.push(taken.transactions.load(std::sync::atomic::Ordering::SeqCst));
        }
        // Three files change each time: one transaction starts the stage, three fill it and
        // one publishes it, where the other policy takes one.
        assert_eq!(turns[1], turns[0] + 4, "the second policy is staged");
        Ok(())
    };
    publish(false)?;
    let first = served(root, "staged")?;
    assert_eq!(first, served(root, "whole")?);
    assert!(!first.3.is_empty());

    std::fs::write(root.join("open.rs"), "pub fn open() -> u8 { 1 }\n")?;
    std::fs::write(root.join("added.rs"), "pub fn open_again() {}\n")?;
    std::fs::remove_file(root.join("close.rs"))?;
    publish(false)?;
    let edited = served(root, "staged")?;
    assert_eq!(edited, served(root, "whole")?);
    assert_ne!(edited, first);

    publish(true)?;
    assert_eq!(served(root, "staged")?, edited);
    assert_eq!(served(root, "whole")?, edited);
    let db = Connection::open(&view(root, "staged")?.store.path)?;
    assert_eq!(rows(&db, "repo_stages")?, 0);
    Ok(())
}

#[test]
fn only_the_writer_and_the_exact_edit_can_read_an_unfinished_checkout() -> TestResult {
    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let writer = view(tmp.path(), "p")?;
    let reader = view(tmp.path(), "p")?;
    let (a, b) = (ProjectPath::new("a")?, ProjectPath::new("b")?);
    let wait = super::BusyWait::new(&|| false);
    let stage = writer
        .stage((None, None), ("edit", None), 2, &wait)?
        .ok_or("stage")?;
    let saved = crate::test_capture("saved");
    assert!(stage.write(&[put_key(&a, "saved", saved.clone())], &wait)?);
    assert!(stage.expose_edit(&wait)?);

    // Hand the id to an ordinary reader between the two file transactions.
    let id = reader.read("find the stage", |db| {
        db.query_row("SELECT generation FROM repo_stages", [], |row| {
            row.get::<_, i64>(0)
        })
    })?;
    let edit = reader.pin_edit("edit")?.ok_or("exposed edit")?;
    assert_eq!(edit.generation(), id);
    assert!(reader.file(id, &a).is_err());
    assert!(reader.inventory(id, 2).is_err());
    assert!(edit.second()?.is_none());
    assert!(reader.generation_size(id).is_err());
    assert!(reader.served_keys(id).is_err());
    assert!(reader.history_gaps(id, &["a".to_owned()]).is_err());
    assert!(reader.semantic_candidate(&a, &saved, context())?.is_none());
    assert_eq!(
        reader.publish(None, Some(id), "child", None, &[])?,
        PublishResult::Conflict
    );
    assert!(
        reader
            .stage((None, Some(id)), ("child", None), 1, &wait)?
            .is_none()
    );
    assert!(reader.publish_commit("child", Some(id), &[]).is_err());

    assert!(stage.write(&[put(&b, "rest")], &wait)?);
    let head = published(stage.publish(&wait, crate::repository_lexical::mark_ready)?);
    assert_eq!(head.id, id);
    assert_eq!(reader.inventory(id, 2)?.len(), 2);
    assert_eq!(reader.file(id, &a)?.ok_or("saved file")?.source, "saved");
    assert!(reader.semantic_candidate(&a, &saved, context())?.is_some());
    reader.publish_commit("child", Some(id), &[])?;
    Ok(())
}

#[test]
fn a_second_snapshot_of_an_edit_cannot_open_its_replacement() -> TestResult {
    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    std::fs::write(tmp.path().join("edited.rs"), "pub fn first() {}")?;
    commit_all(tmp.path(), "first");
    let index = crate::WorkspaceIndex::build(
        tmp.path(),
        crate::WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
    )?;
    let view = view(tmp.path(), "p")?;
    let path = ProjectPath::new("edited.rs")?;
    let wait = super::BusyWait::new(&|| false);
    let mut stage = view
        .stage((None, None), ("start", None), 1, &wait)?
        .ok_or("stage")?;
    let first = index.revision();
    assert!(stage.replace(&[put(&path, "first")], first, &wait)?);
    assert!(stage.expose_edit(&wait)?);
    let pin = view.pin_edit(&first.to_string())?.ok_or("first edit")?;

    let next = first.successor();
    assert!(stage.replace(&[put(&path, "second")], &next, &wait)?);
    assert!(stage.expose_edit(&wait)?);
    let head = published(stage.publish(&wait, crate::repository_lexical::mark_ready)?);
    assert_eq!(pin.generation(), head.id);
    assert_eq!(
        view.file(head.id, &path)?.ok_or("published")?.source,
        "second"
    );
    assert!(pin.second()?.is_none());
    let published = view.pin_revision(&next.to_string())?.ok_or("second edit")?;
    assert_eq!(
        published.second()?.ok_or("second snapshot")?.generation(),
        head.id
    );
    Ok(())
}

#[test]
fn a_save_runs_between_batches_of_an_abandoned_import() -> TestResult {
    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    std::fs::write(tmp.path().join("saved.rs"), "pub fn saved() {}")?;
    commit_all(tmp.path(), "current");
    let visibility = SourceVisibility::default();
    let index = crate::WorkspaceIndex::build(
        tmp.path(),
        crate::WorkspaceIndexLimits::default(),
        &visibility,
        &TextFileInclusion::default(),
    )?;
    let view = view(tmp.path(), "p")?;
    let wait = super::BusyWait::new(&|| false);
    let total = 300_i64;
    let paths = (0..total)
        .map(|n| ProjectPath::new(format!("file{n}.rs")))
        .collect::<Result<Vec<_>, _>>()?;
    let key = crate::test_capture("shared");
    let files = paths
        .iter()
        .map(|path| GenerationChange {
            path,
            file: Some(GenerationFile::source("shared", key.clone(), false)),
        })
        .collect::<Vec<_>>();
    let mut import = super::CommitWindow::new(&view);
    let templates = super::CommitTemplates::default();
    let size = (files.len(), files.len() * "shared".len());
    let root = import.prepare("root", None, &files, &templates, size, &wait)?;
    let child = import.prepare("child", Some(root.id), &[], &templates, size, &wait)?;
    drop(import);

    let mut checkout = view
        .stage((None, None), ("start", None), 1, &wait)?
        .ok_or("stage")?;
    let db = Connection::open(&view.store.path)?;
    assert_eq!(
        rows(&db, "repo_stages")?,
        3,
        "opening a checkout must not reap the import"
    );
    let saved = ProjectPath::new("saved.rs")?;
    let mut visible = false;
    super::complete(
        index.seed_in_turns(&visibility, 1, &view, || false, &mut || {
            let (remaining, child_held) = view.read("check cleanup progress", |db| {
                db.query_row(
                    "SELECT count(*),EXISTS(SELECT 1 FROM repo_stages WHERE generation=?2)
                     FROM repo_paths WHERE generation=?1",
                    [root.id, child.id],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, bool>(1)?)),
                )
            })?;
            // Queue the save only after cleanup has started, while the root still has files.
            if !visible && remaining > 0 && remaining < total {
                assert!(!child_held);
                assert!(checkout.replace(
                    &[put_key(&saved, "shared", key.clone())],
                    index.revision(),
                    &wait
                )?);
                assert!(checkout.expose_edit(&wait)?);
                assert!(view.pin_edit(&index.tree_revision())?.is_some());
                visible = true;
                return Ok(true);
            }
            Ok(false)
        }),
    )?;
    assert!(visible);
    assert_eq!(rows(&db, "repo_stages")?, 1);
    let head = published(checkout.publish(&wait, crate::repository_lexical::mark_ready)?);
    assert_eq!(
        view.file(head.id, &saved)?.ok_or("saved file")?.source,
        "shared"
    );
    Ok(())
}

/// Compaction between two transactions of a staged generation keeps its rows and its base;
/// a generation its writer left is deleted.
#[test]
fn compaction_keeps_a_staged_generation_and_deletes_an_abandoned_one() -> TestResult {
    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let view = view(tmp.path(), "p")?;
    let (a, b, c) = (
        ProjectPath::new("a")?,
        ProjectPath::new("b")?,
        ProjectPath::new("c")?,
    );
    let wait = super::BusyWait::new(&|| false);
    let base = view.publish_commit("base", None, &[put(&c, "c0")])?;
    let stage = view
        .stage((None, Some(base.id)), ("first", None), 2, &wait)?
        .ok_or("the checkout has no head yet")?;
    assert!(stage.write(&[put(&a, "a0")], &wait)?);
    // The commit is released, so the stage alone keeps its base.
    view.retain_commits(&BTreeSet::new())?;
    assert!(WorkspaceContentCache::compact_repository(tmp.path())?);
    assert_eq!(view.head()?, None, "a staged generation is no head");
    assert!(stage.write(&[put(&b, "b0")], &wait)?);
    let head = published(stage.publish(&wait, crate::repository_lexical::mark_ready)?);
    assert_eq!(view.head()?, Some(head.clone()));
    let inventory = view.inventory(head.id, 8)?;
    assert_eq!(inventory.keys().collect::<Vec<_>>(), [&a, &b, &c]);
    let stored = view.file(head.id, &a)?.ok_or("the first staged file")?;
    assert_eq!(stored.source, "a0");
    assert_eq!(
        stored.semantic.as_deref(),
        Some(b"shared semantic facts".as_slice())
    );
    let db = Connection::open(&view.store.path)?;
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM repo_paths WHERE lexical NOT IN
                (SELECT id FROM repo_lexical_projections)",
            [],
            |row| row.get::<_, i64>(0)
        )?,
        0
    );

    let left = view
        .stage((Some(head.id), Some(head.id)), ("second", None), 1, &wait)?
        .ok_or("the head is current")?;
    assert!(left.write(&[put(&a, "a1")], &wait)?);
    drop(left);
    assert_eq!(rows(&db, "repo_stages")?, 1);
    assert!(WorkspaceContentCache::compact_repository(tmp.path())?);
    assert_eq!(rows(&db, "repo_stages")?, 0);
    assert_eq!(rows(&db, "repo_generations")?, 1);
    assert_eq!(view.inventory(head.id, 8)?, inventory);
    Ok(())
}

fn lexical_payload(path: &ProjectPath, documents: usize) -> Result<Vec<u8>, serde_json::Error> {
    let records = (0..documents)
        .map(|index| crate::lexical::LexicalDocumentRecord {
            identity: format!("file/{path}/{index}"),
            path: path.as_str().to_owned(),
            kind: "text_file".to_owned(),
            byte_length: 1,
            byte_offset: Some(0),
            name: Some(format!("name{index}")),
            qualified_name: None,
            identifier_terms: None,
            signature: None,
            documentation: None,
            file_content: Some("x".to_owned()),
        })
        .collect::<Vec<_>>();
    serde_json::to_vec(&records)
}

fn change<'a>(path: &'a ProjectPath, text: &'a str, lexical: &'a [u8]) -> GenerationChange<'a> {
    GenerationChange {
        path,
        file: Some(GenerationFile {
            lexical: Some(LexicalRows::Encoded(lexical)),
            ..GenerationFile::source(text, crate::test_capture(text), false)
        }),
    }
}

/// A commit lands while a full rewrite of the same checkout is staged. The rewrite goes
/// over it, without the path it replaced and the path it removed.
#[test]
fn a_full_rewrite_leaves_out_the_paths_a_later_commit_wrote() -> TestResult {
    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let view = view(tmp.path(), "p")?;
    let paths = ["a", "b", "c", "d"]
        .into_iter()
        .map(ProjectPath::new)
        .collect::<Result<Vec<_>, _>>()?;
    let payloads = |documents: usize| {
        paths
            .iter()
            .map(|path| lexical_payload(path, documents))
            .collect::<Result<Vec<_>, _>>()
    };
    let wait = super::BusyWait::new(&|| false);
    let (one, two, three) = (payloads(1)?, payloads(2)?, payloads(3)?);
    let first = published(
        view.publish(
            None,
            None,
            "first",
            Some("commit-1"),
            &paths
                .iter()
                .zip(&one)
                .map(|(path, lexical)| change(path, "same", lexical))
                .collect::<Vec<_>>(),
        )?,
    );
    assert_eq!(documents(&view, first.id)?, 4);

    let rewrite = view
        .stage(
            (Some(first.id), Some(first.id)),
            ("first", Some("commit-1")),
            3,
            &wait,
        )?
        .ok_or("the first generation is current")?;
    assert!(rewrite.write(&[change(&paths[0], "same", &two[0])], &wait)?);
    let later = published(view.publish(
        Some(first.id),
        Some(first.id),
        "second",
        Some("commit-2"),
        &[
            change(&paths[0], "edited", &three[0]),
            GenerationChange {
                path: &paths[2],
                file: None,
            },
        ],
    )?);
    assert!(rewrite.write(
        &[
            change(&paths[1], "same", &two[1]),
            change(&paths[2], "same", &two[2]),
        ],
        &wait
    )?);
    let head = published(rewrite.publish(&wait, crate::repository_lexical::mark_ready)?);
    assert_ne!(head.id, later.id);
    assert_eq!(
        (head.revision.as_str(), head.commit.as_deref()),
        ("second", Some("commit-2"))
    );
    assert_eq!(view.head()?, Some(head.clone()));
    assert_eq!(
        view.inventory(head.id, 8)?.keys().collect::<Vec<_>>(),
        [&paths[0], &paths[1], &paths[3]]
    );
    assert_eq!(
        view.file(head.id, &paths[0])?.map(|file| file.source),
        Some("edited".to_owned())
    );
    // Three documents of the later commit's file and two of the rewritten one.
    assert_eq!(documents(&view, head.id)?, 6);

    // A staged tree that differs from the head it started from mixes with no other.
    let stale = view
        .stage((Some(head.id), Some(head.id)), ("third", None), 1, &wait)?
        .ok_or("the rewrite is current")?;
    assert!(stale.write(&[change(&paths[1], "third", &one[1])], &wait)?);
    let newest = published(view.publish(
        Some(head.id),
        Some(head.id),
        "fourth",
        None,
        &[change(&paths[0], "fourth", &one[0])],
    )?);
    assert_eq!(
        stale.publish(&wait, crate::repository_lexical::mark_ready)?,
        PublishResult::Conflict
    );
    let id = newest.id;
    assert_eq!(view.head()?, Some(newest));
    assert!(WorkspaceContentCache::compact_repository(tmp.path())?);
    assert_eq!(view.file(id, &paths[3])?.ok_or("oldest")?.source, "same");
    assert_eq!(view.file(id, &paths[1])?.ok_or("unchanged")?.source, "same");
    assert_eq!(view.file(id, &paths[0])?.ok_or("edited")?.source, "fourth");
    assert!(view.file(id, &paths[2])?.is_none());
    let db = Connection::open(&view.store.path)?;
    assert_eq!(rows(&db, "repo_stages")?, 0);
    Ok(())
}

/// Two staged generations fill at once, over the rows a third writer left behind. The next
/// stage deletes the abandoned rows, full-text rows included, and both others publish.
#[test]
fn cleanup_deletes_abandoned_rows_and_leaves_a_running_stage() -> TestResult {
    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let (left, running, next) = (
        view(tmp.path(), "left")?,
        view(tmp.path(), "running")?,
        view(tmp.path(), "next")?,
    );
    let (a, b) = (ProjectPath::new("a")?, ProjectPath::new("b")?);
    let (first, second) = (lexical_payload(&a, 2)?, lexical_payload(&b, 3)?);
    let wait = super::BusyWait::new(&|| false);
    let start = |view: &RepositoryView| -> Result<_, rift_error::RiftError> {
        let stage = view
            .stage((None, None), ("tree", None), 2, &wait)?
            .expect("the checkout has no head yet");
        super::complete(view.reap_abandoned(|| false, &mut || Ok(false)))?;
        Ok(stage)
    };
    let abandoned = start(&left)?;
    assert!(abandoned.write(&[change(&a, "a0", &first)], &wait)?);
    drop(abandoned);
    let waiting = start(&running)?;
    assert!(waiting.write(&[change(&a, "a0", &first)], &wait)?);

    let stage = start(&next)?;
    let db = Connection::open(&next.store.path)?;
    assert_eq!(rows(&db, "repo_stages")?, 2);
    assert_eq!(rows(&db, "repo_lexical_projections")?, 1);
    assert_eq!(rows(&db, "repo_lexical_documents")?, 2);
    assert_eq!(rows(&db, "repo_lexical_fts_docsize")?, 2);
    assert_eq!(rows(&db, "repo_lexical_trigram_docsize")?, 2);

    assert!(stage.write(&[change(&a, "a0", &first)], &wait)?);
    assert!(waiting.write(&[change(&b, "b0", &second)], &wait)?);
    assert!(stage.write(&[change(&b, "b0", &second)], &wait)?);
    for (view, stage) in [(&running, waiting), (&next, stage)] {
        let head = published(stage.publish(&wait, crate::repository_lexical::mark_ready)?);
        assert_eq!(view.head()?, Some(head.clone()));
        assert_eq!(documents(view, head.id)?, 5);
        assert_eq!(view.inventory(head.id, 8)?.len(), 2);
    }
    Ok(())
}

#[test]
fn a_write_splits_at_either_bound_and_keeps_a_large_file_alone() {
    let bounds = super::TransactionBounds {
        units_max: 4,
        bytes_max: 10,
    };
    let runs = |costs: &[(usize, usize)]| {
        bounds
            .runs(costs.to_vec(), |cost| *cost)
            .collect::<Vec<_>>()
    };
    assert_eq!(runs(&[]), [Vec::new()]);
    assert_eq!(
        runs(&[(2, 1), (2, 1), (1, 1)]),
        [vec![(2, 1), (2, 1)], vec![(1, 1)]]
    );
    assert_eq!(runs(&[(1, 6), (1, 6)]), [vec![(1, 6)], vec![(1, 6)]]);
    assert_eq!(
        runs(&[(1, 1), (9, 99), (1, 1)]),
        [vec![(1, 1)], vec![(9, 99)], vec![(1, 1)]]
    );
}

/// Records whether a publication holds its worker capacity.
#[derive(Debug)]
struct HeldCapacity(std::sync::atomic::AtomicBool);

impl super::WorkCapacity for HeldCapacity {
    fn give_back(&self) {
        self.0.store(false, std::sync::atomic::Ordering::SeqCst);
    }

    fn take(&self) -> Result<(), rift_error::RiftError> {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}

#[test]
fn a_one_file_publication_waits_for_another_writer() -> TestResult {
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::time::{Duration, Instant};

    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let view = view(tmp.path(), "p")?;
    let path = ProjectPath::new("edited")?;
    let base = published(view.publish(None, None, "before", None, &[put(&path, "before")])?);
    let locker = Connection::open(&view.store.path)?;
    locker.execute_batch("BEGIN IMMEDIATE")?;

    std::thread::scope(|scope| -> TestResult {
        let (release, held) = mpsc::channel();
        let other_writer = scope.spawn(move || {
            held.recv().expect("the test signals release");
            locker.execute_batch("COMMIT")
        });
        let (starting, ready) = mpsc::channel();
        let (finished, result) = mpsc::channel();
        let (view, path) = (&view, &path);
        scope.spawn(move || {
            let edit = || {
                view.publish(
                    Some(base.id),
                    Some(base.id),
                    "after",
                    None,
                    &[put(path, "after")],
                )
            };
            starting.send(()).expect("the test waits for the edit");
            finished
                .send(edit())
                .expect("the test waits for publication");
        });
        ready.recv()?;
        let held_for = Duration::from_millis(200);
        let started = Instant::now();
        let early = result.recv_timeout(held_for);
        // Keep holding for the full interval even if the publication returns early.
        std::thread::sleep(held_for.saturating_sub(started.elapsed()));
        release.send(())?;
        other_writer.join().expect("the other writer exits")?;

        match early {
            Err(RecvTimeoutError::Timeout) => {
                let edit = published(result.recv_timeout(Duration::from_secs(5))??);
                assert_eq!(view.head()?.map(|head| head.id), Some(edit.id));
                assert_eq!(
                    view.file(edit.id, path)?.ok_or("edited file")?.source,
                    "after"
                );
            }
            Ok(Err(error)) => panic!(
                "the edit ended while the write lock was held: {:?}",
                std::error::Error::source(&error).map(ToString::to_string)
            ),
            Ok(Ok(outcome)) => {
                panic!("the edit returned while the write lock was held: {outcome:?}")
            }
            Err(error) => return Err(error.into()),
        }
        Ok(())
    })
}

#[test]
fn history_fill_checks_cancellation_inside_the_write_turn() -> TestResult {
    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let store = view(tmp.path(), "policy")?;
    let path = ProjectPath::new("lib.rs")?;
    let commit = store.publish_commit("base", None, &[put(&path, "source")])?;
    let rows = [(path, b"[]".to_vec())].into();
    let turn = rift_core::write_turn(&store.store.path);
    let cancelled = || turn.try_lock().is_err();
    let defaults = crate::HistoryFillWait::default();
    let wait = super::BusyWait::for_history(defaults.budget, &cancelled, defaults.waiting);
    let error = store
        .fill_history_with_wait(commit.id, &rows, &wait)
        .expect_err("the fill was cancelled when it took the turn");
    assert_eq!(
        error.slug(),
        rift_error::errors::index::workspace_cancelled::SLUG
    );
    assert_eq!(store.fill_history(commit.id, &rows)?, 1);
    Ok(())
}

#[test]
fn history_fill_spends_one_budget_across_successful_batches() -> TestResult {
    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let store = view(tmp.path(), "policy")?;
    let a = ProjectPath::new("first.rs")?;
    let b = ProjectPath::new("second.rs")?;
    let commit = store.publish_commit("base", None, &[put(&a, "a"), put(&b, "b")])?;
    let writer = Connection::open(&store.store.path)?;
    let turn = rift_core::write_turn(&store.store.path);
    // Release the other writer only after the refused attempt gives back the turn.
    let release = || {
        if turn.try_lock().is_ok() && !writer.is_autocommit() {
            writer.execute_batch("COMMIT").expect("release the writer");
        }
        false
    };
    let defaults = crate::HistoryFillWait::default();
    let wait = super::BusyWait::for_history(defaults.budget, &release, defaults.waiting);
    let batch = |path| -> TestResult {
        writer.execute_batch("BEGIN IMMEDIATE")?;
        let rows = [(path, b"[]".to_vec())].into();
        assert_eq!(store.fill_history_with_wait(commit.id, &rows, &wait)?, 1);
        Ok(())
    };
    batch(a)?;
    let remaining = wait.left.get();
    batch(b)?;
    assert!(remaining < defaults.budget && wait.left.get() < remaining);
    Ok(())
}

/// A second connection holds the database's write lock when a batch begins and releases it
/// only once that batch waits. The batch then goes through, and the generation answers as
/// one written without the other connection does.
#[test]
fn a_staged_batch_waits_for_another_writer_and_answers_the_same() -> TestResult {
    use std::sync::atomic::Ordering;

    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let (a, b) = (ProjectPath::new("a")?, ProjectPath::new("b")?);
    let quiet = super::BusyWait::new(&|| false);
    // Both stores take the same captures: a second one of equal text has a stat of its own.
    let batches = [[put(&a, "a0")], [put(&b, "b0")]];
    let undisturbed = view(tmp.path(), "undisturbed")?;
    let stage = undisturbed
        .stage((None, None), ("tree", None), 2, &quiet)?
        .ok_or("the checkout has no head yet")?;
    assert!(stage.write(&batches[0], &quiet)?);
    assert!(stage.write(&batches[1], &quiet)?);
    published(stage.publish(&quiet, crate::repository_lexical::mark_ready)?);

    let capacity = std::sync::Arc::new(HeldCapacity(true.into()));
    let lent: std::sync::Arc<dyn super::WorkCapacity> =
        std::sync::Arc::<HeldCapacity>::clone(&capacity);
    let disturbed = view(tmp.path(), "disturbed")?.with_capacity(lent);
    let turn = rift_core::write_turn(&disturbed.store.path);
    let other = std::cell::RefCell::new(None::<Connection>);
    let waited = std::cell::Cell::new(0);
    // Release only in a pause, outside the write turn.
    let release = || {
        waited.set(waited.get() + 1);
        assert!(turn.try_lock().is_ok(), "a pause holds no write turn");
        assert!(
            !capacity.0.load(Ordering::SeqCst),
            "a pause holds no worker capacity"
        );
        if let Some(other) = other.borrow_mut().take() {
            other
                .execute_batch("COMMIT")
                .expect("release the write lock");
        }
    };
    let mut wait = super::BusyWait::new(&|| false);
    wait.on_pause = Some(&release);
    let stage = disturbed
        .stage((None, None), ("tree", None), 2, &wait)?
        .ok_or("the checkout has no head yet")?;
    assert!(stage.write(&batches[0], &wait)?);
    assert_eq!(waited.get(), 0);
    super::WorkCapacity::take(capacity.as_ref())?;
    let writer = Connection::open(&disturbed.store.path)?;
    writer.execute_batch("BEGIN IMMEDIATE")?;
    *other.borrow_mut() = Some(writer);
    assert!(stage.write(&batches[1], &wait)?);
    assert_eq!(waited.get(), 1);
    published(stage.publish(&wait, crate::repository_lexical::mark_ready)?);
    assert_eq!(
        served(tmp.path(), "disturbed")?,
        served(tmp.path(), "undisturbed")?
    );
    Ok(())
}

#[test]
fn a_cancelled_checkout_cannot_publish_on_its_last_retry() -> TestResult {
    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let store = view(tmp.path(), "policy")?;
    let quiet = super::BusyWait::new(&|| false);
    let stage = store
        .stage((None, None), ("tree", None), 1, &quiet)?
        .ok_or("the checkout has no head yet")?;
    let path = ProjectPath::new("lib.rs")?;
    assert!(stage.write(&[put(&path, "source")], &quiet)?);
    let writer = Connection::open(&store.store.path)?;
    writer.execute_batch("BEGIN IMMEDIATE")?;
    let turn = rift_core::write_turn(&store.store.path);
    // Let the first attempt meet the busy database. Release during the pause
    // and make cancellation visible from the next poll onwards.
    let cancelled = || {
        if writer.is_autocommit() {
            return true;
        }
        if turn.try_lock().is_ok() {
            writer.execute_batch("COMMIT").expect("release the writer");
        }
        false
    };
    let wait = super::BusyWait::new(&cancelled);
    let error = stage
        .publish(&wait, crate::repository_lexical::mark_ready)
        .expect_err("the retry must observe cancellation");
    assert_eq!(
        error.slug(),
        rift_error::errors::index::workspace_cancelled::SLUG
    );
    assert!(writer.is_autocommit());
    assert!(store.head()?.is_none());
    Ok(())
}

#[test]
fn cancellation_inside_the_writer_rolls_back_publication() -> TestResult {
    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let store = view(tmp.path(), "p")?;
    let stopped = std::cell::Cell::new(false);
    let cancel = |_: &rusqlite::Transaction<'_>, _| {
        stopped.set(true);
        Ok(())
    };
    let error = store
        .publish_with_wait(
            (None, None),
            "tree",
            None,
            &[],
            &super::BusyWait::new(&|| stopped.get()),
            cancel,
        )
        .expect_err("the writer was cancelled before commit");
    assert_eq!(
        error.slug(),
        rift_error::errors::index::workspace_cancelled::SLUG
    );
    assert!(store.head()?.is_none());
    Ok(())
}

/// A staged batch that meets another writer ends when it is cancelled, and answers the
/// database's refusal once its waiting time is used up.
#[test]
fn a_staged_batch_stops_waiting_when_cancelled_or_out_of_time() -> TestResult {
    use rift_error::errors::index::{database_failed, workspace_cancelled};

    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let view = view(tmp.path(), "p")?;
    let path = ProjectPath::new("a")?;
    let stage = view
        .stage(
            (None, None),
            ("tree", None),
            1,
            &super::BusyWait::new(&|| false),
        )?
        .ok_or("the checkout has no head yet")?;
    let writer = Connection::open(&view.store.path)?;
    writer.execute_batch("BEGIN IMMEDIATE")?;
    let cancelled = stage
        .write(&[put(&path, "a0")], &super::BusyWait::new(&|| true))
        .expect_err("a cancelled wait ends the write");
    assert_eq!(cancelled.slug(), workspace_cancelled::SLUG);
    let spent = super::BusyWait::new(&|| false);
    spent.left.set(std::time::Duration::ZERO);
    let refused = stage
        .write(&[put(&path, "a0")], &spent)
        .expect_err("a wait out of time answers the refusal");
    assert_eq!(refused.slug(), database_failed::SLUG);
    writer.execute_batch("COMMIT")?;
    assert!(stage.write(&[put(&path, "a0")], &super::BusyWait::new(&|| false))?);
    Ok(())
}

#[test]
fn repeated_edits_bound_the_line_of_a_checkout_and_keep_the_latest_file() -> TestResult {
    let directory = tempfile::tempdir()?;
    init(directory.path());
    let store = view(directory.path(), "edits")?;
    let path = ProjectPath::new("edited.rs")?;
    let mut head = None;
    for number in 0..40 {
        let source = format!("pub fn edited{number}() {{}}\n");
        let generation = published(store.publish(
            head,
            head,
            &number.to_string(),
            None,
            &[put(&path, &source)],
        )?);
        head = Some(generation.id);
        assert_eq!(
            store.file(generation.id, &path)?.ok_or("file")?.source,
            source
        );
    }
    store.wait_for_folds();
    let depth: i64 = store.read("count parents", |db| {
        db.query_row(
            &format!(
                "{} SELECT max(depth) FROM ancestors",
                super::read::ANCESTORS
            ),
            [head],
            |row| row.get(0),
        )
    })?;
    assert!(depth <= 32, "checkout has {depth} parents");
    Ok(())
}

#[test]
fn the_edit_that_crosses_the_depth_limit_only_publishes_its_files() -> TestResult {
    let directory = tempfile::tempdir()?;
    init(directory.path());
    let store = view(directory.path(), "edits")?;
    let path = ProjectPath::new("edited.rs")?;
    let mut head = None;
    for number in 0..40 {
        let source = format!("pub fn edited{number}() {{}}\n");
        let generation = published(store.publish_with(
            head,
            head,
            &number.to_string(),
            None,
            &[put(&path, &source)],
            |tx, _| {
                // A temporary trigger watches this connection alone. Maintenance
                // can retire ancestors as soon as the edit commits.
                tx.execute_batch(
                    "CREATE TEMP TRIGGER editing BEFORE DELETE ON main.repo_generations
                    BEGIN SELECT RAISE(ABORT,'fold in edit transaction'); END;",
                )
            },
        )?);
        head = Some(generation.id);
        assert_eq!(
            store.file(generation.id, &path)?.ok_or("file")?.source,
            source
        );
    }
    Ok(())
}

#[test]
fn repository_compaction_allows_a_publication_between_tables() -> TestResult {
    let directory = tempfile::tempdir()?;
    init(directory.path());
    let store = view(directory.path(), "edits")?;
    let path = ProjectPath::new("edited.rs")?;
    let first = published(store.publish(None, None, "one", None, &[put(&path, "first")])?);
    let next = std::cell::Cell::new(None);
    WorkspaceContentCache::compact_repository_with_progress(directory.path(), &|step| {
        if matches!(
            step,
            rift_protocol::lock::IndexCompactStep::Tables { done: 1, .. }
        ) {
            assert!(
                store.store.writer.try_lock().is_ok(),
                "an edit needs the write turn"
            );
            let id = Some(first.id);
            let edit = published(
                store
                    .publish(id, id, "two", None, &[put(&path, "second")])
                    .expect("publish"),
            );
            assert_eq!(
                store
                    .file(edit.id, &path)
                    .expect("reader")
                    .expect("file")
                    .source,
                "second"
            );
            next.set(Some(edit.id));
        }
    })?;
    assert_eq!(
        store
            .file(next.get().ok_or("publication")?, &path)?
            .ok_or("file")?
            .source,
        "second"
    );
    Ok(())
}

#[test]
fn an_inventory_walk_uses_a_snapshot_apart_from_the_edit_reader() -> TestResult {
    let directory = tempfile::tempdir()?;
    init(directory.path());
    let store = view(directory.path(), "inventory")?;
    let path = ProjectPath::new("one.rs")?;
    let key = crate::test_capture("one");
    let head = published(store.publish(
        None,
        None,
        "one",
        None,
        &[put_key(&path, "one", key.clone())],
    )?);
    // Interrupt any statement that tries to borrow the connection for file lookups.
    store.read("reserve edit reader", |db| {
        db.progress_handler(1, Some(|| true))
    })?;
    let files = store.inventory(head.id, 2)?;
    store.read("release edit reader", |db| {
        db.progress_handler(0, None::<fn() -> bool>)
    })?;
    assert_eq!(files[&path].file_key, key);
    assert_eq!(store.file(head.id, &path)?.ok_or("file")?.source, "one");
    Ok(())
}

#[test]
fn stored_replay_fits_in_a_frame_and_refuses_excess_output() -> TestResult {
    let directory = tempfile::tempdir()?;
    init(directory.path());
    let store = view(directory.path(), "replay")?;
    let path = ProjectPath::new("edited.ts")?;
    let key = crate::test_capture("source");
    let plain = b"static replay".repeat(4096);
    let mut change = put_key(&path, "source", key.clone());
    change.file.as_mut().ok_or("file")?.semantic = Some((context(), &plain));
    let first = published(store.publish(None, None, "one", None, &[change])?);
    let db = Connection::open(&store.store.path)?;
    let frame: Vec<u8> = db.query_row("SELECT replay_zstd FROM repo_semantic", [], |row| {
        row.get(0)
    })?;
    assert!(frame.len() < plain.len());
    assert_eq!(
        store.semantic_candidate(&path, &key, context())?.as_deref(),
        Some(plain.as_slice())
    );
    let file = || store.file(first.id, &path);
    assert_eq!(
        file()?.ok_or("file")?.semantic.as_deref(),
        Some(plain.as_slice())
    );
    let excess = zstd::bulk::compress(
        &vec![0; rift_analysis::StaticReplayArtifact::BYTES_MAX + 1],
        1,
    )?;
    db.execute("UPDATE repo_semantic SET replay_zstd=?1", [excess])?;
    assert!(store.semantic_candidate(&path, &key, context())?.is_none());
    let saved = file()?.ok_or("file")?;
    assert_eq!(saved.source, "source");
    assert!(saved.semantic.is_none());
    Ok(())
}

#[test]
fn maintenance_leaves_wal_reuse_to_the_next_writer() -> TestResult {
    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let view = view(tmp.path(), "p")?;
    let path = ProjectPath::new("source.rs")?;
    let head = published(view.publish(None, None, "one", None, &[put(&path, "source")])?);
    let wal = view.store.path.with_file_name(format!(
        "{}-wal",
        view.store
            .path
            .file_name()
            .ok_or("database")?
            .to_string_lossy()
    ));
    let bytes = std::fs::metadata(&wal)?.len();
    assert!(bytes > 0);
    // The first publication has the turn for its next transaction.
    let turn = rift_core::write_turn(&view.store.path);
    let writing = turn.blocking_lock();
    assert!(crate::compaction::checkpoint(&view.store.path)?);
    assert_eq!(std::fs::metadata(&wal)?.len(), bytes);
    drop(writing);
    let next = published(view.publish(
        Some(head.id),
        Some(head.id),
        "two",
        None,
        &[put(&path, "edit")],
    )?);
    // New pages between the copy and the reset are never copied under
    // the write lock, even if the writer already gave its turn back.
    let db = Connection::open(&view.store.path)?;
    let written = std::fs::metadata(&wal)?.len();
    assert!(written > 0);
    assert!(crate::compaction::truncate_if_idle(&view.store.path, &db)?);
    assert_eq!(std::fs::metadata(&wal)?.len(), written);
    assert_eq!(view.file(next.id, &path)?.ok_or("edited")?.source, "edit");
    assert!(!crate::compaction::checkpoint(&view.store.path)?);
    assert_eq!(std::fs::metadata(&wal)?.len(), 0);
    Ok(())
}

#[test]
fn populated_repository_layout_rebuilds_to_the_same_rows_as_a_cold_index() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    init(root);
    std::fs::write(
        root.join("lib.ts"),
        "export function entry() { return target(); }\nfunction target() { return 1; }\n",
    )?;
    commit_all(root, "functions");
    let visibility = SourceVisibility::default();
    let publish = |policy: &str| -> Result<RepositoryView, Box<dyn std::error::Error>> {
        let index = crate::WorkspaceIndex::build(
            root,
            crate::WorkspaceIndexLimits::default(),
            &visibility,
            &TextFileInclusion::default(),
        )?;
        assert!(index.publish_repository_generation(
            policy,
            super::RepositoryLexicalBounds {
                unit_bytes_max: 65_536
            },
            false,
            None,
            (&visibility, 1),
            &|| false
        )?);
        view(root, policy)
    };
    let store = publish("local")?;
    let db = Connection::open(&store.store.path)?;
    drop(store);
    for table in [
        "repo_views",
        "repo_commits",
        "repo_lexical_documents",
        "repo_semantic",
    ] {
        assert!(rows(&db, table)? > 0, "{table}");
    }
    db.execute_batch("ALTER TABLE repo_semantic RENAME COLUMN replay_zstd TO replay; UPDATE repo_semantic SET replay=x'01';")?;
    drop(db);
    assert!(view(root, "local")?.head()?.is_none());
    let rebuilt = publish("local")?;
    let cold = publish("cold")?;
    let head = rebuilt.head()?.ok_or("rebuilt head")?;
    let complete = cold.head()?.ok_or("cold head")?;
    let paths = rebuilt.inventory(head.id, 32)?;
    assert!(!paths.is_empty());
    assert!(paths.keys().eq(cold.inventory(complete.id, 32)?.keys()));
    for path in paths.keys() {
        assert_eq!(
            stored_rows(rebuilt.file(head.id, path)?),
            stored_rows(cold.file(complete.id, path)?)
        );
    }
    Ok(())
}
