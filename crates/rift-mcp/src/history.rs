//! The history task: fills the repository's history store in the background.
//!
//! The server opens its store once at startup, attaches the store to every
//! snapshot it serves, and spawns one task that fills it under the
//! `[providers.history]` strategy. No request waits on the task: a timeline
//! answers from what the store holds, and a read that finds the store behind
//! its served revision wakes the task. The task plans newest first, parses on
//! the runtime's blocking threads - outside the server's worker pool, so it
//! never takes a worker a request needs - and commits bounded batches. Before
//! each batch it waits a bounded time for the server to run no request, then
//! parses at the operator's CPU share, pausing after each commit.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use rift_error::errors;
use rift_history_store::{HistoryStore, StoreFiller, StoreLocation};
use rift_protocol::configuration::HistoryConfiguration;
use rift_server::{
    AnalyzedCommit, FillPlan, FillProgress, HistoryAnalysis, PendingCommit, RiftError,
    StoredHistory,
};
use sha2::{Digest as _, Sha256};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::http::IdleTracker;
use crate::validation::{ConfigurationState, derivation_revision};

/// How long the task waits for the server to run no request before a batch.
/// Past it the batch runs anyway at the CPU share, so calls that overlap
/// without a pause never starve the fill.
const IDLE_WAIT: Duration = Duration::from_secs(2);

/// How long the task rests between plans when no read asks for a fill: a
/// worktree's `HEAD` moves without any event the server watches.
const REPLAN_INTERVAL: Duration = Duration::from_secs(60);

/// A test hook run on the blocking thread before each commit's analysis.
pub(crate) type AnalysisGate = Arc<dyn Fn() + Send + Sync>;

/// The batch bounds and the CPU share one fill runs under, from
/// `[providers.history]`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FillBounds {
    commits_max: usize,
    bytes_max: u64,
    cpu_share: f64,
    idle_wait: Duration,
}

impl FillBounds {
    /// The bounds `history` states, with the fixed wait before a batch.
    pub(crate) fn from_configuration(history: &HistoryConfiguration) -> Self {
        Self {
            commits_max: usize::try_from(history.batch_commits).unwrap_or(usize::MAX),
            bytes_max: history.batch_size.bytes(),
            cpu_share: history.cpu_share,
            idle_wait: IDLE_WAIT,
        }
    }

    /// Whether a batch holding `commits` commits and `bytes` parsed bytes
    /// takes one more commit that parsed `next` bytes. A batch always takes
    /// its first commit, whatever it parsed, and takes another only while it
    /// stays within both bounds.
    pub(crate) const fn admits(&self, commits: usize, bytes: u64, next: u64) -> bool {
        commits == 0 || (commits < self.commits_max && bytes.saturating_add(next) <= self.bytes_max)
    }

    /// The pause after `spent` parsing that holds the CPU share: parsing for
    /// `spent` then resting `spent * (1 - share) / share` keeps the share of
    /// one core the operator set.
    pub(crate) fn pause_after(&self, spent: Duration) -> Duration {
        let rest = (1.0 - self.cpu_share) / self.cpu_share;
        Duration::try_from_secs_f64(spent.as_secs_f64() * rest).unwrap_or(Duration::MAX)
    }
}

/// The derivation revision one store file is keyed on: what decides the
/// lexical rows - the analyzer revision, corpus shape, and index-owned tables -
/// beside collection bounds, the strategy and the releases it selects, since
/// a commit analyzed under one strategy is compared with another commit than
/// under the other.
pub(crate) fn store_revision(
    analyzer_revision: &str,
    configuration: &ConfigurationState,
) -> String {
    let history = configuration.history_configuration();
    let mut hasher = Sha256::new();
    hasher.update(derivation_revision(analyzer_revision, configuration).as_bytes());
    hasher.update([0]);
    hasher.update(format!("{:?}", history.strategy).as_bytes());
    for bound in [
        history.tree_entries,
        history.release_tags,
        history.move_deletions,
    ] {
        hasher.update([0]);
        hasher.update(bound.to_le_bytes());
    }
    for release in &history.releases {
        hasher.update([0]);
        hasher.update(release.as_bytes());
    }
    data_encoding::HEXLOWER.encode(&hasher.finalize())
}

pub(crate) fn owner_store_revision(
    root: &Path,
    owner: &rift_protocol::identity::SymbolNamespace,
    analyzer_revision: &str,
    configuration: &ConfigurationState,
) -> Result<String, RiftError> {
    let identity = crate::storage::owner::workspace_identity(root, owner)?;
    let revision = store_revision(analyzer_revision, configuration);
    let mut hasher = Sha256::new();
    hasher.update(revision.as_bytes());
    hasher.update([0]);
    match rift_history::Repository::open(root) {
        Ok(repository) => {
            let prefix = repository
                .root()
                .strip_prefix(repository.worktree_root())
                .expect("root is inside its worktree");
            if prefix.as_os_str().is_empty()
                && matches!(owner, rift_protocol::identity::SymbolNamespace::Local)
            {
                return Ok(revision);
            }
            hasher.update(prefix.as_os_str().as_encoded_bytes());
            hasher.update([0]);
            let owner = rift_protocol::canonical::canonical_json(owner).map_err(|error| {
                errors::history_store::database()
                    .operation("encode history owner")
                    .detail(error)
                    .error()
            })?;
            hasher.update(owner.as_bytes());
        }
        Err(error) if error.slug() == errors::history::unversioned::SLUG => {
            if matches!(owner, rift_protocol::identity::SymbolNamespace::Local) {
                return Ok(revision);
            }
            hasher.update(identity.as_bytes());
        }
        Err(error) => return Err(error),
    }
    Ok(data_encoding::HEXLOWER.encode(&hasher.finalize()))
}

/// One served workspace's history lane: the store handle every snapshot attaches.
#[derive(Clone, Debug)]
pub(crate) struct HistoryLane {
    stored: StoredHistory,
    /// What a bounded pass of this lane runs with.
    pass: PassWork,
    /// Wakes the lane's task, which plans again after a pass wrote for it.
    wake: Arc<Notify>,
    writer: Arc<StoreWriter>,
}

/// What every bounded pass of one lane runs with: the store it reads when another
/// process fills it, the lane's selection at another bound, and the lane's stop.
#[derive(Clone)]
struct PassWork {
    store: Arc<HistoryStore>,
    open: BoundedAnalysis,
    stop: CancellationToken,
}

impl std::fmt::Debug for PassWork {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PassWork")
            .field("store", &self.store)
            .finish_non_exhaustive()
    }
}

/// The one writer of a history store inside this process.
///
/// Every worktree of a repository opens the same store, and each has a lane of its own:
/// its `HEAD` selects other commits. The store has one fill lock, so one task per store
/// owns the filler that holds it. That task runs each bounded pass itself and lends the
/// filler to one lane at a time for a fill. A pass goes ahead of every waiting fill.
#[derive(Debug)]
struct StoreWriter {
    passes: mpsc::Sender<PassRequest>,
    fills: mpsc::Sender<FillRequest>,
    /// Set by the writer task while a pass waits behind a lent filler, so the lane that
    /// fills gives way at its next batch. The task owns the flag: no lane counts with it,
    /// so a lane that stops leaves nothing set.
    pass_waits: Arc<AtomicBool>,
}

/// How many passes, and how many fill requests, wait for the writer task before a sender
/// waits: a lane has at most one fill request out, and a pass waits for its answer anyway.
const WRITER_QUEUE_LENGTH: usize = 8;

/// One bounded pass for the writer task to run with its filler.
struct PassRequest {
    work: PassWork,
    pass: BoundedPass,
}

/// One lane asking for the filler, for one fill.
struct FillRequest {
    grant: oneshot::Sender<FillTurn>,
}

/// The filler lent for one fill: the filler the writer task holds, when it holds one, and
/// where the lane hands back what it ends with.
struct FillTurn {
    filler: Option<StoreFiller>,
    back: oneshot::Sender<Option<StoreFiller>>,
}

impl StoreWriter {
    /// The writer of `store` every lane of this process shares. The first lane spawns its
    /// task, which ends when the last lane is gone.
    fn of(store: &HistoryStore) -> Arc<Self> {
        static WRITERS: LazyLock<Mutex<HashMap<PathBuf, Weak<StoreWriter>>>> =
            LazyLock::new(Mutex::default);
        let mut writers = WRITERS.lock().unwrap_or_else(PoisonError::into_inner);
        writers.retain(|_, writer| writer.strong_count() > 0);
        let path = store.fill_lock_path();
        if let Some(writer) = writers.get(&path).and_then(Weak::upgrade) {
            return writer;
        }
        let (writer, passes, fills) = Self::unserved();
        // Detached, as each lane's own task is: no lane outlives the others to join it.
        // It ends when the last lane drops this writer, which closes both queues.
        tokio::spawn(write_turns(passes, fills, Arc::clone(&writer.pass_waits)));
        let writer = Arc::new(writer);
        writers.insert(path, Arc::downgrade(&writer));
        writer
    }

    /// A writer with no task yet, and the two queues its task reads.
    fn unserved() -> (
        Self,
        mpsc::Receiver<PassRequest>,
        mpsc::Receiver<FillRequest>,
    ) {
        let (passes, pass_requests) = mpsc::channel(WRITER_QUEUE_LENGTH);
        let (fills, fill_requests) = mpsc::channel(WRITER_QUEUE_LENGTH);
        let writer = Self {
            passes,
            fills,
            pass_waits: Arc::default(),
        };
        (writer, pass_requests, fill_requests)
    }

    /// Whether a bounded pass waits behind the fill that has the filler.
    fn pass_waits(&self) -> bool {
        self.pass_waits.load(Ordering::Acquire)
    }
}

/// The writer task of one store: owns the filler between turns, runs each bounded pass,
/// and lends the filler to one lane at a time for a fill. Ends when every lane is gone.
///
/// A pass that arrives while a fill has the filler sets `pass_waits` and runs as soon as
/// the filler is back. A lane that stops during its fill ends the fill at the next batch
/// boundary and hands the filler back, so the pass that waits writes with it. A lane that
/// stopped is skipped: its pass is not run, and a turn it never took hands the filler
/// straight back. A filler lost to a panicked batch is taken again from the fill lock.
async fn write_turns(
    mut passes: mpsc::Receiver<PassRequest>,
    mut fills: mpsc::Receiver<FillRequest>,
    pass_waits: Arc<AtomicBool>,
) {
    let mut filler: Option<StoreFiller> = None;
    let mut waiting: Option<PassRequest> = None;
    loop {
        let PassRequest { work, pass } = if let Some(pass) = waiting.take() {
            pass
        } else {
            tokio::select! {
                biased;
                Some(pass) = passes.recv() => pass,
                Some(fill) = fills.recv() => {
                    (filler, waiting) = lend(filler.take(), fill, &mut passes, &pass_waits).await;
                    continue;
                }
                else => return,
            }
        };
        if work.stop.is_cancelled() || pass.answer.is_closed() {
            continue;
        }
        filler = run_pass(filler.take(), &work, pass).await;
    }
}

/// Lends `filler` to the lane that asked with `fill` and waits for it to come back.
/// Answers the filler the lane handed back and the first pass that arrived meanwhile,
/// for which `pass_waits` stayed set until the filler was back.
async fn lend(
    filler: Option<StoreFiller>,
    fill: FillRequest,
    passes: &mut mpsc::Receiver<PassRequest>,
    pass_waits: &AtomicBool,
) -> (Option<StoreFiller>, Option<PassRequest>) {
    let (back, mut returned) = oneshot::channel();
    if let Err(refused) = fill.grant.send(FillTurn { filler, back }) {
        return (refused.filler, None);
    }
    let mut waiting = None;
    let filler = loop {
        tokio::select! {
            held = &mut returned => break held.ok().flatten(),
            Some(pass) = passes.recv(), if waiting.is_none() => {
                waiting = Some(pass);
                pass_waits.store(true, Ordering::Release);
            }
        }
    };
    pass_waits.store(false, Ordering::Release);
    (filler, waiting)
}

/// The fill lock of `store`, or `None` while another process holds it or the take failed,
/// which is logged.
async fn take_fill_lock(store: &Arc<HistoryStore>) -> Option<StoreFiller> {
    let store = Arc::clone(store);
    match blocking(move || store.filler()).await? {
        Ok(filler) => filler,
        Err(error) => {
            fill_failed(&error.to_string());
            None
        }
    }
}

/// Runs one bounded pass with `held`, or with the fill lock when it is free, and answers
/// it; hands the filler back. While another process fills the store, the pass answers
/// what the store holds of the bounded selection, read through a read connection.
async fn run_pass(
    held: Option<StoreFiller>,
    work: &PassWork,
    pass: BoundedPass,
) -> Option<StoreFiller> {
    let BoundedPass {
        revisions,
        full,
        answer,
    } = pass;
    let filler = match held {
        Some(filler) => Some(filler),
        None => take_fill_lock(&work.store).await,
    };
    let open = Arc::clone(&work.open);
    let Some(filler) = filler else {
        let store = Arc::clone(&work.store);
        let observed = blocking(move || observed_bounded(&store, &*open, revisions))
            .await
            .unwrap_or_else(|| Err("the history read panicked".to_owned()));
        let _ = answer.send(observed);
        return None;
    };
    let stop = work.stop.clone();
    let done = blocking(move || {
        let mut filler = filler;
        let outcome = bounded_write(&mut filler, &*open, revisions, full, &|| {
            stop.is_cancelled()
        });
        (filler, outcome)
    })
    .await;
    let Some((filler, outcome)) = done else {
        let _ = answer.send(Err("the history pass panicked".to_owned()));
        return None;
    };
    let _ = answer.send(outcome);
    Some(filler)
}

/// One served sync's history pass: at most `revisions` commits in total, analyzed by the
/// store's writer task under its fill lock and written without trimming, so the configured
/// window stays the store's retention policy. `full` rewrites the selected commits the
/// store holds.
struct BoundedPass {
    revisions: u64,
    full: bool,
    answer: oneshot::Sender<Result<usize, String>>,
}

/// Opens the analysis a bounded pass selects with: the lane's policy at another
/// revision bound.
type BoundedAnalysis = Arc<dyn Fn(u64) -> Result<HistoryAnalysis, RiftError> + Send + Sync>;

impl HistoryLane {
    /// The store handle a snapshot attaches.
    pub(crate) const fn stored(&self) -> &StoredHistory {
        &self.stored
    }

    /// Runs one history pass bounded to `revisions` commits in total, in the store's writer
    /// task ahead of every waiting fill, and answers how many of the selected commits the
    /// store holds after it: never more than `revisions`. The lane plans its configured
    /// fill again after.
    ///
    /// # Errors
    ///
    /// Reports a lane that stopped, another server holding the fill lock, or a failed
    /// plan, analysis, or write.
    pub(crate) async fn sync_bounded(
        &self,
        revisions: u64,
        full: bool,
    ) -> Result<usize, RiftError> {
        let (answer, answered) = oneshot::channel();
        let failed =
            |detail: String| crate::index_management::unavailable("sync index history", detail);
        if self.pass.stop.is_cancelled() {
            return Err(failed("the history lane stopped".to_owned()));
        }
        self.writer
            .passes
            .send(PassRequest {
                work: self.pass.clone(),
                pass: BoundedPass {
                    revisions,
                    full,
                    answer,
                },
            })
            .await
            .map_err(|_| failed("the history lane stopped".to_owned()))?;
        let answered = answered
            .await
            .map_err(|_| failed("the history lane stopped".to_owned()))?
            .map_err(failed);
        self.wake.notify_one();
        answered
    }

    /// Opens the history store once and spawns the task that fills it, with
    /// `gate` run before each commit's analysis when a test holds the task.
    ///
    /// `None` when `[providers.history]` is off, the workspace has no
    /// repository, or the store cannot open; timelines then walk git per
    /// request, and each case other than an unversioned workspace is logged.
    #[cfg(test)]
    pub(crate) async fn start(
        root: &Path,
        configuration: &ConfigurationState,
        analyzer_revision: &str,
        (activity, cancellation, gate): (Arc<IdleTracker>, CancellationToken, Option<AnalysisGate>),
    ) -> Option<Self> {
        Self::start_with_owner(
            (root, &rift_protocol::identity::SymbolNamespace::Local),
            configuration,
            analyzer_revision,
            (activity, cancellation, gate),
        )
        .await
    }

    /// Opens one history lane bound to a fixed root and local owner.
    pub(crate) async fn start_with_owner(
        (root, owner): (&Path, &rift_protocol::identity::SymbolNamespace),
        configuration: &ConfigurationState,
        analyzer_revision: &str,
        (activity, cancellation, gate): (Arc<IdleTracker>, CancellationToken, Option<AnalysisGate>),
    ) -> Option<Self> {
        let history = configuration.history_configuration();
        if !history.enabled || !configuration.is_accepted() {
            return None;
        }
        let opening =
            OpenedStore::open_with_owner((root, owner), configuration, &history, analyzer_revision);
        let opened = tokio::task::spawn_blocking(opening).await.ok()??;
        let wake = Arc::new(Notify::new());
        let signal = Arc::clone(&wake);
        let stored = StoredHistory::new(
            opened.store.reader(),
            history.strategy,
            Arc::new(move || signal.notify_one()),
        );
        let progress = stored.progress();
        if let Some(plan) = &opened.plan {
            progress.record_plan(plan.keep().len(), plan.pending().len());
        }
        let writer = StoreWriter::of(&opened.store);
        let store = Arc::new(opened.store);
        let pass = PassWork {
            store: Arc::clone(&store),
            open: Arc::clone(&opened.bounded),
            stop: cancellation.clone(),
        };
        let task = HistoryTask {
            store,
            analysis: Arc::new(opened.analysis),
            writer: Arc::clone(&writer),
            gave_way: AtomicBool::new(false),
            progress,
            bounds: FillBounds::from_configuration(&history),
            activity,
            warned_tags: HashSet::new(),
            warned_past_bound: 0,
            gate,
        };
        tokio::spawn(task.run(Arc::clone(&wake), cancellation));
        Some(Self {
            stored,
            pass,
            wake,
            writer,
        })
    }
}

/// The store and the analysis one lane opened, with the fill plan it met the
/// store with.
struct OpenedStore {
    store: HistoryStore,
    analysis: HistoryAnalysis,
    bounded: BoundedAnalysis,
    plan: Option<FillPlan>,
}

impl OpenedStore {
    /// The blocking open: the repository, the policy, the store, a sweep of
    /// the store files no live server holds, and a first plan against what the
    /// store holds, so the first read already knows how far the fill has got.
    fn open_with_owner(
        (root, owner): (&Path, &rift_protocol::identity::SymbolNamespace),
        configuration: &ConfigurationState,
        history: &HistoryConfiguration,
        analyzer_revision: &str,
    ) -> impl FnOnce() -> Option<Self> + Send + 'static {
        let root = root.to_path_buf();
        let history = history.clone();
        let revision = owner_store_revision(&root, owner, analyzer_revision, configuration);
        let policy = (
            configuration.source_visibility(),
            configuration.text_inclusion(),
            configuration.language_file_selections(),
        );
        let syntax = configuration
            .index_limits(rift_index::WorkspaceIndexLimits::default())
            .map(rift_index::WorkspaceIndexLimits::syntax);
        move || {
            let revision = revision
                .map_err(|error| open_failed("history.open", &error))
                .ok()?;
            let syntax = syntax
                .map_err(|error| open_failed("history.open", &error))
                .ok()?;
            let analysis =
                HistoryAnalysis::open(&root, &history, (&policy.0, &policy.1, &policy.2), syntax)
                    .map_err(|error| open_failed("history.open", &error))
                    .ok()?;
            let bounded: BoundedAnalysis = Arc::new(move |revisions| {
                let mut history = history.clone();
                history.max_revisions = revisions;
                Ok(HistoryAnalysis::open(
                    &root,
                    &history,
                    (&policy.0, &policy.1, &policy.2),
                    syntax,
                )?
                .with_selection_bound(usize::try_from(revisions).unwrap_or(usize::MAX)))
            });
            let location = StoreLocation::repository(&analysis.common_directory(), &revision);
            let store = HistoryStore::open(&location)
                .map_err(|error| {
                    rift_tracing::warn!(
                        component = "history",
                        operation = "history.open",
                        error = %error,
                        "the history store could not open; symbol history walks git per request"
                    );
                })
                .ok()?;
            sweep(&store);
            let plan = observed_plan(&store, &analysis)
                .map_err(|error| fill_failed(&error))
                .ok();
            Some(Self {
                store,
                analysis,
                bounded,
                plan,
            })
        }
    }
}

/// Plans against what the store holds through a read connection, which
/// needs no fill lock: the view of a server whose task another server's
/// task has kept from filling.
fn observed_plan(store: &HistoryStore, analysis: &HistoryAnalysis) -> Result<FillPlan, String> {
    let held = store
        .reader()
        .connect()
        .and_then(|reads| reads.held())
        .map_err(|error| error.to_string())?;
    analysis.plan(&held).map_err(|error| error.to_string())
}

/// Logs why the history lane did not start. A capability the workspace lacks -
/// no git repository versions it - is the ordinary case for a folder outside
/// git, and logs at debug level.
fn open_failed(operation: &'static str, error: &RiftError) {
    let unversioned = error.slug() == errors::history::unversioned::SLUG;
    if unversioned {
        rift_tracing::debug!(
            component = "history",
            operation,
            "the workspace has no git repository, so no history store opens"
        );
    } else {
        rift_tracing::warn!(
            component = "history",
            operation,
            error = %error,
            "the history store could not open; symbol history walks git per request"
        );
    }
}

/// Deletes the store files no live server holds, logging each released
/// revision the sweep could not take: a live lock it could not open or try, or
/// a deletion the filesystem refused.
fn sweep(store: &HistoryStore) {
    match store.sweep() {
        Ok(swept) => {
            for failure in swept.failures() {
                rift_tracing::warn!(
                    component = "history",
                    operation = "history.sweep",
                    error = %failure,
                    "a released history store revision could not be swept"
                );
            }
        }
        Err(error) => rift_tracing::warn!(
            component = "history",
            operation = "history.sweep",
            error = %error,
            "the history store folder could not be swept"
        ),
    }
}

/// The task's state across fills. The filler is not part of it: the store's writer task
/// lends it to [`Self::run`] for each fill.
struct HistoryTask {
    store: Arc<HistoryStore>,
    analysis: Arc<HistoryAnalysis>,
    writer: Arc<StoreWriter>,
    /// Set by a fill that stopped at a batch boundary for a waiting pass, so the task asks
    /// for its next turn at once: the writer task runs the pass first.
    gave_way: AtomicBool,
    progress: Arc<FillProgress>,
    bounds: FillBounds,
    activity: Arc<IdleTracker>,
    warned_tags: HashSet<String>,
    warned_past_bound: usize,
    gate: Option<AnalysisGate>,
}

impl HistoryTask {
    /// Fills, then rests until a read wakes the task, the replan interval
    /// passes, or the server stops.
    ///
    /// # Cancel safety
    ///
    /// The task ends once `cancellation` fires: at its next await while it rests or waits
    /// for the filler, and at the next batch boundary while it fills, after it handed the
    /// filler back. A commit already parsing on a blocking thread stops at its next
    /// changed path.
    async fn run(mut self, wake: Arc<Notify>, cancellation: CancellationToken) {
        let writer = Arc::clone(&self.writer);
        loop {
            // One turn with the store's filler: the writer task lends it, after the turns
            // asked for earlier and every waiting pass, and takes it back.
            let asked = async {
                let (grant, granted) = oneshot::channel();
                writer.fills.send(FillRequest { grant }).await.ok()?;
                granted.await.ok()
            };
            let lent = tokio::select! {
                () = cancellation.cancelled() => return,
                lent = asked => lent,
            };
            if let Some(FillTurn { filler, back }) = lent {
                // The fill runs to its end even when the lane stops: it stops at its next
                // batch boundary and hands the filler back. A turn dropped here would drop
                // the filler on the blocking thread a batch runs on, and the fill lock
                // would stay held until that batch ended, with no filler for a pass.
                let held = self.fill(filler, &cancellation).await;
                let _ = back.send(held);
            }
            if cancellation.is_cancelled() {
                return;
            }
            if self.gave_way.swap(false, Ordering::AcqRel) {
                continue;
            }
            tokio::select! {
                () = cancellation.cancelled() => return,
                () = wake.notified() => {}
                () = tokio::time::sleep(REPLAN_INTERVAL) => {}
            }
        }
    }

    /// One fill: takes the fill lock unless another server holds it, plans,
    /// analyzes and writes the owed commits in batches, then trims what no
    /// window keeps. A failure ends the fill and is logged; the next fill
    /// plans again from what the store holds. Answers the fill lock's
    /// connection, which later fills keep using.
    async fn fill(
        &mut self,
        held: Option<StoreFiller>,
        cancellation: &CancellationToken,
    ) -> Option<StoreFiller> {
        let filler = if let Some(filler) = held {
            filler
        } else if let Some(filler) = self.take_filler().await {
            filler
        } else {
            self.observe().await;
            return None;
        };
        let analysis = Arc::clone(&self.analysis);
        let planned = blocking(move || {
            let plan = rift_tracing::traced!(component = "history", operation = "history.plan", {
                filler
                    .held()
                    .map_err(|error| error.to_string())
                    .and_then(|held| analysis.plan(&held).map_err(|error| error.to_string()))
            });
            (filler, plan)
        })
        .await;
        let (filler, plan) = planned?;
        let plan = match plan {
            Ok(plan) => plan,
            Err(error) => {
                fill_failed(&error);
                return Some(filler);
            }
        };
        self.record_releases(&plan);
        self.progress
            .record_plan(plan.keep().len(), plan.pending().len());
        // A plan with nothing pending is the steady state of every later fill: only a fill
        // with commits to write records its start, and `fill_planned` its end.
        let pending = plan.pending().len();
        if pending > 0 {
            rift_tracing::info!(
                component = "history",
                operation = "history.fill",
                pending,
                phase = "start",
                "history fill started"
            );
        }
        self.fill_planned(filler, &plan, cancellation).await
    }

    /// Records how far another server's fill has got, planning through a read
    /// connection while that server's task holds the fill lock.
    async fn observe(&self) {
        let store = Arc::clone(&self.store);
        let analysis = Arc::clone(&self.analysis);
        match blocking(move || observed_plan(&store, &analysis)).await {
            Some(Ok(plan)) => self
                .progress
                .record_plan(plan.keep().len(), plan.pending().len()),
            Some(Err(error)) => fill_failed(&error),
            None => {}
        }
    }

    /// The fill lock, taken on the first turn that finds it free and held by this
    /// process from then on; `None` while another process fills the store.
    async fn take_filler(&self) -> Option<StoreFiller> {
        take_fill_lock(&self.store).await
    }

    /// Analyzes and writes every pending commit of `plan` in bounded batches,
    /// then trims. Answers the filler back, or `None` when a blocking step
    /// panicked with it.
    ///
    /// Each batch records its start with the pending commits the plan has not
    /// analyzed yet. A span reaches the log only when it closes, so that start
    /// record is what shows a batch in flight.
    async fn fill_planned(
        &self,
        mut filler: StoreFiller,
        plan: &FillPlan,
        cancellation: &CancellationToken,
    ) -> Option<StoreFiller> {
        let mut pending = plan.pending().iter();
        let mut carried: Option<AnalyzedCommit> = None;
        loop {
            // A served sync's bounded pass waits for this boundary; the next fill replans.
            if cancellation.is_cancelled() {
                return Some(filler);
            }
            if self.writer.pass_waits() {
                self.gave_way.store(true, Ordering::Release);
                return Some(filler);
            }
            let settled = self.activity.settled(self.bounds.idle_wait);
            let stopped = rift_tracing::traced!(
                component = "history",
                operation = "history.idle_wait",
                async move {
                    tokio::select! {
                        () = cancellation.cancelled() => true,
                        _ = settled => false,
                    }
                }
            )
            .await;
            if stopped {
                return Some(filler);
            }
            let first = carried.take();
            let remaining = &mut pending;
            let batch = rift_tracing::traced!(
                component = "history",
                operation = "history.batch",
                async move {
                    rift_tracing::debug!(
                        component = "history",
                        operation = "history.batch",
                        phase = "start",
                        pending = remaining.len(),
                        "history batch started"
                    );
                    self.fill_batch(filler, first, remaining, cancellation)
                        .await
                }
            )
            .await?;
            filler = batch.filler;
            carried = batch.carried;
            match batch.outcome {
                BatchOutcome::Written => {}
                BatchOutcome::Drained => break,
                BatchOutcome::Failed => return Some(filler),
            }
        }
        // The filler holds this store's exclusive lock. Its new rows all belong to
        // the planned window, so a no-op trim needs no repository database writer.
        if plan.needs_trim() {
            let keep = plan.keep().clone();
            let (returned, trimmed) = blocking(move || {
                let trimmed = filler.trim(&keep);
                (filler, trimmed)
            })
            .await?;
            filler = returned;
            if let Err(error) = trimmed {
                fill_failed(&error.to_string());
                return Some(filler);
            }
        }
        if !plan.pending().is_empty() {
            rift_tracing::info!(
                component = "history",
                operation = "history.fill",
                written = plan.pending().len(),
                outcome = "ok",
                "history fill finished"
            );
        }
        Some(filler)
    }

    /// Analyzes and writes one batch, starting at the commit `carried` over from the last
    /// one. Answers the filler back with the commit that overflowed the batch, or `None`
    /// when a blocking step panicked with the filler.
    async fn fill_batch(
        &self,
        filler: StoreFiller,
        carried: Option<AnalyzedCommit>,
        pending: &mut std::slice::Iter<'_, PendingCommit>,
        cancellation: &CancellationToken,
    ) -> Option<FilledBatch> {
        let (batch, carried) = self.next_batch(carried, pending, cancellation).await;
        if batch.is_empty() {
            return Some(FilledBatch {
                filler,
                carried,
                outcome: BatchOutcome::Drained,
            });
        }
        let records: Vec<_> = batch.into_iter().map(AnalyzedCommit::into_record).collect();
        let written_commits = records.len();
        let parent = rift_tracing::Span::current();
        let (filler, written) = blocking(move || {
            let mut filler = filler;
            let written = rift_tracing::traced!(
                parent: &parent,
                component = "history",
                operation = "history.write",
                { filler.write_batch(&records) }
            );
            (filler, written)
        })
        .await?;
        let outcome = match written {
            Ok(()) => {
                self.progress.record_written(written_commits);
                BatchOutcome::Written
            }
            Err(error) => {
                fill_failed(&error.to_string());
                BatchOutcome::Failed
            }
        };
        Some(FilledBatch {
            filler,
            carried,
            outcome,
        })
    }

    /// Analyzes pending commits into one batch: the commit `carried` over
    /// from the last batch first, then more while the batch bounds admit
    /// them. The commit that overflows the bounds is answered back, to open
    /// the next batch. After each commit the task pauses to hold the CPU
    /// share.
    async fn next_batch(
        &self,
        carried: Option<AnalyzedCommit>,
        pending: &mut std::slice::Iter<'_, PendingCommit>,
        cancellation: &CancellationToken,
    ) -> (Vec<AnalyzedCommit>, Option<AnalyzedCommit>) {
        let mut batch: Vec<AnalyzedCommit> = carried.into_iter().collect();
        let mut bytes: u64 = batch.iter().map(AnalyzedCommit::parsed_bytes).sum();
        for next in pending.by_ref() {
            let started = Instant::now();
            let Some(analyzed) = self.analyze(next, cancellation).await else {
                break;
            };
            let pause = self.bounds.pause_after(started.elapsed());
            if !self
                .bounds
                .admits(batch.len(), bytes, analyzed.parsed_bytes())
            {
                self.rest(pause, cancellation).await;
                return (batch, Some(analyzed));
            }
            bytes = bytes.saturating_add(analyzed.parsed_bytes());
            batch.push(analyzed);
            self.rest(pause, cancellation).await;
        }
        (batch, None)
    }

    /// Analyzes one commit on a blocking thread; `None` when the server
    /// stopped, the analysis failed, or its thread panicked.
    async fn analyze(
        &self,
        pending: &PendingCommit,
        cancellation: &CancellationToken,
    ) -> Option<AnalyzedCommit> {
        let analysis = Arc::clone(&self.analysis);
        let pending = pending.clone();
        let stop = cancellation.clone();
        let gate = self.gate.clone();
        let parent = rift_tracing::Span::current();
        let analyzed = blocking(move || {
            if let Some(gate) = gate {
                gate();
            }
            rift_tracing::traced!(
                parent: &parent,
                component = "history",
                operation = "history.analyze",
                { analysis.analyze(&pending, &|| stop.is_cancelled()) }
            )
        })
        .await?;
        match analyzed {
            Ok(analyzed) => analyzed,
            Err(error) => {
                fill_failed(&error.to_string());
                None
            }
        }
    }

    /// Rests `pause`, or until the server stops.
    async fn rest(&self, pause: Duration, cancellation: &CancellationToken) {
        tokio::select! {
            () = cancellation.cancelled() => {}
            () = tokio::time::sleep(pause) => {}
        }
    }

    /// Logs each tag a release pattern matched whose name holds no version,
    /// once per tag, and the count of releases the bound left out each time
    /// that count changes.
    fn record_releases(&mut self, plan: &FillPlan) {
        for tag in plan.unversioned() {
            if !self.warned_tags.insert(tag.name.clone()) {
                continue;
            }
            rift_tracing::warn!(
                component = "history",
                operation = "history.plan",
                tag = tag.name.as_str(),
                remainder = tag.remainder.as_str(),
                "a release tag holds no version once the pattern's literal text is stripped, \
                 so the history store leaves it out"
            );
        }
        let past_bound = plan.releases_past_bound();
        if past_bound > 0 && past_bound != self.warned_past_bound {
            self.warned_past_bound = past_bound;
            rift_tracing::warn!(
                component = "history",
                operation = "history.plan",
                releases = past_bound,
                "the release patterns select more releases than max_revisions, so the history \
                 store keeps the newest"
            );
        }
    }
}

/// One written batch: the filler back, the commit that overflowed the batch bounds, and
/// what the batch did.
struct FilledBatch {
    filler: StoreFiller,
    carried: Option<AnalyzedCommit>,
    outcome: BatchOutcome,
}

/// What one batch did.
enum BatchOutcome {
    /// The batch committed its commits.
    Written,
    /// No pending commit was left to analyze, so nothing was written.
    Drained,
    /// The store refused the batch, which was logged.
    Failed,
}

/// Logs one failed fill step.
fn fill_failed(error: &str) {
    rift_tracing::warn!(
        component = "history",
        operation = "history.fill",
        outcome = "error",
        error,
        "a history store fill stopped; the next fill plans again from what the store holds"
    );
}

/// Plans the bounded selection against what `filler` holds, writes each owed commit in a
/// transaction of its own, and answers how many selected commits the store then holds.
fn bounded_write(
    filler: &mut StoreFiller,
    open: &(dyn Fn(u64) -> Result<HistoryAnalysis, RiftError> + Send + Sync),
    revisions: u64,
    full: bool,
    cancelled: &dyn Fn() -> bool,
) -> Result<usize, String> {
    let analysis = open(revisions).map_err(|error| error.to_string())?;
    let held = if full {
        std::collections::HashMap::new()
    } else {
        filler.held().map_err(|error| error.to_string())?
    };
    let plan = analysis.plan(&held).map_err(|error| error.to_string())?;
    for pending in plan.pending() {
        if cancelled() {
            break;
        }
        let Some(analyzed) = analysis
            .analyze(pending, cancelled)
            .map_err(|error| error.to_string())?
        else {
            break;
        };
        filler
            .write_batch(&[analyzed.into_record()])
            .map_err(|error| error.to_string())?;
        crate::metrics::HISTORY_REVISIONS.add(1);
    }
    let held = filler.held().map_err(|error| error.to_string())?;
    Ok(selected_held(&plan, &held))
}

/// How many commits of the bounded selection the store holds, read through a read
/// connection while another server's task holds the fill lock.
fn observed_bounded(
    store: &HistoryStore,
    open: &(dyn Fn(u64) -> Result<HistoryAnalysis, RiftError> + Send + Sync),
    revisions: u64,
) -> Result<usize, String> {
    let analysis = open(revisions).map_err(|error| error.to_string())?;
    let held = store
        .reader()
        .connect()
        .and_then(|reads| reads.held())
        .map_err(|error| error.to_string())?;
    let plan = analysis.plan(&held).map_err(|error| error.to_string())?;
    Ok(selected_held(&plan, &held))
}

/// The commits `plan` selects that `held` names.
fn selected_held<V>(plan: &FillPlan, held: &std::collections::HashMap<String, V>) -> usize {
    plan.keep()
        .iter()
        .filter(|id| held.contains_key(*id))
        .count()
}

/// Runs `work` on the runtime's blocking threads; `None` when it panicked,
/// which is logged.
async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    match tokio::task::spawn_blocking(work).await {
        Ok(value) => Some(value),
        Err(error) => {
            fill_failed(&error.to_string());
            None
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod collection_tests {
    use super::store_revision;
    use crate::validation::ConfigurationState;
    use rift_core::acceptance::{ConfigurationEnvironment, accept_configuration};
    use rift_protocol::configuration::WorkspaceConfiguration;

    #[test]
    fn git_history_scopes_follow_the_project_prefix_across_worktrees()
    -> Result<(), Box<dyn std::error::Error>> {
        use rift_history::fixture::{commit_all, git, init};
        use rift_protocol::identity::SymbolNamespace;
        let tmp = tempfile::tempdir()?;
        let main = tmp.path().join("main");
        let linked = tmp.path().join("linked");
        std::fs::create_dir(&main)?;
        init(&main);
        for folder in ["first", "second"] {
            std::fs::create_dir(main.join(folder))?;
            std::fs::write(main.join(folder).join("lib.rs"), "pub fn example() {}")?;
        }
        commit_all(&main, "initial");
        git(
            &main,
            &[
                "worktree",
                "add",
                "--detach",
                linked.to_str().ok_or("fixture path")?,
            ],
        );
        let configured = ConfigurationState::accept(&main);
        for owner in [
            SymbolNamespace::Local,
            SymbolNamespace::NamedLocal {
                name: "project".to_owned(),
            },
        ] {
            let scope = |path: &std::path::Path| {
                super::owner_store_revision(path, &owner, "analyzer", &configured)
            };
            assert_eq!(scope(&main.join("first"))?, scope(&linked.join("first"))?);
            assert_ne!(scope(&main.join("first"))?, scope(&main.join("second"))?);
            assert_ne!(scope(&main)?, scope(&main.join("first"))?);
        }
        Ok(())
    }

    #[test]
    fn named_history_revision_keeps_root_and_owner_separate()
    -> Result<(), Box<dyn std::error::Error>> {
        use rift_protocol::identity::SymbolNamespace;
        let first = tempfile::tempdir()?;
        let second = tempfile::tempdir()?;
        let configuration = ConfigurationState::accept(first.path());
        let api = SymbolNamespace::NamedLocal {
            name: "api".to_owned(),
        };
        let other = SymbolNamespace::NamedLocal {
            name: "other".to_owned(),
        };
        let local = super::owner_store_revision(
            first.path(),
            &SymbolNamespace::Local,
            "analyzer",
            &configuration,
        )?;
        assert_eq!(
            local,
            store_revision("analyzer", &configuration),
            "primary history keeps its existing key"
        );
        let named = super::owner_store_revision(first.path(), &api, "analyzer", &configuration)?;
        assert_ne!(local, named);
        assert_ne!(
            named,
            super::owner_store_revision(first.path(), &other, "analyzer", &configuration)?
        );
        assert_ne!(
            named,
            super::owner_store_revision(second.path(), &api, "analyzer", &configuration)?
        );
        assert!(
            !first.path().join(".rift").exists(),
            "key selection allocates no history store"
        );
        Ok(())
    }

    #[test]
    fn changed_history_collection_bounds_key_distinct_store_files()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let base = ConfigurationState::accept(directory.path());
        let revision = store_revision("analyzer", &base);
        for (key, variable) in [
            ("tree_entries", "RIFT_PROVIDERS_HISTORY_TREE_ENTRIES"),
            ("release_tags", "RIFT_PROVIDERS_HISTORY_RELEASE_TAGS"),
            ("move_deletions", "RIFT_PROVIDERS_HISTORY_MOVE_DELETIONS"),
        ] {
            let document = format!("[providers.history]\n{key} = 2\n");
            let accepted = accept_configuration::<WorkspaceConfiguration>(
                Some(&document),
                &ConfigurationEnvironment::default(),
            )?;
            accepted
                .configuration()
                .validate()
                .expect("accepted collection bounds");
            let mut changed = base.clone();
            changed.accepted = Ok(accepted.configuration().clone());
            assert_ne!(revision, store_revision("analyzer", &changed), "{key}");
            let environment = ConfigurationEnvironment::from_variables([(variable, "3")]);
            let accepted =
                accept_configuration::<WorkspaceConfiguration>(Some(&document), &environment)?;
            accepted
                .configuration()
                .validate()
                .expect("accepted environment bounds");
            let mut overridden = base.clone();
            overridden.accepted = Ok(accepted.configuration().clone());
            assert_ne!(
                store_revision("analyzer", &changed),
                store_revision("analyzer", &overridden),
                "{variable}"
            );
        }
        Ok(())
    }
}
