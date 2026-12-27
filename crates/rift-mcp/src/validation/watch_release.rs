//! The release of native file watchers, which no stop waits for.
//!
//! On macOS a watcher's drop joins a thread that asks the system's file event service to
//! purge events, and that call takes seconds while the service is busy. One thread of the
//! process releases the watchers in turn, so a service that hangs costs one waiting thread
//! of this module, however many workspaces stop. The thread is not one of the runtime's, so
//! neither the runtime's end nor the process's waits for it.
//!
//! A watcher in the queue still runs. Its callback takes no event once its workspace is
//! cancelled, and holds the workspace weakly.

use std::panic::AssertUnwindSafe;
use std::sync::{Arc, LazyLock, mpsc};

use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// How many watchers may wait for their release before no new one starts. Each keeps its
/// system resources until its release, so a hanging service must not collect them without end.
const UNRELEASED_MAX: usize = 16;

/// The release queue of this process.
static RELEASES: LazyLock<WatcherReleases> = LazyLock::new(WatcherReleases::start);

/// One watcher that waits for its release; its drop is the release.
type UnreleasedWatcher = Box<dyn Send>;

/// Hands `watcher` to the release thread and returns at once.
pub(super) fn release(watcher: impl Send + 'static) {
    RELEASES.release(Box::new(watcher));
}

/// Waits until fewer than [`UNRELEASED_MAX`] watchers wait for their release; `None` once
/// `cancellation` is cancelled.
pub(super) async fn room(cancellation: &CancellationToken) -> Option<()> {
    RELEASES.room(cancellation).await
}

/// The watchers that wait for their release, and the thread that releases them.
struct WatcherReleases {
    queue: mpsc::Sender<UnreleasedWatcher>,
    /// The watchers handed over whose release has not ended.
    unreleased: Arc<watch::Sender<usize>>,
}

impl WatcherReleases {
    /// Starts the release thread. Where the system refuses the thread, each release runs on
    /// the thread that hands its watcher over.
    fn start() -> Self {
        let (queue, waiting) = mpsc::channel();
        let unreleased = Arc::new(watch::Sender::new(0));
        let released = Arc::clone(&unreleased);
        let started = std::thread::Builder::new()
            .name("rift-watch-release".to_owned())
            .spawn(move || {
                for watcher in waiting {
                    release_now(watcher, &released);
                }
            });
        if let Err(error) = started {
            rift_tracing::warn!(
                component = "index",
                operation = "watch.release",
                %error,
                "the thread that releases file watchers did not start"
            );
        }
        Self { queue, unreleased }
    }

    fn release(&self, watcher: UnreleasedWatcher) {
        self.unreleased.send_modify(|count| *count += 1);
        if let Err(mpsc::SendError(watcher)) = self.queue.send(watcher) {
            release_now(watcher, &self.unreleased);
        }
    }

    async fn room(&self, cancellation: &CancellationToken) -> Option<()> {
        let mut unreleased = self.unreleased.subscribe();
        let mut reported = false;
        loop {
            let count = *unreleased.borrow_and_update();
            if count < UNRELEASED_MAX {
                return Some(());
            }
            if !reported {
                reported = true;
                rift_tracing::warn!(
                    component = "index",
                    operation = "watch.release",
                    unreleased = count,
                    "a file watcher waits to start: the system has not released earlier ones"
                );
            }
            tokio::select! {
                () = cancellation.cancelled() => return None,
                changed = unreleased.changed() => changed.ok()?,
            }
        }
    }
}

/// Releases `watcher` on this thread. A release that panics is recorded, and the next one
/// still runs.
fn release_now(watcher: UnreleasedWatcher, unreleased: &watch::Sender<usize>) {
    if let Err(panic) = std::panic::catch_unwind(AssertUnwindSafe(move || drop(watcher))) {
        rift_tracing::error!(
            component = "index",
            operation = "watch.release",
            error = %rift_tracing::panic_payload(panic.as_ref()),
            "the release of a file watcher failed"
        );
    }
    unreleased.send_modify(|count| *count -= 1);
}

/// A test's hold on every watcher release of this process.
#[cfg(test)]
pub(crate) mod release_hold {
    use std::sync::mpsc;

    /// A watcher whose release ends when its sender is gone.
    struct HeldWatcher(mpsc::Receiver<()>);

    impl Drop for HeldWatcher {
        fn drop(&mut self) {
            let _ = self.0.recv();
        }
    }

    /// The hold; its drop lets the releases go on.
    pub(crate) struct ReleaseHold {
        _held: mpsc::Sender<()>,
    }

    /// Holds the release thread: no watcher handed over from now on is released until the
    /// answer drops.
    #[must_use]
    pub(crate) fn hold() -> ReleaseHold {
        let (held, end) = mpsc::channel();
        super::release(HeldWatcher(end));
        ReleaseHold { _held: held }
    }

    /// The watchers that wait for their release, the held one among them.
    pub(crate) fn unreleased() -> usize {
        *super::RELEASES.unreleased.borrow()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use futures_util::FutureExt as _;
    use tokio::sync::watch;
    use tokio_util::sync::CancellationToken;

    use super::{UNRELEASED_MAX, WatcherReleases};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    /// Failure bound on one step; never a way to order two events.
    const STEP_MAX: Duration = Duration::from_secs(10);

    /// A watcher that tells the thread it is released on, and ends once `end` is gone.
    struct TestWatcher {
        released_on: mpsc::Sender<std::thread::ThreadId>,
        end: mpsc::Receiver<()>,
    }

    impl Drop for TestWatcher {
        fn drop(&mut self) {
            let _ = self.released_on.send(std::thread::current().id());
            let _ = self.end.recv();
        }
    }

    /// While the system holds one release, every other watcher waits behind it on the one
    /// thread. A new watcher waits for room at the bound and starts once a release ended.
    #[tokio::test]
    async fn a_held_release_costs_one_thread_and_bounds_the_new_watchers() -> TestResult {
        let releases = WatcherReleases::start();
        let going = CancellationToken::new();
        let (released_on, threads) = mpsc::channel();
        let mut ends = Vec::new();
        for _ in 0..UNRELEASED_MAX {
            assert!(
                releases.room(&going).await.is_some(),
                "a watcher starts below the bound"
            );
            let (held, end) = mpsc::channel();
            ends.push(held);
            releases.release(Box::new(TestWatcher {
                released_on: released_on.clone(),
                end,
            }));
        }
        let first = threads.recv_timeout(STEP_MAX)?;
        assert!(
            threads.try_recv().is_err(),
            "the others wait behind the held release"
        );

        let stopping = CancellationToken::new();
        stopping.cancel();
        assert!(
            releases.room(&stopping).await.is_none(),
            "a stopping workspace does not wait for room"
        );
        let mut waiting = std::pin::pin!(releases.room(&going));
        assert!(
            waiting.as_mut().now_or_never().is_none(),
            "a new watcher waits at the bound"
        );

        drop(ends);
        let room = tokio::time::timeout(STEP_MAX, waiting).await?;
        assert!(room.is_some(), "a release that ended makes room");
        for _ in 1..UNRELEASED_MAX {
            assert_eq!(threads.recv_timeout(STEP_MAX)?, first, "one thread");
        }
        Ok(())
    }

    /// A watcher whose release panics.
    struct FailedWatcher;

    impl Drop for FailedWatcher {
        fn drop(&mut self) {
            panic!("watcher release failed");
        }
    }

    /// A release that panics ends as released, and the next watcher is released after it.
    #[tokio::test]
    async fn a_release_that_panics_does_not_end_the_releases() -> TestResult {
        let releases = WatcherReleases::start();
        let (released_on, threads) = mpsc::channel();
        let (held, end) = mpsc::channel();
        drop(held);
        releases.release(Box::new(FailedWatcher));
        releases.release(Box::new(TestWatcher { released_on, end }));
        threads.recv_timeout(STEP_MAX)?;
        let mut unreleased = releases.unreleased.subscribe();
        tokio::time::timeout(STEP_MAX, unreleased.wait_for(|count| *count == 0)).await??;
        Ok(())
    }

    /// A release that panics is recorded as an error with the panic's text. It runs on this
    /// thread, the one the recorder hears.
    #[test]
    fn a_release_that_panics_is_recorded_as_an_error() -> TestResult {
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        super::release_now(Box::new(FailedWatcher), &watch::Sender::new(1));
        drop(recorder);

        let records = drain.queued_records();
        let failed = records
            .iter()
            .find(|record| record.message() == "the release of a file watcher failed")
            .ok_or_else(|| format!("the failed release is recorded: {records:?}"))?;
        assert_eq!(failed.level(), "error");
        assert_eq!(failed.component(), "index");
        assert_eq!(failed.operation(), "watch.release");
        assert!(
            failed.fields().contains("watcher release failed"),
            "the record holds the panic's text: {failed:?}"
        );
        Ok(())
    }
}
