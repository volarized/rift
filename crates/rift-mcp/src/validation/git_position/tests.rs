//! Git commands told by the events of their control files, in the order Git writes them.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use notify::event::{CreateKind, ModifyKind, RemoveKind, RenameMode};
use notify::{Event, EventKind};
use rift_core::ProjectPath;
use rift_error::errors;
use rift_history::fixture::{commit_all, git, init};
use rift_index::{ChangeSet, WorkspaceIndexLimits};

use super::super::tests::{
    compare_with_head, initial_preparation_context, pinned_workspace, published_facts,
    stable_candidate, with_read_context,
};
use super::super::{
    CaptureWorkspace, CapturedRebuild, EndedPreparation, IndexSupervisorContext, IndexValidation,
    PublishedWorkspace, RebuildOutcome, RebuildRequest, WatchRoots, WorkspaceCandidate,
    build_workspace_candidate, capture_rebuild_with, prepare_commit_behind,
    prepare_initial_workspace, rebuild_workspace, report_watch_outcome, run_index_supervisor_with,
    unwatched, whole_index_beneath, workspace_capture,
};
use super::{compare_commits, head_commit};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// The time a supervisor in these cases has for one step.
const STEP_MAX: Duration = Duration::from_secs(15);
/// The pause between two looks at a supervisor's state.
const STEP_POLL: Duration = Duration::from_millis(10);

/// The events `index.lock` causes in a command that refreshes the index.
fn report_index_lock(roots: &WatchRoots, validation: &IndexValidation, root: &Path) {
    let lock = root.join(".git/index.lock");
    for kind in [
        EventKind::Create(CreateKind::File),
        EventKind::Modify(ModifyKind::Name(RenameMode::Any)),
        EventKind::Remove(RemoveKind::File),
    ] {
        report_watch_outcome(
            roots,
            validation,
            Ok(Event::new(kind).add_path(lock.clone())),
        );
    }
}

/// The event that ends a commit or a switch.
fn report_control_file(roots: &WatchRoots, validation: &IndexValidation, file: &Path) {
    let event = Event::new(EventKind::Modify(ModifyKind::Any)).add_path(file.to_path_buf());
    report_watch_outcome(roots, validation, Ok(event));
}

/// Waits until `reached` holds.
async fn until(what: &str, mut reached: impl AsyncFnMut() -> bool) -> TestResult {
    tokio::time::timeout(STEP_MAX, async {
        while !reached().await {
            tokio::time::sleep(STEP_POLL).await;
        }
    })
    .await
    .map_err(|_| what.to_owned().into())
}

async fn current(context: &IndexSupervisorContext) -> Arc<PublishedWorkspace> {
    Arc::clone(&context.published.read().await.current)
}

fn paths(names: &[&str]) -> TestResult<BTreeSet<ProjectPath>> {
    names
        .iter()
        .map(|name| ProjectPath::new(*name).map_err(Into::into))
        .collect()
}

type Recorded = Arc<std::sync::Mutex<Option<ChangeSet>>>;

/// The capture a supervisor makes, which leaves the change set of its candidate in `covered`.
fn recording_capture(covered: &Recorded) -> impl CaptureWorkspace + Clone + Send + 'static + use<> {
    let recorded = Arc::clone(covered);
    move |root: &Path, limits: WorkspaceIndexLimits, request: &RebuildRequest| {
        let candidate = build_workspace_candidate(root, limits, request)?;
        if let WorkspaceCandidate::Stable { change_set, .. } = &candidate {
            *recorded
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(change_set.clone());
        }
        Ok(candidate)
    }
}

/// The paths the recorded rebuild replaced; an error when it read the whole workspace.
fn recorded_paths(covered: &Recorded) -> TestResult<BTreeSet<ProjectPath>> {
    let covered = covered
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    let Some(ChangeSet::Incremental(changes)) = covered else {
        return Err("the rebuild reads the whole workspace".into());
    };
    Ok(changes.paths().cloned().collect())
}

/// `git status` and `git add` of an unchanged file run while the rebuild of an edit is held
/// open. The rebuild ends and publishes the edit under its own epoch, and no other follows.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn git_status_and_git_add_leave_a_running_rebuild_alone() -> TestResult {
    let directory = pinned_workspace()?;
    let root = fs::canonicalize(directory.path())?;
    init(&root);
    fs::write(root.join("lib.rs"), "pub fn before() {}\n")?;
    fs::write(root.join("other.rs"), "pub fn other() {}\n")?;
    commit_all(&root, "add the sources");
    let (context, invalidations) = initial_preparation_context(&root)?;
    let validation = Arc::clone(&context.validation);
    let published = Arc::clone(&context.published);
    let roots = WatchRoots::resolve(&root)?;

    let captures = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&captures);
    let (release, held) = std::sync::mpsc::channel::<()>();
    let held = Arc::new(std::sync::Mutex::new(held));
    let capture = move |root: &Path, limits: WorkspaceIndexLimits, request: &RebuildRequest| {
        if counted.fetch_add(1, Ordering::SeqCst) == 0 {
            held.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .recv_timeout(STEP_MAX)
                .expect("the case releases the capture it holds");
        }
        build_workspace_candidate(root, limits, request)
    };
    let watcher = unwatched(&root, &validation)?;
    let supervisor = tokio::spawn(run_index_supervisor_with(
        watcher,
        invalidations,
        context,
        capture,
    ));
    until("the preparation publishes every file", async || {
        let current = Arc::clone(&published.read().await.current);
        current.preparation.is_none() && current.reads.workspace_index().file_count() > 0
    })
    .await?;

    fs::write(root.join("lib.rs"), "pub fn after() {}\n")?;
    let edited = validation.observe_paths([ProjectPath::new("lib.rs")?])?;
    until("the rebuild of the edit starts", async || {
        captures.load(Ordering::SeqCst) == 1
    })
    .await?;
    git(&root, &["status", "--short"]);
    report_index_lock(&roots, &validation, &root);
    git(&root, &["add", "other.rs"]);
    report_index_lock(&roots, &validation, &root);
    assert_eq!(validation.observed_epoch(), edited, "no read waits on Git");
    release.send(())?;

    until("the edit is published", async || {
        published.read().await.current.epoch >= edited
    })
    .await?;
    until("the events of the Git commands are compared", async || {
        !validation.locked_git().owed
    })
    .await?;
    let after = Arc::clone(&published.read().await.current);
    assert_eq!(after.epoch, edited);
    assert_eq!(after.reads.workspace_index().symbols("after")?.len(), 1);
    assert_eq!(validation.observed_epoch(), edited);
    assert_eq!(
        captures.load(Ordering::SeqCst),
        1,
        "the held rebuild published, and no other was asked"
    );
    validation.cancellation.cancel();
    tokio::time::timeout(STEP_MAX, supervisor).await??;
    Ok(())
}

/// Git holds `index.lock` through a rebase that writes one file after another. The rebuild
/// of a named file waits for no lock, one rebuild follows for all the files named while it
/// ran, and the comparison of the commits stays owed until the lock is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn named_files_are_published_while_git_holds_its_index_lock() -> TestResult {
    const STEPS: usize = 8;
    let directory = pinned_workspace()?;
    let root = fs::canonicalize(directory.path())?;
    let mut configuration = fs::read_to_string(root.join("rift.toml"))?;
    configuration.push_str("[server]\ntimeouts.git = \"30s\"\n");
    fs::write(root.join("rift.toml"), configuration)?;
    init(&root);
    fs::write(root.join("lib.rs"), "pub fn before() {}\n")?;
    commit_all(&root, "add the source");
    let (context, invalidations) = initial_preparation_context(&root)?;
    let validation = Arc::clone(&context.validation);
    let published = Arc::clone(&context.published);
    let roots = WatchRoots::resolve(&root)?;

    let captures = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&captures);
    let (release, held) = std::sync::mpsc::channel::<()>();
    let held = Arc::new(std::sync::Mutex::new(held));
    let capture = move |root: &Path, limits: WorkspaceIndexLimits, request: &RebuildRequest| {
        if counted.fetch_add(1, Ordering::SeqCst) == 0 {
            held.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .recv_timeout(STEP_MAX)
                .expect("the case releases the capture it holds");
        }
        build_workspace_candidate(root, limits, request)
    };
    let watcher = unwatched(&root, &validation)?;
    let supervisor = tokio::spawn(run_index_supervisor_with(
        watcher,
        invalidations,
        context,
        capture,
    ));
    until("the preparation publishes every file", async || {
        let current = Arc::clone(&published.read().await.current);
        current.preparation.is_none() && current.reads.workspace_index().file_count() > 0
    })
    .await?;

    let lock = root.join(".git/index.lock");
    fs::write(&lock, "")?;
    report_index_lock(&roots, &validation, &root);
    fs::write(root.join("lib.rs"), "pub fn after() {}\n")?;
    validation.observe_paths([ProjectPath::new("lib.rs")?])?;
    until("the rebuild starts under the lock", async || {
        captures.load(Ordering::SeqCst) == 1
    })
    .await?;
    let mut last = validation.observed_epoch();
    for step in 0..STEPS {
        let name = format!("step_{step}.rs");
        fs::write(root.join(&name), format!("pub fn step_{step}() {{}}\n"))?;
        last = validation.observe_paths([ProjectPath::new(&name)?])?;
    }
    release.send(())?;
    until("every named file is published under the lock", async || {
        published.read().await.current.epoch >= last
    })
    .await?;
    assert!(lock.exists());
    assert!(
        validation.locked_git().owed,
        "the comparison waits for the lock"
    );
    assert_eq!(
        captures.load(Ordering::SeqCst),
        2,
        "one rebuild follows for every file named meanwhile"
    );
    let after = Arc::clone(&published.read().await.current);
    let index = after.reads.workspace_index();
    assert_eq!(index.symbols("after")?.len(), 1);
    for step in 0..STEPS {
        assert_eq!(index.symbols(&format!("step_{step}"))?.len(), 1, "{step}");
    }

    fs::remove_file(&lock)?;
    until(
        "the commits are compared once the lock is gone",
        async || !validation.locked_git().owed,
    )
    .await?;
    validation.cancellation.cancel();
    tokio::time::timeout(STEP_MAX, supervisor).await??;
    Ok(())
}

/// Directory and ignore events queue whole work. A rescan requests a background
/// comparison. Both leave named files free to publish under the Git lock.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn files_named_beside_whole_work_are_published_under_the_index_lock() -> TestResult {
    for case in ["a new directory", "an ignore file", "a rescan"] {
        let directory = pinned_workspace()?;
        let root = fs::canonicalize(directory.path())?;
        let mut configuration = fs::read_to_string(root.join("rift.toml"))?;
        configuration.push_str("[server]\ntimeouts.git = \"30s\"\n");
        fs::write(root.join("rift.toml"), configuration)?;
        init(&root);
        fs::write(root.join("lib.rs"), "pub fn before() {}\n")?;
        fs::write(root.join("hidden.rs"), "pub fn hidden() {}\n")?;
        fs::write(root.join("silent.rs"), "pub fn silent() {}\n")?;
        commit_all(&root, "add the sources");
        let (context, invalidations) = initial_preparation_context(&root)?;
        let validation = Arc::clone(&context.validation);
        let published = Arc::clone(&context.published);
        let roots = WatchRoots::resolve(&root)?;
        let watcher = unwatched(&root, &validation)?;
        let supervisor = tokio::spawn(run_index_supervisor_with(
            watcher,
            invalidations,
            context,
            build_workspace_candidate,
        ));
        until("the preparation publishes every file", async || {
            let current = Arc::clone(&published.read().await.current);
            current.preparation.is_none() && current.reads.workspace_index().file_count() > 0
        })
        .await?;

        let lock = root.join(".git/index.lock");
        fs::write(&lock, "")?;
        report_index_lock(&roots, &validation, &root);
        let folder = root.join("nested");
        fs::create_dir(&folder)?;
        fs::write(folder.join("deep.rs"), "pub fn deep() {}\n")?;
        fs::write(root.join("lib.rs"), "pub fn after() {}\n")?;
        let whole = match case {
            "a new directory" => Event::new(EventKind::Create(CreateKind::Folder)).add_path(folder),
            "an ignore file" => {
                fs::write(root.join(".gitignore"), "hidden.rs\n")?;
                Event::new(EventKind::Create(CreateKind::File)).add_path(root.join(".gitignore"))
            }
            _ => {
                fs::write(root.join("silent.rs"), "pub fn missed() {}\n")?;
                Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan)
            }
        };
        // The files are named before and after the whole observation.
        validation.observe_paths([ProjectPath::new("lib.rs")?])?;
        report_watch_outcome(&roots, &validation, Ok(whole));
        validation.observe_paths([ProjectPath::new("nested/deep.rs")?])?;

        until("the named files are published under the lock", async || {
            let current = Arc::clone(&published.read().await.current);
            let index = current.reads.workspace_index();
            ["after", "deep"]
                .iter()
                .all(|name| index.symbols(name).is_ok_and(|symbols| symbols.len() == 1))
        })
        .await?;
        assert!(lock.exists());
        if case == "a rescan" {
            check_rescan_under_lock(&validation, &published, &lock).await?;
        } else {
            assert!(
                validation.locked_pending().covers_whole_workspace(),
                "{case}: the whole work waits for the lock"
            );
            assert!(
                published.read().await.current.epoch < validation.observed_epoch(),
                "{case}: the publication does not answer the whole observation"
            );
            fs::remove_file(&lock)?;
            until(
                "the whole work is answered once the lock is gone",
                async || published.read().await.current.epoch >= validation.observed_epoch(),
            )
            .await?;
        }
        let after = Arc::clone(&published.read().await.current);
        let hidden = after.reads.workspace_index().symbols("hidden")?.len();
        assert_eq!(hidden, usize::from(case != "an ignore file"), "{case}");
        validation.cancellation.cancel();
        tokio::time::timeout(STEP_MAX, supervisor).await??;
    }
    Ok(())
}

async fn check_rescan_under_lock(
    validation: &IndexValidation,
    published: &tokio::sync::RwLock<super::super::IndexState>,
    lock: &Path,
) -> TestResult {
    assert!(!validation.locked_pending().covers_whole_workspace());
    let current = Arc::clone(&published.read().await.current);
    assert_eq!(current.reads.workspace_index().symbols("silent")?.len(), 1);
    fs::remove_file(lock)?;
    // No event names silent.rs. Only the requested check can find
    // this edit before the first periodic validation.
    until("the rescan finds the unreported edit", async || {
        let current = Arc::clone(&published.read().await.current);
        current
            .reads
            .workspace_index()
            .symbols("missed")
            .is_ok_and(|symbols| symbols.len() == 1)
    })
    .await?;
    Ok(())
}

/// The branch of a commit moves between the capture of an edit and its publication. The
/// finished candidate publishes.
#[test]
fn a_commit_before_the_publication_refuses_no_finished_candidate() -> TestResult {
    let directory = pinned_workspace()?;
    let root = fs::canonicalize(directory.path())?;
    init(&root);
    fs::write(root.join("lib.rs"), "pub fn before() {}\n")?;
    commit_all(&root, "add the source");
    let (context, _invalidations) = initial_preparation_context(&root)?;
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(prepare_initial_workspace(&context))?;
    let validation = &context.validation;
    let roots = WatchRoots::resolve(&root)?;

    fs::write(root.join("lib.rs"), "pub fn after() {}\n")?;
    let edited = validation.observe_paths([ProjectPath::new("lib.rs")?])?;
    let request = validation.take_pending();
    let captured = capture_rebuild_with(
        &root,
        context.limits,
        &context.published,
        validation,
        request,
        build_workspace_candidate,
    )?;
    let CapturedRebuild::Candidate {
        published,
        change_set,
        work,
        ..
    } = captured
    else {
        return Err("the edit builds a candidate".into());
    };
    commit_all(&root, "edit the source");
    report_index_lock(&roots, validation, &root);
    report_control_file(&roots, validation, &root.join(".git/refs/heads/main"));
    assert_eq!(
        super::super::finish_rebuild(
            &root,
            &context.published,
            validation,
            &published,
            &change_set,
            work,
            None,
        ),
        RebuildOutcome::Published
    );
    assert_eq!(context.published.blocking_read().current.epoch, edited);
    Ok(())
}

/// A commit of files the index already holds moves the compared commit and asks for no
/// rebuild; paths named before it stay named.
#[tokio::test]
async fn a_commit_of_indexed_files_asks_for_no_rebuild() -> TestResult {
    let directory = pinned_workspace()?;
    let root = fs::canonicalize(directory.path())?;
    init(&root);
    fs::write(root.join("lib.rs"), "pub fn before() {}\n")?;
    fs::write(root.join("other.rs"), "pub fn other() {}\n")?;
    commit_all(&root, "add the sources");
    let (context, _invalidations) = initial_preparation_context(&root)?;
    prepare_initial_workspace(&context).await?;
    let validation = &context.validation;
    let roots = WatchRoots::resolve(&root)?;
    let started = validation.locked_git().compared.clone();
    assert!(started.is_some(), "the preparation records its commit");

    fs::write(root.join("lib.rs"), "pub fn after() {}\n")?;
    validation.observe_paths([ProjectPath::new("lib.rs")?])?;
    let request = validation.take_pending();
    assert_eq!(
        rebuild_workspace(&context, request, workspace_capture()).await?,
        RebuildOutcome::Published
    );
    let held = current(&context).await;

    let named = validation.observe_paths([ProjectPath::new("other.rs")?])?;
    commit_all(&root, "edit the source");
    report_index_lock(&roots, validation, &root);
    report_control_file(&roots, validation, &root.join(".git/refs/heads/main"));
    compare_commits(&context).await?;

    assert_ne!(validation.locked_git().compared, started);
    assert_eq!(validation.observed_epoch(), named, "nothing was observed");
    let pending = validation.take_pending().work;
    assert!(!pending.covers_whole_workspace());
    assert_eq!(
        pending.paths().cloned().collect::<BTreeSet<_>>(),
        paths(&["other.rs"])?
    );
    assert!(Arc::ptr_eq(&current(&context).await, &held));
    Ok(())
}

/// `HEAD` cannot be read while Git replaces it. The comparison stays owed, and the next turn
/// names the files of the commit.
#[tokio::test]
async fn a_head_that_cannot_be_read_is_compared_by_the_next_turn() -> TestResult {
    let directory = pinned_workspace()?;
    let root = fs::canonicalize(directory.path())?;
    init(&root);
    fs::write(root.join("lib.rs"), "pub fn before() {}\n")?;
    commit_all(&root, "add the source");
    let (context, _invalidations) = initial_preparation_context(&root)?;
    prepare_initial_workspace(&context).await?;
    let validation = &context.validation;
    let roots = WatchRoots::resolve(&root)?;

    fs::write(root.join("lib.rs"), "pub fn after() {}\n")?;
    commit_all(&root, "edit the source");
    let head = root.join(".git/HEAD");
    let named = fs::read(&head)?;
    fs::write(&head, "ref: refs/heads/unborn\n")?;
    report_control_file(&roots, validation, &head);
    compare_commits(&context).await?;
    assert!(validation.locked_git().owed);

    fs::write(&head, named)?;
    compare_commits(&context).await?;
    assert!(!validation.locked_git().owed);
    let work = validation.take_pending().work;
    assert_eq!(
        work.paths().cloned().collect::<BTreeSet<_>>(),
        paths(&["lib.rs"])?
    );
    Ok(())
}

/// Every event of the source files a switch writes is lost, and only `HEAD` is told. The
/// next rebuild reads exactly the files that differ between the branches, and the index
/// equals one built from nothing, in both directions.
#[tokio::test]
async fn a_switch_between_branches_reads_the_files_that_differ() -> TestResult {
    let directory = pinned_workspace()?;
    let root = fs::canonicalize(directory.path())?;
    init(&root);
    for name in ["edited", "removed", "same"] {
        fs::write(
            root.join(format!("{name}.rs")),
            format!("pub fn {name}() {{}}\n"),
        )?;
    }
    commit_all(&root, "add the sources");
    git(&root, &["switch", "-q", "-c", "feature"]);
    fs::write(root.join("edited.rs"), "pub fn edited_on_feature() {}\n")?;
    fs::remove_file(root.join("removed.rs"))?;
    fs::create_dir(root.join("nested"))?;
    fs::write(root.join("nested/added.rs"), "pub fn added() {}\n")?;
    commit_all(&root, "change the sources");
    git(&root, &["switch", "-q", "main"]);

    let (context, _invalidations) = initial_preparation_context(&root)?;
    prepare_initial_workspace(&context).await?;
    let validation = &context.validation;
    let roots = WatchRoots::resolve(&root)?;
    for branch in ["feature", "main"] {
        git(&root, &["switch", "-q", branch]);
        report_control_file(&roots, validation, &root.join(".git/HEAD"));
        compare_commits(&context).await?;
        let request = validation.take_pending();
        assert!(!request.work.covers_whole_workspace(), "{branch}");
        let differing = paths(&["edited.rs", "nested/added.rs", "removed.rs"])?;
        assert_eq!(
            request.work.paths().cloned().collect::<BTreeSet<_>>(),
            differing,
            "{branch}"
        );
        let covered = Arc::new(std::sync::Mutex::new(None));
        assert_eq!(
            rebuild_workspace(&context, request, recording_capture(&covered)).await?,
            RebuildOutcome::Published,
            "{branch}"
        );
        assert_eq!(recorded_paths(&covered)?, differing, "{branch}");
        let switched = with_read_context(&root, current(&context).await)?;
        assert_eq!(
            published_facts(&switched)?,
            published_facts(stable_candidate(&root, 0)?.as_ref())?,
            "{branch}"
        );
    }
    Ok(())
}

/// A switch that changes an ignore file changes what the workspace includes, so the files
/// that differ do not name every file that moved. The whole workspace is compared, and the
/// rebuild reads the files the rules hide or show alone, in both directions.
#[tokio::test]
async fn a_switch_that_changes_an_ignore_file_moves_the_files_its_rules_name() -> TestResult {
    let directory = pinned_workspace()?;
    let root = fs::canonicalize(directory.path())?;
    init(&root);
    for name in ["fifth", "first", "fourth", "lib", "second", "third"] {
        fs::write(
            root.join(format!("{name}.rs")),
            format!("pub fn {name}_beacon() {{}}\n"),
        )?;
    }
    fs::write(root.join(".gitignore"), "unrelated.tmp\n")?;
    commit_all(&root, "add the sources");
    git(&root, &["switch", "-q", "-c", "feature"]);
    fs::write(root.join(".gitignore"), "generated.rs\n")?;
    commit_all(&root, "ignore the generated source");
    git(&root, &["switch", "-q", "main"]);
    fs::write(root.join("generated.rs"), "pub fn generated() {}\n")?;

    let (context, _invalidations) = initial_preparation_context(&root)?;
    prepare_initial_workspace(&context).await?;
    let validation = &context.validation;
    let roots = WatchRoots::resolve(&root)?;
    for (branch, generated) in [("feature", 0), ("main", 1)] {
        git(&root, &["switch", "-q", branch]);
        report_control_file(&roots, validation, &root.join(".git/HEAD"));
        compare_commits(&context).await?;
        let request = validation.take_pending();
        assert!(request.work.covers_whole_workspace(), "{branch}");
        let covered = Arc::new(std::sync::Mutex::new(None));
        assert_eq!(
            rebuild_workspace(&context, request, recording_capture(&covered)).await?,
            RebuildOutcome::Published,
            "{branch}"
        );
        let mut moved = recorded_paths(&covered)?;
        moved.retain(|path| path.as_str() != ".gitignore");
        assert_eq!(moved, paths(&["generated.rs"])?, "{branch}");
        let switched = with_read_context(&root, current(&context).await)?;
        assert_eq!(
            switched.reads.workspace_index().symbols("generated")?.len(),
            generated,
            "{branch}"
        );
        assert_eq!(
            published_facts(&switched)?,
            published_facts(stable_candidate(&root, 0)?.as_ref())?,
            "{branch}"
        );
    }
    Ok(())
}

/// A branch switch inside a named capture mixes two branches. The retry must
/// read both files before publishing, leaving no file for Git comparison to repair.
#[tokio::test]
async fn a_switch_inside_a_capture_is_completed_before_publication() -> TestResult {
    let directory = pinned_workspace()?;
    let root = fs::canonicalize(directory.path())?;
    init(&root);
    for name in ["read", "missed"] {
        fs::write(
            root.join(format!("{name}.rs")),
            format!("pub fn {name}_on_main() {{}}\n"),
        )?;
    }
    commit_all(&root, "add the sources");
    git(&root, &["switch", "-q", "-c", "feature"]);
    for name in ["read", "missed"] {
        fs::write(
            root.join(format!("{name}.rs")),
            format!("pub fn {name}_on_feature() {{}}\n"),
        )?;
    }
    commit_all(&root, "change the sources");
    git(&root, &["switch", "-q", "main"]);
    let (context, _invalidations) = initial_preparation_context(&root)?;
    prepare_initial_workspace(&context).await?;
    let validation = &context.validation;

    let epoch = validation.observe_paths([ProjectPath::new("read.rs")?])?;
    let request = validation.take_pending();
    let observing = Arc::clone(validation);
    let roots = Arc::new(WatchRoots::resolve(&root)?);
    let attempts = Arc::new(AtomicUsize::new(0));
    let recorded = Arc::clone(&attempts);
    let initial = current(&context).await.reads.workspace_index_handle();
    let capture = move |root: &Path, limits: WorkspaceIndexLimits, request: &RebuildRequest| {
        let previous = request.previous.as_ref().expect("published checkout");
        assert!(std::ptr::eq(
            previous.reads.workspace_index(),
            initial.as_ref()
        ));
        if recorded.fetch_add(1, Ordering::SeqCst) == 0 {
            assert!(!request.work.covers_whole_workspace());
            git(root, &["switch", "-q", "feature"]);
            report_control_file(&roots, &observing, &root.join(".git/HEAD"));
        } else {
            assert!(request.work.covers_whole_workspace());
        }
        build_workspace_candidate(root, limits, request)
    };
    assert_eq!(
        rebuild_workspace(&context, request, capture).await?,
        RebuildOutcome::Published
    );
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    let published = current(&context).await;
    assert_eq!(published.epoch, epoch);
    let index = published.reads.workspace_index();
    for name in ["read", "missed"] {
        assert_eq!(index.symbols(&format!("{name}_on_feature"))?.len(), 1);
        assert!(index.symbols(&format!("{name}_on_main"))?.is_empty());
    }
    compare_commits(&context).await?;
    let pending = validation.take_pending();
    assert_eq!(pending.epoch, epoch);
    assert!(!pending.work.covers_whole_workspace());
    assert_eq!(pending.work.paths().count(), 0);
    let completed = with_read_context(&root, current(&context).await)?;
    assert_eq!(
        published_facts(&completed)?,
        published_facts(stable_candidate(&root, 0)?.as_ref())?
    );
    Ok(())
}

/// `HEAD` moves many times before the supervisor's next turn, as in a rebase. One comparison
/// covers them all, from the commit compared last to the one `HEAD` names now, and an edit
/// named meanwhile stays named. A file that ends as it began is not named.
#[tokio::test]
async fn many_commits_are_compared_once_between_the_first_and_the_last() -> TestResult {
    const COMMITS: usize = 10;
    let directory = pinned_workspace()?;
    let root = fs::canonicalize(directory.path())?;
    init(&root);
    for name in ["edited", "restored", "rebased"] {
        fs::write(
            root.join(format!("{name}.rs")),
            format!("pub fn {name}() {{}}\n"),
        )?;
    }
    commit_all(&root, "add the sources");
    let (context, _invalidations) = initial_preparation_context(&root)?;
    prepare_initial_workspace(&context).await?;
    let validation = &context.validation;
    let roots = WatchRoots::resolve(&root)?;

    for commit in 0..COMMITS {
        fs::write(
            root.join("rebased.rs"),
            format!("pub fn rebased_{commit}() {{}}\n"),
        )?;
        let restored = if commit + 1 == COMMITS {
            "pub fn restored() {}\n"
        } else {
            "pub fn between() {}\n"
        };
        fs::write(root.join("restored.rs"), restored)?;
        commit_all(&root, "rebase one commit");
        report_control_file(&roots, validation, &root.join(".git/refs/heads/main"));
    }
    let edited = validation.observe_paths([ProjectPath::new("edited.rs")?])?;
    compare_commits(&context).await?;
    assert_eq!(
        validation.observed_epoch(),
        edited + 1,
        "one observation covers every commit"
    );
    compare_commits(&context).await?;
    assert_eq!(validation.observed_epoch(), edited + 1, "nothing is owed");
    let pending = validation.take_pending().work;
    assert!(!pending.covers_whole_workspace());
    assert_eq!(
        pending.paths().cloned().collect::<BTreeSet<_>>(),
        paths(&["edited.rs", "rebased.rs"])?
    );
    Ok(())
}

/// Git releases a linked worktree's `index.lock` before it moves the branch, and the branch
/// file is in the Git directory the worktrees share: a write of it wakes the worktree's own
/// supervisor, and a write of another worktree's branch does not.
#[test]
fn a_linked_worktree_is_told_of_its_branch_alone() -> TestResult {
    let directory = tempfile::tempdir()?;
    let main = directory.path().canonicalize()?.join("main");
    let linked = directory.path().canonicalize()?.join("linked");
    fs::create_dir(&main)?;
    init(&main);
    fs::write(main.join("lib.rs"), "pub fn beacon() {}\n")?;
    commit_all(&main, "first");
    let folder = linked.to_str().ok_or("the fixture path is UTF-8")?;
    git(&main, &["worktree", "add", "-q", "-b", "topic/one", folder]);

    let branches = main.join(".git").join("refs").join("heads");
    let roots = WatchRoots::resolve(&linked)?;
    assert_eq!(roots.branches_outside_root(), Some(branches.clone()));
    assert_eq!(WatchRoots::resolve(&main)?.branches_outside_root(), None);

    let (validation, mut receiver) =
        IndexValidation::new(WorkspaceIndexLimits::default().files_max());
    report_control_file(&roots, &validation, &branches.join("main"));
    assert!(
        receiver.try_recv().is_err(),
        "main's branch is not the worktree's"
    );
    report_control_file(&roots, &validation, &branches.join("topic").join("one"));
    assert!(receiver.try_recv().is_ok(), "the supervisor is woken");
    assert!(validation.locked_git().owed);
    assert_eq!(validation.observed_epoch(), 0);
    Ok(())
}

/// The id of the commit the checkout at `root` stands on.
fn head(root: &Path) -> TestResult<String> {
    let (_, head) = head_commit(root).ok_or("HEAD names a commit")?;
    Ok(head.commit_id())
}

/// Once a comparison read `HEAD`, the supervisor prepares it for the next one: after a commit
/// of indexed files, after a commit made while another one is prepared, and after the checkout
/// took a new base.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_supervisor_prepares_head_for_the_next_comparison() -> TestResult {
    let directory = pinned_workspace()?;
    let root = fs::canonicalize(directory.path())?;
    init(&root);
    fs::write(root.join("lib.rs"), "pub fn before() {}\n")?;
    fs::write(root.join("other.rs"), "pub fn other() {}\n")?;
    commit_all(&root, "add the sources");
    fs::write(root.join("lib.rs"), "pub fn after() {}\n")?;
    fs::write(root.join("other.rs"), "pub fn another() {}\n")?;
    let (context, invalidations) = initial_preparation_context(&root)?;
    let validation = Arc::clone(&context.validation);
    let published = Arc::clone(&context.published);
    let gate = context.lanes.gate.clone();
    let roots = WatchRoots::resolve(&root)?;
    let branch = root.join(".git/refs/heads/main");
    let watcher = unwatched(&root, &validation)?;
    let supervisor = tokio::spawn(run_index_supervisor_with(
        watcher,
        invalidations,
        context,
        workspace_capture(),
    ));
    until("the preparation publishes every file", async || {
        let current = Arc::clone(&published.read().await.current);
        current.preparation.is_none() && current.reads.workspace_index().file_count() > 0
    })
    .await?;
    let reads = Arc::clone(&published.read().await.current.reads);
    // The start prepares `HEAD` too, and is to read it before the first commit moves it.
    let start = head(&root)?;
    until("the commit of the start is prepared", async || {
        reads.holds_commit(&start)
    })
    .await?;
    compare_with_head(&root, &reads)?;

    // `other.rs` stays edited, so each preparation has a file to read.
    git(&root, &["commit", "-q", "-m", "first", "lib.rs"]);
    let first = head(&root)?;
    assert!(reads.owes_commit(&first));
    report_control_file(&roots, &validation, &branch);
    until("a commit of indexed files is prepared", async || {
        !reads.owes_commit(&first)
    })
    .await?;

    // The preparation of the second commit gives way to this turn.
    let turn = gate.turn(&root, gate.priority(&root), &validation.cancellation);
    let turn = turn.await.ok_or("the gate grants a turn")?;
    git(&root, &["commit", "-q", "--allow-empty", "-m", "second"]);
    // A queued preparation has claimed the commit but has no worker or
    // comparison lock yet. Asking to compare would give it priority.
    let second = head(&root)?;
    let (second, claimed) = validation
        .watched_preparation
        .get_or_init(|| (second, tokio::sync::Notify::new()));
    report_control_file(&roots, &validation, &branch);
    tokio::time::timeout(STEP_MAX, claimed.notified())
        .await
        .map_err(|_| "the second commit is under preparation")?;
    assert!(reads.owes_commit(second));
    assert!(reads.begin_preparation(second).is_none());
    git(&root, &["commit", "-q", "--allow-empty", "-m", "third"]);
    let third = head(&root)?;
    report_control_file(&roots, &validation, &branch);
    until("the third commit is compared", async || {
        validation.compared_commit().as_ref() == Some(&third)
    })
    .await?;
    assert!(reads.owes_commit(&third));
    drop(turn);
    until(
        "the third commit is prepared after the second",
        async || !reads.owes_commit(&third),
    )
    .await?;

    let found = published
        .read()
        .await
        .current
        .reads
        .workspace_index_handle();
    let folded = Arc::new(found.folded(&|| false)?);
    validation.take_base(found, Arc::clone(&folded))?;
    until("HEAD is prepared over the new base", async || {
        let current = Arc::clone(&published.read().await.current);
        Arc::ptr_eq(&current.reads.workspace_index_handle(), &folded)
            && !current.reads.owes_commit(&third)
    })
    .await?;
    validation.cancellation.cancel();
    tokio::time::timeout(STEP_MAX, supervisor).await??;
    Ok(())
}

/// `HEAD` moves on before its preparation reads it: the newer commit is prepared, and the
/// supervisor is asked for no turn, for the event of that commit brings one.
#[tokio::test]
async fn a_commit_prepared_before_its_event_asks_for_no_turn() -> TestResult {
    let directory = pinned_workspace()?;
    let root = fs::canonicalize(directory.path())?;
    init(&root);
    fs::write(root.join("lib.rs"), "pub fn before() {}\n")?;
    commit_all(&root, "add the source");
    fs::write(root.join("lib.rs"), "pub fn after() {}\n")?;
    let (context, _invalidations) = initial_preparation_context(&root)?;
    prepare_initial_workspace(&context).await?;
    let reads = Arc::clone(&current(&context).await.reads);
    compare_with_head(&root, &reads)?;

    git(&root, &["commit", "-q", "--allow-empty", "-m", "second"]);
    let second = head(&root)?;
    context.validation.observe_git_control()?;
    compare_commits(&context).await?;
    assert_eq!(context.validation.compared_commit(), Some(second.clone()));
    git(&root, &["commit", "-q", "--allow-empty", "-m", "third"]);
    let third = head(&root)?;
    let preparing = prepare_commit_behind(&context).await;
    let preparing = preparing.ok_or("the second commit is owed")?;
    tokio::time::timeout(STEP_MAX, preparing).await??;
    assert!(!reads.owes_commit(&third), "the commit HEAD names is held");
    assert!(reads.owes_commit(&second));
    assert!(
        !context.validation.locked_git().owed,
        "no turn is asked for"
    );
    Ok(())
}

/// A preparation can reach the only worker before the comparison holding the read lock.
#[tokio::test]
async fn a_commit_preparation_leaves_the_worker_free_for_a_comparison() -> TestResult {
    let directory = pinned_workspace()?;
    let root = fs::canonicalize(directory.path())?;
    init(&root);
    fs::write(root.join("lib.rs"), "pub fn before() {}\n")?;
    commit_all(&root, "add the source");
    fs::write(root.join("lib.rs"), "pub fn after() {}\n")?;
    let (mut context, _invalidations) = initial_preparation_context(&root)?;
    context.lanes = crate::blocking::WorkerLanes::isolated(1);
    prepare_initial_workspace(&context).await?;
    let reads = Arc::clone(&current(&context).await.reads);
    compare_with_head(&root, &reads)?;
    git(&root, &["commit", "-q", "--allow-empty", "-m", "second"]);
    context.validation.observe_git_control()?;
    compare_commits(&context).await?;
    let comparing = reads.comparing().await;
    let preparing = prepare_commit_behind(&context).await.ok_or("commit owed")?;
    tokio::task::yield_now().await;
    let compared = crate::blocking::on_pool(&context.lanes.read.rayon_pool, || ());
    let result = tokio::time::timeout(STEP_MAX, compared).await;
    drop(comparing);
    result.map_err(|_| "commit preparation blocked the comparison")??;
    tokio::time::timeout(STEP_MAX, preparing).await??;
    assert!(reads.holds_commit(&head(&root)?));
    Ok(())
}

/// The turn for a commit is refused while another commit is prepared. That preparation asks
/// for the turn again when it ends, also when it failed.
#[tokio::test]
async fn a_preparation_that_ends_asks_for_the_commit_made_meanwhile() -> TestResult {
    let directory = pinned_workspace()?;
    let root = fs::canonicalize(directory.path())?;
    init(&root);
    fs::write(root.join("lib.rs"), "pub fn before() {}\n")?;
    commit_all(&root, "add the source");
    fs::write(root.join("lib.rs"), "pub fn after() {}\n")?;
    let (context, _invalidations) = initial_preparation_context(&root)?;
    prepare_initial_workspace(&context).await?;
    let current = current(&context).await;
    compare_with_head(&root, &current.reads)?;
    let first = head(&root)?;
    git(&root, &["commit", "-q", "--allow-empty", "-m", "second"]);
    for failed in [false, true] {
        context.validation.observe_git_control()?;
        compare_commits(&context).await?;
        assert_eq!(context.validation.compared_commit(), Some(head(&root)?));
        let ended = EndedPreparation {
            reads: Arc::clone(&current.reads),
            commit: first.clone(),
            compared: Some(first.clone()),
            validation: Arc::downgrade(&context.validation),
            found: whole_index_beneath(&current),
        };
        ended.settle(if failed {
            errors::server::read_cancelled().fail()
        } else {
            Ok(())
        });
        assert!(context.validation.locked_git().owed, "failed: {failed}");
    }
    Ok(())
}
