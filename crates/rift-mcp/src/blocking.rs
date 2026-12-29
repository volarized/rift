//! The worker lanes of a process: reads and request control steps on one, collection on
//! another, so a read never waits behind an index build, and background checks on a third, so
//! an index build never waits behind a check.

use std::marker::PhantomData;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use rayon::{ThreadPool, ThreadPoolBuilder};
use rift_error::{RiftError, errors};
use rift_index::repository_generation::WorkCapacity;
use rift_protocol::configuration::{SERVER_NUM_WORKERS_MAX, ServerConfiguration};
use rift_search::sparql::QueryCancellation;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::collection_gate::CollectionGate;
use crate::metrics::SCOPE;

/// Stack bytes of one pool thread. Name lookups at their depth limits take 192 KiB in a release
/// build; this leaves a debug build, with its larger frames, forty times that. The memory is
/// committed only as touched.
pub(crate) const WORKER_STACK_BYTES: usize = 8 * 1024 * 1024;

/// One admitted blocking operation's worker permit, recorded under its lane's lock.
pub(crate) type WorkerPermit = rift_tracing::Held<tokio::sync::OwnedSemaphorePermit>;

/// Why a worker permit wait ended without the permit: the semaphore closed, which records
/// the wait `refused`, or the queue timeout passed, which records it `timeout`.
enum WorkerAdmission {
    Closed(tokio::sync::AcquireError),
    TimedOut,
}

impl WorkerAdmission {
    /// What the caller reads: a spent queue timeout names its `queue_timeout_ms`.
    fn refusal(self, operation: &'static str, queue_timeout_ms: u64) -> RiftError {
        match self {
            Self::Closed(closed) => errors::server::read_task()
                .operation(operation)
                .detail(closed.to_string())
                .error(),
            Self::TimedOut => {
                rift_tracing::publish_in_flight("worker_queue_timeout");
                errors::server::read_capacity_timeout()
                    .operation(operation)
                    .timeout_ms(queue_timeout_ms)
                    .error()
            }
        }
    }
}

/// `worker_pool.permit.count`: each lane's worker permits, by `worker_pool.lane` = `read`
/// or `collection` and `worker_pool.permit.state` = `available` or `used`, read when the
/// meter collects.
static WORKER_PERMIT_COUNT: rift_tracing::ObservableUpDownCounter<2> =
    rift_tracing::ObservableUpDownCounter::declare(
        SCOPE,
        "worker_pool.permit.count",
        "{permit}",
        &["worker_pool.lane", "worker_pool.permit.state"],
    );

// Each retained workspace owns two databases whose sizes and queues are observed (index,
// metrics) and one set of worker lanes; the observation bound holds them all.
const _: () = assert!(
    rift_tracing::OBSERVATIONS_MAX as u64
        >= 3 * rift_protocol::configuration::SERVER_WORKSPACES_MAX
);

/// What sets one lane apart: its metric label, the lock its permit is recorded under, and
/// the name of its pool's threads.
pub(crate) trait LaneKind: Send + Sync + 'static {
    /// The `worker_pool.lane` label of the lane's permit readings.
    const LABEL: &'static str;
    /// The lock a permit of the lane is recorded under, waits and holds alike.
    const LOCK: &'static str;
    /// The prefix of the lane's pool thread names.
    const THREAD: &'static str;
    /// The operation a refused pool build names.
    const POOL: &'static str;
}

tokio::task_local! {
    /// Fires when the client stops waiting for the request this task answers.
    static REQUEST_ENDED: CancellationToken;
    /// Set while this task adds to an answer it has begun, see [`completing_answer`].
    static ANSWER_BEGUN: ();
    /// The waits for a worker the answer of this task is in, see [`answered_by`].
    static WORKER_WAITS: Arc<AtomicUsize>;
}

/// What an answer was doing when its time ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Late {
    /// A read of it waited for a worker, and every worker was busy.
    Queued,
    /// Its reads were running.
    Working,
}

/// Runs `answer` until `deadline`, and tells past it what the answer was doing. Within another
/// such answer, both tell the same.
pub(crate) async fn answered_by<Output>(
    deadline: tokio::time::Instant,
    answer: impl Future<Output = Output>,
) -> Result<Output, Late> {
    let waits = WORKER_WAITS.try_with(Arc::clone).unwrap_or_default();
    let mut answer = std::pin::pin!(WORKER_WAITS.scope(Arc::clone(&waits), answer));
    tokio::select! {
        biased;
        output = &mut answer => Ok(output),
        () = tokio::time::sleep_until(deadline) => Err(match waits.load(Ordering::Relaxed) {
            0 => Late::Working,
            _ => Late::Queued,
        }),
    }
}

/// One wait for a worker, counted for [`answered_by`] until it ends or is dropped.
struct WorkerWait(Option<Arc<AtomicUsize>>);

impl WorkerWait {
    fn begin() -> Self {
        let waits = WORKER_WAITS.try_with(Arc::clone).ok();
        if let Some(waits) = &waits {
            waits.fetch_add(1, Ordering::Relaxed);
        }
        Self(waits)
    }
}

impl Drop for WorkerWait {
    fn drop(&mut self) {
        if let Some(waits) = &self.0 {
            waits.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

/// Runs `answer`, the answer to one request whose client stops waiting when `ended` fires.
/// The MCP library leaves the answering task running then, so the reads that
/// [`Lane::run_while_awaited`] starts inside `answer` look at `ended` themselves.
pub(crate) async fn answering<Output>(
    ended: CancellationToken,
    answer: impl Future<Output = Output>,
) -> Output {
    REQUEST_ENDED.scope(ended, answer).await
}

/// Runs `reads`, which add to an answer that has begun and would lack what they find. Each of
/// them waits for its worker until its turn or until the client stops waiting, however long
/// that takes: the queue timeout bounds the admission of a request alone.
pub(crate) async fn completing_answer<Output>(reads: impl Future<Output = Output>) -> Output {
    ANSWER_BEGUN.scope((), reads).await
}

/// Whether this task adds to an answer it has begun, see [`completing_answer`].
fn completes_answer() -> bool {
    ANSWER_BEGUN.try_with(|()| ()).is_ok()
}

/// Longest wait for an answer that ran past its deadline to cancel what it forwarded.
const CANCELLATION_MAX: Duration = Duration::from_secs(1);

/// Runs `answer` until `deadline`, and answers `None` past it. The answer then ends as if its
/// client had stopped waiting: each request it forwarded is cancelled on its server, which a
/// dropped future would not do, and its own reads stop.
pub(crate) async fn answering_until<Output>(
    deadline: tokio::time::Instant,
    answer: impl Future<Output = Output>,
) -> Option<Output> {
    let ended = REQUEST_ENDED
        .try_with(CancellationToken::child_token)
        .unwrap_or_default();
    let mut answer = std::pin::pin!(answering(ended.clone(), answer));
    tokio::select! {
        biased;
        output = &mut answer => return Some(output),
        () = tokio::time::sleep_until(deadline) => ended.cancel(),
    }
    let _ = tokio::time::timeout(CANCELLATION_MAX, answer).await;
    None
}

/// Waits until the client stops waiting for the request this task answers, see
/// [`answering`]. Outside a request it waits for ever.
pub(crate) async fn request_ended() {
    match REQUEST_ENDED.try_with(CancellationToken::clone) {
        Ok(ended) => ended.cancelled().await,
        Err(_) => std::future::pending().await,
    }
}

/// Reads and the control steps of a request.
#[derive(Debug)]
pub(crate) enum Read {}

/// Index collection and publication.
#[derive(Debug)]
pub(crate) enum Collection {}

/// Background checks of a whole workspace.
#[derive(Debug)]
pub(crate) enum Validation {}

impl LaneKind for Read {
    const LABEL: &'static str = "read";
    const LOCK: &'static str = "worker.read";
    const THREAD: &'static str = "rift-read";
    const POOL: &'static str = "read worker pool";
}

impl LaneKind for Collection {
    const LABEL: &'static str = "collection";
    const LOCK: &'static str = "worker.collection";
    const THREAD: &'static str = "rift-index";
    const POOL: &'static str = "index worker pool";
}

impl LaneKind for Validation {
    const LABEL: &'static str = "validation";
    const LOCK: &'static str = "worker.validation";
    const THREAD: &'static str = "rift-validate";
    const POOL: &'static str = "validation worker pool";
}

/// The lane reads and request control steps run on.
pub(crate) type ReadLane = Lane<Read>;

/// The lane index collection runs on.
pub(crate) type CollectionLane = Lane<Collection>;

/// The lane background checks run on.
pub(crate) type ValidationLane = Lane<Validation>;

/// Bounded Tokio acceptance for one kind of blocking work: `num_workers` permits and a
/// pool of as many threads, apart from every other lane's.
pub(crate) struct Lane<Kind> {
    pub(crate) operations: Arc<Semaphore>,
    /// The bound of one wait for a permit, shared by every lane: a running server takes
    /// over another value.
    queue_timeout_ms: Arc<AtomicU64>,
    pub(crate) rayon_pool: Arc<ThreadPool>,
    /// The collection gate a wait for one of the lane's permits withholds turns from, and
    /// which counts the runs that answer a request: the read lane's, none on the collection
    /// lane.
    withholds: Option<CollectionGate>,
    kind: PhantomData<fn() -> Kind>,
}

impl<Kind> Clone for Lane<Kind> {
    fn clone(&self) -> Self {
        Self {
            operations: Arc::clone(&self.operations),
            queue_timeout_ms: Arc::clone(&self.queue_timeout_ms),
            rayon_pool: Arc::clone(&self.rayon_pool),
            withholds: self.withholds.clone(),
            kind: PhantomData,
        }
    }
}

impl<Kind: LaneKind> std::fmt::Debug for Lane<Kind> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Lane")
            .field("lane", &Kind::LABEL)
            .field("available", &self.operations.available_permits())
            .field("queue_timeout_ms", &self.queue_timeout_ms())
            .finish_non_exhaustive()
    }
}

impl<Kind: LaneKind> Lane<Kind> {
    fn new(
        workers: usize,
        queue_timeout_ms: Arc<AtomicU64>,
        withholds: Option<CollectionGate>,
    ) -> Result<Self, RiftError> {
        let rayon_pool = ThreadPoolBuilder::new()
            .num_threads(workers)
            .thread_name(|index| format!("{}-{index}", Kind::THREAD))
            .stack_size(WORKER_STACK_BYTES)
            .build()
            .map_err(|error| {
                errors::server::read_task()
                    .operation(Kind::POOL)
                    .detail(error.to_string())
                    .error()
            })?;
        Ok(Self {
            operations: Arc::new(Semaphore::new(workers)),
            queue_timeout_ms,
            rayon_pool: Arc::new(rayon_pool),
            withholds,
            kind: PhantomData,
        })
    }

    /// The bound of one wait for a permit, in milliseconds.
    pub(crate) fn queue_timeout_ms(&self) -> u64 {
        self.queue_timeout_ms.load(Ordering::Relaxed)
    }

    /// Runs one blocking operation after queued, bounded acceptance.
    pub(crate) async fn run<Output>(
        &self,
        operation: &'static str,
        work: impl FnOnce() -> Result<Output, RiftError> + Send + 'static,
    ) -> Result<Output, RiftError>
    where
        Output: Send + 'static,
    {
        self.run_with_cancellation(operation, CancellationToken::new(), move |_| work())
            .await
    }

    /// Runs one operation for its caller alone. The token `work` receives fires when the
    /// caller drops this future or its request ends, see [`answering`], and `work` looks at
    /// it to stop early and free its permit.
    ///
    /// `work` must not look at the token while it fills a value other callers share, such as
    /// a `OnceLock`: they wait for that value.
    pub(crate) async fn run_while_awaited<Output>(
        &self,
        operation: &'static str,
        work: impl FnOnce(&CancellationToken) -> Result<Output, RiftError> + Send + 'static,
    ) -> Result<Output, RiftError>
    where
        Output: Send + 'static,
    {
        self.run_prepared_while_awaited(operation, || {}, work)
            .await
    }

    /// As [`Self::run_while_awaited`], for work that ends at `end` too, the deadline of its
    /// request: `work` is told through its token, and the caller is refused.
    pub(crate) async fn run_until<Output>(
        &self,
        end: tokio::time::Instant,
        operation: &'static str,
        work: impl FnOnce(&CancellationToken) -> Result<Output, RiftError> + Send + 'static,
    ) -> Result<Output, RiftError>
    where
        Output: Send + 'static,
    {
        tokio::time::timeout_at(end, self.run_while_awaited(operation, work))
            .await
            .unwrap_or_else(|_elapsed| {
                errors::server::read_unavailable()
                    .operation(operation)
                    .detail("it ran past `[server] readiness_timeout`")
                    .fail()
            })
    }

    /// As [`Self::run_while_awaited`], with `prepare` ahead of `work`: it fills the values
    /// `work` shares with other callers, and can take long the first time.
    ///
    /// `prepare` runs under the operation's permit on a thread outside the lane's pool. A
    /// thread of the pool that waits for a part of its own work, as a capture does, takes
    /// on whole operations meanwhile and goes on once they end. So a long one there holds up
    /// reads that ask for nothing it builds.
    pub(crate) async fn run_prepared_while_awaited<Output>(
        &self,
        operation: &'static str,
        prepare: impl FnOnce() + Send + 'static,
        work: impl FnOnce(&CancellationToken) -> Result<Output, RiftError> + Send + 'static,
    ) -> Result<Output, RiftError>
    where
        Output: Send + 'static,
    {
        let awaited = REQUEST_ENDED
            .try_with(CancellationToken::child_token)
            .unwrap_or_default();
        let _ends_with_the_caller = awaited.clone().drop_guard();
        self.run_on_blocking_thread(operation, awaited, move |token, pool| {
            prepare();
            let parent = rift_tracing::Span::current();
            pool.install(move || parent.in_scope(|| work(token)))
        })
        .await
    }

    /// Waits for one of the lane's permits for `operation`, by the queue timeout, or until
    /// `cancellation`. A read that adds to a begun answer waits until its turn or the end of
    /// its request instead of the queue timeout, see [`completing_answer`].
    ///
    /// The wait is recorded as the lane's lock, so a contended wait names that operation
    /// and the operation of the same lane that holds the oldest permit, and a held permit
    /// stays in the table of operations in flight until it drops. A wait that reaches the
    /// queue timeout also publishes that table, which lists the operations holding every
    /// permit. The `worker.queue` span covers the semaphore wait alone; both spans of a
    /// blocking operation sit at debug, since an info filter would print two closing lines
    /// per request and per build.
    async fn admitted(
        &self,
        operation: &'static str,
        cancellation: &CancellationToken,
    ) -> Result<WorkerPermit, RiftError> {
        let queue_timeout_ms = self.queue_timeout_ms();
        let queue = rift_tracing::debug_span!(
            "worker.queue",
            component = "worker",
            operation = "worker.queue",
            work = operation,
            lane = Kind::LABEL
        );
        queue.in_scope(|| {
            rift_tracing::debug!(
                work = operation,
                queue_timeout_ms,
                "worker admission started"
            );
        });
        let operations = Arc::clone(&self.operations);
        // Held until the wait ends either way: meanwhile collection takes a turn only for an
        // edit and for a build somebody asked for.
        let _withheld = self.withholds.as_ref().map(CollectionGate::read_waiting);
        let waiting = rift_tracing::lock(Kind::LOCK)
            .acquire_fallible(queue.instrument(permit_within(operations, queue_timeout_ms)));
        let permit = tokio::select! {
            biased;
            () = cancellation.cancelled() => return errors::server::read_cancelled().fail(),
            () = request_ended(), if completes_answer() => {
                return errors::server::read_cancelled().fail();
            }
            waited = waiting => {
                waited.map_err(|admission| admission.refusal(operation, queue_timeout_ms))?
            }
        };
        Ok(permit)
    }

    /// Runs blocking work with the same token the async caller uses to cancel queue
    /// admission and bounded phase or file work.
    pub(crate) async fn run_with_cancellation<Output>(
        &self,
        operation: &'static str,
        cancellation: CancellationToken,
        work: impl FnOnce(&CancellationToken) -> Result<Output, RiftError> + Send + 'static,
    ) -> Result<Output, RiftError>
    where
        Output: Send + 'static,
    {
        self.run_on_blocking_thread(operation, cancellation, move |token, pool| {
            let parent = rift_tracing::Span::current();
            pool.install(move || parent.in_scope(|| work(token)))
        })
        .await
    }

    /// As [`Self::run_with_cancellation`], for work no request waits on: it waits for its
    /// permit until `cancellation`, however long the operations ahead of it run.
    pub(crate) async fn run_unawaited<Output>(
        &self,
        operation: &'static str,
        cancellation: CancellationToken,
        work: impl FnOnce(&CancellationToken) -> Result<Output, RiftError> + Send + 'static,
    ) -> Result<Output, RiftError>
    where
        Output: Send + 'static,
    {
        let permit = Box::pin(self.readmitted(operation, &cancellation)).await?;
        self.run_guarded(permit, operation, cancellation, move |token, pool| {
            let parent = rift_tracing::Span::current();
            pool.install(move || parent.in_scope(|| work(token)))
        })
        .await
    }

    /// Admits one operation under one of the lane's permits. A serial database write runs
    /// on Tokio's blocking thread; its CPU batches can enter the lane's pool.
    pub(crate) async fn run_on_blocking_thread<Output>(
        &self,
        operation: &'static str,
        cancellation: CancellationToken,
        work: impl FnOnce(&CancellationToken, &ThreadPool) -> Result<Output, RiftError> + Send + 'static,
    ) -> Result<Output, RiftError>
    where
        Output: Send + 'static,
    {
        let permit = self.admit(operation, &cancellation).await?;
        self.run_admitted(permit, operation, cancellation, work)
            .await
    }

    /// Admits one operation as [`Self::run_on_blocking_thread`] does and lends it its permit:
    /// the work gives the permit back before it waits for something other than the lane's
    /// threads, such as a database's write turn, and takes one again before it computes.
    pub(crate) async fn run_lending<Output>(
        &self,
        operation: &'static str,
        cancellation: CancellationToken,
        work: impl FnOnce(
            &CancellationToken,
            &ThreadPool,
            &Arc<dyn WorkCapacity>,
        ) -> Result<Output, RiftError>
        + Send
        + 'static,
    ) -> Result<Output, RiftError>
    where
        Output: Send + 'static,
    {
        let permit = self.admit(operation, &cancellation).await?;
        let lent = Arc::new(LentPermit {
            lane: self.clone(),
            operation,
            cancellation: cancellation.clone(),
            runtime: tokio::runtime::Handle::current(),
            permit: std::sync::Mutex::new(Some(permit)),
        });
        let capacity: Arc<dyn WorkCapacity> = Arc::clone(&lent) as Arc<dyn WorkCapacity>;
        self.run_guarded(lent, operation, cancellation, move |token, pool| {
            work(token, pool, &capacity)
        })
        .await
    }

    /// Waits for one of the lane's permits for `operation`, by the queue timeout, or until
    /// `cancellation`. A caller that orders its work under a lock takes the permit first,
    /// so the lock covers the work and never a permit wait.
    pub(crate) async fn admit(
        &self,
        operation: &'static str,
        cancellation: &CancellationToken,
    ) -> Result<WorkerPermit, RiftError> {
        // The admission's timer and lock records live on the heap: every blocking operation
        // awaits this body, and its callers' futures sit near `clippy::large_futures`.
        Box::pin(self.admitted(operation, cancellation)).await
    }

    /// Waits for a permit an operation gave back, or one no request waits on, until
    /// `cancellation`. The queue timeout bounds the admission of a request's work; an
    /// operation admitted before keeps what it has done and waits its turn behind the
    /// permits' holders.
    async fn readmitted(
        &self,
        operation: &'static str,
        cancellation: &CancellationToken,
    ) -> Result<WorkerPermit, RiftError> {
        let operations = Arc::clone(&self.operations);
        let waiting = rift_tracing::lock(Kind::LOCK).acquire_fallible(async move {
            operations
                .acquire_owned()
                .await
                .map_err(rift_tracing::Refusal::Refused)
        });
        tokio::select! {
            biased;
            () = cancellation.cancelled() => errors::server::read_cancelled().fail(),
            waited = waiting => waited.map_err(|closed| {
                errors::server::read_task()
                    .operation(operation)
                    .detail(closed.to_string())
                    .error()
            }),
        }
    }

    /// Runs one operation under a permit [`Self::admit`] gave. A serial database write runs
    /// on Tokio's blocking thread; its CPU batches can enter the lane's pool.
    pub(crate) async fn run_admitted<Output>(
        &self,
        permit: WorkerPermit,
        operation: &'static str,
        cancellation: CancellationToken,
        work: impl FnOnce(&CancellationToken, &ThreadPool) -> Result<Output, RiftError> + Send + 'static,
    ) -> Result<Output, RiftError>
    where
        Output: Send + 'static,
    {
        // Counted until the work ends, which can be after its caller stopped waiting.
        let reading = self.withholds.as_ref().map(CollectionGate::reading);
        self.run_guarded((reading, permit), operation, cancellation, work)
            .await
    }

    /// Runs one operation on a blocking thread and drops `permit` when it ends.
    async fn run_guarded<Permit, Output>(
        &self,
        permit: Permit,
        operation: &'static str,
        cancellation: CancellationToken,
        work: impl FnOnce(&CancellationToken, &ThreadPool) -> Result<Output, RiftError> + Send + 'static,
    ) -> Result<Output, RiftError>
    where
        Permit: Send + 'static,
        Output: Send + 'static,
    {
        rift_tracing::debug!(
            component = "worker",
            operation = "worker.queue",
            work = operation,
            lane = Kind::LABEL,
            "worker admitted"
        );
        if cancellation.is_cancelled() {
            drop(permit);
            return errors::server::read_cancelled().fail();
        }
        let rayon_pool = Arc::clone(&self.rayon_pool);
        Box::pin(
            rift_tracing::debug_span!(
                "worker.run",
                component = "worker",
                operation = "worker.run",
                work = operation,
                lane = Kind::LABEL
            )
            .instrument(async move {
                // The blocking thread has no ambient span, so the work's own spans attach to
                // the current one explicitly rather than opening a disconnected trace.
                let parent = rift_tracing::Span::current();
                tokio::task::spawn_blocking(move || {
                    let result = parent.in_scope(|| {
                        rift_tracing::debug!(work = operation, "worker execution started");
                        work(&cancellation, &rayon_pool)
                    });
                    // Explicit success-path release; unwinding also drops the owned permit.
                    drop(permit);
                    result
                })
                .await
            }),
        )
        .await
        .map_err(|error| {
            errors::server::read_task()
                .operation(operation)
                .detail(error.to_string())
                .error()
        })?
    }
}

/// The permit of one operation [`Lane::run_lending`] runs, held or given back.
struct LentPermit<Kind> {
    lane: Lane<Kind>,
    operation: &'static str,
    cancellation: CancellationToken,
    /// The runtime a blocking thread waits for a permit on.
    runtime: tokio::runtime::Handle,
    permit: std::sync::Mutex<Option<WorkerPermit>>,
}

impl<Kind> LentPermit<Kind> {
    fn held(&self) -> std::sync::MutexGuard<'_, Option<WorkerPermit>> {
        self.permit
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl<Kind: LaneKind> std::fmt::Debug for LentPermit<Kind> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LentPermit")
            .field("lane", &Kind::LABEL)
            .field("operation", &self.operation)
            .field("held", &self.held().is_some())
            .finish_non_exhaustive()
    }
}

impl<Kind: LaneKind> WorkCapacity for LentPermit<Kind> {
    fn give_back(&self) {
        drop(self.held().take());
    }

    fn take(&self) -> Result<(), RiftError> {
        if self.held().is_some() {
            return Ok(());
        }
        let permit = self
            .runtime
            .block_on(self.lane.readmitted(self.operation, &self.cancellation))?;
        *self.held() = Some(permit);
        Ok(())
    }
}

/// Waits for a permit of `operations`, `queue_timeout_ms` at most. A read that adds to a begun
/// answer waits until its turn, see [`completing_answer`].
async fn permit_within(
    operations: Arc<Semaphore>,
    queue_timeout_ms: u64,
) -> Result<tokio::sync::OwnedSemaphorePermit, rift_tracing::Refusal<WorkerAdmission>> {
    let budget = Duration::from_millis(queue_timeout_ms);
    let _waits = WorkerWait::begin();
    let turn = operations.acquire_owned();
    let waited = if completes_answer() {
        Ok(turn.await)
    } else {
        tokio::time::timeout(budget, turn).await
    };
    match waited {
        Ok(Ok(permit)) => Ok(permit),
        Ok(Err(closed)) => Err(rift_tracing::Refusal::Refused(WorkerAdmission::Closed(
            closed,
        ))),
        Err(_) => Err(rift_tracing::Refusal::Timeout(WorkerAdmission::TimedOut)),
    }
}

/// Runs `work` on a scoped thread with [`WORKER_STACK_BYTES`] of stack, whichever runtime the
/// caller's blocking thread belongs to, and returns its result. A panic resumes on the caller.
fn on_worker_stack<Output: Send>(
    operation: &'static str,
    work: impl FnOnce() -> Result<Output, RiftError> + Send,
) -> Result<Output, RiftError> {
    let parent = rift_tracing::Span::current();
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("rift-query".to_owned())
            .stack_size(WORKER_STACK_BYTES)
            .spawn_scoped(scope, move || parent.in_scope(work))
            .map_err(|error| {
                errors::server::read_task()
                    .operation(operation)
                    .detail(error.to_string())
                    .error()
            })?
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

/// Cancels a graph query once its caller stops waiting for it.
struct EndsWithItsCaller(QueryCancellation);

impl Drop for EndsWithItsCaller {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// The lock a graph query's place is recorded under.
const GRAPH_QUERY_PLACE: &str = "worker.graph_query";

/// The process's worker lanes and the one content cache they share.
///
/// The read and the collection lane each have `[server] num_workers` permits and their own
/// pool of as many threads, and `[server] worker_queue_timeout` bounds a wait on either, so
/// collection holding every one of its permits leaves every read permit free. The validation
/// lane has one permit and one thread: one workspace is checked at a time.
#[derive(Clone)]
pub(crate) struct WorkerLanes {
    pub(crate) read: ReadLane,
    pub(crate) collection: CollectionLane,
    pub(crate) validation: ValidationLane,
    /// The order the process's builds take their collection turns in; a read waiting on
    /// the read lane withholds those nobody asked for, edits excepted.
    pub(crate) gate: CollectionGate,
    /// The graph queries that may run at once, beside the read permits: one fewer than those,
    /// and one at least.
    graph_queries: Arc<Semaphore>,
    pub(crate) content_cache: rift_index::WorkspaceContentCache,
    /// Keeps the read and collection permit counts reported while a clone of the lanes lives.
    _permit_readings: Option<Arc<rift_tracing::ObservationGuard>>,
}

impl std::fmt::Debug for WorkerLanes {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WorkerLanes")
            .field("read", &self.read)
            .field("collection", &self.collection)
            .field("validation", &self.validation)
            .finish_non_exhaustive()
    }
}

impl WorkerLanes {
    /// Sizes the lanes and their queue wait from one accepted `[server]` table. `main`
    /// names the main worktree the gate puts ahead of the others; with none, every
    /// workspace collects as the main one.
    pub(crate) fn for_configuration(
        server: &ServerConfiguration,
        main: Option<&std::path::Path>,
    ) -> Result<Self, RiftError> {
        // Acceptance bounds the value to 1..=SERVER_NUM_WORKERS_MAX, so
        // the clamp only guards the usize conversion.
        let workers = usize::try_from(server.num_workers.min(SERVER_NUM_WORKERS_MAX))
            .unwrap_or(1)
            .max(1);
        Self::sized(
            workers,
            server.worker_queue_timeout.milliseconds(),
            CollectionGate::new(main.map(std::path::Path::to_path_buf)),
        )
    }

    fn sized(
        workers: usize,
        queue_timeout_ms: u64,
        gate: CollectionGate,
    ) -> Result<Self, RiftError> {
        let gate = gate.beside_with(workers);
        let queue_timeout_ms = Arc::new(AtomicU64::new(queue_timeout_ms));
        let read = ReadLane::new(workers, Arc::clone(&queue_timeout_ms), Some(gate.clone()))?;
        let collection = CollectionLane::new(workers, Arc::clone(&queue_timeout_ms), None)?;
        let validation = ValidationLane::new(1, queue_timeout_ms, None)?;
        Ok(Self {
            _permit_readings: permit_readings(&read, &collection, workers),
            read,
            collection,
            validation,
            gate,
            graph_queries: Arc::new(Semaphore::new(workers.saturating_sub(1).max(1))),
            content_cache: rift_index::WorkspaceContentCache::default(),
        })
    }

    /// Runs one graph query for its caller alone, in one of the places graph queries have to
    /// themselves. It can compute for seconds, so it takes no read permit: the short steps of
    /// all requests keep every one of them while queries run.
    ///
    /// `work` runs on a thread of its own with a pool thread's stack, and not in the lane's
    /// pool: a step that waits there for its parallel parts would take the query over, and end
    /// after it.
    ///
    /// The cancellation `work` receives and the end of the wait for a place are those of
    /// [`Self::run_short_query`]. The place is free once `work` returns.
    pub(crate) async fn run_graph_query<Output>(
        &self,
        operation: &'static str,
        work: impl FnOnce(&QueryCancellation) -> Result<Output, RiftError> + Send + 'static,
    ) -> Result<Output, RiftError>
    where
        Output: Send + 'static,
    {
        let places = Arc::clone(&self.graph_queries);
        let queue_timeout_ms = self.read.queue_timeout_ms();
        // Boxed for `clippy::large_futures`, as in `Lane::admit`.
        let place = Box::pin(async move {
            rift_tracing::lock(GRAPH_QUERY_PLACE)
                .acquire_fallible(permit_within(places, queue_timeout_ms))
                .await
                .map_err(|admission| admission.refusal(operation, queue_timeout_ms))
        });
        self.run_query(operation, place, work).await
    }

    /// Runs one query over a bounded number of facts for its caller alone, as
    /// [`Self::run_graph_query`] does but under a read permit: it is one of the short steps.
    ///
    /// The cancellation `work` receives fires when the caller drops this future or its request
    /// ends, see [`answering`].
    pub(crate) async fn run_short_query<Output>(
        &self,
        operation: &'static str,
        work: impl FnOnce(&QueryCancellation) -> Result<Output, RiftError> + Send + 'static,
    ) -> Result<Output, RiftError>
    where
        Output: Send + 'static,
    {
        let unended = CancellationToken::new();
        self.run_query(operation, self.read.admit(operation, &unended), work)
            .await
    }

    /// Runs one query on a thread of its own once `admission` gave its permit.
    async fn run_query<Output>(
        &self,
        operation: &'static str,
        admission: impl Future<Output = Result<WorkerPermit, RiftError>> + Send,
        work: impl FnOnce(&QueryCancellation) -> Result<Output, RiftError> + Send + 'static,
    ) -> Result<Output, RiftError>
    where
        Output: Send + 'static,
    {
        let cancellation = QueryCancellation::new();
        let _ends_with_the_caller = EndsWithItsCaller(cancellation.clone());
        let answer = async {
            let permit = admission.await?;
            self.read
                .run_admitted(permit, operation, CancellationToken::new(), move |_, _| {
                    on_worker_stack(operation, || work(&cancellation))
                })
                .await
        };
        tokio::select! {
            biased;
            () = request_ended() => errors::server::read_cancelled().fail(),
            answer = answer => answer,
        }
    }

    /// Bounds the waits for a permit that start from now on, on every lane.
    pub(crate) fn set_queue_timeout(&self, timeout: Duration) {
        let timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
        self.read
            .queue_timeout_ms
            .store(timeout_ms, Ordering::Relaxed);
    }

    /// Creates isolated lanes for deterministic capacity tests.
    #[cfg(test)]
    pub(crate) fn isolated(operations_max: usize, queue_timeout_ms: u64) -> Self {
        assert!(
            operations_max > 0,
            "blocking operation capacity must be positive: operations_max={operations_max}"
        );
        assert!(
            queue_timeout_ms > 0,
            "blocking queue timeout must be positive: queue_timeout_ms={queue_timeout_ms}"
        );
        Self::sized(operations_max, queue_timeout_ms, CollectionGate::new(None))
            .expect("test worker pools must build")
    }

    pub(crate) fn content_cache(&self) -> rift_index::WorkspaceContentCache {
        self.content_cache.clone()
    }
}

/// Reports [`WORKER_PERMIT_COUNT`] of `read` and `collection`, each a semaphore of `permits`,
/// while the lanes that hold the returned guard live: one atomic load of each semaphore
/// per collection. The read holds the semaphores weakly.
fn permit_readings(
    read: &ReadLane,
    collection: &CollectionLane,
    permits: usize,
) -> Option<Arc<rift_tracing::ObservationGuard>> {
    let lanes = [
        (Read::LABEL, Arc::downgrade(&read.operations)),
        (Collection::LABEL, Arc::downgrade(&collection.operations)),
    ];
    WORKER_PERMIT_COUNT
        .observe(move |observation| {
            for (lane, operations) in &lanes {
                if let Some(operations) = operations.upgrade() {
                    let available = operations.available_permits();
                    let used = permits.saturating_sub(available);
                    for (state, count) in [("available", available), ("used", used)] {
                        observation
                            .observe([lane, state], u64::try_from(count).unwrap_or(u64::MAX));
                    }
                }
            }
        })
        .map(Arc::new)
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use rift_error::errors;

    use super::{Collection, LaneKind as _, Read, WorkerLanes};

    type TestResult<T = ()> = Result<T, Box<dyn Error>>;

    /// Failure bound on one step; never a way to order two events.
    const STEP_MAX: Duration = Duration::from_secs(10);

    /// Takes more than `levels` times 4 KiB of stack. The frame is passed by reference: an
    /// unoptimized build gives each copy of it stack of its own.
    fn descend(levels: usize) -> usize {
        let frame = [1_u8; 4_096];
        let held = std::hint::black_box(&frame);
        let below = if levels == 0 { 0 } else { descend(levels - 1) };
        below + usize::from(std::hint::black_box(held)[levels % held.len()])
    }

    /// A run that answers a request counts as a read, and one that no request waits for does
    /// not.
    #[tokio::test]
    async fn the_gate_counts_the_runs_that_answer_a_request() -> TestResult {
        let lanes = WorkerLanes::isolated(1, 60_000);
        let gate = lanes.gate.clone();
        let unawaited = lanes
            .read
            .run_unawaited(
                "background step",
                tokio_util::sync::CancellationToken::new(),
                move |_| Ok(gate.reads_run()),
            )
            .await?;
        assert!(!unawaited);
        let gate = lanes.gate.clone();
        let answering = lanes.read.run("short step", move || Ok(gate.reads_run()));
        assert!(answering.await?);
        Ok(())
    }

    /// Work that runs past the deadline of its request is refused then, and told to end.
    #[tokio::test]
    async fn work_ends_with_the_time_of_its_request() -> TestResult {
        let lanes = WorkerLanes::isolated(1, 60_000);
        let (told, was_told) = std::sync::mpsc::channel();
        let end = tokio::time::Instant::now() + Duration::from_millis(20);
        let work = lanes
            .read
            .run_until(end, "long comparison", move |awaited| {
                let begun = std::time::Instant::now();
                while !awaited.is_cancelled() && begun.elapsed() < STEP_MAX {
                    std::thread::sleep(Duration::from_millis(1));
                }
                told.send(awaited.is_cancelled()).map_err(|error| {
                    errors::server::read_task()
                        .operation("long comparison")
                        .detail(error.to_string())
                        .error()
                })
            });
        let refusal = work.await.expect_err("the work outlasts its time");
        assert_eq!(refusal.slug(), errors::server::read_unavailable::SLUG);
        assert!(
            refusal.to_string().contains("readiness_timeout"),
            "{refusal}"
        );
        assert!(was_told.recv_timeout(STEP_MAX)?, "the worker is free again");
        Ok(())
    }

    /// Both lanes run work on threads with room for more than the default 2 MiB of stack.
    #[tokio::test]
    async fn pool_threads_have_the_stack_of_deep_lookups() -> TestResult {
        const LEVELS: usize = 700;
        let lanes = WorkerLanes::isolated(1, 60_000);
        let read = lanes.read.run("deep read", || Ok(descend(LEVELS))).await?;
        let collection = lanes
            .collection
            .run("deep collection", || Ok(descend(LEVELS)))
            .await?;
        assert_eq!((read, collection), (LEVELS + 1, LEVELS + 1));
        Ok(())
    }

    /// A graph query runs outside the pools with the same room.
    #[tokio::test]
    async fn a_graph_query_has_the_stack_of_deep_lookups() -> TestResult {
        const LEVELS: usize = 700;
        let lanes = WorkerLanes::isolated(1, 60_000);
        let query = lanes.run_graph_query("deep query", |_| Ok(descend(LEVELS)));
        assert_eq!(query.await?, LEVELS + 1);
        Ok(())
    }

    /// With every collection permit held, a read is admitted at once and runs on the read
    /// pool.
    #[tokio::test]
    async fn a_read_runs_while_collection_holds_every_permit() -> TestResult {
        let lanes = WorkerLanes::isolated(2, 60_000);
        let held = Arc::clone(&lanes.collection.operations)
            .acquire_many_owned(2)
            .await?;
        assert_eq!(lanes.collection.operations.available_permits(), 0);
        let thread = tokio::time::timeout(
            STEP_MAX,
            lanes.read.run("current workspace read", || {
                Ok(std::thread::current().name().map(str::to_owned))
            }),
        )
        .await??;
        assert!(
            thread.is_some_and(|name| name.starts_with("rift-read-")),
            "a read runs on the read pool"
        );
        drop(held);
        Ok(())
    }

    /// With every read permit held, collection is admitted at once and runs on the
    /// collection pool.
    #[tokio::test]
    async fn collection_runs_while_reads_hold_every_permit() -> TestResult {
        let lanes = WorkerLanes::isolated(2, 60_000);
        let held = Arc::clone(&lanes.read.operations)
            .acquire_many_owned(2)
            .await?;
        assert_eq!(lanes.read.operations.available_permits(), 0);
        let thread = tokio::time::timeout(
            STEP_MAX,
            lanes.collection.run("initial index preparation", || {
                Ok(std::thread::current().name().map(str::to_owned))
            }),
        )
        .await??;
        assert!(
            thread.is_some_and(|name| name.starts_with("rift-index-")),
            "collection runs on the collection pool"
        );
        drop(held);
        Ok(())
    }

    #[tokio::test]
    async fn a_lane_queues_until_capacity_returns() {
        let executor = WorkerLanes::isolated(1, 60_000).read;
        let (started_sender, started_receiver) = tokio::sync::oneshot::channel();
        let (release_sender, release_receiver) = std::sync::mpsc::sync_channel(0);
        let held_executor = executor.clone();
        let held = tokio::spawn(async move {
            held_executor
                .run("held operation", move || {
                    let _ = started_sender.send(());
                    release_receiver
                        .recv()
                        .expect("test must release held blocking operation");
                    Ok(1_u8)
                })
                .await
        });
        started_receiver
            .await
            .expect("held blocking operation must start");

        let queued_started = Arc::new(AtomicBool::new(false));
        let queued_flag = Arc::clone(&queued_started);
        let queued_executor = executor.clone();
        let (queued_ready_sender, queued_ready_receiver) = tokio::sync::oneshot::channel();
        let queued = tokio::spawn(async move {
            queued_ready_sender
                .send(())
                .expect("queue witness must still be listening");
            queued_executor
                .run("queued operation", move || {
                    queued_flag.store(true, Ordering::SeqCst);
                    Ok(2_u8)
                })
                .await
        });
        queued_ready_receiver
            .await
            .expect("queued task must reach acceptance");
        assert!(
            !queued_started.load(Ordering::SeqCst),
            "queued work must not start before capacity returns"
        );

        release_sender
            .send(())
            .expect("held blocking operation must accept release");
        assert_eq!(
            held.await
                .expect("held task must join")
                .expect("held operation must succeed"),
            1
        );
        assert_eq!(
            queued
                .await
                .expect("queued task must join")
                .expect("queued operation must succeed"),
            2
        );
        assert!(
            queued_started.load(Ordering::SeqCst),
            "queued work must start after capacity returns"
        );
    }

    /// One read held at a known point: it reports its start, waits for the release, and then
    /// answers whether its caller still waited.
    async fn held_read(
        lane: super::ReadLane,
        started: tokio::sync::oneshot::Sender<()>,
        release: std::sync::mpsc::Receiver<()>,
        seen: tokio::sync::oneshot::Sender<bool>,
    ) -> Result<(), rift_error::RiftError> {
        lane.run_while_awaited("held read", move |awaited| {
            let _ = started.send(());
            let _ = release.recv();
            let _ = seen.send(awaited.is_cancelled());
            if awaited.is_cancelled() {
                return errors::server::read_cancelled().fail();
            }
            Ok(())
        })
        .await
    }

    /// A read whose caller is dropped while the read is held sees that at its next look, and
    /// its permit serves the next read.
    #[tokio::test]
    async fn a_dropped_caller_ends_its_read_and_frees_the_permit() -> TestResult {
        let lane = WorkerLanes::isolated(1, 60_000).read;
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        let (seen, saw) = tokio::sync::oneshot::channel();
        let caller = tokio::spawn(held_read(lane.clone(), started, held, seen));
        ready.await?;
        assert_eq!(lane.operations.available_permits(), 0);

        caller.abort();
        assert!(caller.await.is_err_and(|error| error.is_cancelled()));
        release.send(())?;

        assert!(tokio::time::timeout(STEP_MAX, saw).await??);
        tokio::time::timeout(STEP_MAX, lane.run("next read", || Ok(()))).await??;
        Ok(())
    }

    /// The MCP library fires the request's token and leaves the answering task running: the
    /// read ends with the request all the same.
    #[tokio::test]
    async fn an_ended_request_ends_its_read() -> TestResult {
        let lane = WorkerLanes::isolated(1, 60_000).read;
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        let (seen, saw) = tokio::sync::oneshot::channel();
        let ended = tokio_util::sync::CancellationToken::new();
        let caller = tokio::spawn(super::answering(
            ended.clone(),
            held_read(lane.clone(), started, held, seen),
        ));
        ready.await?;

        ended.cancel();
        release.send(())?;

        assert!(tokio::time::timeout(STEP_MAX, saw).await??);
        let error = caller.await?.expect_err("the ended request's read stops");
        assert_eq!(error.slug(), errors::server::read_cancelled::SLUG);
        Ok(())
    }

    /// The only read permit and the only place of a graph query stay taken for far longer than
    /// the queue timeout: the reads that complete an answer run once each is free.
    #[tokio::test(start_paused = true)]
    async fn the_reads_that_complete_an_answer_wait_past_the_queue_timeout() -> TestResult {
        const TAKEN: Duration = Duration::from_secs(60);
        let lanes = WorkerLanes::isolated(1, 25);

        let permit = Arc::clone(&lanes.read.operations).acquire_owned().await?;
        let step = lanes.read.run("edge step", || Ok(()));
        let mut step = Box::pin(super::completing_answer(step));
        assert!(tokio::time::timeout(TAKEN, &mut step).await.is_err());
        drop(permit);
        step.await?;

        let place = Arc::clone(&lanes.graph_queries).acquire_owned().await?;
        let query = lanes.run_graph_query("edge query", |_| Ok(()));
        let mut query = Box::pin(super::completing_answer(query));
        assert!(tokio::time::timeout(TAKEN, &mut query).await.is_err());
        drop(place);
        query.await?;
        Ok(())
    }

    /// The client stops waiting while a read that completes its answer waits for the only
    /// permit: the wait ends, though the permit stays taken.
    #[tokio::test(start_paused = true)]
    async fn an_ended_request_ends_the_wait_of_a_read_that_completes_its_answer() -> TestResult {
        const TAKEN: Duration = Duration::from_secs(60);
        let lane = WorkerLanes::isolated(1, 25).read;
        let _permit = Arc::clone(&lane.operations).acquire_owned().await?;
        let ended = tokio_util::sync::CancellationToken::new();
        let step = super::completing_answer(lane.run("edge step", || Ok(())));
        let mut step = Box::pin(super::answering(ended.clone(), step));
        assert!(tokio::time::timeout(TAKEN, &mut step).await.is_err());

        ended.cancel();

        let error = tokio::time::timeout(STEP_MAX, step)
            .await?
            .expect_err("the wait ends with the request");
        assert_eq!(error.slug(), errors::server::read_cancelled::SLUG);
        Ok(())
    }

    /// A graph query held at a known point: it reports its start, waits for the release, and
    /// then answers whether its caller still waited.
    async fn held_query(
        lanes: WorkerLanes,
        started: tokio::sync::oneshot::Sender<()>,
        release: std::sync::mpsc::Receiver<()>,
        seen: tokio::sync::oneshot::Sender<bool>,
    ) -> Result<(), rift_error::RiftError> {
        lanes
            .run_graph_query("held query", move |cancellation| {
                let _ = started.send(());
                let _ = release.recv();
                let _ = seen.send(cancellation.is_cancelled());
                Ok(())
            })
            .await
    }

    /// Two graph queries fill the places beside three read workers and a third one waits: three
    /// short steps still run at once, and the third query starts once a place is free.
    #[tokio::test]
    async fn a_short_step_runs_while_graph_queries_fill_their_places() -> TestResult {
        let lanes = WorkerLanes::isolated(3, 60_000);
        let mut queries = Vec::new();
        for _ in 0..3 {
            let (started, ready) = tokio::sync::oneshot::channel();
            let (release, held) = std::sync::mpsc::channel();
            let (seen, _) = tokio::sync::oneshot::channel();
            let running = tokio::spawn(held_query(lanes.clone(), started, held, seen));
            queries.push((ready, release, running));
        }
        let (mut third, third_release, third_running) = queries.pop().ok_or("three queries")?;
        for (ready, _, _) in &mut queries {
            tokio::time::timeout(STEP_MAX, ready).await??;
        }

        let together = Arc::new(tokio::sync::Barrier::new(3));
        let step = || {
            let (together, runtime) = (Arc::clone(&together), tokio::runtime::Handle::current());
            lanes.read.run("short step", move || {
                runtime.block_on(together.wait());
                Ok(())
            })
        };
        let steps = async { tokio::try_join!(step(), step(), step()) };
        tokio::time::timeout(STEP_MAX, steps).await??;
        let short_query = lanes.run_short_query("short query", |_| Ok(8_u8));
        assert_eq!(tokio::time::timeout(STEP_MAX, short_query).await??, 8);
        assert!(
            third.try_recv().is_err(),
            "the third query has no place yet"
        );

        for (_, release, running) in queries {
            release.send(())?;
            tokio::time::timeout(STEP_MAX, running).await???;
        }
        tokio::time::timeout(STEP_MAX, third).await??;
        third_release.send(())?;
        tokio::time::timeout(STEP_MAX, third_running).await???;
        Ok(())
    }

    /// With one worker a short step runs beside the running query, and the next query has no
    /// place until the first one ends.
    #[tokio::test]
    async fn with_one_worker_a_short_step_runs_beside_the_only_graph_query() -> TestResult {
        let lanes = WorkerLanes::isolated(1, 60_000);
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        let (seen, _) = tokio::sync::oneshot::channel();
        let first = tokio::spawn(held_query(lanes.clone(), started, held, seen));
        tokio::time::timeout(STEP_MAX, ready).await??;

        let next = lanes.run_graph_query("next query", |_| Ok(()));
        tokio::pin!(next);
        let step = lanes.read.run("short step", || Ok(7_u8));
        let step = tokio::time::timeout(STEP_MAX, async {
            tokio::select! {
                biased;
                ended = &mut next => Err(format!("the only place is taken: {ended:?}")),
                step = step => Ok(step),
            }
        });
        assert_eq!(step.await???, 7);

        release.send(())?;
        tokio::time::timeout(STEP_MAX, first).await???;
        tokio::time::timeout(STEP_MAX, next).await??;
        Ok(())
    }

    /// A step waits for its parallel part while a graph query starts and is held: the step
    /// ends all the same, as the thread that waits can't take the query over.
    #[tokio::test]
    async fn a_step_with_parallel_parts_ends_while_a_graph_query_runs() -> TestResult {
        let lanes = WorkerLanes::isolated(2, 60_000);
        let (split, both_threads) = tokio::sync::oneshot::channel();
        let (finish, finished) = std::sync::mpsc::channel::<()>();
        let step_lane = lanes.read.clone();
        let step = tokio::spawn(async move {
            step_lane
                .run("step with parts", move || {
                    let (taken, other_thread) = std::sync::mpsc::channel();
                    rayon::join(
                        // Ends once the other thread has the second part, and then waits for it.
                        move || other_thread.recv().is_ok(),
                        move || {
                            let _ = taken.send(());
                            let _ = split.send(());
                            finished.recv().is_ok()
                        },
                    );
                    Ok(())
                })
                .await
        });
        tokio::time::timeout(STEP_MAX, both_threads).await??;

        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        let (seen, _) = tokio::sync::oneshot::channel();
        let query = tokio::spawn(held_query(lanes.clone(), started, held, seen));
        tokio::time::timeout(STEP_MAX, ready).await??;

        finish.send(())?;
        let ended = tokio::time::timeout(STEP_MAX, step).await;
        release.send(())?;
        ended???;
        tokio::time::timeout(STEP_MAX, query).await???;
        Ok(())
    }

    /// The MCP library leaves the answering task running when its request ends: the graph
    /// query sees the end all the same, and its worker serves the next one.
    #[tokio::test]
    async fn a_graph_query_whose_request_ended_frees_its_worker() -> TestResult {
        let lanes = WorkerLanes::isolated(1, 60_000);
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        let (seen, saw) = tokio::sync::oneshot::channel();
        let ended = tokio_util::sync::CancellationToken::new();
        let caller = tokio::spawn(super::answering(
            ended.clone(),
            held_query(lanes.clone(), started, held, seen),
        ));
        tokio::time::timeout(STEP_MAX, ready).await??;

        ended.cancel();
        let answer = tokio::time::timeout(STEP_MAX, caller).await??;
        let error = answer.expect_err("nobody waits for the query");
        assert_eq!(error.slug(), errors::server::read_cancelled::SLUG);

        release.send(())?;
        assert!(tokio::time::timeout(STEP_MAX, saw).await??);
        let next = lanes.run_graph_query("next query", |_| Ok(()));
        tokio::time::timeout(STEP_MAX, next).await??;
        Ok(())
    }

    /// A graph query waits for its place no longer than any read waits for a worker.
    #[tokio::test]
    async fn a_graph_query_waits_for_its_place_within_the_queue_timeout() -> TestResult {
        let lanes = WorkerLanes::isolated(1, 60_000);
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        let (seen, _) = tokio::sync::oneshot::channel();
        let first = tokio::spawn(held_query(lanes.clone(), started, held, seen));
        tokio::time::timeout(STEP_MAX, ready).await??;

        lanes.set_queue_timeout(Duration::from_millis(1));
        let next = lanes.run_graph_query("next query", |_| Ok(()));
        let refused = tokio::time::timeout(STEP_MAX, next).await?;
        let error = refused.expect_err("the first query holds the only place");
        assert_eq!(error.slug(), errors::server::read_capacity_timeout::SLUG);

        release.send(())?;
        tokio::time::timeout(STEP_MAX, first).await???;
        Ok(())
    }

    /// An answer that runs out of time tells whether a worker was missing: here the lane's one
    /// worker is held, and once it is free the answer takes it and is held by its own work.
    #[tokio::test]
    async fn a_late_answer_tells_whether_it_waited_for_a_worker() -> TestResult {
        let lane = WorkerLanes::isolated(1, 60_000).read;
        let soon = || tokio::time::Instant::now() + Duration::from_millis(50);
        let permit = Arc::clone(&lane.operations).acquire_owned().await?;
        let queued = lane.run("queued read", || Ok(()));
        // The outer answer ends with the inner one and tells the same.
        let outer = super::answered_by(soon(), super::answered_by(soon(), queued)).await;
        assert!(
            matches!(
                outer,
                Err(super::Late::Queued) | Ok(Err(super::Late::Queued))
            ),
            "{outer:?}"
        );
        drop(permit);

        let (release, held) = std::sync::mpsc::channel::<()>();
        let working = lane.run("held read", move || {
            let _ = held.recv();
            Ok(())
        });
        let answer = super::answered_by(soon(), working).await;
        assert_eq!(answer.err(), Some(super::Late::Working));
        release.send(())?;
        Ok(())
    }

    /// A value two reads share is filled to its end when the caller that began it is dropped.
    #[tokio::test]
    async fn a_dropped_caller_leaves_the_value_it_fills_to_the_other_reads() -> TestResult {
        let lane = WorkerLanes::isolated(2, 60_000).read;
        let shared = Arc::new(std::sync::OnceLock::new());
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let (filling_lane, value) = (lane.clone(), Arc::clone(&shared));
        let caller = tokio::spawn(async move {
            filling_lane
                .run_while_awaited("filling read", move |_| {
                    value.get_or_init(|| {
                        let _ = started.send(());
                        let _ = held.recv();
                        1_u8
                    });
                    Ok(())
                })
                .await
        });
        ready.await?;
        caller.abort();
        assert!(caller.await.is_err_and(|error| error.is_cancelled()));

        release.send(())?;
        let read = lane.run_while_awaited("other read", move |_| Ok(*shared.get_or_init(|| 2_u8)));
        assert_eq!(tokio::time::timeout(STEP_MAX, read).await??, 1);
        Ok(())
    }

    /// A read that split its work and waits for the other part ends once that part does,
    /// while another read still fills a value it shares. In the pool, the waiting thread would
    /// have taken on the filling and held its own read until the end of it.
    #[tokio::test]
    async fn a_split_read_ends_while_another_read_prepares() -> TestResult {
        let lane = WorkerLanes::isolated(2, 60_000).read;
        let (split, parted) = tokio::sync::oneshot::channel();
        let (finish, unfinished) = std::sync::mpsc::channel::<()>();
        let capturing = lane.clone();
        let capture = tokio::spawn(async move {
            capturing
                .run("workspace capture", move || {
                    let (taken, on_other_thread) = std::sync::mpsc::channel::<()>();
                    rayon::join(
                        move || {
                            let _ = on_other_thread.recv();
                        },
                        move || {
                            let _ = taken.send(());
                            let _ = split.send(());
                            let _ = unfinished.recv();
                        },
                    );
                    Ok(())
                })
                .await
        });
        tokio::time::timeout(STEP_MAX, parted).await??;

        let (started, preparing) = tokio::sync::oneshot::channel();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let edges = tokio::spawn(async move {
            let prepare = move || {
                let _ = started.send(());
                let _ = held.recv();
            };
            lane.run_prepared_while_awaited("edge publications", prepare, |_| Ok(1_u8))
                .await
        });
        tokio::time::timeout(STEP_MAX, preparing).await??;
        finish.send(())?;
        tokio::time::timeout(STEP_MAX, capture).await???;

        assert!(!edges.is_finished(), "the other read still prepares");
        release.send(())?;
        assert_eq!(tokio::time::timeout(STEP_MAX, edges).await???, 1);
        Ok(())
    }

    #[tokio::test]
    async fn a_serial_writer_keeps_its_permit_and_releases_both_projection_workers() -> TestResult {
        let executor = WorkerLanes::isolated(2, 2_000).collection;
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let writer_executor = executor.clone();
        let writer = tokio::spawn(async move {
            writer_executor
                .run_on_blocking_thread(
                    "transaction",
                    tokio_util::sync::CancellationToken::new(),
                    move |_, pool| {
                        assert_eq!(pool.install(rayon::current_num_threads), 2);
                        assert!(pool.current_thread_index().is_none());
                        let mut db = rusqlite::Connection::open_in_memory().expect("test database");
                        let transaction = db.transaction().expect("test transaction");
                        transaction
                            .execute_batch("CREATE TABLE writer(i)")
                            .expect("write");
                        let _ = started.send(());
                        let _ = wait.recv();
                        transaction.commit().expect("commit");
                        Ok(())
                    },
                )
                .await
        });
        ready.await?;
        assert_eq!(executor.operations.available_permits(), 1);
        // The writer stays until the release below, so a read that needs its end never answers.
        let read = tokio::time::timeout(
            Duration::from_secs(30),
            executor.run("foreground", || {
                Ok(rayon::broadcast(|worker| worker.index()))
            }),
        )
        .await;
        let _ = release.send(());
        writer.await??;
        let mut workers = read??;
        workers.sort_unstable();
        assert_eq!(workers, [0, 1]);
        assert_eq!(executor.operations.available_permits(), 2);
        Ok(())
    }

    /// An operation that gave its permit back takes one again behind the holder before it
    /// goes on.
    #[tokio::test]
    async fn a_lent_permit_is_taken_again_behind_its_new_holder() -> TestResult {
        let lane = WorkerLanes::isolated(1, 60_000).collection;
        let (gave_back, given) = tokio::sync::oneshot::channel();
        let (go_on, wait) = std::sync::mpsc::channel::<()>();
        let finished = Arc::new(AtomicBool::new(false));
        let ended = Arc::clone(&finished);
        let lender = lane.clone();
        let lending = tokio::spawn(async move {
            lender
                .run_lending(
                    "publication",
                    tokio_util::sync::CancellationToken::new(),
                    move |_, _, capacity| {
                        capacity.give_back();
                        let _ = gave_back.send(());
                        let _ = wait.recv();
                        capacity.take()?;
                        ended.store(true, Ordering::SeqCst);
                        Ok(())
                    },
                )
                .await
        });
        given.await?;
        let holder =
            tokio::time::timeout(STEP_MAX, Arc::clone(&lane.operations).acquire_owned()).await??;
        go_on.send(())?;
        assert!(
            !finished.load(Ordering::SeqCst),
            "the operation goes on only under a permit, and this test holds the only one"
        );
        drop(holder);
        tokio::time::timeout(STEP_MAX, lending).await???;
        assert!(finished.load(Ordering::SeqCst));
        assert_eq!(lane.operations.available_permits(), 1);
        Ok(())
    }

    /// Three worktrees wait for the shared database's write turn, one permit each when they
    /// started. A fourth build is admitted meanwhile, and once the turn is free all three
    /// publish.
    #[tokio::test]
    async fn a_build_is_admitted_while_three_worktrees_wait_for_the_write_turn() -> TestResult {
        const WORKTREES: usize = 3;
        let directory = tempfile::tempdir()?;
        let folder = std::fs::canonicalize(directory.path())?;
        let main = folder.join("main");
        std::fs::create_dir(&main)?;
        rift_history::fixture::init(&main);
        std::fs::write(main.join("lib.rs"), "pub fn beacon() {}\n")?;
        rift_history::fixture::commit_all(&main, "add workspace source");
        // The main worktree publishes first: it creates the shared database and seeds the
        // commits, so each linked worktree has one transaction to wait for. A publication
        // blocks its thread on the write turn, so none runs on the async runtime.
        let first = main.clone();
        tokio::task::spawn_blocking(move || publication(&first)?(None)).await??;

        let database = rift_index::WorkspaceContentCache::repository_database_path(&main)?
            .ok_or("the fixture is a Git repository")?;
        let lane = WorkerLanes::isolated(WORKTREES, 60_000).collection;
        let mut publications = Vec::new();
        for index in 0..WORKTREES {
            let linked = folder.join(format!("linked-{index}"));
            rift_history::fixture::git(
                &main,
                &[
                    "worktree",
                    "add",
                    "--detach",
                    linked.to_str().ok_or("fixture path")?,
                ],
            );
            std::fs::write(
                linked.join("lib.rs"),
                format!("pub fn cedar_{index}() {{}}\n"),
            )?;
            publications.push(tokio::task::spawn_blocking(move || publication(&linked)).await??);
        }
        let turn = rift_core::write_turn(&database).lock_owned().await;

        let mut running = Vec::new();
        for publish in publications {
            let (started, ready) = tokio::sync::oneshot::channel();
            let lender = lane.clone();
            running.push(tokio::spawn(async move {
                lender
                    .run_lending(
                        "repository index publication",
                        tokio_util::sync::CancellationToken::new(),
                        move |_, _, capacity| {
                            let _ = started.send(());
                            publish(Some(capacity))
                        },
                    )
                    .await
            }));
            ready.await?;
        }
        tokio::time::timeout(STEP_MAX, lane.run("fourth build", || Ok(()))).await??;
        // Every permit is free at once only when all three wait without one.
        drop(
            tokio::time::timeout(
                STEP_MAX,
                Arc::clone(&lane.operations).acquire_many_owned(u32::try_from(WORKTREES)?),
            )
            .await??,
        );
        assert!(
            running.iter().all(|publication| !publication.is_finished()),
            "no worktree publishes while the write turn is held"
        );
        drop(turn);
        for publication in running {
            assert!(tokio::time::timeout(STEP_MAX, publication).await???);
        }
        Ok(())
    }

    type Publication = Box<
        dyn FnOnce(Option<&Arc<dyn super::WorkCapacity>>) -> Result<bool, super::RiftError> + Send,
    >;

    /// Builds the index of `root` and answers the write of its checkout generation.
    fn publication(root: &std::path::Path) -> Result<Publication, super::RiftError> {
        use rift_index::repository_generation::{PublicationWork, RepositoryLexicalBounds};

        let visibility = rift_core::SourceVisibility::default();
        let index = rift_index::WorkspaceIndex::build(
            root,
            rift_index::WorkspaceIndexLimits::default(),
            &visibility,
            &rift_core::TextFileInclusion::default(),
        )?;
        Ok(Box::new(
            move |capacity: Option<&Arc<dyn super::WorkCapacity>>| {
                index.publish_repository_generation_on(
                    "p",
                    (
                        RepositoryLexicalBounds {
                            unit_bytes_max: 65_536,
                        },
                        PublicationWork {
                            capacity,
                            ..PublicationWork::default()
                        },
                    ),
                    false,
                    None,
                    (&visibility, 1),
                    (&Arc::default(), &|| false),
                )
            },
        ))
    }

    #[tokio::test]
    async fn a_lane_rejects_pre_cancelled_work() {
        let executor = WorkerLanes::isolated(1, 1_000).read;
        let cancellation = tokio_util::sync::CancellationToken::new();
        cancellation.cancel();
        let started = Arc::new(AtomicBool::new(false));
        let work_started = Arc::clone(&started);
        let error = executor
            .run_with_cancellation("cancelled operation", cancellation, move |_| {
                work_started.store(true, Ordering::SeqCst);
                Ok(())
            })
            .await
            .expect_err("pre-cancelled work must not dispatch");
        assert_eq!(error.slug(), errors::server::read_cancelled::SLUG);
        assert!(!started.load(Ordering::SeqCst));
        executor
            .run("operation after cancellation", || Ok(()))
            .await
            .expect("pre-cancelled admission must retain no permit");
    }

    #[tokio::test]
    async fn a_lane_cancels_work_waiting_for_capacity() {
        let executor = WorkerLanes::isolated(1, 60_000).read;
        let (started_sender, started_receiver) = tokio::sync::oneshot::channel();
        let (release_sender, release_receiver) = std::sync::mpsc::sync_channel(0);
        let held_executor = executor.clone();
        let held = tokio::spawn(async move {
            held_executor
                .run("held operation", move || {
                    let _ = started_sender.send(());
                    release_receiver
                        .recv()
                        .expect("test must release held blocking operation");
                    Ok(())
                })
                .await
        });
        started_receiver
            .await
            .expect("held blocking operation must start");

        let cancellation = tokio_util::sync::CancellationToken::new();
        let queued_cancellation = cancellation.clone();
        let started = Arc::new(AtomicBool::new(false));
        let queued_started = Arc::clone(&started);
        let queued_executor = executor.clone();
        let (queued_ready_sender, queued_ready_receiver) = tokio::sync::oneshot::channel();
        let queued = tokio::spawn(async move {
            queued_ready_sender
                .send(())
                .expect("queue witness must still be listening");
            queued_executor
                .run_with_cancellation(
                    "cancelled queued operation",
                    queued_cancellation,
                    move |_| {
                        queued_started.store(true, Ordering::SeqCst);
                        Ok(())
                    },
                )
                .await
        });
        queued_ready_receiver
            .await
            .expect("queued task must reach acceptance");
        tokio::task::yield_now().await;
        cancellation.cancel();
        let error = queued
            .await
            .expect("cancelled queued task must join")
            .expect_err("cancelled queue wait must fail");
        assert_eq!(error.slug(), errors::server::read_cancelled::SLUG);
        assert!(!started.load(Ordering::SeqCst));

        release_sender
            .send(())
            .expect("held blocking operation must accept release");
        held.await
            .expect("held task must join")
            .expect("held operation must succeed");
        executor
            .run("operation after queued cancellation", || Ok(()))
            .await
            .expect("cancelled queue wait must retain no permit");
    }

    #[tokio::test(start_paused = true)]
    async fn a_lane_queue_timeout_is_retryable_and_bounded() {
        const QUEUE_TIMEOUT_MS: u64 = 25;
        let executor = WorkerLanes::isolated(1, QUEUE_TIMEOUT_MS).collection;
        let (started_sender, started_receiver) = tokio::sync::oneshot::channel();
        let (release_sender, release_receiver) = std::sync::mpsc::sync_channel(0);
        let held_executor = executor.clone();
        let held = tokio::spawn(async move {
            held_executor
                .run("held operation", move || {
                    let _ = started_sender.send(());
                    release_receiver
                        .recv()
                        .expect("test must release held blocking operation");
                    Ok(())
                })
                .await
        });
        started_receiver
            .await
            .expect("held blocking operation must start");
        let queued_executor = executor.clone();
        let (queued_ready_sender, queued_ready_receiver) = tokio::sync::oneshot::channel();
        let queued = tokio::spawn(async move {
            queued_ready_sender
                .send(())
                .expect("timeout witness must still be listening");
            queued_executor.run("queued operation", || Ok(())).await
        });
        queued_ready_receiver
            .await
            .expect("timed operation must reach acceptance");
        tokio::time::advance(Duration::from_millis(QUEUE_TIMEOUT_MS + 1)).await;
        let error = queued
            .await
            .expect("queued task must join")
            .expect_err("queue wait beyond timeout must fail");
        assert_eq!(error.slug(), errors::server::read_capacity_timeout::SLUG);
        assert!(
            error
                .context()
                .any(|(key, value)| key == "operation" && value == "queued operation")
        );
        assert!(
            error.context().any(|(key, value)| {
                key == "timeout_ms" && value == QUEUE_TIMEOUT_MS.to_string()
            })
        );

        release_sender
            .send(())
            .expect("held blocking operation must accept release");
        held.await
            .expect("held task must join")
            .expect("held operation must succeed");
        executor
            .run("operation after timeout", || Ok(()))
            .await
            .expect("timed-out waiter must leave capacity reusable");
    }

    /// A read that waits past the queue timeout for the only read permit names itself and
    /// the read holding the permit, and the timeout publishes the table of operations in
    /// flight with that holder in it.
    #[tokio::test(start_paused = true)]
    async fn a_queue_timeout_names_the_operation_holding_the_read_permit() -> TestResult {
        const QUEUE_TIMEOUT_MS: u64 = 25;
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let executor = WorkerLanes::isolated(1, QUEUE_TIMEOUT_MS).read;
        let (started_sender, started_receiver) = tokio::sync::oneshot::channel();
        let (release_sender, release_receiver) = std::sync::mpsc::sync_channel::<()>(0);
        let held_executor = executor.clone();
        let held = tokio::spawn(rift_tracing::traced!(
            component = "search",
            operation = "search.history",
            async move {
                held_executor
                    .run("held operation", move || {
                        let _ = started_sender.send(());
                        release_receiver
                            .recv()
                            .map_err(|_| errors::server::read_cancelled().error())
                    })
                    .await
            }
        ));
        started_receiver.await?;
        let queued_executor = executor.clone();
        let (queued_ready_sender, queued_ready_receiver) = tokio::sync::oneshot::channel();
        let queued = tokio::spawn(rift_tracing::traced!(
            component = "search",
            operation = "search.read",
            async move {
                let _ = queued_ready_sender.send(());
                queued_executor.run("queued operation", || Ok(())).await
            }
        ));
        queued_ready_receiver.await?;
        tokio::time::advance(Duration::from_millis(QUEUE_TIMEOUT_MS + 1)).await;
        let refusal = queued
            .await?
            .expect_err("the queue wait passed its timeout");
        assert_eq!(refusal.slug(), errors::server::read_capacity_timeout::SLUG);
        release_sender.send(())?;
        held.await??;
        drop(recorder);

        let records = drain.queued_records();
        let wait = records
            .iter()
            .find(|record| record.message() == "lock.wait")
            .ok_or("the wait closed with a record")?;
        let wait: serde_json::Value = serde_json::from_str(wait.fields())?;
        assert_eq!(wait["lock.name"], Read::LOCK, "{wait}");
        assert_eq!(wait["waiter"], "search.read", "{wait}");
        assert_eq!(wait["holder"], "search.history", "{wait}");
        assert_eq!(wait["outcome"], "timeout", "{wait}");
        let table = records
            .iter()
            .find(|record| record.message() == "operations in flight")
            .ok_or("the timeout published the table")?;
        let table: serde_json::Value = serde_json::from_str(table.fields())?;
        assert_eq!(table["reason"], "worker_queue_timeout", "{table}");
        let listed: serde_json::Value =
            serde_json::from_str(table["operations"].as_str().ok_or("operations")?)?;
        assert!(
            listed.as_array().into_iter().flatten().any(|entry| {
                entry["kind"] == "held"
                    && entry["lock.name"] == Read::LOCK
                    && entry["parent"] == "search.history"
            }),
            "{table}"
        );
        Ok(())
    }

    /// A blocking operation that finds its lane's semaphore closed ends its wait `refused`
    /// and records no hold, and the caller gets the read task error rather than a timeout.
    #[tokio::test]
    async fn a_closed_lane_semaphore_ends_the_wait_refused_and_holds_nothing() -> TestResult {
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let executor = WorkerLanes::isolated(1, 1_000).collection;
        executor.operations.close();
        let refusal =
            rift_tracing::traced!(component = "index", operation = "index.build", async {
                executor.run("closed operation", || Ok(())).await
            })
            .await
            .expect_err("a closed semaphore admits nothing");
        assert_eq!(refusal.slug(), errors::server::read_task::SLUG);
        drop(recorder);

        let records = drain.queued_records();
        let wait = records
            .iter()
            .find(|record| record.message() == "lock.wait")
            .ok_or("the wait closed with a record")?;
        let wait: serde_json::Value = serde_json::from_str(wait.fields())?;
        assert_eq!(wait["lock.name"], Collection::LOCK, "{wait}");
        assert_eq!(wait["outcome"], "refused", "{wait}");
        assert!(
            records.iter().all(|record| record.message() != "lock.held"),
            "a refused wait records no hold"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_lane_preserves_work_error() {
        let executor = WorkerLanes::isolated(1, 1_000).read;
        let error = executor
            .run(
                "refused operation",
                || -> Result<(), rift_error::RiftError> {
                    errors::server::read_unsupported()
                        .capability("probe")
                        .fail()
                },
            )
            .await
            .expect_err("work refusal must survive the lane");
        assert_eq!(error.slug(), errors::server::read_unsupported::SLUG);
    }

    #[tokio::test]
    async fn each_lane_runs_parallel_work_on_its_own_named_bounded_pool() {
        use rayon::prelude::IntoParallelIterator as _;
        use rayon::prelude::ParallelIterator as _;

        let configuration = rift_protocol::configuration::ServerConfiguration {
            num_workers: 2,
            ..Default::default()
        };
        let lanes = WorkerLanes::for_configuration(&configuration, None)
            .expect("accepted worker configuration must build pools");
        let names = || {
            let names = (0..16)
                .into_par_iter()
                .map(|_| {
                    std::thread::current()
                        .name()
                        .expect("Rayon worker must have a name")
                        .to_owned()
                })
                .collect::<Vec<_>>();
            Ok((rayon::current_num_threads(), names))
        };
        let (read_workers, read_names) = lanes
            .read
            .run("pool worker names", names)
            .await
            .expect("parallel work must run inside the read pool");
        let (collection_workers, collection_names) = lanes
            .collection
            .run("pool worker names", names)
            .await
            .expect("parallel work must run inside the collection pool");
        assert_eq!(read_workers, 2, "the read pool is bounded by num_workers");
        assert_eq!(
            collection_workers, 2,
            "the collection pool is bounded by num_workers"
        );
        assert!(
            !read_names.is_empty() && read_names.iter().all(|name| name.starts_with("rift-read-")),
            "every parallel read task runs on a named read worker: {read_names:?}"
        );
        assert!(
            !collection_names.is_empty()
                && collection_names
                    .iter()
                    .all(|name| name.starts_with("rift-index-")),
            "every parallel collection task runs on a named index worker: {collection_names:?}"
        );
    }

    #[tokio::test]
    async fn a_lane_classifies_worker_panic_as_join_failure() {
        let executor = WorkerLanes::isolated(1, 1_000).read;
        let error = executor
            .run(
                "panicking operation",
                || -> Result<(), rift_server::RiftError> { panic!("test blocking worker panic") },
            )
            .await
            .expect_err("worker panic must become task failure");
        assert_eq!(error.slug(), errors::server::read_task::SLUG);
        assert!(
            error
                .context()
                .any(|(key, value)| { key == "operation" && value == "panicking operation" })
        );
        assert!(
            error
                .context()
                .any(|(key, value)| key == "detail" && value.contains("panic"))
        );
        executor
            .run("operation after panic", || Ok(()))
            .await
            .expect("panicked worker must release its capacity permit");
    }

    /// A collection reads each lane's available and used permits, until the lanes drop.
    #[tokio::test]
    async fn a_collection_reads_the_permits_of_each_lane() -> TestResult {
        let (recorder, _drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let lanes = WorkerLanes::isolated(2, 1_000);
        let held = Arc::clone(&lanes.collection.operations)
            .acquire_owned()
            .await?;
        let snapshot = recorder.metrics();
        let permits = |lane, state| {
            snapshot
                .find(
                    "worker_pool.permit.count",
                    &[
                        ("worker_pool.lane", lane),
                        ("worker_pool.permit.state", state),
                    ],
                )
                .map(|series| series.value().clone())
        };
        assert_eq!(
            permits("collection", "available"),
            Some(rift_tracing::SeriesValue::Sum(1.0))
        );
        assert_eq!(
            permits("collection", "used"),
            Some(rift_tracing::SeriesValue::Sum(1.0))
        );
        assert_eq!(
            permits("read", "available"),
            Some(rift_tracing::SeriesValue::Sum(2.0))
        );
        assert_eq!(
            permits("read", "used"),
            Some(rift_tracing::SeriesValue::Sum(0.0))
        );
        drop(held);
        drop(lanes);
        assert!(
            recorder
                .metrics()
                .find(
                    "worker_pool.permit.count",
                    &[("worker_pool.permit.state", "available")],
                )
                .is_none(),
            "dropped lanes report no permit"
        );
        Ok(())
    }
}
