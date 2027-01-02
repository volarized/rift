use super::*;
use rift_protocol::identity::SourceTarget;

const FILES: &[(&str, &str)] = &[
    ("shared.py", "def shared():\n    return 1\n"),
    ("src/kept.py", "def kept():\n    return 1\n"),
    ("src/gone.py", "def gone():\n    return 1\n"),
    ("lib/hidden.py", "def hidden():\n    return 1\n"),
    ("lib/present.py", "def present():\n    return 1\n"),
    ("lib/note.txt", "before\n"),
    ("lib/data.bin", "\0before"),
];

fn saved(root: &Path) -> TestResult<LocalState> {
    Ok(LocalState {
        worktree: Some(root.to_str().ok_or("worktree path")?.to_owned()),
        ..Default::default()
    })
}

fn answer(current: &ReadService, from: LocalState, to: LocalState) -> TestResult<ChangeResult> {
    let selection = ChangeSelection {
        from,
        to,
        ..Default::default()
    };
    let (root, limits) = (current.index().root(), current.workspace_limits());
    Ok(whole_change(root, &selection, current, limits)?)
}

fn from_head(current: &ReadService) -> TestResult<ChangeResult> {
    let head = LocalState {
        revision: Some("HEAD".into()),
        ..Default::default()
    };
    answer(current, head, LocalState::default())
}

fn paths(answer: &ChangeResult) -> TestResult<Vec<(String, ChangeKind)>> {
    let mut rows = answer
        .changes
        .iter()
        .map(|change| {
            let identity = change
                .before
                .as_ref()
                .or(change.after.as_ref())
                .ok_or("source")?;
            let SourceTarget::Path(path) = identity.source.target() else {
                return Err("a file source".into());
            };
            Ok((path.to_owned(), change.kind))
        })
        .collect::<TestResult<Vec<_>>>()?;
    rows.sort_by(|left, right| left.0.cmp(&right.0));
    rows.dedup();
    Ok(rows)
}

/// Missing skipped symbols, text and binary files are unchanged on both live sides.
#[test]
fn sparse_checkouts_compare_only_saved_files() -> TestResult {
    for mode in ["--cone", "--no-cone"] {
        let fixture = Fixture::baseline(FILES)?;
        let root = fixture.directory.path();
        let pattern = if mode == "--cone" { "src" } else { "/src/" };
        git(
            root,
            &["sparse-checkout", "set", mode, "--no-sparse-index", pattern],
        );
        let live = saved(root)?;
        let head = LocalState {
            revision: Some("HEAD".into()),
            ..live.clone()
        };
        let staged = LocalState {
            cached: true,
            ..live.clone()
        };
        let current = published(root)?;
        for selected in [&head, &staged] {
            assert!(
                answer(&current, selected.clone(), live.clone())?
                    .changes
                    .is_empty()
            );
            assert!(
                answer(&current, live.clone(), selected.clone())?
                    .changes
                    .is_empty()
            );
        }
        assert!(
            answer(&current, head.clone(), staged.clone())?
                .changes
                .is_empty()
        );
        assert_eq!(current.commits_in_memory(), 0);
        let search = fixture.search(&json!({"change": {"from": {"revision": "HEAD"}}}))?;
        assert!(search.results.is_empty());
        write_all(root, &FILES[4..])?;
        let materialized = published(root)?;
        assert!(from_head(&materialized)?.changes.is_empty());

        write_all(
            root,
            &[
                ("src/kept.py", "def kept():\n    return 2\n"),
                ("lib/present.py", "def present():\n    return 2\n"),
                ("lib/note.txt", "after\n"),
                ("lib/data.bin", "\0after"),
            ],
        )?;
        fs::remove_file(root.join("src/gone.py"))?;
        let snapshot = rift_history::GitIndexSource::open(root)
            .ok_or("index")?
            .snapshot()
            .ok_or("snapshot")?;
        assert!(snapshot.skips_worktree("lib/present.py"));
        let current = published(root)?;
        for selected in [head, staged] {
            let result = answer(&current, selected.clone(), live.clone())?;
            assert_eq!(
                paths(&result)?,
                [
                    ("lib/data.bin".into(), ChangeKind::Modified),
                    ("lib/note.txt".into(), ChangeKind::Modified),
                    ("lib/present.py".into(), ChangeKind::Modified),
                    ("src/gone.py".into(), ChangeKind::Removed),
                    ("src/kept.py".into(), ChangeKind::Modified),
                ],
                "{mode}: {result:?}"
            );
            let reverse = answer(&current, live.clone(), selected)?;
            assert_eq!(
                paths(&reverse)?
                    .iter()
                    .filter(|(_, kind)| *kind == ChangeKind::Added)
                    .map(|(path, _)| path.as_str())
                    .collect::<Vec<_>>(),
                ["src/gone.py"]
            );
        }
    }
    Ok(())
}

/// Sparse directory entries cover descendants, including a workspace below the Git root.
#[test]
fn a_sparse_index_omits_missing_descendants_from_change() -> TestResult {
    let fixture = Fixture::baseline(FILES)?;
    let root = fixture.directory.path();
    git(
        root,
        &["sparse-checkout", "set", "--cone", "--sparse-index", "src"],
    );
    let snapshot = rift_history::GitIndexSource::open(root)
        .ok_or("index")?
        .snapshot()
        .ok_or("snapshot")?;
    assert!(snapshot.skips_worktree("lib/hidden.py"));
    assert!(!snapshot.skips_worktree("lib/absent.py"));
    assert!(!snapshot.skips_worktree("library/hidden.py"));
    fs::create_dir(root.join("lib"))?;
    let nested = rift_history::GitIndexSource::open(&root.join("lib"))
        .ok_or("nested index")?
        .snapshot()
        .ok_or("nested snapshot")?;
    assert!(nested.skips_worktree("hidden.py"));
    let head = LocalState {
        revision: Some("HEAD".into()),
        ..Default::default()
    };
    let staged = LocalState {
        cached: true,
        ..Default::default()
    };
    let current = published(root)?;
    assert!(
        answer(&current, head.clone(), staged.clone())?
            .changes
            .is_empty()
    );
    assert!(answer(&current, staged, head)?.changes.is_empty());
    let current = published(root)?;
    assert!(from_head(&current)?.changes.is_empty());
    write_all(
        root,
        &[("lib/present.py", "def present():\n    return 2\n")],
    )?;
    fs::remove_file(root.join("src/gone.py"))?;
    let current = published(root)?;
    assert_eq!(
        paths(&from_head(&current)?)?,
        [
            ("lib/present.py".into(), ChangeKind::Modified),
            ("src/gone.py".into(), ChangeKind::Removed),
        ]
    );
    Ok(())
}

#[test]
fn a_sparse_tree_covers_the_remaining_file_but_not_a_staged_deletion() -> TestResult {
    let fixture = Fixture::baseline(FILES)?;
    let root = fixture.directory.path();
    git(root, &["rm", "lib/hidden.py"]);
    git(
        root,
        &["sparse-checkout", "set", "--cone", "--sparse-index", "src"],
    );
    let snapshot = rift_history::GitIndexSource::open(root)
        .ok_or("index")?
        .snapshot()
        .ok_or("snapshot")?;
    assert!(snapshot.skips_worktree("lib/present.py"));
    assert!(!snapshot.skips_worktree("lib/hidden.py"));
    let current = published(root)?;
    assert_eq!(
        paths(&from_head(&current)?)?,
        [("lib/hidden.py".into(), ChangeKind::Removed)]
    );
    let head = LocalState {
        revision: Some("HEAD".into()),
        ..Default::default()
    };
    assert_eq!(
        paths(&answer(&current, LocalState::default(), head)?)?,
        [("lib/hidden.py".into(), ChangeKind::Added)]
    );
    Ok(())
}

/// Each linked worktree consults its own index, including on the staged side.
#[test]
fn different_sparse_worktrees_do_not_invent_removals() -> TestResult {
    let fixture = Fixture::baseline(FILES)?;
    let root = fixture.directory.path();
    let directory = tempfile::tempdir()?;
    let linked = directory.path().join("linked");
    let linked_name = linked.to_str().ok_or("linked worktree path")?;
    git(root, &["worktree", "add", "-b", "other", linked_name]);
    git(
        root,
        &[
            "sparse-checkout",
            "set",
            "--cone",
            "--no-sparse-index",
            "src",
        ],
    );
    git(
        &linked,
        &[
            "sparse-checkout",
            "set",
            "--cone",
            "--no-sparse-index",
            "lib",
        ],
    );
    let (main, other) = (saved(root)?, saved(&linked)?);
    let current = published(root)?;
    let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
    assert!(
        answer(&current, main.clone(), other.clone())?
            .changes
            .is_empty()
    );
    let warnings = compare_warnings(&mut drain);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    let fields: Value = serde_json::from_str(&warnings[0])?;
    assert_eq!(fields["files"], "6");
    assert!(
        answer(&current, other.clone(), main.clone())?
            .changes
            .is_empty()
    );
    for live in [&main, &other] {
        let head = LocalState {
            revision: Some("HEAD".into()),
            ..live.clone()
        };
        let staged = LocalState {
            cached: true,
            ..live.clone()
        };
        assert!(answer(&current, head, live.clone())?.changes.is_empty());
        assert!(answer(&current, staged, live.clone())?.changes.is_empty());
    }
    fs::write(linked.join("shared.py"), "def shared():\n    return 2\n")?;
    for (from, to) in [(main.clone(), other.clone()), (other, main)] {
        assert_eq!(
            paths(&answer(&current, from, to)?)?,
            [("shared.py".into(), ChangeKind::Modified),]
        );
    }
    Ok(())
}

/// Neither assume-unchanged nor removal from the index is skip-worktree.
#[test]
fn other_index_marks_keep_missing_files_removed() -> TestResult {
    let fixture = Fixture::baseline(FILES)?;
    let root = fixture.directory.path();
    git(root, &["update-index", "--assume-unchanged", "src/gone.py"]);
    git(root, &["rm", "--cached", "lib/hidden.py"]);
    fs::remove_file(root.join("src/gone.py"))?;
    fs::remove_file(root.join("lib/hidden.py"))?;
    let current = published(root)?;
    assert_eq!(
        paths(&from_head(&current)?)?,
        [
            ("lib/hidden.py".into(), ChangeKind::Removed),
            ("src/gone.py".into(), ChangeKind::Removed),
        ]
    );
    Ok(())
}

#[test]
fn conflict_entries_are_not_outside_the_sparse_checkout() -> TestResult {
    let fixture = Fixture::baseline(FILES)?;
    let root = fixture.directory.path();
    git(root, &["checkout", "-b", "other"]);
    fs::write(root.join("src/gone.py"), "def gone():\n    return 2\n")?;
    commit_all(root, "other");
    git(root, &["checkout", "main"]);
    fs::write(root.join("src/gone.py"), "def gone():\n    return 3\n")?;
    commit_all(root, "main");
    merge_conflict(root, "other");
    let snapshot = rift_history::GitIndexSource::open(root)
        .ok_or("index")?
        .snapshot()
        .ok_or("snapshot")?;
    assert!(!snapshot.skips_worktree("src/gone.py"));
    fs::remove_file(root.join("src/gone.py"))?;
    let current = published(root)?;
    assert_eq!(
        paths(&from_head(&current)?)?,
        [("src/gone.py".into(), ChangeKind::Removed),]
    );
    Ok(())
}
/// A skipped submodule outside the checkout is not a removal.
#[test]
fn a_sparse_submodule_is_not_removed() -> TestResult {
    for index in ["--no-sparse-index", "--sparse-index"] {
        let (fixture, _child) = child_at("lib/sub")?;
        let root = fixture.directory.path();
        write_all(root, &[("src/kept.py", "def kept(): pass\n")])?;
        commit_all(root, "included file");
        git(root, &["submodule", "deinit", "-q", "-f", "lib/sub"]);
        git(root, &["sparse-checkout", "set", "--cone", index, "src"]);
        if root.join("lib/sub").exists() {
            fs::remove_dir(root.join("lib/sub"))?;
        }
        assert!(!root.join("lib/sub").exists());
        let held = rift_history::GitIndexSource::open(root)
            .ok_or("index")?
            .snapshot()
            .ok_or("snapshot")?;
        assert!(held.skips_worktree("lib/sub"));
        let current = published(root)?;
        let result = from_head(&current)?;
        assert!(result.changes.is_empty(), "{index}: {result:?}");
    }
    Ok(())
}
