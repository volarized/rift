use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rift_error::errors;
use rift_history::fixture::{
    commit_all, commit_missing_subtree, git, hash_object, init, loose_object,
};
use rift_history_store::{CommitRecord, HistoryStore, STORE_FOLDER_NAME, StoreLocation};
use rift_protocol::configuration::HistoryConfiguration;
use rift_protocol::read::CommitAuthor;
use rift_server::FillProgress;
use tokio_util::sync::CancellationToken;

use super::{AnalysisGate, FillBounds, HistoryLane, HistoryTask, OpenedStore, store_revision};
use crate::collection_gate::{CollectionGate, READS_WAIT_MAX, ReadsWait};
use crate::http::IdleTracker;
use crate::validation::ConfigurationState;
use crate::validation::tests::{ANALYZER_A, ANALYZER_B};
use rift_tracing::LogDrain;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// How long a test waits for a background fill of a few fixture commits.
const FILL_WAIT_MAX: Duration = Duration::from_secs(30);

/// The poll interval a test re-reads the store at while it waits.
const FILL_POLL: Duration = Duration::from_millis(50);

fn local_workspace(
    root: &Path,
) -> TestResult<(
    Arc<crate::storage::WorkspaceIdentity>,
    &'static rift_protocol::identity::SymbolNamespace,
)> {
    Ok((
        Arc::new(crate::storage::WorkspaceIdentity::open(root)?),
        &rift_protocol::identity::SymbolNamespace::Local,
    ))
}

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
    let repository = rift_history::Repository::open(root)?;
    let location = StoreLocation::repository(repository.common_directory(), &revision);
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
    let opened =
        OpenedStore::open_with_owner(local_workspace(root)?, &configuration, &history, ANALYZER_A)(
        )
        .ok_or("a committed workspace opens its history store")?;
    Ok(HistoryTask {
        first_index: None,
        writer: Arc::new(super::StoreWriter::unserved().0),
        resume: None,
        store: Arc::new(opened.store),
        analysis: Arc::new(opened.analysis),
        progress: Arc::new(FillProgress::default()),
        bounds: FillBounds::from_configuration(&history),
        activity: Arc::new(IdleTracker::new()),
        builds: crate::blocking::WorkerLanes::isolated(2).gate,
        warned_tags: HashSet::new(),
        warned_past_bound: 0,
        retry: super::RetryPause::default(),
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
    let opened =
        OpenedStore::open_with_owner(local_workspace(root)?, &configuration, &history, ANALYZER_A)(
        );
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
fn the_declaration_limit_selects_the_stored_rows_and_history() -> TestResult {
    let directory = committed_workspace("[server.limits]\nmemory = '512mb'\n")?;
    let small = ConfigurationState::accept(directory.path());
    let setting = |bytes| {
        let mut state = small.clone();
        let config = state.accepted.as_mut().expect("settings");
        config.server.limits.memory = rift_protocol::configuration::ByteSize::from_bytes(bytes);
        state
    };
    let same = setting((512 << 20) + 1);
    let large = setting(1 << 30);
    let keys = |state: &ConfigurationState| {
        (
            crate::validation::derivation_revision(ANALYZER_A, state),
            store_revision(ANALYZER_A, state),
        )
    };
    let (rows, history) = keys(&small);
    assert_eq!(keys(&same), (rows.clone(), history.clone()));
    let (other_rows, other_history) = keys(&large);
    assert_ne!(rows, other_rows);
    assert_ne!(history, other_history);
    Ok(())
}

#[test]
fn startup_memory_bounds_the_history_parser() -> TestResult {
    let directory = committed_workspace("[server.limits]\nmemory = '512mb'\n")?;
    let root = directory.path();
    // Punctuation in a comment costs parser space even with just one declaration.
    let text = format!("//{}\nfunction beacon() {{}}\n", "!".repeat(4_160_000));
    fs::write(root.join("dense.js"), text)?;
    commit_all(root, "add a function");
    for (memory, expected) in [(512 << 20, 0), (1 << 30, 1)] {
        let mut state = ConfigurationState::accept(root);
        state
            .accepted
            .as_mut()
            .expect("settings")
            .server
            .limits
            .memory = rift_protocol::configuration::ByteSize::from_bytes(memory);
        let opened = OpenedStore::open_with_owner(
            local_workspace(root)?,
            &state,
            &state.history_configuration(),
            ANALYZER_A,
        )()
        .ok_or("history")?;
        let plan = opened.analysis.plan(&HashMap::new())?;
        let head = opened
            .analysis
            .analyze(&plan.pending()[0], &|| false)?
            .ok_or("head")?;
        let owners = head
            .record()
            .contributions
            .iter()
            .filter_map(|row| row.after.as_ref())
            .count();
        assert_eq!(owners, expected, "parser ceiling {memory}");
    }
    Ok(())
}

#[test]
fn background_and_served_history_apply_the_declaration_limit() -> TestResult {
    use crate::validation::tests::{declaration_configuration, declaration_workspace};

    let directory = declaration_workspace()?;
    let root = directory.path();
    for (count, expected) in [(1, 0), (2, 2)] {
        let configuration = declaration_configuration(root, count);
        let opened = OpenedStore::open_with_owner(
            local_workspace(root)?,
            &configuration,
            &configuration.history_configuration(),
            ANALYZER_A,
        )()
        .ok_or("history")?;
        let sync = (opened.open)(None)?;
        for analysis in [&opened.analysis, &sync] {
            let plan = analysis.plan(&HashMap::new())?;
            let head = analysis
                .analyze(&plan.pending()[0], &|| false)?
                .ok_or("not stopped")?;
            let owners = head
                .record()
                .contributions
                .iter()
                .filter_map(|row| row.after.as_ref())
                .count();
            assert_eq!(owners, expected, "limit {count}");
        }
    }
    Ok(())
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
        local_workspace(root)?,
        &configuration,
        &configuration.history_configuration(),
        ANALYZER_A,
    );
    let opened = tokio::task::spawn_blocking(opened)
        .await?
        .ok_or("a committed workspace opens its history store")?;
    let work = super::PassWork {
        memory: Arc::clone(&task.builds.memory),
        pool: task.builds.pool().ok_or("history worker pool")?,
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
        local_workspace(root)?,
        &configuration,
        &configuration.history_configuration(),
        ANALYZER_A,
    );
    let opened = tokio::task::spawn_blocking(opened)
        .await?
        .ok_or("a committed workspace opens its history store")?;
    let work = super::PassWork {
        memory: Arc::clone(&task.builds.memory),
        pool: task.builds.pool().ok_or("history worker pool")?,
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
async fn a_narrower_linked_fill_preserves_the_older_release_and_its_comparison() -> TestResult {
    let settings = |limit: u64| {
        format!(
            "[providers.history]\nstrategy = 'selective'\nreleases = ['v*']\nmax_revisions = {limit}\n"
        )
    };
    let directory = committed_workspace(&settings(2))?;
    let root = directory.path();
    git(root, &["tag", "v1.0.0", "HEAD~1"]);
    git(root, &["tag", "v2.0.0", "HEAD"]);
    let head = head_of(root)?;
    let parent = tempfile::tempdir()?;
    let linked = parent.path().join("linked");
    git(
        root,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            linked.to_str().ok_or("linked path")?,
        ],
    );
    crate::server::hermetic_workspace(&linked, &settings(1))?;

    let mut wide = history_task(root, None)?;
    let mut narrow = history_task(&linked, None)?;
    let stop = CancellationToken::new();
    tokio::time::timeout(FILL_WAIT_MAX, wide.fill(None, &stop)).await?;
    assert_eq!(held(&wide)?, 2);
    tokio::time::timeout(FILL_WAIT_MAX, narrow.fill(None, &stop)).await?;

    let reads = wide.store.reader().connect()?;
    let newest = reads.commit(&head)?.ok_or("newest release")?;
    let base = newest.base.ok_or("the wider comparison still has a base")?;
    assert!(reads.commit(&base)?.is_some());
    assert_eq!(held(&narrow)?, 1);
    let newest = narrow
        .store
        .reader()
        .connect()?
        .commit(&head)?
        .ok_or("only release")?;
    assert!(newest.boundary && newest.base.is_none());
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

/// How long a test watches a fill that must not go on.
const PAUSE_WATCH: Duration = Duration::from_millis(300);

/// A gate that counts the commits whose analysis starts.
fn counting_gate() -> (Arc<std::sync::atomic::AtomicUsize>, AnalysisGate) {
    let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&started);
    let gate: AnalysisGate = Arc::new(move || {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    });
    (started, gate)
}

/// A gate that registers a rebuild with `builds` as the analysis of commit `nth` starts,
/// and where that rebuild is held until the test takes it.
fn rebuilding_gate(
    builds: &CollectionGate,
    nth: usize,
) -> (
    Arc<std::sync::Mutex<Option<crate::collection_gate::UrgentWork>>>,
    AnalysisGate,
) {
    let rebuild = Arc::new(std::sync::Mutex::new(None));
    let (held, builds) = (Arc::clone(&rebuild), builds.clone());
    let started = std::sync::atomic::AtomicUsize::new(0);
    let gate: AnalysisGate = Arc::new(move || {
        if started.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1 == nth {
            *held.lock().expect("rebuild") = Some(builds.rebuilding());
        }
    });
    (rebuild, gate)
}

/// A history comparison must reserve its rows, but never pause behind itself.
#[tokio::test]
async fn comparison_memory_counts_history_and_releases_it_after_the_turn() -> TestResult {
    let directory = committed_workspace("")?;
    let (starts, gate) = counting_gate();
    let mut task = history_task(directory.path(), Some(gate))?;
    let budget = Arc::new(crate::memory::MemoryBudget::new(1).with_usage(|| 0));
    task.builds.memory = Arc::clone(&budget);
    task.fill(None, &CancellationToken::new()).await;
    assert_eq!(held(&task)?, 2);
    assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(budget.peak_reservations(), 1);
    assert!(budget.syntax(1).is_some());
    Ok(())
}

#[tokio::test]
async fn comparison_budget_served_sync_returns_the_turn_before_waiting() -> TestResult {
    let directory = committed_workspace("")?;
    let root = directory.path();
    let task = history_task(root, None)?;
    let configuration = ConfigurationState::accept(root);
    let opened = OpenedStore::open_with_owner(
        local_workspace(root)?,
        &configuration,
        &configuration.history_configuration(),
        ANALYZER_A,
    )()
    .ok_or("history store")?;
    let memory = Arc::new(crate::memory::MemoryBudget::new(100).with_usage(|| 0));
    let client = memory.admit(70, false).await?;
    let work = super::PassWork {
        pool: task.builds.pool().ok_or("pool")?,
        memory: Arc::clone(&memory),
        store: Arc::clone(&task.store),
        open: opened.open,
        stop: CancellationToken::new(),
    };
    let (answer, answered) = tokio::sync::oneshot::channel();
    let pass = super::HistoryPass {
        revisions: None,
        full: true,
        answer,
    };
    let mut running = std::pin::pin!(super::run_pass(None, &work, pass));
    tokio::select! {
        biased;
        () = memory.released_reservation() => {}
        _ = &mut running => return Err("sync finished beside a conflicting client".into()),
    }
    let turn = rift_server::AnalysisTurn::acquire().await.ok_or("turn")?;
    assert_eq!(held(&task)?, 0);
    drop(turn);
    drop(client);
    assert!(running.await.is_some());
    assert_eq!(answered.await??, 2);
    Ok(())
}

/// A charge can fail after analysis starts, while the client alone still fits.
#[tokio::test]
async fn comparison_budget_returns_the_worker_and_retries_the_pending_commit() -> TestResult {
    let directory = committed_workspace("")?;
    let (starts, gate) = counting_gate();
    let mut task = history_task(directory.path(), Some(gate))?;
    task.builds = crate::blocking::WorkerLanes::isolated(1).gate;
    task.bounds.reads_wait = Duration::ZERO;
    let budget = Arc::new(crate::memory::MemoryBudget::new(100).with_usage(|| 0));
    task.builds.memory = Arc::clone(&budget);
    let client = budget.admit(70, false).await?;
    let stop = CancellationToken::new();
    let filler = task.fill(None, &stop).await;
    assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(task.store.reader().connect()?.held()?.is_empty());
    assert!(task.resume.is_some());
    assert!(budget.syntax(30).is_some());
    drop(client);
    task.fill(filler, &stop).await;
    let commits = task.store.reader().connect()?.held()?;
    assert_eq!(commits.len(), 2);
    assert!(commits.values().all(|commit| commit.failure.is_none()));
    Ok(())
}

#[tokio::test]
async fn memory_pressure_hands_back_the_fill_until_the_request_ends() -> TestResult {
    let directory = committed_workspace("")?;
    let (started, gate) = counting_gate();
    let mut task = history_task(directory.path(), Some(gate))?;
    task.builds.memory = Arc::new(crate::memory::MemoryBudget::new(100).with_usage(|| 0));
    let held_memory = task.builds.memory.admit(100, false).await?;
    let request = task.builds.memory.admit(1, false).await?;
    let cancellation = CancellationToken::new();
    let filler = task.fill(None, &cancellation).await;
    assert_eq!(started.load(std::sync::atomic::Ordering::SeqCst), 0);
    drop(request);
    drop(held_memory);
    task.fill(filler, &cancellation).await;
    assert_eq!(held(&task)?, 2);
    Ok(())
}

#[tokio::test]
async fn history_under_memory_pressure_writes_one_commit_before_starting_the_next() -> TestResult {
    let directory = committed_workspace("[server.limits]\nmemory = \"3gb\"\n")?;
    let root = directory.path();
    let mut task = history_task(root, None)?;
    let (validation, published) = crate::validation::tests::installed_publication(root)?;
    let limit = published
        .configuration
        .server_configuration()
        .limits
        .memory
        .bytes();
    assert_eq!(limit, 3 << 30);
    let budget = Arc::new(crate::memory::MemoryBudget::new(limit).with_usage(|| (3 << 30) + 1));
    task.builds.memory = Arc::clone(&budget);
    budget.workspace(&validation);
    let capture = Arc::new(rift_index::LastCapture::default());
    *published.prepared_read_capture.lock().expect("capture") =
        Some((published.epoch, Arc::clone(&capture)));

    let starts = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = Arc::clone(&starts);
    let progress = Arc::clone(&task.progress);
    task.gate = Some(Arc::new(move || {
        let written = progress.counts().expect("planned").analyzed();
        seen.lock().expect("starts").push(written);
    }));
    let cancellation = CancellationToken::new();
    let request = budget.admit(1, false).await?;
    let filler = task.fill(None, &cancellation).await;
    assert!(starts.lock().expect("starts").is_empty());
    drop(request);
    let _filler = task.fill(filler, &cancellation).await;

    assert_eq!(*starts.lock().expect("starts"), [0, 1]);
    assert_eq!(
        Arc::strong_count(&capture),
        1,
        "released the startup capture"
    );
    assert!(budget.under_pressure());
    assert_eq!(budget.limit(), limit);
    let reads = task.store.reader().connect()?;
    let head = reads.commit(&head_of(root)?)?.ok_or("missing HEAD")?;
    let parent = reads
        .commit(&head.base.ok_or("no parent")?)?
        .ok_or("missing parent")?;
    assert_eq!(parent.summary(), Some("introduce beacon"));
    assert_eq!(head.message.trim(), "grow beacon");
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn history_under_memory_pressure_returns_the_worker_to_an_incoming_parser() -> TestResult {
    let directory = committed_workspace("")?;
    let mut task = history_task(directory.path(), None)?;
    let budget = Arc::new(crate::memory::MemoryBudget::new(100).with_usage(|| 101));
    task.builds.memory = Arc::clone(&budget);
    // Keep a series of reads at the gate even between worker reservations.
    let _reads = task.builds.reading();
    task.bounds.reads_wait = Duration::from_millis(10);
    let parser = Arc::new(std::sync::Mutex::new(None));
    let held_parser = Arc::clone(&parser);
    task.gate = Some(Arc::new(move || {
        *held_parser.lock().expect("parser") = budget.syntax_alone();
    }));
    let cancellation = CancellationToken::new();
    let filler = task.fill(None, &cancellation).await;
    assert_eq!(held(&task)?, 0);
    task.gate = None;
    drop(
        parser
            .lock()
            .expect("parser")
            .take()
            .ok_or("parser did not start")?,
    );
    let resumed = tokio::time::Instant::now();
    let _filler = task.fill(filler, &cancellation).await;
    assert_eq!(
        tokio::time::Instant::now(),
        resumed,
        "already waited for reads"
    );
    assert_eq!(held(&task)?, 2);
    Ok(())
}

#[tokio::test]
async fn resuming_the_same_pending_plan_only_wakes_search_on_progress() -> TestResult {
    let directory = committed_workspace("")?;
    let mut task = history_task(directory.path(), None)?;
    task.builds.memory = Arc::new(crate::memory::MemoryBudget::new(100).with_usage(|| 101));
    let search = task.writer.await_read();
    let progress = Arc::clone(&task.progress);
    let mut first = std::pin::pin!(progress.changed());
    let request = task.builds.memory.admit(1, false).await?;
    let stop = CancellationToken::new();
    let filler = task.fill(None, &stop).await;
    assert!(first.as_mut().enable());
    drop(request);

    let mut changed = std::pin::pin!(progress.changed());
    let probe = task.builds.memory.admit(1, false).await?;
    let filler = task.fill(filler, &stop).await;
    assert!(!changed.as_mut().enable(), "no commit has been written");
    drop(probe);
    task.fill(filler, &stop).await;
    assert!(changed.as_mut().enable());
    assert_eq!(held(&task)?, 2);
    drop(search);
    Ok(())
}

#[tokio::test]
async fn a_started_commit_finishes_when_the_read_wait_is_spent() -> TestResult {
    use std::sync::atomic::{AtomicUsize, Ordering};

    // The reservation fits at admission and as the worker starts. The next
    // check finds the server over budget with the same read still running.
    static SAMPLES: AtomicUsize = AtomicUsize::new(0);
    let directory = committed_workspace("")?;
    let mut task = history_task(directory.path(), None)?;
    task.builds = crate::blocking::WorkerLanes::isolated(1).gate;
    task.builds.memory = Arc::new(crate::memory::MemoryBudget::new(100).with_usage(|| {
        if SAMPLES.fetch_add(1, Ordering::SeqCst) < 2 {
            0
        } else {
            101
        }
    }));
    let memory = task.builds.memory.admit(1, false).await?;
    let _read = task.builds.reading();
    let pause = super::BuildPause {
        blocked: Arc::default(),
        builds: task.builds.clone(),
        reads: ReadsWait::new(Duration::ZERO),
        writer: Arc::clone(&task.writer),
        cancellation: CancellationToken::new(),
    };
    let plan = task.analysis.plan(&HashMap::new())?;
    let result = task
        .analyze(&plan.pending()[0], (&pause, task.bounds.build_pause))
        .await;
    assert!(matches!(result, super::TriedCommit::Paused));
    assert!(
        pause.blocked.get().is_some(),
        "only the charge can pause this commit"
    );
    assert!(task.builds.memory.blocks_history());
    drop(memory);
    // The read is still active, but the client has returned its memory.
    let resumed = super::BuildPause {
        blocked: Arc::default(),
        ..pause
    };
    let result = task
        .analyze(&plan.pending()[0], (&resumed, task.bounds.build_pause))
        .await;
    assert!(matches!(result, super::TriedCommit::Analyzed(_)));
    let _next = task.builds.memory.admit(1, false).await?;
    assert!(
        task.builds.memory.blocks_history(),
        "the next commit must wait"
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn resuming_the_same_commit_keeps_its_spent_rebuild_pause() -> TestResult {
    let directory = committed_workspace("")?;
    let mut task = history_task(directory.path(), None)?;
    let budget = Arc::new(crate::memory::MemoryBudget::new(100).with_usage(|| 101));
    task.builds.memory = Arc::clone(&budget);
    let rebuild = Arc::new(std::sync::Mutex::new(Some(task.builds.rebuilding())));
    let parser = Arc::new(std::sync::Mutex::new(None));
    let held_parser = Arc::clone(&parser);
    task.gate = Some(Arc::new(move || {
        *held_parser.lock().expect("parser") = budget.syntax_alone();
    }));
    let stop = CancellationToken::new();
    let filler = task.fill(None, &stop).await;
    assert_eq!(held(&task)?, 0);
    drop(
        parser
            .lock()
            .expect("parser")
            .take()
            .ok_or("missing parser")?,
    );
    task.gate = Some(Arc::new(move || {
        drop(rebuild.lock().expect("rebuild").take());
    }));
    let resumed = tokio::time::Instant::now();
    task.fill(filler, &stop).await;
    assert_eq!(
        tokio::time::Instant::now(),
        resumed,
        "already waited for this rebuild"
    );
    assert_eq!(held(&task)?, 2);
    Ok(())
}

#[tokio::test]
async fn handing_back_the_writer_keeps_an_untried_retry() -> TestResult {
    let (directory, side, object) = side_workspace("", true)?;
    let away = directory.path().join(".git/side-object");
    fs::rename(&object, &away)?;
    let mut task = history_task(directory.path(), None)?;
    let stop = CancellationToken::new();
    let filler = task.fill(None, &stop).await;
    assert!(
        task.store.reader().connect()?.held()?[&side]
            .failure
            .is_some()
    );
    fs::rename(&away, &object)?;
    task.builds.memory = Arc::new(crate::memory::MemoryBudget::new(100).with_usage(|| 101));
    let request = task.builds.memory.admit(1, false).await?;
    let filler = task.fill(filler, &stop).await;
    drop(request);
    task.fill(filler, &stop).await;
    assert!(
        task.store.reader().connect()?.held()?[&side]
            .failure
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn a_rebuild_that_runs_or_waits_starts_no_batch() -> TestResult {
    let directory = committed_workspace("")?;
    let (started, gate) = counting_gate();
    let mut task = history_task(directory.path(), Some(gate))?;
    task.bounds.build_pause = 2 * FILL_WAIT_MAX;
    let rebuild = task.builds.rebuilding();
    let cancellation = CancellationToken::new();
    {
        let mut fill = std::pin::pin!(task.fill(None, &cancellation));
        tokio::select! {
            _ = &mut fill => return Err("the fill must wait for the rebuild".into()),
            () = tokio::time::sleep(PAUSE_WATCH) => {}
        }
        assert_eq!(started.load(std::sync::atomic::Ordering::SeqCst), 0);
        drop(rebuild);
        tokio::time::timeout(FILL_WAIT_MAX, fill).await?;
    }
    assert_eq!(held(&task)?, 2, "the fill went on once the rebuild ended");
    Ok(())
}

#[tokio::test]
async fn a_running_read_starts_no_batch() -> TestResult {
    let directory = committed_workspace("")?;
    let (started, gate) = counting_gate();
    let mut task = history_task(directory.path(), Some(gate))?;
    task.bounds.reads_wait = 2 * FILL_WAIT_MAX;
    let read = task.builds.reading();
    let cancellation = CancellationToken::new();
    {
        let mut fill = std::pin::pin!(task.fill(None, &cancellation));
        tokio::select! {
            _ = &mut fill => return Err("the fill must wait for the read".into()),
            () = tokio::time::sleep(PAUSE_WATCH) => {}
        }
        assert_eq!(started.load(std::sync::atomic::Ordering::SeqCst), 0);
        drop(read);
        tokio::time::timeout(FILL_WAIT_MAX, fill).await?;
    }
    assert_eq!(held(&task)?, 2, "the fill went on once the read ended");
    Ok(())
}

/// One read that never ends stands for reads that follow each other without a gap.
#[tokio::test]
async fn the_fill_finishes_during_an_endless_series_of_reads() -> TestResult {
    let directory = committed_workspace("")?;
    let mut task = history_task(directory.path(), None)?;
    assert_eq!(task.bounds.reads_wait, Duration::from_secs(30));
    task.bounds.reads_wait = Duration::from_millis(100);
    let _read = task.builds.reading();

    let cancellation = CancellationToken::new();
    let started = std::time::Instant::now();
    tokio::time::timeout(FILL_WAIT_MAX, task.fill(None, &cancellation)).await?;

    assert_eq!(held(&task)?, 2);
    assert!(
        started.elapsed() >= task.bounds.reads_wait,
        "the fill gives way first"
    );
    Ok(())
}

/// An edit holds the fill under reads too, and until the reads that follow it ended.
#[tokio::test(start_paused = true)]
async fn an_edit_holds_the_fill_until_the_reads_after_it_ended() -> TestResult {
    let builds = CollectionGate::new(None);
    let pause = super::BuildPause {
        blocked: Arc::default(),
        builds: builds.clone(),
        reads: ReadsWait::new(READS_WAIT_MAX),
        writer: Arc::new(super::StoreWriter::unserved().0),
        cancellation: CancellationToken::new(),
    };
    let comparison = builds.comparing();
    let rebuild = builds.rebuilding();
    let mut wait = std::pin::pin!(pause.give_way(2 * FILL_WAIT_MAX));
    let held = tokio::time::timeout(PAUSE_WATCH, &mut wait).await;
    assert!(held.is_err(), "the fill must wait for the rebuild");
    drop(rebuild);
    let held = tokio::time::timeout(PAUSE_WATCH, &mut wait).await;
    assert!(held.is_err(), "the fill must wait for the read after it");
    drop(comparison);
    tokio::time::timeout(FILL_WAIT_MAX, wait).await?;
    Ok(())
}

#[tokio::test]
async fn an_edit_publishes_while_history_waits_on_the_same_worker() -> TestResult {
    use std::sync::atomic::{AtomicBool, Ordering};

    use crate::validation::{self, RebuildOutcome, RebuildRequest};

    let directory = committed_workspace("")?;
    let root = directory.path();
    let (mut context, _invalidations) = validation::tests::initial_preparation_context(root)?;
    validation::prepare_initial_workspace(&context).await?;
    context.lanes = crate::blocking::WorkerLanes::isolated(1);
    let mut task = history_task(root, None)?;
    task.builds = context.lanes.gate.clone();
    let (rebuilding, gate) = rebuilding_gate(&task.builds, 1);
    task.gate = Some(gate);

    fs::write(root.join("lib.rs"), "pub fn edited() {}\n")?;
    context
        .validation
        .observe_paths([rift_core::ProjectPath::new("lib.rs")?])?;
    let ready = Arc::new(tokio::sync::Notify::new());
    let started = Arc::clone(&ready);
    let resumed = Arc::new(AtomicBool::new(false));
    let capturing = Arc::clone(&resumed);
    let capture = move |root: &Path, limits, request: &RebuildRequest| {
        // A worker waiting for another branch of its capture can take the
        // queued analysis. Only this worker can take it here.
        if !capturing.load(Ordering::Acquire) {
            started.notify_one();
            while rayon::yield_now() == Some(rayon::Yield::Idle) {
                std::thread::yield_now();
            }
            capturing.store(true, Ordering::Release);
        }
        validation::build_workspace_candidate(root, limits, request)
    };
    let pool = task
        .builds
        .pool()
        .ok_or("the edit and history share a pool")?;
    let mut edit = std::pin::pin!(validation::rebuild_workspace(
        &context,
        context.validation.take_pending(),
        capture,
    ));
    tokio::select! {
        _ = &mut edit => return Err("the edit must enter the capture".into()),
        () = ready.notified() => {}
    }

    // Register the rebuild as the analysis starts, after the fill's check
    // between batches. Keep it registered until publication.
    {
        let cancellation = CancellationToken::new();
        let mut fill = std::pin::pin!(task.fill(None, &cancellation));
        tokio::select! {
            _ = &mut fill => return Err("history finished before the edit".into()),
            outcome = async {
                while !context.lanes.gate.waiting_for_calm() {
                    tokio::task::yield_now().await;
                }
                // The next job can run even inside a stalled analysis. Check
                // that the worker returned to the edit before taking that job.
                let returned = crate::blocking::on_build(&pool, move || {
                    resumed.load(Ordering::Acquire)
                })
                .await
                .expect("worker answered");
                assert!(returned, "history kept the edit on its own stack");
                edit.await
            } => assert_eq!(outcome?, RebuildOutcome::Published),
        }
        assert!(
            context.lanes.gate.waiting_for_calm(),
            "the edit must publish during the pause"
        );
        let published = context.published.read().await.snapshot().0;
        assert!(
            !published
                .reads
                .workspace_index()
                .symbols("edited")?
                .is_empty()
        );
        drop(rebuilding.lock().expect("rebuild").take());
        fill.await;
    }
    let commits = task.store.reader().connect()?.held()?;
    assert_eq!(commits.len(), 2);
    assert!(commits.values().all(|commit| commit.failure.is_none()));
    Ok(())
}

#[tokio::test]
async fn a_running_batch_gives_way_to_a_rebuild_before_its_next_file() -> TestResult {
    let directory = committed_workspace("")?;
    let mut task = history_task(directory.path(), None)?;
    task.bounds.build_pause = 2 * FILL_WAIT_MAX;
    let (rebuild, gate) = rebuilding_gate(&task.builds, 1);
    task.gate = Some(gate);
    let cancellation = CancellationToken::new();
    {
        let mut fill = std::pin::pin!(task.fill(None, &cancellation));
        tokio::select! {
            _ = &mut fill => return Err("the batch must pause for the rebuild".into()),
            () = async {
                while rebuild.lock().expect("rebuild").is_none() {
                    tokio::time::sleep(FILL_POLL).await;
                }
                tokio::time::sleep(PAUSE_WATCH).await;
            } => {}
        }
        drop(rebuild.lock().expect("rebuild").take());
        tokio::time::timeout(FILL_WAIT_MAX, fill).await?;
    }
    assert_eq!(held(&task)?, 2);
    Ok(())
}

#[tokio::test]
async fn a_read_that_waits_for_the_history_ends_the_pause() -> TestResult {
    let directory = committed_workspace("")?;
    let mut task = history_task(directory.path(), None)?;
    task.bounds.build_pause = 2 * FILL_WAIT_MAX;
    let _rebuild = task.builds.rebuilding();
    let writer = Arc::clone(&task.writer);
    let cancellation = CancellationToken::new();
    {
        let mut fill = std::pin::pin!(task.fill(None, &cancellation));
        tokio::select! {
            _ = &mut fill => return Err("the fill must wait for the rebuild".into()),
            () = tokio::time::sleep(PAUSE_WATCH) => {}
        }
        let _awaited = writer.await_history();
        tokio::time::timeout(FILL_WAIT_MAX, fill).await?;
    }
    assert_eq!(held(&task)?, 2, "the rebuild still runs");
    Ok(())
}

/// The read is a request itself, so the server is not idle while it waits.
#[tokio::test]
async fn a_read_that_waits_for_the_history_takes_no_idle_wait() -> TestResult {
    let directory = committed_workspace("")?;
    let mut task = history_task(directory.path(), None)?;
    task.bounds.idle_wait = 2 * FILL_WAIT_MAX;
    let activity = Arc::clone(&task.activity);
    let _request = activity.begin();
    let _read = task.writer.await_read();

    tokio::time::timeout(FILL_WAIT_MAX, task.fill(None, &CancellationToken::new())).await?;

    assert_eq!(held(&task)?, 2);
    Ok(())
}

/// Without a read that waits for the history the fill waits for an idle server, also while a
/// sync waits.
#[tokio::test]
async fn a_read_that_arrives_ends_the_idle_wait() -> TestResult {
    let directory = committed_workspace("")?;
    let (started, gate) = counting_gate();
    let mut task = history_task(directory.path(), Some(gate))?;
    task.bounds.idle_wait = 2 * FILL_WAIT_MAX;
    let (activity, writer) = (Arc::clone(&task.activity), Arc::clone(&task.writer));
    let _request = activity.begin();
    let _sync = writer.await_history();
    let cancellation = CancellationToken::new();
    {
        let mut fill = std::pin::pin!(task.fill(None, &cancellation));
        tokio::select! {
            _ = &mut fill => return Err("the fill must wait for an idle server".into()),
            () = tokio::time::sleep(PAUSE_WATCH) => {}
        }
        assert_eq!(started.load(std::sync::atomic::Ordering::SeqCst), 0);
        let _read = writer.await_read();
        tokio::time::timeout(FILL_WAIT_MAX, fill).await?;
    }
    assert_eq!(held(&task)?, 2);
    Ok(())
}

/// A read waiting for history ends a pause for an edit.
#[tokio::test]
async fn a_read_that_arrives_ends_the_pause_for_an_edit() -> TestResult {
    let directory = committed_workspace("")?;
    let mut task = history_task(directory.path(), None)?;
    let (rebuild, gate) = rebuilding_gate(&task.builds, 1);
    task.gate = Some(gate);
    let writer = Arc::clone(&task.writer);
    let cancellation = CancellationToken::new();
    {
        let mut fill = std::pin::pin!(task.fill(None, &cancellation));
        tokio::select! {
            _ = &mut fill => return Err("the fill must pause after the first commit".into()),
            () = async {
                while rebuild.lock().expect("rebuild").is_none() {
                    tokio::time::sleep(FILL_POLL).await;
                }
                tokio::time::sleep(PAUSE_WATCH).await;
            } => {}
        }
        assert!(rebuild.lock().expect("rebuild").is_some());
        let _read = writer.await_read();
        tokio::time::timeout(FILL_WAIT_MAX, fill).await?;
    }
    assert_eq!(held(&task)?, 2);
    Ok(())
}

/// One rebuild that never ends stands for edits that follow each other without a gap.
#[tokio::test]
async fn the_fill_finishes_during_an_endless_series_of_edits() -> TestResult {
    let directory = committed_workspace("")?;
    let mut task = history_task(directory.path(), None)?;
    assert_eq!(task.bounds.build_pause, Duration::from_secs(10));
    task.bounds.build_pause = Duration::from_millis(100);
    let _rebuild = task.builds.rebuilding();

    let cancellation = CancellationToken::new();
    let started = std::time::Instant::now();
    tokio::time::timeout(FILL_WAIT_MAX, task.fill(None, &cancellation)).await?;

    assert_eq!(held(&task)?, 2);
    assert!(
        started.elapsed() >= 2 * task.bounds.build_pause,
        "each commit gives way first"
    );
    Ok(())
}

#[tokio::test]
async fn a_stop_during_a_pause_keeps_the_commits_analyzed_before_it() -> TestResult {
    let directory = committed_workspace("")?;
    let root = directory.path();
    fs::write(
        root.join("lib.rs"),
        "pub fn beacon() { let _third = 3; }
",
    )?;
    commit_all(root, "third beacon");
    let mut task = history_task(root, None)?;
    task.bounds.build_pause = 2 * FILL_WAIT_MAX;
    let (rebuild, gate) = rebuilding_gate(&task.builds, 2);
    task.gate = Some(gate);
    let stopped = CancellationToken::new();
    let filler = {
        let mut fill = std::pin::pin!(task.fill(None, &stopped));
        tokio::select! {
            _ = &mut fill => return Err("the batch must pause for the rebuild".into()),
            () = async {
                while rebuild.lock().expect("rebuild").is_none() {
                    tokio::time::sleep(FILL_POLL).await;
                }
            } => {}
        }
        stopped.cancel();
        tokio::time::timeout(FILL_WAIT_MAX, fill).await?
    };
    assert_eq!(held(&task)?, 1, "the commit analyzed before the pause");

    drop(rebuild.lock().expect("rebuild").take());
    task.fill(filler, &CancellationToken::new()).await;
    assert_eq!(held(&task)?, 3, "the next fill analyzes the rest");
    Ok(())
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
        local_workspace(&root)?,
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
    let activity = Arc::clone(&task.activity);
    let _busy = activity.begin();
    let filler = task.store.filler()?.ok_or("no other filler runs")?;
    let plan = task.analysis.plan(&filler.held()?)?;
    let cancellation = CancellationToken::new();

    // The fill is polled into its wait before the second branch's second poll cancels.
    let (filler, ()) = tokio::join!(
        task.fill_planned(filler, &plan, &cancellation, None),
        async {
            tokio::task::yield_now().await;
            cancellation.cancel();
        }
    );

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

/// The fields of each record `drain` holds at the end of a fill.
fn fill_ends(drain: &mut LogDrain) -> TestResult<Vec<serde_json::Value>> {
    drain
        .queued_records()
        .into_iter()
        .filter(|record| record.message().starts_with("history fill finished"))
        .map(|record| Ok(serde_json::from_str(record.fields())?))
        .collect()
}

/// [`committed_workspace`] with two commits more: `side.rs` added and `beacon` grown again,
/// in the order `side_last` says. Answers the commit that adds `side.rs` and the file Git
/// keeps the bytes of `side.rs` in.
fn side_workspace(
    rift_toml: &str,
    side_last: bool,
) -> TestResult<(tempfile::TempDir, String, std::path::PathBuf)> {
    let directory = committed_workspace(rift_toml)?;
    let root = directory.path();
    let mut side = String::new();
    for adds_side in [!side_last, side_last] {
        if adds_side {
            fs::write(root.join("side.rs"), "pub fn side() {}\n")?;
            commit_all(root, "add side");
            side = head_of(root)?;
        } else {
            fs::write(root.join("lib.rs"), "pub fn beacon() { let _third = 3; }\n")?;
            commit_all(root, "third beacon");
        }
    }
    let object = loose_object(root, &hash_object(root, "side.rs"));
    Ok((directory, side, object))
}

/// A commit whose object Git lacks holds up no other commit, at either end of a batch: it is
/// logged once, found by its message, not tried again while the packs stay as they are, and
/// analyzed once a pack arrives with the object.
#[tokio::test]
async fn a_commit_with_a_missing_object_is_tried_again_and_holds_up_no_other() -> TestResult {
    for (side_last, batch_commits) in [(true, 25), (false, 25), (true, 1), (false, 1)] {
        let toml = format!("[providers.history]\nbatch_commits = {batch_commits}\n");
        let (directory, side, object) = side_workspace(&toml, side_last)?;
        let away = directory.path().join(".git/side-object");
        fs::rename(&object, &away)?;
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let (analyses, gate) = counting_gate();
        let analyses = || analyses.load(std::sync::atomic::Ordering::SeqCst);
        let mut task = history_task(directory.path(), Some(gate))?;

        let filler = task.fill(None, &CancellationToken::new()).await;

        let reads = task.store.reader().connect()?;
        let stored = reads.held()?;
        assert_eq!(stored.len(), 4);
        for (id, commit) in &stored {
            assert_eq!(commit.failure.is_some(), *id == side, "{commit:?}");
        }
        let failure = stored[&side].failure.clone().ok_or("side.rs is missing")?;
        assert!(!failure.lasting, "{failure:?}");
        let counts = task.progress.counts().ok_or("the fill planned")?;
        assert_eq!((counts.analyzed(), counts.total()), (4, 4));
        let row = reads.commit(&side)?.ok_or("Git answers the commit")?;
        assert!(!row.complete);
        assert_eq!(reads.changed_paths(&row)?, ["side.rs"]);

        let filler = task.fill(filler, &CancellationToken::new()).await;
        assert_eq!(analyses(), 5, "the next fill tries the failed commit again");
        let filler = task.fill(filler, &CancellationToken::new()).await;
        assert_eq!(analyses(), 5, "and then waits for the pause or a pack");

        let queued = drain.queued_records();
        let failures: Vec<_> = queued
            .iter()
            .filter(|record| record.operation() == "history.analyze" && record.level() == "warn")
            .collect();
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert!(failures[0].fields().contains(&side), "{failures:?}");
        let ends: Vec<_> = queued
            .iter()
            .filter(|record| record.message().starts_with("history fill finished"))
            .collect();
        assert_eq!(ends.len(), 1, "a fill that only tried again ends silently");
        let end: serde_json::Value = serde_json::from_str(ends[0].fields())?;
        assert_eq!(end["written"], "3", "{end}");
        assert_eq!(end["unanalyzed"], "1", "{end}");
        assert_eq!(end["outcome"], "partial", "{end}");

        fs::rename(&away, &object)?;
        // Stands for the pack a fetch writes.
        fs::write(directory.path().join(".git/objects/pack/fetched"), "")?;
        task.fill(filler, &CancellationToken::new()).await;

        assert_eq!(analyses(), 6);
        assert_eq!(reads.unanalyzed(&side)?, None);
        assert!(reads.commit(&side)?.ok_or("side is held")?.complete);
        let healed = fill_ends(&mut drain)?;
        assert_eq!(healed.len(), 1);
        assert_eq!(healed[0]["written"], "1", "{healed:?}");
        assert_eq!(healed[0]["outcome"], "ok", "{healed:?}");
    }
    Ok(())
}

/// The rounds over failed commits come ever further apart, up to an hour, and a changed pack
/// folder starts them again.
#[test]
fn failed_commits_are_tried_again_after_a_growing_pause_or_a_changed_pack() {
    let start = std::time::Instant::now();
    let minutes = |count: u64| start + Duration::from_mins(count);
    let packs = Some(std::time::SystemTime::UNIX_EPOCH);
    let mut retry = super::RetryPause::default();

    let rounds: Vec<u64> = (0..300)
        .filter(|minute| retry.due(minutes(*minute), packs))
        .collect();
    assert_eq!(rounds, [0, 1, 3, 7, 15, 31, 63, 123, 183, 243]);

    let fetched = packs.map(|packs| packs + Duration::from_secs(1));
    assert!(retry.due(minutes(300), fetched), "a pack arrived");
    assert!(!retry.due(minutes(300), fetched));
    assert!(retry.due(minutes(301), fetched), "the pause starts again");
}

/// A commit past a configured limit is recorded with the reason and never analyzed again.
#[tokio::test]
async fn a_commit_past_a_limit_is_recorded_and_not_tried_again() -> TestResult {
    let directory = committed_workspace("[source]\ndirectory_depth = 1\n")?;
    let root = directory.path();
    fs::create_dir_all(root.join("one/two"))?;
    fs::write(root.join("one/two/deep.rs"), "pub fn deep() {}\n")?;
    commit_all(root, "add a deep file");
    let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
    let (analyses, gate) = counting_gate();
    let mut task = history_task(root, Some(gate))?;

    let filler = task.fill(None, &CancellationToken::new()).await;
    task.fill(filler, &CancellationToken::new()).await;

    assert_eq!(analyses.load(std::sync::atomic::Ordering::SeqCst), 3);
    let stored = task.store.reader().connect()?.held()?;
    assert_eq!(stored.len(), 3);
    let failure = stored[&head_of(root)?]
        .failure
        .clone()
        .ok_or("the folder is too deep")?;
    assert!(failure.lasting, "{failure:?}");
    assert!(failure.reason.contains("directory depth"), "{failure:?}");
    assert_eq!(records_at(&mut drain, "history.analyze").len(), 1);
    Ok(())
}

/// A commit whose tree Git cannot read is recorded without facts: no path is known, so no
/// row says that it changed nothing.
#[tokio::test]
async fn a_commit_git_cannot_read_is_recorded_without_its_paths() -> TestResult {
    let directory = committed_workspace("")?;
    let root = directory.path();
    // `main` moves to a commit whose tree names a folder the object store lacks.
    commit_missing_subtree(root, "refs/heads/main");
    let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
    let mut task = history_task(root, None)?;

    let filler = task.fill(None, &CancellationToken::new()).await;

    assert!(filler.is_some());
    let reads = task.store.reader().connect()?;
    let head = head_of(root)?;
    let failure = reads
        .unanalyzed(&head)?
        .and_then(|held| held.failure)
        .ok_or("the tree cannot be read")?;
    assert!(!failure.lasting, "{failure:?}");
    assert!(
        failure.reason.contains("compare commit trees"),
        "{failure:?}"
    );
    assert!(reads.commit(&head)?.is_none());
    assert_eq!(records_at(&mut drain, "history.analyze").len(), 1);
    Ok(())
}

/// A repository that cannot be opened says nothing about a commit: the fill records none and
/// ends, and the next one analyzes them all.
#[tokio::test]
async fn a_repository_that_cannot_be_opened_records_no_commit() -> TestResult {
    let directory = committed_workspace("")?;
    let git_folder = directory.path().join(".git");
    let (head, away) = (git_folder.join("HEAD"), git_folder.join("HEAD.away"));
    let (from, to) = (head.clone(), away.clone());
    let gate: AnalysisGate = Arc::new(move || {
        fs::rename(&from, &to).expect("the first analysis ends the fill");
    });
    let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
    let mut task = history_task(directory.path(), Some(gate))?;

    let filler = task.fill(None, &CancellationToken::new()).await;

    assert!(filler.is_some());
    assert_eq!(held(&task)?, 0);
    assert_eq!(records_at(&mut drain, "history.fill").len(), 1);
    fs::rename(&away, &head)?;
    task.gate = None;
    task.fill(filler, &CancellationToken::new()).await;
    let stored = task.store.reader().connect()?.held()?;
    assert_eq!(stored.len(), 2);
    assert!(stored.values().all(|commit| commit.failure.is_none()));
    Ok(())
}

#[tokio::test]
async fn a_panicking_analysis_fails_its_own_commit_and_is_logged() -> TestResult {
    let directory = committed_workspace("")?;
    let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
    let panicked = std::sync::atomic::AtomicBool::new(false);
    let gate: AnalysisGate = Arc::new(move || {
        let first = !panicked.swap(true, std::sync::atomic::Ordering::SeqCst);
        assert!(!first, "the first analysis panics");
    });
    let mut task = history_task(directory.path(), Some(gate))?;

    let filler = task.fill(None, &CancellationToken::new()).await;

    assert!(
        filler.is_some(),
        "the panic took no step that held the fill lock"
    );
    let stored = task.store.reader().connect()?.held()?;
    assert_eq!(stored.len(), 2);
    let failure = stored[&head_of(directory.path())?]
        .failure
        .clone()
        .ok_or("the newest commit is analyzed first")?;
    assert!(!failure.lasting);
    assert!(failure.reason.contains("panicked"), "{failure:?}");
    assert_eq!(
        stored
            .values()
            .filter(|held| held.failure.is_none())
            .count(),
        1
    );
    assert_eq!(records_at(&mut drain, "history.analyze").len(), 1);
    Ok(())
}

/// A served sync goes on past the commit too, and counts the analyzed ones.
#[test]
fn a_served_pass_goes_on_past_a_commit_it_cannot_analyze() -> TestResult {
    let (directory, side, object) = side_workspace("", true)?;
    let root = directory.path();
    fs::remove_file(object)?;
    let task = history_task(root, None)?;
    let configuration = ConfigurationState::accept(root);
    let opened = OpenedStore::open_with_owner(
        local_workspace(root)?,
        &configuration,
        &configuration.history_configuration(),
        ANALYZER_A,
    )()
    .ok_or("a committed workspace opens its history store")?;
    let mut filler = task.store.filler()?.ok_or("no other filler runs")?;

    let mut turn = tokio::runtime::Builder::new_current_thread()
        .build()?
        .block_on(rift_server::AnalysisTurn::acquire())
        .ok_or("analysis turn")?;
    let selected = super::write_pass(
        &mut turn,
        &task.builds.memory,
        &mut filler,
        &*opened.open,
        (None, false),
        None,
        &|| false,
    )?;

    assert!(matches!(selected, super::PassStep::Written(3)));
    let stored = filler.held()?;
    assert_eq!(stored.len(), 4);
    assert!(stored[&side].failure.is_some());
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

/// #2080: a prune waits behind the lent filler and then receives that same writer.
#[tokio::test]
async fn a_prune_uses_the_writer_returned_by_the_fill() -> TestResult {
    let directory = tempfile::tempdir()?;
    let location = StoreLocation::new(directory.path(), "fixture");
    fs::create_dir_all(location.folder())?;
    let store = Arc::new(off_the_runtime(|| HistoryStore::open(&location))?);
    let mut filler = off_the_runtime(|| store.filler())?.ok_or("one writer")?;
    off_the_runtime(|| filler.write_batch(&[unselected_commit()]))?;
    let (passes, mut received) = tokio::sync::mpsc::channel(1);
    let (grant, granted) = tokio::sync::oneshot::channel();
    let waiting = std::sync::atomic::AtomicBool::new(false);
    let mut lending = Box::pin(super::lend(
        Some(filler),
        super::FillRequest { grant },
        &mut received,
        &waiting,
    ));
    assert!(futures_util::poll!(lending.as_mut()).is_pending());
    let mut turn = granted.await?;
    let (answer, mut answered) = tokio::sync::oneshot::channel();
    passes
        .send(super::StoreRequest::Prune {
            store: Arc::clone(&store),
            keep: Box::new(|_| Ok(Some(std::collections::BTreeSet::new()))),
            stop: CancellationToken::new(),
            answer,
        })
        .await
        .map_err(|_| "writer request")?;
    assert!(futures_util::poll!(lending.as_mut()).is_pending());
    assert!(waiting.load(std::sync::atomic::Ordering::Acquire));
    assert!(matches!(
        answered.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
    turn.back
        .send(turn.filler.take())
        .map_err(|_| "return filler")?;
    let (held, request) = lending.await;
    let held = super::run_store_request(held, request.ok_or("waiting prune")?).await;
    assert_eq!(answered.await??.revisions, 1);
    assert!(held.is_some());
    assert!(off_the_runtime(|| store.filler())?.is_none());
    Ok(())
}

/// A Git replacement after dispatch must not receive the old checkout's history rows.
#[test]
fn removal_round_two_history_cannot_open_a_replacement_index() -> TestResult {
    let main = committed_workspace("")?;
    git(
        main.path(),
        &["worktree", "add", "-q", "--detach", "agent-a"],
    );
    let root = main.path().join("agent-a");
    let configuration = ConfigurationState::accept(&root);
    let opening = OpenedStore::open_with_owner(
        local_workspace(&root)?,
        &configuration,
        &configuration.history_configuration(),
        ANALYZER_A,
    );
    let replacement = committed_workspace("")?;
    fs::remove_file(root.join(".git"))?;
    fs::rename(replacement.path().join(".git"), root.join(".git"))?;
    assert!(
        opening().is_none(),
        "deferred history opened the replacement's index"
    );
    Ok(())
}

#[tokio::test]
async fn removal_round_two_served_compaction_cannot_follow_a_replacement() -> TestResult {
    let main = committed_workspace("")?;
    git(
        main.path(),
        &["worktree", "add", "-q", "--detach", "agent-a"],
    );
    let root = main.path().join("agent-a");
    let server =
        crate::RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    let replacement = committed_workspace("")?;
    let path = replacement.path().to_path_buf();
    tokio::task::spawn_blocking(move || {
        rift_index::WorkspaceContentCache::default()
            .for_workspace(&path)
            .map(drop)
    })
    .await??;
    let result = server
        .compact_served(&|step| {
            if step == rift_protocol::lock::IndexCompactStep::Repository {
                fs::remove_file(root.join(".git")).expect("unlink the admitted checkout");
                fs::rename(replacement.path().join(".git"), root.join(".git"))
                    .expect("install another repository");
            }
        })
        .await;
    drop(server);
    assert!(
        result.is_err(),
        "compaction followed the replacement repository: {result:?}"
    );
    Ok(())
}
