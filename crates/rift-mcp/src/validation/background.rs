//! Background filesystem validation and bounded Git index-lock waits.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rift_core::ProjectPath;
use rift_error::errors;
#[cfg(test)]
use rift_index::capture_visible_keys_with_languages_cancellable;
use rift_index::{
    LastCapture, PathChange, PathChanges,
    capture_visible_file_states_retaining_with_languages_cancellable,
};
use rift_protocol::configuration::ServerConfiguration;
use rift_server::RiftError;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::collection_gate::CollectionGate;

use super::checkout::{CheckoutLook, written_sight};
use super::{
    GitWrites, INDEX_DEBOUNCE, IndexSupervisorContext, PublishedWorkspace, configuration_file_state,
};

/// How long one check pauses for rebuilds of edited working trees and for requests that
/// compare a tree, over all its pauses. Past it the check runs beside them, so a change no
/// event named is found under edits and reads that never stop.
const CHECK_PAUSE_MAX: Duration = Duration::from_secs(10);

/// How long saved files keep reads waiting under one Git index lock, all of them together,
/// when they do not look like a checkout Git writes. Under a lock that no longer counts it is
/// how long such a checkout pauses at most.
const READS_HELD_MAX: Duration = Duration::from_secs(1);

/// Most named files one look reads to tell a checkout Git writes from a saved file.
pub(super) const CHECKOUT_FILES_MAX: usize = 64;

/// The reason the supervisor next checks its pending work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Trigger {
    Filesystem,
    Validation,
}

/// Reads the published settings and resolves the worktree's control path on the worker pool.
pub(super) async fn start(
    context: &IndexSupervisorContext,
) -> Result<Option<(BackgroundValidation, VersionControlHold)>, RiftError> {
    let configuration = super::read_published(&context.published)
        .await
        .snapshot()
        .0
        .configuration
        .server_configuration();
    let root = context.root.clone();
    let lock = context
        .lanes
        .collection
        .run_with_cancellation(
            "Git index lock discovery",
            context.validation.cancellation.clone(),
            move |_| {
                Ok(rift_history::Repository::open(&root)
                    .ok()
                    .map(|repository| repository.index_lock_path()))
            },
        )
        .await?;
    let mut hold = VersionControlHold::new(lock, &configuration);
    if !hold.wait(context).await? {
        return Ok(None);
    }
    Ok(Some((BackgroundValidation::new(&configuration), hold)))
}

/// The check of the whole workspace for changes no event named, on a deadline that
/// filesystem events and requests never move. The start of the watcher owes one at once.
///
/// A due check runs on a task beside the supervisor's turns, on a lane of its own: an
/// edit's rebuild waits neither for the check nor for a worker or a turn it holds. One check
/// runs at a time, and the next is due one interval after it ended. Before it starts and
/// between two files it gives way to rebuilds and to requests that compare the tree, for
/// [`CHECK_PAUSE_MAX`] in all.
pub(super) struct BackgroundValidation {
    interval: Duration,
    deadline: Instant,
    comparison: Comparison,
    /// The check that runs now.
    running: Option<JoinHandle<()>>,
    /// Whether a check is due whatever the deadline says.
    owed: bool,
    /// Whether the trees for the first edits of large sources were asked for.
    holds_ahead: bool,
}

/// What one check leaves for the next.
#[derive(Clone)]
struct Comparison {
    last: Arc<Mutex<LastCapture>>,
    observed_input: Arc<Mutex<Option<ValidatedInput>>>,
    pause_max: Duration,
}

impl Default for Comparison {
    fn default() -> Self {
        Self {
            last: Arc::default(),
            observed_input: Arc::default(),
            pause_max: CHECK_PAUSE_MAX,
        }
    }
}

/// Give way between files until the check has spent its pause budget.
struct CheckPause<'a> {
    gate: &'a CollectionGate,
    can_pause: bool,
    yielded: AtomicBool,
    cancellation: &'a CancellationToken,
}

impl CheckPause<'_> {
    fn is_cancelled(&self) -> bool {
        if self.can_pause && self.gate.is_urgent() {
            self.yielded.store(true, Ordering::Relaxed);
        }
        self.cancellation.is_cancelled() || self.yielded.load(Ordering::Relaxed)
    }
}

/// Why one check failed.
struct CheckFailure {
    /// The observed epoch the check started at, when the publication already held it.
    settled: Option<u64>,
    error: Box<RiftError>,
}

impl CheckFailure {
    fn new(settled: Option<u64>, error: RiftError) -> Self {
        Self {
            settled,
            error: Box::new(error),
        }
    }

    /// Records the failure as the one of the index, unless an edit was owed when the check
    /// started or was observed since: the rebuild of that edit answers for the newer state.
    ///
    /// The record is made on the check's own lane, so it waits for no build.
    async fn publish(self, context: &IndexSupervisorContext) {
        let Self { settled, error } = self;
        if context.validation.cancellation.is_cancelled() {
            return;
        }
        rift_tracing::warn!(
            component = "index",
            operation = "index.validate",
            error.slug = error.slug().as_str(),
            error = %error,
            "background filesystem validation failed"
        );
        let Some(epoch) = settled else {
            return;
        };
        let published = Arc::clone(&context.published);
        let validation = Arc::clone(&context.validation);
        let recorded = context
            .lanes
            .validation
            .run_unawaited(
                "check failure publication",
                context.validation.cancellation.clone(),
                move |_| {
                    Ok(super::record_rebuild_failure(
                        &published,
                        &validation,
                        epoch,
                        *error,
                    ))
                },
            )
            .await;
        if matches!(recorded, Ok(true)) {
            context.validation.changed.notify_waiters();
        }
    }
}

/// What one check found moved against `compared`, the publication in force when it started.
struct Found {
    compared: Arc<PublishedWorkspace>,
    paths: BTreeSet<ProjectPath>,
    /// Whether a rebuild naming `paths` leaves one of them as it is.
    unreached: bool,
    build_paths_moved: bool,
    /// Whether the whole workspace is owed whatever `paths` names.
    whole: bool,
    input: Option<ValidatedInput>,
}

impl Found {
    /// Captures using the same inclusion and racy-stat rules as current-tree reads.
    fn capture(
        (root, limits): (&Path, rift_index::WorkspaceIndexLimits),
        last: &Mutex<LastCapture>,
        current: Arc<PublishedWorkspace>,
        pause: &CheckPause<'_>,
    ) -> Result<Self, RiftError> {
        if configuration_file_state(root) != current.configuration.file_state {
            return Ok(Self {
                compared: current,
                paths: BTreeSet::new(),
                unreached: false,
                build_paths_moved: false,
                whole: true,
                input: None,
            });
        }
        let mut last = last
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let limits = current.configuration.index_limits(limits)?;
        let (indexed, visible) = capture_visible_file_states_retaining_with_languages_cancellable(
            root,
            limits,
            &current.configuration.source_visibility(),
            (
                &current.configuration.text_inclusion(),
                &current.configuration.language_file_selections(),
            ),
            (current.reads.workspace_index(), &mut last),
            &|| pause.is_cancelled(),
        )?;
        rift_tracing::debug!(
            component = "index",
            operation = "index.validate",
            read_paths = last.read_paths(),
            "background filesystem validation captured"
        );
        let (changes, known_path_removed) = compared_changes(root, &current, &indexed);
        let visible_changes = if current.preparation.is_none() {
            PathChanges::between(&current.visible_keys, &visible)
        } else {
            PathChanges::default()
        };
        let visible_moved = visible_changes
            .paths()
            .map(|path| (path.clone(), visible.get(path)))
            .collect();
        let mut paths: BTreeSet<_> = changes
            .paths()
            .chain(visible_changes.paths())
            .cloned()
            .collect();
        // Ignore rules can change for paths that do not exist yet. Compare
        // the rules of this discovery before trusting the next named event.
        let mut rules_moved = false;
        if current.preparation.is_none()
            && let Some(policy) = last.discovered_policy(root, limits)?
        {
            rules_moved = current
                .source_policy
                .as_deref()
                .is_none_or(|held| !policy.same_inclusion_rules(held));
            // A file past the size bound has a warning instead of a key.
            let refused = current
                .visible_refused
                .keys()
                .chain(indexed.left_out())
                .cloned()
                .collect::<BTreeSet<_>>();
            if !refused.is_empty()
                && let Some(records) =
                    super::observed_records(root, &current.reads, &refused, &policy)
            {
                let moved = PathChanges::resolve(records, |path| current.file_record(path));
                paths.extend(moved.paths().cloned());
            }
        }
        let build_paths_moved =
            !super::captured_build_paths_match(root, &current.reads, &|| pause.is_cancelled())?;
        let configuration = configuration_file_state(root);
        let whole = (current.preparation.is_some() && !changes.is_empty())
            || known_path_removed
            || rules_moved
            || configuration != current.configuration.file_state;
        // Naming a file does not reach one an ignore file decides, nor one rewritten under
        // the stat it was read with: where no status change time tells the two apart, the
        // capture compared its bytes.
        let unreached = !whole && !paths.is_empty() && !current.rebuild_moves_every(root, &paths);
        let input = ValidatedInput {
            revision: current.revision,
            indexed,
            visible: visible_moved,
            configuration,
        };
        Ok(Self {
            compared: current,
            paths,
            unreached,
            build_paths_moved,
            whole,
            input: Some(input),
        })
    }

    /// What this check still owes once `current` is published: the paths to name, and
    /// whether to read the whole workspace instead.
    ///
    /// A publication made while the check ran may have read a file later than the check.
    /// What it changed is thrown away here, and what it left as `compared` held it is still
    /// owed, so a missed change is found under constant edits too. Nothing is owed when the
    /// configuration or the preparation the check compared under is replaced.
    fn owed(self, current: &Arc<PublishedWorkspace>) -> Option<(BTreeSet<ProjectPath>, bool)> {
        let Self {
            compared,
            mut paths,
            unreached,
            build_paths_moved,
            whole,
            ..
        } = self;
        if !Arc::ptr_eq(&compared, current)
            && (compared.preparation.is_some()
                || compared.configuration.file_state != current.configuration.file_state)
        {
            return None;
        }
        paths.retain(|path| compared.file_record(path) == current.file_record(path));
        let build_paths_moved =
            build_paths_moved && compared.reads.build_paths() == current.reads.build_paths();
        let whole = whole || build_paths_moved || (unreached && !paths.is_empty());
        Some((paths, whole))
    }
}

/// Complete captured input used to decide whether a retained refusal can change: the
/// publication the capture compared against, what it found moved, and the configuration.
#[derive(Debug, PartialEq, Eq)]
struct ValidatedInput {
    revision: rift_index::WorkspaceRevision,
    indexed: rift_index::TreeCapture,
    visible: Vec<(ProjectPath, Option<rift_core::FileState>)>,
    configuration: super::ConfigurationFileState,
}

impl BackgroundValidation {
    pub(super) fn new(configuration: &ServerConfiguration) -> Self {
        let interval = Duration::from_millis(configuration.validation_interval.milliseconds());
        Self {
            interval,
            deadline: Instant::now() + interval,
            comparison: Comparison::default(),
            running: None,
            owed: false,
            holds_ahead: false,
        }
    }

    /// Starts to parse the large sources ahead of their first edit, once, when the first
    /// complete publication is in force.
    pub(super) async fn hold_large_sources(&mut self, context: &IndexSupervisorContext) {
        if self.holds_ahead {
            return;
        }
        let (current, _) = super::read_published(&context.published).await.snapshot();
        if current.preparation.is_some() || current.reads.workspace_index().file_count() == 0 {
            return;
        }
        self.holds_ahead = true;
        let context = context.for_check();
        tokio::spawn(async move {
            let cancellation = &context.validation.cancellation;
            tokio::select! {
                biased;
                () = cancellation.cancelled() => {}
                () = hold_ahead(&context) => {}
            }
        });
    }

    /// Takes over the interval of the configuration published last. Another interval counts
    /// from now.
    pub(super) fn follow(&mut self, configuration: &ServerConfiguration) {
        let interval = Duration::from_millis(configuration.validation_interval.milliseconds());
        if interval != self.interval {
            self.interval = interval;
            self.deadline = Instant::now() + interval;
        }
    }

    /// Makes a check due at once. One that runs now may have read a file before the change it
    /// is asked for, so another follows it.
    pub(super) fn owe(&mut self) {
        self.owed = true;
    }

    /// Cancellation wins, then a due check, then an event.
    pub(super) async fn next(
        &mut self,
        invalidations: &mut mpsc::Receiver<()>,
        cancellation: &CancellationToken,
    ) -> Option<Trigger> {
        tokio::select! {
            biased;
            () = cancellation.cancelled() => None,
            () = self.due() => Some(Trigger::Validation),
            received = invalidations.recv() => received.map(|()| Trigger::Filesystem),
        }
    }

    /// Waits until the next check is due. A caller that stops waiting loses nothing: the
    /// check that runs goes on.
    async fn due(&mut self) {
        if let Some(running) = self.running.as_mut() {
            let ended = running.await;
            self.running = None;
            self.deadline = Instant::now() + self.interval;
            if let Err(error) = ended
                && error.is_panic()
            {
                std::panic::resume_unwind(error.into_panic());
            }
        }
        if !self.owed && Instant::now() < self.deadline {
            tokio::time::sleep_until(self.deadline).await;
        }
    }

    /// The trigger of a turn that starts without waiting for an event: a due check is one.
    pub(super) fn trigger_now(&mut self) -> Trigger {
        // An uninterrupted stream of edits can bypass next() on every turn.
        if futures_util::FutureExt::now_or_never(self.due()).is_some() {
            Trigger::Validation
        } else {
            Trigger::Filesystem
        }
    }

    /// Starts one check beside the supervisor's turns. The supervisor's cancellation ends it.
    pub(super) fn begin(&mut self, context: &IndexSupervisorContext) {
        if self.owed {
            // A new gap gives a retained refusal one more try.
            *self.comparison.previous_input() = None;
        }
        self.owed = false;
        let comparison = self.comparison.clone();
        let context = context.for_check();
        self.running = Some(tokio::spawn(async move {
            if let Err(failure) = comparison.check(&context).await {
                failure.publish(&context).await;
            }
        }));
    }
}

/// Parses one large source after another on the lane of the checks. Each waits until no edit
/// is rebuilt and no request compares the tree, and holds neither a thread nor a publication
/// meanwhile.
async fn hold_ahead(context: &IndexSupervisorContext) {
    let (current, _) = super::read_published(&context.published).await.snapshot();
    let large = current.reads.workspace_index().large_sources();
    drop(current);
    for path in large {
        context.lanes.gate.calm().await;
        let published = Arc::clone(&context.published);
        let held = context
            .lanes
            .validation
            .run_unawaited(
                "parse ahead of a first edit",
                context.validation.cancellation.clone(),
                move |_| {
                    let (current, _) = published.blocking_read().snapshot();
                    Ok(current.reads.workspace_index().hold_ahead(&path))
                },
            )
            .await;
        if let Err(error) = held {
            rift_tracing::debug!(
                component = "index",
                operation = "index.hold_ahead",
                error.slug = error.slug().as_str(),
                error = %error,
                "no more large sources are parsed ahead of their first edit"
            );
            return;
        }
    }
}

impl Comparison {
    fn previous_input(&self) -> std::sync::MutexGuard<'_, Option<ValidatedInput>> {
        self.observed_input
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Compares the tree with the publication in force and observes what moved. It
    /// publishes nothing: the rebuild that follows reads the named files itself.
    async fn check(&self, context: &IndexSupervisorContext) -> Result<(), CheckFailure> {
        // Returning to the input before a failed capture is a repair.
        let found = self
            .compare(context)
            .await
            .inspect_err(|_| *self.previous_input() = None)?;
        self.report(context, found)
            .await
            .map_err(|error| CheckFailure::new(None, error))
    }

    /// Captures the tree beside the publication in force once the lane has room and nothing
    /// urgent runs: a check that waits for either holds no publication.
    async fn compare(&self, context: &IndexSupervisorContext) -> Result<Found, CheckFailure> {
        let cancellation = &context.validation.cancellation;
        let gate = &context.lanes.gate;
        let mut left = self.pause_max;
        let mut wait = gate.is_urgent();
        loop {
            if wait && !left.is_zero() {
                let started = Instant::now();
                tokio::select! {
                    () = cancellation.cancelled() => return Err(CheckFailure::new(None, errors::server::read_cancelled().error())),
                    _ = tokio::time::timeout(left, gate.calm()) => {}
                }
                left = left.saturating_sub(started.elapsed());
            }
            let root = context.root.clone();
            let limits = context.limits;
            let last = Arc::clone(&self.last);
            let published = Arc::clone(&context.published);
            let validation = Arc::clone(&context.validation);
            let worker_gate = gate.clone();
            let compared = context
                .lanes
                .validation
                .run_comparison(cancellation.clone(), move |token| {
                    let pause = CheckPause {
                        gate: &worker_gate,
                        can_pause: !left.is_zero(),
                        yielded: AtomicBool::new(false),
                        cancellation: token,
                    };
                    if pause.is_cancelled() {
                        if token.is_cancelled() {
                            return errors::server::read_cancelled().fail();
                        }
                        return Ok(None);
                    }
                    let observed = validation.observed_epoch();
                    let current = published.blocking_read().snapshot().0;
                    let settled = (current.epoch == observed).then_some(observed);
                    let found = Found::capture((&root, limits), &last, current, &pause);
                    Ok((!pause.yielded.into_inner())
                        .then(|| found.map_err(|error| CheckFailure::new(settled, error))))
                })
                .await
                .map_err(|error| CheckFailure::new(None, error))?;
            if let Some(found) = compared {
                return found;
            }
            // The lane released both the worker and its memory reservation.
            wait = true;
        }
    }

    /// Observes what `found` still owes the publication in force. An unchanged capture
    /// queues no observation and derives no syntax or documentation.
    async fn report(
        &self,
        context: &IndexSupervisorContext,
        mut found: Found,
    ) -> Result<(), RiftError> {
        let state = super::read_published(&context.published).await;
        let retained = state.retains_source_limit_failure(context.validation.observed_epoch());
        let (current, failure) = state.snapshot();
        drop(state);
        let input = found.input.take();
        let unchanged = {
            let mut observed = self.previous_input();
            let unchanged = input.is_some() && *observed == input;
            *observed = input;
            unchanged
        };
        if retained && unchanged {
            return Ok(());
        }
        let Some((paths, whole)) = found.owed(&current) else {
            // The new configuration or preparation may still owe missed edits.
            context.validation.check_requested.notify_one();
            return Ok(());
        };
        if whole {
            context.validation.observe_whole_workspace()?;
        } else if !paths.is_empty() || failure.is_some() {
            context.validation.observe_paths(paths)?;
        }
        Ok(())
    }
}

/// Discovered files awaiting preparation have no published bytes to compare yet.
/// Their presence alone does not restart preparation; a removed known path does.
/// The changes `indexed` found that a rebuild owes `current`, and whether a path a
/// preparation discovered is gone from the disk.
///
/// A preparation's publication holds only the files it read so far, so a discovered path
/// it has not read yet reads as added; such an addition owes nothing.
fn compared_changes(
    root: &Path,
    current: &super::PublishedWorkspace,
    indexed: &rift_index::TreeCapture,
) -> (PathChanges, bool) {
    let mut changes = indexed.changes().clone();
    let Some(preparation) = &current.preparation else {
        return (changes, false);
    };
    let known: BTreeSet<_> = preparation.discovered_paths.iter().collect();
    let known_path_removed = known.iter().any(|path| {
        !std::fs::symlink_metadata(root.join(path.stored_name()))
            .is_ok_and(|metadata| metadata.is_file())
    });
    changes.retain(|path, change| !(change == PathChange::Added && known.contains(path)));
    (changes, known_path_removed)
}

#[derive(Debug, PartialEq, Eq)]
enum HoldDecision {
    Proceed,
    WaitUntil(Instant),
    Expired,
}

/// How a wait for the Git index lock ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LockWait {
    /// The lock is absent, or was held past its timeout: the whole turn runs.
    Passed,
    /// The lock is held and named files moved: their rebuild runs, and what reads the
    /// state a Git command leaves stays owed.
    Named,
    /// The supervisor stops.
    Cancelled,
}

/// What one look at the Git index lock found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LockSight {
    Absent,
    /// Git holds the checkout, by the lock file with this stat record. `None` while a new
    /// worktree is held by another file.
    Held(Option<rift_core::FileStat>),
}

/// The wait budget of one lock starts when the lock is first seen, and again whenever Git wrote
/// files of the checkout under it: a budget that ends found a quiet checkout. An expired lock
/// is taken for the one a Git command that died left, and no longer counts. Another lock file,
/// known by its stat record, has a budget of its own.
///
/// Files are the ones of a checkout Git writes when two or more were written since the lock
/// was made. Git keeps the lock empty until the last of them is written, and then writes the
/// new index into it. While such files come the index can hold a part of them, so reads wait
/// for the end of the budget or of the lock. Under an expired lock they wait until none came
/// for [`READS_HELD_MAX`], and for a rebuild that takes longer no more than the timeout: files
/// saved together look the same. A single saved file holds reads for [`READS_HELD_MAX`] by the
/// clock, over all saves under one lock, and renews no budget. Under a lock that is not empty
/// no read waits.
///
/// Before the first complete publication the budget starts again as long as Git writes files
/// of the checkout: a first build over half a checkout answers for half of its files. A lock
/// left by a Git command that died moves no file, so it still expires.
pub(super) struct VersionControlHold {
    lock: Option<PathBuf>,
    timeout: Duration,
    deadline: Option<Instant>,
    /// The lock file the deadline belongs to.
    seen: Option<rift_core::FileStat>,
    /// What the last look at the checkout found, before the first complete publication.
    look: Option<CheckoutLook>,
    /// Whether the budget of this lock was spent.
    expired: bool,
    /// When the files written under this lock no longer keep reads waiting, and what holds
    /// the reads until then.
    held: Option<(Instant, GitWrites)>,
    /// Until when they wait for files that do not look like a checkout, from the first on.
    saves_until: Option<Instant>,
}

impl VersionControlHold {
    pub(super) fn new(lock: Option<PathBuf>, configuration: &ServerConfiguration) -> Self {
        Self {
            lock,
            timeout: Duration::from_millis(configuration.timeouts.git.milliseconds()),
            deadline: None,
            seen: None,
            look: None,
            expired: false,
            held: None,
            saves_until: None,
        }
    }

    /// Takes over the timeout of the configuration published last, for the next lock seen.
    pub(super) fn follow(&mut self, configuration: &ServerConfiguration) {
        self.timeout = Duration::from_millis(configuration.timeouts.git.milliseconds());
    }

    fn decision(&mut self, sight: LockSight, now: Instant) -> HoldDecision {
        let stat = match sight {
            LockSight::Absent => None,
            LockSight::Held(stat) => stat,
        };
        if sight == LockSight::Absent || stat != self.seen {
            self.deadline = None;
            self.expired = false;
            self.held = None;
            self.saves_until = None;
        }
        self.seen = stat;
        if sight == LockSight::Absent {
            return HoldDecision::Proceed;
        }
        let deadline = *self.deadline.get_or_insert(now + self.timeout);
        if now >= deadline {
            HoldDecision::Expired
        } else {
            HoldDecision::WaitUntil(deadline)
        }
    }

    /// Takes in files named under the lock, where `is_checkout` tells whether Git writes them.
    /// Answers whether they are rebuilt alone, while the rest of the turn waits for the lock.
    fn note_files(&mut self, is_checkout: bool, now: Instant) -> bool {
        if is_checkout {
            let budget = now + self.timeout;
            let (end, writes) = if self.expired {
                let quiet = now + READS_HELD_MAX;
                (budget.min(quiet), GitWrites::Until(budget))
            } else {
                (budget, GitWrites::Checkout)
            };
            self.deadline = Some(end);
            self.held = Some((end, writes));
            return true;
        }
        let Some(deadline) = self.deadline.filter(|deadline| now < *deadline) else {
            return false;
        };
        let is_free = self.git_writes(now) == GitWrites::Over;
        if is_free && !self.expired && self.empty_lock().is_some() {
            let end = *self.saves_until.get_or_insert(now + READS_HELD_MAX);
            let end = end.min(deadline);
            self.held = Some((end, GitWrites::Until(end)));
        }
        true
    }

    /// The lock seen last while Git can still write files under it.
    fn empty_lock(&self) -> Option<rift_core::FileStat> {
        self.seen.filter(|lock| lock.length == 0)
    }

    /// How long reads wait, as the files named so far tell.
    fn git_writes(&self, now: Instant) -> GitWrites {
        self.held
            .filter(|(end, _)| now < *end)
            .map_or(GitWrites::Over, |(_, writes)| writes)
    }

    /// Takes in the `files` named under the lock, notes whether reads wait, and answers whether
    /// these files are rebuilt alone.
    async fn are_rebuilt_alone(
        &mut self,
        context: &IndexSupervisorContext,
        files: Vec<ProjectPath>,
    ) -> Result<bool, RiftError> {
        let mut are_alone = false;
        if !files.is_empty() {
            let is_checkout = self.is_checkout(context, files).await?;
            are_alone = self.note_files(is_checkout, Instant::now());
        }
        let writes = self.git_writes(Instant::now());
        context.validation.note_git_writes(writes);
        Ok(are_alone)
    }

    /// Whether Git writes a checkout, as far as the named `files` tell.
    async fn is_checkout(
        &self,
        context: &IndexSupervisorContext,
        files: Vec<ProjectPath>,
    ) -> Result<bool, RiftError> {
        let Some(lock) = self.empty_lock() else {
            return Ok(false);
        };
        let root = context.root.clone();
        let (current, _) = super::read_published(&context.published).await.snapshot();
        context
            .lanes
            .collection
            .run_with_cancellation(
                "Git checkout files",
                context.validation.cancellation.clone(),
                move |_| {
                    let is_indexed = |path: &ProjectPath| current.file_record(path).is_some();
                    Ok(are_of_a_checkout((&root, &lock), &files, is_indexed))
                },
            )
            .await
    }

    /// `decision` before the first complete publication, or a new budget: from the first look,
    /// which can wait for its worker past the old budget, and where that ran out and Git wrote
    /// a file of the checkout since the last look.
    async fn while_written(
        &mut self,
        context: &IndexSupervisorContext,
        decision: HoldDecision,
    ) -> Result<HoldDecision, RiftError> {
        if decision == HoldDecision::Proceed {
            self.look = None;
            return Ok(decision);
        }
        let expired = decision == HoldDecision::Expired;
        if self.look.is_some() && !expired {
            return Ok(decision);
        }
        let root = context.root.clone();
        let last = self.look.clone();
        let look = context
            .lanes
            .validation
            .run_unawaited(
                "Git checkout progress",
                context.validation.cancellation.clone(),
                move |_| {
                    Ok(match last {
                        Some(last) => Some(last.again()),
                        None => CheckoutLook::first(&root),
                    })
                },
            )
            .await?;
        let moved = look != self.look;
        self.look = look;
        if !moved {
            return Ok(decision);
        }
        let deadline = Instant::now() + self.timeout;
        self.deadline = Some(deadline);
        Ok(HoldDecision::WaitUntil(deadline))
    }

    /// Metadata probes run on the bounded worker pool. Cancellation ends the wait;
    /// a retained lock is passed once its original timeout expires.
    ///
    /// A wait that found the lock present records how it ended, once: `ok` when the lock
    /// went away, `timeout` when its timeout expired, and `cancelled` when cancellation
    /// ended it. A wait that never found the lock records nothing.
    pub(super) async fn wait(
        &mut self,
        context: &IndexSupervisorContext,
    ) -> Result<bool, RiftError> {
        let end = self.wait_or_named(context, Vec::new).await?;
        Ok(end != LockWait::Cancelled)
    }

    /// Waits as [`Self::wait`] does, and ends the wait at once while `named` answers files.
    ///
    /// A file is on the disk as its event names it, whatever Git still holds, so its rebuild
    /// needs no wait. Whether reads wait is noted before this returns, so before the rebuild
    /// publishes what a Git command wrote so far. Before the first complete publication no file
    /// is rebuilt alone, so `named` ends no wait.
    pub(super) async fn wait_or_named(
        &mut self,
        context: &IndexSupervisorContext,
        named: impl Fn() -> Vec<ProjectPath> + Send,
    ) -> Result<LockWait, RiftError> {
        let Some(lock) = self.lock.clone() else {
            return Ok(LockWait::Passed);
        };
        let (current, _) = super::read_published(&context.published).await.snapshot();
        let first = current.preparation.is_some();
        drop(current);
        // A deadline left by an earlier wait is that lock's sighting, still unresolved.
        let mut sighted = self.deadline.map(|_| Instant::now());
        loop {
            let Some(sight) = self.sight(context, &lock, first).await? else {
                report_wait(&lock, sighted, "cancelled");
                return Ok(LockWait::Cancelled);
            };
            if sight != LockSight::Absent && sighted.is_none() {
                sighted = Some(Instant::now());
            }
            let mut decision = self.decision(sight, Instant::now());
            if first {
                decision = self.while_written(context, decision).await?;
            }
            let files = match decision {
                HoldDecision::Proceed => Vec::new(),
                HoldDecision::WaitUntil(_) | HoldDecision::Expired => named(),
            };
            let files = if first { Vec::new() } else { files };
            if self.are_rebuilt_alone(context, files).await? {
                return Ok(LockWait::Named);
            }
            match decision {
                HoldDecision::Proceed => {
                    report_wait(&lock, sighted, "ok");
                    return Ok(LockWait::Passed);
                }
                HoldDecision::Expired => {
                    self.expire(&lock);
                    report_wait(&lock, sighted, "timeout");
                    return Ok(LockWait::Passed);
                }
                HoldDecision::WaitUntil(deadline) => {
                    if !self.pause(context, deadline).await {
                        report_wait(&lock, sighted, "cancelled");
                        return Ok(LockWait::Cancelled);
                    }
                }
            }
        }
    }

    /// What one look finds at `lock`, and none once the wait is cancelled. A look that takes
    /// longer than the budget of the lock finds it held.
    async fn sight(
        &self,
        context: &IndexSupervisorContext,
        lock: &Path,
        first: bool,
    ) -> Result<Option<LockSight>, RiftError> {
        let budget = self.deadline.filter(|deadline| *deadline > Instant::now());
        let spent = async {
            match budget {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            () = context.validation.cancellation.cancelled() => Ok(None),
            () = spent => Ok(Some(LockSight::Held(self.seen))),
            sight = lock_sight(context, lock.to_path_buf(), first) => sight.map(Some),
        }
    }

    /// Pauses before the next look at the lock: until `deadline` or the end of the time reads
    /// are held for, and not for long. Answers false once the wait is cancelled.
    async fn pause(&self, context: &IndexSupervisorContext, deadline: Instant) -> bool {
        let now = Instant::now();
        let held = self.held.map(|(end, _)| end).filter(|end| now < *end);
        let next = held.unwrap_or(deadline).min(deadline);
        let next = next.min(now + INDEX_DEBOUNCE);
        tokio::select! {
            biased;
            () = context.validation.cancellation.cancelled() => false,
            () = tokio::time::sleep_until(next) => true,
        }
    }

    /// The budget of the lock is spent. The log names the lock once, for whoever can remove it.
    fn expire(&mut self, lock: &std::path::Path) {
        if !self.expired {
            rift_tracing::warn!(component = "index", operation = "index.lock", path = %lock.display(), waited_ms = self.timeout.as_millis(), "the Git index lock looks left over: no Git command wrote files under it for the whole wait");
            self.expired = true;
        }
    }
}

/// Whether two or more of `files` below `root` were written since the empty lock file with the
/// stat record `lock` was made. A file that is gone counts when `is_indexed` knows it: one that
/// is not is what an editor wrote beside the file it saved.
fn are_of_a_checkout(
    (root, lock): (&Path, &rift_core::FileStat),
    files: &[ProjectPath],
    is_indexed: impl Fn(&ProjectPath) -> bool,
) -> bool {
    let is_written = |path: &&ProjectPath| match std::fs::symlink_metadata(root.join(path.as_str()))
    {
        Ok(metadata) => metadata.modified().ok() >= lock.modified,
        Err(_) => is_indexed(path),
    };
    let mut written = files.iter().take(CHECKOUT_FILES_MAX).filter(is_written);
    written.nth(1).is_some()
}

/// Whether the Git index lock at `lock` is held, and which file it is, read on a worker.
///
/// Before the `first` complete publication `git worktree add` holds it from its start, and
/// the read waits for a worker however long the builds of other worktrees hold them: a
/// refusal would end the supervisor.
async fn lock_sight(
    context: &IndexSupervisorContext,
    lock: PathBuf,
    first: bool,
) -> Result<LockSight, RiftError> {
    const OPERATION: &str = "Git index lock validation";
    let cancellation = context.validation.cancellation.clone();
    let lane = &context.lanes.collection;
    if first {
        lane.run_unawaited(OPERATION, cancellation, move |_| written_sight(&lock))
            .await
    } else {
        lane.run_with_cancellation(OPERATION, cancellation, move |_| {
            let stat = lock_stat(&lock)?;
            Ok(stat.map_or(LockSight::Absent, |stat| LockSight::Held(Some(stat))))
        })
        .await
    }
}

/// Records how one wait on the Git index lock at `lock` ended, when the wait found it
/// present at `sighted`: one `INFO` record per wait that met the lock, none otherwise.
fn report_wait(lock: &std::path::Path, sighted: Option<Instant>, outcome: &'static str) {
    let Some(sighted) = sighted else {
        return;
    };
    rift_tracing::info!(
        component = "index",
        operation = "index.lock",
        path = %lock.display(),
        elapsed_ms = Instant::now().saturating_duration_since(sighted).as_millis(),
        outcome,
        "Git index lock wait ended"
    );
}

/// Most entries [`listed_in_directory`] reads from the lock's directory.
const LOCK_DIRECTORY_ENTRIES_MAX: usize = 4096;

/// The stat record of the Git index lock at `lock`, or `None` when it is absent.
pub(super) fn lock_stat(lock: &Path) -> Result<Option<rift_core::FileStat>, RiftError> {
    lock_presence(
        lock,
        |path| std::fs::symlink_metadata(path).map(|metadata| rift_core::FileStat::of(&metadata)),
        listed_in_directory,
    )
}

/// What `metadata` reads of the Git index lock at `path`, or `None` when it is absent: and after an
/// access-denied answer `listed` decides once, from whether its name is still in its
/// directory.
///
/// On Windows a file in deletion answers access denied. The `DeleteFile` documentation:
/// "The `DeleteFile` function marks a file for deletion on close. Therefore, the file
/// deletion does not occur until the last handle to the file is closed. Subsequent calls
/// to `CreateFile` to open the file fail with `ERROR_ACCESS_DENIED`." Rust's `remove_file`
/// calls `DeleteFileW`, and `symlink_metadata` opens the file with `CreateFileW`, so a
/// read between the mark and the last handle's close meets access denied. The name
/// leaves the directory at that close: an access-denied answer whose name is no longer
/// listed is an absent lock. An access-denied answer whose name is still listed, a
/// listing that fails, and every other failure are an unavailable read.
fn lock_presence<Found>(
    path: &Path,
    metadata: impl FnOnce(&Path) -> std::io::Result<Found>,
    listed: impl FnOnce(&Path) -> std::io::Result<bool>,
) -> Result<Option<Found>, RiftError> {
    let unavailable = |error: &std::io::Error| {
        errors::server::read_unavailable()
            .operation("Git index lock validation")
            .detail(error.to_string())
            .fail()
    };
    match metadata(path) {
        Ok(found) => Ok(Some(found)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => match listed(path) {
            Ok(false) => Ok(None),
            Ok(true) | Err(_) => unavailable(&error),
        },
        Err(error) => unavailable(&error),
    }
}

/// Whether `path`'s name is among the entries of its directory, read without opening
/// the file; at most [`LOCK_DIRECTORY_ENTRIES_MAX`] entries.
fn listed_in_directory(path: &Path) -> std::io::Result<bool> {
    let (Some(directory), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(std::io::Error::other(
            "the lock path names no file in a directory",
        ));
    };
    for (count, entry) in std::fs::read_dir(directory)?.enumerate() {
        if count >= LOCK_DIRECTORY_ENTRIES_MAX {
            return Err(std::io::Error::other(
                "the lock's directory has more entries than its bound",
            ));
        }
        if entry?.file_name() == name {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::validation::tests::{initial_preparation_context, pinned_workspace};

    /// A worker waiting for file comparisons can take a failure from the same pool.
    #[tokio::test]
    async fn a_publication_comparison_can_run_a_background_failure() -> TestResult {
        let directory = pinned_workspace()?;
        std::fs::write(directory.path().join("lib.rs"), "pub fn current() {}\n")?;
        let (context, _invalidations) = stable_context(directory.path())?;
        let pool = &context.lanes.collection.rayon_pool;
        assert_eq!(pool.current_num_threads(), 1);
        let validation = Arc::clone(&context.validation);
        let published = Arc::clone(&context.published);
        let (started, ready) = tokio::sync::oneshot::channel();
        let (start, queued) = std::sync::mpsc::channel();
        let (done, finished) = tokio::sync::oneshot::channel();
        pool.spawn(move || {
            let entry = super::super::enter_publication(&validation, &published, |_, _| {
                let _ = started.send(());
                Ok(queued.recv().ok().and_then(|()| rayon::yield_now()))
            });
            let _ = done.send((entry.answer, entry.state.failure.is_some()));
        });

        let bound = Duration::from_secs(5);
        tokio::time::timeout(bound, ready).await??;
        let failure = CheckFailure::new(Some(0), errors::server::read_cancelled().error());
        let mut recording = std::pin::pin!(failure.publish(&context));
        tokio::select! {
            biased;
            () = &mut recording => return Err("the only worker is comparing files".into()),
            () = tokio::task::yield_now() => {}
        }
        assert_eq!(context.lanes.validation.operations.available_permits(), 0);
        start.send(())?;
        let result = tokio::time::timeout(bound, finished)
            .await
            .map_err(|_| "background failure blocked the worker comparing files")??;
        assert_eq!(result, (Some(rayon::Yield::Executed), true));
        recording.await;
        Ok(())
    }

    #[tokio::test]
    async fn a_read_waiting_for_a_parallel_branch_cannot_take_the_full_check()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = pinned_workspace()?;
        std::fs::write(directory.path().join("lib.rs"), "pub fn current() {}\n")?;
        let (mut context, _invalidations) = stable_context(directory.path())?;
        context.lanes = crate::blocking::WorkerLanes::isolated(2);
        let current = context.published.read().await.snapshot().0;
        let lane = context.lanes.read.clone();
        let root = context.root.clone();
        let limits = context.limits;
        let (ready, held) = tokio::sync::oneshot::channel();
        let (start, queued) = std::sync::mpsc::channel();
        let read = tokio::spawn(async move {
            lane.run_with_cancellation("workspace capture", CancellationToken::new(), move |_| {
                // Both workers belong to this read. Offer the first branch
                // any pending work while it waits for the other branch.
                let barrier = std::sync::Barrier::new(2);
                let (release, other) = std::sync::mpsc::channel::<()>();
                let first = &barrier;
                let second = &barrier;
                rayon::join(
                    move || {
                        first.wait();
                        ready.send(()).expect("reader started");
                        queued.recv().expect("check queued");
                        assert_eq!(rayon::yield_now(), Some(rayon::Yield::Idle));
                        drop(release);
                    },
                    move || {
                        second.wait();
                        let _ = other.recv();
                    },
                );
                let index = current.reads.workspace_index();
                let configuration = &current.configuration;
                let (tree, _) = rift_index::capture_changes_with_languages_cancellable(
                    &root,
                    configuration.index_limits(limits)?,
                    &configuration.source_visibility(),
                    (
                        &configuration.text_inclusion(),
                        &configuration.language_file_selections(),
                    ),
                    (index, &LastCapture::default()),
                    &|| false,
                )?;
                assert!(tree.is_current());
                assert!(!index.symbols("current")?.is_empty());
                Ok(index.source_matches("current", 1)?.remove(0).2)
            })
            .await
        });
        held.await?;
        let publication = context.published.write().await;
        let comparison = Comparison::default();
        let mut check = std::pin::pin!(comparison.found(&context));
        tokio::select! {
            biased;
            _ = &mut check => return Err("the publication is held".into()),
            () = tokio::task::yield_now() => {}
        }
        assert_eq!(context.lanes.validation.operations.available_permits(), 0);
        let comparing = context.lanes.gate.comparing();
        start.send(())?;
        let source = tokio::time::timeout(Duration::from_secs(2), read).await???;
        assert_eq!(source.trim(), "pub fn current() {}");
        std::fs::write(directory.path().join("missed.rs"), "pub fn missed() {}\n")?;
        drop(publication);
        drop(comparing);
        assert!(check.await?.paths.contains(&ProjectPath::new("missed.rs")?));
        Ok(())
    }

    #[test]
    fn a_check_inside_a_read_leaves_the_pause_budget_for_later() {
        let gate = CollectionGate::new(None);
        let _request = gate.reading();
        let _comparison = gate.comparing();
        let pause = CheckPause {
            gate: &gate,
            can_pause: true,
            yielded: AtomicBool::new(false),
            cancellation: &CancellationToken::new(),
        };
        assert!(pause.is_cancelled());
        assert!(pause.yielded.load(Ordering::Relaxed));
        assert!(!pause.cancellation.is_cancelled());
    }

    #[test]
    fn validation_can_run_another_part_of_itself_while_yielding() {
        let gate = CollectionGate::new(None);
        let comparison = gate.comparing();
        let pause = CheckPause {
            gate: &gate,
            can_pause: true,
            yielded: AtomicBool::new(false),
            cancellation: &CancellationToken::new(),
        };
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .expect("one worker");
        pool.scope(|scope| {
            scope.spawn(|_| assert!(pause.is_cancelled()));
            assert!(pause.is_cancelled());
            drop(comparison);
            assert_eq!(rayon::yield_now(), Some(rayon::Yield::Executed));
        });
        assert!(!pause.cancellation.is_cancelled());
    }

    #[test]
    fn all_parts_of_a_check_give_way_together() {
        let gate = CollectionGate::new(None);
        let pause = CheckPause {
            gate: &gate,
            can_pause: true,
            yielded: AtomicBool::new(false),
            cancellation: &CancellationToken::new(),
        };
        let comparison = gate.comparing();
        rayon::join(
            || assert!(pause.is_cancelled()),
            || assert!(pause.is_cancelled()),
        );
        drop(comparison);
        assert!(pause.is_cancelled());
        assert!(!pause.cancellation.is_cancelled());
    }

    #[tokio::test]
    async fn a_check_gives_way_under_pressure_until_its_pause_budget_ends() -> TestResult {
        let gate = CollectionGate::new(None).with_memory(1);
        let _validation = gate.memory.admit(1, false).await?;
        let _request = gate.memory.admit(1, false).await?;
        let _comparison = gate.comparing();
        assert!(gate.memory.under_pressure());
        for can_pause in [true, false] {
            let pause = CheckPause {
                gate: &gate,
                can_pause,
                yielded: AtomicBool::new(false),
                cancellation: &CancellationToken::new(),
            };
            assert_eq!(pause.is_cancelled(), can_pause);
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_full_check_under_pressure_leaves_room_for_source_edges() -> TestResult {
        use futures_util::FutureExt as _;

        let directory = pinned_workspace()?;
        let root = directory.path();
        std::fs::write(root.join("lib.rs"), "pub fn current() {}\n")?;
        let (context, _invalidations) = stable_context(root)?;
        let lanes = &context.lanes;
        let _full = lanes.memory.admit(lanes.memory.limit(), false).await?;
        let current = context.published.read().await.snapshot().0;
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, held) = std::sync::mpsc::channel::<()>();
        lanes.validation.rayon_pool.spawn(move || {
            let _ = started.send(());
            let _ = held.recv();
        });
        ready.await?;

        // Keep the check admitted while the worker is held. Even a check
        // that cannot pause again must let the read reach its worker.
        let publication = context.published.write().await;
        let comparison = Comparison {
            pause_max: Duration::ZERO,
            ..Comparison::default()
        };
        let mut check = std::pin::pin!(comparison.found(&context));
        assert!(check.as_mut().now_or_never().is_none());
        assert_eq!(lanes.validation.operations.available_permits(), 0);
        assert!(lanes.memory.under_pressure());
        let mut read = std::pin::pin!(
            lanes
                .read
                .run_large_while_awaited("edge publications", move |_| Ok(current
                    .reads
                    .workspace_index()
                    .symbols("current")?
                    .len()))
        );
        assert!(read.as_mut().now_or_never().is_none());
        assert_eq!(
            lanes.read.operations.available_permits(),
            0,
            "source edges are waiting for the check's memory"
        );
        std::fs::write(root.join("missed.rs"), "pub fn missed() {}\n")?;
        release.send(())?;
        assert_eq!(read.await?, 1);
        drop(publication);
        assert!(check.await?.paths.contains(&ProjectPath::new("missed.rs")?));
        Ok(())
    }

    fn denied(_: &Path) -> std::io::Result<()> {
        Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
    }

    /// A lock in deletion on Windows answers access denied, then leaves its directory:
    /// that answer is an absent lock, decided by one listing.
    #[test]
    fn an_access_denied_lock_whose_name_left_its_directory_is_absent() {
        let mut listings = 0;
        let present = lock_presence(Path::new("/repository/.git/index.lock"), denied, |_| {
            listings += 1;
            Ok(false)
        });
        assert_eq!(present.ok(), Some(None));
        assert_eq!(listings, 1);
    }

    #[test]
    fn an_access_denied_lock_still_listed_or_unlisted_is_an_unavailable_read() {
        let path = Path::new("/repository/.git/index.lock");
        let listed = lock_presence(path, denied, |_| Ok(true)).expect_err("still listed");
        assert_eq!(listed.slug(), errors::server::read_unavailable::SLUG);
        let unreadable = lock_presence(path, denied, |_| {
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        })
        .expect_err("the directory is unreadable");
        assert_eq!(unreadable.slug(), errors::server::read_unavailable::SLUG);
    }

    #[test]
    fn a_read_lock_stat_and_a_missing_one_absent_without_a_listing() {
        let path = Path::new("/repository/.git/index.lock");
        let unlisted = |_: &Path| -> std::io::Result<bool> { panic!("no listing") };
        assert_eq!(
            lock_presence(path, |_| Ok(()), unlisted).ok(),
            Some(Some(()))
        );
        assert_eq!(
            lock_presence(
                path,
                |_| Err::<(), _>(std::io::Error::from(std::io::ErrorKind::NotFound)),
                unlisted
            )
            .ok(),
            Some(None)
        );
    }

    #[test]
    fn the_listing_finds_a_name_in_its_directory() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let lock = directory.path().join("index.lock");
        assert!(!listed_in_directory(&lock)?);
        std::fs::write(&lock, "")?;
        assert!(listed_in_directory(&lock)?);
        Ok(())
    }

    impl BackgroundValidation {
        /// Runs one check to its end.
        async fn validate(&mut self, context: &IndexSupervisorContext) -> Result<(), RiftError> {
            self.comparison
                .check(context)
                .await
                .map_err(|failure| *failure.error)
        }
    }

    impl Comparison {
        /// What one comparison found.
        async fn found(&self, context: &IndexSupervisorContext) -> Result<Found, RiftError> {
            self.compare(context)
                .await
                .map_err(|failure| *failure.error)
        }
    }

    fn stable_context(
        root: &std::path::Path,
    ) -> Result<(IndexSupervisorContext, mpsc::Receiver<()>), Box<dyn std::error::Error>> {
        stable_context_with_limits(root, rift_index::WorkspaceIndexLimits::default())
    }

    fn stable_context_with_limits(
        root: &std::path::Path,
        limits: rift_index::WorkspaceIndexLimits,
    ) -> Result<(IndexSupervisorContext, mpsc::Receiver<()>), Box<dyn std::error::Error>> {
        let super::super::WorkspaceCandidate::Stable {
            published: current, ..
        } = super::super::build_workspace_candidate(
            root,
            limits,
            &super::super::RebuildRequest::initial(0),
        )?
        else {
            return Err("stable fixture required".into());
        };
        let (validation, invalidations) = super::super::IndexValidation::new(limits.files_max());
        Ok((
            IndexSupervisorContext {
                context_reader: crate::validation::workspace_context_reader(),
                peers: None,
                root: root.to_path_buf(),
                limits,
                published: Arc::new(tokio::sync::RwLock::new(super::super::IndexState {
                    current,
                    failure: None,
                })),
                validation,
                lanes: crate::blocking::WorkerLanes::isolated(1),
                population: None,
                lexical: None,
            },
            invalidations,
        ))
    }

    #[tokio::test(start_paused = true)]
    async fn missing_events_reach_validation_deadline() {
        let configuration = ServerConfiguration::default();
        let mut background = BackgroundValidation::new(&configuration);
        let (_sender, mut receiver) = mpsc::channel(1);
        assert_eq!(
            background
                .next(&mut receiver, &CancellationToken::new())
                .await,
            Some(Trigger::Validation)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn continuous_events_cannot_postpone_validation_and_cancellation_wins() {
        let mut background = BackgroundValidation::new(&ServerConfiguration::default());
        let (sender, mut receiver) = mpsc::channel(1);
        let cancellation = CancellationToken::new();
        for _ in 0..30 {
            sender
                .try_send(())
                .expect("one event fits the drained channel");
            assert_eq!(
                background.next(&mut receiver, &cancellation).await,
                Some(Trigger::Filesystem)
            );
            tokio::time::advance(Duration::from_secs(1)).await;
        }
        sender
            .try_send(())
            .expect("one event fits the drained channel");
        assert_eq!(
            background.next(&mut receiver, &cancellation).await,
            Some(Trigger::Validation)
        );
        cancellation.cancel();
        assert_eq!(background.next(&mut receiver, &cancellation).await, None);
    }

    /// Another interval counts from the turn that takes it over, and an equal one leaves the
    /// deadline where it was.
    #[tokio::test(start_paused = true)]
    async fn another_validation_interval_moves_the_deadline() {
        let started = ServerConfiguration::default();
        let mut background = BackgroundValidation::new(&started);
        let deadline = background.deadline;
        tokio::time::advance(Duration::from_secs(5)).await;

        background.follow(&started);
        assert_eq!(background.deadline, deadline, "an equal interval");

        let edited = ServerConfiguration {
            validation_interval: rift_protocol::configuration::Duration::from_millis(1_000),
            ..started
        };
        background.follow(&edited);
        assert_eq!(background.deadline, Instant::now() + Duration::from_secs(1));
    }

    /// A check owed while another runs starts right after it, and is owed once.
    #[tokio::test(start_paused = true)]
    async fn an_owed_check_follows_the_one_that_runs() {
        let (sender, mut receiver) = mpsc::channel(1);
        let cancellation = CancellationToken::new();
        let mut background = BackgroundValidation::new(&ServerConfiguration::default());
        assert_eq!(background.trigger_now(), Trigger::Filesystem);
        let (end, ended) = tokio::sync::oneshot::channel::<()>();
        background.running = Some(tokio::spawn(async move {
            let _ = ended.await;
        }));
        background.owe();
        assert_eq!(background.trigger_now(), Trigger::Filesystem, "one runs");
        end.send(()).expect("the check that runs waits for its end");
        while !background
            .running
            .as_ref()
            .is_some_and(JoinHandle::is_finished)
        {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            background.trigger_now(),
            Trigger::Validation,
            "an immediate turn collects the finished check"
        );
        assert!(background.running.is_none());
        sender.try_send(()).expect("an event waits");
        let started = Instant::now();
        assert_eq!(
            background.next(&mut receiver, &cancellation).await,
            Some(Trigger::Validation)
        );
        assert!(started.elapsed() < background.interval, "no interval");
        assert_eq!(background.trigger_now(), Trigger::Validation);
    }

    /// Waits until the publication in force declares `name`.
    async fn declares(
        published: &tokio::sync::RwLock<super::super::IndexState>,
        validation: &super::super::IndexValidation,
        name: &str,
    ) -> Result<Arc<PublishedWorkspace>, Box<dyn std::error::Error>> {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let changed = validation.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                let current = published.read().await.snapshot().0;
                if !current.reads.workspace_index().symbols(name)?.is_empty() {
                    return Ok(current);
                }
                changed.await;
            }
        })
        .await?
    }

    #[tokio::test]
    async fn a_watch_gap_publishes_named_files_before_the_full_check() -> TestResult {
        edit_beside_gap(false).await
    }

    #[tokio::test]
    async fn a_burst_of_pathless_gaps_keeps_the_edit_ahead_of_the_full_check() -> TestResult {
        edit_beside_gap(true).await
    }

    async fn edit_beside_gap(pathless: bool) -> TestResult {
        let directory = pinned_workspace()?;
        let root = directory.path().canonicalize()?;
        let source = root.join("lib.rs");
        std::fs::write(&source, "pub fn old() {}\n")?;
        let (context, invalidations) = stable_context(&root)?;
        let published = Arc::clone(&context.published);
        let validation = Arc::clone(&context.validation);
        validation.install_publication(&published.read().await.snapshot().0);
        let held = Arc::clone(&context.lanes.validation.operations)
            .acquire_owned()
            .await?;
        let watcher = super::super::unwatched(&root, &validation)?;
        let roots = super::super::WatchRoots::resolve(&root)?;
        std::fs::write(root.join("missed.rs"), "pub fn missed() {}\n")?;
        std::fs::write(&source, "pub fn edited() {}\n")?;
        let event = notify::Event::new(notify::EventKind::Other);
        let gap = event.clone().set_flag(notify::event::Flag::Rescan);
        if pathless {
            for _ in 0..10_000 {
                super::super::report_watch_outcome(&roots, &validation, Ok(gap.clone()));
            }
            assert_eq!(validation.observed_epoch(), 0);
            super::super::report_watch_outcome(&roots, &validation, Ok(event.add_path(source)));
        } else {
            let named = gap.add_path(root.clone()).add_path(source);
            super::super::report_watch_outcome(&roots, &validation, Ok(named));
            assert_eq!(validation.discovery_epoch(), 0, "a gap forced discovery");
        }
        let supervisor = tokio::spawn(super::super::run_index_supervisor(
            watcher,
            invalidations,
            context,
        ));
        let current = declares(&published, &validation, "edited").await?;
        assert!(
            current
                .reads
                .workspace_index()
                .symbols("missed")?
                .is_empty()
        );
        drop(held);
        let recovered = declares(&published, &validation, "missed").await?;
        assert_eq!(
            recovered.reads.workspace_index().symbols("edited")?.len(),
            1
        );
        validation.cancellation.cancel();
        supervisor.await?;
        Ok(())
    }

    /// A check that gives way keeps no edit waiting, also in a process with one
    /// collection worker. The file no event named is published once the check goes on, and
    /// the edit published meanwhile is not named again.
    #[tokio::test]
    async fn an_edit_during_a_check_publishes_before_the_check_ends()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        std::fs::write(
            root.join("rift.toml"),
            "[server]\nvalidation_interval = \"1s\"\n",
        )?;
        std::fs::write(root.join("lib.rs"), "pub fn old() {}\n")?;
        let (context, invalidations) = stable_context(root)?;
        let published = Arc::clone(&context.published);
        let validation = Arc::clone(&context.validation);
        let lane = context.lanes.validation.clone();
        let gate = context.lanes.gate.clone();
        let release = context.lanes.gate.comparing();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let captures = Arc::clone(&asked);
        let watcher = super::super::unwatched(root, &validation)?;
        let supervisor = tokio::spawn(super::super::run_index_supervisor_with(
            watcher,
            invalidations,
            context,
            move |root: &std::path::Path,
                  limits: rift_index::WorkspaceIndexLimits,
                  request: &super::super::RebuildRequest| {
                captures
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(
                        request
                            .work
                            .paths()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>(),
                    );
                super::super::build_workspace_candidate(root, limits, request)
            },
        ));
        tokio::time::timeout(Duration::from_secs(10), async {
            while !gate.waiting_for_calm() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;

        std::fs::write(root.join("missed.rs"), "pub fn missed() {}\n")?;
        std::fs::write(root.join("lib.rs"), "pub fn edited() {}\n")?;
        validation.observe_paths([ProjectPath::new("lib.rs")?])?;
        let current = declares(&published, &validation, "edited").await?;
        assert!(
            gate.waiting_for_calm(),
            "the edit is published while the check waits"
        );
        assert_eq!(lane.operations.available_permits(), 1);
        assert!(
            current
                .reads
                .workspace_index()
                .symbols("missed")?
                .is_empty(),
            "no event named the second file"
        );

        drop(release);
        declares(&published, &validation, "missed").await?;
        validation.cancellation.cancel();
        supervisor.await?;
        assert_eq!(
            *asked
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            [["lib.rs"], ["missed.rs"]]
        );
        Ok(())
    }

    /// A check waits for a rebuild and for a request that compares the tree, and reads the
    /// tree once they ended.
    #[tokio::test]
    async fn a_check_waits_for_an_edit_and_for_a_request_that_compares_the_tree()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = pinned_workspace()?;
        let root = directory.path();
        std::fs::write(root.join("lib.rs"), "pub fn old() {}\n")?;
        let (context, _invalidations) = stable_context(root)?;
        let gate = context.lanes.gate.clone();
        let comparison = Comparison {
            pause_max: Duration::from_secs(60),
            ..Comparison::default()
        };
        for name in ["edited.rs", "read.rs"] {
            let urgent = if name == "edited.rs" {
                gate.rebuilding()
            } else {
                gate.comparing()
            };
            let mut found = std::pin::pin!(comparison.found(&context));
            tokio::select! {
                _ = &mut found => return Err("the check must wait".into()),
                () = tokio::time::sleep(Duration::from_millis(300)) => {}
            }
            // Written while the check waits, so only a check that reads the tree later finds it.
            std::fs::write(root.join(name), "pub fn missed() {}\n")?;
            drop(urgent);
            let found = tokio::time::timeout(Duration::from_secs(10), found).await??;
            assert!(found.paths.contains(&ProjectPath::new(name)?));
        }
        Ok(())
    }

    /// The trees of large sources are made once, after the first complete publication, and not
    /// while an edit is rebuilt.
    #[tokio::test]
    async fn large_sources_are_parsed_ahead_once_no_edit_is_rebuilt()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = pinned_workspace()?;
        let root = directory.path();
        let line = "// A long line of light, seen from the shore.\n";
        std::fs::write(root.join("large.rs"), line.repeat((300 << 10) / line.len()))?;
        let (context, _invalidations) = stable_context(root)?;
        let (current, _) = context.published.read().await.snapshot();
        let path = ProjectPath::new("large.rs")?;
        let large = current.reads.workspace_index().large_sources();
        assert_eq!(large, std::slice::from_ref(&path));
        let mut background = BackgroundValidation::new(&ServerConfiguration::default());

        let edit = context.lanes.gate.rebuilding();
        background.hold_large_sources(&context).await;
        assert!(background.holds_ahead);
        let mut held = std::pin::pin!(hold_ahead(&context));
        tokio::select! {
            () = &mut held => return Err("the parse must wait".into()),
            () = tokio::time::sleep(Duration::from_millis(300)) => {}
        }
        drop(edit);
        tokio::time::timeout(Duration::from_secs(10), held).await?;
        assert!(
            !current.reads.workspace_index().hold_ahead(&path),
            "its tree is held"
        );
        Ok(())
    }

    /// One rebuild that never ends stands for edits that follow each other without a gap.
    #[tokio::test]
    async fn a_check_ends_during_an_endless_series_of_edits()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = pinned_workspace()?;
        let root = directory.path();
        std::fs::write(root.join("lib.rs"), "pub fn old() {}\n")?;
        let (context, _invalidations) = stable_context(root)?;
        std::fs::write(root.join("missed.rs"), "pub fn missed() {}\n")?;
        let mut comparison = Comparison::default();
        assert_eq!(comparison.pause_max, Duration::from_secs(10));
        comparison.pause_max = Duration::from_millis(100);
        let _edit = context.lanes.gate.rebuilding();

        let started = std::time::Instant::now();
        let found =
            tokio::time::timeout(Duration::from_secs(10), comparison.found(&context)).await??;

        assert!(found.paths.contains(&ProjectPath::new("missed.rs")?));
        assert!(
            started.elapsed() >= comparison.pause_max,
            "the check gives way first"
        );
        Ok(())
    }

    /// A failed check is recorded as the failure of the index. It is only logged when an edit
    /// was owed as the check started, or was observed before the failure could be recorded.
    #[tokio::test]
    async fn a_failed_check_is_recorded_only_while_no_edit_is_owed()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        std::fs::write(root.join("rift.toml"), "[source]\nfiles = 1000\n")?;
        std::fs::write(root.join("lib.rs"), "pub fn old() {}\n")?;
        let (context, _invalidations) = stable_context(root)?;
        // More files than the configuration accepts refuse every check.
        let excess: Vec<_> = (0..1000)
            .map(|index| root.join(format!("added-{index}.rs")))
            .collect();
        let exceed = || {
            excess
                .iter()
                .try_for_each(|path| std::fs::write(path, "pub fn added() {}\n"))
        };
        let mut background = BackgroundValidation::new(&ServerConfiguration::default());

        exceed()?;
        background.begin(&context);
        background.running.take().ok_or("a check runs")?.await?;
        let recorded = context.published.write().await.failure.take();
        let (epoch, error) = recorded.ok_or("the failure is recorded")?;
        assert_eq!(epoch, 0);
        assert_eq!(error.slug(), errors::index::workspace_too_many_files::SLUG);

        let failure = background
            .comparison
            .check(&context)
            .await
            .expect_err("excess source must refuse the check");
        for path in &excess {
            std::fs::remove_file(path)?;
        }
        std::fs::write(root.join("lib.rs"), "pub fn edited() {}\n")?;
        publish_edit(&context, "lib.rs").await?;
        failure.publish(&context).await;
        assert!(
            context.published.read().await.failure.is_none(),
            "an edit was published after the check started"
        );

        exceed()?;
        context
            .validation
            .observe_paths([ProjectPath::new("lib.rs")?])?;
        background.begin(&context);
        background.running.take().ok_or("a check runs")?.await?;
        assert!(
            context.published.read().await.failure.is_none(),
            "the rebuild of the owed edit answers"
        );
        Ok(())
    }

    /// What a check found under a configuration replaced meanwhile is not owed.
    #[tokio::test]
    async fn a_check_owes_nothing_once_its_configuration_is_replaced()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = pinned_workspace()?;
        let root = directory.path();
        std::fs::write(root.join("lib.rs"), "pub fn old() {}\n")?;
        let (context, _invalidations) = stable_context(root)?;
        std::fs::write(root.join("lib.rs"), "pub fn edited() {}\n")?;
        let comparison = Comparison::default();
        let found = comparison.found(&context).await?;
        let discarded = comparison.found(&context).await?;

        let mut configuration = std::fs::read_to_string(root.join("rift.toml"))?;
        configuration.push_str("files = 2000\n");
        std::fs::write(root.join("rift.toml"), configuration)?;
        context.validation.observe_whole_workspace()?;
        publish_owed(&context).await?;
        let current = context.published.read().await.snapshot().0;
        assert!(found.owed(&current).is_none());
        comparison.report(&context, discarded).await?;
        assert_eq!(context.validation.observed_epoch(), current.epoch);
        assert!(
            futures_util::FutureExt::now_or_never(context.validation.check_requested.notified())
                .is_some()
        );
        Ok(())
    }

    /// Publishes `path` as the rebuild of its event does.
    async fn publish_edit(
        context: &IndexSupervisorContext,
        path: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        context
            .validation
            .observe_paths([ProjectPath::new(path)?])?;
        publish_owed(context).await
    }

    /// Publishes the rebuild the observations so far owe.
    async fn publish_owed(
        context: &IndexSupervisorContext,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let request = context.validation.take_pending();
        let outcome =
            super::super::rebuild_workspace(context, request, super::super::workspace_capture())
                .await?;
        assert_eq!(outcome, super::super::RebuildOutcome::Published);
        Ok(())
    }

    /// What a publication made during the check already holds is thrown away; a change it
    /// did not read stays owed.
    #[tokio::test]
    async fn a_check_owes_only_what_no_later_publication_holds()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = pinned_workspace()?;
        let root = directory.path();
        std::fs::write(root.join("lib.rs"), "pub fn old() {}\n")?;
        let (context, _invalidations) = stable_context(root)?;
        let comparison = Comparison::default();
        std::fs::write(root.join("lib.rs"), "pub fn edited() {}\n")?;
        std::fs::write(root.join("missed.rs"), "pub fn missed() {}\n")?;
        let found = comparison.found(&context).await?;
        let outdated = comparison.found(&context).await?;

        publish_edit(&context, "lib.rs").await?;
        comparison.report(&context, found).await?;
        let pending = context.validation.take_pending();
        assert!(!pending.work.covers_whole_workspace());
        assert_eq!(
            pending
                .work
                .paths()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["missed.rs"]
        );

        publish_edit(&context, "missed.rs").await?;
        let epoch = context.validation.observed_epoch();
        comparison.report(&context, outdated).await?;
        assert_eq!(
            context.validation.observed_epoch(),
            epoch,
            "every file the check found is published"
        );
        Ok(())
    }

    /// A file an ignore file no longer hides is reached by no rebuild that names it. The
    /// check still asks for the whole workspace after an edit of another file was published.
    #[tokio::test]
    async fn a_check_owes_the_whole_workspace_past_an_edit_of_another_file()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = pinned_workspace()?;
        let root = directory.path();
        std::fs::write(root.join(".gitignore"), "hidden.rs\n")?;
        std::fs::write(root.join("hidden.rs"), "pub fn hidden() {}\n")?;
        std::fs::write(root.join("lib.rs"), "pub fn old() {}\n")?;
        let (context, _invalidations) = stable_context(root)?;
        let comparison = Comparison::default();
        std::fs::write(root.join(".gitignore"), "other.rs\n")?;
        let found = comparison.found(&context).await?;

        std::fs::write(root.join("lib.rs"), "pub fn edited() {}\n")?;
        publish_edit(&context, "lib.rs").await?;
        comparison.report(&context, found).await?;
        assert!(
            context
                .validation
                .take_pending()
                .work
                .covers_whole_workspace()
        );
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn held_lock_defers_and_retained_lock_no_longer_counts()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let lock = directory.path().join("index.lock");
        let sight = || lock_stat(&lock).map(LockSight::Held);
        std::fs::write(&lock, "")?;
        let mut hold = VersionControlHold::new(None, &ServerConfiguration::default());
        let now = Instant::now();
        assert_eq!(
            hold.decision(sight()?, now),
            HoldDecision::WaitUntil(now + Duration::from_secs(3))
        );
        for seconds in [3, 30] {
            tokio::time::advance(Duration::from_secs(seconds)).await;
            assert_eq!(
                hold.decision(sight()?, Instant::now()),
                HoldDecision::Expired,
                "after {seconds} more seconds"
            );
        }
        // Another Git command took the lock, and nobody looked in between.
        std::fs::remove_file(&lock)?;
        std::fs::write(&lock, "another lock")?;
        assert!(matches!(
            hold.decision(sight()?, Instant::now()),
            HoldDecision::WaitUntil(_)
        ));
        assert_eq!(
            hold.decision(LockSight::Absent, Instant::now()),
            HoldDecision::Proceed
        );
        assert!(matches!(
            hold.decision(sight()?, Instant::now()),
            HoldDecision::WaitUntil(_)
        ));
        Ok(())
    }

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    /// A hold that sees a lock file of `length` bytes from `now` on.
    fn hold_under(length: u64, now: Instant) -> TestResult<VersionControlHold> {
        let directory = tempfile::tempdir()?;
        let lock = directory.path().join("index.lock");
        std::fs::File::create(&lock)?.set_len(length)?;
        let mut hold = VersionControlHold::new(None, &ServerConfiguration::default());
        let decision = hold.decision(LockSight::Held(lock_stat(&lock)?), now);
        assert_eq!(decision, HoldDecision::WaitUntil(now + hold.timeout));
        Ok(hold)
    }

    /// Files of a checkout hold reads until none came for the whole budget.
    #[test]
    fn a_checkout_under_an_empty_lock_renews_its_budget() -> TestResult {
        let mut now = Instant::now();
        let mut hold = hold_under(0, now)?;
        let sight = LockSight::Held(hold.seen);
        for _batch in 0..3 {
            now += hold.timeout.saturating_sub(Duration::from_millis(1));
            assert!(hold.note_files(true, now));
            let end = now + hold.timeout;
            assert_eq!(hold.decision(sight, now), HoldDecision::WaitUntil(end));
            let last = end - Duration::from_millis(1);
            assert_eq!(hold.git_writes(last), GitWrites::Checkout);
            assert_eq!(hold.git_writes(end), GitWrites::Over);
        }
        assert_eq!(hold.decision(LockSight::Absent, now), HoldDecision::Proceed);
        assert_eq!(hold.git_writes(now), GitWrites::Over, "the command ended");
        Ok(())
    }

    /// Saved files hold reads for one second under one lock, however many are saved, and renew
    /// no budget.
    #[test]
    fn saves_under_an_empty_lock_hold_reads_once() -> TestResult {
        let start = Instant::now();
        let mut hold = hold_under(0, start)?;
        let sight = LockSight::Held(hold.seen);
        let end = start + READS_HELD_MAX;
        for part in [0, 5, 9, 11, 19] {
            let now = start + READS_HELD_MAX * part / 10;
            assert!(hold.note_files(false, now), "the file is rebuilt at once");
            let expected = if now < end {
                GitWrites::Until(end)
            } else {
                GitWrites::Over
            };
            assert_eq!(hold.git_writes(now), expected, "{part}");
            assert_eq!(hold.git_writes(end), GitWrites::Over, "{part}");
            let budget = start + hold.timeout;
            assert_eq!(hold.decision(sight, now), HoldDecision::WaitUntil(budget));
        }
        Ok(())
    }

    /// The hold of a saved file ends by the clock. The supervisor, which notes the end of every
    /// other one, can still be rebuilding the file then.
    #[tokio::test(start_paused = true)]
    async fn the_hold_of_a_saved_file_ends_before_its_rebuild_does() -> TestResult {
        let directory = pinned_workspace()?;
        let (context, _invalidations) = stable_context(directory.path())?;
        let validation = &context.validation;
        let start = Instant::now();
        let mut hold = hold_under(0, start)?;
        assert!(hold.note_files(false, start));
        validation.note_git_writes(hold.git_writes(start));
        assert!(validation.git_writes().is_some());

        // Nobody notes the end.
        let ended = tokio::time::timeout(READS_HELD_MAX * 10, validation.git_ended());
        assert!(ended.await?, "the read waited");
        assert_eq!(validation.git_writes(), None);
        Ok(())
    }

    /// A lock nobody releases is named once as left over, however often it is met. The next
    /// lock file is another one.
    #[tokio::test]
    async fn a_lock_that_looks_left_over_is_named_once() -> TestResult {
        let directory = pinned_workspace()?;
        let (context, _invalidations) = stable_context(directory.path())?;
        let lock = directory.path().join("index.lock");
        let mut hold = VersionControlHold::new(Some(lock.clone()), &ServerConfiguration::default());
        hold.timeout = Duration::from_millis(1);
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        for text in ["", "another lock"] {
            std::fs::write(&lock, text)?;
            for _turn in 0..3 {
                assert!(hold.wait(&context).await?, "the turn runs beside the lock");
            }
        }
        drop(recorder);

        let records = drain.queued_records();
        let named = records
            .iter()
            .filter(|record| record.message().contains("looks left over"))
            .collect::<Vec<_>>();
        assert_eq!(named.len(), 2, "{records:?}");
        for record in named {
            assert_eq!(record.level(), "warn");
            let fields: serde_json::Value = serde_json::from_str(record.fields())?;
            assert_eq!(fields["path"], lock.display().to_string());
        }
        Ok(())
    }

    /// Under a lock that no longer counts a save waits for nothing. A checkout that goes on
    /// holds reads again, until none of its files came for one second. Files saved together look
    /// like one, so no read waits longer than the timeout for their rebuild.
    #[test]
    fn a_checkout_that_goes_on_under_an_expired_lock_holds_reads() -> TestResult {
        let mut now = Instant::now();
        let mut hold = hold_under(0, now)?;
        let sight = LockSight::Held(hold.seen);
        now += hold.timeout;
        assert_eq!(hold.decision(sight, now), HoldDecision::Expired);
        hold.expire(Path::new("index.lock"));
        assert!(!hold.note_files(false, now), "the whole turn runs");
        assert_eq!(hold.git_writes(now), GitWrites::Over);

        for _batch in 0..3 {
            let budget = GitWrites::Until(now + hold.timeout);
            assert!(hold.note_files(true, now));
            let end = now + READS_HELD_MAX;
            assert_eq!(hold.decision(sight, now), HoldDecision::WaitUntil(end));
            now = end - Duration::from_millis(1);
            assert!(hold.note_files(false, now), "the checkout is not over");
            assert_eq!(hold.git_writes(now), budget);
            assert_eq!(
                hold.git_writes(end),
                GitWrites::Over,
                "a save renews nothing"
            );
        }
        now += Duration::from_millis(1);
        assert_eq!(hold.decision(sight, now), HoldDecision::Expired);
        Ok(())
    }

    /// Two files written since the lock was made are a checkout. A file written before it is
    /// not of it, and neither is what an editor removed beside the one file it saved.
    #[test]
    fn files_written_since_the_lock_was_made_are_a_checkout() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let lock = root.join("index.lock");
        std::fs::write(&lock, "")?;
        let lock = lock_stat(&lock)?.ok_or("the lock")?;
        let before = lock.modified.ok_or("a time")? - Duration::from_secs(1);
        for name in ["one.rs", "two.rs", "early.rs"] {
            std::fs::write(root.join(name), "pub fn part() {}\n")?;
        }
        let early = std::fs::File::options()
            .write(true)
            .open(root.join("early.rs"))?;
        early.set_modified(before)?;
        for (names, expected) in [
            (["one.rs", "two.rs"], true),
            (["one.rs", "early.rs"], false),
            (["one.rs", "removed.rs"], true),
            (["one.rs", "one.rs.tmp"], false),
        ] {
            let files = names.map(ProjectPath::new);
            let files = files.into_iter().collect::<Result<Vec<_>, _>>()?;
            let is_indexed = |path: &ProjectPath| path.as_str() == "removed.rs";
            let answer = are_of_a_checkout((root, &lock), &files, is_indexed);
            assert_eq!(answer, expected, "{names:?}");
        }
        Ok(())
    }

    /// Two files written under the lock are rebuilt at once either way. Reads wait while the
    /// lock is empty; a lock with the new index in it is of a command past its last file.
    #[tokio::test]
    async fn a_filled_lock_holds_no_read() -> TestResult {
        for (text, is_held) in [("", true), ("the new index", false)] {
            let directory = pinned_workspace()?;
            let root = directory.path();
            let (context, _invalidations) = stable_context(root)?;
            let lock = root.join("index.lock");
            std::fs::write(&lock, text)?;
            let names = ["one.rs", "two.rs"].map(ProjectPath::new);
            let files = names.into_iter().collect::<Result<Vec<_>, _>>()?;
            for file in &files {
                std::fs::write(root.join(file.as_str()), "pub fn part() {}\n")?;
            }
            let mut hold = VersionControlHold::new(Some(lock), &ServerConfiguration::default());
            hold.timeout = Duration::from_secs(60);
            let end = hold.wait_or_named(&context, || files.clone()).await?;
            assert_eq!(end, LockWait::Named, "{text}");
            let writes = is_held.then_some(GitWrites::Checkout);
            assert_eq!(context.validation.git_writes(), writes, "{text}");
        }
        Ok(())
    }

    /// Git writes one file after each look of a wait whose budget is one millisecond. The
    /// first build waits for the last file, though files are named, and then passes the lock,
    /// which a Git command that died leaves too.
    #[tokio::test]
    async fn the_first_build_waits_while_git_writes_the_checkout()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = pinned_workspace()?;
        let root = directory.path();
        let files = [0, 1, 2, 3].map(|number| root.join(format!("part{number}.rs")));
        rift_history::fixture::init(root);
        for file in &files {
            std::fs::write(file, "pub fn part() {}\n")?;
        }
        rift_history::fixture::commit_all(root, "add the parts");
        for file in &files {
            std::fs::remove_file(file)?;
        }
        let lock = rift_history::Repository::open(root)?.index_lock_path();
        std::fs::write(&lock, "")?;
        let (context, _invalidations) = initial_preparation_context(root)?;
        let mut hold = VersionControlHold::new(Some(lock.clone()), &ServerConfiguration::default());
        hold.timeout = Duration::from_millis(1);
        let written = std::sync::atomic::AtomicUsize::new(0);
        let part = ProjectPath::new("part0.rs")?;
        let write_next = || {
            let next = written.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if let Some(file) = files.get(next) {
                std::fs::write(file, "pub fn part() {}\n").expect("Git writes the next part");
            }
            vec![part.clone()]
        };

        let end = hold.wait_or_named(&context, write_next).await?;

        assert_eq!(end, LockWait::Passed);
        let missing = files.iter().filter(|file| !file.exists()).count();
        assert_eq!(missing, 0, "the wait ended before the last file");
        assert!(lock.exists(), "a lock nobody releases is passed");
        Ok(())
    }

    /// A wait that finds the Git index lock present records one `Git index lock wait
    /// ended` with the outcome `ok` once the lock goes away; a wait that finds no lock
    /// records nothing.
    #[tokio::test]
    async fn a_wait_that_met_the_git_index_lock_records_its_end()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = pinned_workspace()?;
        std::fs::write(directory.path().join("lib.rs"), "pub fn old() {}\n")?;
        let (context, _invalidations) = stable_context(directory.path())?;
        let lock = directory.path().join("index.lock");
        let mut hold = VersionControlHold::new(Some(lock.clone()), &ServerConfiguration::default());
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;

        assert!(
            hold.wait(&context).await?,
            "an absent lock lets the turn run"
        );
        std::fs::write(&lock, "")?;
        let removal = {
            let lock = lock.clone();
            tokio::spawn(async move {
                tokio::time::sleep(INDEX_DEBOUNCE * 2).await;
                std::fs::remove_file(lock)
            })
        };
        assert!(
            hold.wait(&context).await?,
            "a removed lock lets the turn run"
        );
        removal.await??;
        drop(recorder);

        let records = drain.queued_records();
        let ended = records
            .iter()
            .filter(|record| record.message() == "Git index lock wait ended")
            .collect::<Vec<_>>();
        assert_eq!(
            ended.len(),
            1,
            "one record per wait that met the lock: {records:?}"
        );
        assert_eq!(ended[0].level(), "info");
        assert_eq!(ended[0].operation(), "index.lock");
        let fields: serde_json::Value = serde_json::from_str(ended[0].fields())?;
        assert_eq!(fields["outcome"], "ok");
        assert!(fields["elapsed_ms"].is_string(), "{fields}");
        Ok(())
    }

    /// One span closes for each stage of the visible-file capture that follows the
    /// indexed-file capture, so a validation's record says where its time went.
    #[test]
    fn validation_capture_closes_one_span_for_each_visible_stage()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        std::fs::write(directory.path().join("lib.rs"), "pub fn old() {}\n")?;
        std::fs::write(
            directory.path().join("opaque.unknown"),
            "unclassified bytes",
        )?;
        let configuration = super::super::ConfigurationState::accept(directory.path());
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let empty = rift_index::WorkspaceIndexPreparation::new(
            directory.path(),
            rift_index::WorkspaceIndexLimits::default(),
            &configuration.text_inclusion(),
            &configuration.language_file_selections(),
        )?
        .empty_snapshot()?;
        let (_indexed, visible, _next) = capture_visible_keys_with_languages_cancellable(
            directory.path(),
            configuration.index_limits(rift_index::WorkspaceIndexLimits::default())?,
            &configuration.source_visibility(),
            (
                &configuration.text_inclusion(),
                &configuration.language_file_selections(),
            ),
            (&empty, &LastCapture::default()),
            &|| false,
        )?;
        drop(recorder);
        assert_eq!(visible.len(), 2);
        let closed: Vec<String> = drain
            .queued_records()
            .iter()
            .filter(|record| record.fields().contains("\"span\":\"closed\""))
            .map(|record| record.message().to_owned())
            .collect();
        for stage in [
            "capture.source_policy",
            "capture.visible_paths",
            "capture.visible_read",
        ] {
            let count = closed.iter().filter(|name| *name == stage).count();
            assert_eq!(
                count, 1,
                "one closed span for the {stage} stage: {closed:?}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn background_capture_recovers_missing_events_and_leaves_unchanged_publication_alone()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = pinned_workspace()?;
        std::fs::write(directory.path().join("lib.rs"), "pub fn old() {}\n")?;
        let limits = rift_index::WorkspaceIndexLimits::default();
        let super::super::WorkspaceCandidate::Stable {
            published: current, ..
        } = super::super::build_workspace_candidate(
            directory.path(),
            limits,
            &super::super::RebuildRequest::initial(0),
        )?
        else {
            return Err("fixture configuration must remain stable".into());
        };
        let (validation, _invalidations) = super::super::IndexValidation::new(limits.files_max());
        let published = Arc::new(tokio::sync::RwLock::new(super::super::IndexState {
            current: Arc::clone(&current),
            failure: None,
        }));
        let context = IndexSupervisorContext {
            context_reader: crate::validation::workspace_context_reader(),
            peers: None,
            root: directory.path().to_path_buf(),
            limits,
            published,
            validation,
            lanes: crate::blocking::WorkerLanes::isolated(1),
            population: None,
            lexical: None,
        };
        let mut background = BackgroundValidation::new(&ServerConfiguration::default());
        background.validate(&context).await?;
        background.validate(&context).await?;
        assert_eq!(
            context.validation.observed_epoch(),
            0,
            "an unchanged validation queues no work"
        );
        assert!(
            Arc::ptr_eq(&context.published.read().await.snapshot().0, &current),
            "an unchanged validation keeps the same publication"
        );
        std::fs::write(directory.path().join("lib.rs"), "pub fn new() {}\n")?;
        std::fs::write(directory.path().join("added.rs"), "pub fn added() {}\n")?;
        background.validate(&context).await?;
        assert_eq!(
            context.validation.observed_epoch(),
            1,
            "a timer capture detects edits and additions without a watcher event"
        );
        let pending = context.validation.take_pending();
        assert!(
            !pending.work.covers_whole_workspace(),
            "ordinary missed edits and creates use incremental work"
        );
        assert_eq!(
            pending
                .work
                .paths()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["added.rs", "lib.rs"]
        );
        Ok(())
    }

    /// A committed file rewritten to the same length under its old modification time is found
    /// by its bytes where the platform keeps no status change time. The rebuild a validation
    /// asks for then reads it on every platform.
    #[tokio::test]
    async fn background_capture_takes_a_rewrite_that_keeps_length_and_time()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = pinned_workspace()?;
        let root = directory.path();
        let names = ["alpha", "maple", "cedar", "birch"].map(|name| format!("{name}.rs"));
        for name in &names {
            std::fs::write(root.join(name), "pub fn alpha() {}\n")?;
        }
        rift_history::fixture::init(root);
        rift_history::fixture::commit_settled(root, "add the sources", &names);
        let (context, _invalidations) = stable_context(root)?;
        let mut background = BackgroundValidation::new(&ServerConfiguration::default());

        let rewritten = root.join("alpha.rs");
        let modified = std::fs::metadata(&rewritten)?.modified()?;
        std::fs::write(&rewritten, "pub fn gamma() {}\n")?;
        std::fs::File::options()
            .write(true)
            .open(&rewritten)?
            .set_modified(modified)?;
        background.validate(&context).await?;

        let mut request = context.validation.take_pending();
        request.previous = Some(context.published.read().await.snapshot().0);
        let super::super::WorkspaceCandidate::Stable { published, .. } =
            super::super::build_workspace_candidate(root, context.limits, &request)?
        else {
            return Err("a rewritten file must publish".into());
        };
        let index = published.reads.workspace_index();
        assert!(!index.symbols("gamma")?.is_empty());
        Ok(())
    }

    /// A `src` import root the publication observed absent that appears without an event
    /// can change where the package's modules resolve, so background validation asks for a
    /// whole workspace rebuild; while it stays absent, validation queues nothing.
    #[tokio::test]
    async fn background_capture_rebuilds_the_workspace_when_an_import_root_appears()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = pinned_workspace()?;
        std::fs::create_dir(directory.path().join("beacon"))?;
        std::fs::write(
            directory.path().join("beacon/__init__.py"),
            "def serve():\n    return 1\n",
        )?;
        std::fs::write(
            directory.path().join("pyproject.toml"),
            "[build-system]\nrequires=['pdm-backend']\nbuild-backend='pdm.backend'\n",
        )?;
        let limits = rift_index::WorkspaceIndexLimits::default();
        let super::super::WorkspaceCandidate::Stable {
            published: current, ..
        } = super::super::build_workspace_candidate(
            directory.path(),
            limits,
            &super::super::RebuildRequest::initial(0),
        )?
        else {
            return Err("fixture configuration must remain stable".into());
        };
        let entry = rift_protocol::read::ProjectPath("src".to_owned());
        assert_eq!(current.reads.build_paths().get(&entry), Some(&None));
        let (validation, _invalidations) = super::super::IndexValidation::new(limits.files_max());
        let context = IndexSupervisorContext {
            context_reader: crate::validation::workspace_context_reader(),
            peers: None,
            root: directory.path().to_path_buf(),
            limits,
            published: Arc::new(tokio::sync::RwLock::new(super::super::IndexState {
                current,
                failure: None,
            })),
            validation,
            lanes: crate::blocking::WorkerLanes::isolated(1),
            population: None,
            lexical: None,
        };
        let mut background = BackgroundValidation::new(&ServerConfiguration::default());
        background.validate(&context).await?;
        assert_eq!(context.validation.observed_epoch(), 0);

        // An empty `src` holds no source, so only the import root's kind moved.
        std::fs::create_dir(directory.path().join("src"))?;
        background.validate(&context).await?;
        assert_eq!(context.validation.observed_epoch(), 1);
        assert!(
            context
                .validation
                .take_pending()
                .work
                .covers_whole_workspace()
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_discovered_decomposed_file_stays_until_its_directory_entry_leaves()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = pinned_workspace()?;
        std::fs::write(directory.path().join("cafe\u{301}.rs"), "pub fn old() {}\n")?;
        let limits = rift_index::WorkspaceIndexLimits::default();
        let (mut current, _preparation) = super::super::empty_workspace_preparation(
            directory.path(),
            limits,
            super::super::ConfigurationState::accept(directory.path()),
            0,
            &rift_index::WorkspaceContentCache::default(),
        )?;
        let preparation = Arc::get_mut(&mut current)
            .expect("fixture owns the empty publication")
            .preparation
            .as_mut()
            .expect("empty fixture is preparing");
        preparation.total = Some(1);
        preparation.discovered_paths =
            Arc::new(vec![rift_core::ProjectPath::from_stored("cafe\u{301}.rs")?]);
        let unchanged = Arc::clone(&current);
        let (validation, _invalidations) = super::super::IndexValidation::new(limits.files_max());
        let context = IndexSupervisorContext {
            context_reader: crate::validation::workspace_context_reader(),
            peers: None,
            root: directory.path().to_path_buf(),
            limits,
            published: Arc::new(tokio::sync::RwLock::new(super::super::IndexState {
                current,
                failure: None,
            })),
            validation,
            lanes: crate::blocking::WorkerLanes::isolated(1),
            population: None,
            lexical: None,
        };
        let mut background = BackgroundValidation::new(&ServerConfiguration::default());
        background.validate(&context).await?;
        assert_eq!(
            context.validation.observed_epoch(),
            0,
            "an unchanged discovered selection queues nothing"
        );
        assert!(Arc::ptr_eq(
            &context.published.read().await.snapshot().0,
            &unchanged
        ));
        std::fs::remove_file(directory.path().join("cafe\u{301}.rs"))?;
        background.validate(&context).await?;
        assert!(
            context
                .validation
                .take_pending()
                .work
                .covers_whole_workspace()
        );
        Ok(())
    }

    #[tokio::test]
    async fn partial_publication_discovers_a_file_created_without_an_event()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = pinned_workspace()?;
        std::fs::write(directory.path().join("lib.rs"), "pub fn old() {}\n")?;
        let limits = rift_index::WorkspaceIndexLimits::default();
        let (mut current, _preparation) = super::super::empty_workspace_preparation(
            directory.path(),
            limits,
            super::super::ConfigurationState::accept(directory.path()),
            0,
            &rift_index::WorkspaceContentCache::default(),
        )?;
        let preparation = Arc::get_mut(&mut current)
            .expect("fixture owns the empty publication")
            .preparation
            .as_mut()
            .expect("empty fixture is preparing");
        preparation.total = Some(1);
        preparation.discovered_paths = Arc::new(vec![rift_core::ProjectPath::new("lib.rs")?]);
        let unchanged = Arc::clone(&current);
        let (validation, _invalidations) = super::super::IndexValidation::new(limits.files_max());
        let context = IndexSupervisorContext {
            context_reader: crate::validation::workspace_context_reader(),
            peers: None,
            root: directory.path().to_path_buf(),
            limits,
            published: Arc::new(tokio::sync::RwLock::new(super::super::IndexState {
                current,
                failure: None,
            })),
            validation,
            lanes: crate::blocking::WorkerLanes::isolated(1),
            population: None,
            lexical: None,
        };
        let mut background = BackgroundValidation::new(&ServerConfiguration::default());
        background.validate(&context).await?;
        assert_eq!(
            context.validation.observed_epoch(),
            0,
            "an unchanged discovered selection queues nothing"
        );
        assert!(Arc::ptr_eq(
            &context.published.read().await.snapshot().0,
            &unchanged
        ));
        std::fs::write(directory.path().join("added.rs"), "pub fn added() {}\n")?;
        background.validate(&context).await?;
        let request = context.validation.take_pending();
        assert!(
            request.work.covers_whole_workspace(),
            "a file the discovery did not find asks for the whole workspace"
        );
        assert_eq!(
            super::super::rebuild_workspace(&context, request, super::super::workspace_capture())
                .await?,
            super::super::RebuildOutcome::Published
        );
        let (current, failure) = context.published.read().await.snapshot();
        assert!(failure.is_none());
        assert!(
            current
                .reads
                .workspace_states()
                .get(&rift_core::ProjectPath::new("added.rs")?)
                .is_some(),
            "the missed create becomes readable"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_check_updates_an_ignore_rule_before_the_file_exists() -> TestResult {
        let directory = pinned_workspace()?;
        let root = directory.path().canonicalize()?;
        rift_history::fixture::init(&root);
        std::fs::write(root.join("lib.rs"), "pub fn old() {}\n")?;
        let exclude = root.join(".git/info/exclude");
        std::fs::create_dir_all(exclude.parent().ok_or("info directory")?)?;
        std::fs::write(&exclude, "future.rs\n")?;
        let (context, _invalidations) = stable_context(&root)?;
        let future = root.join("future.rs");
        let before = context.published.read().await.snapshot().0;
        assert!(
            !before
                .source_policy
                .as_ref()
                .ok_or("policy")?
                .visible(&future)
        );
        std::fs::write(exclude, "")?;
        let comparison = Comparison::default();
        let found = comparison.found(&context).await?;
        assert!(found.paths.is_empty());
        comparison.report(&context, found).await?;
        let request = context.validation.take_pending();
        assert!(request.work.covers_whole_workspace());
        let outcome =
            super::super::rebuild_workspace(&context, request, super::super::workspace_capture())
                .await?;
        assert_eq!(outcome, super::super::RebuildOutcome::Unchanged);
        let after = context.published.read().await.snapshot().0;
        assert!(
            after
                .source_policy
                .as_ref()
                .ok_or("new policy")?
                .visible(&future)
        );
        std::fs::write(&future, "pub fn arrived() {}\n")?;
        publish_edit(&context, "future.rs").await?;
        let current = context.published.read().await.snapshot().0;
        assert_eq!(current.reads.workspace_index().symbols("arrived")?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn a_check_clears_the_warning_of_a_deleted_oversized_file() -> TestResult {
        let directory = pinned_workspace()?;
        let root = directory.path();
        std::fs::write(
            root.join("rift.toml"),
            "[providers.syntax]\nmax_file = \"1kb\"\n[search.text]\nlarge_files = \"skip\"\n",
        )?;
        std::fs::write(root.join("lib.rs"), "pub fn old() {}\n")?;
        std::fs::write(root.join("large.rs"), vec![b'x'; 2048])?;
        let limits = rift_index::WorkspaceIndexLimits::new(100, 1024, 1 << 20, 32)?;
        let (context, _invalidations) = stable_context_with_limits(root, limits)?;
        let path = ProjectPath::new("large.rs")?;
        assert!(
            context
                .published
                .read()
                .await
                .current
                .visible_refused
                .contains_key(&path)
        );
        let mut background = BackgroundValidation::new(&ServerConfiguration::default());
        background.validate(&context).await?;
        assert_eq!(context.validation.observed_epoch(), 0);
        std::fs::remove_file(root.join("large.rs"))?;
        background.validate(&context).await?;
        assert!(context.validation.locked_pending().paths.contains(&path));
        publish_owed(&context).await?;
        assert!(
            context
                .published
                .read()
                .await
                .current
                .reads
                .file_warning(&path)
                .is_none()
        );
        Ok(())
    }

    #[tokio::test]
    async fn each_new_gap_retries_a_refused_input_once() -> TestResult {
        let directory = pinned_workspace()?;
        let root = directory.path();
        std::fs::write(root.join("lib.rs"), "pub fn old() {}\n")?;
        let (context, _invalidations) = stable_context(root)?;
        let mut background = BackgroundValidation::new(&ServerConfiguration::default());
        background.validate(&context).await?;
        for epoch in 0..2 {
            let refusal = errors::index::workspace_too_many_files()
                .path(root.join("lib.rs"))
                .field("source.files")
                .observed(2_usize)
                .maximum(1_usize)
                .error();
            super::super::publish_rebuild_failure(&context, epoch, refusal).await;
            background.validate(&context).await?;
            assert_eq!(context.validation.observed_epoch(), epoch);
            background.owe();
            background.begin(&context);
            background.running.take().ok_or("a check runs")?.await?;
            assert_eq!(context.validation.observed_epoch(), epoch + 1);
        }
        Ok(())
    }

    /// Source bounds recover through validation after removal or configuration repair.
    #[tokio::test]
    async fn source_limit_repair_without_a_watcher_event_resumes_preparation()
    -> Result<(), Box<dyn std::error::Error>> {
        for repair_configuration in [false, true] {
            let directory = tempfile::tempdir()?;
            let root = directory.path();
            std::fs::write(root.join("rift.toml"), "[source]\nfiles = 1000\n")?;
            std::fs::write(root.join("lib.rs"), "pub fn old() {}\n")?;
            let (context, _invalidations) = stable_context(root)?;
            let mut background = BackgroundValidation::new(&ServerConfiguration::default());
            background.validate(&context).await?;
            for index in 0..1000 {
                std::fs::write(
                    root.join(format!("added-{index}.rs")),
                    "pub fn added() {}\n",
                )?;
            }
            let error = background
                .validate(&context)
                .await
                .expect_err("excess source must refuse validation");
            assert_eq!(error.slug(), errors::index::workspace_too_many_files::SLUG);
            super::super::publish_rebuild_failure(&context, 0, error).await;
            for _ in 0..2 {
                assert!(background.validate(&context).await.is_err());
                assert_eq!(
                    context.validation.observed_epoch(),
                    0,
                    "a retained refusal creates no new rebuild epoch"
                );
            }
            if repair_configuration {
                std::fs::write(root.join("rift.toml"), "[source]\nfiles = 2000\n")?;
            } else {
                for index in 0..1000 {
                    std::fs::remove_file(root.join(format!("added-{index}.rs")))?;
                }
            }
            background.validate(&context).await?;
            assert!(context.validation.observed_epoch() > 0);
            let request = context.validation.take_pending();
            let outcome = super::super::rebuild_workspace(
                &context,
                request,
                super::super::workspace_capture(),
            )
            .await?;
            assert!(matches!(
                outcome,
                super::super::RebuildOutcome::Published | super::super::RebuildOutcome::Unchanged
            ));
            assert!(context.published.read().await.failure.is_none());
        }
        Ok(())
    }

    /// Issue #623: validation keeps a deterministic refusal until captured input changes.
    #[tokio::test]
    async fn a_refused_input_does_not_schedule_itself_again_and_restore_recovers()
    -> Result<(), Box<dyn std::error::Error>> {
        for tracked in [false, true] {
            let directory = pinned_workspace()?;
            let original = "pub fn old() {}\n";
            std::fs::write(directory.path().join("lib.rs"), original)?;
            if tracked {
                rift_history::fixture::init(directory.path());
                rift_history::fixture::commit_all(directory.path(), "track original source");
            }
            let (context, _invalidations) = stable_context(directory.path())?;
            let mut background = BackgroundValidation::new(&ServerConfiguration::default());
            std::fs::write(directory.path().join("lib.rs"), "pub fn moved() {}\n")?;
            background.validate(&context).await?;
            let epoch = context.validation.observed_epoch();
            let refusal = errors::index::workspace_too_many_files()
                .path(directory.path().join("lib.rs"))
                .field("source.files")
                .observed(2_usize)
                .maximum(1_usize)
                .error();
            let rendered = refusal.to_string();
            let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
            super::super::publish_rebuild_failure(&context, epoch, refusal).await;
            let records = drain.queued_records();
            let failed = records
                .iter()
                .find(|record| record.message() == "index rebuild failed")
                .ok_or("rebuild refusal record")?;
            let fields: serde_json::Value = serde_json::from_str(failed.fields())?;
            assert_eq!(fields["error"], rendered);
            assert!(rendered.contains("source.files"), "{rendered}");
            assert!(rendered.contains("observed 2"), "{rendered}");
            assert!(context.published.read().await.failure.is_some());
            for _ in 0..3 {
                background.validate(&context).await?;
                assert_eq!(
                    context.validation.observed_epoch(),
                    epoch,
                    "unchanged refused input owes no new rebuild"
                );
            }
            std::fs::write(directory.path().join("lib.rs"), original)?;
            background.validate(&context).await?;
            assert!(
                context.validation.observed_epoch() > epoch,
                "restored input resumes preparation without a watcher event"
            );
            let request = context.validation.take_pending();
            let outcome = super::super::rebuild_workspace(
                &context,
                request,
                super::super::workspace_capture(),
            )
            .await?;
            assert_eq!(outcome, super::super::RebuildOutcome::Published);
            assert!(context.published.read().await.failure.is_none());
        }
        Ok(())
    }

    #[tokio::test]
    async fn failed_rebuild_recovers_after_byte_identical_restore_without_a_watcher_event()
    -> Result<(), Box<dyn std::error::Error>> {
        for tracked in [false, true] {
            let directory = pinned_workspace()?;
            let original = "pub fn old() {}\n";
            std::fs::write(directory.path().join("lib.rs"), original)?;
            if tracked {
                rift_history::fixture::init(directory.path());
                rift_history::fixture::commit_all(directory.path(), "track original source");
            }
            let (context, _invalidations) = stable_context(directory.path())?;
            let current = context.published.read().await.snapshot().0;
            let original_reads = Arc::clone(&current.reads);
            std::fs::write(directory.path().join("lib.rs"), "pub fn moved() {}\n")?;
            let epoch = context
                .validation
                .observe_paths([rift_core::ProjectPath::new("lib.rs")?])?;
            let request = context.validation.take_pending();
            let error = super::super::rebuild_workspace(
                &context,
                request,
                |_root: &std::path::Path,
                 _limits: rift_index::WorkspaceIndexLimits,
                 _request: &super::super::RebuildRequest| {
                    errors::server::read_unavailable()
                        .operation("workspace capture")
                        .detail("forced capture failure")
                        .fail()
                },
            )
            .await
            .expect_err("the capture failure must be recorded");
            assert!(
                context
                    .published
                    .write()
                    .await
                    .record_failure(epoch, epoch, error)
            );
            std::fs::write(directory.path().join("lib.rs"), original)?;
            let mut background = BackgroundValidation::new(&ServerConfiguration::default());
            background.validate(&context).await?;
            let request = context.validation.take_pending();
            assert_eq!(
                super::super::rebuild_workspace(
                    &context,
                    request,
                    super::super::workspace_capture()
                )
                .await?,
                super::super::RebuildOutcome::Published
            );
            let (current, failure) = context.published.read().await.snapshot();
            assert!(
                failure.is_none(),
                "a restored tree clears its recorded failure"
            );
            assert!(
                !Arc::ptr_eq(&current.reads, &original_reads),
                "restoring source republishes its changed stat identity"
            );
            // Each publication reads its dependency context on a task of its own, which
            // publishes it when it ends; both sides of the comparison hold theirs.
            let current = super::super::tests::known_context_publication(&context).await;
            let super::super::WorkspaceCandidate::Stable {
                published: cold, ..
            } = super::super::build_workspace_candidate(
                directory.path(),
                context.limits,
                &super::super::RebuildRequest::initial(current.epoch),
            )?
            else {
                return Err("stable cold fixture required".into());
            };
            let cold = super::super::tests::with_read_context(directory.path(), cold)?;
            assert_eq!(
                current.reads.workspace_index().held_bytes(),
                cold.reads.workspace_index().held_bytes()
            );
            let mut current_map = current.reads.workspace_map();
            let cold_map = cold.reads.workspace_map();
            current_map.revision = cold_map.revision.clone();
            assert_eq!(current_map, cold_map);
            assert_eq!(
                current.reads.index_documents(),
                cold.reads.index_documents()
            );
            assert_eq!(
                current.reads.documentation_snapshot().index(),
                cold.reads.documentation_snapshot().index()
            );
            background.validate(&context).await?;
            assert_eq!(
                context.validation.observed_epoch(),
                current.epoch,
                "an unchanged healthy tick owes no recovery"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn supervisor_timer_publishes_missing_events_past_a_retained_git_lock()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        std::fs::write(
            directory.path().join("rift.toml"),
            "[server]\nvalidation_interval = \"1s\"\ntimeouts.git = \"1ms\"\n",
        )?;
        std::fs::write(directory.path().join("lib.rs"), "pub fn old() {}\n")?;
        rift_history::fixture::init(directory.path());
        rift_history::fixture::commit_all(directory.path(), "add source");
        let repository = rift_history::Repository::open(directory.path())?;
        let lock = repository.index_lock_path();
        std::fs::write(&lock, "retained lock")?;
        let limits = rift_index::WorkspaceIndexLimits::default();
        let super::super::WorkspaceCandidate::Stable {
            published: current, ..
        } = super::super::build_workspace_candidate(
            directory.path(),
            limits,
            &super::super::RebuildRequest::initial(0),
        )?
        else {
            return Err("stable fixture required".into());
        };
        let (validation, invalidations) = super::super::IndexValidation::new(limits.files_max());
        let published = Arc::new(tokio::sync::RwLock::new(super::super::IndexState {
            current,
            failure: None,
        }));
        let context = IndexSupervisorContext {
            context_reader: crate::validation::workspace_context_reader(),
            peers: None,
            root: directory.path().to_path_buf(),
            limits,
            published: Arc::clone(&published),
            validation: Arc::clone(&validation),
            lanes: crate::blocking::WorkerLanes::isolated(1),
            population: None,
            lexical: None,
        };
        let watcher = super::super::unwatched(directory.path(), &validation)?;
        let supervisor = tokio::spawn(super::super::run_index_supervisor(
            watcher,
            invalidations,
            context,
        ));
        std::fs::write(directory.path().join("added.rs"), "pub fn added() {}\n")?;
        let settled = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let changed = validation.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                let current = published.read().await.snapshot().0;
                if current
                    .reads
                    .workspace_states()
                    .get(&rift_core::ProjectPath::new("added.rs")?)
                    .is_some()
                {
                    return Ok::<_, Box<dyn std::error::Error>>(current);
                }
                changed.await;
            }
        })
        .await;
        validation.cancellation.cancel();
        supervisor.await?;
        let current = settled??;
        assert!(
            lock.exists(),
            "publication passes an expired lock without removing Git state"
        );
        let super::super::WorkspaceCandidate::Stable {
            published: cold, ..
        } = super::super::build_workspace_candidate(
            directory.path(),
            limits,
            &super::super::RebuildRequest::initial(current.epoch),
        )?
        else {
            return Err("stable cold fixture required".into());
        };
        assert_eq!(
            current.reads.workspace_index().held_bytes(),
            cold.reads.workspace_index().held_bytes(),
            "timer recovery equals a cold build"
        );
        Ok(())
    }

    #[tokio::test]
    async fn unchanged_raw_catalog_above_indexed_source_budget_matches_cold_publication()
    -> Result<(), Box<dyn std::error::Error>> {
        const RAW_FILES: usize = 9;
        const RAW_FILE_BYTES: usize = 2 << 20;
        const INDEXED_SOURCE_BYTES: usize = 16 << 20;
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        std::fs::write(
            root.join("rift.toml"),
            "[source]\nworkspace_size = \"16mb\"\n\n[languages.rust]\nenabled = false\n\n[search.text]\ninclude = [\"**/*.txt\"]\n",
        )?;
        std::fs::write(root.join("notes.txt"), "kept text\n")?;
        let mut bytes = vec![b'r'; RAW_FILE_BYTES];
        for file in 0..RAW_FILES {
            let extension = match file % 3 {
                0 => "rs",
                1 => "bin",
                _ => "unknown",
            };
            bytes[0] = if extension == "bin" { 0 } else { b'r' };
            std::fs::write(root.join(format!("raw_{file}.{extension}")), &bytes)?;
        }
        assert!(RAW_FILES * bytes.len() > INDEXED_SOURCE_BYTES);
        let (context, mut invalidations) = stable_context(root)?;
        let current = context.published.read().await.snapshot().0;
        let policy = current.source_policy.as_ref().ok_or("source policy")?;
        let unheld = |states: rift_index::WorkspaceFileKeys<rift_core::FileState>| {
            rift_index::WorkspaceFileKeys::new(
                states
                    .iter()
                    .filter(|(path, _)| current.reads.file_state(path).is_none())
                    .map(|(path, file_key)| (path.clone(), file_key)),
            )
        };
        assert_eq!(
            current.visible_keys.iter().count(),
            RAW_FILES,
            "the index answers for the text files it holds"
        );
        assert_eq!(
            current.visible_keys.as_ref(),
            &unheld(policy.visible_file_states_cancellable(&|| false)?)
        );
        let mut background = BackgroundValidation::new(&ServerConfiguration::default());
        for _ in 0..2 {
            background.deadline = Instant::now();
            assert_eq!(
                background
                    .next(&mut invalidations, &context.validation.cancellation)
                    .await,
                Some(Trigger::Validation),
            );
            background.validate(&context).await?;
            assert_eq!(
                context.validation.observed_epoch(),
                0,
                "unchanged raw content above the indexed budget owes no rebuild"
            );
            assert!(Arc::ptr_eq(
                &context.published.read().await.snapshot().0,
                &current
            ));
        }
        assert_eq!(
            current.visible_keys.as_ref(),
            &unheld(policy.visible_file_states_cancellable(&|| false)?)
        );
        Ok(())
    }

    #[tokio::test]
    async fn supervisor_timer_recovers_raw_edits_creates_and_deletes_without_events()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        std::fs::write(
            root.join("rift.toml"),
            "[server]\nvalidation_interval = \"1s\"\n\n[languages.rust]\nenabled = false\n\n[search.text]\ninclude = [\"**/*.txt\"]\n",
        )?;
        let entries: [(&str, &[u8]); 4] = [
            ("disabled.rs", b"pub fn disabled() {}\n"),
            ("binary.bin", b"source\0bytes"),
            ("invalid.bin", &[0xff, 0xfe]),
            ("opaque.unknown", b"unclassified bytes"),
        ];
        for (path, bytes) in entries {
            std::fs::write(root.join(path), bytes)?;
        }
        let (context, invalidations) = stable_context(root)?;
        let published = Arc::clone(&context.published);
        let validation = Arc::clone(&context.validation);
        let original = published.read().await.snapshot().0;
        let original_count = original.visible_keys.iter().count();
        let policy = Arc::clone(original.source_policy.as_ref().ok_or("source policy")?);
        let limits = context.limits;
        let watcher = super::super::unwatched(root, &validation)?;
        let supervisor = tokio::spawn(super::super::run_index_supervisor(
            watcher,
            invalidations,
            context,
        ));
        let recovered = async {
            for operation in ["edit", "create", "delete"] {
                for (path, bytes) in entries {
                    let path = if operation == "create" {
                        format!("added-{path}")
                    } else {
                        path.to_owned()
                    };
                    match operation {
                        "edit" => {
                            let mut changed = bytes.to_vec();
                            changed.extend_from_slice(b"changed");
                            std::fs::write(root.join(path), changed)?;
                        }
                        "create" => std::fs::write(root.join(path), bytes)?,
                        "delete" => std::fs::remove_file(root.join(path))?,
                        _ => unreachable!("three fixture operations"),
                    }
                }
                let expected = policy.visible_file_states_cancellable(&|| false)?;
                let current = tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        let changed = validation.changed.notified();
                        tokio::pin!(changed);
                        changed.as_mut().enable();
                        let (current, failure) = published.read().await.snapshot();
                        let unheld = rift_index::WorkspaceFileKeys::new(
                            expected
                                .iter()
                                .filter(|(path, _)| current.reads.file_state(path).is_none())
                                .map(|(path, file_key)| (path.clone(), file_key)),
                        );
                        if failure.is_none() && current.visible_keys.as_ref() == &unheld {
                            return current;
                        }
                        changed.await;
                    }
                })
                .await?;
                assert!(
                    current.epoch > original.epoch,
                    "timer publishes missed raw observations"
                );
                assert_eq!(
                    current.reads.workspace_states(),
                    original.reads.workspace_states()
                );
                assert_eq!(
                    current.reads.index_documents(),
                    original.reads.index_documents()
                );
                let super::super::WorkspaceCandidate::Stable {
                    published: cold, ..
                } = super::super::build_workspace_candidate(
                    root,
                    limits,
                    &super::super::RebuildRequest::initial(current.epoch),
                )?
                else {
                    return Err("stable cold fixture required".into());
                };
                assert_eq!(
                    current.visible_keys, cold.visible_keys,
                    "raw timer recovery equals source bytes and a cold publication"
                );
                assert_eq!(current.visible_refused, cold.visible_refused);
            }
            assert_eq!(
                original.visible_keys.iter().count(),
                original_count,
                "raw recovery leaves the held publication unchanged",
            );
            Ok::<_, Box<dyn std::error::Error>>(())
        }
        .await;
        validation.cancellation.cancel();
        supervisor.await?;
        recovered
    }

    /// The branch file `HEAD` names is a Git control; another branch's file is not. A Git
    /// control wakes the supervisor, which compares the commits, and moves no epoch.
    #[test]
    fn a_move_of_the_checked_out_branch_is_observed() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let git_directory = directory.path().join(".git");
        std::fs::create_dir(&git_directory)?;
        std::fs::write(git_directory.join("HEAD"), "ref: refs/heads/topic/main\n")?;
        let mut roots = super::super::WatchRoots::at(directory.path());
        roots.git_directory = Some(git_directory.clone());
        roots.git_common = Some(git_directory.clone());
        let heads = git_directory.join("refs").join("heads").join("topic");
        for (branch, woken) in [("other", false), ("main", true)] {
            let (validation, mut receiver) = super::super::IndexValidation::new(100);
            super::super::report_watch_outcome(
                &roots,
                &validation,
                Ok(
                    notify::Event::new(notify::EventKind::Modify(notify::event::ModifyKind::Any))
                        .add_path(heads.join(branch)),
                ),
            );
            assert_eq!(receiver.try_recv().is_ok(), woken, "{branch}");
            assert_eq!(validation.observed_epoch(), 0, "{branch}");
        }
        Ok(())
    }

    /// A Git control wakes the supervisor and moves no epoch, wherever its directory is.
    #[test]
    fn git_controls_outside_a_worktree_are_observed_and_repository_store_writes_are_ignored() {
        let root = std::path::Path::new("/worktree");
        let git_directory = PathBuf::from("/repository/.git/worktrees/linked");
        let mut roots = super::super::WatchRoots::at(root);
        roots.git_directory = Some(git_directory.clone());
        let (validation, mut receiver) = super::super::IndexValidation::new(100);
        for control in ["HEAD", "index.lock"] {
            super::super::report_watch_outcome(
                &roots,
                &validation,
                Ok(
                    notify::Event::new(notify::EventKind::Modify(notify::event::ModifyKind::Any))
                        .add_path(git_directory.join(control)),
                ),
            );
            assert!(
                receiver.try_recv().is_ok(),
                "{control} wakes the supervisor"
            );
        }
        super::super::report_watch_outcome(
            &roots,
            &validation,
            Ok(
                notify::Event::new(notify::EventKind::Modify(notify::event::ModifyKind::Any))
                    .add_path(git_directory.join(".rift/server.json")),
            ),
        );
        assert!(
            receiver.try_recv().is_err(),
            "repository store writes remain excluded"
        );
        assert_eq!(validation.observed_epoch(), 0);
    }
}
