use std::collections::HashMap;
use std::error::Error;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use rift_core::{LanguageFileSelections, SourceVisibility, TextFileInclusion};
use rift_history::fixture::{commit_all, git, init};
use rift_history_store::{AnalysisFailure, HeldCommit};
use rift_index::WorkspaceIndexLimits;
use rift_protocol::change::ChangeKind;
use rift_protocol::configuration::{HistoryConfiguration, HistoryStrategy};
use rift_syntax::SyntaxLimits;

use super::{HistoryAnalysis, release_version};

mod collection;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

fn write(root: &Path, path: &str, text: &str) -> TestResult {
    let path = root.join(path);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, text)?;
    Ok(())
}

fn analysis(root: &Path, history: &HistoryConfiguration) -> TestResult<HistoryAnalysis> {
    let analysis = HistoryAnalysis::open(
        root,
        history,
        (
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
            &LanguageFileSelections::default(),
        ),
        WorkspaceIndexLimits::default(),
    )?;
    Ok(analysis)
}

fn everything() -> HistoryConfiguration {
    HistoryConfiguration::default()
}

fn bounded(max_revisions: u64, history: HistoryConfiguration) -> HistoryConfiguration {
    HistoryConfiguration {
        max_revisions,
        ..history
    }
}

/// The commits a plan over an empty store owes, in selection order.
fn planned(analysis: &HistoryAnalysis) -> TestResult<Vec<String>> {
    let plan = analysis.plan(&HashMap::new())?;
    let pending: Vec<_> = plan
        .pending()
        .iter()
        .map(|change| change.revision().commit_id())
        .collect();
    assert_eq!(plan.keep().len(), pending.len());
    Ok(pending)
}

/// A worktree of `root` at `linked` on the new branch `side`, checked out at `start`.
fn add_worktree(root: &Path, linked: &Path, start: &str) {
    let path = linked.display().to_string();
    git(root, &["worktree", "add", "-q", "-b", "side", &path, start]);
}

fn selective(releases: &[&str]) -> HistoryConfiguration {
    HistoryConfiguration {
        strategy: HistoryStrategy::Selective,
        releases: releases
            .iter()
            .map(|release| (*release).to_owned())
            .collect(),
        ..HistoryConfiguration::default()
    }
}

/// Three commits: `beacon` introduced, its body grown, then `gone.rs`
/// deleted, `kept.rs` moved to `moved.rs`, and `notes.txt` edited.
fn three_commits() -> TestResult<tempfile::TempDir> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    init(root);
    write(
        root,
        "Cargo.toml",
        "[package]\nname='app'\nversion='1.0.0'\n",
    )?;
    write(
        root,
        "src/lib.rs",
        "pub mod gone;\npub mod kept;\npub fn beacon() {}\n",
    )?;
    write(root, "src/gone.rs", "pub fn gone() {}\n")?;
    write(root, "src/kept.rs", "pub fn kept() {\n    let x = 1;\n}\n")?;
    write(root, "notes.txt", "first\n")?;
    commit_all(root, "introduce beacon");
    write(
        root,
        "src/lib.rs",
        "pub mod gone;\npub mod kept;\npub fn beacon() { let _grown = 1; }\n",
    )?;
    commit_all(root, "grow beacon");
    fs::remove_file(root.join("src/gone.rs"))?;
    git(root, &["mv", "src/kept.rs", "src/moved.rs"]);
    write(
        root,
        "src/lib.rs",
        "#[path=\"moved.rs\"]\npub mod kept;\npub fn beacon() { let _grown = 1; }\n",
    )?;
    write(root, "notes.txt", "second\n")?;
    commit_all(root, "move and delete");
    Ok(directory)
}

fn rev(root: &Path, spelling: &str) -> TestResult<String> {
    let repository = rift_history::Repository::open(root)?;
    Ok(repository.resolve(spelling)?.commit_id())
}

#[test]
fn a_plan_selects_the_window_newest_first_with_each_first_parent() -> TestResult {
    let directory = three_commits()?;
    let root = directory.path();
    let analysis = analysis(root, &everything())?;

    let plan = analysis.plan(&HashMap::new())?;

    let pending: Vec<String> = plan
        .pending()
        .iter()
        .map(|pending| pending.revision().commit_id())
        .collect();
    assert_eq!(
        pending,
        [
            rev(root, "HEAD")?,
            rev(root, "HEAD~1")?,
            rev(root, "HEAD~2")?
        ]
    );
    assert_eq!(
        plan.pending()[1].held(),
        HeldCommit {
            base: Some(rev(root, "HEAD~2")?),
            boundary: false,
            failure: None,
        },
        "the oldest windowed commit is still compared with its parent"
    );
    assert_eq!(plan.keep().len(), 3);
    Ok(())
}

/// A commit that failed for a reason that can pass is tried after the ones no fill tried;
/// one that failed for a lasting reason is not tried again.
#[test]
fn a_plan_tries_a_failed_commit_again_only_when_the_reason_can_pass() -> TestResult {
    let directory = three_commits()?;
    let root = directory.path();
    let analysis = analysis(root, &everything())?;
    let [newest, middle, oldest] = [
        rev(root, "HEAD")?,
        rev(root, "HEAD~1")?,
        rev(root, "HEAD~2")?,
    ];
    for (lasting, expected) in [
        (false, vec![middle.clone(), oldest.clone(), newest.clone()]),
        (true, vec![middle.clone(), oldest.clone()]),
    ] {
        let failure = AnalysisFailure {
            reason: "an object is missing".to_owned(),
            lasting,
        };
        let held = HeldCommit {
            base: Some(middle.clone()),
            boundary: false,
            failure: Some(failure.clone()),
        };

        let plan = analysis.plan(&HashMap::from([(newest.clone(), held)]))?;

        let pending: Vec<_> = plan
            .pending()
            .iter()
            .map(|pending| pending.revision().commit_id())
            .collect();
        assert_eq!(pending, expected);
        assert_eq!(plan.owed(), 2);
        assert_eq!(
            plan.pending()
                .get(2)
                .and_then(super::PendingCommit::failure),
            (!lasting).then_some(&failure)
        );
    }
    Ok(())
}

#[test]
fn a_plan_owes_nothing_for_a_commit_held_under_the_same_base() -> TestResult {
    let directory = three_commits()?;
    let root = directory.path();
    let analysis = analysis(root, &everything())?;
    let first = analysis.plan(&HashMap::new())?;
    let mut stored: HashMap<String, HeldCommit> = first
        .pending()
        .iter()
        .map(|pending| (pending.revision().commit_id(), pending.held()))
        .collect();

    assert!(analysis.plan(&stored)?.pending().is_empty());

    let head = rev(root, "HEAD")?;
    stored.insert(
        head.clone(),
        HeldCommit {
            base: None,
            boundary: true,
            failure: None,
        },
    );
    let replanned = analysis.plan(&stored)?;
    let pending: Vec<String> = replanned
        .pending()
        .iter()
        .map(|pending| pending.revision().commit_id())
        .collect();
    assert_eq!(
        pending,
        [head],
        "a commit held under another base is owed again"
    );
    Ok(())
}

#[test]
fn the_default_branch_history_is_shared_with_linked_worktrees() -> TestResult {
    let directory = three_commits()?;
    let root = directory.path();
    let others = tempfile::tempdir()?;
    let linked = others.path().join("linked");
    git(
        root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "side",
            &linked.display().to_string(),
            "HEAD~1",
        ],
    );
    write(&linked, "src/side.rs", "pub fn side() {}\n")?;
    commit_all(&linked, "work on the side");
    let default = rev(root, "HEAD")?;
    let side = rev(&linked, "HEAD")?;
    for checkout in [root, linked.as_path()] {
        let plan = analysis(checkout, &everything())?.plan(&HashMap::new())?;
        let pending: Vec<_> = plan
            .pending()
            .iter()
            .map(|change| change.revision().commit_id())
            .collect();
        assert_eq!(
            pending,
            [
                default.clone(),
                rev(root, "HEAD~1")?,
                rev(root, "HEAD~2")?,
                side.clone()
            ]
        );
        assert_eq!(plan.keep().len(), 4);
    }
    git(
        root,
        &["worktree", "remove", linked.to_str().expect("linked path")],
    );
    let plan = analysis(root, &everything())?.plan(&HashMap::new())?;
    assert_eq!(plan.keep().len(), 3);
    assert!(plan.keep().contains(&default));
    Ok(())
}

#[test]
fn the_revision_bound_applies_to_the_default_branch_and_each_worktree_apiece() -> TestResult {
    let directory = three_commits()?;
    let root = directory.path();
    let others = tempfile::tempdir()?;
    let linked = others.path().join("linked");
    add_worktree(root, &linked, "HEAD~1");
    for name in ["first", "second", "third"] {
        write(&linked, &format!("src/{name}.rs"), "pub fn side() {}\n")?;
        commit_all(&linked, name);
    }
    let window = |max| planned(&analysis(root, &bounded(max, everything()))?);
    let [default, parent, start] = ["HEAD", "HEAD~1", "HEAD~2"].map(|spelling| rev(root, spelling));
    let (default, parent, start) = (default?, parent?, start?);
    let side = |spelling| rev(&linked, spelling);
    assert_eq!(window(1)?, [default.clone(), side("HEAD")?]);
    assert_eq!(
        window(2)?,
        [
            default.clone(),
            parent.clone(),
            side("HEAD")?,
            side("HEAD~1")?
        ]
    );
    assert_eq!(
        window(100)?,
        [
            default,
            parent,
            start,
            side("HEAD")?,
            side("HEAD~1")?,
            side("HEAD~2")?
        ]
    );
    Ok(())
}

#[test]
fn a_checkout_behind_the_window_keeps_its_own_commit() -> TestResult {
    let directory = three_commits()?;
    let root = directory.path();
    let others = tempfile::tempdir()?;
    let linked = others.path().join("linked");
    add_worktree(root, &linked, "HEAD~2");
    let old = rev(&linked, "HEAD")?;

    let selected = planned(&analysis(&linked, &bounded(1, everything()))?)?;

    assert_eq!(selected, [rev(root, "HEAD")?, old]);
    Ok(())
}

#[test]
fn a_worktree_keeps_its_window_while_the_repository_has_no_default_branch() -> TestResult {
    let directory = three_commits()?;
    let root = directory.path();
    let others = tempfile::tempdir()?;
    let linked = others.path().join("linked");
    add_worktree(root, &linked, "HEAD");
    let branch = rift_history::Repository::open(root)?
        .default_branch_head()?
        .ok_or("the fixture has a default branch")?
        .commit_id();
    // The main worktree moves to a branch without a commit, and its old branch goes.
    for name in ["main", "master"] {
        if rev(root, &format!("refs/heads/{name}")).is_ok() {
            git(root, &["symbolic-ref", "HEAD", "refs/heads/unborn"]);
            git(root, &["branch", "-q", "-D", name]);
        }
    }
    assert!(
        rift_history::Repository::open(root)?
            .default_branch_head()?
            .is_none()
    );

    assert_eq!(
        planned(&analysis(&linked, &bounded(2, everything()))?)?,
        [branch, rev(&linked, "HEAD~1")?]
    );
    Ok(())
}

#[test]
fn a_selection_bound_counts_every_worktree_in_one_total() -> TestResult {
    let directory = three_commits()?;
    let root = directory.path();
    let others = tempfile::tempdir()?;
    let linked = others.path().join("linked");
    add_worktree(root, &linked, "HEAD~1");
    write(&linked, "src/side.rs", "pub fn side() {}\n")?;
    commit_all(&linked, "work on the side");
    // The bound replaces the configured one, whether it is wider or narrower.
    let total =
        |max| planned(&analysis(root, &bounded(2, everything()))?.with_selection_bound(max));
    let commits = [
        rev(root, "HEAD")?,
        rev(root, "HEAD~1")?,
        rev(root, "HEAD~2")?,
        rev(&linked, "HEAD")?,
    ];
    for max in [1, 2, 3, 4] {
        assert_eq!(total(max)?, commits[..usize::try_from(max)?]);
    }
    assert_eq!(total(10)?, commits);
    Ok(())
}

#[test]
fn a_release_bound_keeps_the_newest_and_counts_the_rest() -> TestResult {
    let directory = three_commits()?;
    let root = directory.path();
    git(root, &["tag", "v0.0.2", "HEAD~2"]);
    git(root, &["tag", "v0.0.10", "HEAD"]);
    git(root, &["tag", "v0.0.9", "HEAD~1"]);

    let plan = analysis(root, &bounded(2, selective(&["v0.0.*"])))?.plan(&HashMap::new())?;

    let pending: Vec<_> = plan
        .pending()
        .iter()
        .map(|pending| (pending.revision().commit_id(), pending.held()))
        .collect();
    let (newest, oldest) = (rev(root, "HEAD")?, rev(root, "HEAD~1")?);
    let compared = HeldCommit {
        base: Some(oldest.clone()),
        boundary: false,
        failure: None,
    };
    let alone = HeldCommit {
        base: None,
        boundary: true,
        failure: None,
    };
    assert_eq!(pending, [(newest, compared), (oldest, alone)]);
    assert_eq!(plan.releases_past_bound(), 1);
    Ok(())
}

#[test]
fn a_plan_keeps_every_selected_commit_across_worktrees() -> TestResult {
    let directory = three_commits()?;
    let root = directory.path();
    let others = tempfile::tempdir()?;
    let linked = others.path().join("linked");
    git(
        root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "side",
            &linked.display().to_string(),
            "HEAD~1",
        ],
    );
    write(&linked, "src/side.rs", "pub fn side() {}\n")?;
    commit_all(&linked, "work on the side");
    let default = rev(root, "HEAD")?;
    let parent = rev(root, "HEAD~1")?;
    let side = rev(&linked, "HEAD")?;
    let plan = analysis(root, &everything())?.plan(&HashMap::new())?;
    let pending = plan
        .pending()
        .iter()
        .map(|change| change.revision().commit_id())
        .collect::<Vec<_>>();
    assert_eq!(pending, vec![default, parent, rev(root, "HEAD~2")?, side]);
    assert_eq!(plan.keep().len(), 4);
    Ok(())
}

#[test]
fn a_selective_plan_keeps_the_newest_releases_in_version_order() -> TestResult {
    let directory = three_commits()?;
    let root = directory.path();
    git(root, &["tag", "v0.0.2", "HEAD~2"]);
    git(root, &["tag", "v0.0.10", "HEAD"]);
    git(root, &["tag", "v0.0.9", "HEAD~1"]);
    git(root, &["tag", "v0.0.x", "HEAD~1"]);
    git(root, &["tag", "other-1.0.0", "HEAD~1"]);

    let plan = analysis(root, &selective(&["v0.0.*"]))?.plan(&HashMap::new())?;

    let pending: Vec<(String, HeldCommit)> = plan
        .pending()
        .iter()
        .map(|pending| (pending.revision().commit_id(), pending.held()))
        .collect();
    assert_eq!(
        pending,
        [
            (
                rev(root, "HEAD")?,
                HeldCommit {
                    base: Some(rev(root, "HEAD~1")?),
                    boundary: false,
                    failure: None,
                }
            ),
            (
                rev(root, "HEAD~1")?,
                HeldCommit {
                    base: Some(rev(root, "HEAD~2")?),
                    boundary: false,
                    failure: None,
                }
            ),
            (
                rev(root, "HEAD~2")?,
                HeldCommit {
                    base: None,
                    boundary: true,
                    failure: None,
                }
            ),
        ],
        "v0.0.10 follows v0.0.9 in version order, and the oldest kept release is compared with nothing"
    );
    let unversioned: Vec<(&str, &str)> = plan
        .unversioned()
        .iter()
        .map(|tag| (tag.name.as_str(), tag.remainder.as_str()))
        .collect();
    assert_eq!(unversioned, [("v0.0.x", "0.0.x")]);
    Ok(())
}

#[test]
fn a_release_pattern_that_is_no_glob_refuses_the_analysis() -> TestResult {
    let directory = three_commits()?;

    let refused = analysis(directory.path(), &selective(&["v[0"]))
        .err()
        .ok_or("an unclosed class is no tag pattern")?;

    assert!(
        refused.to_string().contains("providers.history.releases"),
        "{refused}"
    );
    Ok(())
}

#[test]
fn a_release_version_strips_the_patterns_literal_text_up_to_its_first_digit() {
    let parsed = |tag: &str, pattern: &str| release_version(tag, pattern).map(|v| v.to_string());
    assert_eq!(parsed("1.80.0", "1.*"), Ok("1.80.0".to_owned()));
    assert_eq!(parsed("1.80.0", "1.*.*"), Ok("1.80.0".to_owned()));
    assert_eq!(parsed("tokio-1.38.0", "tokio-1.*"), Ok("1.38.0".to_owned()));
    assert_eq!(parsed("v0.0.45", "v0.0.*"), Ok("0.0.45".to_owned()));
    assert_eq!(parsed("v0.0.45", "v*"), Ok("0.0.45".to_owned()));
    assert_eq!(parsed("v0.0.45", "v*.*.*"), Ok("0.0.45".to_owned()));
    assert_eq!(
        parsed("tokio-0.2.0-alpha.6", "tokio-*-alpha*"),
        Ok("0.2.0-alpha.6".to_owned())
    );
    assert_eq!(parsed("v0.0.45", "v0.0.45"), Ok("0.0.45".to_owned()));
    assert_eq!(parsed("0.10", "0.*"), Err("0.10".to_owned()));
    assert_eq!(
        parsed("tokio-util-0.7.0", "tokio-*"),
        Err("util-0.7.0".to_owned())
    );
}

fn head_record(analysis: &HistoryAnalysis) -> TestResult<rift_history_store::CommitRecord> {
    let plan = analysis.plan(&HashMap::new())?;
    Ok(analysis
        .analyze(&plan.pending()[0], &|| false)?
        .ok_or("not cancelled")?
        .into_record())
}

fn path(identity: &rift_protocol::change::ChangeIdentity) -> &str {
    match identity.source.target() {
        rift_protocol::identity::SourceTarget::Path(path) => path,
        _ => panic!("local file contribution"),
    }
}

fn rust_changes(
    record: &rift_history_store::CommitRecord,
) -> Vec<&rift_history_store::ContributionRecord> {
    record
        .contributions
        .iter()
        .filter(|record| {
            record
                .after
                .as_ref()
                .or(record.before.as_ref())
                .is_some_and(|owner| owner.language().name == "rust")
        })
        .collect()
}

#[test]
fn an_analyzed_commit_compares_each_contribution_and_pairs_renamed_paths() -> TestResult {
    let directory = three_commits()?;
    let analysis = analysis(directory.path(), &everything())?;
    let plan = analysis.plan(&HashMap::new())?;
    let head = analysis
        .analyze(&plan.pending()[0], &|| false)?
        .ok_or("not cancelled")?;
    let rows = rust_changes(head.record());
    assert!(rows.iter().any(|row| {
        row.change
            .before
            .as_ref()
            .is_some_and(|identity| path(identity) == "src/kept.rs")
            && row
                .change
                .after
                .as_ref()
                .is_some_and(|identity| path(identity) == "src/moved.rs")
    }));
    assert!(
        rows.iter()
            .any(|row| row.change.kind == ChangeKind::Removed)
    );
    let grown = analysis
        .analyze(&plan.pending()[1], &|| false)?
        .ok_or("not cancelled")?;
    assert!(
        rust_changes(grown.record())
            .iter()
            .any(|row| row.change.kind == ChangeKind::Modified)
    );
    assert!(grown.parsed_bytes() > 0);
    let root = analysis
        .analyze(&plan.pending()[2], &|| false)?
        .ok_or("not cancelled")?;
    assert!(
        rust_changes(root.record())
            .iter()
            .all(|row| row.change.kind == ChangeKind::Added)
    );
    Ok(())
}

#[test]
fn a_commit_records_one_change_for_every_declaration_of_a_name() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    init(root);
    write(
        root,
        "Cargo.toml",
        "[package]\nname='app'\nversion='1.0.0'\n",
    )?;
    write(
        root,
        "src/lib.rs",
        "#[cfg(unix)]\npub fn tick() { 1; }\n#[cfg(windows)]\npub fn tick() { 2; }\n",
    )?;
    commit_all(root, "introduce tick twice");
    write(
        root,
        "src/lib.rs",
        "#[cfg(unix)]\npub fn tick() { 1; }\n#[cfg(windows)]\npub fn tick() { 3; }\n",
    )?;
    commit_all(root, "edit the second contribution");
    let record = head_record(&analysis(root, &everything())?)?;
    let changed = rust_changes(&record);
    assert_eq!(changed.len(), 1);
    assert_eq!(changed[0].change.kind, ChangeKind::Modified);
    assert!(changed[0].change.before.is_some() && changed[0].change.after.is_some());
    Ok(())
}

#[test]
fn history_checks_for_a_pause_inside_the_parser_and_graph_build() -> TestResult {
    let directory = three_commits()?;
    let root = directory.path();
    // A source large enough for the parser's own memory and cancellation checks.
    let text = format!("pub fn beacon() {{}}\n{}", " ".repeat(1 << 20));
    write(root, "src/lib.rs", &text)?;
    commit_all(root, "edit beacon");
    let analysis = analysis(root, &everything())?;
    let plan = analysis.plan(&HashMap::new())?;
    let pending = &plan.pending()[0];
    let (_recorder, drain) = rift_tracing::ScopedRecorder::builder().install()?;
    let drain = std::sync::Mutex::new(drain);
    for phase in ["index.analyze_edited", "index.semantics"] {
        // Stop at the first check inside this operation, independent of how
        // many paths or cancellation checks preceded it.
        let stop = || {
            rift_tracing::info!(
                component = "history",
                operation = "history.analyze",
                "check for pause"
            );
            drain
                .lock()
                .expect("records")
                .queued_records()
                .iter()
                .any(|record| {
                    record.message() == "check for pause" && record.fields().contains(phase)
                })
        };
        assert!(analysis.analyze(pending, &stop)?.is_none(), "{phase}");
    }
    assert!(analysis.analyze(pending, &|| false)?.is_some());
    Ok(())
}

#[test]
fn an_analysis_asked_to_stop_answers_nothing() -> TestResult {
    let directory = three_commits()?;
    let analysis = analysis(directory.path(), &everything())?;
    assert!(
        analysis
            .analyze(&analysis.plan(&HashMap::new())?.pending()[0], &|| true)?
            .is_none()
    );
    Ok(())
}

#[test]
fn a_waiting_commit_analysis_ends_at_its_deadline() -> TestResult {
    let directory = three_commits()?;
    let first = analysis(directory.path(), &everything())?;
    let plan = first.plan(&HashMap::new())?;
    let pending = &plan.pending()[1];
    let turn = loop {
        if let Ok(turn) = super::ANALYSIS_TURN.try_acquire() {
            break turn;
        }
        std::thread::yield_now();
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(50);
    let entered = std::cell::Cell::new(false);
    let result =
        first.analyze_after_wait(pending, &|| std::time::Instant::now() >= deadline, || {
            entered.set(true);
        })?;
    assert!(!entered.get(), "a waiting commit never starts analysis");
    assert!(result.is_none());
    drop(turn);

    // Cancel after admission, while reading the compared files. Another project can analyze
    // its next commit immediately afterward.
    let calls = AtomicUsize::new(0);
    assert!(
        first
            .analyze(pending, &|| calls.fetch_add(1, Ordering::Relaxed) == 1)?
            .is_none()
    );
    let second_project = three_commits()?;
    let second = analysis(second_project.path(), &everything())?;
    let plan = second.plan(&HashMap::new())?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    assert!(
        second
            .analyze(&plan.pending()[1], &|| std::time::Instant::now()
                >= deadline)?
            .is_some()
    );
    Ok(())
}

#[test]
fn an_analysis_asks_before_each_file_whether_it_stops() -> TestResult {
    let directory = three_commits()?;
    let analysis = analysis(directory.path(), &everything())?;
    let plan = analysis.plan(&HashMap::new())?;
    // The second commit edits `src/lib.rs` alone, which each side reads once at least.
    let pending = &plan.pending()[1];
    let asked = AtomicUsize::new(0);
    let ask = |stop_at: usize| asked.fetch_add(1, Ordering::Relaxed) + 1 == stop_at;

    assert!(analysis.analyze(pending, &|| ask(usize::MAX))?.is_some());
    let asks = asked.swap(0, Ordering::Relaxed);
    assert!(
        asks >= 4,
        "before the comparison, before a file of each side, and after it: {asks}"
    );
    assert!(
        analysis.analyze(pending, &|| ask(2))?.is_none(),
        "a stop before the first file ends the analysis"
    );
    assert_eq!(
        asked.load(Ordering::Relaxed),
        2,
        "nothing is read after the stop"
    );
    Ok(())
}

#[test]
fn a_release_compared_with_nothing_writes_its_facts_alone() -> TestResult {
    let directory = three_commits()?;
    git(directory.path(), &["tag", "v1.0.0", "HEAD"]);
    let record = head_record(&analysis(directory.path(), &selective(&["v*"]))?)?;
    assert!(record.boundary);
    assert!(record.contributions.is_empty());
    Ok(())
}

fn bounded_source(
    element_bound: usize,
    source_bound: usize,
) -> TestResult<rift_history_store::CommitRecord> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    init(root);
    write(
        root,
        "Cargo.toml",
        "[package]\nname='app'\nversion='1.0.0'\n",
    )?;
    write(root, "src/lib.rs", "pub fn small() {}\n")?;
    commit_all(root, "small");
    let mut statements = String::new();
    for index in 0..100 {
        writeln!(statements, "let value{index} = {index};")?;
    }
    write(
        root,
        "src/lib.rs",
        &format!("pub fn small() {{ {statements} }}\n"),
    )?;
    commit_all(root, "grow source");
    let analysis = HistoryAnalysis::open(
        root,
        &everything(),
        (
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
            &LanguageFileSelections::default(),
        ),
        WorkspaceIndexLimits::default().with_syntax(SyntaxLimits::new(
            source_bound,
            element_bound,
            512,
        )?),
    )?;
    head_record(&analysis)
}

#[test]
fn a_blob_past_the_syntax_bound_keeps_declarations() -> TestResult {
    let record = bounded_source(250_000, 1_024)?;
    assert!(!record.boundary);
    assert!(record.complete);
    assert!(
        record
            .contributions
            .iter()
            .any(|row| row.change.kind == ChangeKind::Modified)
    );
    assert!(
        record
            .contributions
            .iter()
            .all(|row| row.change.kind != ChangeKind::Removed)
    );
    Ok(())
}

#[test]
fn a_blob_past_the_syntax_element_bound_keeps_coverage_complete() -> TestResult {
    let record = bounded_source(64, 65_536)?;
    assert!(!record.boundary);
    assert!(record.complete);
    assert!(
        record
            .contributions
            .iter()
            .any(|row| row.change.kind == ChangeKind::Modified)
    );
    assert!(
        record
            .contributions
            .iter()
            .all(|row| row.change.kind != ChangeKind::Removed)
    );
    Ok(())
}

fn moved_between_files(added: &[(&str, &str)]) -> TestResult<tempfile::TempDir> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    init(root);
    write(
        root,
        "Cargo.toml",
        "[package]\nname='app'\nversion='1.0.0'\n[lib]\npath='src/from.rs'\n",
    )?;
    write(
        root,
        "src/from.rs",
        "pub fn travelled() { let x = 1; }\npub fn stays() {}\n",
    )?;
    commit_all(root, "introduce travelled");
    fs::remove_file(root.join("src/from.rs"))?;
    for (path, text) in added {
        write(root, path, text)?;
    }
    write(
        root,
        "Cargo.toml",
        &format!(
            "[package]\nname='app'\nversion='1.0.0'\n[lib]\npath='{}'\n",
            added[0].0
        ),
    )?;
    commit_all(root, "move travelled");
    Ok(directory)
}

#[test]
fn a_declaration_moved_unchanged_into_a_new_file_pairs_one_to_one() -> TestResult {
    let directory = moved_between_files(&[(
        "src/to.rs",
        "pub fn travelled() { let x = 1; }\npub fn arrived() {}\n",
    )])?;
    let record = head_record(&analysis(directory.path(), &everything())?)?;
    assert!(rust_changes(&record).iter().any(|row| {
        row.change.kind == ChangeKind::Modified
            && row
                .change
                .before
                .as_ref()
                .is_some_and(|identity| path(identity) == "src/from.rs")
            && row
                .change
                .after
                .as_ref()
                .is_some_and(|identity| path(identity) == "src/to.rs")
    }));
    Ok(())
}

#[test]
fn a_move_into_several_files_records_each_declaration_apart() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    init(root);
    write(root, "before.rs", "pub fn travelled() {}\n")?;
    commit_all(root, "introduce declaration");
    fs::remove_file(root.join("before.rs"))?;
    write(root, "one.rs", "pub fn travelled() {}\n")?;
    write(root, "two.rs", "pub fn travelled() {}\n")?;
    commit_all(root, "place competing declarations");
    let analysis = analysis(root, &everything())?;
    let plan = analysis.plan(&HashMap::new())?;
    let analyzed = analysis
        .analyze(&plan.pending()[0], &|| false)?
        .ok_or("not cancelled")?;
    assert_eq!(
        analyzed.parsed_bytes(),
        3 * "pub fn travelled() {}\n".len() as u64
    );
    let record = analyzed.record();
    let side = |identity: &Option<rift_protocol::change::ChangeIdentity>| {
        identity.as_ref().map(|identity| path(identity).to_owned())
    };
    let rows = record
        .contributions
        .iter()
        .map(|row| {
            (
                row.change.kind,
                side(&row.change.before),
                side(&row.change.after),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        rows,
        [
            (ChangeKind::Removed, Some("before.rs".to_owned()), None),
            (ChangeKind::Added, None, Some("one.rs".to_owned())),
            (ChangeKind::Added, None, Some("two.rs".to_owned())),
        ]
    );
    assert!(record.complete);
    Ok(())
}

#[test]
fn a_commit_changing_a_lockfile_writes_no_row_for_it() -> TestResult {
    let directory = three_commits()?;
    let root = directory.path();
    write(root, "package-lock.json", "{}\n")?;
    commit_all(root, "lock dependencies");
    let record = head_record(&analysis(root, &everything())?)?;
    assert!(record.contributions.iter().all(|row| {
        row.change
            .after
            .iter()
            .chain(row.change.before.iter())
            .all(|identity| path(identity) != "package-lock.json")
    }));
    Ok(())
}

#[test]
fn a_commit_keeps_every_changed_path() -> TestResult {
    let directory = three_commits()?;
    rift_history::fixture::commit_wide_folder(directory.path(), 3, "refs/heads/main");
    let analysis = analysis(directory.path(), &everything())?;
    let plan = analysis.plan(&HashMap::new())?;
    let record = analysis
        .analyze(&plan.pending()[0], &|| false)?
        .ok_or("analyzed commit")?;
    assert_eq!(record.record().paths.len(), 3);
    Ok(())
}

#[test]
fn a_commit_records_the_paths_beside_one_the_project_contract_forbids() -> TestResult {
    let directory = three_commits()?;
    let files: [(&[u8], &str); 2] = [
        (b"src\\evil.rs", "pub fn evil() {}\n"),
        (b"kept.rs", "pub fn kept() {}\n"),
    ];
    rift_history::fixture::commit_raw_paths(directory.path(), &files, "refs/heads/main");
    let analysis = analysis(directory.path(), &everything())?;
    let plan = analysis.plan(&HashMap::new())?;
    let record = analysis
        .analyze(&plan.pending()[0], &|| false)?
        .ok_or("analyzed commit")?;
    assert_eq!(record.record().paths, ["kept.rs"]);
    Ok(())
}

#[test]
fn a_file_a_symbolic_link_replaced_removes_its_declarations() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    init(root);
    write(
        root,
        "Cargo.toml",
        "[package]\nname='app'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
    )?;
    write(root, "lib.rs", "pub fn beacon() {}\n")?;
    write(root, "target.rs", "pub fn target() {}\n")?;
    commit_all(root, "introduce beacon");
    rift_history::fixture::commit_symlink_in_place(root, "lib.rs", "target.rs", "refs/heads/main");
    let record = head_record(&analysis(root, &everything())?)?;
    assert!(!record.complete);
    Ok(())
}

#[test]
fn a_changed_blob_the_object_store_cannot_read_refuses_the_analysis() -> TestResult {
    let directory = three_commits()?;
    rift_history::fixture::commit_missing_blob(directory.path(), "lost.rs", "refs/heads/main");
    assert!(head_record(&analysis(directory.path(), &everything())?).is_err());
    Ok(())
}

#[test]
fn a_changed_blob_that_is_not_utf8_keeps_coverage_incomplete() -> TestResult {
    let directory = three_commits()?;
    fs::write(directory.path().join("src/binary.rs"), [0xff, 0xfe, 0xfd])?;
    commit_all(directory.path(), "add binary source");
    let record = head_record(&analysis(directory.path(), &everything())?)?;
    assert!(!record.boundary);
    assert!(!record.complete);
    assert!(
        record
            .contributions
            .iter()
            .all(|row| row.change.kind != ChangeKind::Removed)
    );
    Ok(())
}

#[test]
fn declarations_moved_out_of_one_file_into_two_pair_in_new_path_order() -> TestResult {
    let directory = moved_between_files(&[
        ("src/one.rs", "pub fn travelled() { let x = 1; }\n"),
        ("src/two.rs", "pub fn stays() {}\n"),
    ])?;
    let record = head_record(&analysis(directory.path(), &everything())?)?;
    assert!(
        rust_changes(&record)
            .iter()
            .any(|row| row.change.before.is_some() && row.change.after.is_some())
    );
    Ok(())
}

#[test]
fn changed_blob_analysis_keeps_coverage_and_byte_charges_per_path() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    init(root);
    write(
        root,
        "Cargo.toml",
        "[package]\nname='app'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
    )?;
    write(root, "lib.rs", "pub fn beacon() -> u8 { 1 }\n")?;
    write(
        root,
        "untouched.rs",
        &"// unchanged source\n".repeat(20_000),
    )?;
    fs::write(root.join("image.png"), [0, 1, 2])?;
    commit_all(root, "capture repository");
    write(root, "lib.rs", "pub fn beacon() -> u8 { 2 }\n")?;
    commit_all(root, "edit one source");
    let collector = analysis(root, &everything())?;
    let plan = collector.plan(&HashMap::new())?;
    let analyzed = collector
        .analyze(&plan.pending()[0], &|| false)?
        .ok_or("analysis")?;
    assert!(analyzed.record().complete);
    assert!(!analyzed.record().boundary);
    assert!(analyzed.parsed_bytes() > 0);
    assert!(
        analyzed.parsed_bytes() < 1024,
        "{} bytes",
        analyzed.parsed_bytes()
    );
    assert_eq!(rust_changes(analyzed.record()).len(), 1);
    assert_eq!(
        rust_changes(analyzed.record())[0].change.kind,
        ChangeKind::Modified
    );
    fs::write(root.join("image.png"), [0, 3, 4])?;
    write(
        root,
        "lib.rs",
        "pub fn beacon() -> u8 { 2 }\npub fn added() {}\n",
    )?;
    commit_all(root, "add source beside unreadable bytes");
    let record = head_record(&analysis(root, &everything())?)?;
    assert!(!record.complete);
    assert!(!record.boundary);
    assert!(
        rust_changes(&record)
            .iter()
            .any(|row| row.change.kind == ChangeKind::Added)
    );
    Ok(())
}
