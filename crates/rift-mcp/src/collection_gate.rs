//! The order collection takes its turns in: one whole build holds the collection lane at a
//! time, reads come first, and builds wait by priority.
//!
//! A build asks for a turn before each batch and keeps it until the batch ends, so it
//! pauses between batches, never inside one. Waiting reads may defer a turn nobody asked
//! for by one admission per worker. Higher priority builds still go first.
//! The whole build that held the last
//! turn keeps the lane between its batches; only a waiting whole build of higher priority
//! takes it from it.
//!
//! The reads of one worktree can queue without end, and the work of another is not to wait
//! for them. A waiting read therefore withholds neither the rebuild of an edit, whatever its
//! priority, nor a build a read or a sync asked for. Beside waiting reads one of each runs at
//! a time, and neither takes a permit or a thread of theirs.
//!
//! The preparation of a server's start is one batch, minutes on a large repository, and a
//! rebuild that reads a whole worktree can take many seconds. The rebuild of an edit
//! therefore runs beside them, in a side slot of one turn, when the lane has a second worker.
//! It takes the turn when a longer rebuild holds that slot, and when another edit does and
//! no other sort of build waits for the turn. A rebuild a read waits on takes the slot beside
//! a whole build. Neither takes a turn from the whole build that holds the lane. A whole build
//! that arrives while two edits run can wait for one of them to end, never for more than one.
//! On a lane of one worker such a rebuild runs between two batches, and one rebuild at most
//! goes before the whole build's next batch.
//!
//! Where an edit and a longer rebuild of one priority wait for the same place, the edit goes
//! first, and after one edit the rebuild. Edits go in the order they asked, so a worktree
//! edited without a pause holds up the edit of another one by one of its own.
//!
//! Work that no request waits for, such as a fold, takes no turn. It gives way to every build
//! and to the reads that wait or run, and it waits for reads [`READS_WAIT_MAX`] in all. No
//! read waits for such work here: the gate only counts reads.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;

/// How long no urgent work may have run before the background that gave way goes on. The
/// reads that wait for an edit compare the tree right after its publication, and a search
/// compares it once more a moment after its first comparison.
pub(crate) const CALM_TIME: Duration = Duration::from_millis(200);

/// How long a task that gives way sleeps before it looks at the gate again.
const CALM_POLL: Duration = Duration::from_millis(5);

/// How long one piece of background work waits for reads in all. Past it the work goes on
/// beside them, so reads that follow each other without an end do not hold it off for ever.
pub(crate) const READS_WAIT_MAX: Duration = Duration::from_secs(30);

/// What is left of the time one piece of background work waits for reads. The threads of the
/// work share it, and each of them counts its own waits.
#[derive(Clone)]
pub(crate) struct ReadsWait {
    left: Arc<Mutex<Duration>>,
}

impl ReadsWait {
    pub(crate) fn new(most: Duration) -> Self {
        Self {
            left: Arc::new(Mutex::new(most)),
        }
    }

    fn left(&self) -> MutexGuard<'_, Duration> {
        self.left.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the work waits for no read any more.
    pub(crate) fn is_spent(&self) -> bool {
        self.left().is_zero()
    }

    pub(crate) fn spend(&self, waited: Duration) {
        let mut left = self.left();
        *left = left.saturating_sub(waited);
    }

    /// Waits a moment and counts it.
    async fn pause(&self) {
        let started = tokio::time::Instant::now();
        tokio::time::sleep(CALM_POLL).await;
        self.spend(started.elapsed());
    }
}

/// What work that takes no turn gives way to at one moment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Occupant {
    /// A build that holds or waits for a turn.
    Build,
    /// A read, see [`GateState::reads_run`].
    Read,
}

/// Which collection goes first, lowest to highest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum CollectionPriority {
    /// A worktree indexed without a request.
    Background,
    /// The main worktree.
    Main,
    /// A worktree a read or a sync waits on.
    Asked,
}

/// One process's collection order. Clones share it.
#[derive(Clone)]
pub(crate) struct CollectionGate {
    inner: Arc<GateInner>,
    pool: Option<Arc<crate::blocking::BuildPool>>,
    pub(crate) memory: Arc<crate::memory::MemoryBudget>,
}

struct GateInner {
    state: Mutex<GateState>,
    /// Woken on every change that can grant a turn. Under test every gate shares
    /// [`test_hold::CHANGED`] instead, which a released hold wakes.
    #[cfg(not(any(test, feature = "fixtures")))]
    changed: Notify,
    /// The main worktree; none when every root the process serves counts as main.
    main: Option<PathBuf>,
    /// What the background gives way to now, over every root: the rebuilds of edited working
    /// trees that run or wait, and the requests that compare a tree with its publication.
    urgent: watch::Sender<usize>,
    /// How many of them are rebuilds.
    rebuilds: AtomicUsize,
}

/// One edit may pass between two turns of a served sync.
struct SyncTurns {
    id: u64,
    edit_passed: bool,
}

#[derive(Default)]
struct GateState {
    next_build: u64,
    /// Orders the roots by their latest build: a larger value is newer activity.
    clock: u64,
    activity: BTreeMap<PathBuf, u64>,
    /// The live builds, by id.
    builds: BTreeMap<u64, BuildEntry>,
    /// The builds waiting for a turn.
    waiting: std::collections::BTreeSet<u64>,
    /// The build that holds the turn now.
    running: Option<u64>,
    /// A second worker leaves a slot for a rebuild beside the running turn.
    workers: usize,
    /// Successful read admissions. A cancelled wait passes no build.
    admitted: usize,
    /// The rebuild that holds the side slot now.
    side: Option<u64>,
    /// The whole build that held the last turn of one and has not ended: it keeps the lane
    /// between its batches.
    owner: Option<u64>,
    /// Whether a rebuild took the turn a whole build waited for since that one's last: the
    /// next turn is the whole build's.
    rebuild_passed: bool,
    /// Whether an edit took a place while a longer rebuild waited, since the last one of
    /// those ran: the next one goes before the edits of its priority.
    edit_passed: bool,
    /// The sync that held a turn and has not ended. No other sync takes its first turn
    /// before then: each holds collection permits while it writes and fills history.
    syncing: Option<SyncTurns>,
    /// Read lane runs waiting for a permit.
    read_waits: usize,
    /// Read lane runs that hold a permit and answer a request.
    reads: usize,
    /// When a read last ended, or its wait for a permit did.
    read_ended: Option<Instant>,
    /// The requests waiting on each root's index now.
    requests: BTreeMap<PathBuf, usize>,
    /// The whole build the other worktrees wait for to lay their index over it.
    deriving: Option<u64>,
    /// The whole builds waiting for `deriving`.
    awaiting: std::collections::BTreeSet<u64>,
    /// The roots whose next whole build a read or a sync waits on.
    asked: std::collections::BTreeSet<PathBuf>,
}

/// What one registered build collects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BuildKind {
    /// The whole index of a worktree, in batches.
    Whole,
    /// One batch: a rebuild that may read the whole worktree, or a watcher start.
    Rebuild,
    /// One batch: the rebuild of an edit, which builds no whole index.
    Edit,
    /// One batch: a rebuild that compares the whole worktree, and mostly finds a few files
    /// that moved. Its turn decides what it is: an edit when a read waits then, and a
    /// [`Self::Rebuild`] otherwise.
    Comparison,
    /// The two batches of a served sync, with the store's writes between them.
    Sync,
}

impl BuildKind {
    /// Whether the build is a single batch over a worktree that is served.
    const fn is_rebuild(self) -> bool {
        matches!(self, Self::Rebuild | Self::Edit | Self::Comparison)
    }
}

struct BuildEntry {
    /// Read admissions at the start of this wait for a turn.
    waiting_since: usize,
    root: PathBuf,
    priority: CollectionPriority,
    kind: BuildKind,
    /// Whether the build held a turn, or, for a sync, the whole build of its root did.
    started: bool,
}

impl GateState {
    /// Whether a read waits for a permit, runs, or ended less than [`CALM_TIME`] ago: a request
    /// takes several steps, each a run of its own.
    fn reads_run(&self) -> bool {
        self.read_waits > 0
            || self.reads > 0
            || self
                .read_ended
                .is_some_and(|ended| ended.elapsed() < CALM_TIME)
    }

    /// The priority of `build`: its own, or that of a build waiting for the index it
    /// derives when that one is higher.
    fn priority(&self, build: u64) -> Option<CollectionPriority> {
        let own = self.builds.get(&build)?.priority;
        let waiting = self
            .awaiting
            .iter()
            .filter(|_| self.deriving == Some(build))
            .filter_map(|waiting| self.builds.get(waiting))
            .map(|entry| entry.priority)
            .max();
        Some(waiting.map_or(own, |waiting| waiting.max(own)))
    }

    fn kind(&self, build: u64) -> Option<BuildKind> {
        self.builds.get(&build).map(|entry| entry.kind)
    }

    fn is_rebuild(&self, build: u64) -> bool {
        self.kind(build).is_some_and(BuildKind::is_rebuild)
    }

    fn is_edit(&self, build: u64) -> bool {
        match self.kind(build) {
            Some(BuildKind::Edit) => true,
            Some(BuildKind::Comparison) => self.read_waits > 0,
            _ => false,
        }
    }

    /// Whether `build` may take a turn between two batches of the whole build that keeps
    /// the lane at the same priority: a rebuild a request waits on, or the second batch of
    /// a sync.
    fn between_batches(&self, build: u64) -> bool {
        self.builds
            .get(&build)
            .is_some_and(|entry| match entry.kind {
                BuildKind::Whole => false,
                BuildKind::Rebuild | BuildKind::Edit | BuildKind::Comparison => {
                    entry.priority == CollectionPriority::Asked
                }
                BuildKind::Sync => entry.started,
            })
    }

    /// Whether `build` takes the side slot now, and not the turn.
    ///
    /// An edit does, unless a longer rebuild holds the slot, or another edit does and nothing
    /// else wants the turn: it then takes the turn when that is free. Another rebuild does
    /// when a request waits on it and the turn is taken or kept by a whole build; while a read
    /// waits for a permit, only beside a turn nobody asked for.
    fn beside(&self, build: u64) -> bool {
        if self.workers < 2 || !self.is_rebuild(build) {
            return false;
        }
        if self.is_edit(build) {
            return self
                .side
                .is_none_or(|side| self.is_edit(side) && !self.edits_alone());
        }
        self.is_asked_build(build)
            && if self.read_waits == 0 {
                self.running.is_some() || self.owner.is_some()
            } else {
                self.running
                    .is_some_and(|running| !self.is_asked_build(running))
            }
    }

    /// Whether the turn is free and nothing but edits waits for it, no read for a permit
    /// either.
    fn edits_alone(&self) -> bool {
        self.read_waits == 0
            && self.running.is_none()
            && self.owner.is_none()
            && self.waiting.iter().all(|build| self.is_edit(*build))
    }

    /// Whether `build` is one a read or a sync asked for, other than the rebuild of an edit.
    fn is_asked_build(&self, build: u64) -> bool {
        !self.is_edit(build) && self.priority(build) == Some(CollectionPriority::Asked)
    }

    /// An edit and a requested build may each run even before the read batch ends.
    fn withheld(&self, build: u64) -> bool {
        if self.read_waits == 0 {
            return false;
        }
        let mut granted = self.running.into_iter().chain(self.side);
        if self.is_edit(build) {
            granted.any(|running| self.is_edit(running))
        } else if self.is_asked_build(build) {
            granted.any(|running| self.is_asked_build(running))
        } else {
            self.builds.get(&build).is_some_and(|entry| {
                self.admitted.wrapping_sub(entry.waiting_since) < self.workers.max(1)
            })
        }
    }

    /// Whether `build` is a sync that waits for another one to end.
    fn behind_sync(&self, build: u64) -> bool {
        self.kind(build) == Some(BuildKind::Sync)
            && self.syncing.as_ref().is_some_and(|sync| sync.id != build)
    }

    /// The whole builds that wait for a turn, or keep the lane between two batches.
    fn whole_builds(&self) -> impl Iterator<Item = u64> + '_ {
        let waiting = self.waiting.iter().copied();
        self.owner
            .into_iter()
            .chain(waiting.filter(move |build| self.kind(*build) == Some(BuildKind::Whole)))
    }

    /// The order key [`Self::next`] grants the next turn by: the larger goes first.
    fn rank(&self, build: u64) -> (Option<CollectionPriority>, [bool; 4], u64, Reverse<u64>) {
        let is_rebuild = self.is_rebuild(build);
        (
            self.priority(build),
            [
                self.between_batches(build),
                Some(build) == self.owner,
                is_rebuild,
                is_rebuild && self.is_edit(build) != self.edit_passed,
            ],
            // Ordered by activity, two worktrees edited without a pause would take every
            // turn from the rebuild of a third.
            if is_rebuild { 0 } else { self.activity(build) },
            Reverse(build),
        )
    }

    fn activity(&self, build: u64) -> u64 {
        self.builds
            .get(&build)
            .and_then(|entry| self.activity.get(&entry.root))
            .copied()
            .unwrap_or(0)
    }

    #[cfg(any(test, feature = "fixtures"))]
    fn held(&self, build: u64) -> bool {
        self.builds
            .get(&build)
            .is_some_and(|entry| test_hold::holds(&entry.root, entry.started))
    }

    #[cfg(not(any(test, feature = "fixtures")))]
    #[expect(
        clippy::unused_self,
        reason = "only a test holds a root; the call keeps one grant rule for both builds"
    )]
    const fn held(&self, _build: u64) -> bool {
        false
    }

    /// The waiting build the next turn goes to, if one may take it now: highest priority
    /// first, within a priority a build that may go between two batches, then the build
    /// that holds the lane, then an edit, or a longer rebuild once an edit passed one, then
    /// the rebuild that asked first, then newest activity.
    /// After one rebuild a whole build goes before the next rebuild, whatever its
    /// priority. A sync waits until the one that held a turn before it ended. A build
    /// [`Self::withheld`] names is passed over as if it did not wait.
    fn next(&self) -> Option<u64> {
        if self.running.is_some() {
            return None;
        }
        let whole_due =
            self.rebuild_passed && self.whole_builds().any(|build| !self.withheld(build));
        let best = self
            .waiting
            .iter()
            .copied()
            .filter(|build| !self.beside(*build) && !self.behind_sync(*build))
            .filter(|build| !self.withheld(*build))
            .filter(|build| !whole_due || !self.is_rebuild(*build))
            .max_by_key(|build| self.rank(*build))?;
        let best = match &self.syncing {
            // A sync asks at the highest priority. Give a queued save a capture
            // turn even when it cannot run beside the sync.
            Some(sync) if sync.id == best && !sync.edit_passed && !whole_due => self
                .waiting
                .iter()
                .copied()
                .filter(|id| self.is_edit(*id) && !self.beside(*id) && !self.withheld(*id))
                .filter(|id| self.owner.is_none() || self.between_batches(*id))
                .max_by_key(|id| self.rank(*id))
                .unwrap_or(best),
            Some(sync)
                if sync.edit_passed
                    && self.is_edit(best)
                    && self.waiting.contains(&sync.id)
                    && !self.withheld(sync.id) =>
            {
                sync.id
            }
            _ => best,
        };
        if self.held(best) {
            return None;
        }
        if let Some(owner) = self
            .owner
            .filter(|owner| *owner != best && !self.withheld(*owner))
            && !self.between_batches(best)
            && self.priority(owner) >= self.priority(best)
        {
            return None;
        }
        Some(best)
    }

    /// The waiting rebuild the side slot goes to, if it is free, in the order of
    /// [`Self::next`].
    fn next_beside(&self) -> Option<u64> {
        if self.side.is_some() {
            return None;
        }
        self.waiting
            .iter()
            .copied()
            .filter(|build| self.beside(*build) && !self.withheld(*build))
            .max_by_key(|build| self.rank(*build))
            .filter(|build| !self.held(*build))
    }

    /// Gives `id` the side slot when `beside`, and the turn otherwise.
    fn grant(&mut self, id: u64, beside: bool) {
        self.waiting.remove(&id);
        let is_edit = self.is_edit(id);
        if self.is_rebuild(id) {
            let longer_waits = |build: &u64| self.is_rebuild(*build) && !self.is_edit(*build);
            self.edit_passed = is_edit && self.waiting.iter().any(longer_waits);
        }
        if is_edit && let Some(sync) = &mut self.syncing {
            sync.edit_passed = true;
        }
        if beside {
            self.side = Some(id);
        } else {
            self.running = Some(id);
            match self.kind(id) {
                Some(BuildKind::Whole) => {
                    self.owner = Some(id);
                    self.rebuild_passed = false;
                    self.start_syncs_of(id);
                }
                Some(BuildKind::Rebuild | BuildKind::Edit | BuildKind::Comparison) => {
                    let whole_waits = self.whole_builds().next().is_some();
                    self.rebuild_passed = whole_waits;
                }
                Some(BuildKind::Sync) => {
                    self.syncing = Some(SyncTurns {
                        id,
                        edit_passed: false,
                    });
                }
                None => {}
            }
        }
        if let Some(entry) = self.builds.get_mut(&id) {
            entry.started = true;
            if entry.kind == BuildKind::Comparison {
                entry.kind = if is_edit {
                    BuildKind::Edit
                } else {
                    BuildKind::Rebuild
                };
            }
        }
    }

    /// Marks the syncs of the root `whole` builds as started: their line ended with it.
    fn start_syncs_of(&mut self, whole: u64) {
        let Some(root) = self.builds.get(&whole).map(|entry| entry.root.clone()) else {
            return;
        };
        for entry in self.builds.values_mut() {
            if entry.kind == BuildKind::Sync && entry.root == root {
                entry.started = true;
            }
        }
    }
}

impl std::fmt::Debug for CollectionGate {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.state();
        formatter
            .debug_struct("CollectionGate")
            .field("builds", &state.builds.len())
            .field("waiting", &state.waiting.len())
            .field("running", &state.running)
            .field("side", &state.side)
            .field("read_waits", &state.read_waits)
            .finish_non_exhaustive()
    }
}

impl CollectionGate {
    /// A gate whose `main` root collects at [`CollectionPriority::Main`]; with none, every
    /// root does.
    pub(crate) fn new(main: Option<PathBuf>) -> Self {
        Self {
            pool: None,
            memory: Arc::new(crate::memory::MemoryBudget::new(
                rift_protocol::configuration::SERVER_MEMORY_DEFAULT,
            )),
            inner: Arc::new(GateInner {
                state: Mutex::new(GateState::default()),
                #[cfg(not(any(test, feature = "fixtures")))]
                changed: Notify::new(),
                main,
                urgent: watch::Sender::new(0),
                rebuilds: AtomicUsize::new(0),
            }),
        }
    }

    /// This gate with a side slot for the rebuilds requests wait on, when `workers` leave
    /// one free beside the running turn.
    pub(crate) fn beside_with(self, workers: usize) -> Self {
        self.state().workers = workers;
        self
    }

    pub(crate) fn with_memory(mut self, bytes: u64) -> Self {
        self.memory = Arc::new(crate::memory::MemoryBudget::new(bytes));
        self
    }

    pub(crate) fn with_pool(mut self, pool: Arc<crate::blocking::BuildPool>) -> Self {
        self.pool = Some(pool);
        self
    }

    pub(crate) fn pool(&self) -> Option<Arc<crate::blocking::BuildPool>> {
        self.pool.clone()
    }

    fn state(&self) -> MutexGuard<'_, GateState> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The priority `root` collects at with no request waiting on it.
    pub(crate) fn priority(&self, root: &Path) -> CollectionPriority {
        match &self.inner.main {
            Some(main) if main != root => CollectionPriority::Background,
            _ => CollectionPriority::Main,
        }
    }

    /// Records that a read or a sync waits on the next whole build of `root`, which
    /// [`Self::whole_build_priority`] then raises to [`CollectionPriority::Asked`].
    pub(crate) fn ask(&self, root: &Path) {
        self.state().asked.insert(root.to_path_buf());
    }

    /// Records a request that waits on the index of `root` until the answer drops. Every
    /// live build of `root` is raised to [`CollectionPriority::Asked`], and so is each one
    /// registered meanwhile.
    pub(crate) fn request_waiting(&self, root: &Path) -> RequestWaiting {
        *self.state().requests.entry(root.to_path_buf()).or_default() += 1;
        self.raise(root);
        RequestWaiting {
            gate: self.clone(),
            root: root.to_path_buf(),
        }
    }

    /// Raises every live build of `root` below [`CollectionPriority::Asked`] to it: a read
    /// that names a worktree whose build already runs in the background goes before the
    /// builds nobody asked for.
    fn raise(&self, root: &Path) {
        let mut raised = false;
        for entry in self.state().builds.values_mut() {
            if entry.root == root && entry.priority < CollectionPriority::Asked {
                entry.priority = CollectionPriority::Asked;
                raised = true;
            }
        }
        if raised {
            self.changed();
        }
    }

    /// The priorities of the live builds of `root`.
    #[cfg(test)]
    pub(crate) fn priorities(&self, root: &Path) -> Vec<CollectionPriority> {
        let state = self.state();
        let priorities = state
            .builds
            .iter()
            .filter(|(_, entry)| entry.root == root)
            .filter_map(|(build, _)| state.priority(*build))
            .collect();
        drop(state);
        priorities
    }

    /// The priority the next whole build of `root` registers at: asked once, when a read
    /// or a sync asked for it, and the root's own priority otherwise.
    pub(crate) fn whole_build_priority(&self, root: &Path) -> CollectionPriority {
        if self.state().asked.remove(root) {
            CollectionPriority::Asked
        } else {
            self.priority(root)
        }
    }

    /// The place of build `id` in the line for the collection lane, `1` for the next one:
    /// the builds of other roots that go before it in the order turns are granted, plus
    /// one. The build that holds the lane is not counted, as it is what the line waits on,
    /// and neither is one that goes between two of its batches. None once the sync or a
    /// whole build of its root held a turn, or when `id` ended.
    fn place(&self, id: u64) -> Option<u64> {
        let state = self.state();
        let root = &state.builds.get(&id)?.root;
        if state
            .builds
            .values()
            .any(|entry| entry.started && !entry.kind.is_rebuild() && entry.root == *root)
        {
            return None;
        }
        let rank = state.rank(id);
        let ahead = state
            .builds
            .iter()
            .filter(|(build, entry)| {
                entry.root != *root
                    && !state.between_batches(**build)
                    && Some(**build) != state.owner
                    && Some(**build) != state.running
                    && state.rank(**build) > rank
            })
            .count();
        Some(u64::try_from(ahead).unwrap_or(u64::MAX).saturating_add(1))
    }

    /// Registers one whole build of `root` at `priority`, or at
    /// [`CollectionPriority::Asked`] while a request waits on `root`. The build asks for a
    /// turn before each batch; dropping it gives up the lane.
    pub(crate) fn build(&self, root: &Path, priority: CollectionPriority) -> CollectionBuild {
        self.register(root, priority, BuildKind::Whole)
    }

    /// Registers one served sync of `root`, which a request waits on. It takes its place in
    /// the line for its first turn and does not keep the lane between its turns, but no
    /// other sync starts before it ends.
    pub(crate) fn sync(&self, root: &Path) -> CollectionBuild {
        self.register(root, CollectionPriority::Asked, BuildKind::Sync)
    }

    fn register(
        &self,
        root: &Path,
        priority: CollectionPriority,
        kind: BuildKind,
    ) -> CollectionBuild {
        let mut state = self.state();
        let priority = if state.requests.contains_key(root) {
            CollectionPriority::Asked
        } else {
            priority
        };
        let id = state.next_build;
        state.next_build = state.next_build.wrapping_add(1);
        // A new build is new activity of its root; its batches keep it.
        state.clock = state.clock.wrapping_add(1);
        let clock = state.clock;
        state.activity.insert(root.to_path_buf(), clock);
        state.builds.insert(
            id,
            BuildEntry {
                waiting_since: 0,
                root: root.to_path_buf(),
                priority,
                kind,
                started: false,
            },
        );
        drop(state);
        CollectionBuild {
            gate: self.clone(),
            id,
        }
    }

    /// One turn for a build of a single batch, at `priority` as [`Self::build`] reads it.
    /// The build ends with the turn.
    pub(crate) async fn turn(
        &self,
        root: &Path,
        priority: CollectionPriority,
        cancellation: &CancellationToken,
    ) -> Option<CollectionTurn> {
        self.single_turn(root, priority, BuildKind::Rebuild, cancellation)
            .await
    }

    /// As [`Self::turn`], for the rebuild of an edit, which no waiting read withholds. It
    /// builds no whole index: a rebuild that turns out to need one drops this turn and waits
    /// for the one [`Self::turn`] answers.
    pub(crate) async fn edit_turn(
        &self,
        root: &Path,
        priority: CollectionPriority,
        cancellation: &CancellationToken,
    ) -> Option<CollectionTurn> {
        self.single_turn(root, priority, BuildKind::Edit, cancellation)
            .await
    }

    /// As [`Self::turn`], for a rebuild that compares the whole worktree with its index and
    /// mostly finds a few files that moved. While a read waits it takes the turn of an edit,
    /// as [`Self::edit_turn`] describes it; [`CollectionTurn::is_edit`] tells which one it got.
    pub(crate) async fn comparison_turn(
        &self,
        root: &Path,
        priority: CollectionPriority,
        cancellation: &CancellationToken,
    ) -> Option<CollectionTurn> {
        self.single_turn(root, priority, BuildKind::Comparison, cancellation)
            .await
    }

    async fn single_turn(
        &self,
        root: &Path,
        priority: CollectionPriority,
        kind: BuildKind,
        cancellation: &CancellationToken,
    ) -> Option<CollectionTurn> {
        let build = self.register(root, priority, kind);
        let mut turn = build.turn(cancellation).await?;
        turn.build = Some(build);
        Some(turn)
    }

    /// What work that takes no turn gives way to now.
    fn occupant(&self) -> Option<Occupant> {
        let state = self.state();
        if state.running.is_some() || state.side.is_some() || !state.waiting.is_empty() {
            return Some(Occupant::Build);
        }
        state.reads_run().then_some(Occupant::Read)
    }

    /// Whether a read waits for a permit, runs, or ended less than [`CALM_TIME`] ago.
    pub(crate) fn reads_run(&self) -> bool {
        self.state().reads_run()
    }

    /// Waits until no read runs, see [`Self::reads_run`], for as long as `reads` allows.
    pub(crate) async fn reads_ended(&self, reads: &ReadsWait) {
        while !reads.is_spent() && self.reads_run() {
            reads.pause().await;
        }
    }

    /// A worker helping a build or read can take this job. Run other ready
    /// jobs for it, but never wait here for the worker's own turn to end.
    pub(crate) fn help_while_busy(&self, reads: &ReadsWait, ends: &dyn Fn() -> bool) {
        while !ends() {
            match self.occupant() {
                None => return,
                Some(Occupant::Read) if reads.is_spent() => return,
                // On several workers the next build starts between jobs.
                // Finish this one instead of yielding to more reads.
                Some(Occupant::Build)
                    if self.pool.as_ref().is_some_and(|pool| pool.between_jobs()) =>
                {
                    return;
                }
                Some(_) => {}
            }
            if !matches!(rayon::yield_now(), Some(rayon::Yield::Executed)) {
                return;
            }
        }
    }

    /// Wait before submitting work to the pool. Stop waiting for reads once
    /// their budget is spent. Answer false when cancellation fires.
    pub(crate) async fn give_way(
        &self,
        reads: &ReadsWait,
        cancellation: &CancellationToken,
    ) -> bool {
        loop {
            let notified = self.notifier().notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if cancellation.is_cancelled() {
                return false;
            }
            match self.occupant() {
                None => return true,
                Some(Occupant::Read) if reads.is_spent() => return true,
                Some(Occupant::Read) => {
                    tokio::select! {
                        biased;
                        () = cancellation.cancelled() => return false,
                        () = reads.pause() => {}
                    }
                }
                Some(Occupant::Build) => {
                    tokio::select! {
                        biased;
                        () = cancellation.cancelled() => return false,
                        () = &mut notified => {}
                    }
                }
            }
        }
    }

    /// Records one rebuild of an edited working tree until the answer drops: from the
    /// change that asks for it, while it waits for its turn, and until it ends.
    pub(crate) fn rebuilding(&self) -> UrgentWork {
        self.urgent_work(1)
    }

    /// Records one request that compares a working tree with its publication until the answer
    /// drops.
    pub(crate) fn comparing(&self) -> UrgentWork {
        self.urgent_work(0)
    }

    fn urgent_work(&self, rebuilds: usize) -> UrgentWork {
        self.inner.rebuilds.fetch_add(rebuilds, Ordering::SeqCst);
        self.inner.urgent.send_modify(|urgent| *urgent += 1);
        UrgentWork {
            gate: self.clone(),
            rebuilds,
        }
    }

    /// Whether a rebuild of an edited working tree runs or waits, in any root.
    pub(crate) fn rebuilds(&self) -> bool {
        self.inner.rebuilds.load(Ordering::SeqCst) > 0
    }

    /// Whether the background gives way now: a rebuild of an edited working tree runs or
    /// waits, or a request compares a tree with its publication, in any root.
    pub(crate) fn is_urgent(&self) -> bool {
        *self.inner.urgent.borrow() > 0
    }

    /// Waits until [`Self::is_urgent`] did not hold for [`CALM_TIME`].
    pub(crate) async fn calm(&self) {
        let mut urgent = self.inner.urgent.subscribe();
        // The gate holds the sender, so each wait ends only with the count.
        loop {
            let _ = urgent.wait_for(|urgent| *urgent == 0).await;
            let next = urgent.wait_for(|urgent| *urgent > 0);
            if tokio::time::timeout(CALM_TIME, next).await.is_err() {
                return;
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn waiting_for_calm(&self) -> bool {
        self.inner.urgent.receiver_count() > 0
    }

    /// Records one read lane run waiting for a permit until the guard drops.
    pub(crate) fn read_waiting(&self) -> ReadWaiting {
        let mut state = self.state();
        state.read_waits += 1;
        // The build another one waits behind can be passed over from here on.
        let wakes = state.read_waits == 1 && !state.waiting.is_empty();
        drop(state);
        if wakes {
            self.changed();
        }
        ReadWaiting {
            gate: self.clone(),
            admitted: false,
        }
    }

    /// Records one read lane run that answers a request until the answer drops. It holds up
    /// no build.
    pub(crate) fn reading(&self) -> Reading {
        self.state().reads += 1;
        Reading { gate: self.clone() }
    }

    #[cfg(test)]
    pub(crate) fn read_waits(&self) -> usize {
        self.state().read_waits
    }

    #[cfg_attr(
        any(test, feature = "fixtures"),
        expect(
            clippy::unused_self,
            reason = "under test every gate wakes on the one notifier a released hold wakes"
        )
    )]
    fn notifier(&self) -> &Notify {
        #[cfg(not(any(test, feature = "fixtures")))]
        let notifier = &self.inner.changed;
        #[cfg(any(test, feature = "fixtures"))]
        let notifier = &test_hold::CHANGED;
        notifier
    }

    fn changed(&self) {
        self.notifier().notify_waiters();
    }
}

/// One piece of work the background gives way to, counted until this drops.
#[must_use = "the work counts while this lives"]
pub(crate) struct UrgentWork {
    gate: CollectionGate,
    /// One for a rebuild, none for a comparison.
    rebuilds: usize,
}

impl Drop for UrgentWork {
    fn drop(&mut self) {
        let inner = &self.gate.inner;
        inner.rebuilds.fetch_sub(self.rebuilds, Ordering::SeqCst);
        inner.urgent.send_modify(|urgent| *urgent -= 1);
    }
}

/// One registered build. Dropping it ends the build and frees the lane for the next one.
pub(crate) struct CollectionBuild {
    gate: CollectionGate,
    id: u64,
}

impl std::fmt::Debug for CollectionBuild {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CollectionBuild")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl CollectionBuild {
    /// This build's place in the line for the collection lane, `1` for the next one; none
    /// once a build of its root held a turn. The build counts in the line from its
    /// registration, before it asks for a turn.
    pub(crate) fn place(&self) -> Option<u64> {
        self.gate.place(self.id)
    }

    /// Records until the answer drops that this build waits for the whole index another
    /// worktree derives, whose build then goes at this one's priority at least.
    pub(crate) fn awaits_whole(&self) -> AwaitsWhole {
        self.gate.state().awaiting.insert(self.id);
        self.gate.changed();
        AwaitsWhole {
            gate: self.gate.clone(),
            id: self.id,
        }
    }

    /// Records that this build derives the whole index the other worktrees wait for.
    pub(crate) fn derives_whole(&self) {
        self.gate.state().deriving = Some(self.id);
        self.gate.changed();
    }

    /// Waits for this build's next turn, or answers none once `cancellation` fires. The
    /// wait does not borrow the build; a build dropped meanwhile leaves the line.
    pub(crate) fn turn(
        &self,
        cancellation: &CancellationToken,
    ) -> impl Future<Output = Option<CollectionTurn>> + Send + 'static {
        let gate = self.gate.clone();
        let id = self.id;
        let cancellation = cancellation.clone();
        async move {
            let _waiting = Waiting::enter(&gate, id);
            loop {
                let notified = gate.notifier().notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                {
                    let mut state = gate.state();
                    let beside = state.next_beside() == Some(id);
                    if beside || state.next() == Some(id) {
                        state.grant(id, beside);
                        let is_edit = state.is_edit(id);
                        let is_awaited = !state.waiting.is_empty();
                        drop(state);
                        if is_awaited {
                            // What runs decides which place another build may take.
                            gate.changed();
                        }
                        return Some(CollectionTurn {
                            gate: gate.clone(),
                            beside,
                            is_edit,
                            build: None,
                        });
                    }
                }
                tokio::select! {
                    biased;
                    () = cancellation.cancelled() => return None,
                    () = &mut notified => {}
                }
            }
        }
    }
}

impl Drop for CollectionBuild {
    fn drop(&mut self) {
        let mut state = self.gate.state();
        state.builds.remove(&self.id);
        state.waiting.remove(&self.id);
        if state.owner == Some(self.id) {
            state.owner = None;
        }
        if state.deriving == Some(self.id) {
            state.deriving = None;
        }
        if state
            .syncing
            .as_ref()
            .is_some_and(|sync| sync.id == self.id)
        {
            state.syncing = None;
        }
        drop(state);
        self.gate.changed();
    }
}

/// One whole build waiting for the index another worktree derives.
pub(crate) struct AwaitsWhole {
    gate: CollectionGate,
    id: u64,
}

impl Drop for AwaitsWhole {
    fn drop(&mut self) {
        self.gate.state().awaiting.remove(&self.id);
        self.gate.changed();
    }
}

/// One request waiting on the index of a root.
pub(crate) struct RequestWaiting {
    gate: CollectionGate,
    root: PathBuf,
}

impl Drop for RequestWaiting {
    fn drop(&mut self) {
        let mut state = self.gate.state();
        if let Some(count) = state.requests.get_mut(&self.root) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                state.requests.remove(&self.root);
            }
        }
    }
}

/// A build's place among the waiting builds while its turn future lives.
struct Waiting<'gate> {
    gate: &'gate CollectionGate,
    id: u64,
}

impl<'gate> Waiting<'gate> {
    fn enter(gate: &'gate CollectionGate, id: u64) -> Self {
        let mut state = gate.state();
        // A build that already ended does not queue again.
        let admitted = state.admitted;
        if let Some(entry) = state.builds.get_mut(&id) {
            entry.waiting_since = admitted;
            state.waiting.insert(id);
        }
        drop(state);
        Self { gate, id }
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let removed = self.gate.state().waiting.remove(&self.id);
        if removed {
            // A build that leaves the line can be what kept the best one waiting.
            self.gate.changed();
        }
    }
}

/// One granted turn: the batch it covers runs while it lives.
#[must_use = "a turn covers the batch that runs while it lives"]
pub(crate) struct CollectionTurn {
    gate: CollectionGate,
    /// Whether the turn is the side slot's.
    beside: bool,
    is_edit: bool,
    /// The build a single-batch turn ended with; it drops after the turn.
    build: Option<CollectionBuild>,
}

impl std::fmt::Debug for CollectionTurn {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CollectionTurn")
            .field("beside", &self.beside)
            .field("build", &self.build)
            .finish_non_exhaustive()
    }
}

impl CollectionTurn {
    /// Whether the turn is an edit's, on which no whole index is built.
    pub(crate) const fn is_edit(&self) -> bool {
        self.is_edit
    }
}

impl Drop for CollectionTurn {
    fn drop(&mut self) {
        let mut state = self.gate.state();
        if self.beside {
            state.side = None;
        } else {
            state.running = None;
        }
        drop(state);
        self.gate.changed();
    }
}

/// One read lane run waiting for a permit.
pub(crate) struct ReadWaiting {
    gate: CollectionGate,
    admitted: bool,
}

impl ReadWaiting {
    pub(crate) fn admitted(mut self) {
        self.admitted = true;
    }
}

impl Drop for ReadWaiting {
    fn drop(&mut self) {
        let mut state = self.gate.state();
        state.read_waits = state.read_waits.saturating_sub(1);
        state.read_ended = Some(Instant::now());
        if self.admitted {
            state.admitted = state.admitted.wrapping_add(1);
        }
        let wakes = state.read_waits == 0 || (self.admitted && !state.waiting.is_empty());
        drop(state);
        if wakes {
            self.gate.changed();
        }
    }
}

/// One read lane run that answers a request.
pub(crate) struct Reading {
    gate: CollectionGate,
}

impl Drop for Reading {
    fn drop(&mut self) {
        let mut state = self.gate.state();
        state.reads = state.reads.saturating_sub(1);
        state.read_ended = Some(Instant::now());
    }
}

/// A test's hold on the collection turns of one root, across every gate of the process:
/// a one-shot sync builds its own lanes, so a test reaches its gate only through here.
#[cfg(any(test, feature = "fixtures"))]
pub mod test_hold {
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex, PoisonError};

    use tokio::sync::Notify;

    /// Roots whose builds a test holds before their first turn, and roots it holds once
    /// a build took its first turn.
    static HELD: LazyLock<Mutex<Held>> = LazyLock::new(Mutex::default);

    #[derive(Default)]
    struct Held {
        always: BTreeMap<PathBuf, usize>,
        after_first_turn: BTreeMap<PathBuf, usize>,
        /// Roots whose started build waited on an `after_first_turn` hold.
        blocked: BTreeSet<PathBuf>,
    }

    impl Held {
        const fn map(&mut self, after_first_turn: bool) -> &mut BTreeMap<PathBuf, usize> {
            if after_first_turn {
                &mut self.after_first_turn
            } else {
                &mut self.always
            }
        }
    }

    /// Every gate's wake under test: a released hold can grant a turn on any of them.
    pub(super) static CHANGED: Notify = Notify::const_new();

    /// Holds the turns of every build of `root` and of roots below it until the answer
    /// drops. A held build that would take the next turn keeps every other build of its
    /// gate waiting, as a batch that runs long would, except the rebuilds of the side slot.
    #[must_use]
    pub fn hold(root: &Path) -> GateHold {
        take(root, false)
    }

    /// Like [`hold`], once a build of `root` took its first turn: that build keeps the
    /// lane and waits for its next turn, so every other build waits behind it.
    #[must_use]
    pub fn hold_after_first_turn(root: &Path) -> GateHold {
        take(root, true)
    }

    fn take(root: &Path, after_first_turn: bool) -> GateHold {
        *HELD
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .map(after_first_turn)
            .entry(root.to_path_buf())
            .or_default() += 1;
        GateHold(root.to_path_buf(), after_first_turn)
    }

    /// Whether a test holds `root` or a root above it, for a build that `started` or not.
    pub(super) fn holds(root: &Path, started: bool) -> bool {
        let mut held = HELD.lock().unwrap_or_else(PoisonError::into_inner);
        if held.always.keys().any(|held| root.starts_with(held)) {
            return true;
        }
        if started
            && held
                .after_first_turn
                .keys()
                .any(|held| root.starts_with(held))
        {
            held.blocked.insert(root.to_path_buf());
            return true;
        }
        false
    }

    /// Whether a started build of `root` waits on a hold taken after its first turn: it
    /// keeps the lane.
    pub fn blocked(root: &Path) -> bool {
        HELD.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .blocked
            .contains(root)
    }

    /// One hold; dropping it resumes the held builds.
    pub struct GateHold(PathBuf, bool);

    impl Drop for GateHold {
        fn drop(&mut self) {
            let mut held = HELD.lock().unwrap_or_else(PoisonError::into_inner);
            let map = held.map(self.1);
            if let Some(count) = map.get_mut(&self.0) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    map.remove(&self.0);
                    held.blocked.retain(|root| !root.starts_with(&self.0));
                }
            }
            drop(held);
            CHANGED.notify_waiters();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::future::Future;
    use std::path::Path;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::task::Poll;
    use std::time::Duration;

    use tokio_util::sync::CancellationToken;

    use super::{CALM_TIME, CollectionGate, CollectionPriority, CollectionTurn, ReadsWait};
    use crate::blocking::WorkerLanes;

    type TestResult<T = ()> = Result<T, Box<dyn Error>>;

    /// Failure bound on one step; never a way to order two events.
    const STEP_MAX: Duration = Duration::from_secs(10);

    /// Whether `turn` is still waiting after one poll.
    async fn pending(turn: &mut Pin<&mut impl Future<Output = Option<CollectionTurn>>>) -> bool {
        std::future::poll_fn(|context| Poll::Ready(turn.as_mut().poll(context).is_pending())).await
    }

    async fn granted(
        turn: Pin<&mut impl Future<Output = Option<CollectionTurn>>>,
    ) -> TestResult<CollectionTurn> {
        Ok(tokio::time::timeout(STEP_MAX, turn)
            .await?
            .ok_or("the turn is granted")?)
    }

    /// The background goes on a while after the last urgent work, not between two pieces.
    #[tokio::test(start_paused = true)]
    async fn the_gate_is_calm_a_while_after_the_last_urgent_work() -> TestResult {
        let gate = CollectionGate::new(None);
        let edit = gate.rebuilding();
        let calm = tokio::spawn({
            let gate = gate.clone();
            async move {
                gate.calm().await;
                tokio::time::Instant::now()
            }
        });
        tokio::time::sleep(CALM_TIME).await;
        drop(edit);
        tokio::time::sleep(CALM_TIME / 2).await;
        let comparison = gate.comparing();
        assert!(gate.is_urgent());
        tokio::time::sleep(CALM_TIME).await;
        let ended = tokio::time::Instant::now();
        drop(comparison);
        assert!(calm.await? >= ended + CALM_TIME);
        Ok(())
    }

    /// Work beside a read goes on a while after it, not between two steps of one request.
    #[tokio::test]
    async fn the_background_goes_on_a_while_after_a_read() -> TestResult {
        let gate = CollectionGate::new(None);
        let read = gate.reading();
        let waiting = tokio::spawn({
            let gate = gate.clone();
            async move {
                let reads = ReadsWait::new(STEP_MAX);
                gate.give_way(&reads, &CancellationToken::new()).await
            }
        });
        tokio::time::sleep(CALM_TIME).await;
        assert!(!waiting.is_finished(), "the read still runs");
        let ended = std::time::Instant::now();
        drop(read);
        assert!(tokio::time::timeout(STEP_MAX, waiting).await??);
        assert!(ended.elapsed() >= CALM_TIME);
        Ok(())
    }

    /// One read that never ends stands for reads without a gap. The work waits for it once.
    #[tokio::test]
    async fn the_background_goes_on_beside_reads_without_an_end() -> TestResult {
        let gate = CollectionGate::new(None);
        let _read = gate.reading();
        let reads = ReadsWait::new(CALM_TIME);
        let cancellation = CancellationToken::new();
        let gave_way = gate.give_way(&reads, &cancellation);
        assert!(tokio::time::timeout(STEP_MAX, gave_way).await?);
        assert!(reads.is_spent());
        gate.help_while_busy(&reads, &|| false);
        assert!(gate.reads_run(), "the read still runs");
        Ok(())
    }

    /// A build can take a fold queued before it got its turn.
    #[tokio::test]
    async fn a_fold_taken_by_a_build_leaves_the_worker_free() -> TestResult {
        let lanes = WorkerLanes::isolated(1);
        let gate = lanes.gate.clone();
        let root = Path::new("/work/example-project");
        let cancellation = CancellationToken::new();
        let (start, ready) = std::sync::mpsc::channel::<()>();
        let (done, finished) = tokio::sync::oneshot::channel();
        let pool = &lanes.collection.rayon_pool;
        pool.spawn(move || {
            if ready.recv().is_ok() {
                let _ = done.send(rayon::yield_now());
            }
        });
        let folding = gate.clone();
        pool.spawn(move || folding.help_while_busy(&ReadsWait::new(STEP_MAX), &|| false));
        let turn = gate
            .turn(root, gate.priority(root), &cancellation)
            .await
            .ok_or("build turn")?;
        start.send(())?;
        let result = tokio::time::timeout(STEP_MAX, finished).await;
        drop(turn);
        assert_eq!(
            result.map_err(|_| "the fold waited for its own worker's turn")??,
            Some(rayon::Yield::Executed)
        );
        Ok(())
    }

    /// The end of the server stops work that waits for a read, long before the bound.
    #[tokio::test]
    async fn a_stop_ends_the_wait_for_a_read() -> TestResult {
        let gate = CollectionGate::new(None);
        let _read = gate.reading();
        let reads = ReadsWait::new(2 * STEP_MAX);
        let cancellation = CancellationToken::new();
        let gave_way = gate.give_way(&reads, &cancellation);
        let stop = async {
            tokio::time::sleep(CALM_TIME).await;
            cancellation.cancel();
        };
        let both = async { tokio::join!(gave_way, stop) };
        let (went_on, ()) = tokio::time::timeout(STEP_MAX, both).await?;
        assert!(!went_on);
        assert!(!reads.is_spent());
        Ok(())
    }

    #[tokio::test]
    async fn a_stream_of_reads_defers_each_batch_by_at_most_one_read_per_worker() -> TestResult {
        let lanes = WorkerLanes::isolated(2);
        let gate = &lanes.gate;
        let _backlog = gate.read_waiting();
        let build = gate.build(Path::new("/work/example-project"), CollectionPriority::Main);
        let cancellation = CancellationToken::new();
        for _ in 0..2 {
            let turn = build.turn(&cancellation);
            tokio::pin!(turn);
            for _ in 0..2 {
                assert!(pending(&mut turn).await);
                tokio::time::timeout(STEP_MAX, lanes.read.run("read", || Ok(()))).await??;
            }
            drop(granted(turn).await?);
        }
        Ok(())
    }

    /// While a read waits for a read permit a build nobody asked for gets no turn; once the
    /// read is admitted the waiting build takes its turn.
    #[tokio::test]
    async fn a_waiting_read_withholds_the_next_turn() -> TestResult {
        let lanes = WorkerLanes::isolated(1);
        let gate = lanes.gate.clone();
        let held = Arc::clone(&lanes.read.operations).acquire_owned().await?;
        let read = tokio::spawn({
            let read = lanes.read.clone();
            async move { read.run("current workspace read", || Ok(())).await }
        });
        tokio::time::timeout(STEP_MAX, async {
            while gate.read_waits() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        let cancellation = CancellationToken::new();
        let build = gate.build(Path::new("/work/example-project"), CollectionPriority::Main);
        let turn = build.turn(&cancellation);
        tokio::pin!(turn);
        assert!(
            pending(&mut turn).await,
            "a waiting read withholds the turn"
        );
        drop(held);
        tokio::time::timeout(STEP_MAX, read).await???;
        let _turn = granted(turn).await?;
        Ok(())
    }

    type QueuedReads = Vec<tokio::task::JoinHandle<Result<(), rift_error::RiftError>>>;

    /// Takes every read permit of `lanes` and queues `reads` reads behind them. Answers once
    /// each of them waits.
    async fn queued_reads(
        lanes: &WorkerLanes,
        reads: usize,
    ) -> TestResult<(tokio::sync::OwnedSemaphorePermit, QueuedReads)> {
        let operations = Arc::clone(&lanes.read.operations);
        let permits = u32::try_from(operations.available_permits())?;
        let held = operations.acquire_many_owned(permits).await?;
        let queued = (0..reads)
            .map(|_| {
                let read = lanes.read.clone();
                tokio::spawn(async move { read.run("current workspace read", || Ok(())).await })
            })
            .collect();
        tokio::time::timeout(STEP_MAX, async {
            while lanes.gate.read_waits() < reads {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        Ok((held, queued))
    }

    async fn admitted(reads: QueuedReads) -> TestResult {
        for read in reads {
            tokio::time::timeout(STEP_MAX, read).await???;
        }
        Ok(())
    }

    /// Reads that hold every permit, with more reads queued behind them, withhold no edit of
    /// another worktree, whether a request waits on that edit or not. A whole build and a
    /// rebuild that may read the whole worktree wait until the reads are admitted when nobody
    /// asked for them.
    #[tokio::test]
    async fn waiting_reads_withhold_whole_builds_and_no_edit() -> TestResult {
        let lanes = WorkerLanes::isolated(4);
        let gate = lanes.gate.clone();
        let cancellation = CancellationToken::new();
        let (held, reads) = queued_reads(&lanes, 3).await?;
        let whole = gate.build(Path::new("/work/agent-a"), CollectionPriority::Background);
        let batch = whole.turn(&cancellation);
        let rebuild = gate.turn(
            Path::new("/work/agent-b"),
            CollectionPriority::Background,
            &cancellation,
        );
        tokio::pin!(batch, rebuild);
        assert!(pending(&mut batch).await, "the whole build waits");
        assert!(pending(&mut rebuild).await, "the whole rebuild waits");

        for priority in [CollectionPriority::Asked, CollectionPriority::Background] {
            let edit = gate.edit_turn(Path::new("/work/example-project"), priority, &cancellation);
            drop(granted(std::pin::pin!(edit)).await?);
        }
        assert_eq!(gate.read_waits(), 3, "the reads still wait");
        assert!(pending(&mut batch).await, "the whole build waits");
        assert!(pending(&mut rebuild).await, "the whole rebuild waits");

        drop(held);
        admitted(reads).await?;
        drop(granted(rebuild).await?);
        let _batch = granted(batch).await?;
        Ok(())
    }

    /// While reads queue, a build runs once a request waits on its worktree, and it keeps the
    /// lane between its batches although that request ended. One such build runs at a time;
    /// an edit runs beside it.
    #[tokio::test]
    async fn waiting_reads_withhold_no_build_a_request_waits_on() -> TestResult {
        let lanes = WorkerLanes::isolated(4);
        let gate = lanes.gate.clone();
        let cancellation = CancellationToken::new();
        let (held, reads) = queued_reads(&lanes, 3).await?;
        let root = Path::new("/work/agent-a");
        let whole = gate.build(root, CollectionPriority::Background);
        let batch = whole.turn(&cancellation);
        tokio::pin!(batch);
        assert!(pending(&mut batch).await, "nobody asked for the build");
        let request = gate.request_waiting(root);
        let batch = granted(batch).await?;
        drop(request);

        let rebuild = gate.turn(
            Path::new("/work/agent-b"),
            CollectionPriority::Asked,
            &cancellation,
        );
        tokio::pin!(rebuild);
        assert!(pending(&mut rebuild).await, "one asked build at a time");
        let edit = gate.edit_turn(
            Path::new("/work/example-project"),
            CollectionPriority::Asked,
            &cancellation,
        );
        drop(granted(std::pin::pin!(edit)).await?);

        drop(batch);
        let rebuild = granted(rebuild).await?;
        let batch = whole.turn(&cancellation);
        tokio::pin!(batch);
        assert!(pending(&mut batch).await, "one asked build at a time");
        drop(rebuild);
        drop(granted(batch).await?);
        assert_eq!(gate.read_waits(), 3, "the reads still wait");
        drop(held);
        admitted(reads).await
    }

    /// A rebuild a request waits on does not wait for the long batch of a build nobody asked
    /// for: it runs beside it while reads queue.
    #[tokio::test]
    async fn an_asked_rebuild_runs_beside_an_unasked_batch_while_reads_wait() -> TestResult {
        let lanes = WorkerLanes::isolated(4);
        let gate = lanes.gate.clone();
        let cancellation = CancellationToken::new();
        let whole = gate.build(Path::new("/work/agent-a"), CollectionPriority::Background);
        let _batch = granted(std::pin::pin!(whole.turn(&cancellation))).await?;
        let (held, reads) = queued_reads(&lanes, 1).await?;
        let rebuild = gate.turn(
            Path::new("/work/agent-b"),
            CollectionPriority::Asked,
            &cancellation,
        );
        drop(granted(std::pin::pin!(rebuild)).await?);
        assert_eq!(gate.read_waits(), 1, "the read still waits");
        drop(held);
        admitted(reads).await
    }

    /// A worktree edited without a pause holds up no read of another one: the queued reads are
    /// admitted while one edit runs and the next one waits. Beside waiting reads one edit runs
    /// at a time.
    #[tokio::test]
    async fn nonstop_edits_hold_up_no_read() -> TestResult {
        let lanes = WorkerLanes::isolated(2);
        let gate = lanes.gate.clone();
        let cancellation = CancellationToken::new();
        let edit =
            |priority| gate.edit_turn(Path::new("/work/example-project"), priority, &cancellation);
        let mut running = granted(std::pin::pin!(edit(CollectionPriority::Background))).await?;
        for _ in 0..3 {
            let (held, reads) = queued_reads(&lanes, 2).await?;
            {
                let beside = edit(CollectionPriority::Asked);
                tokio::pin!(beside);
                assert!(pending(&mut beside).await, "one edit runs beside the reads");
                drop(held);
                admitted(reads).await?;
            }
            drop(running);
            running = granted(std::pin::pin!(edit(CollectionPriority::Background))).await?;
        }
        Ok(())
    }

    /// An edit that waits behind a whole build takes the free turn once a read waits: the
    /// first waiting read wakes it.
    #[tokio::test]
    async fn the_first_waiting_read_wakes_an_edit_behind_a_whole_build() -> TestResult {
        let main = Path::new("/work/example-project");
        let gate = CollectionGate::new(Some(main.into()));
        let cancellation = CancellationToken::new();
        let busy = gate
            .turn(main, CollectionPriority::Main, &cancellation)
            .await
            .ok_or("an idle gate grants a turn")?;
        let whole = gate.build(main, CollectionPriority::Main);
        let batch = whole.turn(&cancellation);
        let edit = gate.edit_turn(
            Path::new("/work/agent-a"),
            CollectionPriority::Background,
            &cancellation,
        );
        tokio::pin!(batch, edit);
        assert!(pending(&mut batch).await, "one turn at a time");
        assert!(pending(&mut edit).await, "one turn at a time");
        drop(busy);
        assert!(pending(&mut edit).await, "the whole build goes first");
        let _read = gate.read_waiting();
        assert!(pending(&mut batch).await, "the read withholds the batch");
        let _edit = granted(edit).await?;
        Ok(())
    }

    /// Edits take their turns in the order they asked, so two worktrees edited without a
    /// pause hold up the edit of a third one by one rebuild each.
    #[tokio::test]
    async fn edits_take_their_turns_in_the_order_they_asked() -> TestResult {
        let gate = CollectionGate::new(None).beside_with(1);
        let cancellation = CancellationToken::new();
        let edit = |root: &'static str| {
            gate.edit_turn(Path::new(root), CollectionPriority::Asked, &cancellation)
        };
        let running = granted(std::pin::pin!(edit("/work/agent-a"))).await?;
        let first = edit("/work/example-project");
        let second = edit("/work/agent-b");
        tokio::pin!(first, second);
        assert!(pending(&mut first).await, "one turn at a time");
        assert!(pending(&mut second).await, "one turn at a time");
        drop(running);
        assert!(pending(&mut second).await, "the first one goes first");
        drop(granted(first).await?);
        let _second = granted(second).await?;
        Ok(())
    }

    /// Worktrees edited without a pause hold up a whole rebuild of another one by one edit: the
    /// next edit goes first, and the rebuild before the edit after it. One worker leaves them
    /// one place, and so does the batch of a whole build beside two workers.
    #[tokio::test]
    async fn nonstop_edits_hold_up_a_whole_rebuild_by_one() -> TestResult {
        let cancellation = CancellationToken::new();
        for workers in [1, 2] {
            let gate = CollectionGate::new(None).beside_with(workers);
            let whole = gate.build(Path::new("/work/codex-1"), CollectionPriority::Asked);
            let batch = if workers == 2 {
                Some(granted(std::pin::pin!(whole.turn(&cancellation))).await?)
            } else {
                None
            };
            let edit = |root: &'static str| {
                gate.edit_turn(Path::new(root), CollectionPriority::Asked, &cancellation)
            };
            let running = granted(std::pin::pin!(edit("/work/agent-a"))).await?;
            let rebuild = gate.turn(
                Path::new("/work/example-project"),
                CollectionPriority::Asked,
                &cancellation,
            );
            let next = edit("/work/agent-b");
            let last = edit("/work/agent-a");
            tokio::pin!(rebuild, next, last);
            assert!(pending(&mut rebuild).await, "one edit runs");
            assert!(pending(&mut next).await, "one edit runs");
            drop(running);
            assert!(pending(&mut rebuild).await, "one edit goes first");
            let running = granted(next).await?;
            assert!(pending(&mut last).await, "one edit runs");
            drop(running);
            assert!(pending(&mut last).await, "the rebuild is due");
            drop(granted(rebuild).await?);
            let _last = granted(last).await?;
            drop(batch);
        }
        Ok(())
    }

    /// With the default workers an edit takes a free place at once, whether a request waits on
    /// it or not, while the whole rebuild of another worktree runs in either one.
    #[tokio::test]
    async fn an_edit_waits_for_no_whole_rebuild_while_a_place_is_free() -> TestResult {
        let workers = rift_protocol::configuration::ServerConfiguration::default()
            .limits
            .cpu;
        let gate = CollectionGate::new(None).beside_with(usize::try_from(workers)?);
        let cancellation = CancellationToken::new();
        let edited = Path::new("/work/example-project");
        let priorities = [CollectionPriority::Asked, CollectionPriority::Background];
        for rebuilt in priorities {
            let rebuild = gate.turn(Path::new("/work/agent-a"), rebuilt, &cancellation);
            let _rebuild = granted(std::pin::pin!(rebuild)).await?;
            for priority in priorities {
                let edit = gate.edit_turn(edited, priority, &cancellation);
                drop(granted(std::pin::pin!(edit)).await?);
            }
        }

        let whole = gate.build(Path::new("/work/codex-1"), CollectionPriority::Asked);
        let batch = granted(std::pin::pin!(whole.turn(&cancellation))).await?;
        let rebuild = gate.turn(
            Path::new("/work/agent-a"),
            CollectionPriority::Asked,
            &cancellation,
        );
        let _rebuild = granted(std::pin::pin!(rebuild)).await?;
        let edit = gate.edit_turn(edited, CollectionPriority::Asked, &cancellation);
        tokio::pin!(edit);
        assert!(pending(&mut edit).await, "both places are taken");
        drop(batch);
        let _edit = granted(edit).await?;
        Ok(())
    }

    /// The edits of two worktrees run at once while nothing else waits, whether a request
    /// waits on them or not. A whole build that waits gets the turn before a third edit.
    #[tokio::test]
    async fn two_edits_run_at_once_while_only_edits_wait() -> TestResult {
        let cancellation = CancellationToken::new();
        for priority in [CollectionPriority::Asked, CollectionPriority::Background] {
            let gate = CollectionGate::new(None).beside_with(2);
            let edit =
                |root: &'static str| gate.edit_turn(Path::new(root), priority, &cancellation);
            let first = granted(std::pin::pin!(edit("/work/agent-a"))).await?;
            let second = granted(std::pin::pin!(edit("/work/agent-b"))).await?;
            let third = edit("/work/example-project");
            tokio::pin!(third);
            assert!(pending(&mut third).await, "both places are taken");

            let whole = gate.build(Path::new("/work/codex-1"), priority);
            let batch = whole.turn(&cancellation);
            tokio::pin!(batch);
            assert!(pending(&mut batch).await, "both places are taken");
            drop(second);
            assert!(
                pending(&mut third).await,
                "a whole build waits for the turn"
            );
            let _batch = granted(batch).await?;
            drop(first);
            let _third = granted(third).await?;
        }
        Ok(())
    }

    /// A rebuild that compares the whole worktree takes the turn of an edit while a read
    /// waits, and one that may build a whole index otherwise.
    #[tokio::test]
    async fn a_comparison_goes_as_an_edit_beside_waiting_reads() -> TestResult {
        let lanes = WorkerLanes::isolated(2);
        let gate = lanes.gate.clone();
        let cancellation = CancellationToken::new();
        let comparison = || {
            gate.comparison_turn(
                Path::new("/work/example-project"),
                CollectionPriority::Background,
                &cancellation,
            )
        };
        let quiet = granted(std::pin::pin!(comparison())).await?;
        assert!(!quiet.is_edit(), "no read waits");
        drop(quiet);

        let (held, reads) = queued_reads(&lanes, 1).await?;
        let beside = granted(std::pin::pin!(comparison())).await?;
        assert!(beside.is_edit(), "a read waits");
        {
            let edit = gate.edit_turn(
                Path::new("/work/agent-a"),
                CollectionPriority::Asked,
                &cancellation,
            );
            tokio::pin!(edit);
            assert!(pending(&mut edit).await, "one edit runs beside the reads");
        }
        drop(held);
        admitted(reads).await?;
        assert!(beside.is_edit(), "the turn stays what it was granted as");
        Ok(())
    }

    /// A raised build goes before a main build that waits.
    #[tokio::test]
    async fn raise_moves_a_background_build_ahead() -> TestResult {
        let gate = CollectionGate::new(Some("/work/example-project".into()));
        let cancellation = CancellationToken::new();
        let busy = gate
            .turn(
                Path::new("/work/busy"),
                CollectionPriority::Main,
                &cancellation,
            )
            .await
            .ok_or("an idle gate grants a turn")?;
        let background = gate.build(Path::new("/work/agent-a"), CollectionPriority::Background);
        let main = gate.build(Path::new("/work/example-project"), CollectionPriority::Main);
        let background_turn = background.turn(&cancellation);
        let main_turn = main.turn(&cancellation);
        tokio::pin!(background_turn, main_turn);
        assert!(pending(&mut background_turn).await);
        assert!(pending(&mut main_turn).await);
        gate.raise(Path::new("/work/agent-a"));
        assert_eq!(
            gate.priorities(Path::new("/work/agent-a")),
            [CollectionPriority::Asked]
        );
        drop(busy);
        let first = granted(background_turn).await?;
        assert!(pending(&mut main_turn).await, "one turn at a time");
        drop(first);
        Ok(())
    }

    /// With the lane busy, waiting builds take turns asked first, then main, then
    /// background.
    #[tokio::test]
    async fn asked_goes_before_main_before_background() -> TestResult {
        let gate = CollectionGate::new(Some("/work/example-project".into()));
        let cancellation = CancellationToken::new();
        let busy = gate
            .turn(
                Path::new("/work/busy"),
                CollectionPriority::Main,
                &cancellation,
            )
            .await
            .ok_or("an idle gate grants a turn")?;
        let background = gate.build(Path::new("/work/agent-a"), CollectionPriority::Background);
        let main = gate.build(
            Path::new("/work/example-project"),
            gate.priority(Path::new("/work/example-project")),
        );
        let asked = gate.build(Path::new("/work/codex-1"), CollectionPriority::Asked);
        assert_eq!(
            gate.priority(Path::new("/work/agent-a")),
            CollectionPriority::Background
        );
        let background_turn = background.turn(&cancellation);
        let main_turn = main.turn(&cancellation);
        let asked_turn = asked.turn(&cancellation);
        tokio::pin!(background_turn, main_turn, asked_turn);
        for turn in [
            pending(&mut background_turn).await,
            pending(&mut main_turn).await,
            pending(&mut asked_turn).await,
        ] {
            assert!(turn, "a busy lane grants no turn");
        }
        drop(busy);
        let first = granted(asked_turn).await?;
        assert!(pending(&mut main_turn).await, "one turn at a time");
        drop(first);
        drop(asked);
        let second = granted(main_turn).await?;
        assert!(
            pending(&mut background_turn).await,
            "background waits for main"
        );
        drop(second);
        drop(main);
        let _third = granted(background_turn).await?;
        Ok(())
    }

    /// Within one priority the root seen last goes first.
    #[tokio::test]
    async fn newest_activity_goes_first_within_a_priority() -> TestResult {
        let gate = CollectionGate::new(Some("/work/example-project".into()));
        let cancellation = CancellationToken::new();
        let busy = gate
            .turn(
                Path::new("/work/example-project"),
                CollectionPriority::Main,
                &cancellation,
            )
            .await
            .ok_or("an idle gate grants a turn")?;
        let older = gate.build(Path::new("/work/agent-a"), CollectionPriority::Background);
        let newer = gate.build(Path::new("/work/codex-1"), CollectionPriority::Background);
        let older_turn = older.turn(&cancellation);
        let newer_turn = newer.turn(&cancellation);
        tokio::pin!(older_turn, newer_turn);
        assert!(pending(&mut older_turn).await);
        assert!(pending(&mut newer_turn).await);
        drop(busy);
        let first = granted(newer_turn).await?;
        drop(first);
        assert!(
            pending(&mut older_turn).await,
            "the newer build keeps the lane between its batches"
        );
        drop(newer);
        let _second = granted(older_turn).await?;
        Ok(())
    }

    /// A new build of a root seen before is new activity: it goes before a build of a
    /// root first seen later but registered earlier.
    #[tokio::test]
    async fn a_new_build_of_a_seen_root_is_newest_activity() -> TestResult {
        let gate = CollectionGate::new(Some("/work/example-project".into()));
        let cancellation = CancellationToken::new();
        let older = Path::new("/work/agent-a");
        let newer = Path::new("/work/codex-1");
        for root in [older, newer] {
            drop(
                gate.turn(root, CollectionPriority::Background, &cancellation)
                    .await
                    .ok_or("an idle gate grants a turn")?,
            );
        }
        let busy = gate
            .turn(
                Path::new("/work/example-project"),
                CollectionPriority::Main,
                &cancellation,
            )
            .await
            .ok_or("an idle gate grants a turn")?;
        let second = gate.build(newer, CollectionPriority::Background);
        let first = gate.build(older, CollectionPriority::Background);
        let second_turn = second.turn(&cancellation);
        let first_turn = first.turn(&cancellation);
        tokio::pin!(second_turn, first_turn);
        assert!(pending(&mut second_turn).await);
        assert!(pending(&mut first_turn).await);
        drop(busy);
        let _turn = granted(first_turn).await?;
        assert!(
            pending(&mut second_turn).await,
            "the root built last goes first"
        );
        Ok(())
    }

    /// A held root's build waits for its next turn and keeps the lane; dropping the hold
    /// resumes it.
    #[tokio::test]
    async fn a_released_hold_resumes_the_paused_build() -> TestResult {
        let gate = CollectionGate::new(None);
        let cancellation = CancellationToken::new();
        let root = Path::new("/work/example-project");
        let build = gate.build(root, gate.priority(root));
        drop(granted(std::pin::pin!(build.turn(&cancellation))).await?);
        let hold = super::test_hold::hold(root);
        let next = build.turn(&cancellation);
        tokio::pin!(next);
        assert!(pending(&mut next).await, "a held build pauses");
        let other = gate.build(Path::new("/work/agent-a"), CollectionPriority::Main);
        let other_turn = other.turn(&cancellation);
        tokio::pin!(other_turn);
        assert!(
            pending(&mut other_turn).await,
            "the paused build keeps the lane"
        );
        drop(hold);
        let _resumed = granted(next).await?;
        Ok(())
    }

    /// A rebuild a request waits on runs while a whole build of the same priority runs its
    /// batch, one at a time, and the whole build takes its next turn beside it: a stream of
    /// rebuilds takes no turn from it.
    #[tokio::test]
    async fn an_asked_rebuild_runs_beside_a_whole_build() -> TestResult {
        let gate = CollectionGate::new(None).beside_with(2);
        let cancellation = CancellationToken::new();
        let whole = gate.build(Path::new("/work/agent-a"), CollectionPriority::Asked);
        let batch = granted(std::pin::pin!(whole.turn(&cancellation))).await?;
        let root = Path::new("/work/example-project");
        let first = granted(std::pin::pin!(gate.turn(
            root,
            CollectionPriority::Asked,
            &cancellation
        )))
        .await?;
        let second = gate.turn(
            Path::new("/work/codex-1"),
            CollectionPriority::Asked,
            &cancellation,
        );
        tokio::pin!(second);
        assert!(pending(&mut second).await, "the side slot holds one turn");
        drop(batch);
        let _next = granted(std::pin::pin!(whole.turn(&cancellation))).await?;
        drop(first);
        let _second = granted(second).await?;
        Ok(())
    }

    /// On a lane of one worker a rebuild a request waits on goes between two batches of a
    /// whole build of the same priority, and the whole build's next batch goes before the
    /// rebuild after it.
    #[tokio::test]
    async fn rebuilds_and_the_batches_of_a_whole_build_take_turns() -> TestResult {
        let gate = CollectionGate::new(None).beside_with(1);
        let cancellation = CancellationToken::new();
        let whole = gate.build(Path::new("/work/agent-a"), CollectionPriority::Asked);
        let batch = granted(std::pin::pin!(whole.turn(&cancellation))).await?;
        let sooner = gate.turn(
            Path::new("/work/example-project"),
            CollectionPriority::Asked,
            &cancellation,
        );
        let later = gate.turn(
            Path::new("/work/codex-1"),
            CollectionPriority::Asked,
            &cancellation,
        );
        tokio::pin!(sooner, later);
        assert!(pending(&mut sooner).await, "one turn at a time");
        assert!(pending(&mut later).await, "one turn at a time");
        drop(batch);
        drop(granted(sooner).await?);
        assert!(
            pending(&mut later).await,
            "the whole build goes before a second rebuild"
        );
        let batch = granted(std::pin::pin!(whole.turn(&cancellation))).await?;
        drop(batch);
        let _later = granted(later).await?;
        Ok(())
    }

    /// A build registered while a request waits on its root is asked for, and one
    /// registered after the request ended is not.
    #[tokio::test]
    async fn a_build_registered_while_a_request_waits_is_asked() -> TestResult {
        let gate = CollectionGate::new(Some("/work/example-project".into()));
        let root = Path::new("/work/agent-a");
        let waiting = gate.request_waiting(root);
        let build = gate.build(root, CollectionPriority::Background);
        assert_eq!(gate.priorities(root), [CollectionPriority::Asked]);
        drop(build);
        drop(waiting);
        let _build = gate.build(root, CollectionPriority::Background);
        assert_eq!(gate.priorities(root), [CollectionPriority::Background]);
        Ok(())
    }

    #[tokio::test]
    async fn one_edit_captures_between_sync_batches_on_one_worker() -> TestResult {
        let gate = CollectionGate::new(None).beside_with(1);
        let cancellation = CancellationToken::new();
        let root = Path::new("/work/example-project");
        let sync = gate.sync(root);
        let first = granted(std::pin::pin!(sync.turn(&cancellation))).await?;
        let edit = gate.edit_turn(root, CollectionPriority::Main, &cancellation);
        tokio::pin!(edit);
        assert!(pending(&mut edit).await);
        drop(first);
        let second = sync.turn(&cancellation);
        tokio::pin!(second);
        assert!(pending(&mut second).await);
        let saved = granted(edit).await?;
        let later = gate.edit_turn(root, CollectionPriority::Asked, &cancellation);
        tokio::pin!(later);
        assert!(pending(&mut later).await);
        drop(saved);
        assert!(pending(&mut later).await);
        let _second = granted(second).await?;
        Ok(())
    }

    /// Between its two turns a sync leaves the lane to a whole build of another worktree,
    /// and its second turn goes between two batches of that build.
    #[tokio::test]
    async fn a_sync_keeps_no_lane_between_its_turns() -> TestResult {
        let gate = CollectionGate::new(None);
        let cancellation = CancellationToken::new();
        let sync = gate.sync(Path::new("/work/example-project"));
        drop(granted(std::pin::pin!(sync.turn(&cancellation))).await?);
        let whole = gate.build(Path::new("/work/agent-a"), CollectionPriority::Asked);
        let batch = granted(std::pin::pin!(whole.turn(&cancellation))).await?;
        let second = sync.turn(&cancellation);
        tokio::pin!(second);
        assert!(pending(&mut second).await, "one turn at a time");
        drop(batch);
        let _second = granted(second).await?;
        Ok(())
    }

    /// A second sync takes no turn before the first one ends, and a build goes meanwhile.
    #[tokio::test]
    async fn a_second_sync_waits_until_the_first_ends() -> TestResult {
        let gate = CollectionGate::new(None);
        let cancellation = CancellationToken::new();
        let first = gate.sync(Path::new("/work/example-project"));
        drop(granted(std::pin::pin!(first.turn(&cancellation))).await?);
        let second = gate.sync(Path::new("/work/agent-a"));
        let waiting = second.turn(&cancellation);
        tokio::pin!(waiting);
        assert!(pending(&mut waiting).await, "one sync at a time");
        let whole = gate.build(Path::new("/work/codex-1"), CollectionPriority::Background);
        drop(granted(std::pin::pin!(whole.turn(&cancellation))).await?);
        assert!(pending(&mut waiting).await, "the first sync has not ended");
        drop(whole);
        drop(first);
        let _turn = granted(waiting).await?;
        Ok(())
    }

    /// A read that waits on a worktree whose build waits for the main worktree's index
    /// raises the main worktree's build too, also when it comes after the wait began.
    #[tokio::test]
    async fn a_build_others_wait_for_goes_at_their_priority() -> TestResult {
        let main = Path::new("/work/example-project");
        let linked = Path::new("/work/agent-a");
        let gate = CollectionGate::new(Some(main.into()));
        let whole = gate.build(main, CollectionPriority::Main);
        whole.derives_whole();
        let overlay = gate.build(linked, CollectionPriority::Background);
        let awaits = overlay.awaits_whole();
        assert_eq!(gate.priorities(main), [CollectionPriority::Main]);
        let _waiting = gate.request_waiting(linked);
        assert_eq!(gate.priorities(main), [CollectionPriority::Asked]);
        drop(awaits);
        assert_eq!(gate.priorities(main), [CollectionPriority::Main]);
        Ok(())
    }

    /// A cancelled wait answers none and leaves the line.
    #[tokio::test]
    async fn a_cancelled_wait_leaves_the_line() -> TestResult {
        let gate = CollectionGate::new(None);
        let cancellation = CancellationToken::new();
        let busy = gate
            .turn(
                Path::new("/work/agent-a"),
                CollectionPriority::Main,
                &cancellation,
            )
            .await
            .ok_or("an idle gate grants a turn")?;
        let cancelled = CancellationToken::new();
        let waiting = gate.turn(
            Path::new("/work/codex-1"),
            CollectionPriority::Asked,
            &cancelled,
        );
        tokio::pin!(waiting);
        assert!(pending(&mut waiting).await);
        cancelled.cancel();
        assert!(tokio::time::timeout(STEP_MAX, waiting).await?.is_none());
        drop(busy);
        let _next = gate
            .turn(
                Path::new("/work/agent-a"),
                CollectionPriority::Main,
                &cancellation,
            )
            .await
            .ok_or("the lane is free again")?;
        Ok(())
    }
}
