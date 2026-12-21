//! The order collection takes its turns in: one build holds the collection lane at a
//! time, reads come first, and builds wait by priority.
//!
//! A build asks for a turn before each batch and keeps it until the batch ends, so it
//! pauses between batches, never inside one. A turn is withheld while a read waits for a
//! read lane permit or while a build of higher priority waits, and granted again when
//! they finish. The build that held the last turn keeps the lane between its batches;
//! only a waiting build of higher priority takes it from it.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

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
}

struct GateInner {
    state: Mutex<GateState>,
    /// Woken on every change that can grant a turn. Under test every gate shares
    /// [`test_hold::CHANGED`] instead, which a released hold wakes.
    #[cfg(not(any(test, feature = "fixtures")))]
    changed: Notify,
    /// The main worktree; none when every root the process serves counts as main.
    main: Option<PathBuf>,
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
    /// The build that held the last turn and has not ended: it keeps the lane between its
    /// batches.
    owner: Option<u64>,
    /// Read lane runs waiting for a permit.
    read_waits: usize,
    /// The roots whose next whole build a read or a sync waits on.
    asked: std::collections::BTreeSet<PathBuf>,
}

struct BuildEntry {
    root: PathBuf,
    priority: CollectionPriority,
    /// Whether the build held a turn.
    started: bool,
}

impl GateState {
    fn priority(&self, build: u64) -> Option<CollectionPriority> {
        self.builds.get(&build).map(|entry| entry.priority)
    }

    /// The order key [`Self::next`] grants the next turn by: the larger goes first.
    fn rank(&self, build: u64) -> (Option<CollectionPriority>, bool, u64, Reverse<u64>) {
        (
            self.priority(build),
            Some(build) == self.owner,
            self.activity(build),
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
    /// first, the build that holds the lane first within a priority, then newest
    /// activity, then the build that asked first.
    fn next(&self) -> Option<u64> {
        if self.running.is_some() || self.read_waits > 0 {
            return None;
        }
        let best = self
            .waiting
            .iter()
            .copied()
            .max_by_key(|build| self.rank(*build))?;
        if self.held(best) {
            return None;
        }
        if let Some(owner) = self.owner.filter(|owner| *owner != best)
            && self.priority(owner) >= self.priority(best)
        {
            return None;
        }
        Some(best)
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
            .field("read_waits", &state.read_waits)
            .finish_non_exhaustive()
    }
}

impl CollectionGate {
    /// A gate whose `main` root collects at [`CollectionPriority::Main`]; with none, every
    /// root does.
    pub(crate) fn new(main: Option<PathBuf>) -> Self {
        Self {
            inner: Arc::new(GateInner {
                state: Mutex::new(GateState::default()),
                #[cfg(not(any(test, feature = "fixtures")))]
                changed: Notify::new(),
                main,
            }),
        }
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

    /// Raises every live build of `root` below [`CollectionPriority::Asked`] to it: a read
    /// that names a worktree whose build already runs in the background goes before the
    /// builds nobody asked for.
    pub(crate) fn raise(&self, root: &Path) {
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
        self.state()
            .builds
            .values()
            .filter(|entry| entry.root == root)
            .map(|entry| entry.priority)
            .collect()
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
    /// one. The build that holds the lane is not counted: it is what the line waits on.
    /// None once a build of the same root held a turn, or when `id` ended.
    fn place(&self, id: u64) -> Option<u64> {
        let state = self.state();
        let root = &state.builds.get(&id)?.root;
        if state
            .builds
            .values()
            .any(|entry| entry.started && entry.root == *root)
        {
            return None;
        }
        let rank = state.rank(id);
        let ahead = state
            .builds
            .iter()
            .filter(|(build, entry)| {
                entry.root != *root
                    && Some(**build) != state.owner
                    && Some(**build) != state.running
                    && state.rank(**build) > rank
            })
            .count();
        Some(u64::try_from(ahead).unwrap_or(u64::MAX).saturating_add(1))
    }

    /// Registers one build of `root` at `priority`. The build asks for a turn before each
    /// batch; dropping it gives up the lane.
    pub(crate) fn build(&self, root: &Path, priority: CollectionPriority) -> CollectionBuild {
        let mut state = self.state();
        let id = state.next_build;
        state.next_build = state.next_build.wrapping_add(1);
        // A new build is new activity of its root; its batches keep it.
        state.clock = state.clock.wrapping_add(1);
        let clock = state.clock;
        state.activity.insert(root.to_path_buf(), clock);
        state.builds.insert(
            id,
            BuildEntry {
                root: root.to_path_buf(),
                priority,
                started: false,
            },
        );
        drop(state);
        CollectionBuild {
            gate: self.clone(),
            id,
        }
    }

    /// One turn for a build of a single batch: [`Self::build`], then
    /// [`CollectionBuild::turn`]. The build ends with the turn.
    pub(crate) async fn turn(
        &self,
        root: &Path,
        priority: CollectionPriority,
        cancellation: &CancellationToken,
    ) -> Option<CollectionTurn> {
        let build = self.build(root, priority);
        let mut turn = build.turn(cancellation).await?;
        turn.build = Some(build);
        Some(turn)
    }

    /// Records one read lane run waiting for a permit until the answer drops; no turn is
    /// granted meanwhile.
    pub(crate) fn read_waiting(&self) -> ReadWaiting {
        self.state().read_waits += 1;
        ReadWaiting { gate: self.clone() }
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
                    if state.next() == Some(id) {
                        state.waiting.remove(&id);
                        state.running = Some(id);
                        state.owner = Some(id);
                        if let Some(entry) = state.builds.get_mut(&id) {
                            entry.started = true;
                        }
                        drop(state);
                        return Some(CollectionTurn {
                            gate: gate.clone(),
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
        drop(state);
        self.gate.changed();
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
        if state.builds.contains_key(&id) {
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
    /// The build a single-batch turn ended with; it drops after the turn.
    build: Option<CollectionBuild>,
}

impl std::fmt::Debug for CollectionTurn {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CollectionTurn")
            .field("build", &self.build)
            .finish_non_exhaustive()
    }
}

impl Drop for CollectionTurn {
    fn drop(&mut self) {
        self.gate.state().running = None;
        self.gate.changed();
    }
}

/// One read lane run waiting for a permit.
pub(crate) struct ReadWaiting {
    gate: CollectionGate,
}

impl Drop for ReadWaiting {
    fn drop(&mut self) {
        let mut state = self.gate.state();
        state.read_waits = state.read_waits.saturating_sub(1);
        let last = state.read_waits == 0;
        drop(state);
        if last {
            self.gate.changed();
        }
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
    /// gate waiting, as a batch that runs long would.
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

    use super::{CollectionGate, CollectionPriority, CollectionTurn};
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

    /// While a read waits for a read permit no turn is granted; once it is admitted the
    /// waiting build takes its turn.
    #[tokio::test]
    async fn a_waiting_read_withholds_the_next_turn() -> TestResult {
        let lanes = WorkerLanes::isolated(1, 60_000);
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
        let build = gate.build(
            Path::new("/work/example-project"),
            CollectionPriority::Asked,
        );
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
