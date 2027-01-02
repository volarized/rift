//! The history task: fills the repository's history store in the background.
//!
//! The server opens its store once at startup, attaches the store to every
//! snapshot it serves, and spawns one task that fills it under the
//! `[providers.history]` strategy. No request waits on the task: a timeline
//! answers from what the store holds, and a read that finds the store behind
//! its served revision wakes the task. The task plans newest first, parses on
//! the server pool and commits bounded batches.
//! The task gives way to the rebuild of an edited working tree, in any worktree
//! the process serves: it starts no batch while one runs or waits, and a batch
//! under way can pause during parsing or the graph build. The pause lasts until requests for
//! the edit compared the tree too. The pauses of one commit end after [`BUILD_PAUSE_MAX`]
//! in all, so the fill finishes under edits that never stop. In the same places the task gives
//! way to reads that wait or run, for [`READS_WAIT_MAX`] in all over one fill.
//! A read or a sync that waits for the history ends the pause at once. A read also ends the
//! wait before a batch.
//!
//! A commit whose analysis fails holds up no other: the store records the reason, and the
//! fill goes on. Where the failure can pass, as with an object Git does not hold yet, later
//! fills try the commit again after the ones no fill has tried: at once when Git's packs
//! changed, as a fetch leaves them, and otherwise after a pause that grows to
//! [`RETRY_PAUSE_MAX`].

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant, SystemTime};

use rift_error::errors;
use rift_history_store::{
    CommitRecord, HeldCommit, HistoryStore, StoreFiller, StoreLocation, UnanalyzedCommit,
};
use rift_protocol::configuration::{HistoryConfiguration, HistoryStrategy};
use rift_server::{
    AnalysisTurn, AnalyzedCommit, FillPlan, FillProgress, HistoryAnalysis, PendingCommit,
    RiftError, StoredHistory,
};
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::collection_gate::{CollectionGate, READS_WAIT_MAX, ReadsWait};
use crate::http::IdleTracker;
use crate::validation::{ConfigurationState, derivation_revision};

/// How long the task waits for the server to run no request before a batch.
/// Past it the batch runs on the shared pool, so calls that overlap
/// without a pause never starve the fill.
const IDLE_WAIT: Duration = Duration::from_secs(2);

/// How long one commit's analysis pauses for rebuilds of edited working trees, and for the
/// requests that compare a tree right after one, over all its pauses. Past it the commit is
/// analyzed beside them, so a series of edits without a gap still leaves the fill one commit
/// after each such pause.
const BUILD_PAUSE_MAX: Duration = Duration::from_secs(10);

/// How long the task rests between plans when no read asks for a fill: a
/// worktree's `HEAD` moves without any event the server watches.
const REPLAN_INTERVAL: Duration = Duration::from_secs(60);

/// The longest pause before the task tries failed commits again while Git's packs stay as
/// they are.
const RETRY_PAUSE_MAX: Duration = Duration::from_hours(1);

/// A test hook run on the blocking thread before each commit's analysis.
pub(crate) type AnalysisGate = Arc<dyn Fn() + Send + Sync>;

/// The batch bounds one fill runs under, from
/// `[providers.history]`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FillBounds {
    commits_max: usize,
    bytes_max: u64,
    idle_wait: Duration,
    build_pause: Duration,
    reads_wait: Duration,
}

impl FillBounds {
    /// The bounds `history` states, with the fixed wait before a batch and the fixed pauses
    /// for rebuilds and for reads.
    pub(crate) fn from_configuration(history: &HistoryConfiguration) -> Self {
        Self {
            commits_max: usize::try_from(history.batch_commits).unwrap_or(usize::MAX),
            bytes_max: history.batch_size.bytes(),
            idle_wait: IDLE_WAIT,
            build_pause: BUILD_PAUSE_MAX,
            reads_wait: READS_WAIT_MAX,
        }
    }

    /// Whether a batch holding `commits` commits and `bytes` parsed bytes
    /// takes one more commit that parsed `next` bytes. A batch always takes
    /// its first commit, whatever it parsed, and takes another only while it
    /// stays within both bounds.
    pub(crate) const fn admits(&self, commits: usize, bytes: u64, next: u64) -> bool {
        commits == 0 || (commits < self.commits_max && bytes.saturating_add(next) <= self.bytes_max)
    }
}

/// The derivation revision one store file is keyed on: what decides the
/// lexical rows - the analyzer revision, corpus shape, and index-owned tables -
/// beside the `[source]` table, since a stored commit is not analyzed again and
/// holds the files that table admitted, and beside the strategy and the releases
/// it selects, since a commit analyzed under one strategy is compared with
/// another commit than under the other.
pub(crate) fn store_revision(
    analyzer_revision: &str,
    configuration: &ConfigurationState,
) -> String {
    let history = configuration.history_configuration();
    // The oldest selected release is compared with the empty tree. Its base
    // therefore depends on the window, unlike a first-parent comparison.
    let releases = match history.strategy {
        HistoryStrategy::Everything => serde_json::json!(history.releases),
        HistoryStrategy::Selective => serde_json::json!([history.releases, history.max_revisions]),
    };
    serde_json::json!([
        derivation_revision(analyzer_revision, configuration),
        configuration.source_configuration(),
        history.strategy,
        releases,
    ])
    .to_string()
}

pub(crate) fn owner_store_revision(
    root: &Path,
    owner: &rift_protocol::identity::SymbolNamespace,
    analyzer_revision: &str,
    configuration: &ConfigurationState,
) -> Result<String, RiftError> {
    let identity = crate::storage::owner::workspace_identity(root, owner)?;
    let revision = store_revision(analyzer_revision, configuration);
    let selected = match rift_history::Repository::open(root) {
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
            serde_json::json!([revision, prefix.as_os_str().as_encoded_bytes(), owner]).to_string()
        }
        Err(error) if rift_history::is_live_only(&error) => {
            if matches!(owner, rift_protocol::identity::SymbolNamespace::Local) {
                return Ok(revision);
            }
            serde_json::json!([revision, identity]).to_string()
        }
        Err(error) => return Err(error),
    };
    Ok(selected)
}

/// One served workspace's history lane: the store handle every snapshot attaches.
#[derive(Clone, Debug)]
pub(crate) struct HistoryLane {
    stored: StoredHistory,
    /// What a history pass of this lane runs with.
    pass: PassWork,
    /// Wakes the lane's task, which plans again after a pass wrote for it.
    wake: Arc<Notify>,
    writer: Arc<StoreWriter>,
}

/// What every history pass of one lane runs with: the store it reads when another
/// process fills it, the lane's selected history, and the lane's stop.
#[derive(Clone)]
struct PassWork {
    memory: Arc<crate::memory::MemoryBudget>,
    pool: Arc<crate::blocking::BuildPool>,
    store: Arc<HistoryStore>,
    open: AnalysisFactory,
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
/// owns the filler that holds it. That task runs each history pass itself and lends the
/// filler to one lane at a time for a fill. A pass goes ahead of every waiting fill.
#[derive(Debug)]
struct StoreWriter {
    passes: mpsc::Sender<StoreRequest>,
    fills: mpsc::Sender<FillRequest>,
    /// Set by the writer task while a pass waits behind a lent filler, so the lane that
    /// fills gives way at its next batch. The task owns the flag: no lane counts with it,
    /// so a lane that stops leaves nothing set.
    pass_waits: Arc<AtomicBool>,
    /// The reads and the syncs of every lane that wait for the history now. One filler
    /// serves every lane, so a wait in one worktree ends the pause of the lane that fills.
    awaited: watch::Sender<usize>,
    /// The reads among them. A sync is not counted: its pass runs once the lane that fills
    /// hands the filler back, so a batch that starts sooner would hold it up.
    reads: watch::Sender<usize>,
}

/// One read or sync that waits for the history, counted until this drops.
pub(crate) struct HistoryAwaited {
    writer: Arc<StoreWriter>,
}

impl Drop for HistoryAwaited {
    fn drop(&mut self) {
        self.writer.awaited.send_modify(|waiting| *waiting -= 1);
    }
}

/// One read that waits for the history, counted among the reads too until this drops.
pub(crate) struct HistoryReadAwaited {
    awaited: HistoryAwaited,
}

impl Drop for HistoryReadAwaited {
    fn drop(&mut self) {
        let reads = &self.awaited.writer.reads;
        reads.send_modify(|waiting| *waiting -= 1);
    }
}

/// How many passes, and how many fill requests, wait for the writer task before a sender
/// waits: a lane has at most one fill request out, and a pass waits for its answer anyway.
const WRITER_QUEUE_LENGTH: usize = 8;

/// One history pass for the writer task to run with its filler.
struct PassRequest {
    work: PassWork,
    pass: HistoryPass,
}

enum StoreRequest {
    History(PassRequest),
    Prune {
        store: Arc<HistoryStore>,
        keep: crate::index_management::history::KeptCommits,
        stop: CancellationToken,
        answer: oneshot::Sender<Result<crate::index_management::Pruned, RiftError>>,
    },
}

/// Sends a trim to the same writer that owns this history scope's filler.
pub(crate) async fn prune_store(
    location: StoreLocation,
    keep: crate::index_management::history::KeptCommits,
    stop: CancellationToken,
) -> Result<crate::index_management::Pruned, RiftError> {
    let store = blocking(move || HistoryStore::open(&location))
        .await
        .ok_or_else(|| {
            crate::index_management::unavailable("prune index history", "store open panicked")
        })??;
    let store = Arc::new(store);
    let writer = StoreWriter::of(&store);
    let _awaited = writer.await_history();
    let (answer, answered) = oneshot::channel();
    writer
        .passes
        .send(StoreRequest::Prune {
            store,
            keep,
            stop,
            answer,
        })
        .await
        .map_err(|error| crate::index_management::unavailable("prune index history", error))?;
    answered
        .await
        .map_err(|error| crate::index_management::unavailable("prune index history", error))?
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
        mpsc::Receiver<StoreRequest>,
        mpsc::Receiver<FillRequest>,
    ) {
        let (passes, pass_requests) = mpsc::channel(WRITER_QUEUE_LENGTH);
        let (fills, fill_requests) = mpsc::channel(WRITER_QUEUE_LENGTH);
        let writer = Self {
            passes,
            fills,
            pass_waits: Arc::default(),
            awaited: watch::Sender::new(0),
            reads: watch::Sender::new(0),
        };
        (writer, pass_requests, fill_requests)
    }

    /// Whether a history pass waits behind the fill that has the filler.
    fn pass_waits(&self) -> bool {
        self.pass_waits.load(Ordering::Acquire)
    }

    /// Records one read or sync that waits for the history until the answer drops.
    fn await_history(self: &Arc<Self>) -> HistoryAwaited {
        self.awaited.send_modify(|waiting| *waiting += 1);
        HistoryAwaited {
            writer: Arc::clone(self),
        }
    }

    /// Records one read that waits for the history until the answer drops.
    fn await_read(self: &Arc<Self>) -> HistoryReadAwaited {
        self.reads.send_modify(|waiting| *waiting += 1);
        HistoryReadAwaited {
            awaited: self.await_history(),
        }
    }

    /// Whether a read or a sync waits for the history.
    fn is_awaited(&self) -> bool {
        *self.awaited.borrow() > 0
    }

    /// Waits until a read or a sync waits for the history.
    async fn awaited(&self) {
        let mut awaited = self.awaited.subscribe();
        // The writer holds the sender, so the wait ends only with the count.
        let _ = awaited.wait_for(|waiting| *waiting > 0).await;
    }

    /// Waits until a read waits for the history.
    async fn read_awaited(&self) {
        let mut reads = self.reads.subscribe();
        // The writer holds the sender, so the wait ends only with the count.
        let _ = reads.wait_for(|waiting| *waiting > 0).await;
    }
}

/// What a running fill gives way to, and what ends its pause.
#[derive(Clone)]
struct BuildPause {
    /// Set only when the comparison needs space held by another operation.
    blocked: Arc<OnceLock<u64>>,
    builds: CollectionGate,
    /// How long the fill still waits for reads.
    reads: ReadsWait,
    writer: Arc<StoreWriter>,
    cancellation: CancellationToken,
}

impl BuildPause {
    /// Whether the fill starts a pause now, for a rebuild or for a read.
    fn due(&self, left: Duration) -> bool {
        self.rebuild_due(left) || self.read_due()
    }

    /// Whether the fill may pause at all: nothing waits for the history, and the server does
    /// not stop.
    fn may_pause(&self) -> bool {
        !self.writer.is_awaited() && !self.cancellation.is_cancelled()
    }

    /// Whether a rebuild of an edited working tree runs or waits, and the fill may pause.
    fn rebuild_due(&self, left: Duration) -> bool {
        !left.is_zero() && self.builds.rebuilds() && self.may_pause()
    }

    /// Whether a read waits or runs, the fill still waits for reads, and it may pause.
    fn read_due(&self) -> bool {
        !self.reads.is_spent() && self.builds.reads_run() && self.may_pause()
    }

    /// Pauses for a rebuild, `left` at most, and then for the reads. Answers what is left of
    /// `left`.
    async fn give_way(&self, left: Duration) -> Duration {
        let left = self.give_way_to_rebuilds(left).await;
        if self.read_due() {
            rift_tracing::traced!(
                component = "history",
                operation = "history.read_wait",
                async move {
                    tokio::select! {
                        biased;
                        () = self.cancellation.cancelled() => {}
                        () = self.writer.awaited() => {}
                        () = self.builds.reads_ended(&self.reads) => {}
                    }
                }
            )
            .await;
        }
        left
    }

    /// Pauses while a rebuild runs or waits, until the gate is calm, `left` at most, and
    /// answers what is left of it.
    async fn give_way_to_rebuilds(&self, left: Duration) -> Duration {
        if !self.rebuild_due(left) {
            return left;
        }
        let started = tokio::time::Instant::now();
        rift_tracing::traced!(
            component = "history",
            operation = "history.build_wait",
            async move {
                tokio::select! {
                    biased;
                    () = self.cancellation.cancelled() => {}
                    () = self.writer.awaited() => {}
                    () = self.builds.calm() => {}
                    () = tokio::time::sleep(left) => {}
                }
            }
        )
        .await;
        left.saturating_sub(started.elapsed())
    }
}

/// The writer task of one store: owns the filler between turns, runs each history pass,
/// and lends the filler to one lane at a time for a fill. Ends when every lane is gone.
///
/// A pass that arrives while a fill has the filler sets `pass_waits` and runs as soon as
/// the filler is back. A lane that stops during its fill ends the fill at the next batch
/// boundary and hands the filler back, so the pass that waits writes with it. A lane that
/// stopped is skipped: its pass is not run, and a turn it never took hands the filler
/// straight back. A filler lost to a panicked batch is taken again from the fill lock.
async fn write_turns(
    mut passes: mpsc::Receiver<StoreRequest>,
    mut fills: mpsc::Receiver<FillRequest>,
    pass_waits: Arc<AtomicBool>,
) {
    let mut filler: Option<StoreFiller> = None;
    let mut waiting: Option<StoreRequest> = None;
    loop {
        let request = if let Some(pass) = waiting.take() {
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
        filler = run_store_request(filler, request).await;
    }
}

async fn run_store_request(
    mut filler: Option<StoreFiller>,
    request: StoreRequest,
) -> Option<StoreFiller> {
    match request {
        StoreRequest::History(PassRequest { work, pass }) => {
            if work.stop.is_cancelled() || pass.answer.is_closed() {
                return filler;
            }
            run_pass(filler.take(), &work, pass).await
        }
        StoreRequest::Prune {
            store,
            keep,
            stop,
            answer,
        } => {
            if stop.is_cancelled() {
                let _ = answer.send(Err(crate::index_management::prune_stopped()));
                return filler;
            }
            if answer.is_closed() {
                return filler;
            }
            let done = blocking(move || {
                let writer = match filler.take() {
                    Some(writer) => Ok(writer),
                    None => crate::index_management::history::prune_writer(&store),
                };
                match writer {
                    Ok(mut writer) => {
                        let result = if stop.is_cancelled() {
                            Err(crate::index_management::prune_stopped())
                        } else {
                            keep(&writer).and_then(|keep| {
                                if stop.is_cancelled() {
                                    Err(crate::index_management::prune_stopped())
                                } else {
                                    crate::index_management::history::trim_with_writer(
                                        keep.as_ref(),
                                        &mut writer,
                                    )
                                }
                            })
                        };
                        (Some(writer), result)
                    }
                    Err(error) => (None, Err(error)),
                }
            })
            .await;
            let (held, result) = done.unwrap_or_else(|| {
                (
                    None,
                    Err(crate::index_management::unavailable(
                        "prune index history",
                        "trim panicked",
                    )),
                )
            });
            let _ = answer.send(result);
            held
        }
    }
}

/// Lends `filler` to the lane that asked with `fill` and waits for it to come back.
/// Answers the filler the lane handed back and the first pass that arrived meanwhile,
/// for which `pass_waits` stayed set until the filler was back.
async fn lend(
    filler: Option<StoreFiller>,
    fill: FillRequest,
    passes: &mut mpsc::Receiver<StoreRequest>,
    pass_waits: &AtomicBool,
) -> (Option<StoreFiller>, Option<StoreRequest>) {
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

/// Runs one history pass with `held`, or with the fill lock when it is free, and answers
/// it; hands the filler back. While another process fills the store, the pass answers
/// what the store holds of the selected history, read through a read connection.
async fn run_pass(
    held: Option<StoreFiller>,
    work: &PassWork,
    pass: HistoryPass,
) -> Option<StoreFiller> {
    let HistoryPass {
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
        let observed = blocking(move || observed_selection(&store, &*open, revisions))
            .await
            .unwrap_or_else(|| Err("the history read panicked".to_owned()));
        let _ = answer.send(observed);
        return None;
    };
    let mut filler = filler;
    let mut resume = None;
    let outcome = loop {
        let Some(mut turn) = (tokio::select! {
            () = work.stop.cancelled() => None,
            turn = AnalysisTurn::acquire() => turn,
        }) else {
            break Err("the history lane stopped".to_owned());
        };
        let pass = work.clone();
        let done = crate::blocking::on_build(&work.pool, move || {
            let outcome = write_pass(
                &mut turn,
                &pass.memory,
                &mut filler,
                &*pass.open,
                (revisions, full),
                resume,
                &|| pass.stop.is_cancelled(),
            );
            (filler, outcome)
        })
        .await;
        let Ok((returned, step)) = done else {
            let _ = answer.send(Err("the history pass panicked".to_owned()));
            return None;
        };
        filler = returned;
        match step {
            Ok(PassStep::Written(count)) => break Ok(count),
            Err(error) => break Err(error),
            Ok(PassStep::Waiting(plan, blocked)) => {
                // Both the worker and the process-wide analysis turn are free.
                // Keep the cursor even for a full sync, which rewrites held commits.
                resume = Some(plan);
                tokio::select! {
                    () = work.stop.cancelled() => break Err("the history lane stopped".to_owned()),
                    () = work.memory.history_ready(Some(blocked)) => {}
                }
            }
        }
    };
    let _ = answer.send(outcome);
    Some(filler)
}

/// One served sync's history pass under the store's fill lock, written without trimming, so
/// the configured window stays the store's retention policy. `revisions` bounds the selected
/// commits in total; absent, the pass selects what the lane is configured for. `full`
/// rewrites every selected commit the store holds.
struct HistoryPass {
    revisions: Option<u64>,
    full: bool,
    answer: oneshot::Sender<Result<usize, String>>,
}

/// Opens the lane's selected history for a pass, at most the given revisions in total.
type AnalysisFactory = Arc<dyn Fn(Option<u64>) -> Result<HistoryAnalysis, RiftError> + Send + Sync>;

impl HistoryLane {
    #[cfg(test)]
    pub(crate) fn prune_is_queued(&self) -> bool {
        self.writer.pass_waits()
    }

    /// The store handle a snapshot attaches.
    pub(crate) const fn stored(&self) -> &StoredHistory {
        &self.stored
    }

    /// Records that a read waits for the history until the answer drops: meanwhile the fill
    /// pauses for no rebuild, waits for no idle server, and rests after no commit.
    pub(crate) fn awaited(&self) -> HistoryReadAwaited {
        self.writer.await_read()
    }

    /// Runs one history pass ahead of waiting fills and answers how many selected
    /// commits the store holds: with `revisions`, never more than that many. The lane
    /// plans its configured fill again afterwards.
    ///
    /// # Errors
    ///
    /// Reports a lane that stopped, another server holding the fill lock, or a failed
    /// plan, analysis, or write.
    pub(crate) async fn sync(
        &self,
        revisions: Option<u64>,
        full: bool,
    ) -> Result<usize, RiftError> {
        let (answer, answered) = oneshot::channel();
        let failed =
            |detail: String| crate::index_management::unavailable("sync index history", detail);
        if self.pass.stop.is_cancelled() {
            return Err(failed("the history lane stopped".to_owned()));
        }
        let _awaited = self.writer.await_history();
        self.writer
            .passes
            .send(StoreRequest::History(PassRequest {
                work: self.pass.clone(),
                pass: HistoryPass {
                    revisions,
                    full,
                    answer,
                },
            }))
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
    /// repository, or the store cannot open. History reads require the store;
    /// each case other than an unversioned workspace is logged.
    #[cfg(test)]
    pub(crate) async fn start(
        root: &Path,
        configuration: &ConfigurationState,
        analyzer_revision: &str,
        (activity, cancellation, gate): (Arc<IdleTracker>, CancellationToken, Option<AnalysisGate>),
    ) -> Option<Self> {
        let (lane, fill) = Self::open_with_owner(
            (
                Arc::new(crate::storage::WorkspaceIdentity::open(root).ok()?),
                &rift_protocol::identity::SymbolNamespace::Local,
            ),
            configuration,
            analyzer_revision,
            (
                (activity, crate::blocking::WorkerLanes::isolated(2).gate),
                cancellation,
                gate,
            ),
        )
        .await?;
        fill.start();
        Some(lane)
    }

    /// Opens one history lane bound to a fixed root and local owner, with the fill that
    /// analyzes its commits held apart: the fill starts when [`HistoryFill::start`] runs.
    /// The fill gives way to the requests and the rebuilds the first pair counts.
    pub(crate) async fn open_with_owner(
        (workspace, owner): (
            Arc<crate::storage::WorkspaceIdentity>,
            &rift_protocol::identity::SymbolNamespace,
        ),
        configuration: &ConfigurationState,
        analyzer_revision: &str,
        ((activity, builds), cancellation, gate): (
            (Arc<IdleTracker>, CollectionGate),
            CancellationToken,
            Option<AnalysisGate>,
        ),
    ) -> Option<(Self, HistoryFill)> {
        let history = configuration.history_configuration();
        if !history.enabled || !configuration.is_accepted() {
            return None;
        }
        let opening = OpenedStore::open_with_owner(
            (workspace, owner),
            configuration,
            &history,
            analyzer_revision,
        );
        let opened = blocking(opening).await??;
        let wake = Arc::new(Notify::new());
        let signal = Arc::clone(&wake);
        let stored = StoredHistory::new(
            opened.store.reader(),
            history.strategy,
            Arc::new(move || signal.notify_one()),
        )
        .with_release_selection(&opened.analysis);
        let progress = stored.progress();
        if let Some(plan) = &opened.plan {
            progress.record_fill_plan(plan, plan.pending().len());
        }
        let writer = StoreWriter::of(&opened.store);
        let store = Arc::new(opened.store);
        let pass = PassWork {
            memory: Arc::clone(&builds.memory),
            pool: builds.pool()?,
            store: Arc::clone(&store),
            open: Arc::clone(&opened.open),
            stop: cancellation.clone(),
        };
        let analysis = Arc::new(opened.analysis);
        builds.memory.history(&analysis);
        let task = HistoryTask {
            first_index: None,
            store,
            analysis,
            writer: Arc::clone(&writer),
            resume: None,
            progress,
            bounds: FillBounds::from_configuration(&history),
            activity,
            builds,
            warned_tags: HashSet::new(),
            warned_past_bound: 0,
            retry: RetryPause::default(),
            gate,
        };
        let fill = HistoryFill {
            task,
            wake: Arc::clone(&wake),
            cancellation,
        };
        Some((
            Self {
                stored,
                pass,
                wake,
                writer,
            },
            fill,
        ))
    }
}

/// The task that analyzes one lane's commits, not yet running: a served workspace starts
/// it with its index supervisor, on the first request that needs the index.
pub(crate) struct HistoryFill {
    task: HistoryTask,
    wake: Arc<Notify>,
    cancellation: CancellationToken,
}

impl HistoryFill {
    /// Leave the workers and the store writer to the first search index.
    pub(crate) fn after_first_write(&mut self, index: crate::validation::FirstIndex) {
        self.task.first_index = Some(index);
    }

    /// Spawns the task that fills the lane's store.
    pub(crate) fn start(self) {
        tokio::spawn(
            rift_tracing::Span::current().instrument(self.task.run(self.wake, self.cancellation)),
        );
    }
}

/// The store and the analysis one lane opened, with the fill plan it met the
/// store with.
struct OpenedStore {
    store: HistoryStore,
    analysis: HistoryAnalysis,
    open: AnalysisFactory,
    plan: Option<FillPlan>,
}

impl OpenedStore {
    /// The blocking open: the repository, the policy, the store, a sweep of
    /// the store files no live server holds, and a first plan against what the
    /// store holds, so the first read already knows how far the fill has got.
    fn open_with_owner(
        (workspace, owner): (
            Arc<crate::storage::WorkspaceIdentity>,
            &rift_protocol::identity::SymbolNamespace,
        ),
        configuration: &ConfigurationState,
        history: &HistoryConfiguration,
        analyzer_revision: &str,
    ) -> impl FnOnce() -> Option<Self> + Send + 'static {
        let root = workspace.path.clone();
        let history = history.clone();
        let revision = owner_store_revision(&root, owner, analyzer_revision, configuration);
        let policy = (
            configuration.source_visibility(),
            configuration.text_inclusion(),
            configuration.language_file_selections(),
        );
        let limits = configuration.index_limits(rift_index::WorkspaceIndexLimits::default());
        move || {
            let revision = revision
                .map_err(|error| open_failed("history.open", &error))
                .ok()?;
            let limits = limits
                .map_err(|error| open_failed("history.open", &error))
                .ok()?;
            let analysis =
                HistoryAnalysis::open(&root, &history, (&policy.0, &policy.1, &policy.2), limits)
                    .map_err(|error| open_failed("history.open", &error))
                    .ok()?;
            workspace
                .check(&root)
                .map_err(|error| open_failed("history.open", &error))
                .ok()?;
            let location = StoreLocation::repository(
                workspace.repository.as_ref()?.common_directory(),
                &revision,
            );
            let open: AnalysisFactory = Arc::new(move |revisions| {
                workspace.check(&root)?;
                let policy = (&policy.0, &policy.1, &policy.2);
                let analysis = HistoryAnalysis::open(&root, &history, policy, limits)?;
                Ok(match revisions {
                    Some(revisions) => analysis.with_selection_bound(revisions),
                    None => analysis,
                })
            });
            let store = HistoryStore::open(&location)
                .map_err(|error| {
                    rift_tracing::warn!(
                        component = "history",
                        operation = "history.open",
                        error = %error,
                        "the history store could not open; symbol history is unavailable"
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
                open,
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
            "the history store could not open; symbol history is unavailable"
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
    first_index: Option<crate::validation::FirstIndex>,
    store: Arc<HistoryStore>,
    analysis: Arc<HistoryAnalysis>,
    writer: Arc<StoreWriter>,
    resume: Option<InterruptedFill>,
    progress: Arc<FillProgress>,
    bounds: FillBounds,
    activity: Arc<IdleTracker>,
    builds: CollectionGate,
    warned_tags: HashSet<String>,
    warned_past_bound: usize,
    retry: RetryPause,
    gate: Option<AnalysisGate>,
}

/// What a new plan cannot read from the store after a handback.
struct InterruptedFill {
    blocked: Option<u64>,
    reads: ReadsWait,
    next: Option<rift_history::ResolvedRevision>,
    build_pause: Duration,
    retries: HashSet<String>,
}

/// When the task last tried the commits whose analysis failed for a reason that can pass.
#[derive(Debug, Default)]
struct RetryPause {
    last: Option<Retry>,
}

/// One round over the failed commits.
#[derive(Debug)]
struct Retry {
    at: Instant,
    /// How long the next round waits while the packs stay as they are.
    pause: Duration,
    packs: Option<SystemTime>,
}

impl RetryPause {
    /// Whether the failed commits are tried at `now`, with Git's pack folder last changed at
    /// `packs`; notes the round when they are. The pause doubles with each round over
    /// unchanged packs, and starts again when they changed.
    fn due(&mut self, now: Instant, packs: Option<SystemTime>) -> bool {
        let pause = match &self.last {
            Some(last) if last.packs == packs => {
                if now.saturating_duration_since(last.at) < last.pause {
                    return false;
                }
                last.pause.saturating_mul(2).min(RETRY_PAUSE_MAX)
            }
            _ => REPLAN_INTERVAL,
        };
        self.last = Some(Retry {
            at: now,
            pause,
            packs,
        });
        true
    }
}

/// When a pack last joined or left the repository at `common_directory`: a fetch into a
/// clone that holds not every object writes one.
fn packs_changed(common_directory: &Path) -> Option<SystemTime> {
    std::fs::metadata(common_directory.join("objects/pack"))
        .and_then(|folder| folder.modified())
        .ok()
}

impl HistoryTask {
    /// Fills, then rests until a read wakes the task, the replan interval
    /// passes, or the server stops.
    ///
    /// # Cancel safety
    ///
    /// The task ends once `cancellation` fires: at its next await while it rests or waits
    /// for the filler, and at the next batch boundary while it fills, after it handed the
    /// filler back. A commit already parsing on a blocking thread stops before its next
    /// changed file.
    async fn run(mut self, wake: Arc<Notify>, cancellation: CancellationToken) {
        if let Some(index) = self.first_index.take() {
            // A read in any checkout sharing this store ends the wait. A sync
            // runs its own pass on the writer and needs no background fill.
            tokio::select! {
                biased;
                () = cancellation.cancelled() => return,
                () = self.writer.read_awaited() => {}
                () = index.written() => {}
            }
        }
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
            if let Some(resume) = &self.resume {
                let started = tokio::time::Instant::now();
                tokio::select! {
                    () = cancellation.cancelled() => return,
                    () = self.builds.memory.history_ready(resume.blocked) => {}
                }
                resume.reads.spend(started.elapsed());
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
        let resume = self.resume.take();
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
                    .map(|plan| (plan, packs_changed(&analysis.common_directory())))
            });
            (filler, plan)
        })
        .await;
        let (filler, plan) = planned?;
        let (mut plan, packs) = match plan {
            Ok(planned) => planned,
            Err(error) => {
                fill_failed(&error);
                return Some(filler);
            }
        };
        if plan.pending().len() > plan.owed() && !self.retry.due(Instant::now(), packs) {
            plan.retain_retries(|pending| {
                resume
                    .as_ref()
                    .is_some_and(|held| held.retries.contains(&pending.revision().commit_id()))
            });
        }
        self.record_releases(&plan);
        self.progress.record_fill_plan(&plan, plan.owed());
        // A plan that owes nothing is the steady state of every later fill: only a fill
        // with commits to write records its start, and `fill_planned` its end.
        let pending = plan.pending().len();
        if plan.owed() > 0 {
            rift_tracing::info!(
                component = "history",
                operation = "history.fill",
                pending,
                phase = "start",
                "history fill started"
            );
        }
        self.fill_planned(filler, &plan, cancellation, resume).await
    }

    /// Records how far another server's fill has got, planning through a read
    /// connection while that server's task holds the fill lock.
    async fn observe(&self) {
        let store = Arc::clone(&self.store);
        let analysis = Arc::clone(&self.analysis);
        match blocking(move || observed_plan(&store, &analysis)).await {
            Some(Ok(plan)) => self.progress.record_fill_plan(&plan, plan.owed()),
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
        &mut self,
        mut filler: StoreFiller,
        plan: &FillPlan,
        cancellation: &CancellationToken,
        resume: Option<InterruptedFill>,
    ) -> Option<StoreFiller> {
        let mut pending = plan.pending();
        let mut left = resume
            .as_ref()
            .filter(|held| held.next.as_ref() == pending.first().map(PendingCommit::revision))
            .map_or(self.bounds.build_pause, |held| held.build_pause);
        let mut carried: Option<AnalyzedCommit> = None;
        let pause = BuildPause {
            blocked: Arc::default(),
            builds: self.builds.clone(),
            reads: resume.map_or_else(|| ReadsWait::new(self.bounds.reads_wait), |held| held.reads),
            writer: Arc::clone(&self.writer),
            cancellation: cancellation.clone(),
        };
        let mut written = 0_usize;
        loop {
            if self.hands_back(&pause, left, pending, carried.as_ref()) {
                return Some(filler);
            }
            let settled = self.activity.settled(self.bounds.idle_wait);
            // A read that waits for the history keeps the server from being idle itself.
            let read_awaited = self.writer.read_awaited();
            rift_tracing::traced!(
                component = "history",
                operation = "history.idle_wait",
                async move {
                    tokio::select! {
                        () = cancellation.cancelled() => {}
                        () = read_awaited => {}
                        _ = settled => {}
                    }
                }
            )
            .await;
            left = pause.give_way(left).await;
            let turn = tokio::select! {
                () = cancellation.cancelled() => return Some(filler),
                turn = pause.builds.memory.history_batch() => turn,
            };
            if self.hands_back(&pause, left, pending, carried.as_ref()) {
                return Some(filler);
            }
            let single = turn.is_some();
            if single {
                rift_tracing::debug!(
                    component = "history",
                    operation = "history.batch",
                    memory_bytes = rift_tracing::server_memory_bytes(),
                    heap_bytes = rift_tracing::live_heap_bytes(),
                    "history limited to one commit under memory pressure"
                );
            }
            let first = carried.take();
            let (task, remaining, pause, left) = (&*self, &mut pending, &pause, &mut left);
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
                    task.fill_batch(filler, first, remaining, (pause, left), single)
                        .await
                }
            )
            .await?;
            drop(turn);
            filler = batch.filler;
            carried = batch.carried;
            written = written.saturating_add(batch.written);
            match batch.outcome {
                BatchOutcome::Written => {}
                BatchOutcome::Drained => break,
                BatchOutcome::Ended => return Some(filler),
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
            self.progress.record_trimmed();
        }
        if plan.owed() > 0 || written > 0 {
            let selected = plan.pending().len() + plan.left_failed();
            fill_finished(written, selected.saturating_sub(written));
        }
        Some(filler)
    }

    /// Hand back the writer on stop, for a sync, or while another operation needs memory.
    fn hands_back(
        &mut self,
        pause: &BuildPause,
        left: Duration,
        pending: &[PendingCommit],
        carried: Option<&AnalyzedCommit>,
    ) -> bool {
        if pause.cancellation.is_cancelled() {
            return true;
        }
        let busy = pause.blocked.get().is_some() || self.builds.memory.blocks_history();
        if busy {
            self.analysis.clear_objects();
        }
        let give_way = busy || self.writer.pass_waits();
        if give_way {
            // Failed commits come last. A retry already written keeps its
            // backoff. An overflow from the last batch still needs writing.
            let retries = pending
                .iter()
                .rev()
                .take_while(|commit| commit.failure().is_some())
                .map(|commit| commit.revision().commit_id())
                .chain(carried.map(|commit| commit.record().id.clone()))
                .collect();
            self.resume = Some(InterruptedFill {
                blocked: pause.blocked.get().copied(),
                reads: pause.reads.clone(),
                next: pending.first().map(PendingCommit::revision).cloned(),
                build_pause: left,
                retries,
            });
        }
        give_way
    }

    /// Analyzes and writes one batch, starting at the commit `carried` over from the last
    /// one. Answers the filler back with the commit that overflowed the batch, or `None`
    /// when a blocking step panicked with the filler.
    async fn fill_batch(
        &self,
        filler: StoreFiller,
        carried: Option<AnalyzedCommit>,
        pending: &mut &[PendingCommit],
        pause: (&BuildPause, &mut Duration),
        single: bool,
    ) -> Option<FilledBatch> {
        let NextBatch {
            analyzed,
            failed,
            carried,
            ended,
        } = self.next_batch(carried, pending, pause, single).await;
        if analyzed.is_empty() && failed.is_empty() {
            // Commits that failed again as before leave a batch empty with others pending.
            let outcome = if ended {
                BatchOutcome::Ended
            } else if pending.is_empty() {
                BatchOutcome::Drained
            } else {
                BatchOutcome::Written
            };
            return Some(FilledBatch {
                filler,
                carried,
                written: 0,
                outcome,
            });
        }
        let records: Vec<_> = analyzed
            .into_iter()
            .map(AnalyzedCommit::into_record)
            .collect();
        let analyzed_commits = records.len();
        let tried_commits = analyzed_commits.saturating_add(failed.len());
        let parent = rift_tracing::Span::current();
        let (filler, written) = blocking(move || {
            let mut filler = filler;
            let written = rift_tracing::traced!(
                parent: &parent,
                component = "history",
                operation = "history.write",
                { write_tried(&mut filler, &records, &failed) }
            );
            (filler, written)
        })
        .await?;
        let outcome = match written {
            Ok(()) => {
                self.progress.record_written(tried_commits);
                if ended {
                    BatchOutcome::Ended
                } else {
                    BatchOutcome::Written
                }
            }
            Err(error) => {
                fill_failed(&error.to_string());
                BatchOutcome::Ended
            }
        };
        Some(FilledBatch {
            filler,
            carried,
            written: analyzed_commits,
            outcome,
        })
    }

    /// Analyzes pending commits into one batch: the commit `carried` over
    /// from the last batch first, then more while the batch bounds admit
    /// them. The commit that overflows the bounds is answered back, to open
    /// the next batch. A commit whose analysis failed joins the batch with its reason, and
    /// the batch goes on.
    ///
    /// Before each commit, and before each file of one, the task gives way to rebuilds of
    /// edited working trees, for what is `left` of the commit's pause, and to reads. A batch
    /// that paused between two commits ends there: its commits are written, and a stop during
    /// a later pause does not lose their analysis.
    async fn next_batch(
        &self,
        carried: Option<AnalyzedCommit>,
        pending: &mut &[PendingCommit],
        (pause, left): (&BuildPause, &mut Duration),
        single: bool,
    ) -> NextBatch {
        let mut batch = NextBatch {
            analyzed: carried.into_iter().collect(),
            ..NextBatch::default()
        };
        let mut bytes: u64 = batch
            .analyzed
            .iter()
            .map(AnalyzedCommit::parsed_bytes)
            .sum();
        let mut failures = 0;
        while failures < self.bounds.commits_max {
            // A whole commit is the minimum. Under pressure never analyze a
            // second one to find out whether it fits, even after a failed retry.
            if (!batch.analyzed.is_empty() || failures > 0)
                && (single || self.builds.memory.under_pressure())
            {
                break;
            }
            let Some((next, rest)) = pending.split_first() else {
                break;
            };
            let is_empty = batch.analyzed.is_empty() && batch.failed.is_empty();
            if !is_empty && pause.due(*left) {
                *left = pause.give_way(*left).await;
                break;
            }
            match self.analyze(next, (pause, *left)).await {
                TriedCommit::Paused => {
                    // This commit is still pending. Keep what remains of its pause.
                    if single
                        || pause.blocked.get().is_some()
                        || self.builds.memory.blocks_history()
                    {
                        break;
                    }
                    *left = pause.give_way(*left).await;
                    continue;
                }
                TriedCommit::Analyzed(analyzed) => {
                    let parsed = analyzed.parsed_bytes();
                    if self.bounds.admits(batch.analyzed.len(), bytes, parsed) {
                        bytes = bytes.saturating_add(parsed);
                        batch.analyzed.push(*analyzed);
                    } else {
                        batch.carried = Some(*analyzed);
                    }
                }
                TriedCommit::Failed(failed) => {
                    failures += 1;
                    batch.failed.extend(news_of(next, *failed));
                }
                TriedCommit::Ended => {
                    batch.ended = true;
                    break;
                }
            }
            *pending = rest;
            *left = self.bounds.build_pause;
            if batch.carried.is_some() {
                break;
            }
        }
        batch
    }

    /// Analyzes one commit on the pool. Returns the worker and the analysis turn
    /// before the caller waits for a rebuild or a read.
    async fn analyze(
        &self,
        pending: &PendingCommit,
        (pause, left): (&BuildPause, Duration),
    ) -> TriedCommit {
        let analysis = Arc::clone(&self.analysis);
        let commit = pending.clone();
        let pause = pause.clone();
        let gate = self.gate.clone();
        let parent = rift_tracing::Span::current();
        let Some(pool) = self.builds.pool() else {
            return TriedCommit::Ended;
        };
        let Some(mut turn) = (tokio::select! {
            () = pause.cancellation.cancelled() => None,
            turn = AnalysisTurn::acquire() => turn,
        }) else {
            return TriedCommit::Ended;
        };
        let tried = crate::blocking::on_build(&pool, move || {
            if pause.cancellation.is_cancelled() {
                return Ok(TriedCommit::Ended);
            }
            if let Some(gate) = gate {
                gate();
            }
            // A capture can start after this pass enters the queue.
            // Never start beside a conflicting reservation. Once started,
            // a read can only interrupt this commit while its wait remains.
            if pause.builds.memory.blocks_history() {
                return Ok(TriedCommit::Paused);
            }
            let started = Instant::now();
            let wait_for_reads = !pause.reads.is_spent();
            let paused = AtomicBool::new(false);
            let stopped = || {
                if paused.load(Ordering::Relaxed) || pause.cancellation.is_cancelled() {
                    return true;
                }
                if pause.rebuild_due(left) {
                    paused.store(true, Ordering::Relaxed);
                    return true;
                }
                if wait_for_reads && (pause.read_due() || pause.builds.memory.blocks_history()) {
                    // A short read can end before the worker returns. Charge
                    // the lost work once, even if several parsers see it.
                    if !paused.swap(true, Ordering::Relaxed) {
                        pause.reads.spend(started.elapsed());
                    }
                    return true;
                }
                false
            };
            let analyzed = rift_tracing::traced!(
                parent: &parent,
                component = "history",
                operation = "history.analyze",
                {
                    let charge = pause.builds.memory.history_comparison(&pause.blocked);
                    analysis.analyze_on_turn(&mut turn, &commit, &charge, &stopped)
                }
            );
            match analyzed {
                Ok(Some(analyzed)) => Ok(TriedCommit::Analyzed(Box::new(analyzed))),
                Ok(None) if paused.load(Ordering::Relaxed) => Ok(TriedCommit::Paused),
                Ok(None) => {
                    analysis.clear_objects();
                    Ok(TriedCommit::Ended)
                }
                Err(_) if pause.blocked.get().is_some() => Ok(TriedCommit::Paused),
                Err(error) => TriedCommit::failed(&analysis, &commit, Some(&error)),
            }
        })
        .await;
        let tried = if let Ok(tried) = tried {
            Some(tried)
        } else {
            // The thread panicked with this commit, which says nothing about the others.
            let analysis = Arc::clone(&self.analysis);
            let commit = pending.clone();
            let failed = blocking(move || TriedCommit::failed(&analysis, &commit, None));
            failed.await
        };
        let tried = tried.unwrap_or(Ok(TriedCommit::Ended));
        tried.unwrap_or_else(|error| {
            fill_failed(&error.to_string());
            TriedCommit::Ended
        })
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
            rift_tracing::warn!(
                component = "history",
                operation = "history.plan",
                releases = past_bound,
                "the release patterns select more releases than max_revisions, so the history \
                 store keeps the newest"
            );
        }
        self.warned_past_bound = past_bound;
    }
}

/// What came of one commit's analysis.
enum TriedCommit {
    /// The worker gave way before the commit was complete.
    Paused,
    /// The rows the commit writes.
    Analyzed(Box<AnalyzedCommit>),
    /// The analysis failed for a reason of this commit's own.
    Failed(Box<UnanalyzedCommit>),
    /// The fill ends: the server stops, or the repository cannot be opened, which was
    /// logged.
    Ended,
}

impl TriedCommit {
    /// The commit whose analysis ended with `error`, or with a panic when that is absent.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the repository cannot be opened.
    fn failed(
        analysis: &HistoryAnalysis,
        pending: &PendingCommit,
        error: Option<&RiftError>,
    ) -> Result<Self, RiftError> {
        let failed = analysis.unanalyzed(pending, error)?;
        Ok(Self::Failed(Box::new(failed)))
    }
}

/// The commits one batch writes.
#[derive(Default)]
struct NextBatch {
    analyzed: Vec<AnalyzedCommit>,
    /// The commits whose analysis failed for a reason the store does not hold yet.
    failed: Vec<UnanalyzedCommit>,
    /// The commit that overflowed the batch bounds.
    carried: Option<AnalyzedCommit>,
    /// Whether the fill ends with this batch.
    ended: bool,
}

/// One written batch: the filler back, the commit that overflowed the batch bounds, how
/// many analyzed commits it wrote, and what the batch did.
struct FilledBatch {
    filler: StoreFiller,
    carried: Option<AnalyzedCommit>,
    written: usize,
    outcome: BatchOutcome,
}

/// What one batch did.
enum BatchOutcome {
    /// The batch committed what it had to write, and the fill goes on.
    Written,
    /// No pending commit was left to analyze, so nothing was written.
    Drained,
    /// The fill ends here: the server stops, or the store refused the batch or the
    /// repository could not be opened, which was logged.
    Ended,
}

/// Writes the commits of one batch: the analyzed ones, and the reasons of the failed ones.
fn write_tried(
    filler: &mut StoreFiller,
    analyzed: &[CommitRecord],
    failed: &[UnanalyzedCommit],
) -> Result<(), RiftError> {
    if !analyzed.is_empty() {
        filler.write_batch(analyzed)?;
    }
    if !failed.is_empty() {
        filler.write_unanalyzed(failed)?;
    }
    Ok(())
}

/// Logs that `failed`, the analysis of `pending`, failed, and answers it for the store.
/// `None` when the store already holds the same reason: a commit that keeps failing is
/// neither logged nor written again.
fn news_of(pending: &PendingCommit, failed: UnanalyzedCommit) -> Option<UnanalyzedCommit> {
    if pending.failure() == Some(&failed.failure) {
        return None;
    }
    rift_tracing::warn!(
        component = "history",
        operation = "history.analyze",
        outcome = "error",
        commit = failed.id.as_str(),
        reason = failed.failure.reason.as_str(),
        lasting = failed.failure.lasting,
        "a commit could not be analyzed; the history goes on without its changes"
    );
    Some(failed)
}

/// Records in the store that the analysis of `pending` ended with `error`, so a sync goes on
/// with the other commits.
///
/// # Errors
///
/// Returns [`RiftError`] when the repository cannot be opened, or the store refuses the
/// write.
pub(crate) fn record_unanalyzed(
    filler: &mut StoreFiller,
    analysis: &HistoryAnalysis,
    pending: &PendingCommit,
    error: &RiftError,
) -> Result<(), RiftError> {
    match news_of(pending, analysis.unanalyzed(pending, Some(error))?) {
        Some(failed) => filler.write_unanalyzed(&[failed]),
        None => Ok(()),
    }
}

/// Logs the end of a fill that wrote `written` commits and could not analyze `unanalyzed`.
fn fill_finished(written: usize, unanalyzed: usize) {
    if unanalyzed == 0 {
        rift_tracing::info!(
            component = "history",
            operation = "history.fill",
            written,
            outcome = "ok",
            "history fill finished"
        );
    } else {
        rift_tracing::warn!(
            component = "history",
            operation = "history.fill",
            written,
            unanalyzed,
            outcome = "partial",
            "history fill finished without some commits"
        );
    }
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

struct PassPlan {
    analysis: HistoryAnalysis,
    plan: FillPlan,
    next: usize,
}

enum PassStep {
    Written(usize),
    Waiting(Box<PassPlan>, u64),
}

/// Plans the selected history against what `filler` holds, writes each owed commit in a
/// transaction of its own, and answers how many selected commits the store then holds
/// analyzed.
fn write_pass(
    turn: &mut AnalysisTurn,
    memory: &Arc<crate::memory::MemoryBudget>,
    filler: &mut StoreFiller,
    open: &(dyn Fn(Option<u64>) -> Result<HistoryAnalysis, RiftError> + Send + Sync),
    (revisions, full): (Option<u64>, bool),
    resume: Option<Box<PassPlan>>,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<PassStep, String> {
    if cancelled() {
        return Err("the history lane stopped".to_owned());
    }
    let mut pass = if let Some(pass) = resume {
        pass
    } else {
        let analysis = open(revisions).map_err(|error| error.to_string())?;
        let held = if full {
            std::collections::HashMap::new()
        } else {
            filler.held().map_err(|error| error.to_string())?
        };
        let plan = analysis.plan(&held).map_err(|error| error.to_string())?;
        Box::new(PassPlan {
            analysis,
            plan,
            next: 0,
        })
    };
    while let Some(pending) = pass.plan.pending().get(pass.next) {
        if cancelled() {
            break;
        }
        let blocked = OnceLock::new();
        let charge = memory.history_comparison(&blocked);
        match pass
            .analysis
            .analyze_on_turn(turn, pending, &charge, cancelled)
        {
            Ok(Some(analyzed)) => {
                filler
                    .write_batch(&[analyzed.into_record()])
                    .map_err(|error| error.to_string())?;
                crate::metrics::HISTORY_REVISIONS.add(1);
            }
            Ok(None) => break,
            Err(error) => {
                if let Some(&wait) = blocked.get() {
                    pass.analysis.clear_objects();
                    return Ok(PassStep::Waiting(pass, wait));
                }
                record_unanalyzed(filler, &pass.analysis, pending, &error)
                    .map_err(|error| error.to_string())?;
            }
        }
        pass.next += 1;
    }
    let held = filler.held().map_err(|error| error.to_string())?;
    Ok(PassStep::Written(selected_held(&pass.plan, &held)))
}

/// How many selected commits the store holds analyzed, read through a read
/// connection while another server's task holds the fill lock.
fn observed_selection(
    store: &HistoryStore,
    open: &(dyn Fn(Option<u64>) -> Result<HistoryAnalysis, RiftError> + Send + Sync),
    revisions: Option<u64>,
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

/// The commits `plan` selects that `held` names as analyzed.
fn selected_held(plan: &FillPlan, held: &HashMap<String, HeldCommit>) -> usize {
    plan.keep()
        .iter()
        .filter_map(|id| held.get(id))
        .filter(|held| held.failure.is_none())
        .count()
}

/// Runs `work` on the runtime's blocking threads; `None` when it panicked,
/// which is logged.
async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let span = rift_tracing::Span::current();
    match tokio::task::spawn_blocking(move || span.in_scope(work)).await {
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
}
