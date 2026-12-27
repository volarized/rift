use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rift_error::errors;
use rift_history::fixture::{commit_all, commit_missing_subtree, git, init};
use rift_history_store::{CommitRecord, HistoryStore, STORE_FOLDER_NAME, StoreLocation};
use rift_protocol::configuration::HistoryConfiguration;
use rift_protocol::read::CommitAuthor;
use rift_server::FillProgress;
use tokio_util::sync::CancellationToken;

use super::{AnalysisGate, FillBounds, HistoryLane, HistoryTask, OpenedStore, store_revision};
use crate::http::IdleTracker;
use crate::validation::ConfigurationState;
use crate::validation::tests::{ANALYZER_A, ANALYZER_B};
use rift_tracing::LogDrain;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// How long a test waits for a background fill of a few fixture commits.
const FILL_WAIT_MAX: Duration = Duration::from_secs(30);

/// The poll interval a test re-reads the store at while it waits.
const FILL_POLL: Duration = Duration::from_millis(50);

/// A committed workspace: `beacon` introduced, then grown, under `rift_toml`.
fn committed_workspace(rift_toml: &str) -> TestResult<tempfile::TempDir> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    crate::server::hermetic_workspace(root, rift_toml)?;
    fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
    init(root);
    commit_all(root, "introduce beacon");
    fs::write(root.join("lib.rs"), "pub fn beacon() { let _grown = 1; }\n")?;
    commit_all(root, "grow beacon");
    Ok(directory)
}

fn head_of(root: &Path) -> TestResult<String> {
    Ok(rift_history::Repository::open(root)?
        .resolve("HEAD")?
        .commit_id())
}

/// The store a lane over `root` opens, for a test that reads it directly.
fn lane_store(root: &Path, analyzer_revision: &str) -> TestResult<HistoryStore> {
    let configuration = ConfigurationState::accept(root);
    let revision = store_revision(analyzer_revision, &configuration);
    let location = StoreLocation::repository(&root.join(".git"), &revision);
    Ok(off_the_runtime(|| HistoryStore::open(&location))?)
}

/// Runs `blocking` on a thread of its own, as the server runs a store open or write on a
/// blocking thread: a store waits for its file's write turn there, which `tokio` refuses
/// inside an asynchronous execution context such as a test's runtime.
fn off_the_runtime<T: Send>(blocking: impl FnOnce() -> T + Send) -> T {
    std::thread::scope(|scope| scope.spawn(blocking).join())
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

/// Waits until the store at `root` holds `commit`, at most [`FILL_WAIT_MAX`].
async fn wait_until_held(root: &Path, analyzer_revision: &str, commit: &str) -> TestResult {
    let store = lane_store(root, analyzer_revision)?;
    let reader = store.reader();
    let deadline = tokio::time::Instant::now() + FILL_WAIT_MAX;
    loop {
        if reader.connect()?.commit(commit)?.is_some() {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("the store never held {commit}").into());
        }
        tokio::time::sleep(FILL_POLL).await;
    }
}

/// The history task over the store a lane opens for `root`, driven one step at a
/// time, with `gate` run before each commit's analysis.
fn history_task(root: &Path, gate: Option<AnalysisGate>) -> TestResult<HistoryTask> {
    let configuration = ConfigurationState::accept(root);
    let history = configuration.history_configuration();
    // The store's tables are created off the runtime first, so the open below only reads
    // them and records on this thread, where the test's recorder captures it.
    lane_store(root, ANALYZER_A)?;
    let opened = OpenedStore::open_with_owner(
        (root, &rift_protocol::identity::SymbolNamespace::Local),
        &configuration,
        &history,
        ANALYZER_A,
    )()
    .ok_or("a committed workspace opens its history store")?;
    Ok(HistoryTask {
        writer: Arc::new(super::StoreWriter::unserved().0),
        gave_way: std::sync::atomic::AtomicBool::new(false),
        store: Arc::new(opened.store),
        analysis: Arc::new(opened.analysis),
        progress: Arc::new(FillProgress::default()),
        bounds: FillBounds::from_configuration(&history),
        activity: Arc::new(IdleTracker::new()),
        warned_tags: HashSet::new(),
        warned_past_bound: 0,
        gate,
    })
}

/// How many commits the store of `task` holds.
fn held(task: &HistoryTask) -> TestResult<usize> {
    Ok(task.store.reader().connect()?.held()?.len())
}

/// Runs `statements` on the store `task` opened, through a connection of its own.
fn execute_on_store(task: &HistoryTask, statements: &str) -> TestResult {
    let location = task.store.location();
    let connection = rusqlite::Connection::open(location.database())?;
    let scope: i64 = connection.query_row(
        "SELECT id FROM history_scopes WHERE revision=?1",
        [location.revision()],
        |row| row.get(0),
    )?;
    connection
        .execute_batch(&statements.replace("@commits", &format!("history_{scope}_commits")))?;
    Ok(())
}

/// The message and fields of each warning or error `drain` holds at `operation`; the
/// `INFO` records of a fill's start and end are left out.
fn records_at(drain: &mut LogDrain, operation: &str) -> Vec<(String, String)> {
    drain
        .queued_records()
        .into_iter()
        .filter(|record| {
            record.operation() == operation && matches!(record.level(), "warn" | "error")
        })
        .map(|record| (record.message().to_owned(), record.fields().to_owned()))
        .collect()
}

/// The store the lane over `root` opens, opened under a log capture.
fn opened_under_capture(root: &Path) -> TestResult<(Option<OpenedStore>, LogDrain)> {
    let configuration = ConfigurationState::accept(root);
    let history = configuration.history_configuration();
    let (recorder, drain) = rift_tracing::ScopedRecorder::builder().install()?;
    let opened = OpenedStore::open_with_owner(
        (root, &rift_protocol::identity::SymbolNamespace::Local),
        &configuration,
        &history,
        ANALYZER_A,
    )();
    drop(recorder);
    Ok((opened, drain))
}

async fn start(
    root: &Path,
    analyzer_revision: &str,
    activity: Arc<IdleTracker>,
    cancellation: &CancellationToken,
) -> TestResult<HistoryLane> {
    let configuration = ConfigurationState::accept(root);
    HistoryLane::start(
        root,
        &configuration,
        analyzer_revision,
        (activity, cancellation.clone(), None),
    )
    .await
    .ok_or_else(|| "a committed workspace opens its history store".into())
}

#[test]
fn a_batch_takes_its_first_commit_whatever_it_parsed_and_more_within_both_bounds() {
    let bounds = FillBounds::from_configuration(&HistoryConfiguration::default());
    assert!(bounds.admits(0, 0, 5_000_000), "one commit is the floor");
    assert!(bounds.admits(1, 400_000, 600_000));
    assert!(
        !bounds.admits(1, 400_000, 600_001),
        "no batch holds more than 1,000,000 parsed bytes past its first commit"
    );
    assert!(bounds.admits(24, 0, 0));
    assert!(
        !bounds.admits(25, 0, 0),
        "no batch holds more than 25 commits"
    );
    assert!(
        !bounds.admits(1, 5_000_000, 0),
        "an oversized first commit is a batch alone"
    );
}

#[test]
fn the_pause_after_a_parse_holds_the_cpu_share() {
    let share = |cpu_share: f64| {
        FillBounds::from_configuration(&HistoryConfiguration {
            cpu_share,
            ..HistoryConfiguration::default()
        })
    };
    let spent = Duration::from_millis(100);
    assert_eq!(share(0.25).pause_after(spent), Duration::from_millis(300));
    assert_eq!(share(0.5).pause_after(spent), spent);
    assert_eq!(share(1.0).pause_after(spent), Duration::ZERO);
    assert_eq!(share(0.25).pause_after(Duration::ZERO), Duration::ZERO);
}

#[test]
fn two_analyzers_and_two_strategies_key_distinct_history_scopes() -> TestResult {
    let everything = committed_workspace("")?;
    let selective = committed_workspace(
        "[providers.history]\nstrategy = \"selective\"\nreleases = [\"v*\"]\n",
    )?;
    let narrowed = committed_workspace("[source]\nexclude = [\"other.rs\"]\n")?;
    let everything = ConfigurationState::accept(everything.path());
    let selective = ConfigurationState::accept(selective.path());
    let narrowed = ConfigurationState::accept(narrowed.path());

    let analyzer_a = store_revision(ANALYZER_A, &everything);

    assert_eq!(analyzer_a, store_revision(ANALYZER_A, &everything));
    assert_ne!(analyzer_a, store_revision(ANALYZER_B, &everything));
    assert_ne!(analyzer_a, store_revision(ANALYZER_A, &selective));
    assert_ne!(analyzer_a, store_revision(ANALYZER_A, &narrowed));
    Ok(())
}

#[tokio::test]
async fn a_served_sync_pass_holds_every_selected_revision_across_worktrees() -> TestResult {
    let directory = committed_workspace("")?;
    let root = directory.path();
    fs::write(root.join("lib.rs"), "pub fn beacon() { let _third = 3; }\n")?;
    commit_all(root, "third beacon");
    let others = tempfile::tempdir()?;
    for name in ["first", "second", "third"] {
        let linked = others.path().join(name);
        git(
            root,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                name,
                linked.to_str().ok_or("path")?,
            ],
        );
        fs::write(linked.join(format!("{name}.rs")), "pub fn side() {}\n")?;
        commit_all(&linked, &format!("{name} change"));
    }
    let task = history_task(root, None)?;
    let (answer, answered) = tokio::sync::oneshot::channel();
    let pass = super::HistoryPass {
        revisions: None,
        full: false,
        answer,
    };

    let configuration = ConfigurationState::accept(root);
    let opened = OpenedStore::open_with_owner(
        (root, &rift_protocol::identity::SymbolNamespace::Local),
        &configuration,
        &configuration.history_configuration(),
        ANALYZER_A,
    );
    let opened = tokio::task::spawn_blocking(opened)
        .await?
        .ok_or("a committed workspace opens its history store")?;
    let work = super::PassWork {
        store: Arc::clone(&task.store),
        open: opened.open,
        stop: CancellationToken::new(),
    };

    let filler = super::run_pass(None, &work, pass).await;

    assert!(filler.is_some(), "the pass hands the fill lock back");
    assert_eq!(answered.await??, 6);
    assert_eq!(held(&task)?, 6);
    assert!(
        task.store
            .reader()
            .connect()?
            .held()?
            .contains_key(&head_of(root)?)
    );
    Ok(())
}

#[tokio::test]
async fn a_pass_beside_another_filler_counts_the_held_revisions_within_its_bound() -> TestResult {
    let directory = committed_workspace("")?;
    let root = directory.path();
    let task = history_task(root, None)?;
    let configuration = ConfigurationState::accept(root);
    let opened = OpenedStore::open_with_owner(
        (root, &rift_protocol::identity::SymbolNamespace::Local),
        &configuration,
        &configuration.history_configuration(),
        ANALYZER_A,
    );
    let opened = tokio::task::spawn_blocking(opened)
        .await?
        .ok_or("a committed workspace opens its history store")?;
    let work = super::PassWork {
        store: Arc::clone(&task.store),
        open: opened.open,
        stop: CancellationToken::new(),
    };
    let pass = |revisions| {
        let (answer, answered) = tokio::sync::oneshot::channel();
        let pass = super::HistoryPass {
            revisions,
            full: false,
            answer,
        };
        (pass, answered)
    };
    let (every, answered) = pass(None);
    let filler = super::run_pass(None, &work, every).await;
    assert!(filler.is_some(), "the fill lock stays held by this filler");
    assert_eq!(answered.await??, 2);

    for (revisions, expected) in [(Some(1), 1), (None, 2)] {
        let (bounded, answered) = pass(revisions);
        assert!(
            super::run_pass(None, &work, bounded).await.is_none(),
            "a pass without the fill lock hands no filler back"
        );
        assert_eq!(answered.await??, expected, "{revisions:?}");
    }
    assert_eq!(held(&task)?, 2);
    Ok(())
}

#[tokio::test]
async fn a_running_fill_gives_way_to_a_served_pass_at_its_batch_boundary() -> TestResult {
    let directory = committed_workspace("[providers.history]\nbatch_commits = 1\n")?;
    let root = directory.path();
    for step in 0..3 {
        fs::write(
            root.join("lib.rs"),
            format!("pub fn beacon() {{ {step} }}\n"),
        )?;
        commit_all(root, &format!("step {step}"));
    }
    let analyzed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (entered, entered_rx) = std::sync::mpsc::channel::<()>();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let released = std::sync::Mutex::new(released);
    let counter = Arc::clone(&analyzed);
    // The first analysis waits for the test; the second opens the next batch, which
    // waits until the test ends, so a fill that does not give way at the batch boundary
    // never lets the pass run.
    let gate: AnalysisGate = Arc::new(move || {
        let call = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if call == 0 {
            let _ = entered.send(());
        }
        if call != 1 {
            let _ = released.lock().expect("gate").recv();
        }
    });
    let configuration = ConfigurationState::accept(root);
    let cancellation = CancellationToken::new();
    let lane = HistoryLane::start(
        root,
        &configuration,
        ANALYZER_A,
        (
            Arc::new(IdleTracker::new()),
            cancellation.clone(),
            Some(gate),
        ),
    )
    .await
    .ok_or("a committed workspace opens its history store")?;
    tokio::task::spawn_blocking(move || entered_rx.recv()).await??;
    let pass = tokio::spawn({
        let lane = lane.clone();
        async move { lane.sync(None, false).await }
    });
    while !lane.writer.pass_waits() {
        tokio::time::sleep(FILL_POLL).await;
    }
    release.send(())?;

    let revisions = tokio::time::timeout(FILL_WAIT_MAX, pass).await???;

    assert_eq!(revisions, 5);
    assert!(
        analyzed.load(std::sync::atomic::Ordering::SeqCst) < 5,
        "the pass ran before the fill analyzed every commit"
    );
    cancellation.cancel();
    drop(release);
    Ok(())
}

#[tokio::test]
async fn a_lane_fills_each_analyzer_scope_in_one_repository_database() -> TestResult {
    let directory = committed_workspace("")?;
    let root = directory.path();
    let head = head_of(root)?;
    let cancellation = CancellationToken::new();

    let _first = start(
        root,
        ANALYZER_A,
        Arc::new(IdleTracker::new()),
        &cancellation,
    )
    .await?;
    let _second = start(
        root,
        ANALYZER_B,
        Arc::new(IdleTracker::new()),
        &cancellation,
    )
    .await?;
    wait_until_held(root, ANALYZER_A, &head).await?;
    wait_until_held(root, ANALYZER_B, &head).await?;

    let files: Vec<String> = fs::read_dir(root.join(".git/.rift"))?
        .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
        .collect::<Result<_, _>>()?;
    let index = rift_core::constants::INDEX_DATABASE_FILE_NAME;
    assert!(files.iter().any(|name| name == index));
    assert!(!files.iter().any(|name| {
        std::path::Path::new(name)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("db"))
    }));
    let db = rusqlite::Connection::open(root.join(".git/.rift").join(index))?;
    let scopes: i64 = db.query_row("SELECT count(*) FROM history_scopes", [], |row| row.get(0))?;
    assert_eq!(scopes, 2);
    assert!(!root.join(".rift").join(index).is_file());
    cancellation.cancel();
    Ok(())
}

/// Two worktrees of one repository open one store. The lane of the second writes the
/// commit only its branch holds, through the filler the first lane's task took.
#[tokio::test]
async fn the_lanes_of_two_worktrees_write_one_store_through_one_filler() -> TestResult {
    let directory = committed_workspace("")?;
    let root = directory.path();
    let parent = tempfile::tempdir()?;
    let linked = parent.path().join("linked");
    git(
        root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "linked",
            linked.to_str().ok_or("the fixture path is UTF-8")?,
        ],
    );
    let cancellation = CancellationToken::new();
    let first = start(
        root,
        ANALYZER_A,
        Arc::new(IdleTracker::new()),
        &cancellation,
    )
    .await?;
    // The first lane's task holds the fill lock from its first fill on.
    wait_until_held(root, ANALYZER_A, &head_of(root)?).await?;
    fs::write(
        linked.join("lib.rs"),
        "pub fn beacon() { let _linked = 2; }\n",
    )?;
    commit_all(&linked, "grow beacon in the linked worktree");
    let linked_head = head_of(&linked)?;

    let second = start(
        &linked,
        ANALYZER_A,
        Arc::new(IdleTracker::new()),
        &cancellation,
    )
    .await?;
    let revisions = tokio::time::timeout(FILL_WAIT_MAX, second.sync(None, false)).await??;

    assert_eq!(revisions, 3, "the pass wrote every commit it selects");
    assert!(Arc::ptr_eq(&first.writer, &second.writer));
    let reads = lane_store(root, ANALYZER_A)?.reader().connect()?;
    assert!(
        reads.commit(&linked_head)?.is_some(),
        "the linked worktree's pass wrote its own commit"
    );
    let bounded = tokio::time::timeout(FILL_WAIT_MAX, second.sync(Some(2), false)).await??;
    assert_eq!(bounded, 2, "the limit counts every worktree in one total");
    assert!(
        reads.commit(&linked_head)?.is_some(),
        "a bounded pass leaves the configured window stored"
    );
    cancellation.cancel();
    Ok(())
}

/// A lane stopped while its bounded pass waits behind another lane's fill leaves nothing
/// that keeps the store's other lanes from filling: the fill it interrupted ends, and a
/// lane started afterwards writes a new commit.
#[tokio::test]
async fn a_lane_that_stops_with_a_pass_waiting_leaves_the_other_lanes_filling() -> TestResult {
    let directory = committed_workspace("")?;
    let root = directory.path();
    let parent = tempfile::tempdir()?;
    let linked = parent.path().join("linked");
    git(
        root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "linked",
            linked.to_str().ok_or("the fixture path is UTF-8")?,
        ],
    );
    let (entered, entered_rx) = std::sync::mpsc::channel::<()>();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let released = std::sync::Mutex::new(released);
    let called = std::sync::atomic::AtomicBool::new(false);
    // The first analysis waits for the test, so the first lane holds the filler meanwhile.
    let gate: AnalysisGate = Arc::new(move || {
        if !called.swap(true, std::sync::atomic::Ordering::SeqCst) {
            let _ = entered.send(());
            let _ = released.lock().expect("gate").recv();
        }
    });
    let configuration = ConfigurationState::accept(root);
    let cancellation = CancellationToken::new();
    let first = HistoryLane::start(
        root,
        &configuration,
        ANALYZER_A,
        (
            Arc::new(IdleTracker::new()),
            cancellation.clone(),
            Some(gate),
        ),
    )
    .await
    .ok_or("a committed workspace opens its history store")?;
    tokio::task::spawn_blocking(move || entered_rx.recv()).await??;
    let stopped = CancellationToken::new();
    let second = start(&linked, ANALYZER_A, Arc::new(IdleTracker::new()), &stopped).await?;
    let pass = tokio::spawn({
        let second = second.clone();
        async move { second.sync(None, false).await }
    });
    while !first.writer.pass_waits() {
        tokio::time::sleep(FILL_POLL).await;
    }

    stopped.cancel();
    pass.abort();
    drop(second);
    release.send(())?;

    wait_until_held(root, ANALYZER_A, &head_of(root)?).await?;
    fs::write(root.join("lib.rs"), "pub fn beacon() { let _later = 3; }\n")?;
    commit_all(root, "grow beacon after the stop");
    let _third = start(
        root,
        ANALYZER_A,
        Arc::new(IdleTracker::new()),
        &cancellation,
    )
    .await?;
    wait_until_held(root, ANALYZER_A, &head_of(root)?).await?;
    assert!(!first.writer.pass_waits());
    cancellation.cancel();
    Ok(())
}

/// A lane stopped in the middle of a batch hands the filler back when the batch ends, so
/// the pass of another lane that waited for it writes its commit.
#[tokio::test]
async fn a_pass_writes_after_another_lane_stopped_in_the_middle_of_a_batch() -> TestResult {
    let directory = committed_workspace("")?;
    let root = directory.path();
    let parent = tempfile::tempdir()?;
    let linked = parent.path().join("linked");
    git(
        root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "linked",
            linked.to_str().ok_or("the fixture path is UTF-8")?,
        ],
    );
    fs::write(
        linked.join("lib.rs"),
        "pub fn beacon() { let _linked = 2; }\n",
    )?;
    commit_all(&linked, "grow beacon in the linked worktree");
    let linked_head = head_of(&linked)?;
    let (entered, entered_rx) = std::sync::mpsc::channel::<()>();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let released = std::sync::Mutex::new(released);
    let called = std::sync::atomic::AtomicBool::new(false);
    // The first analysis waits for the test on its blocking thread, with the filler.
    let gate: AnalysisGate = Arc::new(move || {
        if !called.swap(true, std::sync::atomic::Ordering::SeqCst) {
            let _ = entered.send(());
            let _ = released.lock().expect("gate").recv();
        }
    });
    let configuration = ConfigurationState::accept(root);
    let stopped = CancellationToken::new();
    let first = HistoryLane::start(
        root,
        &configuration,
        ANALYZER_A,
        (Arc::new(IdleTracker::new()), stopped.clone(), Some(gate)),
    )
    .await
    .ok_or("a committed workspace opens its history store")?;
    tokio::task::spawn_blocking(move || entered_rx.recv()).await??;
    let cancellation = CancellationToken::new();
    let second = start(
        &linked,
        ANALYZER_A,
        Arc::new(IdleTracker::new()),
        &cancellation,
    )
    .await?;

    stopped.cancel();
    let pass = tokio::spawn({
        let second = second.clone();
        async move { second.sync(None, false).await }
    });
    while !first.writer.pass_waits() {
        tokio::time::sleep(FILL_POLL).await;
    }
    release.send(())?;
    let revisions = tokio::time::timeout(FILL_WAIT_MAX, pass).await???;

    assert_eq!(revisions, 3, "the pass wrote every commit it selects");
    let reads = lane_store(root, ANALYZER_A)?.reader().connect()?;
    assert!(
        reads.commit(&linked_head)?.is_some(),
        "the pass wrote with the filler the stopped lane handed back"
    );
    cancellation.cancel();
    Ok(())
}

#[tokio::test]
async fn a_selective_lane_fills_the_releases_it_selects() -> TestResult {
    let directory = committed_workspace(
        "[providers.history]\nstrategy = \"selective\"\nreleases = [\"v*\"]\n",
    )?;
    let root = directory.path();
    git(root, &["tag", "v1.0.0", "HEAD~1"]);
    git(root, &["tag", "v2.0.0", "HEAD"]);
    let head = head_of(root)?;
    let cancellation = CancellationToken::new();

    let _lane = start(
        root,
        ANALYZER_A,
        Arc::new(IdleTracker::new()),
        &cancellation,
    )
    .await?;
    wait_until_held(root, ANALYZER_A, &head).await?;

    let reads = lane_store(root, ANALYZER_A)?.reader().connect()?;
    let newest = reads.commit(&head)?.ok_or("the newest release is held")?;
    let oldest = newest.base.clone().ok_or("the newest release has a base")?;
    let oldest = reads.commit(&oldest)?.ok_or("the oldest release is held")?;
    assert!(
        oldest.boundary,
        "the oldest release is compared with nothing"
    );
    cancellation.cancel();
    Ok(())
}

#[tokio::test]
async fn the_fill_runs_a_batch_after_its_bounded_wait_while_requests_overlap() -> TestResult {
    let directory = committed_workspace("")?;
    let root = directory.path();
    let head = head_of(root)?;
    let activity = Arc::new(IdleTracker::new());
    let busy = activity.begin();
    let cancellation = CancellationToken::new();

    let _lane = start(root, ANALYZER_A, Arc::clone(&activity), &cancellation).await?;
    wait_until_held(root, ANALYZER_A, &head).await?;

    drop(busy);
    cancellation.cancel();
    Ok(())
}

#[tokio::test]
async fn a_batch_records_its_start_with_the_pending_commits_of_the_plan() -> TestResult {
    let directory = committed_workspace("")?;
    let root = directory.path();
    let head = head_of(root)?;
    let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
    let cancellation = CancellationToken::new();
    let activity = Arc::new(IdleTracker::new());

    let _lane = start(root, ANALYZER_A, activity, &cancellation).await?;
    wait_until_held(root, ANALYZER_A, &head).await?;
    cancellation.cancel();

    let starts: Vec<_> = drain
        .queued_records()
        .into_iter()
        .filter(|record| record.message() == "history batch started")
        .collect();
    let first = starts.first().ok_or("no batch start was recorded")?;
    assert_eq!(first.level(), "debug");
    assert_eq!(first.component(), "history");
    assert_eq!(first.operation(), "history.batch");
    assert_eq!(
        first.fields(),
        concat!(
            r#"{"code.function.name":"rift_mcp::history::HistoryTask::fill_planned","#,
            r#""phase":"start","pending":"2","root_span":{"name":"history.batch","#,
            r#""fields":{"component":"history","operation":"history.batch","#,
            r#""code.function.name":"rift_mcp::history::HistoryTask::fill_planned"}}}"#,
        ),
        "the first batch starts inside its span with both commits of the fixture pending"
    );
    Ok(())
}

#[tokio::test]
async fn a_settled_wait_ends_at_its_bound_or_when_the_last_request_completes() {
    let activity = IdleTracker::new();
    assert!(activity.settled(Duration::from_millis(10)).await);

    let busy = activity.begin();
    assert!(!activity.settled(Duration::from_millis(20)).await);

    let waiting = activity.settled(Duration::from_secs(30));
    tokio::pin!(waiting);
    tokio::select! {
        biased;
        _ = &mut waiting => panic!("the wait cannot settle while a request runs"),
        () = tokio::time::sleep(Duration::from_millis(20)) => {}
    }
    drop(busy);
    assert!(waiting.await, "the last completion settles the wait");
}

#[tokio::test]
async fn a_disabled_history_provider_opens_no_store() -> TestResult {
    let directory = committed_workspace("[providers.history]\nenabled = false\n")?;
    let configuration = ConfigurationState::accept(directory.path());

    let lane = HistoryLane::start(
        directory.path(),
        &configuration,
        ANALYZER_A,
        (Arc::new(IdleTracker::new()), CancellationToken::new(), None),
    )
    .await;

    assert!(lane.is_none());
    let folder = directory.path().join(".git").join(STORE_FOLDER_NAME);
    assert!(!folder.exists());
    Ok(())
}

#[tokio::test]
async fn an_unversioned_workspace_opens_no_store() -> TestResult {
    let directory = tempfile::tempdir()?;
    crate::server::hermetic_workspace(directory.path(), "")?;
    let configuration = ConfigurationState::accept(directory.path());

    let lane = HistoryLane::start(
        directory.path(),
        &configuration,
        ANALYZER_A,
        (Arc::new(IdleTracker::new()), CancellationToken::new(), None),
    )
    .await;

    assert!(lane.is_none());
    Ok(())
}

/// The message a lane logs when its store does not open.
const STORE_NOT_OPENED: &str = "the history store could not open; symbol history is unavailable";

/// The message a failed fill step logs.
const FILL_STOPPED: &str =
    "a history store fill stopped; the next fill plans again from what the store holds";

#[test]
fn a_store_folder_the_filesystem_cannot_create_leaves_the_lane_off_and_warns() -> TestResult {
    let directory = committed_workspace("")?;
    let root = directory.path();
    fs::write(
        root.join(".git").join(STORE_FOLDER_NAME),
        b"a file where the folder goes\n",
    )?;

    let (opened, mut drain) = opened_under_capture(root)?;

    assert!(opened.is_none());
    let records = records_at(&mut drain, "history.open");
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0].0, STORE_NOT_OPENED);
    assert!(records[0].1.contains("create store folder"), "{records:?}");
    Ok(())
}

/// A workspace removed after its configuration was accepted and before its store opens
/// cannot be read as a repository: that refusal is not the unversioned case, so the
/// lane stays off and warns.
#[test]
fn a_workspace_removed_before_its_store_opens_leaves_the_lane_off_and_warns() -> TestResult {
    let directory = committed_workspace("")?;
    let root = directory.path().to_path_buf();
    let configuration = ConfigurationState::accept(&root);
    let history = configuration.history_configuration();
    let opening = OpenedStore::open_with_owner(
        (&root, &rift_protocol::identity::SymbolNamespace::Local),
        &configuration,
        &history,
        ANALYZER_A,
    );
    fs::remove_dir_all(&root)?;
    let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;

    let opened = opening();
    drop(recorder);

    assert!(opened.is_none());
    let records = records_at(&mut drain, "history.open");
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0].0, STORE_NOT_OPENED);
    assert!(
        records[0].1.contains("canonicalize workspace root"),
        "{records:?}"
    );
    Ok(())
}

#[tokio::test]
async fn a_release_pattern_that_does_not_compile_refuses_the_configuration() -> TestResult {
    let directory = committed_workspace(
        "[providers.history]\nstrategy = \"selective\"\nreleases = [\"v[1\"]\n",
    )?;
    let root = directory.path();

    let configuration = ConfigurationState::accept(root);

    let Err(refused) = &configuration.accepted else {
        return Err("an unclosed class compiles into no matcher, so rift.toml is refused".into());
    };
    assert_eq!(
        refused.slug(),
        errors::core::configuration_history_release_pattern_invalid::SLUG
    );
    assert!(
        refused
            .context()
            .any(|(key, value)| { key == "field" && value == "providers.history.releases" })
    );
    assert!(
        refused
            .context()
            .any(|(key, value)| key == "pattern" && value == "v[1")
    );
    assert!(
        refused
            .context()
            .any(|(key, value)| { key == "detail" && value.contains("unclosed character class") })
    );
    let lane = HistoryLane::start(
        root,
        &configuration,
        ANALYZER_A,
        (Arc::new(IdleTracker::new()), CancellationToken::new(), None),
    )
    .await;
    assert!(lane.is_none(), "a refused configuration opens no store");
    assert!(!root.join(".git").join(STORE_FOLDER_NAME).exists());
    Ok(())
}

#[test]
fn a_released_fill_lock_the_sweep_cannot_delete_is_logged_and_the_lane_opens() -> TestResult {
    let directory = committed_workspace("")?;
    let root = directory.path();
    let location = StoreLocation::repository(&root.join(".git"), "released");
    let released = HistoryStore::open(&location)?;
    let fill = released.fill_lock_path();
    let live = fill.with_file_name(
        fill.file_name()
            .ok_or("fill lock name")?
            .to_string_lossy()
            .replace(".fill.lock", ".live.lock"),
    );
    drop(released);
    fs::create_dir_all(&fill)?;

    let (opened, mut drain) = opened_under_capture(root)?;
    let opened = opened.ok_or("history lane opens")?;
    let records = records_at(&mut drain, "history.sweep");
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(
        records[0].0,
        "a released history store revision could not be swept"
    );
    assert!(live.exists());
    assert!(
        location.has_scope()?,
        "refused cleanup keeps its scope for a retry"
    );
    fs::remove_dir(&fill)?;
    assert_eq!(opened.store.sweep()?.deleted(), ["released"]);
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_scope_sweep_releases_history_without_listing_the_store_folder() -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;
    let directory = committed_workspace("")?;
    let root = directory.path();
    let folder = root.join(".git").join(STORE_FOLDER_NAME);
    let released = StoreLocation::repository(&root.join(".git"), "released");
    drop(HistoryStore::open(&released)?);
    // Scope selection reads SQLite; locking and deletion need write and search access.
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o300))?;
    let (opened, _drain) = opened_under_capture(root)?;
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o755))?;

    assert!(opened.is_some());
    assert!(!released.has_scope()?, "the released scope was swept");
    Ok(())
}

#[tokio::test]
async fn a_plan_that_fails_is_logged_whether_the_task_fills_or_observes() -> TestResult {
    let directory = committed_workspace("")?;
    let root = directory.path();
    // Every plan reads the shallow file, and a folder in its place refuses the read.
    fs::create_dir(root.join(".git/shallow"))?;
    let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
    let mut task = history_task(root, None)?;
    let cancellation = CancellationToken::new();

    let filler = task.fill(None, &cancellation).await;
    assert!(filler.is_some(), "a failed plan keeps the fill lock");
    drop(filler);
    let _other = task.store.filler()?.ok_or("the fill lock is free again")?;
    let observed = task.fill(None, &cancellation).await;

    assert!(observed.is_none(), "another filler holds the fill lock");
    let records = records_at(&mut drain, "history.fill");
    assert_eq!(
        records.len(),
        3,
        "the open, the fill, and the observation: {records:?}"
    );
    assert!(records.iter().all(|(message, _)| message == FILL_STOPPED));
    assert!(records[2].1.contains("read shallow file"), "{records:?}");
    Ok(())
}

#[tokio::test]
async fn a_fill_lock_the_filesystem_refuses_is_logged_and_the_task_observes() -> TestResult {
    let directory = committed_workspace("")?;
    let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
    let mut task = history_task(directory.path(), None)?;
    fs::create_dir(task.store.fill_lock_path())?;

    let filler = task.fill(None, &CancellationToken::new()).await;

    assert!(filler.is_none());
    let records = records_at(&mut drain, "history.fill");
    assert_eq!(records.len(), 1, "{records:?}");
    assert!(records[0].1.contains("open fill lock"), "{records:?}");
    let counts = task
        .progress
        .counts()
        .ok_or("the observed plan is recorded")?;
    assert_eq!((counts.analyzed(), counts.total()), (0, 2));
    Ok(())
}

#[tokio::test]
async fn a_commit_past_the_batch_bound_opens_the_next_batch() -> TestResult {
    let directory = committed_workspace("")?;
    let mut task = history_task(directory.path(), None)?;
    task.bounds.commits_max = 1;

    let filler = task.fill(None, &CancellationToken::new()).await;

    assert!(filler.is_some());
    assert_eq!(held(&task)?, 2, "each commit is a batch of its own");
    let counts = task.progress.counts().ok_or("the plan is recorded")?;
    assert_eq!((counts.analyzed(), counts.total()), (2, 2));
    Ok(())
}

/// A fill with commits pending records its start with the pending count, and its end with
/// the commits it wrote; a later fill with nothing pending records neither.
#[tokio::test]
async fn a_fill_with_pending_commits_records_its_start_and_its_end() -> TestResult {
    let directory = committed_workspace("")?;
    let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
    let mut task = history_task(directory.path(), None)?;

    let filler = task.fill(None, &CancellationToken::new()).await;
    let filler = task.fill(filler, &CancellationToken::new()).await;

    assert!(filler.is_some());
    let records: Vec<_> = drain
        .queued_records()
        .into_iter()
        .filter(|record| record.message().starts_with("history fill "))
        .collect();
    let messages: Vec<_> = records
        .iter()
        .map(rift_tracing::LogRecord::message)
        .collect();
    assert_eq!(messages, ["history fill started", "history fill finished"]);
    let started: serde_json::Value = serde_json::from_str(records[0].fields())?;
    assert_eq!(started["pending"], "2", "{started}");
    assert_eq!(started["phase"], "start", "{started}");
    let finished: serde_json::Value = serde_json::from_str(records[1].fields())?;
    assert_eq!(finished["written"], "2", "{finished}");
    assert_eq!(finished["outcome"], "ok", "{finished}");
    Ok(())
}

#[tokio::test]
async fn a_stop_before_the_first_batch_writes_nothing() -> TestResult {
    let directory = committed_workspace("")?;
    let mut task = history_task(directory.path(), None)?;
    let stopped = CancellationToken::new();
    stopped.cancel();

    let filler = task.fill(None, &stopped).await;

    assert!(filler.is_some(), "a stop hands the fill lock back");
    assert_eq!(held(&task)?, 0);
    Ok(())
}

#[tokio::test]
async fn a_stop_during_the_wait_for_an_idle_server_writes_nothing() -> TestResult {
    let directory = committed_workspace("")?;
    let mut task = history_task(directory.path(), None)?;
    task.bounds.idle_wait = Duration::from_secs(3_600);
    let _busy = task.activity.begin();
    let filler = task.store.filler()?.ok_or("no other filler runs")?;
    let plan = task.analysis.plan(&filler.held()?)?;
    let cancellation = CancellationToken::new();

    // The fill is polled into its wait before the second branch's second poll cancels.
    let (filler, ()) = tokio::join!(task.fill_planned(filler, &plan, &cancellation), async {
        tokio::task::yield_now().await;
        cancellation.cancel();
    });

    assert!(filler.is_some(), "a stop hands the fill lock back");
    assert_eq!(held(&task)?, 0);
    Ok(())
}

#[tokio::test]
async fn an_already_filled_history_window_does_not_wait_for_the_repository_writer() -> TestResult {
    let directory = committed_workspace("")?;
    let mut task = history_task(directory.path(), None)?;
    let cancellation = CancellationToken::new();
    let filled = task.fill(None, &cancellation).await;
    assert!(filled.is_some());
    assert_eq!(held(&task)?, 2);

    let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
    let repository = rusqlite::Connection::open(task.store.location().database())?;
    repository.execute_batch("BEGIN IMMEDIATE")?;
    let filled = task.fill(filled, &cancellation).await;
    repository.execute_batch("ROLLBACK")?;
    assert!(filled.is_some());
    assert_eq!(held(&task)?, 2);
    assert!(records_at(&mut drain, "history.fill").is_empty());
    Ok(())
}

#[tokio::test]
async fn a_batch_the_store_refuses_is_logged_and_writes_nothing() -> TestResult {
    let directory = committed_workspace("")?;
    let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
    let mut task = history_task(directory.path(), None)?;
    execute_on_store(
        &task,
        "CREATE TRIGGER refuse_commits BEFORE INSERT ON @commits \
         BEGIN SELECT RAISE(ABORT, 'the store refuses the batch'); END;",
    )?;

    let filler = task.fill(None, &CancellationToken::new()).await;

    assert!(filler.is_some(), "a refused batch keeps the fill lock");
    assert_eq!(held(&task)?, 0);
    let records = records_at(&mut drain, "history.fill");
    assert_eq!(records.len(), 1, "{records:?}");
    assert!(
        records[0].1.contains("the store refuses the batch"),
        "{records:?}"
    );
    Ok(())
}

/// A commit no window of the fixture selects, for a trim to delete.
fn unselected_commit() -> CommitRecord {
    CommitRecord {
        id: "0000000000000000000000000000000000000001".to_owned(),
        base: None,
        boundary: true,
        complete: true,
        author: CommitAuthor {
            name: "Rift Fixture".to_owned(),
            email: "fixture@rift.invalid".to_owned(),
        },
        committed_at: "2026-01-01T00:00:00+00:00".to_owned(),
        time: 1_767_225_600,
        message: "unselected\n".to_owned(),
        paths: Vec::new(),
        contributions: Vec::new(),
    }
}

#[tokio::test]
async fn a_trim_the_store_refuses_is_logged_and_keeps_the_commit() -> TestResult {
    let directory = committed_workspace("")?;
    let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
    let mut task = history_task(directory.path(), None)?;
    let mut filler = task.store.filler()?.ok_or("no other filler runs")?;
    // A store write waits for the file's write turn, which a blocking thread takes.
    tokio::task::spawn_blocking(move || filler.write_batch(&[unselected_commit()])).await??;
    execute_on_store(
        &task,
        "CREATE TRIGGER keep_commits BEFORE DELETE ON @commits \
         BEGIN SELECT RAISE(ABORT, 'the store refuses the trim'); END;",
    )?;

    let filler = task.fill(None, &CancellationToken::new()).await;

    assert!(filler.is_some());
    assert_eq!(
        held(&task)?,
        3,
        "both fixture commits beside the one the trim kept"
    );
    let records = records_at(&mut drain, "history.fill");
    assert_eq!(records.len(), 1, "{records:?}");
    assert!(
        records[0].1.contains("the store refuses the trim"),
        "{records:?}"
    );
    Ok(())
}

#[tokio::test]
async fn a_commit_whose_analysis_fails_ends_the_fill_and_is_logged() -> TestResult {
    let directory = committed_workspace("")?;
    let root = directory.path();
    // `main` moves to a commit whose tree names a folder the object store lacks.
    commit_missing_subtree(root, "refs/heads/main");
    let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
    let mut task = history_task(root, None)?;

    let filler = task.fill(None, &CancellationToken::new()).await;

    assert!(filler.is_some());
    assert_eq!(held(&task)?, 0);
    let records = records_at(&mut drain, "history.fill");
    assert_eq!(records.len(), 1, "{records:?}");
    assert!(records[0].1.contains("compare commit trees"), "{records:?}");
    Ok(())
}

#[tokio::test]
async fn a_panicking_analysis_ends_the_fill_and_is_logged() -> TestResult {
    let directory = committed_workspace("")?;
    let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
    let gate: AnalysisGate = Arc::new(|| panic!("the analysis thread panics"));
    let mut task = history_task(directory.path(), Some(gate))?;

    let filler = task.fill(None, &CancellationToken::new()).await;

    assert!(
        filler.is_some(),
        "the panic took no step that held the fill lock"
    );
    assert_eq!(held(&task)?, 0);
    let records = records_at(&mut drain, "history.fill");
    assert_eq!(records.len(), 1, "{records:?}");
    assert!(records[0].1.contains("panicked"), "{records:?}");
    Ok(())
}

#[test]
fn an_unversioned_release_tag_warns_once_while_all_releases_are_selected() -> TestResult {
    let directory = committed_workspace(
        "[providers.history]\nstrategy = \"selective\"\nreleases = [\"v*\"]\n",
    )?;
    let root = directory.path();
    git(root, &["tag", "v1.0.0", "HEAD~1"]);
    git(root, &["tag", "v2.0.0", "HEAD"]);
    git(root, &["tag", "vnext", "HEAD"]);
    let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;

    let mut task = history_task(root, None)?;
    let plan = task.analysis.plan(&HashMap::new())?;
    assert_eq!(plan.keep().len(), 2);
    task.record_releases(&plan);
    task.record_releases(&plan);
    drop(recorder);

    let records = records_at(&mut drain, "history.plan");
    let messages: Vec<&str> = records
        .iter()
        .map(|(message, _)| message.as_str())
        .collect();
    assert_eq!(
        messages,
        [
            "a release tag holds no version once the pattern's literal text is stripped, so \
             the history store leaves it out",
        ]
    );
    assert!(records[0].1.contains("vnext"), "{records:?}");
    Ok(())
}

#[test]
fn releases_past_the_bound_warn_once_for_each_count() -> TestResult {
    let directory = committed_workspace(
        "[providers.history]\nstrategy = \"selective\"\nreleases = [\"v*\"]\nmax_revisions = 1\n",
    )?;
    let root = directory.path();
    git(root, &["tag", "v1.0.0", "HEAD~1"]);
    git(root, &["tag", "v2.0.0", "HEAD"]);
    let mut task = history_task(root, None)?;
    let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;

    let plan = task.analysis.plan(&HashMap::new())?;
    task.record_releases(&plan);
    task.record_releases(&plan);
    fs::write(root.join("lib.rs"), "pub fn beacon() { let _third = 3; }\n")?;
    commit_all(root, "third beacon");
    git(root, &["tag", "v3.0.0", "HEAD"]);
    let plan = task.analysis.plan(&HashMap::new())?;
    task.record_releases(&plan);
    drop(recorder);

    let records = records_at(&mut drain, "history.plan");
    let counts = records
        .iter()
        .map(|(message, fields)| {
            assert!(message.contains("max_revisions"), "{message}");
            let fields: serde_json::Value = serde_json::from_str(fields)?;
            Ok(fields["releases"].to_string())
        })
        .collect::<TestResult<Vec<_>>>()?;
    assert_eq!(counts, [r#""1""#, r#""2""#], "{records:?}");
    Ok(())
}
