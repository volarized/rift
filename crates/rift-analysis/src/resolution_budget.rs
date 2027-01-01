//! Scratch space shared by a publication and its parallel resolution jobs.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::sync::{
    Arc, Mutex, PoisonError,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use rift_error::{RiftError, errors};

thread_local! {
    static CURRENT: RefCell<Option<ResolutionBudget>> = const { RefCell::new(None) };
}

/// A worker's reservation, shared with the jobs that it starts.
#[derive(Clone)]
pub struct ResolutionBudget(Arc<State>);

struct State {
    available: AtomicUsize,
    exhausted: AtomicBool,
    rust_warnings: Mutex<BTreeSet<&'static str>>,
    cancelled: Arc<dyn Fn() -> bool + Send + Sync>,
}

struct Restore(Option<ResolutionBudget>);
impl Drop for Restore {
    fn drop(&mut self) {
        CURRENT.replace(self.0.take());
    }
}

impl ResolutionBudget {
    /// Shares the bytes already reserved by the worker.
    pub fn new(bytes: usize, cancelled: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self(Arc::new(State {
            available: AtomicUsize::new(bytes),
            exhausted: AtomicBool::new(false),
            rust_warnings: Mutex::default(),
            cancelled: Arc::new(cancelled),
        }))
    }

    /// Carries the current worker's reservation to a parallel job. Standalone
    /// analysis uses the minimum supported server memory allocation.
    #[must_use]
    pub fn current() -> Self {
        CURRENT.with_borrow(Clone::clone).unwrap_or_else(|| {
            Self::new(
                usize::try_from(rift_protocol::configuration::SERVER_MEMORY_MIN)
                    .unwrap_or(usize::MAX),
                || false,
            )
        })
    }

    /// Runs a job under this reservation, restoring a suspended job on return.
    pub fn enter<T>(&self, job: impl FnOnce() -> T) -> T {
        let _restore = Restore(CURRENT.replace(Some(self.clone())));
        job()
    }

    /// Refuses the whole result when any parallel lookup failed to finish.
    ///
    /// # Errors
    ///
    /// Returns cancellation or a memory error before any partial rows escape.
    pub fn checked<T>(&self, job: impl FnOnce() -> T) -> Result<T, RiftError> {
        self.check()?;
        let result = self.enter(job);
        self.check()?;
        Ok(result)
    }

    fn check(&self) -> Result<(), RiftError> {
        if (self.0.cancelled)() {
            return errors::index::workspace_cancelled().fail();
        }
        if self.0.exhausted.load(Ordering::Relaxed) {
            return errors::core::server_memory_limit().fail();
        }
        Ok(())
    }

    /// Every file and worker of this publication shares the warning.
    pub(crate) fn first_rust_warning(&self, cause: &'static str) -> bool {
        self.0
            .rust_warnings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(cause)
    }

    pub(crate) fn overrun<T>(&self) -> Option<T> {
        self.0.exhausted.store(true, Ordering::Relaxed);
        None
    }

    pub(crate) fn ready(&self) -> Option<()> {
        (!self.0.exhausted.load(Ordering::Relaxed) && !(self.0.cancelled)()).then_some(())
    }
}

/// A pass releases its scratch charge together with its lookup tables.
pub(crate) struct Scratch {
    budget: ResolutionBudget,
    bytes: usize,
}

impl std::fmt::Debug for Scratch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Scratch").field(&self.bytes).finish()
    }
}

impl Scratch {
    pub(crate) fn new() -> Self {
        Self {
            budget: ResolutionBudget::current(),
            bytes: 0,
        }
    }
    pub(crate) fn take(&mut self, bytes: usize) -> Option<()> {
        self.budget.ready()?;
        if bytes == 0 {
            return Some(());
        }
        if self
            .budget
            .0
            .available
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                left.checked_sub(bytes)
            })
            .is_err()
        {
            return self.refuse();
        }
        self.bytes += bytes;
        Some(())
    }
    pub(crate) fn refuse<T>(&self) -> Option<T> {
        self.budget.overrun()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        self.budget
            .0
            .available
            .fetch_add(self.bytes, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rust_walk_warnings_are_shared_by_cause_across_workers() {
        let budget = ResolutionBudget::new(32, || false);
        assert!(budget.first_rust_warning("imports"));
        budget.enter(|| {
            assert!(!ResolutionBudget::current().first_rust_warning("imports"));
            assert!(ResolutionBudget::current().first_rust_warning("exports"));
        });
    }

    #[test]
    fn workers_share_and_release_the_publication_reservation() {
        let budget = ResolutionBudget::new(32, || false);
        budget
            .checked(|| {
                let mut first = Scratch::new();
                assert!(first.take(24).is_some());
                let mut second = Scratch::new();
                assert!(second.take(8).is_some());
                drop(first);
                assert!(second.take(24).is_some());
            })
            .expect("released space");
        let failure = budget
            .checked(|| {
                let mut first = Scratch::new();
                assert!(first.take(24).is_some());
                let shared = ResolutionBudget::current();
                std::thread::scope(|scope| {
                    scope.spawn(move || shared.enter(|| assert!(Scratch::new().take(9).is_none())));
                });
            })
            .expect_err("the other worker exhausted the same reservation");
        assert_eq!(
            failure.slug(),
            errors::core::server_memory_limit().error().slug()
        );
    }
}
