//! Scratch space shared by a publication and its parallel resolution jobs.

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::sync::{
    Arc, Mutex, PoisonError,
    atomic::{AtomicUsize, Ordering},
};

use rift_error::{RiftError, errors};

thread_local! {
    // A worker can run another job while waiting for a parallel pass.
    // Only the synchronous callers of a refused lookup need to unwind.
    static REFUSALS: Cell<Lookup> = const { Cell::new(Lookup { all: 0, bytes: 0 }) };
    // A pass with completed answers can first try the lookup with its cache.
    // A shortage on that attempt is private until it has tried without it.
    static CACHED: Cell<bool> = const { Cell::new(false) };
    static CURRENT: RefCell<Option<ResolutionBudget>> = const { RefCell::new(None) };
}

/// A worker's reservation, shared with the jobs that it starts.
#[derive(Clone)]
pub struct ResolutionBudget(Arc<State>);

struct State {
    available: AtomicUsize,
    limit: usize,
    rust_warnings: Mutex<BTreeSet<&'static str>>,
    #[cfg(test)]
    charged_call: Option<&'static str>,
    warned: Mutex<BTreeSet<(String, String, &'static str)>>,
    cancelled: Arc<dyn Fn() -> bool + Send + Sync>,
}

/// A refusal inside a lookup invalidates its tentative answer, even
/// when another branch would otherwise supply a target.
#[derive(Clone, Copy, Default)]
pub(crate) struct Lookup {
    all: usize,
    bytes: usize,
}

impl Lookup {
    pub(crate) fn start() -> Self {
        REFUSALS.get()
    }

    pub(crate) fn refused(self) -> bool {
        REFUSALS.get().all != self.all
    }

    /// Only memory pressure can change on an otherwise identical build.
    pub(crate) fn out_of_memory(self) -> bool {
        REFUSALS.get().bytes != self.bytes
    }

    fn record(bytes: bool) {
        let mut current = Self::start();
        current.all = current.all.wrapping_add(1);
        current.bytes = current.bytes.wrapping_add(usize::from(bytes));
        REFUSALS.set(current);
    }

    /// None means to discard the completed answers and make one fresh attempt.
    pub(crate) fn try_cached<T>(read: impl FnOnce() -> T) -> Option<T> {
        if CACHED.replace(true) {
            // The caller already owns the retry.
            return Some(read());
        }
        let attempt = Self::start();
        let result = read();
        if CACHED.replace(false) && attempt.out_of_memory() {
            REFUSALS.set(attempt);
            return None;
        }
        Some(result)
    }
}

struct Restore(Option<ResolutionBudget>, Lookup, bool);
impl Drop for Restore {
    fn drop(&mut self) {
        CURRENT.replace(self.0.take());
        REFUSALS.set(self.1);
        CACHED.set(self.2);
    }
}

impl ResolutionBudget {
    /// Shares the bytes already reserved by the worker.
    pub fn new(bytes: usize, cancelled: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self(Arc::new(State {
            available: AtomicUsize::new(bytes),
            limit: bytes,
            rust_warnings: Mutex::default(),
            #[cfg(test)]
            charged_call: None,
            warned: Mutex::default(),
            cancelled: Arc::new(cancelled),
        }))
    }

    /// Exercise a reservation in a specific call, including on parallel workers.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn charging_call(mut self, name: &'static str) -> Self {
        Arc::get_mut(&mut self.0)
            .expect("before sharing")
            .charged_call = Some(name);
        self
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
        let _restore = Restore(
            CURRENT.replace(Some(self.clone())),
            REFUSALS.take(),
            CACHED.replace(false),
        );
        job()
    }

    /// Cancellation stops publication. A lookup limit affects only its answer.
    ///
    /// # Errors
    ///
    /// Returns cancellation before a stopped publication can escape.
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

    pub(crate) fn ready(&self) -> Option<()> {
        (!(self.0.cancelled)()).then_some(())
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
    pub(crate) fn ready(&self) -> Option<()> {
        self.budget.ready()
    }

    pub(crate) const fn is_empty(&self) -> bool {
        self.bytes == 0
    }

    #[cfg(test)]
    pub(crate) fn charge_call(&mut self, path: &str, name: &str) -> Option<()> {
        if self.budget.0.charged_call == Some(name) {
            self.reserve(size_of::<String>(), path, name)?;
        }
        Some(())
    }

    /// Return the charge of a finished frame or a discarded set of answers.
    pub(crate) fn release(&mut self, bytes: usize) {
        if bytes != 0 {
            self.bytes -= bytes;
            self.budget.0.available.fetch_add(bytes, Ordering::Relaxed);
        }
    }

    /// Keep a charge only while the corresponding tables are alive.
    pub(crate) fn reserve(&mut self, bytes: usize, path: &str, name: &str) -> Option<()> {
        self.ready()?;
        if bytes == 0 {
            return Some(());
        }
        let state = &self.budget.0;
        if state
            .available
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                left.checked_sub(bytes)
            })
            .is_err()
        {
            if CACHED.get() {
                Lookup::record(true);
            } else {
                self.refuse(path, name, state.limit, "bytes");
            }
            return None;
        }
        self.bytes += bytes;
        Some(())
    }

    pub(crate) fn refuse(&self, path: &str, name: &str, limit: usize, unit: &'static str) {
        Lookup::record(unit == "bytes");
        // A step limit cannot be cured by freeing space.
        CACHED.set(false);
        // A callee can be an entire expression. Keep diagnostics bounded.
        let name = name.chars().take(96).collect::<String>();
        if self
            .budget
            .0
            .warned
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert((path.to_owned(), name.clone(), unit))
        {
            rift_tracing::warn!(
                component = "analysis",
                operation = "analysis.lookup_limit",
                path,
                name = %name,
                limit,
                unit,
                "Left a lookup without an answer at its limit"
            );
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        self.release(self.bytes);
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
    fn workers_share_space_and_only_the_refused_lookup_loses_its_answer() {
        let budget = ResolutionBudget::new(32, || false);
        budget
            .checked(|| {
                let mut first = Scratch::new();
                assert!(first.reserve(24, "a.js", "a").is_some());
                let mut second = Scratch::new();
                let outer = Lookup::start();
                let shared = ResolutionBudget::current();
                std::thread::scope(|scope| {
                    scope.spawn(move || {
                        shared.enter(|| {
                            for _ in 0..2 {
                                let attempt = Lookup::start();
                                assert!(Scratch::new().reserve(9, "b.js", "b").is_none());
                                assert!(attempt.refused());
                            }
                        });
                    });
                });
                assert!(!outer.refused());
                assert!(second.reserve(8, "a.js", "c").is_some());
                drop(first);
                assert!(second.reserve(24, "a.js", "d").is_some());
            })
            .expect("publish the other answers");
        assert_eq!(budget.0.warned.lock().expect("warnings").len(), 1);
    }
}
