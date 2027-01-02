//! Reads, collection and validation have separate admission queues. CPU work
//! shares one server pool. Blocking waits can give the worker back between steps.

use std::marker::PhantomData;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use rayon::ThreadPool;
use rift_error::{RiftError, errors};
use rift_index::repository_generation::WorkCapacity;
use rift_protocol::configuration::{SERVER_CPU_MAX, ServerConfiguration};
use rift_search::sparql::QueryCancellation;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::collection_gate::{CollectionGate, CollectionTurn};
use crate::metrics::SCOPE;

/// Schedules CPU work without occupying a Tokio blocking thread while the pool is busy.
/// A panic drops the sender and is reported to the waiting task.
pub(crate) async fn on_pool<T: Send + 'static>(
    pool: &ThreadPool,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, tokio::sync::oneshot::error::RecvError> {
    let (job, answer) = worker_job(work);
    pool.spawn(job);
    answer.await
}

/// Only the ready CPU step goes into the read queue. Its blocking
/// coordinator keeps the permits and any wait for shared preparation.
fn read_step<T: Send + 'static>(
    kind: builds::Step,
    operation: &'static str,
    workers: Option<&BuildPool>,
    pool: &ThreadPool,
    work: impl FnOnce() -> Result<T, RiftError> + Send + 'static,
) -> Result<T, RiftError> {
    let parent = rift_tracing::Span::current();
    let budget = rift_analysis::ResolutionBudget::current();
    let run = move || budget.enter(|| parent.in_scope(work));
    let Some(workers) = workers else {
        return pool.install(run);
    };
    workers
        .submit_step(kind, run)
        .blocking_recv()
        .map_err(|_| {
            errors::server::read_task()
                .operation(operation)
                .detail("worker panicked")
                .error()
        })?
}

fn worker_job<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> (
    impl FnOnce() + Send + 'static,
    tokio::sync::oneshot::Receiver<T>,
) {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let job = move || {
        if let Ok(value) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)) {
            let _ = sender.send(value);
        }
    };
    (job, receiver)
}

mod builds;
pub(crate) use builds::{BuildPool, on_build, prepare_index};

/// Stack bytes of one pool thread. Name lookups at their depth limits take 192 KiB in a release
/// build; this leaves a debug build, with its larger frames, forty times that. The memory is
/// committed only as touched.
pub(crate) const WORKER_STACK_BYTES: usize = 8 * 1024 * 1024;

pub(crate) fn flow_token() -> CancellationToken {
    REQUEST_ENDED
        .try_with(CancellationToken::child_token)
        .unwrap_or_default()
}

/// A request may abandon cold directory preparation as well as a running walk.
pub(crate) fn flow_uses(
    index: Arc<rift_index::WorkspaceIndex>,
    end: std::time::Instant,
    request: &rift_protocol::mcp_flows::FlowsToolParams,
) -> impl FnOnce(&CancellationToken) -> Result<(), RiftError> + Send + 'static {
    let request = request.clone();
    move |token| {
        if index.uses_prepared()
            || index.prepare_uses_cancellable(&|| {
                token.is_cancelled() || std::time::Instant::now() >= end
            })
        {
            Ok(())
        } else if token.is_cancelled() {
            errors::server::read_cancelled().fail()
        } else {
            Err(rift_server::ReadService::flow_bound(&request, Some(end)))
        }
    }
}

/// One publication's shared directory build, ended only by server shutdown.
/// The lane bounds concurrent builders; the publication serializes competing readers.
pub(crate) fn shared_uses(
    index: Arc<rift_index::WorkspaceIndex>,
    stopping: CancellationToken,
) -> impl FnOnce(&CancellationToken) -> Result<(), RiftError> + Send + 'static {
    move |_| {
        if index.prepare_uses_cancellable(&|| stopping.is_cancelled()) {
            Ok(())
        } else {
            errors::server::read_cancelled().fail()
        }
    }
}

/// One admitted blocking operation's worker permit, recorded under its lane's lock.
type WorkerPermit = rift_tracing::Held<tokio::sync::OwnedSemaphorePermit>;
pub(crate) type Admission = (WorkerPermit, crate::memory::Reservation);

// A commit read can be waiting for memory before it reaches the worker
// queue. Only ready CPU work can borrow a build's place. A blocking
// coordinator might itself be waiting for that build to finish.
type Loan =
    dyn Fn(&mut crate::memory::Reservation) -> Option<Box<dyn FnOnce() + Send>> + Send + Sync;

struct Borrower {
    readers: Option<Arc<AtomicUsize>>,
    start: Box<Loan>,
}

#[derive(Default)]
struct WaitingReads {
    ready: std::sync::atomic::AtomicBool,
    reads: std::sync::Mutex<std::collections::VecDeque<std::sync::Weak<Borrower>>>,
}

impl WaitingReads {
    fn offer(&self, read: &Arc<Borrower>) {
        let mut reads = self
            .reads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reads.retain(|entry| entry.strong_count() > 0);
        reads.push_back(Arc::downgrade(read));
        self.ready.store(true, Ordering::Release);
    }

    fn take(&self, memory: &mut crate::memory::Reservation) -> Option<Box<dyn FnOnce() + Send>> {
        let mut reads = self
            .reads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reads.retain(|entry| entry.strong_count() > 0);
        self.ready.store(!reads.is_empty(), Ordering::Release);
        let (index, read) = reads.iter().enumerate().find_map(|(index, next)| {
            let read = next.upgrade()?;
            if read
                .readers
                .as_ref()
                .is_some_and(|count| count.load(Ordering::Acquire) == 0)
            {
                return None;
            }
            Some((index, read))
        })?;
        let job = (read.start)(memory)?;
        reads.remove(index);
        self.ready.store(!reads.is_empty(), Ordering::Release);
        Some(job)
    }
}

fn under_budget<Kind: LaneKind, T>(
    cancellation: &CancellationToken,
    work: impl FnOnce(&CancellationToken) -> T,
) -> T {
    let token = cancellation.clone();
    let bytes = if Kind::LARGE {
        rift_search::sparql::COMPUTED_BYTES_MAX
    } else {
        WORKER_STACK_BYTES
    };
    let budget = rift_analysis::ResolutionBudget::new(bytes, move || token.is_cancelled());
    budget.enter(|| work(cancellation))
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

/// Where an operation runs. Only blocking waits and serial I/O need a Tokio thread.
#[derive(Clone, Copy)]
enum Execution {
    Compute,
    Edit,
    Blocking,
}

/// Each lane has its own metric label and lock.
pub(crate) trait LaneKind: Send + Sync + 'static {
    /// The `worker_pool.lane` label of the lane's permit readings.
    const LABEL: &'static str;
    /// Whole-workspace operations can need an entire batch in memory.
    const LARGE: bool = true;
    /// A validation job queued behind a comparison must leave memory free
    /// for the writer whose blocking thread the comparison may need.
    const PERMIT_FIRST: bool = false;
    /// The lock a permit of the lane is recorded under, waits and holds alike.
    const LOCK: &'static str;
}

tokio::task_local! {
    /// Fires when the client stops waiting for the request this task answers.
    static REQUEST_ENDED: CancellationToken;
    /// Deadline of a foreground operation outside a tool call.
    pub(crate) static OPERATION_END: tokio::time::Instant;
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

/// Stops the answer if it is waiting for a worker at or after `cutoff`.
/// A search can be running at the cutoff and queue again for a later page.
pub(crate) async fn admitted_by<T>(
    cutoff: tokio::time::Instant,
    answer: impl Future<Output = T>,
) -> Option<T> {
    use std::task::Poll;

    let waits = WORKER_WAITS.try_with(Arc::clone).unwrap_or_default();
    let mut answer = std::pin::pin!(WORKER_WAITS.scope(Arc::clone(&waits), answer));
    let mut timer = std::pin::pin!(tokio::time::sleep_until(cutoff));
    let mut elapsed = false;
    std::future::poll_fn(|cx| {
        if let Poll::Ready(value) = answer.as_mut().poll(cx) {
            return Poll::Ready(Some(value));
        }
        elapsed = elapsed || timer.as_mut().poll(cx).is_ready();
        if elapsed && waits.load(Ordering::Relaxed) != 0 {
            return Poll::Ready(None);
        }
        Poll::Pending
    })
    .await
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

/// Whether the caller stopped waiting while a synchronous step ran.
pub(crate) fn request_cancelled() -> bool {
    REQUEST_ENDED
        .try_with(CancellationToken::is_cancelled)
        .unwrap_or(false)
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
    const LARGE: bool = false;
    const LABEL: &'static str = "read";
    const LOCK: &'static str = "worker.read";
}

impl LaneKind for Collection {
    const LABEL: &'static str = "collection";
    const LOCK: &'static str = "worker.collection";
}

impl LaneKind for Validation {
    const PERMIT_FIRST: bool = true;
    const LABEL: &'static str = "validation";
    const LOCK: &'static str = "worker.validation";
}

/// The lane reads and request control steps run on.
pub(crate) type ReadLane = Lane<Read>;

/// The lane index collection runs on.
pub(crate) type CollectionLane = Lane<Collection>;

/// The lane background checks run on.
pub(crate) type ValidationLane = Lane<Validation>;

/// Separate admission queues feed the same CPU pool.
pub(crate) struct Lane<Kind> {
    pub(crate) operations: Arc<Semaphore>,
    // Kept while a writer lends its compute permit. A queued writer must
    // never take the permit back from the thread it is queued behind.
    blocking: Arc<Semaphore>,
    #[cfg(test)]
    pub(crate) refuse_work: Arc<std::sync::atomic::AtomicBool>,
    memory: Arc<crate::memory::MemoryBudget>,
    pub(crate) rayon_pool: Arc<ThreadPool>,
    builds: Option<Arc<BuildPool>>,
    waiting: Arc<WaitingReads>,
    /// The collection gate a wait for one of the lane's permits withholds turns from, and
    /// which counts the runs that answer a request: the read lane's, none on the collection
    /// lane.
    withholds: Option<CollectionGate>,
    kind: PhantomData<fn() -> Kind>,
}

impl ValidationLane {
    /// Only one comparison can run across all workspaces. Charge its full
    /// working set after taking that place. Like a short read, it must never
    /// hold the large operation lock that a request or an edit may need.
    /// Keep the serial directory walk off the compute pool. A worker
    /// waiting for part of a read there could otherwise take the whole walk.
    pub(crate) async fn run_comparison<Output: Send + 'static>(
        &self,
        cancellation: CancellationToken,
        work: impl FnOnce(&CancellationToken) -> Result<Output, RiftError> + Send + 'static,
    ) -> Result<Output, RiftError> {
        let operation = "background workspace validation";
        let worker = self.readmitted(operation, &cancellation).await?;
        let memory = self
            .memory
            .admit(rift_search::sparql::COMPUTED_BYTES_MAX as u64, false)
            .await?;
        self.run_guarded(
            (worker, memory),
            operation,
            Execution::Blocking,
            cancellation,
            move |token, _| work(token),
        )
        .await
    }
}

impl<Kind> Clone for Lane<Kind> {
    fn clone(&self) -> Self {
        Self {
            operations: Arc::clone(&self.operations),
            blocking: Arc::clone(&self.blocking),
            #[cfg(test)]
            refuse_work: Arc::clone(&self.refuse_work),
            memory: Arc::clone(&self.memory),
            rayon_pool: Arc::clone(&self.rayon_pool),
            builds: self.builds.clone(),
            waiting: Arc::clone(&self.waiting),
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
            .finish_non_exhaustive()
    }
}

impl<Kind: LaneKind> Lane<Kind> {
    pub(crate) fn memory_limit(&self) -> u64 {
        self.memory.limit()
    }

    fn new(
        workers: usize,
        withholds: Option<CollectionGate>,
        pool: &Arc<ThreadPool>,
        memory: &Arc<crate::memory::MemoryBudget>,
    ) -> Self {
        Self {
            operations: Arc::new(Semaphore::new(workers)),
            blocking: Arc::new(Semaphore::new(workers)),
            #[cfg(test)]
            refuse_work: Arc::default(),
            memory: Arc::clone(memory),
            rayon_pool: Arc::clone(pool),
            builds: None,
            waiting: Arc::default(),
            withholds,
            kind: PhantomData,
        }
    }

    /// A blocking caller waits outside the CPU pool while a worker computes.
    pub(crate) fn blocking_analysis<T: Send>(&self, work: impl FnOnce() -> T + Send) -> T {
        let parent = rift_tracing::Span::current();
        let budget = rift_analysis::ResolutionBudget::current();
        self.rayon_pool
            .install(move || budget.enter(|| parent.in_scope(work)))
    }

    /// Hand analysis from an async request to the same workers as parallel jobs.
    pub(crate) async fn analyze<T: Send + 'static>(
        &self,
        operation: &'static str,
        work: impl FnOnce() -> Result<T, RiftError> + Send + 'static,
    ) -> Result<T, RiftError> {
        self.run_while_awaited(operation, move |_| work()).await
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
        let awaited = REQUEST_ENDED
            .try_with(CancellationToken::child_token)
            .unwrap_or_default();
        let _ends_with_the_caller = awaited.clone().drop_guard();
        within_request(
            operation,
            self.run_with_cancellation(operation, awaited, work),
        )
        .await
    }

    /// A project-wide read whose shared inputs have already been prepared.
    /// No blocking thread is needed to coordinate their initialization.
    pub(crate) async fn run_large_while_awaited<Output>(
        &self,
        operation: &'static str,
        work: impl FnOnce(&CancellationToken) -> Result<Output, RiftError> + Send + 'static,
    ) -> Result<Output, RiftError>
    where
        Output: Send + 'static,
    {
        let awaited = REQUEST_ENDED
            .try_with(CancellationToken::child_token)
            .unwrap_or_default();
        let _ends_with_the_caller = awaited.clone().drop_guard();
        within_request(
            operation,
            self.large_read(operation, awaited, true, None, move |token, _| work(token)),
        )
        .await
    }

    /// As [`Self::run_while_awaited`], with `prepare` ahead of `work`: it fills the values
    /// `work` shares with other callers, and can take long the first time.
    ///
    /// The blocking thread waits between the two steps. The index schedules its
    /// preparation on the shared workers. Reserve for a project-wide read before
    /// starting either step.
    pub(crate) async fn run_prepared_while_awaited<Output>(
        &self,
        operation: &'static str,
        prepare: impl FnOnce(&CancellationToken) -> Result<(), RiftError> + Send + 'static,
        work: impl FnOnce(&CancellationToken) -> Result<Output, RiftError> + Send + 'static,
    ) -> Result<Output, RiftError>
    where
        Output: Send + 'static,
    {
        let awaited = REQUEST_ENDED
            .try_with(CancellationToken::child_token)
            .unwrap_or_default();
        let _ends_with_the_caller = awaited.clone().drop_guard();
        within_request(operation, async {
            let (permit, memory) = self
                .admit_batch(
                    operation,
                    true,
                    &awaited,
                    Box::pin(self.admitted(operation, &awaited)),
                )
                .await?;
            let reading = self.withholds.as_ref().map(CollectionGate::reading);
            let workers = self.withholds.as_ref().and_then(CollectionGate::pool);
            self.run_guarded(
                (reading, permit, memory),
                operation,
                Execution::Blocking,
                awaited,
                move |token, pool| {
                    prepare(token)?;
                    if token.is_cancelled() {
                        return errors::server::read_cancelled().fail();
                    }
                    let token = token.clone();
                    read_step(
                        builds::Step::Read,
                        operation,
                        workers.as_deref(),
                        pool,
                        move || {
                            if token.is_cancelled() {
                                return errors::server::read_cancelled().fail();
                            }
                            work(&token)
                        },
                    )
                },
            )
            .await
        })
        .await
    }

    /// A request waits until its deadline or cancellation. Background work waits
    /// until a worker becomes free or the server stops.
    async fn admitted(
        &self,
        operation: &'static str,
        cancellation: &CancellationToken,
    ) -> Result<WorkerPermit, RiftError> {
        #[cfg(test)]
        if self.refuse_work.load(Ordering::Relaxed) {
            return errors::server::read_task()
                .operation(operation)
                .detail("worker refused the operation")
                .fail();
        }
        let queue = rift_tracing::debug_span!(
            "worker.queue",
            component = "worker",
            operation = "worker.queue",
            work = operation,
            lane = Kind::LABEL
        );
        queue.in_scope(|| {
            rift_tracing::debug!(work = operation, "worker admission started");
        });
        let operations = Arc::clone(&self.operations);
        // Only successful admissions count against the head start reads get.
        let withheld = self.withholds.as_ref().map(CollectionGate::read_waiting);
        let waiting = rift_tracing::lock(Kind::LOCK)
            .acquire_fallible(queue.instrument(permit(operations, operation)));
        let permit = tokio::select! {
            biased;
            () = cancellation.cancelled() => return errors::server::read_cancelled().fail(),
            () = request_ended() => {
                return errors::server::read_cancelled().fail();
            }
            waited = waiting => {
                waited?
            }
        };
        if let Some(waiting) = withheld {
            waiting.admitted();
        }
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
        let permit = self.admit(operation, &cancellation).await?;
        self.run_compute(permit, operation, cancellation, work)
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
        if self.withholds.is_some() {
            return Box::pin(self.large_read(
                operation,
                cancellation,
                false,
                None,
                move |token, _| work(token),
            ))
            .await;
        }
        let permit = self
            .admit_batch(
                operation,
                true,
                &cancellation,
                Box::pin(self.readmitted(operation, &cancellation)),
            )
            .await?;
        self.run_compute(permit, operation, cancellation, work)
            .await
    }

    /// A file turn lends the same large reservation to one read on this
    /// worker. A parallel branch can offer a turn but cannot lend it twice.
    /// No worker waits for admission, another worker or a blocking thread.
    fn run_compute<Output: Send + 'static>(
        &self,
        (worker, memory): Admission,
        operation: &'static str,
        cancellation: CancellationToken,
        work: impl FnOnce(&CancellationToken) -> Result<Output, RiftError> + Send + 'static,
    ) -> impl Future<Output = Result<Output, RiftError>> + Send {
        let reading = self.withholds.as_ref().map(CollectionGate::reading);
        let builds = self.builds.clone();
        let waiting = Arc::clone(&self.waiting);
        self.run_guarded(
            (reading, worker),
            operation,
            Execution::Compute,
            cancellation,
            move |token, _| {
                let Some(builds) = builds else {
                    let _memory = memory;
                    return work(token);
                };
                let memory = std::sync::Mutex::new(memory);
                let between = builds.file_turn(move || {
                    if waiting.ready.load(Ordering::Acquire)
                        && let Ok(mut held) = memory.try_lock()
                        && let Some(read) = waiting.take(&mut held)
                    {
                        builds::run_step(builds::Step::Read, read);
                        true
                    } else {
                        false
                    }
                });
                rift_index::with_read_turns(Some(between), || work(token))
            },
        )
    }

    /// One loan advances a shared revision by one file. The preparation
    /// stays queued for normal admission even if the last reader leaves.
    pub(crate) async fn revision<Output: Send + 'static>(
        &self,
        cancellation: CancellationToken,
        readers: Arc<AtomicUsize>,
        borrowed: Arc<std::sync::atomic::AtomicBool>,
        mut job: futures_util::future::BoxFuture<'static, Result<Output, RiftError>>,
    ) -> Result<Output, RiftError> {
        use futures_util::FutureExt as _;

        loop {
            let loan = Arc::clone(&borrowed);
            let (next, answer) = self
                .large_read(
                    "revision workspace read",
                    cancellation.clone(),
                    false,
                    Some(Arc::clone(&readers)),
                    move |_, lent| {
                        loan.store(lent, Ordering::Relaxed);
                        let answer = job.as_mut().now_or_never();
                        Ok((job, answer))
                    },
                )
                .await?;
            if let Some(result) = answer {
                return result;
            }
            job = next;
        }
    }

    async fn large_read<Output: Send + 'static>(
        &self,
        operation: &'static str,
        cancellation: CancellationToken,
        awaited: bool,
        readers: Option<Arc<AtomicUsize>>,
        work: impl FnOnce(&CancellationToken, bool) -> Result<Output, RiftError> + Send + 'static,
    ) -> Result<Output, RiftError> {
        use futures_util::FutureExt as _;

        let gate = self.withholds.as_ref().filter(|_| awaited);
        let mut reserve = Box::pin(self.reserve(operation, true, &cancellation));
        let (memory, work) = if let Some(result) = reserve.as_mut().now_or_never() {
            (result?, work)
        } else {
            // Normal admission and the build compete for one closure.
            // Dropping the future withdraws its weak entry from the queue.
            let (send, mut started) = tokio::sync::oneshot::channel();
            let pending = Arc::new(std::sync::Mutex::new(Some((work, send))));
            let offered = Arc::clone(&pending);
            let operations = Arc::clone(&self.operations);
            let counting = gate.cloned();
            let stop = cancellation.clone();
            let span = rift_tracing::Span::current();
            let borrower = Arc::new(Borrower {
                readers,
                start: Box::new(move |memory| {
                    let permit = rift_tracing::lock(Kind::LOCK)
                        .try_acquire(|| Arc::clone(&operations).try_acquire_owned())
                        .ok()?;
                    let mut pending = offered
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let (_, send) = pending.as_ref()?;
                    if send.is_closed() || !memory.lend_batch() {
                        return None;
                    }
                    let (work, send) = pending.take()?;
                    drop(pending);
                    let reading = counting.as_ref().map(CollectionGate::reading);
                    let token = stop.clone();
                    let parent = span.clone();
                    let (run, answer) = worker_job(move || {
                        let _held = (permit, reading);
                        if token.is_cancelled() {
                            return errors::server::read_cancelled().fail();
                        }
                        parent
                            .in_scope(|| under_budget::<Kind, _>(&token, |token| work(token, true)))
                    });
                    send.send(answer).ok()?;
                    Some(Box::new(run))
                }),
            });
            self.waiting.offer(&borrower);
            let failed = |_| {
                errors::server::read_task()
                    .operation(operation)
                    .detail("worker panicked")
                    .error()
            };
            let result = tokio::select! {
                answer = &mut started => {
                    drop(reserve);
                    return answer.map_err(failed)?.await.map_err(failed)?;
                },
                result = &mut reserve => result,
            };
            drop(borrower);
            let remaining = pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            let Some((work, _)) = remaining else {
                drop(result);
                return started.await.map_err(failed)?.await.map_err(failed)?;
            };
            (result?, work)
        };
        drop(reserve);
        let permit = if awaited {
            self.admitted(operation, &cancellation).await?
        } else {
            self.readmitted(operation, &cancellation).await?
        };
        let reading = gate.map(CollectionGate::reading);
        self.run_guarded(
            (reading, permit, memory),
            operation,
            Execution::Compute,
            cancellation,
            move |token, _| work(token, false),
        )
        .await
    }

    /// Take a batch and a worker again after yielding to an edit.
    pub(crate) async fn resume(
        &self,
        operation: &'static str,
        cancellation: &CancellationToken,
    ) -> Result<Admission, RiftError> {
        self.admit_batch(
            operation,
            Kind::LARGE,
            cancellation,
            self.readmitted(operation, cancellation),
        )
        .await
    }

    /// Queue for the blocking pool before taking any permit a running
    /// publication needs to resume. Hold the place until the blocking task returns.
    pub(crate) async fn admit_blocking(
        &self,
        operation: &'static str,
        cancellation: &CancellationToken,
    ) -> Result<(tokio::sync::OwnedSemaphorePermit, Admission), RiftError> {
        let place = tokio::select! {
            biased;
            () = cancellation.cancelled() => return errors::server::read_cancelled().fail(),
            () = request_ended() => return errors::server::read_cancelled().fail(),
            place = wait_for_worker(Arc::clone(&self.blocking).acquire_owned(), operation) => place?.map_err(|error| {
                errors::server::read_task().operation(operation).detail(error.to_string()).error()
            })?,
        };
        let permit = Box::pin(self.admit(operation, cancellation)).await?;
        Ok((place, permit))
    }

    /// Admits one operation under one of the lane's permits. A serial database write runs
    /// on Tokio's blocking thread; its CPU batches can enter the lane's pool.
    #[cfg(test)]
    pub(crate) async fn run_on_blocking_thread<Output>(
        &self,
        operation: &'static str,
        cancellation: CancellationToken,
        work: impl FnOnce(&CancellationToken, &ThreadPool) -> Result<Output, RiftError> + Send + 'static,
    ) -> Result<Output, RiftError>
    where
        Output: Send + 'static,
    {
        let (place, permit) = self.admit_blocking(operation, &cancellation).await?;
        self.run_admitted(permit, operation, cancellation, move |token, pool| {
            let _place = place;
            work(token, pool)
        })
        .await
    }

    /// Admits one blocking operation and lends it its permit:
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
        self.run_steps(
            operation,
            cancellation,
            || std::future::ready(Ok(None)),
            move |token, pool, capacity| async move { work(&token, &pool, &capacity) },
        )
        .await
    }

    /// Each batch starts and ends on a blocking thread. CPU steps go through
    /// the collection lane's build queue. Between batches a save can claim
    /// the collection turn, blocking place, worker and memory reservation.
    pub(crate) async fn run_steps<Output, Before, F>(
        &self,
        operation: &'static str,
        cancellation: CancellationToken,
        mut before: impl FnMut() -> Before,
        work: impl FnOnce(CancellationToken, Arc<ThreadPool>, Arc<dyn WorkCapacity>) -> F,
    ) -> Result<Output, RiftError>
    where
        Before: Future<Output = Result<Option<CollectionTurn>, RiftError>>,
        F: Future<Output = Result<Output, RiftError>> + Send + 'static,
        Output: Send + 'static,
    {
        use futures_util::FutureExt as _;

        let lent = Arc::new(LentPermit {
            lane: self.clone(),
            operation,
            cancellation: cancellation.clone(),
            runtime: tokio::runtime::Handle::current(),
            permit: std::sync::Mutex::new(None),
            compute: std::sync::atomic::AtomicBool::new(false),
        });
        let mut task = Box::pin(work(
            cancellation.clone(),
            Arc::clone(&self.rayon_pool),
            Arc::clone(&lent) as Arc<dyn WorkCapacity>,
        ));
        loop {
            let turn = tokio::select! {
                () = cancellation.cancelled() => return errors::server::read_cancelled().fail(),
                turn = before() => turn?,
            };
            let (place, permit) = self.admit_blocking(operation, &cancellation).await?;
            *lent.held() = Some(permit);
            // Keep admission while the same batch moves to the shared CPU pool
            // and back. Only the blocking thread waits for the database.
            let guard = Arc::new((turn, place));
            let mut execution = Execution::Blocking;
            loop {
                let (next, answer) = self
                    .run_guarded(
                        Arc::clone(&guard),
                        operation,
                        execution,
                        cancellation.clone(),
                        move |_, _| {
                            let answer = task.as_mut().now_or_never();
                            Ok((task, answer))
                        },
                    )
                    .await?;
                if let Some(answer) = answer {
                    lent.give_back();
                    return answer;
                }
                task = next;
                execution = match execution {
                    Execution::Compute | Execution::Edit => Execution::Blocking,
                    Execution::Blocking if lent.compute.swap(false, Ordering::Relaxed) => {
                        if lent.held().is_none() {
                            let permit = self.resume(operation, &cancellation).await?;
                            *lent.held() = Some(permit);
                        }
                        Execution::Compute
                    }
                    Execution::Blocking => break,
                };
            }
            lent.give_back();
        }
    }

    /// Takes a permit before taking any lock the operation needs.
    pub(crate) async fn admit(
        &self,
        operation: &'static str,
        cancellation: &CancellationToken,
    ) -> Result<Admission, RiftError> {
        // The admission's timer and lock records live on the heap: every blocking operation
        // awaits this body, and its callers' futures sit near `clippy::large_futures`.
        self.admit_batch(
            operation,
            Kind::LARGE,
            cancellation,
            Box::pin(self.admitted(operation, cancellation)),
        )
        .await
    }

    async fn admit_batch(
        &self,
        operation: &'static str,
        large: bool,
        cancellation: &CancellationToken,
        worker: impl Future<Output = Result<WorkerPermit, RiftError>>,
    ) -> Result<Admission, RiftError> {
        let memory = self.reserve(operation, large, cancellation);
        if Kind::PERMIT_FIRST {
            return Ok((worker.await?, memory.await?));
        }
        // Reads and collection leave workers free while they wait for memory.
        let memory = memory.await?;
        Ok((worker.await?, memory))
    }

    async fn reserve(
        &self,
        operation: &'static str,
        large: bool,
        cancellation: &CancellationToken,
    ) -> Result<crate::memory::Reservation, RiftError> {
        let bytes = if large {
            rift_search::sparql::COMPUTED_BYTES_MAX as u64
        } else {
            WORKER_STACK_BYTES as u64
        };
        tokio::select! {
            biased;
            () = cancellation.cancelled() => errors::server::read_cancelled().fail(),
            () = request_ended() => errors::server::read_cancelled().fail(),
            result = Box::pin(wait_for_worker(self.memory.admit(bytes, large), operation)) => result?,
        }
    }

    /// Waits for a permit an operation gave back, or one no request waits on, until
    /// `cancellation`. An
    /// operation admitted before keeps what it has done and waits its turn behind the
    /// permits' holders.
    pub(crate) async fn readmitted(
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
        permit: Admission,
        operation: &'static str,
        cancellation: CancellationToken,
        work: impl FnOnce(&CancellationToken, &ThreadPool) -> Result<Output, RiftError> + Send + 'static,
    ) -> Result<Output, RiftError>
    where
        Output: Send + 'static,
    {
        // Counted until the work ends, which can be after its caller stopped waiting.
        let reading = self.withholds.as_ref().map(CollectionGate::reading);
        self.run_guarded(
            (reading, permit),
            operation,
            Execution::Blocking,
            cancellation,
            work,
        )
        .await
    }

    /// Keeps the permit and memory reservation until the worker returns.
    async fn run_guarded<Permit, Output>(
        &self,
        permit: Permit,
        operation: &'static str,
        execution: Execution,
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
                let pool = Arc::clone(&rayon_pool);
                let queued = WorkerWait::begin();
                // Other lanes can still occupy the shared pool after we get
                // our permit. A foreground operation pays for that wait too.
                let (started, waiting) = if OPERATION_END.try_with(|_| ()).is_ok() {
                    let (send, receive) = tokio::sync::oneshot::channel();
                    (Some(send), Some(receive))
                } else {
                    (None, None)
                };
                let stop = cancellation.clone();
                let read = self.withholds.is_some();
                let run = move || {
                    drop(queued);
                    let _held = permit;
                    if started.is_some_and(|send| send.send(()).is_err())
                        || (read && cancellation.is_cancelled())
                    {
                        return errors::server::read_cancelled().fail();
                    }
                    parent.in_scope(|| {
                        rift_tracing::debug!(work = operation, "worker execution started");
                        under_budget::<Kind, _>(&cancellation, |token| work(token, &pool))
                    })
                };
                let mut answer = std::pin::pin!(async move {
                    match execution {
                        Execution::Blocking => tokio::task::spawn_blocking(run)
                            .await
                            .map_err(|error| error.to_string()),
                        Execution::Compute | Execution::Edit => match &self.builds {
                            Some(builds) if matches!(execution, Execution::Edit) => {
                                builds.submit_step(builds::Step::Edit, run).await
                            }
                            Some(builds) => return builds.writer_cpu(operation, stop, run).await,
                            None => match self.withholds.as_ref().and_then(CollectionGate::pool) {
                                Some(pool) => pool.submit_read(run).await,
                                None => on_pool(&rayon_pool, run).await,
                            },
                        }
                        .map_err(|_| "worker panicked".to_owned()),
                    }
                    .map_err(|detail| {
                        errors::server::read_task()
                            .operation(operation)
                            .detail(detail)
                            .error()
                    })?
                });
                if let Some(waiting) = waiting {
                    tokio::select! {
                        biased;
                        result = &mut answer => return result,
                        started = wait_for_worker(waiting, operation) => {
                            // A worker panic closes the channel. The join reports it.
                            let _ = started?;
                        }
                    }
                }
                answer.await
            }),
        )
        .await
    }
}

impl Lane<Collection> {
    /// Keep the turn with the worker even if the caller leaves. Both capture
    /// and publication of a saved edit can run between files of a whole build.
    pub(crate) async fn run_rebuild<T: Send + 'static>(
        &self,
        operation: &'static str,
        turn: Arc<CollectionTurn>,
        work: impl FnOnce() -> Result<T, RiftError> + Send + 'static,
    ) -> Result<T, RiftError> {
        if turn.is_edit() {
            let token = CancellationToken::new();
            let permit = self.admit(operation, &token).await?;
            self.run_guarded(
                (turn, permit),
                operation,
                Execution::Edit,
                token,
                move |_, _| work(),
            )
            .await
        } else {
            self.run(operation, move || {
                let _turn = turn;
                work()
            })
            .await
        }
    }
}

/// One batch holds its worker and memory together. Between batches an edit
/// can take both, even when the memory budget admits only one large operation.
struct LentPermit<Kind> {
    lane: Lane<Kind>,
    operation: &'static str,
    cancellation: CancellationToken,
    /// The runtime a blocking thread waits for a permit on.
    runtime: tokio::runtime::Handle,
    permit: std::sync::Mutex<Option<Admission>>,
    compute: std::sync::atomic::AtomicBool,
}

impl<Kind> LentPermit<Kind> {
    fn held(&self) -> std::sync::MutexGuard<'_, Option<Admission>> {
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
    fn lend_projection(&self, bytes: usize) -> Option<(&ThreadPool, Box<dyn Send>)> {
        // A build can be using the entire pool, including the writer's
        // worker, to parse a different checkout. Never put a speculative
        // projection behind it and make the write wait for its return.
        if self.cancellation.is_cancelled()
            || self.lane.memory.under_pressure()
            || self.lane.memory.has_competing_work()
        {
            return None;
        }
        let mut held = self.held();
        held.as_ref()?;
        let charge = self.lane.memory.listing();
        charge(bytes, 0).ok()?;
        Some((&self.lane.rayon_pool, Box::new((held.take()?, charge))))
    }

    fn start_compute(&self) {
        self.compute.store(true, Ordering::Relaxed);
    }

    fn give_back(&self) {
        drop(self.held().take());
    }

    fn take(&self) -> Result<(), RiftError> {
        if self.held().is_some() {
            return Ok(());
        }
        let permit = self
            .runtime
            .block_on(self.lane.resume(self.operation, &self.cancellation))?;
        *self.held() = Some(permit);
        Ok(())
    }
}

/// Charge a read to the current phase, including admission. Dropping the
/// read cancels its own work while shared preparations keep their stop token.
fn within_request<T>(
    operation: &'static str,
    read: impl Future<Output = Result<T, RiftError>>,
) -> impl Future<Output = Result<T, RiftError>> {
    // Keep the full read out of the caller's future, with or without a deadline.
    Box::pin(async move {
        let Ok(end) = crate::server::LIST_DEADLINE.try_with(|deadline| deadline.at()) else {
            return read.await;
        };
        let expired = || {
            errors::server::read_unavailable()
                .operation(operation)
                .detail("the request deadline elapsed")
                .error()
        };
        if tokio::time::Instant::now() >= end {
            return Err(expired());
        }
        tokio::time::timeout_at(end, read)
            .await
            .map_err(|_| expired())?
    })
}

/// Memory and capacity waits spend the same operation deadline.
async fn wait_for_worker<T>(
    turn: impl Future<Output = T>,
    operation: &'static str,
) -> Result<T, RiftError> {
    let _waits = WorkerWait::begin();
    let acquired = if let Ok(end) = OPERATION_END.try_with(|end| *end) {
        tokio::time::timeout_at(end, turn).await.map_err(|_| {
            rift_tracing::publish_in_flight("operation_timeout");
            errors::server::read_unavailable()
                .operation(operation)
                .detail("waiting for a free worker took the remaining time")
                .error()
        })?
    } else {
        turn.await
    };
    Ok(acquired)
}

/// Records the wait as part of the foreground operation that needs a worker.
async fn permit(
    operations: Arc<Semaphore>,
    operation: &'static str,
) -> Result<tokio::sync::OwnedSemaphorePermit, rift_tracing::Refusal<RiftError>> {
    let acquired = wait_for_worker(operations.acquire_owned(), operation)
        .await
        .map_err(rift_tracing::Refusal::Timeout)?;
    acquired.map_err(|closed| {
        rift_tracing::Refusal::Refused(
            errors::server::read_task()
                .operation(operation)
                .detail(closed.to_string())
                .error(),
        )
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
#[derive(Clone)]
pub(crate) struct WorkerLanes {
    pub(crate) memory: Arc<crate::memory::MemoryBudget>,
    pub(crate) read: ReadLane,
    pub(crate) collection: CollectionLane,
    pub(crate) validation: ValidationLane,
    /// The order the process's builds take their collection turns in.
    pub(crate) gate: CollectionGate,
    /// The graph queries that may run at once, beside the read permits: one fewer than those,
    /// and one at least.
    graph_queries: Arc<Semaphore>,
    pub(crate) comparisons: Arc<crate::server::comparisons::Comparisons>,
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
    #[cfg(test)]
    pub(crate) fn hold_tool_workers(&self) -> [tokio::sync::OwnedSemaphorePermit; 2] {
        [&self.read.operations, &self.graph_queries]
            .map(|lane| Arc::clone(lane).try_acquire_owned().expect("idle worker"))
    }

    /// Sizes the lanes from one accepted `[server]` table. `main`
    /// names the main worktree the gate puts ahead of the others; with none, every
    /// workspace collects as the main one.
    pub(crate) fn for_configuration(
        server: &ServerConfiguration,
        main: Option<&std::path::Path>,
    ) -> Result<Self, RiftError> {
        // Acceptance bounds the value to 1..=SERVER_CPU_MAX, so
        // the clamp only guards the usize conversion.
        let workers = usize::try_from(server.limits.cpu.min(SERVER_CPU_MAX))
            .unwrap_or(1)
            .max(1);
        Self::sized(
            workers,
            CollectionGate::new(main.map(std::path::Path::to_path_buf))
                .with_memory(server.limits.memory.bytes()),
        )
    }

    fn sized(workers: usize, gate: CollectionGate) -> Result<Self, RiftError> {
        let builds = BuildPool::new(workers).map_err(|error| {
            errors::server::read_task()
                .operation("server worker pool")
                .detail(error.to_string())
                .error()
        })?;
        let pool = Arc::clone(&builds.workers);
        let gate = gate.beside_with(workers).with_pool(Arc::clone(&builds));
        let read = ReadLane::new(workers, Some(gate.clone()), &pool, &gate.memory);
        let mut collection = CollectionLane::new(workers, None, &pool, &gate.memory);
        collection.builds = Some(Arc::clone(&builds));
        collection.waiting = Arc::clone(&read.waiting);
        let validation = ValidationLane::new(1, None, &pool, &gate.memory);
        let memory = Arc::clone(&gate.memory);
        let admissions = Arc::clone(&gate.memory);
        let parsers = Arc::clone(&gate.memory);
        let content_cache = rift_index::WorkspaceContentCache::default().with_workers(
            builds,
            gate.memory.limit(),
            Arc::clone(&gate.memory.pressure),
            move |bytes| memory.syntax(bytes),
            move || admissions.has_competing_work(),
            move || parsers.syntax_alone(),
        );
        Ok(Self {
            memory: Arc::clone(&gate.memory),
            _permit_readings: permit_readings(&read, &collection, workers),
            read,
            collection,
            validation,
            gate,
            comparisons: Arc::default(),
            graph_queries: Arc::new(Semaphore::new(workers.saturating_sub(1).max(1))),
            content_cache,
        })
    }

    /// Runs one graph query for its caller alone, in one of the places graph queries have to
    /// themselves. It can compute for seconds, so it takes no read permit: the short steps of
    /// all requests keep every one of them while queries run.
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
        let queued = WorkerWait::begin();
        let workers = self.gate.pool();
        self.run_query(
            operation,
            true,
            self.graph_place(operation),
            move |token, pool| {
                let token = token.clone();
                read_step(
                    builds::Step::Graph,
                    operation,
                    workers.as_deref(),
                    pool,
                    move || {
                        drop(queued);
                        if token.is_cancelled() {
                            return errors::server::read_cancelled().fail();
                        }
                        work(&token)
                    },
                )
            },
        )
        .await
    }

    async fn graph_place(&self, operation: &'static str) -> Result<WorkerPermit, RiftError> {
        let places = Arc::clone(&self.graph_queries);
        Box::pin(rift_tracing::lock(GRAPH_QUERY_PLACE).acquire_fallible(permit(places, operation)))
            .await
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
        self.run_query(
            operation,
            false,
            self.read.admitted(operation, &unended),
            move |token, _| work(token),
        )
        .await
    }

    /// Keeps a query place across CPU steps. A wait between steps stays outside
    /// the pool so a worker waiting for a parallel part cannot steal a blocking wait.
    async fn run_query<Output>(
        &self,
        operation: &'static str,
        large: bool,
        admission: impl Future<Output = Result<WorkerPermit, RiftError>> + Send,
        work: impl FnOnce(&QueryCancellation, &ThreadPool) -> Result<Output, RiftError> + Send + 'static,
    ) -> Result<Output, RiftError>
    where
        Output: Send + 'static,
    {
        let cancellation = QueryCancellation::new();
        let _ends_with_the_caller = EndsWithItsCaller(cancellation.clone());
        let answer = async {
            let permit = admission.await?;
            let token = CancellationToken::new();
            let memory = self.read.reserve(operation, large, &token).await?;
            let reading = self.gate.reading();
            self.read
                .run_guarded(
                    (reading, permit, memory),
                    operation,
                    if large {
                        Execution::Blocking
                    } else {
                        Execution::Compute
                    },
                    token,
                    move |_, pool| {
                        if cancellation.is_cancelled() {
                            return errors::server::read_cancelled().fail();
                        }
                        work(&cancellation, pool)
                    },
                )
                .await
        };
        tokio::select! {
            biased;
            () = request_ended() => errors::server::read_cancelled().fail(),
            answer = answer => answer,
        }
    }

    /// Keep a normal read reservation until every waiting caller has its page.
    pub(crate) async fn comparison_memory(
        &self,
        token: &CancellationToken,
    ) -> Result<crate::memory::Reservation, RiftError> {
        self.read
            .reserve("commit comparison", Read::LARGE, token)
            .await
    }

    pub(crate) async fn comparison_step<T: Send + 'static>(
        &self,
        cancellation: CancellationToken,
        work: impl FnOnce(&CancellationToken) -> Result<T, RiftError> + Send + 'static,
    ) -> Result<T, RiftError> {
        let operation = "commit comparison";
        let permit = self.read.readmitted(operation, &cancellation).await?;
        let reading = self.gate.reading();
        self.read
            .run_guarded(
                (permit, reading),
                operation,
                Execution::Compute,
                cancellation,
                move |token, _| work(token),
            )
            .await
    }

    /// Creates isolated lanes for deterministic capacity tests.
    #[cfg(test)]
    pub(crate) fn isolated(operations_max: usize) -> Self {
        assert!(
            operations_max > 0,
            "blocking operation capacity must be positive: operations_max={operations_max}"
        );
        Self::sized(operations_max, CollectionGate::new(None))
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
        let lanes = WorkerLanes::isolated(1);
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

    /// Both lanes run work on threads with room for more than the default 2 MiB of stack.
    #[tokio::test]
    async fn pool_threads_have_the_stack_of_deep_lookups() -> TestResult {
        const LEVELS: usize = 700;
        let lanes = WorkerLanes::isolated(1);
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
        let lanes = WorkerLanes::isolated(1);
        let query = lanes.run_graph_query("deep query", |_| Ok(descend(LEVELS)));
        assert_eq!(query.await?, LEVELS + 1);
        Ok(())
    }

    /// With every collection permit held, a read is admitted at once and runs on the read
    /// pool.
    #[tokio::test]
    async fn a_read_runs_while_collection_holds_every_permit() -> TestResult {
        let lanes = WorkerLanes::isolated(2);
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
            thread.is_some_and(|name| name.starts_with("rift-worker-")),
            "a read runs on the read pool"
        );
        drop(held);
        Ok(())
    }

    /// With every read permit held, collection is admitted at once and runs on the
    /// collection pool.
    #[tokio::test]
    async fn collection_runs_while_reads_hold_every_permit() -> TestResult {
        let lanes = WorkerLanes::isolated(2);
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
            thread.is_some_and(|name| name.starts_with("rift-worker-")),
            "collection runs on the collection pool"
        );
        drop(held);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn background_work_keeps_its_place_until_a_worker_is_free() -> TestResult {
        let collection = WorkerLanes::isolated(1).collection;
        let held = Arc::clone(&collection.operations).acquire_owned().await?;
        let stop = tokio_util::sync::CancellationToken::new();
        let waiting = collection.admit("background indexing", &stop);
        tokio::pin!(waiting);
        tokio::select! {
            biased;
            _ = &mut waiting => return Err("the worker is busy".into()),
            () = tokio::time::sleep(Duration::from_secs(31)) => {}
        }
        drop(held);
        let turn = waiting.await?;
        assert_eq!(collection.operations.available_permits(), 0);
        drop(turn);
        Ok(())
    }

    #[tokio::test]
    async fn a_lane_queues_until_capacity_returns() {
        let executor = WorkerLanes::isolated(1).read;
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
        let lane = WorkerLanes::isolated(1).read;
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
        let lane = WorkerLanes::isolated(1).read;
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

    /// A read and a graph query wait for a free worker until the caller stops waiting.
    #[tokio::test(start_paused = true)]
    async fn the_reads_that_complete_an_answer_wait_for_their_turn() -> TestResult {
        const TAKEN: Duration = Duration::from_secs(60);
        let lanes = WorkerLanes::isolated(1);

        let permit = Arc::clone(&lanes.read.operations).acquire_owned().await?;
        let step = lanes.read.run("edge step", || Ok(()));
        let mut step = Box::pin(step);
        assert!(tokio::time::timeout(TAKEN, &mut step).await.is_err());
        drop(permit);
        step.await?;

        let place = Arc::clone(&lanes.graph_queries).acquire_owned().await?;
        let query = lanes.run_graph_query("edge query", |_| Ok(()));
        let mut query = Box::pin(query);
        assert!(tokio::time::timeout(TAKEN, &mut query).await.is_err());
        drop(place);
        query.await?;
        Ok(())
    }

    /// A begun answer cannot wait for a held worker past its request deadline.
    #[tokio::test(start_paused = true)]
    async fn a_begun_answer_bounds_worker_admission_by_its_deadline() -> TestResult {
        use futures_util::FutureExt as _;
        let lane = WorkerLanes::isolated(1).read;
        let _permit = Arc::clone(&lane.operations).acquire_owned().await?;
        let deadline = crate::server::RequestDeadline::starting(Duration::ZERO);
        let read = lane.run_while_awaited("edge step", |_| Ok(()));
        let read = crate::server::LIST_DEADLINE.scope(deadline, read);
        let error = Box::pin(read)
            .now_or_never()
            .ok_or("a spent deadline must refuse without waiting")?
            .expect_err("a held worker cannot extend the request");
        assert_eq!(error.slug(), errors::server::read_unavailable::SLUG);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_spent_deadline_starts_no_worker_even_with_a_free_permit() -> TestResult {
        let lane = WorkerLanes::isolated(1).read;
        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        for large in [false, true] {
            let seen = Arc::clone(&ran);
            let deadline = crate::server::RequestDeadline::starting(Duration::ZERO);
            let work = move |_: &tokio_util::sync::CancellationToken| {
                seen.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            };
            let read = async {
                if large {
                    lane.run_large_while_awaited("edge publications", work)
                        .await
                } else {
                    lane.run_while_awaited("edge step", work).await
                }
            };
            let error = crate::server::LIST_DEADLINE
                .scope(deadline, read)
                .await
                .expect_err("the deadline passed before admission");
            assert_eq!(error.slug(), errors::server::read_unavailable::SLUG);
            assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));
            assert_eq!(lane.operations.available_permits(), 1);
        }
        Ok(())
    }

    /// Background work without a request deadline keeps the caller's original token.
    #[tokio::test]
    async fn dropping_work_without_a_deadline_does_not_cancel_its_token() -> TestResult {
        let lane = WorkerLanes::isolated(1).read;
        let token = tokio_util::sync::CancellationToken::new();
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        let (seen, saw) = tokio::sync::oneshot::channel();
        let caller = tokio::spawn(async move {
            lane.run_with_cancellation("background read", token, move |token| {
                let _ = started.send(());
                let _ = held.recv();
                let _ = seen.send(token.is_cancelled());
                Ok(())
            })
            .await
        });
        ready.await?;
        caller.abort();
        assert!(
            caller
                .await
                .expect_err("the caller was aborted")
                .is_cancelled()
        );
        release.send(())?;
        assert!(
            !saw.await?,
            "background work retains its original cancellation behavior"
        );
        Ok(())
    }

    /// Work admitted before the deadline stays held while its caller ends and cancels it.
    #[tokio::test(start_paused = true)]
    async fn a_begun_answer_bounds_admitted_work_by_its_deadline() -> TestResult {
        use futures_util::FutureExt as _;
        let lane = WorkerLanes::isolated(1).read;
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        let (seen, saw) = tokio::sync::oneshot::channel();
        let deadline = crate::server::RequestDeadline::starting(STEP_MAX);
        let read = held_read(lane.clone(), started, held, seen);
        let mut read = Box::pin(crate::server::LIST_DEADLINE.scope(deadline, read));
        // Keep the paused clock from jumping to the deadline while the
        // worker thread is starting. Advance it only after the gate is held.
        let mut ready = ready;
        loop {
            tokio::select! {
                _ = &mut read => return Err("the work must reach its gate".into()),
                reached = &mut ready => break reached?,
                () = tokio::task::yield_now() => {}
            }
        }
        tokio::time::advance(STEP_MAX).await;
        let error = read
            .as_mut()
            .now_or_never()
            .ok_or("held work must refuse at the advanced deadline")?
            .expect_err("held work cannot extend the request");
        assert_eq!(error.slug(), errors::server::read_unavailable::SLUG);
        assert_eq!(lane.operations.available_permits(), 0);
        release.send(())?;
        assert!(saw.await?);
        lane.run("next read", || Ok(())).await?;
        Ok(())
    }

    /// The client stops waiting while a read that completes its answer waits for the only
    /// permit: the wait ends, though the permit stays taken.
    #[tokio::test(start_paused = true)]
    async fn an_ended_request_ends_the_wait_of_a_read_that_completes_its_answer() -> TestResult {
        const TAKEN: Duration = Duration::from_secs(60);
        let lane = WorkerLanes::isolated(1).read;
        let _permit = Arc::clone(&lane.operations).acquire_owned().await?;
        let ended = tokio_util::sync::CancellationToken::new();
        let step = lane.run("edge step", || Ok(()));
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
            .run_query(
                "held query",
                true,
                lanes.graph_place("held query"),
                move |cancellation, pool| {
                    // Both phases run on the server pool. The simulated external
                    // wait keeps the graph place but leaves the CPU available.
                    pool.install(|| {
                        let _ = started.send(());
                    });
                    let _ = release.recv();
                    pool.install(|| {
                        let _ = seen.send(cancellation.is_cancelled());
                    });
                    Ok(())
                },
            )
            .await
    }

    /// Two graph queries fill the places beside three read workers and a third one waits: three
    /// short steps still run at once, and the third query starts once a place is free.
    #[tokio::test]
    async fn a_short_step_runs_while_graph_queries_fill_their_places() -> TestResult {
        let lanes = WorkerLanes::isolated(3);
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
        let lanes = WorkerLanes::isolated(1);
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
        let lanes = WorkerLanes::isolated(2);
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
        let lanes = WorkerLanes::isolated(1);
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
    async fn a_graph_query_waits_for_its_place_within_the_operation_time() -> TestResult {
        let lanes = WorkerLanes::isolated(1);
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        let (seen, _) = tokio::sync::oneshot::channel();
        let first = tokio::spawn(held_query(lanes.clone(), started, held, seen));
        tokio::time::timeout(STEP_MAX, ready).await??;

        let end = tokio::time::Instant::now() + Duration::from_millis(1);
        let next = lanes.run_graph_query("next query", |_| Ok(()));
        let refused = tokio::time::timeout(STEP_MAX, super::OPERATION_END.scope(end, next)).await?;
        let error = refused.expect_err("the first query holds the only place");
        assert_eq!(error.slug(), errors::server::read_unavailable::SLUG);

        release.send(())?;
        tokio::time::timeout(STEP_MAX, first).await???;
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn the_worker_cutoff_allows_running_work_but_bounds_a_later_queue() -> TestResult {
        let lane = WorkerLanes::isolated(1).read;
        let _held = Arc::clone(&lane.operations).acquire_owned().await?;
        let cutoff = tokio::time::Instant::now() + Duration::from_secs(1);
        let next_page = cutoff + Duration::from_secs(1);
        let answer = async {
            tokio::time::sleep_until(next_page).await;
            lane.run("next page", || Ok(())).await
        };
        let result = tokio::time::timeout_at(
            next_page + Duration::from_secs(1),
            super::admitted_by(cutoff, answer),
        )
        .await?;
        assert!(result.is_none());
        assert!(tokio::time::Instant::now() >= next_page);
        Ok(())
    }

    /// An answer that runs out of time tells whether a worker was missing: here the lane's one
    /// worker is held, and once it is free the answer takes it and is held by its own work.
    #[tokio::test]
    async fn a_late_answer_tells_whether_it_waited_for_a_worker() -> TestResult {
        let lane = WorkerLanes::isolated(1).read;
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
        let lane = WorkerLanes::isolated(2).read;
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

    /// A reader leaves a started shared build; its successor finds the published directory.
    #[tokio::test]
    async fn a_shared_preparation_outlives_its_reader_and_stops_with_the_server() -> TestResult {
        let directory = tempfile::tempdir()?;
        std::fs::write(
            directory.path().join("index.ts"),
            "export function cedar() {}",
        )?;
        let index = Arc::new(rift_index::WorkspaceIndex::build(
            directory.path(),
            rift_index::WorkspaceIndexLimits::default(),
            &rift_core::SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
        )?);
        let lane = WorkerLanes::isolated(1).read;
        let stopping = tokio_util::sync::CancellationToken::new();
        let prepare = super::shared_uses(Arc::clone(&index), stopping.clone());
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let first = lane.clone();
        let caller = tokio::spawn(async move {
            first
                .run_prepared_while_awaited(
                    "edge publications",
                    move |reader| {
                        let _ = started.send(());
                        let _ = held.recv();
                        prepare(reader)
                    },
                    |_| Ok(()),
                )
                .await
        });
        ready.await?;
        caller.abort();
        assert!(caller.await.is_err_and(|error| error.is_cancelled()));
        release.send(())?;
        let published = Arc::clone(&index);
        assert!(
            lane.run("prepared directory", move || Ok(published.uses_prepared()))
                .await?
        );
        assert!(index.uses_prepared());
        stopping.cancel();
        let prepare = super::shared_uses(index, stopping);
        let error = prepare(&tokio_util::sync::CancellationToken::new())
            .expect_err("shutdown ends shared preparation");
        assert_eq!(error.slug(), errors::server::read_cancelled::SLUG);
        Ok(())
    }

    #[tokio::test]
    async fn a_worker_joining_a_read_leaves_the_edit_for_a_free_worker() -> TestResult {
        tokio::time::timeout(Duration::from_secs(60), split_read_and_edit()).await?
    }

    async fn split_read_and_edit() -> TestResult {
        const WATCHDOG: Duration = Duration::from_secs(90);
        let lanes = WorkerLanes::isolated(3);
        let (ready, mut busy) = tokio::sync::mpsc::unbounded_channel();
        let (free, waiting) = std::sync::mpsc::channel::<()>();
        let (finish, held) = std::sync::mpsc::channel::<()>();
        let lane = lanes.read.clone();
        let read = tokio::spawn(async move {
            lane.run("commit read", move || {
                let origin = rayon::current_thread_index().expect("read worker");
                let waiting = std::sync::Mutex::new(waiting);
                let held = std::sync::Mutex::new(held);
                rayon::broadcast(|worker| {
                    if worker.index() != origin {
                        let release = if worker.index() == (origin + 1) % worker.num_threads() {
                            &waiting
                        } else {
                            &held
                        };
                        let _ = ready.send(());
                        let _ = release.lock().expect("one worker").recv_timeout(WATCHDOG);
                    }
                });
                Ok(())
            })
            .await
        });
        busy.recv().await.ok_or("first part")?;
        busy.recv().await.ok_or("second part")?;

        // Only the joining worker can take a job. Queue the edit first,
        // then a marker in Rayon's FIFO of work from outside the pool.
        let (release, building) = std::sync::mpsc::channel::<()>();
        let (started, mut next) = tokio::sync::mpsc::unbounded_channel();
        let marker = started.clone();
        let token = tokio_util::sync::CancellationToken::new();
        let root = std::path::Path::new("served");
        let turn = lanes
            .gate
            .edit_turn(root, lanes.gate.priority(root), &token)
            .await
            .ok_or("edit turn")?;
        let edit =
            lanes
                .collection
                .run_rebuild("filesystem index rebuild", Arc::new(turn), move || {
                    let _ = started.send("edit");
                    let _ = building.recv_timeout(WATCHDOG);
                    Ok(())
                });
        tokio::pin!(edit);
        tokio::select! {
            biased;
            result = &mut edit => return Err(format!("edit ended before release: {result:?}").into()),
            () = std::future::ready(()) => {}
        }
        lanes.read.rayon_pool.spawn(move || {
            let _ = marker.send("marker");
        });
        assert_eq!(next.recv().await, Some("marker"));
        free.send(())?;
        assert_eq!(next.recv().await, Some("edit"));
        finish.send(())?;
        read.await??;
        release.send(())?;
        edit.await?;
        Ok(())
    }

    /// A read that split its work and waits for the other part ends once that part does,
    /// while another read still fills a value it shares. In the pool, the waiting thread would
    /// have taken on the filling and held its own read until the end of it.
    #[tokio::test]
    async fn a_split_read_ends_while_another_read_prepares() -> TestResult {
        let lane = WorkerLanes::isolated(2).read;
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
            let prepare = move |_: &tokio_util::sync::CancellationToken| {
                let _ = started.send(());
                let _ = held.recv();
                Ok(())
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
        let executor = WorkerLanes::isolated(2).collection;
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

    #[tokio::test]
    async fn the_import_checks_each_blob_on_the_shared_pool() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path().to_path_buf();
        rift_history::fixture::init(&root);
        std::fs::write(root.join("a.rs"), "pub fn first() {}")?;
        rift_history::fixture::commit_all(&root, "first");
        let lane = WorkerLanes::isolated(1).collection;
        let import = lane.run_steps(
            "import",
            tokio_util::sync::CancellationToken::new(),
            || std::future::ready(Ok(None)),
            move |stop, pool, capacity| async move {
                let cache = rift_index::WorkspaceContentCache::default().for_workspace(&root)?;
                let index = publish_sources(&root, &cache)?;
                let view = cache
                    .repository_view(index.namespace(), "import")?
                    .expect("repository")
                    .with_capacity(capacity);
                let worker = AtomicBool::new(false);
                let visibility = rift_core::SourceVisibility::default();
                std::future::poll_fn(index.seed_steps(&visibility, 1, &view, || {
                    if pool.current_thread_index().is_some() {
                        worker.store(true, Ordering::Relaxed);
                    }
                    stop.is_cancelled()
                }))
                .await?;
                Ok(worker.load(Ordering::Relaxed))
            },
        );
        assert!(tokio::time::timeout(Duration::from_secs(120), import).await??);
        Ok(())
    }

    #[tokio::test]
    async fn a_save_takes_the_only_worker_between_history_versions() -> TestResult {
        tokio::time::timeout(Duration::from_secs(120), history_handoff()).await?
    }

    async fn history_handoff() -> TestResult {
        use rift_history::fixture::{commit_all, init};
        use rift_index::repository_generation::{
            GenerationChange, PublishResult, RepositoryLexicalBounds,
        };
        use tokio_util::sync::CancellationToken;

        let tmp = tempfile::tempdir()?;
        let root = tmp.path().to_path_buf();
        init(&root);
        for name in ["first", "second"] {
            std::fs::write(root.join("old.rs"), format!("pub fn {name}() {{}}"))?;
            commit_all(&root, name);
        }
        std::fs::remove_file(root.join("old.rs"))?;
        std::fs::write(root.join("live.rs"), "pub fn live() {}")?;
        let lane = WorkerLanes::isolated(1).collection;
        let token = CancellationToken::new();
        let (index, view, visibility) = lane
            .run_on_blocking_thread("prepare history", token.clone(), move |_, _| {
                let visibility = rift_core::SourceVisibility::default();
                let cache = rift_index::WorkspaceContentCache::default().for_workspace(&root)?;
                let index = publish_sources(&root, &cache)?;
                let bounds = RepositoryLexicalBounds {
                    unit_bytes_max: 65_536,
                };
                assert!(index.publish_repository_generation(
                    "history",
                    bounds,
                    false,
                    None,
                    (&visibility, 2),
                    &|| false
                )?);
                let view = cache
                    .repository_view(index.namespace(), "history")?
                    .expect("repository")
                    .selecting(&visibility);
                assert_eq!(view.unfilled_versions()?.len(), 2);
                Ok((index, view, visibility))
            })
            .await?;

        let turns = std::cell::Cell::new(0);
        let writer = view.clone();
        let path = rift_core::ProjectPath::new("live.rs")?;
        let before = || async {
            let turn = turns.get();
            turns.set(turn + 1);
            // The plan and the first version have returned. A second blocking
            // operation on the same lane must get all three permits here.
            if turn == 2 {
                assert_eq!(lane.blocking.available_permits(), 1);
                assert_eq!(lane.operations.available_permits(), 1);
                let writer = writer.clone();
                let path = path.clone();
                lane.run_on_blocking_thread("save", token.clone(), move |_, _| {
                    assert_eq!(writer.unfilled_versions()?.len(), 1);
                    let base = Some(writer.head()?.expect("checkout").id);
                    let remove = GenerationChange {
                        path: &path,
                        file: None,
                    };
                    assert!(matches!(
                        writer.publish(base, base, "saved", None, &[remove])?,
                        PublishResult::Published(_)
                    ));
                    Ok(())
                })
                .await
                .expect("save must finish before the next fill");
            }
            Ok(None)
        };
        let fill = lane
            .run_steps(
                "history",
                token.clone(),
                before,
                move |stop, _, capacity| async move {
                    index
                        .history_in_turns(
                            &visibility,
                            &view.with_capacity(capacity),
                            (65_536, None),
                            (Duration::ZERO, |_| {}),
                            &|| stop.is_cancelled(),
                        )
                        .await
                },
            )
            .await?;
        assert_eq!(turns.get(), 3);
        assert_eq!(fill.paths, 2);
        assert_eq!(writer.head()?.expect("checkout").revision, "saved");
        Ok(())
    }

    /// An operation that gave its permit back takes one again behind the holder before it
    /// goes on.
    #[tokio::test]
    async fn a_lent_permit_is_taken_again_behind_its_new_holder() -> TestResult {
        let lane = WorkerLanes::isolated(1).collection;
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

    #[tokio::test]
    async fn a_projection_is_not_queued_behind_a_build_using_the_pool() -> TestResult {
        let lane = WorkerLanes::isolated(2).collection;
        let token = tokio_util::sync::CancellationToken::new();
        let build = lane.admit("initial index preparation", &token).await?;
        lane.run_lending("publication", token, move |_, _, capacity| {
            assert!(capacity.lend_projection(1024).is_none());
            drop(build);
            assert!(capacity.lend_projection(1024).is_some());
            Ok(())
        })
        .await?;
        Ok(())
    }

    #[tokio::test]
    async fn projecting_borrows_the_only_worker_and_reserves_only_spare_memory() -> TestResult {
        let mut lane = WorkerLanes::isolated(1).collection;
        let limit = rift_search::sparql::COMPUTED_BYTES_MAX as u64 + 1024;
        lane.memory = Arc::new(crate::memory::MemoryBudget::new(limit).with_usage(|| 0));
        let permits = Arc::clone(&lane.operations);
        lane.run_lending(
            "publication",
            tokio_util::sync::CancellationToken::new(),
            move |_, pool, capacity| {
                assert!(capacity.lend_projection(1025).is_none());
                let (worker, loan) = capacity.lend_projection(1024).expect("space for one group");
                assert!(std::ptr::eq(worker, pool));
                capacity.give_back();
                assert_eq!(permits.available_permits(), 0);
                assert!(capacity.lend_projection(1).is_none());
                drop(loan);
                assert_eq!(permits.available_permits(), 1);
                capacity.take()?;
                assert!(capacity.lend_projection(1024).is_some());
                Ok(())
            },
        )
        .await?;
        Ok(())
    }

    #[tokio::test]
    async fn an_edit_gets_memory_and_a_worker_while_the_first_write_waits() -> TestResult {
        let mut lane = WorkerLanes::isolated(1).collection;
        let limit = rift_search::sparql::COMPUTED_BYTES_MAX as u64;
        lane.memory = Arc::new(crate::memory::MemoryBudget::new(limit).with_usage(|| 1));
        let (ready, waiting) = tokio::sync::oneshot::channel();
        let (resume, next) = std::sync::mpsc::channel();
        let publisher = lane.clone();
        let memory = Arc::clone(&lane.memory);
        let publication = tokio::spawn(async move {
            publisher
                .run_lending(
                    "first publication",
                    tokio_util::sync::CancellationToken::new(),
                    move |_, _, capacity| {
                        assert!(memory.under_pressure());
                        capacity.give_back();
                        let _ = ready.send(());
                        let _ = next.recv();
                        capacity.take()?;
                        assert!(
                            memory.under_pressure(),
                            "the next part reserves memory again"
                        );
                        Ok(())
                    },
                )
                .await
        });
        tokio::time::timeout(STEP_MAX, waiting).await??;
        assert_eq!(lane.operations.available_permits(), 1);
        assert!(
            !lane.memory.under_pressure(),
            "writer kept its memory admission"
        );
        tokio::time::timeout(STEP_MAX, lane.run("publish edit", || Ok(()))).await??;
        resume.send(())?;
        tokio::time::timeout(STEP_MAX, publication).await???;
        Ok(())
    }

    #[test]
    fn staged_publications_progress_with_one_blocking_thread() -> TestResult {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .enable_all()
            .build()?;
        runtime.block_on(async {
            let lane = WorkerLanes::isolated(1).collection;
            let cancellation = tokio_util::sync::CancellationToken::new();
            let cancel = cancellation.clone();
            let first = lane.clone();
            let (given, ready) = tokio::sync::oneshot::channel();
            let (resume, next) = std::sync::mpsc::channel();
            let running = tokio::spawn(async move {
                first
                    .run_lending("first publication", cancel, move |_, _, capacity| {
                        capacity.give_back();
                        let _ = given.send(());
                        let _ = next.recv();
                        capacity.take()
                    })
                    .await
            });
            ready.await?;
            let second = lane.run_lending(
                "second publication",
                cancellation.clone(),
                |_, _, capacity| {
                    capacity.give_back();
                    capacity.take()
                },
            );
            tokio::pin!(second);
            let result = tokio::time::timeout(Duration::from_secs(3), async {
                tokio::select! {
                    biased;
                    result = &mut second => {
                        resume.send(())?;
                        result?;
                    }
                    () = tokio::task::yield_now() => {
                        resume.send(())?;
                        second.await?;
                    }
                }
                running.await??;
                Ok::<_, Box<dyn std::error::Error>>(())
            })
            .await;
            cancellation.cancel();
            result??;
            Ok(())
        })
    }

    const PARSER_LIMIT: u64 = 1 << 30;

    fn parser_lanes(workers: usize, used: fn() -> u64) -> Result<WorkerLanes, super::RiftError> {
        let mut gate = super::CollectionGate::new(None);
        gate.memory = Arc::new(crate::memory::MemoryBudget::new(PARSER_LIMIT).with_usage(used));
        WorkerLanes::sized(workers, gate)
    }

    #[tokio::test]
    async fn queued_validation_leaves_the_writer_its_memory() -> TestResult {
        use futures_util::FutureExt as _;

        let lanes = parser_lanes(1, || PARSER_LIMIT + 1)?;
        let cancellation = super::CancellationToken::new();
        let comparison = lanes
            .validation
            .readmitted("comparison", &cancellation)
            .await?;
        let mut ahead = std::pin::pin!(lanes.validation.resume("parse ahead", &cancellation));
        let mut check = std::pin::pin!(lanes.validation.admit("check", &cancellation));
        assert!(ahead.as_mut().now_or_never().is_none());
        let mut background = std::pin::pin!(lanes.validation.run_unawaited(
            "background check",
            cancellation.clone(),
            |_| Ok(()),
        ));
        assert!(check.as_mut().now_or_never().is_none());
        assert!(background.as_mut().now_or_never().is_none());
        let writer = lanes
            .collection
            .resume("repository writer", &cancellation)
            .now_or_never()
            .ok_or("a waiting validation took the writer's memory")??;
        drop(writer);
        drop(comparison);
        drop(ahead.await?);
        drop(check.await?);
        background.await?;
        Ok(())
    }

    fn publish_sources(
        root: &std::path::Path,
        cache: &rift_index::WorkspaceContentCache,
    ) -> Result<rift_index::WorkspaceIndex, super::RiftError> {
        rift_index::WorkspaceIndex::build_with_languages_cancellable_and_cache(
            root,
            rift_index::WorkspaceIndexLimits::default(),
            &rift_core::SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            &rift_core::LanguageFileSelections::default(),
            cache,
            &|| false,
        )
    }

    #[tokio::test]
    async fn one_worker_answers_a_read_between_source_files() -> TestResult {
        read_between_files(&parser_lanes(1, || 0)?, false).await
    }

    #[tokio::test]
    async fn two_busy_workers_answer_a_read_between_captured_files() -> TestResult {
        read_between_files(&parser_lanes(2, || 0)?, true).await
    }

    #[tokio::test]
    async fn a_commit_read_borrows_the_only_large_reservation_between_files() -> TestResult {
        use futures_util::FutureExt as _;
        use std::sync::atomic::AtomicUsize;

        // Both a shared reservation that fills the budget and an exclusive
        // one obtained under pressure must be available to a waiting read.
        for lanes in [
            parser_lanes(2, || {
                PARSER_LIMIT - rift_search::sparql::COMPUTED_BYTES_MAX as u64
            })?,
            parser_lanes(1, || PARSER_LIMIT)?,
        ] {
            let permits = lanes.read.operations.available_permits();
            let collection = lanes.collection.clone();
            let reads = Arc::new(AtomicUsize::new(0));
            let completed = Arc::clone(&reads);
            let (started, first) = tokio::sync::oneshot::channel();
            let (resume, next) = std::sync::mpsc::channel();
            let build = tokio::spawn(async move {
                collection
                    .run("file batches", move || {
                        let _ = started.send(());
                        next.recv_timeout(FILE_WATCHDOG).expect("resume first file");
                        Ok(std::array::from_fn::<_, 2, _>(|_| {
                            rift_index::read_turn();
                            completed.load(Ordering::Acquire)
                        }))
                    })
                    .await
            });
            first.await?;
            let stop = super::CancellationToken::new();
            {
                let mut withdrawn = Box::pin(lanes.read.run_unawaited(
                    "withdrawn read",
                    stop.clone(),
                    |_| -> Result<(), super::RiftError> { panic!("withdrawn read ran") },
                ));
                assert!(withdrawn.as_mut().now_or_never().is_none());
            }
            let count = Arc::clone(&reads);
            let workers = Arc::clone(&lanes.read.operations);
            let mut commit = Box::pin(lanes.read.run_unawaited(
                "revision workspace read",
                stop,
                move |_| {
                    count.fetch_add(1, Ordering::Release);
                    Ok(workers.available_permits())
                },
            ));
            let mut other = Box::pin(lanes.read.run_large_while_awaited(
                "edge publications",
                move |_| {
                    reads.fetch_add(1, Ordering::Release);
                    Ok(())
                },
            ));
            assert!(commit.as_mut().now_or_never().is_none());
            assert!(other.as_mut().now_or_never().is_none());
            assert_eq!(lanes.read.operations.available_permits(), permits);
            resume.send(())?;
            let order = build.await??;
            assert_eq!(order, [1, 2], "one waiting read per file");
            assert_eq!(commit.await?, permits - 1);
            other.await?;
            assert_eq!(lanes.memory.peak_reservations(), 1);
            assert_eq!(lanes.read.operations.available_permits(), permits);
            assert!(!lanes.memory.has_competing_work());
        }
        Ok(())
    }

    const FILE_WATCHDOG: Duration = Duration::from_secs(60);

    fn pause_file(
        path: &std::path::Path,
        hook: fn(&std::path::Path, rift_index::ReadHook),
    ) -> (
        std::sync::mpsc::Sender<()>,
        tokio::sync::oneshot::Receiver<std::thread::ThreadId>,
    ) {
        let (resume, next) = std::sync::mpsc::channel();
        let (began, first) = tokio::sync::oneshot::channel();
        hook(
            path,
            Box::new(move || {
                let _ = began.send(std::thread::current().id());
                next.recv_timeout(FILE_WATCHDOG).expect("resume first file");
            }),
        );
        (resume, first)
    }

    async fn read_between_files(lanes: &WorkerLanes, capture: bool) -> TestResult {
        use tokio::sync::oneshot;
        use tokio::time::timeout;

        let workers = lanes.read.rayon_pool.current_num_threads();
        let directory = tempfile::tempdir()?;
        let root = directory.path().to_owned();
        let cache = lanes.content_cache();
        let previous = Arc::new(publish_sources(&root, &cache)?);
        let file = |number| root.join(format!("file{number}.rs"));
        for number in 0..3 * workers {
            std::fs::write(file(number), format!("pub fn item{number}() {{}}"))?;
        }
        let hook = if capture {
            rift_index::on_capture_read
        } else {
            rift_index::on_catalog_read
        };
        // With two workers keep the caller on the first file. Only its
        // peer, taking the second half of the same pass, can answer.
        let other = capture.then(|| pause_file(&file(0), hook));
        let start = 3 * (workers - 1);
        let (resume, first) = pause_file(&file(start), hook);
        let answered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observe = |number| {
            let count = Arc::clone(&answered);
            let (seen, reads) = oneshot::channel();
            hook(
                &file(number),
                Box::new(move || {
                    let _ = seen.send(count.load(Ordering::Acquire));
                }),
            );
            reads
        };
        let second = observe(start + 1);
        let last = observe(start + 2);
        let lane = lanes.collection.clone();
        let build = tokio::spawn(async move {
            lane.run("file batches", move || {
                if capture {
                    let changes = rift_index::capture_changes(
                        &root,
                        rift_index::WorkspaceIndexLimits::default(),
                        &rift_core::SourceVisibility::default(),
                        &previous,
                    )?;
                    assert!(!changes.is_current());
                } else {
                    let index = publish_sources(&root, &cache)?;
                    assert_eq!(index.symbols("item2")?.len(), 1);
                }
                Ok(())
            })
            .await
        });
        let worker = timeout(FILE_WATCHDOG, first).await??;
        let release = if let Some((release, busy)) = other {
            assert_ne!(timeout(FILE_WATCHDOG, busy).await??, worker);
            Some(release)
        } else {
            None
        };
        let mut reads = Vec::new();
        for _ in 0..workers {
            let count = Arc::clone(&answered);
            let mut read = Box::pin(lanes.read.run("queued read", move || {
                count.fetch_add(1, Ordering::Release);
                Ok(std::thread::current().id())
            }));
            tokio::select! {
                biased;
                result = &mut read => return Err(format!("no worker free: {result:?}").into()),
                () = std::future::ready(()) => {}
            }
            reads.push(read);
        }
        assert_eq!(lanes.read.operations.available_permits(), 0);
        resume.send(())?;
        let after_one = timeout(FILE_WATCHDOG, second).await??;
        let after_two = timeout(FILE_WATCHDOG, last).await??;
        if let Some(release) = release {
            release.send(())?;
        }
        for read in reads {
            assert_eq!(timeout(FILE_WATCHDOG, read).await??, worker);
        }
        timeout(FILE_WATCHDOG, build).await???;
        assert_eq!((after_one, after_two), (1, workers), "one read per file");
        Ok(())
    }

    fn large_source(name: &str) -> String {
        let mut text = format!("pub fn {name}() {{}}\n");
        let tail = "pub fn tail() {}\n";
        text.push_str(&" ".repeat((2 << 20) - text.len() - tail.len()));
        text.push_str(tail);
        text
    }

    #[tokio::test]
    async fn a_single_worker_rechecks_its_parser_budget_after_eviction() -> TestResult {
        use std::sync::atomic::AtomicUsize;
        static SAMPLES: AtomicUsize = AtomicUsize::new(0);
        let lanes = parser_lanes(1, || {
            SAMPLES.fetch_add(1, Ordering::Relaxed);
            PARSER_LIMIT + 1
        })?;
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        std::fs::write(root.join("lib.rs"), "pub fn beacon() {}")?;
        std::fs::write(root.join("large.rs"), large_source("original"))?;
        let cache = lanes.content_cache();
        let _admission = lanes.memory.admit(PARSER_LIMIT, true).await?;
        SAMPLES.store(0, Ordering::Relaxed);
        let index = Arc::new(publish_sources(root, &cache)?);
        assert!(SAMPLES.load(Ordering::Relaxed) >= 3);
        for name in ["beacon", "original", "tail"] {
            assert_eq!(index.symbols(name)?.len(), 1);
        }
        assert!(index.warnings().is_empty());
        std::fs::write(root.join("large.rs"), large_source("updated"))?;
        let mut changes = rift_index::PathChanges::default();
        changes.record(
            rift_core::ProjectPath::new("large.rs")?,
            rift_index::PathChange::Modified,
        );
        let edited = index.edited_cancellable(&changes, &|| false)?;
        for name in ["beacon", "updated", "tail"] {
            assert_eq!(edited.symbols(name)?.len(), 1);
        }
        assert!(edited.warnings().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn two_publications_take_turns_at_the_parser_budget() -> TestResult {
        static BUSY: AtomicBool = AtomicBool::new(false);
        let lanes = parser_lanes(2, || {
            if BUSY.load(Ordering::Acquire) {
                PARSER_LIMIT + 1
            } else {
                0
            }
        })?;
        let first = lanes.memory.admit(1, true).await?;
        let second = lanes.memory.admit(1, true).await?;
        BUSY.store(true, Ordering::Release);
        let ready = Arc::new(std::sync::Barrier::new(2));
        let mut jobs = Vec::new();
        for name in ["amber", "green"] {
            let cache = lanes.content_cache();
            let ready = Arc::clone(&ready);
            let dir = tempfile::tempdir()?;
            std::fs::write(dir.path().join("lib.rs"), large_source(name))?;
            jobs.push(tokio::task::spawn_blocking(move || {
                ready.wait();
                let index = publish_sources(dir.path(), &cache)?;
                assert_eq!(index.symbols(name)?.len(), 1);
                assert_eq!(index.symbols("tail")?.len(), 1);
                Ok::<_, super::RiftError>(())
            }));
        }
        for job in jobs {
            tokio::time::timeout(STEP_MAX, job).await???;
        }
        assert_eq!(lanes.memory.peak_reservations(), 3);
        drop((first, second));
        assert!(!lanes.memory.has_competing_work());
        Ok(())
    }

    #[tokio::test]
    async fn history_fills_a_version_only_after_its_declarations_are_ready() -> TestResult {
        let lanes = parser_lanes(1, || PARSER_LIMIT + 1)?;
        let cache = lanes.content_cache();
        tokio::task::spawn_blocking(move || {
            use rift_history::fixture::{commit_all, init, settle_worktree};
            use rift_index::repository_generation::RepositoryLexicalBounds;
            use rift_ranking::{ParsedQuery, QueryPhase};
            let dir = tempfile::tempdir().expect("workspace");
            let root = dir.path();
            init(root);
            std::fs::write(root.join("lib.rs"), large_source("previous_beacon")).expect("source");
            commit_all(root, "first declaration");
            std::fs::write(root.join("lib.rs"), "pub fn current() {}").expect("edit");
            commit_all(root, "next declaration");
            settle_worktree(root, ["lib.rs"]);
            let cache = cache.for_workspace(root)?;
            let index = publish_sources(root, &cache)?;
            let visibility = rift_core::SourceVisibility::default();
            assert!(index.publish_repository_generation(
                "policy",
                RepositoryLexicalBounds {
                    unit_bytes_max: 65_536
                },
                false,
                None,
                (&visibility, 2),
                &|| false,
            )?);
            let view = cache
                .repository_view(&rift_protocol::identity::SymbolNamespace::Local, "policy")?
                .expect("history");
            let fill = || index.fill_commit_history(&visibility, &view, (65_536, None), &|| false);
            lanes.memory.pressure.store(1, Ordering::Release);
            let paused = fill()?;
            assert_eq!(paused.paths, 0);
            assert_eq!(paused.unfilled, ["lib.rs"]);
            lanes.memory.pressure.store(0, Ordering::Release);
            let filled = fill()?;
            assert_eq!(filled.paths, 1);
            assert!(filled.unfilled.is_empty());
            let read = view
                .pin_revision(&index.tree_revision())?
                .expect("published");
            let hits = read.search_history(
                &ParsedQuery::parse("previous_beacon")?,
                QueryPhase::Broad,
                None,
            )?;
            assert!(
                hits.iter()
                    .any(|hit| hit.declaration().name() == "previous_beacon")
            );
            assert_eq!(fill()?.paths, 0);
            Ok::<_, super::RiftError>(())
        })
        .await??;
        Ok(())
    }

    #[tokio::test]
    async fn a_publisher_can_retake_its_only_worker_under_memory_pressure() -> TestResult {
        let mut lane = WorkerLanes::isolated(1).collection;
        lane.memory = Arc::new(crate::memory::MemoryBudget::new(
            rift_search::sparql::COMPUTED_BYTES_MAX as u64,
        ));
        let cancellation = tokio_util::sync::CancellationToken::new();
        let (worker, reservation) = lane.admit("publisher", &cancellation).await?;
        drop(worker);
        let next = lane.run("next build", || Ok(()));
        tokio::pin!(next);
        tokio::select! {
            biased;
            _ = &mut next => panic!("a second build ran while memory was full"),
            () = tokio::task::yield_now() => {}
        }
        assert!(lane.memory.under_pressure());
        let worker =
            tokio::time::timeout(STEP_MAX, lane.readmitted("publisher", &cancellation)).await??;
        drop((worker, reservation));
        tokio::time::timeout(STEP_MAX, next).await??;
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
        let lane = WorkerLanes::isolated(WORKTREES).collection;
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
                index
                    .publish_repository_generation_on(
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
                    .map(|published| published.is_some())
            },
        ))
    }

    #[tokio::test]
    async fn a_lane_rejects_pre_cancelled_work() {
        let executor = WorkerLanes::isolated(1).read;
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
        let executor = WorkerLanes::isolated(1).read;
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

    /// A read can own its lane permit while collection still holds the shared CPU.
    #[tokio::test(start_paused = true)]
    async fn the_operation_deadline_includes_the_shared_pool_queue() -> TestResult {
        let lanes = WorkerLanes::isolated(1);
        let (entered, busy) = tokio::sync::oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        lanes.collection.rayon_pool.spawn(move || {
            let _ = entered.send(());
            let _ = held.recv();
        });
        busy.await?;
        let ran = Arc::new(AtomicBool::new(false));
        let executed = Arc::clone(&ran);
        let read = lanes.read.run("queued on shared pool", move || {
            executed.store(true, Ordering::Release);
            Ok(())
        });
        let end = tokio::time::Instant::now() + Duration::from_millis(25);
        let result = tokio::time::timeout(STEP_MAX, super::OPERATION_END.scope(end, read)).await;
        release.send(())?;
        let error = result?.expect_err("the CPU was still busy when the deadline passed");
        assert_eq!(error.slug(), errors::server::read_unavailable::SLUG);
        lanes.read.run("next read", || Ok(())).await?;
        assert!(!ran.load(Ordering::Acquire));
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_read_wait_is_bounded_by_its_operation() {
        const OPERATION_MS: u64 = 25;
        let executor = WorkerLanes::isolated(1).read;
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
            super::OPERATION_END
                .scope(
                    tokio::time::Instant::now() + Duration::from_millis(OPERATION_MS),
                    queued_executor.run("queued operation", || Ok(())),
                )
                .await
        });
        queued_ready_receiver
            .await
            .expect("timed operation must reach acceptance");
        tokio::time::advance(Duration::from_millis(OPERATION_MS + 1)).await;
        let error = queued
            .await
            .expect("queued task must join")
            .expect_err("queue wait beyond timeout must fail");
        assert_eq!(error.slug(), errors::server::read_unavailable::SLUG);
        assert!(
            error
                .context()
                .any(|(key, value)| key == "operation" && value == "queued operation")
        );
        assert!(error.to_string().contains("waiting for a free worker"));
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

    /// A read that waits past its deadline for the only read permit names itself and
    /// the read holding the permit, and the timeout publishes the table of operations in
    /// flight with that holder in it.
    #[tokio::test(start_paused = true)]
    async fn a_late_operation_names_the_holder_of_the_read_permit() -> TestResult {
        const OPERATION_MS: u64 = 25;
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let executor = WorkerLanes::isolated(1).read;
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
                super::OPERATION_END
                    .scope(
                        tokio::time::Instant::now() + Duration::from_millis(OPERATION_MS),
                        queued_executor.run("queued operation", || Ok(())),
                    )
                    .await
            }
        ));
        queued_ready_receiver.await?;
        tokio::time::advance(Duration::from_millis(OPERATION_MS + 1)).await;
        let refusal = queued
            .await?
            .expect_err("the queue wait passed its timeout");
        assert_eq!(refusal.slug(), errors::server::read_unavailable::SLUG);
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
        assert_eq!(table["reason"], "operation_timeout", "{table}");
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
        let executor = WorkerLanes::isolated(1).collection;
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
        let executor = WorkerLanes::isolated(1).read;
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

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn blocking_tokio_and_parallel_analysis_share_cpu_places() -> TestResult {
        use rayon::prelude::*;
        use std::sync::atomic::AtomicUsize;
        for cpu in [1, 2] {
            let lanes = WorkerLanes::isolated(cpu);
            let active = Arc::new(AtomicUsize::new(0));
            let peak = Arc::new(AtomicUsize::new(0));
            let step = move || {
                let active = Arc::clone(&active);
                let peak = Arc::clone(&peak);
                move || {
                    peak.fetch_max(active.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(12));
                    active.fetch_sub(1, Ordering::SeqCst);
                    peak.load(Ordering::SeqCst)
                }
            };
            let parallel = step();
            let blocking = step();
            let analysis = step();
            let read = lanes.read.clone();
            let worker = lanes.collection.clone();
            let (a, b, c) = tokio::join!(
                lanes.validation.run("parallel", move || Ok((0..8)
                    .into_par_iter()
                    .map(|_| parallel())
                    .max()
                    .expect("work"))),
                tokio::task::spawn_blocking(move || worker.blocking_analysis(blocking)),
                tokio::spawn(async move { read.analyze("answer", move || Ok(analysis())).await })
            );
            assert_eq!(a?.max(b?).max(c??), cpu);
        }
        Ok(())
    }

    #[tokio::test]
    async fn parallel_work_across_lanes_and_queries_respects_the_cpu_limit() -> TestResult {
        use rayon::prelude::*;
        use std::sync::atomic::AtomicUsize;
        for cpu in [1, 2] {
            let lanes = WorkerLanes::isolated(cpu);
            let active = Arc::new(AtomicUsize::new(0));
            let peak = Arc::new(AtomicUsize::new(0));
            let work = || {
                let active = Arc::clone(&active);
                let peak = Arc::clone(&peak);
                move || {
                    (0..16).into_par_iter().for_each(|_| {
                        peak.fetch_max(active.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(2));
                        active.fetch_sub(1, Ordering::SeqCst);
                    });
                    Ok(())
                }
            };
            let query = work();
            tokio::try_join!(
                lanes.read.run("read", work()),
                lanes.collection.run("index", work()),
                lanes.validation.run("validation", work()),
                lanes.run_graph_query("query", move |_| query())
            )?;
            assert_eq!(peak.load(Ordering::SeqCst), cpu);
        }
        Ok(())
    }

    #[tokio::test]
    async fn every_lane_runs_parallel_work_on_the_same_named_bounded_pool() {
        use rayon::prelude::IntoParallelIterator as _;
        use rayon::prelude::ParallelIterator as _;

        let configuration = rift_protocol::configuration::ServerConfiguration {
            limits: rift_protocol::configuration::ServerLimits::default(),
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
        assert_eq!(read_workers, 2, "the read pool is bounded by cpu");
        assert_eq!(
            collection_workers, 2,
            "the collection pool is bounded by cpu"
        );
        assert!(
            !read_names.is_empty()
                && read_names
                    .iter()
                    .all(|name| name.starts_with("rift-worker-")),
            "every parallel read task runs on a named read worker: {read_names:?}"
        );
        assert!(
            !collection_names.is_empty()
                && collection_names
                    .iter()
                    .all(|name| name.starts_with("rift-worker-")),
            "every parallel collection task runs on a named index worker: {collection_names:?}"
        );
    }

    #[tokio::test]
    async fn a_lane_classifies_worker_panic_as_join_failure() {
        let executor = WorkerLanes::isolated(1).read;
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
        let lanes = WorkerLanes::isolated(2);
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
