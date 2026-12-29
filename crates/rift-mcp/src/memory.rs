//! One memory budget for all operations of the serving process.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use rift_error::{RiftError, errors};
use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};

use crate::repository_http::RepositoryWorkspaceRegistry;
use crate::validation::IndexValidation;

/// Registration is weak so releasing a workspace also releases its indexes.
pub(crate) struct MemoryBudget {
    limit: u64,
    reserved: AtomicU64,
    pressure: AtomicUsize,
    large: Arc<RwLock<()>>,
    repository: OnceLock<Weak<RepositoryWorkspaceRegistry>>,
    history: Mutex<Vec<Weak<rift_server::HistoryAnalysis>>>,
    workspaces: Mutex<Vec<Weak<IndexValidation>>>,
    used: fn() -> u64,
}

fn register<T>(list: &Mutex<Vec<Weak<T>>>, item: &Arc<T>) {
    let mut list = list
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    list.retain(|entry| entry.strong_count() > 0);
    list.push(Arc::downgrade(item));
}

fn live<T>(list: &Mutex<Vec<Weak<T>>>) -> Vec<Arc<T>> {
    list.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .filter_map(Weak::upgrade)
        .collect()
}

impl MemoryBudget {
    pub(crate) fn new(limit: u64) -> Self {
        Self {
            limit,
            reserved: AtomicU64::new(0),
            pressure: AtomicUsize::new(0),
            large: Arc::default(),
            repository: OnceLock::new(),
            history: Mutex::default(),
            workspaces: Mutex::default(),
            used: rift_tracing::server_memory_bytes,
        }
    }

    pub(crate) fn repository(&self, repository: &Arc<RepositoryWorkspaceRegistry>) {
        let _ = self.repository.set(Arc::downgrade(repository));
    }

    pub(crate) fn workspace(&self, validation: &Arc<IndexValidation>) {
        register(&self.workspaces, validation);
    }

    pub(crate) fn history(&self, analysis: &Arc<rift_server::HistoryAnalysis>) {
        register(&self.history, analysis);
    }

    pub(crate) const fn limit(&self) -> u64 {
        self.limit
    }

    pub(crate) fn under_pressure(&self) -> bool {
        self.pressure.load(Ordering::Acquire) > 0 || !self.fits()
    }

    fn fits(&self) -> bool {
        (self.used)().saturating_add(self.reserved.load(Ordering::Acquire)) <= self.limit
    }

    /// Keep the reservation until the worker ends, even when its caller goes away.
    pub(crate) async fn admit(
        self: &Arc<Self>,
        bytes: u64,
        large: bool,
    ) -> Result<Reservation, RiftError> {
        if bytes > self.limit {
            return errors::core::server_memory_limit().fail();
        }
        let mut reservation = Reservation {
            budget: Arc::clone(self),
            bytes,
            pressure: false,
            shared: None,
            exclusive: None,
        };
        self.reserved.fetch_add(bytes, Ordering::AcqRel);
        if !self.fits() {
            reservation.pressure = true;
            self.pressure.fetch_add(1, Ordering::AcqRel);
            for analysis in live(&self.history) {
                analysis.clear_objects();
            }
            if let Some(registry) = self.repository.get().and_then(Weak::upgrade) {
                while !self.fits() && registry.release_for_memory().await {}
            }
            for workspace in live(&self.workspaces) {
                while !self.fits() && workspace.release_answer() {}
                if !self.fits() {
                    workspace.stop_idle_engines().await;
                }
            }
        }
        if large {
            if self.fits() {
                reservation.shared = Some(Arc::clone(&self.large).read_owned().await);
            } else {
                reservation.exclusive = Some(Arc::clone(&self.large).write_owned().await);
            }
        }
        Ok(reservation)
    }
}

pub(crate) struct Reservation {
    budget: Arc<MemoryBudget>,
    bytes: u64,
    pressure: bool,
    shared: Option<OwnedRwLockReadGuard<()>>,
    exclusive: Option<OwnedRwLockWriteGuard<()>>,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.budget.reserved.fetch_sub(self.bytes, Ordering::AcqRel);
        if self.pressure {
            self.budget.pressure.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pressure_serializes_large_work_and_only_refuses_an_oversized_request()
    -> Result<(), RiftError> {
        let mut budget = MemoryBudget::new(100);
        budget.used = || 80;
        let budget = Arc::new(budget);
        let first = budget.admit(30, true).await?;
        assert!(budget.under_pressure());
        let next = budget.admit(30, true);
        tokio::pin!(next);
        tokio::select! {
            biased;
            _ = &mut next => panic!("a second large operation started"),
            () = tokio::task::yield_now() => {}
        }
        drop(first);
        drop(next.await?);
        assert!(!budget.under_pressure());
        drop(budget.admit(100, true).await?);
        let Err(error) = budget.admit(101, true).await else {
            panic!("oversized request")
        };
        assert!(error.to_string().contains("server.limits.memory"));
        Ok(())
    }
}
