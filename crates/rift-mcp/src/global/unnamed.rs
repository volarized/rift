//! The library names an answer about the project goes without, and how long it waits for them.
//!
//! The edges of the project come from the project. The global index adds the file, line and
//! release of a library symbol they reach, so an answer that does not get them in time shows
//! the name as the project writes it.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rift_protocol::identity::SymbolAddress;
use tokio::time::Instant;

use super::RouteState;

/// How long one answer about the project waits for library names, over all its reads.
///
/// The request goes on after it, so the next answer has the names. It protects the time an
/// answer about the project may take, whatever the global index does.
pub(crate) const LIBRARY_NAMES_WAIT: Duration = Duration::from_millis(200);

/// Why an answer shows a library symbol without its file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Unnamed {
    /// The global index had not answered when the wait ended.
    Pending,
    /// The request ended in this state.
    Failed(RouteState),
    /// The global index answered with no declaration the answer can use.
    Undeclared,
}

/// The library symbols an answer shows without their file.
pub(crate) type UnnamedTargets = BTreeMap<SymbolAddress, Unnamed>;

tokio::task_local! {
    /// The library names of the running answer about the project.
    static LIBRARY_NAMES: Arc<LibraryNames>;
}

/// What an answer has left of [`LIBRARY_NAMES_WAIT`]. Reads that wait at the same time use
/// the same part of it.
#[derive(Debug)]
struct WaitBudget {
    left: Duration,
    /// When the running waits began, and how many they are.
    running: Option<(Instant, usize)>,
}

impl WaitBudget {
    /// Begins one wait; returns when it must end.
    fn begin(&mut self) -> Instant {
        let (since, waits) = self.running.unwrap_or_else(|| (Instant::now(), 0));
        self.running = Some((since, waits.saturating_add(1)));
        since + self.left
    }

    /// Ends one wait. The last of those that ran together takes their time from the budget.
    fn end(&mut self) {
        let Some((since, waits)) = self.running.take() else {
            return;
        };
        if waits > 1 {
            self.running = Some((since, waits - 1));
        } else {
            self.left = self.left.saturating_sub(since.elapsed());
        }
    }
}

/// The library names one answer about the project shares between its reads. A name one of
/// them went without stays unnamed in the others.
#[derive(Debug)]
pub(crate) struct LibraryNames {
    budget: Mutex<WaitBudget>,
    unnamed: Mutex<UnnamedTargets>,
}

impl LibraryNames {
    /// The names of an answer that waits [`LIBRARY_NAMES_WAIT`] at most.
    pub(crate) fn brief() -> Arc<Self> {
        Arc::new(Self {
            budget: Mutex::new(WaitBudget {
                left: LIBRARY_NAMES_WAIT,
                running: None,
            }),
            unnamed: Mutex::default(),
        })
    }

    /// The names of the running answer; `None` outside an answer about the project.
    pub(crate) fn current() -> Option<Arc<Self>> {
        LIBRARY_NAMES.try_with(Arc::clone).ok()
    }

    /// Runs `answer`, whose reads share these names.
    pub(crate) async fn shared_by<T>(self: Arc<Self>, answer: impl Future<Output = T>) -> T {
        LIBRARY_NAMES.scope(self, answer).await
    }

    /// Begins a wait of one read for the global index. It lasts until the returned guard is
    /// dropped.
    pub(crate) fn wait(&self) -> NamesWait<'_> {
        let end = self.budget().begin();
        NamesWait { names: self, end }
    }

    /// Why the answer already goes without the name of `address`.
    pub(crate) fn left_out(&self, address: &SymbolAddress) -> Option<Unnamed> {
        self.held().get(address).copied()
    }

    /// Goes without `unnamed` in every later read of the answer.
    pub(crate) fn leave_out(&self, unnamed: &UnnamedTargets) {
        let mut held = self.held();
        for (address, cause) in unnamed {
            held.entry(address.clone()).or_insert(*cause);
        }
    }

    /// Writes one log line when the answer of `operation` did not wait for the global index.
    pub(crate) fn log_pending(&self, operation: &str) {
        let targets = self
            .held()
            .values()
            .filter(|cause| **cause == Unnamed::Pending)
            .count();
        if targets > 0 {
            rift_tracing::info!(
                component = "mcp",
                operation,
                targets,
                "library symbols have no file in this answer: the global index had not answered"
            );
        }
    }

    fn held(&self) -> std::sync::MutexGuard<'_, UnnamedTargets> {
        self.unnamed.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn budget(&self) -> std::sync::MutexGuard<'_, WaitBudget> {
        self.budget.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// One running wait of a read for the global index.
#[derive(Debug)]
pub(crate) struct NamesWait<'names> {
    names: &'names LibraryNames,
    end: Instant,
}

impl NamesWait<'_> {
    /// When a read that ends at `deadline` stops this wait.
    pub(crate) fn end(&self, deadline: Instant) -> Instant {
        deadline.min(self.end)
    }

    /// Whether the answer has already waited as long as it may.
    pub(crate) fn is_over(&self) -> bool {
        self.end <= Instant::now()
    }
}

impl Drop for NamesWait<'_> {
    fn drop(&mut self) {
        self.names.budget().end();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn address(name: &str) -> SymbolAddress {
        SymbolAddress::parse(&format!("rift://symbol/rust/std/fs#{name}")).expect("address")
    }

    fn pending(name: &str) -> UnnamedTargets {
        UnnamedTargets::from([(address(name), Unnamed::Pending)])
    }

    #[tokio::test(start_paused = true)]
    async fn the_reads_of_one_answer_share_one_brief_wait() {
        let names = LibraryNames::brief();
        let deadline = Instant::now() + Duration::from_secs(10);
        let first = names.wait();
        assert_eq!(first.end(deadline), Instant::now() + LIBRARY_NAMES_WAIT);
        tokio::time::advance(LIBRARY_NAMES_WAIT / 4).await;
        let beside = names.wait();
        assert_eq!(beside.end(deadline), first.end(deadline));
        drop(first);
        tokio::time::advance(LIBRARY_NAMES_WAIT / 4).await;
        drop(beside);

        // The work between two waits costs nothing of them.
        tokio::time::advance(Duration::from_secs(1)).await;
        let later = names.wait();
        assert_eq!(later.end(deadline), Instant::now() + LIBRARY_NAMES_WAIT / 2);
        let now = Instant::now();
        assert_eq!(later.end(now), now, "a deadline before it ends it");
        tokio::time::advance(LIBRARY_NAMES_WAIT).await;
        drop(later);
        assert!(names.wait().is_over(), "nothing is left for a later read");
    }

    #[test]
    fn a_name_keeps_the_first_cause_it_was_left_out_for() {
        let names = LibraryNames::brief();
        names.leave_out(&pending("read"));
        names.leave_out(&UnnamedTargets::from([(
            address("read"),
            Unnamed::Undeclared,
        )]));
        assert_eq!(names.left_out(&address("read")), Some(Unnamed::Pending));
        assert_eq!(names.left_out(&address("write")), None);
    }
}
