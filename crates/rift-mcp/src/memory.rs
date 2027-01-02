//! One memory budget for all operations of the serving process.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use rift_error::{RiftError, errors};
use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};

use crate::repository_http::RepositoryWorkspaceRegistry;
use crate::validation::IndexValidation;

/// Only growth since the previous observation can fulfill a reservation.
/// Assign each byte to at most one running operation, oldest first.
#[derive(Default)]
struct Reservations {
    last: u64,
    next: u64,
    #[cfg(test)]
    peak: usize,
    pending: Vec<(u64, u64)>,
    /// There is one analysis turn for the whole process. Its reservation
    /// counts against other work but cannot block that same turn.
    history: Option<u64>,
    /// Changes only when another operation returns space. Dropping the
    /// failed comparison itself must not immediately wake its retry.
    releases: u64,
}

impl Reservations {
    fn observe(&mut self, live: u64) -> u64 {
        let mut growth = live.saturating_sub(self.last);
        self.last = live;
        let mut total = 0_u64;
        for (_, remaining) in &mut self.pending {
            let spent = growth.min(*remaining);
            growth -= spent;
            *remaining -= spent;
            total = total.saturating_add(*remaining);
        }
        total
    }
}

/// Registration is weak so releasing a workspace also releases its indexes.
pub(crate) struct MemoryBudget {
    limit: u64,
    reserved: Mutex<Reservations>,
    pub(crate) pressure: Arc<AtomicUsize>,
    large: Arc<RwLock<()>>,
    parsers: Arc<RwLock<()>>,
    history_batch: tokio::sync::Mutex<()>,
    released: tokio::sync::Notify,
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
            reserved: Mutex::default(),
            pressure: Arc::default(),
            large: Arc::default(),
            parsers: Arc::default(),
            history_batch: tokio::sync::Mutex::default(),
            released: tokio::sync::Notify::new(),
            repository: OnceLock::new(),
            history: Mutex::default(),
            workspaces: Mutex::default(),
            used: rift_tracing::server_memory_bytes,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_usage(mut self, used: fn() -> u64) -> Self {
        self.used = used;
        self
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

    #[cfg(test)]
    pub(crate) async fn hold_large_operations(&self) -> tokio::sync::OwnedRwLockWriteGuard<()> {
        Arc::clone(&self.large).write_owned().await
    }

    pub(crate) const fn limit(&self) -> u64 {
        self.limit
    }

    pub(crate) fn under_pressure(&self) -> bool {
        self.pressure.load(Ordering::Acquire) > 0 || !self.fits()
    }

    /// An idle publication can exceed the limit indefinitely. Give way only
    /// when an operation needs the memory or still holds a reservation.
    pub(crate) fn blocks_history(&self) -> bool {
        if self.pressure.load(Ordering::Acquire) > 0 {
            return true;
        }
        if self.fits() {
            return false;
        }
        let held = self.reservations();
        held.pending.iter().any(|(id, _)| Some(*id) != held.history)
    }

    /// Wait without the store writer, so a sync can take it in the meantime.
    pub(crate) async fn history_ready(&self, blocked: Option<u64>) {
        loop {
            let released = self.released.notified();
            let changed = blocked != Some(self.reservations().releases);
            if changed && !self.blocks_history() {
                return;
            }
            released.await;
        }
    }

    /// Under pressure, allow one history batch across worktrees through its
    /// write. Reads and edits never need this lock. Leave the worktrees open:
    /// releasing an idle checkout could stop the fill that called us.
    pub(crate) async fn history_batch(&self) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        if self.fits() {
            return None;
        }
        let turn = self.history_batch.lock().await;
        self.release_objects(0);
        for workspace in live(&self.workspaces) {
            if self.fits() {
                break;
            }
            workspace.release_read_cache();
            rift_tracing::forget_memory_sample();
        }
        (!self.fits()).then_some(turn)
    }

    fn fits(&self) -> bool {
        self.fits_with(0)
    }

    fn reservations(&self) -> std::sync::MutexGuard<'_, Reservations> {
        self.reserved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Called after returning the parser's reservations. The running operation
    /// keeps its own admission until it finishes.
    pub(crate) fn has_competing_work(&self) -> bool {
        self.reservations().pending.len() > 1
    }

    #[cfg(test)]
    pub(crate) async fn released_reservation(&self) {
        self.released.notified().await;
    }

    #[cfg(test)]
    pub(crate) fn peak_reservations(&self) -> usize {
        self.reservations().peak
    }

    fn fits_with(&self, bytes: u64) -> bool {
        let mut held = self.reservations();
        let used = (self.used)();
        let pending = held.observe(used);
        used.saturating_add(pending).saturating_add(bytes) <= self.limit
    }

    fn reserve(&self, bytes: u64, require_room: bool) -> Option<u64> {
        let mut held = self.reservations();
        let used = (self.used)();
        let pending = held.observe(used);
        if require_room && used.saturating_add(pending).saturating_add(bytes) > self.limit {
            return None;
        }
        held.next += 1;
        let id = held.next;
        held.pending.push((id, bytes));
        #[cfg(test)]
        {
            held.peak = held.peak.max(held.pending.len());
        }
        Some(id)
    }

    /// A parser already runs within an admitted operation. Reserve its additional
    /// working set atomically without waiting for the enclosing operation's lock.
    pub(crate) fn syntax(self: &Arc<Self>, bytes: u64) -> Option<Box<dyn Send>> {
        let shared = Arc::clone(&self.parsers).try_read_owned().ok()?;
        let id = self.reserve(bytes, true)?;
        Some(Box::new(Reservation {
            budget: Arc::clone(self),
            id: Some(id),
            pressure: false,
            shared: Some(shared),
            exclusive: None,
        }))
    }

    /// The caller already holds its operation admission. Give one parser
    /// the entire allowance until it finishes checking the file's actual size.
    pub(crate) fn syntax_alone(self: &Arc<Self>) -> Option<Box<dyn Send>> {
        let exclusive = Arc::clone(&self.parsers).try_write_owned().ok()?;
        Some(Box::new(Reservation {
            budget: Arc::clone(self),
            id: self.reserve(self.limit, false),
            pressure: false,
            shared: None,
            exclusive: Some(exclusive),
        }))
    }

    /// Extend one blocking comparison's reservation incrementally. The worker
    /// already has its permit, so growing it must never wait for another worker.
    pub(crate) fn listing(
        self: &Arc<Self>,
    ) -> impl Fn(usize, usize) -> Result<(), RiftError> + Send + Sync + use<> {
        let budget = Arc::clone(self);
        let reservation = OnceLock::new();
        move |add, release| {
            if add == 0 && reservation.get().is_none() {
                return Ok(());
            }
            reservation
                .get_or_init(|| budget.comparison_reservation())
                .adjust(add, release, None)
        }
    }

    /// The caller holds the sole analysis turn. One commit can still
    /// finish above budget when no other operation needs the memory.
    pub(crate) fn history_comparison<'a>(
        self: &'a Arc<Self>,
        blocked: &'a OnceLock<u64>,
    ) -> impl Fn(usize, usize) -> Result<(), RiftError> + Sync + 'a {
        let reservation = OnceLock::new();
        move |add: usize, release| {
            if add > release {
                self.release_objects(u64::try_from(add - release).unwrap_or(u64::MAX));
            }
            let held = reservation.get_or_init(|| {
                let held = self.comparison_reservation();
                self.reservations().history = held.id;
                held
            });
            held.adjust(add, release, Some(blocked))
        }
    }

    fn comparison_reservation(self: &Arc<Self>) -> Reservation {
        Reservation {
            budget: Arc::clone(self),
            id: self.reserve(0, false),
            pressure: false,
            shared: None,
            exclusive: None,
        }
    }

    fn release_objects(&self, bytes: u64) {
        if self.fits_with(bytes) {
            return;
        }
        for analysis in live(&self.history) {
            analysis.clear_objects();
            rift_tracing::forget_memory_sample();
            if self.fits_with(bytes) {
                return;
            }
        }
    }

    /// Check while cleanup runs. A release continues after this read can proceed.
    async fn reclaim(&self, bytes: u64) {
        self.release_objects(bytes);
        if self.fits_with(bytes) {
            return;
        }
        if let Some(registry) = self.repository.get().and_then(Weak::upgrade) {
            while !self.fits_with(bytes) {
                let release = registry.release_for_memory();
                tokio::pin!(release);
                let released = loop {
                    tokio::select! {
                        done = &mut release => break done,
                        () = tokio::time::sleep(std::time::Duration::from_millis(25)) => {
                            if self.fits_with(bytes) { return; }
                        }
                    }
                };
                if !released {
                    break;
                }
                rift_tracing::forget_memory_sample();
            }
        }
        let workspaces = live(&self.workspaces);
        for workspace in &workspaces {
            while !self.fits_with(bytes) && workspace.release_answer() {
                rift_tracing::forget_memory_sample();
            }
        }
        for workspace in workspaces {
            if self.fits_with(bytes) {
                return;
            }
            workspace.stop_idle_engines().await;
            rift_tracing::forget_memory_sample();
        }
    }

    /// Reserve cold startup before spawning. Live engine RSS consumes the
    /// reservation through the same observation as any other operation.
    pub(crate) fn python_engine(
        self: &Arc<Self>,
        bytes: u64,
    ) -> Result<rift_server::PythonMemoryGuard, RiftError> {
        let id = self
            .reserve(bytes, true)
            .ok_or_else(|| errors::core::server_memory_limit().error())?;
        let reservation = Reservation {
            budget: Arc::clone(self),
            id: Some(id),
            pressure: false,
            shared: None,
            exclusive: None,
        };
        Ok(Box::new(move || reservation.budget.fits()))
    }

    async fn shared(&self) -> OwnedRwLockReadGuard<()> {
        if let Ok(guard) = Arc::clone(&self.large).try_read_owned() {
            return guard;
        }
        let guard = Arc::clone(&self.large).read_owned().await;
        rift_tracing::forget_memory_sample();
        guard
    }

    /// Waiting operations reserve nothing. Register the outstanding part
    /// only after taking a place and checking the current sample again.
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
            id: None,
            pressure: false,
            shared: None,
            exclusive: None,
        };
        if large {
            reservation.shared = Some(self.shared().await);
        }
        reservation.id = self.reserve(bytes, true);
        if reservation.id.is_some() {
            return Ok(reservation);
        }
        reservation.pressure = true;
        self.pressure.fetch_add(1, Ordering::AcqRel);
        if large {
            drop(reservation.shared.take());
            self.reclaim(bytes).await;
            if self.fits_with(bytes) {
                let shared = self.shared().await;
                reservation.id = self.reserve(bytes, true);
                if reservation.id.is_some() {
                    reservation.shared = Some(shared);
                    reservation.end_pressure();
                    return Ok(reservation);
                }
            }
            let turn = Arc::clone(&self.large).write_owned().await;
            rift_tracing::forget_memory_sample();
            reservation.id = self.reserve(bytes, true);
            if reservation.id.is_some() {
                reservation.shared = Some(turn.downgrade());
                reservation.end_pressure();
                return Ok(reservation);
            }
            reservation.exclusive = Some(turn);
        } else {
            // A short read can itself release the last busy workspace.
            reservation.id = self.reserve(bytes, false);
            let budget = Arc::clone(self);
            drop(tokio::spawn(async move {
                if !budget.fits() {
                    budget.reclaim(0).await;
                }
            }));
            return Ok(reservation);
        }
        reservation.id = self.reserve(bytes, false);
        Ok(reservation)
    }
}

pub(crate) struct Reservation {
    budget: Arc<MemoryBudget>,
    id: Option<u64>,
    pressure: bool,
    shared: Option<OwnedRwLockReadGuard<()>>,
    exclusive: Option<OwnedRwLockWriteGuard<()>>,
}

impl Reservation {
    /// A read borrows the unspent part of the build's reservation. Live
    /// bytes stay charged. Only an exclusive build can lend under pressure
    /// when even the read's working space would exceed the budget.
    pub(crate) fn lend_batch(&mut self) -> bool {
        let bytes = rift_search::sparql::COMPUTED_BYTES_MAX as u64;
        let mut held = self.budget.reservations();
        let used = (self.budget.used)();
        let pending = held.observe(used);
        let Some((_, remaining)) = held.pending.iter_mut().find(|(id, _)| Some(*id) == self.id)
        else {
            return false;
        };
        let available = self
            .budget
            .limit
            .saturating_sub(used.saturating_add(pending - *remaining));
        // Growth already charged to this operation need not be reserved a
        // second time. Transfer the part still available to the paused build.
        if self.exclusive.is_none() {
            if available < crate::blocking::WORKER_STACK_BYTES as u64 {
                return false;
            }
            *remaining = bytes.min(available);
        } else {
            *remaining = bytes;
        }
        true
    }

    /// Return the matching workspace before requesting an answer. Live
    /// growth may already have consumed part of the estimate.
    fn adjust(
        &self,
        add: usize,
        release: usize,
        blocked: Option<&OnceLock<u64>>,
    ) -> Result<(), RiftError> {
        let add = u64::try_from(add).unwrap_or(u64::MAX);
        let release = u64::try_from(release).unwrap_or(u64::MAX);
        let mut held = self.budget.reservations();
        let used = (self.budget.used)();
        let pending = held.observe(used);
        let Some(position) = held.pending.iter().position(|(id, _)| Some(*id) == self.id) else {
            return Ok(());
        };
        let returned = release.min(held.pending[position].1);
        let extra = add.saturating_sub(returned);
        if extra != 0 && used.saturating_add(pending).saturating_add(extra) > self.budget.limit {
            let Some(wait) = blocked else {
                return errors::core::server_memory_limit().fail();
            };
            if held.pending.len() > 1 || self.budget.pressure.load(Ordering::Acquire) != 0 {
                let _ = wait.set(held.releases);
                return errors::core::server_memory_limit().fail();
            }
        }
        let remaining = &mut held.pending[position].1;
        *remaining = (*remaining - returned).saturating_add(add);
        if returned > add && blocked.is_none() {
            held.releases = held.releases.wrapping_add(1);
            self.budget.released.notify_waiters();
        }
        Ok(())
    }

    fn end_pressure(&mut self) {
        if self.pressure {
            self.pressure = false;
            self.budget.pressure.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        // A retry that sees the new release count must not still see
        // this client's pressure and wait for a second release.
        let pressure = self.pressure;
        self.end_pressure();
        if let Some(id) = self.id {
            let mut held = self.budget.reservations();
            held.observe((self.budget.used)());
            held.pending.retain(|(active, _)| *active != id);
            if held.history == Some(id) {
                held.history = None;
            } else {
                held.releases = held.releases.wrapping_add(1);
            }
        } else if pressure {
            let mut held = self.budget.reservations();
            held.releases = held.releases.wrapping_add(1);
        }
        self.budget.released.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    #[test]
    fn parser_reservations_compete_with_other_sources_and_recheck_growth() {
        static LIVE: AtomicU64 = AtomicU64::new(5);
        let budget = Arc::new(MemoryBudget::new(100).with_usage(|| LIVE.load(Ordering::Acquire)));
        let reserved = || {
            budget
                .reservations()
                .pending
                .iter()
                .map(|(_, bytes)| *bytes)
                .sum::<u64>()
        };
        let first = budget.syntax(70).expect("first source");
        assert_eq!(reserved(), 70);
        assert!(budget.syntax(26).is_none());
        let second = budget.syntax(25).expect("remaining room");
        assert_eq!(reserved(), 95);
        LIVE.store(101, Ordering::Release);
        assert!(budget.syntax(0).is_none());
        assert!(budget.syntax_alone().is_none());
        drop((first, second));
        assert_eq!(reserved(), 0);
        let turn = budget.syntax_alone().expect("single parser");
        assert_eq!(reserved(), budget.limit());
        assert!(budget.syntax_alone().is_none());
        LIVE.store(0, Ordering::Release);
        assert!(budget.syntax(0).is_none());
        drop(turn);
        drop(budget.syntax(100).expect("shared parsing resumes"));
        assert_eq!(reserved(), 0);
        assert!(budget.reservations().pending.is_empty());
    }

    #[tokio::test]
    async fn comparison_budget_only_counts_a_listing_that_has_taken_space() -> Result<(), RiftError>
    {
        let budget = Arc::new(MemoryBudget::new(100).with_usage(|| 0));
        let _read = budget.admit(10, false).await?;
        let listing = budget.listing();
        listing(0, 0)?;
        assert!(!budget.has_competing_work());
        listing(20, 0)?;
        assert!(budget.has_competing_work());
        assert!(budget.syntax(71).is_none());
        drop(listing);
        assert!(budget.syntax(90).is_some());
        Ok(())
    }

    #[test]
    fn comparison_budget_keeps_the_clients_allowance() -> Result<(), RiftError> {
        let budget = Arc::new(MemoryBudget::new(100).with_usage(|| 0));
        let client = budget.listing();
        client(70, 0)?;
        let blocked = OnceLock::new();
        let history = budget.history_comparison(&blocked);
        assert!(history(50, 0).is_err());
        client(30, 0)?;
        drop(client);
        history(120, 0)?;
        Ok(())
    }

    #[test]
    fn staged_listings_share_room_until_the_comparison_ends() -> Result<(), RiftError> {
        let budget = Arc::new(MemoryBudget::new(100).with_usage(|| 10));
        let first = budget.listing();
        let second = budget.listing();
        first(50, 0)?;
        second(40, 0)?;
        assert!(second(1, 0).is_err());
        drop(first);
        second(50, 0)?;
        Ok(())
    }

    #[test]
    fn python_children_share_admission_and_stop_on_live_growth() -> Result<(), RiftError> {
        static USED: AtomicU64 = AtomicU64::new(20);
        let budget = Arc::new(MemoryBudget::new(100).with_usage(|| USED.load(Ordering::Acquire)));
        let first = budget.python_engine(50)?;
        assert!(budget.python_engine(31).is_err());
        let second = budget.python_engine(30)?;
        USED.store(100, Ordering::Release);
        assert!(first() && second());
        USED.store(101, Ordering::Release);
        assert!(!first() && !second());
        drop((first, second));
        USED.store(20, Ordering::Release);
        assert!(budget.python_engine(80).is_ok());
        Ok(())
    }

    #[tokio::test]
    async fn materialized_bytes_leave_the_reservation_once() -> Result<(), RiftError> {
        static LIVE: AtomicU64 = AtomicU64::new(40);
        let mut budget = MemoryBudget::new(100);
        budget.used = || LIVE.load(Ordering::Acquire);
        let budget = Arc::new(budget);
        let first = budget.admit(40, true).await?;
        assert!(!budget.has_competing_work());
        LIVE.store(70, Ordering::Release);
        let second = budget.admit(20, false).await?;
        assert!(budget.has_competing_work());
        assert!(
            budget.fits(),
            "only ten bytes of the first forty are outstanding"
        );
        assert!(!budget.under_pressure());
        LIVE.store(71, Ordering::Release);
        assert!(budget.fits());
        LIVE.store(101, Ordering::Release);
        assert!(!budget.fits());
        drop((first, second));
        Ok(())
    }

    #[tokio::test]
    async fn a_waiter_checks_memory_again_after_the_writer_finishes() -> Result<(), RiftError> {
        static LIVE: AtomicU64 = AtomicU64::new(95);
        let mut budget = MemoryBudget::new(100);
        budget.used = || LIVE.load(Ordering::Acquire);
        let budget = Arc::new(budget);
        let first = budget.admit(20, true).await?;
        let next = budget.admit(20, true);
        tokio::pin!(next);
        tokio::select! {
            biased;
            _ = &mut next => panic!("second writer ran"),
            () = tokio::task::yield_now() => {}
        }
        LIVE.store(10, Ordering::Release);
        drop(first);
        let next = next.await?;
        assert!(!budget.under_pressure());
        assert!(budget.large.try_read().is_ok());
        drop(next);
        Ok(())
    }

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

    #[tokio::test]
    async fn a_build_lends_the_unspent_bytes_after_one_page_of_growth() -> Result<(), RiftError> {
        static LIVE: AtomicU64 = AtomicU64::new(0);
        let bytes = rift_search::sparql::COMPUTED_BYTES_MAX as u64;
        let budget = Arc::new(MemoryBudget::new(bytes).with_usage(|| LIVE.load(Ordering::Acquire)));
        let mut build = budget.admit(bytes, true).await?;
        LIVE.store(4096, Ordering::Release);
        assert!(build.lend_batch());
        assert!(budget.fits());
        assert_eq!(budget.reservations().pending[0].1, bytes - 4096);
        assert_eq!(budget.peak_reservations(), 1);
        LIVE.store(bytes, Ordering::Release);
        assert!(!build.lend_batch());
        Ok(())
    }
}
