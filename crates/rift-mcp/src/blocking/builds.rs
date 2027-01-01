//! A worker starts a build only between jobs. While waiting for a parallel
//! branch, Rayon can take anything in its own queue, including another read
//! or a part of an already running build. Keep whole builds out of that queue.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, PoisonError};

use rayon::{ThreadPool, ThreadPoolBuildError, ThreadPoolBuilder};
use rift_error::{RiftError, errors};
use tokio_util::sync::CancellationToken;

type Build = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct Pending {
    builds: VecDeque<Build>,
    closed: bool,
}

#[derive(Default)]
struct Queue {
    pending: Mutex<Pending>,
    arrived: Condvar,
}

// Even a caller that submits a job directly must not unwind out of a
// Rayon start handler. Dropping its sender tells the caller the job failed.
fn run_build(build: Build) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(build));
}

impl Queue {
    fn serve(&self, waiter: &ThreadPool) {
        loop {
            let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(build) = pending.builds.pop_front() {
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
                            .wait_while(pending, |queue| queue.builds.is_empty() && !queue.closed)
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

/// The gate and collection lane submit to the same workers as reads.
pub(crate) struct BuildPool {
    pub(super) workers: Arc<ThreadPool>,
    queue: Option<Sender>,
}

impl BuildPool {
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
        // A single worker executes both branches itself.
        let queue = if count > 1 {
            let waiter = ThreadPoolBuilder::new()
                .num_threads(1)
                .thread_name(|_| "rift-build-notify".to_owned())
                .build()?;
            let queue = Arc::new(Queue::default());
            let receiving = Arc::clone(&queue);
            builder = builder.start_handler(move |_| receiving.serve(&waiter));
            Some(Sender(queue))
        } else {
            None
        };
        let pool = Self {
            workers: Arc::new(builder.build()?),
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

    fn submit(&self, build: Build) {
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
