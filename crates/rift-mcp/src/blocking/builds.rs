//! A worker starts a build only between jobs. While waiting for a parallel
//! branch, Rayon can take any job in its own queue. Keep whole builds out
//! of it on a shared pool and defer read wakes inside reads and saved edits.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};

use rayon::{ThreadPool, ThreadPoolBuildError, ThreadPoolBuilder};
use rift_error::{RiftError, errors};
use tokio_util::sync::CancellationToken;

type Job = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct Pending {
    builds: VecDeque<Job>,
    closed: bool,
}

#[derive(Default)]
struct Queue {
    pending: Mutex<Pending>,
    arrived: Condvar,
}

// Even a caller that submits a job directly must not unwind out of a
// Rayon start handler. Dropping its sender tells the caller the job failed.
fn run_build(build: Job) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(build));
}

impl Queue {
    fn serve(&self, waiter: &ThreadPool, edits: &Arc<Reads>) {
        loop {
            let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            if edits.ready.load(Ordering::Acquire) {
                // A worker joining a split read may have deferred the edit's
                // Rayon wake. The next free worker can still take the edit.
                drop(pending);
                edits.take_one(false);
            } else if let Some(build) = pending.builds.pop_front() {
                drop(pending);
                run_build(build);
                // Give a queued read a turn even under a stream of builds.
                let _ = rayon::yield_now();
            } else if pending.closed {
                return;
            } else {
                drop(pending);
                // A cross-pool install leaves the calling worker available
                // to Rayon. Only the waiter thread waits on the condition. It
                // never takes a build: the caller may still be inside a read
                // when work arrives and another worker may be free first.
                waiter.install(|| {
                    let pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
                    drop(
                        self.arrived
                            .wait_while(pending, |queue| {
                                queue.builds.is_empty()
                                    && !edits.ready.load(Ordering::Acquire)
                                    && !queue.closed
                            })
                            .unwrap_or_else(PoisonError::into_inner),
                    );
                });
            }
        }
    }
}

/// Close even on partial startup, when one worker has entered the loop
/// but the system could not create another.
struct Sender(Arc<Queue>);

impl Drop for Sender {
    fn drop(&mut self) {
        self.0
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .closed = true;
        self.0.arrived.notify_one();
    }
}

/// A graph can yield to a short read. A saved edit and a short read
/// each keep their worker until the step returns.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Step {
    #[default]
    Read,
    Graph,
    Edit,
}

/// A Rayon wake or a build between files can claim the next step. Keep
/// outstanding wakes when a build gets there first, so repeated handoffs
/// leave at most one wake per admitted step.
#[derive(Default)]
struct PendingReads {
    waiting: VecDeque<Job>,
    posted: usize,
}

#[derive(Default)]
struct Reads {
    kind: Step,
    ready: AtomicBool,
    pending: Mutex<PendingReads>,
    #[cfg(test)]
    submitted: tokio::sync::Notify,
}

struct Deferred {
    running: Step,
    wakes: Vec<Arc<Reads>>,
}

thread_local! {
    static DEFERRED: RefCell<Option<Deferred>> = const { RefCell::new(None) };
}

struct ResumeReads(Option<Deferred>);

impl Drop for ResumeReads {
    fn drop(&mut self) {
        if let Some(done) = DEFERRED.replace(self.0.take()) {
            for queue in done.wakes {
                // Still on the worker that took this wake, in the same pool.
                rayon::spawn(move || queue.take_one(true));
            }
        }
    }
}

pub(super) fn run_step<T>(running: Step, work: impl FnOnce() -> T) -> T {
    let _resume = ResumeReads(DEFERRED.replace(Some(Deferred {
        running,
        wakes: Vec::new(),
    })));
    rift_index::with_read_turns(None, work)
}

impl Reads {
    fn take_one(self: &Arc<Self>, posted: bool) {
        if DEFERRED.with_borrow_mut(|slot| {
            let Some(deferred) = slot else { return false };
            if posted && deferred.running == Step::Graph && self.kind == Step::Read {
                return false;
            }
            if posted {
                deferred.wakes.push(Arc::clone(self));
            }
            true
        }) {
            return;
        }
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        if posted {
            pending.posted -= 1;
        }
        let read = pending.waiting.pop_front();
        self.ready
            .store(!pending.waiting.is_empty(), Ordering::Release);
        drop(pending);
        if let Some(read) = read {
            run_step(self.kind, read);
        }
    }
}

/// The gate and collection lane submit to the same workers as reads.
pub(crate) struct BuildPool {
    pub(super) workers: Arc<ThreadPool>,
    queue: Option<Sender>,
    // A deferred graph wake must never stand in for a short read's wake.
    reads: Arc<Reads>,
    graphs: Arc<Reads>,
    edits: Arc<Reads>,
}

impl BuildPool {
    /// An admitted edit gets the next file turn. Otherwise the worker
    /// can lend its reservation or take an already admitted read.
    pub(super) fn file_turn(
        &self,
        lend: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Arc<dyn Fn() + Send + Sync> {
        let edits = Arc::clone(&self.edits);
        let reads = Arc::clone(&self.reads);
        let graphs = Arc::clone(&self.graphs);
        Arc::new(move || {
            if edits.ready.load(Ordering::Acquire) {
                edits.take_one(false);
            } else if !lend() {
                if reads.ready.load(Ordering::Acquire) {
                    reads.take_one(false);
                } else if graphs.ready.load(Ordering::Acquire) {
                    graphs.take_one(false);
                }
            }
        })
    }

    pub(super) fn submit_read<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> tokio::sync::oneshot::Receiver<T> {
        self.submit_step(Step::Read, work)
    }

    pub(super) fn submit_step<T: Send + 'static>(
        &self,
        kind: Step,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> tokio::sync::oneshot::Receiver<T> {
        let (job, answer) = super::worker_job(work);
        let reads = match kind {
            Step::Read => &self.reads,
            Step::Graph => &self.graphs,
            Step::Edit => &self.edits,
        };
        {
            let mut pending = reads.pending.lock().unwrap_or_else(PoisonError::into_inner);
            pending.waiting.push_back(Box::new(job));
            reads.ready.store(true, Ordering::Release);
            if pending.waiting.len() > pending.posted {
                pending.posted += 1;
                let queue = Arc::clone(reads);
                self.workers.spawn(move || queue.take_one(true));
            }
        }
        if kind == Step::Edit
            && let Some(Sender(queue)) = &self.queue
        {
            // Pair the ready flag with the waiter's check under the lock.
            let _pending = queue.pending.lock().unwrap_or_else(PoisonError::into_inner);
            queue.arrived.notify_one();
        }
        #[cfg(test)]
        reads.submitted.notify_one();
        answer
    }

    /// Run one admitted writer step on the shared workers. Keep its permits
    /// in the closure so even a cancelled step releases them at dequeue.
    pub(crate) async fn writer_cpu<T: Send + 'static>(
        &self,
        operation: &'static str,
        stop: CancellationToken,
        work: impl FnOnce() -> Result<T, RiftError> + Send + 'static,
    ) -> Result<T, RiftError> {
        on_build(self, move || {
            if stop.is_cancelled() {
                drop(work);
                return errors::server::read_cancelled().fail();
            }
            work()
        })
        .await
        .map_err(|_| {
            errors::server::read_task()
                .operation(operation)
                .detail("worker panicked")
                .error()
        })?
    }

    pub(crate) fn between_jobs(&self) -> bool {
        self.queue.is_some()
    }

    pub(super) fn new(count: usize) -> Result<Arc<Self>, ThreadPoolBuildError> {
        let mut builder = ThreadPoolBuilder::new()
            .num_threads(count)
            .thread_name(|index| format!("rift-worker-{index}"))
            .stack_size(super::WORKER_STACK_BYTES);
        let edits = Arc::new(Reads {
            kind: Step::Edit,
            ..Reads::default()
        });
        // A single worker executes both branches itself.
        let queue = if count > 1 {
            let waiter = ThreadPoolBuilder::new()
                .num_threads(1)
                .thread_name(|_| "rift-build-notify".to_owned())
                .build()?;
            let queue = Arc::new(Queue::default());
            let receiving = Arc::clone(&queue);
            let waiting = Arc::clone(&edits);
            builder = builder.start_handler(move |_| receiving.serve(&waiter, &waiting));
            Some(Sender(queue))
        } else {
            None
        };
        let pool = Self {
            workers: Arc::new(builder.build()?),
            edits,
            reads: Arc::default(),
            graphs: Arc::new(Reads {
                kind: Step::Graph,
                ..Reads::default()
            }),
            queue,
        };
        Ok(Arc::new(pool))
    }
}

impl std::fmt::Debug for BuildPool {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&self.workers, formatter)
    }
}

impl rift_index::WorkspaceWorkers for BuildPool {
    fn pool(&self) -> &ThreadPool {
        &self.workers
    }

    fn submit(&self, build: Job) {
        let turn = self.file_turn(|| false);
        let build: Job = Box::new(move || {
            rift_index::with_read_turns(Some(turn), build);
        });
        let Some(Sender(queue)) = &self.queue else {
            self.workers.spawn(move || run_build(build));
            return;
        };
        queue
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .builds
            .push_back(build);
        queue.arrived.notify_one();
    }
}

pub(crate) async fn on_build<T: Send + 'static>(
    pool: &BuildPool,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, tokio::sync::oneshot::error::RecvError> {
    let (build, answer) = super::worker_job(work);
    rift_index::WorkspaceWorkers::submit(pool, Box::new(build));
    answer.await
}

/// A published index can have tables left to prepare. Queue the preparation
/// like a build. It belongs to the index and runs even if its caller
/// stops waiting for the result.
pub(crate) fn prepare_index(
    index: &Arc<rift_index::WorkspaceIndex>,
    work: impl FnOnce(&rift_index::WorkspaceIndex) + Send + 'static,
) -> tokio::sync::oneshot::Receiver<()> {
    let held = Arc::clone(index);
    let (build, answer) = super::worker_job(move || work(&held));
    match index.content_cache().workers() {
        Some(workers) => workers.submit(Box::new(build)),
        None => drop(tokio::task::spawn_blocking(build)),
    }
    answer
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    use rift_error::errors;
    use rift_index::WorkspaceWorkers as _;
    use tokio::time::timeout;
    use tokio_util::sync::CancellationToken;

    use super::BuildPool;
    use crate::blocking::WorkerLanes;

    type TestResult<T = ()> = Result<T, Box<dyn Error>>;
    const WATCHDOG: Duration = Duration::from_secs(60);

    async fn hold_both(pool: &BuildPool) -> TestResult<Vec<mpsc::Sender<()>>> {
        let mut releases = Vec::new();
        for _ in 0..2 {
            let (release, held) = mpsc::channel();
            let (started, waiting) = tokio::sync::oneshot::channel();
            pool.submit(Box::new(move || {
                let _ = started.send(());
                let _ = held.recv_timeout(WATCHDOG);
            }));
            timeout(WATCHDOG, waiting).await??;
            releases.push(release);
        }
        Ok(releases)
    }

    #[tokio::test]
    async fn a_file_turn_takes_a_save_before_a_queued_read() -> TestResult {
        use futures_util::FutureExt as _;

        let lanes = WorkerLanes::isolated(2);
        let pool = lanes.collection.builds.as_deref().expect("workers");
        let releases = hold_both(pool).await?;
        let (resume, next) = mpsc::channel();
        let (started, ready) = tokio::sync::oneshot::channel();
        let (record, events) = mpsc::channel();
        let lane = lanes.collection.clone();
        let build = tokio::spawn(async move {
            lane.run("file batches", move || {
                let _ = started.send(());
                next.recv_timeout(WATCHDOG).expect("resume first file");
                Ok(std::array::from_fn::<_, 2, _>(|_| {
                    rift_index::read_turn();
                    events.try_recv().ok()
                }))
            })
            .await
        });
        releases[0].send(())?;
        timeout(WATCHDOG, ready).await??;
        let read = record.clone();
        let answer = pool.submit_read(move || read.send("read"));
        let root = std::path::Path::new("served");
        let turn = lanes
            .gate
            .edit_turn(root, lanes.gate.priority(root), &CancellationToken::new())
            .await
            .ok_or("edit turn")?;
        let mut edit = std::pin::pin!(lanes.collection.run_rebuild(
            "filesystem index rebuild",
            Arc::new(turn),
            move || {
                let _ = record.send("edit");
                Ok(())
            }
        ));
        assert!(edit.as_mut().now_or_never().is_none());
        resume.send(())?;
        assert_eq!(
            timeout(WATCHDOG, build).await???,
            [Some("edit"), Some("read")]
        );
        releases[1].send(())?;
        timeout(WATCHDOG, edit).await??;
        timeout(WATCHDOG, answer).await???;
        Ok(())
    }

    #[tokio::test]
    async fn a_claimed_read_defers_another_wake_until_it_returns() -> TestResult {
        let pool = BuildPool::new(2)?;
        let releases = hold_both(&pool).await?;
        let ran = Arc::new(AtomicBool::new(false));
        let observed = Arc::clone(&ran);
        let turn = pool.file_turn(|| false);
        // Keep one worker busy. The other takes the first wake and then
        // encounters both ways of claiming the second read on its stack.
        let first = pool.submit_read(move || {
            turn();
            let wake = rayon::yield_now();
            (wake, observed.load(Ordering::Acquire))
        });
        let second = pool.submit_read(move || ran.store(true, Ordering::Release));
        releases[0].send(())?;
        let (wake, nested) = timeout(WATCHDOG, first).await??;
        assert_eq!(wake, Some(rayon::Yield::Executed));
        assert!(!nested, "the second read ran inside the first");
        timeout(WATCHDOG, second).await??;
        releases[1].send(())?;
        Ok(())
    }

    #[tokio::test]
    async fn a_cancelled_prepared_read_skips_its_queued_cpu_step() -> TestResult {
        let lanes = WorkerLanes::isolated(2);
        let pool = lanes.collection.builds.as_deref().expect("workers");
        let releases = hold_both(pool).await?;
        let ran = Arc::new(AtomicBool::new(false));
        let started = Arc::clone(&ran);
        let mut read = Box::pin(lanes.read.run_prepared_while_awaited(
            "prepared traversal",
            |_| Ok(()),
            move |_| {
                started.store(true, Ordering::Release);
                Ok(())
            },
        ));
        tokio::select! {
            result = &mut read => return Err(format!("workers still held: {result:?}").into()),
            signal = timeout(WATCHDOG, pool.reads.submitted.notified()) => signal?,
        }
        drop(read);
        for release in releases {
            release.send(())?;
        }
        let _all = timeout(WATCHDOG, lanes.read.operations.acquire_many(2)).await??;
        assert!(!ran.load(Ordering::Acquire));
        Ok(())
    }

    #[tokio::test]
    async fn a_cancelled_build_returns_its_permits_without_starting() -> TestResult {
        let lanes = WorkerLanes::isolated(2);
        let lane = &lanes.collection;
        let pool = lane.builds.as_deref().expect("collection pool");
        let releases = hold_both(pool).await?;
        let initial = lane.operations.available_permits();
        let stop = CancellationToken::new();
        let ran = Arc::new(AtomicBool::new(false));
        let started = Arc::clone(&ran);
        let permit = timeout(WATCHDOG, lane.admit("prepare", &stop)).await??;
        let build = lane.run_guarded(
            permit,
            "prepare",
            crate::blocking::Execution::Compute,
            stop.clone(),
            move |_, _| {
                started.store(true, Ordering::SeqCst);
                Ok(())
            },
        );
        tokio::pin!(build);
        tokio::select! {
            biased;
            result = &mut build => return Err(format!("build ended before release: {result:?}").into()),
            () = std::future::ready(()) => {}
        }
        let queue = &pool.queue.as_ref().expect("two workers").0;
        assert_eq!(queue.pending.lock().expect("queue").builds.len(), 1);
        stop.cancel();
        assert_eq!(lane.operations.available_permits(), initial - 1);
        for release in releases {
            release.send(())?;
        }
        let error = timeout(WATCHDOG, build).await?.expect_err("cancelled");
        assert_eq!(error.slug(), errors::server::read_cancelled::SLUG);
        assert!(!ran.load(Ordering::SeqCst));
        assert_eq!(lane.operations.available_permits(), initial);
        drop(timeout(WATCHDOG, lanes.memory.hold_large_operations()).await?);
        Ok(())
    }

    #[tokio::test]
    async fn two_workers_drain_the_queue_and_stop_even_if_a_build_panics() -> TestResult {
        let pool = BuildPool::new(2)?;
        let panics = pool.writer_cpu(
            "test writer",
            CancellationToken::new(),
            || -> Result<(), rift_error::RiftError> {
                panic!("test writer panic");
            },
        );
        let error = timeout(WATCHDOG, panics)
            .await?
            .expect_err("worker failure");
        assert_eq!(error.slug(), errors::server::read_task::SLUG);
        let queue = Arc::downgrade(&pool.queue.as_ref().expect("two workers").0);
        let releases = hold_both(&pool).await?;
        let (entered, panicking) = tokio::sync::oneshot::channel();
        pool.submit(Box::new(move || {
            let _ = entered.send(());
            panic!("test queued build panic");
        }));
        let (finished, drained) = tokio::sync::oneshot::channel();
        pool.submit(Box::new(move || {
            let _ = finished.send(());
        }));
        drop(pool);
        // Keep the second worker busy so the first must run both jobs.
        releases[0].send(())?;
        timeout(WATCHDOG, panicking).await??;
        timeout(WATCHDOG, drained).await??;
        releases[1].send(())?;
        timeout(WATCHDOG, async {
            while queue.strong_count() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        Ok(())
    }
}
