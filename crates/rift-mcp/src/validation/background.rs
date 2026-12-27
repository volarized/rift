//! Background filesystem validation and bounded Git index-lock waits.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{INDEX_DEBOUNCE, IndexSupervisorContext, configuration_fingerprint};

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

/// A deadline that filesystem events and requests never move.
///
/// The validation that deadline makes due runs on the supervisor's next turn, with one
/// exception: on the turn after a superseded rebuild the owed rebuild runs first, until
/// the validation is one interval late. See [`Self::rebuild_runs_first`].
pub(super) struct BackgroundValidation {
    interval: Duration,
    /// How long without a read leaves a workspace unread, which is the server's idle
    /// timeout.
    unread_after: Duration,
    deadline: Instant,
    last: Arc<Mutex<LastCapture>>,
    observed_input: Option<ValidatedInput>,
}

/// Complete captured input used to decide whether a retained refusal can change: the
/// publication the capture compared against, what it found moved, and the configuration.
#[derive(Debug, PartialEq, Eq)]
struct ValidatedInput {
    revision: rift_index::WorkspaceRevision,
    indexed: rift_index::TreeCapture,
    visible: Vec<(rift_core::ProjectPath, Option<rift_core::FileState>)>,
    configuration: super::ConfigurationFingerprint,
}

impl BackgroundValidation {
    pub(super) fn new(configuration: &ServerConfiguration) -> Self {
        let interval = Duration::from_millis(configuration.validation_interval.milliseconds());
        Self {
            interval,
            unread_after: crate::server_settings::idle_timeout(configuration),
            deadline: Instant::now() + interval,
            last: Arc::new(Mutex::new(LastCapture::default())),
            observed_input: None,
        }
    }

    /// Takes over the spans of the configuration published last. Another interval counts
    /// from now.
    pub(super) fn follow(&mut self, configuration: &ServerConfiguration) {
        self.unread_after = crate::server_settings::idle_timeout(configuration);
        let interval = Duration::from_millis(configuration.validation_interval.milliseconds());
        if interval != self.interval {
            self.interval = interval;
            self.deadline = Instant::now() + interval;
        }
    }

    /// Cancellation wins, then an elapsed validation deadline, then an event.
    pub(super) async fn next(
        &self,
        invalidations: &mut mpsc::Receiver<()>,
        cancellation: &CancellationToken,
    ) -> Option<Trigger> {
        tokio::select! {
            biased;
            () = cancellation.cancelled() => None,
            () = tokio::time::sleep_until(self.deadline) => Some(Trigger::Validation),
            received = invalidations.recv() => received.map(|()| Trigger::Filesystem),
        }
    }

    /// The trigger of a turn that starts without waiting for an event: a due validation is
    /// one.
    pub(super) fn trigger_now(&self) -> Trigger {
        if Instant::now() >= self.deadline {
            Trigger::Validation
        } else {
            Trigger::Filesystem
        }
    }

    /// Whether the rebuild a superseded turn left owed runs before this due validation.
    ///
    /// The reads waiting on that rebuild already waited for a capture that published
    /// nothing, and a validation ahead of it adds one whole-tree capture to their wait.
    /// Each of those reads captured the tree itself, so the validation tells them nothing.
    /// The rebuild runs first while the validation is less than one interval late. From
    /// then on the validation runs first, so rebuilds superseded back to back delay a
    /// check by one interval at most, plus the rebuild running when that interval ends.
    pub(super) fn rebuild_runs_first(&self, now: Instant) -> bool {
        now < self.deadline + self.interval
    }

    /// Whether this turn's validation waits for the owed rebuild, recording that it does.
    ///
    /// It waits when `trigger` made it due, the last rebuild turn ended superseded, and
    /// [`Self::rebuild_runs_first`] still holds. The deadline stays elapsed, so the
    /// validation takes the turn after that rebuild.
    pub(super) fn defers(
        &self,
        trigger: Trigger,
        after_superseded: bool,
        observed_epoch: u64,
    ) -> bool {
        let deferred = after_superseded
            && trigger == Trigger::Validation
            && self.rebuild_runs_first(Instant::now());
        if deferred {
            rift_tracing::debug!(
                component = "index",
                operation = "index.validate",
                observed_epoch,
                "background filesystem validation deferred"
            );
        }
        deferred
    }

    /// The tick's turn: a workspace held but unread waits at background priority.
    async fn turn(
        &self,
        context: &IndexSupervisorContext,
    ) -> Option<crate::collection_gate::CollectionTurn> {
        if context.validation.unread_for(self.unread_after) {
            context.background_collection_turn().await
        } else {
            context.collection_turn().await
        }
    }

    /// Captures using the same inclusion and racy-stat rules as current-tree reads.
    /// An unchanged capture queues no observation and derives no syntax or documentation.
    pub(super) async fn validate(
        &mut self,
        context: &IndexSupervisorContext,
    ) -> Result<(), RiftError> {
        let state = super::read_published(&context.published).await;
        let retained = state.retains_source_limit_failure(context.validation.observed_epoch());
        let (current, failure) = state.snapshot();
        drop(state);
        let recovering = failure.is_some();
        let root = context.root.clone();
        let limits = context.limits;
        let last = Arc::clone(&self.last);
        // One turn covers the tick's capture.
        let Some(turn) = self.turn(context).await else {
            return Ok(());
        };
        let observation = context
            .lanes
            .collection
            .run_with_cancellation(
                "background workspace validation",
                context.validation.cancellation.clone(),
                move |cancellation| {
                    // The turn ends with the capture, not with a caller that stops
                    // waiting on it.
                    let _turn = turn;
                    if configuration_fingerprint(&root) != current.configuration.fingerprint {
                        return Ok((std::collections::BTreeSet::new(), true, None));
                    }
                    let mut last = last
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let (indexed, visible) =
                        capture_visible_file_states_retaining_with_languages_cancellable(
                            &root,
                            current.configuration.index_limits(limits)?,
                            &current.configuration.source_visibility(),
                            (
                                &current.configuration.text_inclusion(),
                                &current.configuration.language_file_selections(),
                            ),
                            (current.reads.workspace_index(), &mut last),
                            &|| cancellation.is_cancelled(),
                        )?;
                    rift_tracing::debug!(
                        component = "index",
                        operation = "index.validate",
                        read_paths = last.read_paths(),
                        "background filesystem validation captured"
                    );
                    let (changes, known_path_removed) = compared_changes(&root, &current, &indexed);
                    let visible_changes = if current.preparation.is_none() {
                        PathChanges::between(&current.visible_keys, &visible)
                    } else {
                        PathChanges::default()
                    };
                    let visible_moved = visible_changes
                        .paths()
                        .map(|path| (path.clone(), visible.get(path)))
                        .collect();
                    let paths: std::collections::BTreeSet<_> = changes
                        .paths()
                        .chain(visible_changes.paths())
                        .cloned()
                        .collect();
                    let full = (current.preparation.is_some() && !changes.is_empty())
                        || !super::captured_build_paths_match(&root, &current.reads, &|| {
                            cancellation.is_cancelled()
                        })?
                        || known_path_removed
                        || configuration_fingerprint(&root) != current.configuration.fingerprint
                        // Naming a file does not reach one an ignore file decides, nor one
                        // rewritten under the stat it was read with: where no status change
                        // time tells the two apart, the capture compared its bytes.
                        || (!paths.is_empty() && !current.rebuild_moves_every(&root, &paths));
                    let input = ValidatedInput {
                        revision: current.revision,
                        indexed,
                        visible: visible_moved,
                        configuration: configuration_fingerprint(&root),
                    };
                    Ok((paths, full, Some(input)))
                },
            )
            .await;
        self.deadline = Instant::now() + self.interval;
        let (paths, full, input) = observation?;
        let unchanged = input.is_some() && self.observed_input.as_ref() == input.as_ref();
        self.observed_input = input;
        if retained && unchanged {
            return Ok(());
        }
        if full {
            context.validation.observe_whole_workspace()?;
        } else if !paths.is_empty() || recovering {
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
    let known: std::collections::BTreeSet<_> = preparation.discovered_paths.iter().collect();
    let known_path_removed = known.iter().any(|path| {
        !std::fs::symlink_metadata(root.join(path.as_str()))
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

/// One lock's first observed appearance determines its entire wait budget.
/// An expired lock stays expired until its absence is observed.
pub(super) struct VersionControlHold {
    lock: Option<PathBuf>,
    timeout: Duration,
    deadline: Option<Instant>,
    expiration_reported: bool,
}

impl VersionControlHold {
    pub(super) fn new(lock: Option<PathBuf>, configuration: &ServerConfiguration) -> Self {
        Self {
            lock,
            timeout: Duration::from_millis(configuration.version_control_timeout.milliseconds()),
            deadline: None,
            expiration_reported: false,
        }
    }

    /// Takes over the timeout of the configuration published last, for the next lock seen.
    pub(super) fn follow(&mut self, configuration: &ServerConfiguration) {
        self.timeout = Duration::from_millis(configuration.version_control_timeout.milliseconds());
    }

    fn decision(&mut self, present: bool, now: Instant) -> HoldDecision {
        if !present {
            self.deadline = None;
            self.expiration_reported = false;
            return HoldDecision::Proceed;
        }
        let deadline = *self.deadline.get_or_insert(now + self.timeout);
        if now >= deadline {
            HoldDecision::Expired
        } else {
            HoldDecision::WaitUntil(deadline)
        }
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
        let end = self.wait_or_named(context, || false).await?;
        Ok(end != LockWait::Cancelled)
    }

    /// Waits as [`Self::wait`] does, and ends the wait at once while `named` answers `true`.
    ///
    /// A file is on the disk as its event names it, whatever Git still holds, so its rebuild
    /// needs no wait. The lock keeps the deadline of its first sighting over every such
    /// turn, so edits that follow one another delay the comparison no further than it.
    pub(super) async fn wait_or_named(
        &mut self,
        context: &IndexSupervisorContext,
        named: impl Fn() -> bool + Send,
    ) -> Result<LockWait, RiftError> {
        let Some(lock) = self.lock.clone() else {
            return Ok(LockWait::Passed);
        };
        // A deadline left by an earlier wait is that lock's sighting, still unresolved.
        let mut sighted = self.deadline.map(|_| Instant::now());
        loop {
            let wait_deadline = self.deadline.filter(|deadline| *deadline > Instant::now());
            let path = lock.clone();
            let present = context.lanes.collection.run_with_cancellation(
                "Git index lock validation",
                context.validation.cancellation.clone(),
                move |_| {
                    lock_presence(
                        &path,
                        |path| std::fs::symlink_metadata(path).map(|_| ()),
                        listed_in_directory,
                    )
                },
            );
            let present = tokio::select! {
                biased;
                () = context.validation.cancellation.cancelled() => {
                    report_wait(&lock, sighted, "cancelled");
                    return Ok(LockWait::Cancelled);
                },
                () = async {
                    if let Some(deadline) = wait_deadline {
                        tokio::time::sleep_until(deadline).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    self.report_expiration(&lock);
                    report_wait(&lock, sighted, "timeout");
                    return Ok(LockWait::Passed);
                },
                result = present => result?,
            };
            if present && sighted.is_none() {
                sighted = Some(Instant::now());
            }
            match self.decision(present, Instant::now()) {
                HoldDecision::Proceed => {
                    report_wait(&lock, sighted, "ok");
                    return Ok(LockWait::Passed);
                }
                HoldDecision::Expired => {
                    self.report_expiration(&lock);
                    report_wait(&lock, sighted, "timeout");
                    return Ok(LockWait::Passed);
                }
                HoldDecision::WaitUntil(_) if named() => return Ok(LockWait::Named),
                HoldDecision::WaitUntil(deadline) => {
                    tokio::select! {
                        biased;
                        () = context.validation.cancellation.cancelled() => {
                            report_wait(&lock, sighted, "cancelled");
                            return Ok(LockWait::Cancelled);
                        },
                        () = tokio::time::sleep_until(deadline.min(Instant::now() + INDEX_DEBOUNCE)) => {},
                    }
                }
            }
        }
    }

    fn report_expiration(&mut self, lock: &std::path::Path) {
        if !self.expiration_reported {
            rift_tracing::warn!(component = "index", operation = "index.lock", path = %lock.display(), "Git index lock wait expired");
            self.expiration_reported = true;
        }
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

/// Whether the Git index lock at `path` is present: `metadata` reads it, and after an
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
fn lock_presence(
    path: &Path,
    metadata: impl FnOnce(&Path) -> std::io::Result<()>,
    listed: impl FnOnce(&Path) -> std::io::Result<bool>,
) -> Result<bool, RiftError> {
    let unavailable = |error: &std::io::Error| {
        errors::server::read_unavailable()
            .operation("Git index lock validation")
            .detail(error.to_string())
            .fail()
    };
    match metadata(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => match listed(path) {
            Ok(false) => Ok(false),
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
    use crate::validation::tests::pinned_workspace;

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
        assert_eq!(present.ok(), Some(false));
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
    fn a_read_lock_is_present_and_a_missing_one_absent_without_a_listing() {
        let path = Path::new("/repository/.git/index.lock");
        let unlisted = |_: &Path| -> std::io::Result<bool> { panic!("no listing") };
        assert_eq!(lock_presence(path, |_| Ok(()), unlisted).ok(), Some(true));
        assert_eq!(
            lock_presence(
                path,
                |_| Err(std::io::Error::from(std::io::ErrorKind::NotFound)),
                unlisted
            )
            .ok(),
            Some(false)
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

    fn stable_context(
        root: &std::path::Path,
    ) -> Result<(IndexSupervisorContext, mpsc::Receiver<()>), Box<dyn std::error::Error>> {
        let limits = rift_index::WorkspaceIndexLimits::default();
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
                lanes: crate::blocking::WorkerLanes::isolated(1, 60_000),
                population: None,
                lexical: None,
            },
            invalidations,
        ))
    }

    #[tokio::test(start_paused = true)]
    async fn missing_events_reach_validation_deadline() {
        let configuration = ServerConfiguration::default();
        let background = BackgroundValidation::new(&configuration);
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
        let background = BackgroundValidation::new(&ServerConfiguration::default());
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
            idle_timeout: rift_protocol::configuration::Duration::from_millis(2_000),
            ..started
        };
        background.follow(&edited);
        assert_eq!(background.deadline, Instant::now() + Duration::from_secs(1));
        assert_eq!(background.unread_after, Duration::from_secs(2));
    }

    #[tokio::test(start_paused = true)]
    async fn rebuild_runs_first_until_the_validation_is_one_interval_late() {
        let background = BackgroundValidation::new(&ServerConfiguration::default());
        let interval = background.interval;
        tokio::time::advance(interval).await;
        assert!(
            background.rebuild_runs_first(Instant::now()),
            "a validation that just came due lets the owed rebuild run"
        );
        tokio::time::advance(interval.saturating_sub(Duration::from_millis(1))).await;
        assert!(background.rebuild_runs_first(Instant::now()));
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(
            !background.rebuild_runs_first(Instant::now()),
            "a validation one interval late runs before the rebuild"
        );
    }

    /// Runs the supervisor over one edit whose rebuild publishes behind a later edit, with
    /// a second file created without an observation, and answers the paths each capture
    /// was asked for, in order, with the records the supervisor wrote.
    ///
    /// The first capture reads the edit and then waits. While it waits the test moves the
    /// clock `late` past the supervisor's start, rewrites the edited file, observes it,
    /// and creates the second file. Only a validation finds that file, so the paths the
    /// second capture names say whether the validation ran before it.
    async fn captures_after_a_superseded_rebuild(
        late: Duration,
    ) -> Result<(Vec<Vec<String>>, Vec<String>), Box<dyn std::error::Error>> {
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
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
        let (started, mut started_receiver) = tokio::sync::mpsc::unbounded_channel();
        let (release, release_receiver) = std::sync::mpsc::sync_channel::<()>(0);
        let release_receiver = Mutex::new(Some(release_receiver));
        let captures = Arc::new(Mutex::new(Vec::new()));
        let asked = Arc::clone(&captures);
        let capture = Arc::new(
            move |root: &std::path::Path,
                  limits: rift_index::WorkspaceIndexLimits,
                  request: &super::super::RebuildRequest| {
                asked
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(
                        request
                            .work
                            .paths()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>(),
                    );
                let candidate = super::super::build_workspace_candidate(root, limits, request);
                let held = release_receiver
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                if let Some(held) = held {
                    let _ = started.send(());
                    held.recv().expect("the test releases the first capture");
                }
                candidate
            },
        );
        let watcher = super::super::unwatched(root, &validation)?;
        let supervisor = tokio::spawn(super::super::run_index_supervisor_with(
            watcher,
            invalidations,
            context,
            move |root: &std::path::Path,
                  limits: rift_index::WorkspaceIndexLimits,
                  request: &super::super::RebuildRequest| {
                capture(root, limits, request)
            },
        ));
        let edited = rift_core::ProjectPath::new("lib.rs")?;
        std::fs::write(root.join("lib.rs"), "pub fn first() {}\n")?;
        validation.observe_paths([edited.clone()])?;
        started_receiver
            .recv()
            .await
            .ok_or("the supervisor must start the first capture")?;
        tokio::time::advance(late).await;
        std::fs::write(root.join("lib.rs"), "pub fn second() {}\n")?;
        validation.observe_paths([edited])?;
        std::fs::write(root.join("unreported.rs"), "pub fn unreported() {}\n")?;
        release
            .send(())
            .map_err(|_| "the first capture must still wait when the test releases it")?;
        let unreported = rift_core::ProjectPath::new("unreported.rs")?;
        let settled = tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let changed = validation.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                let (current, failure) = published.read().await.snapshot();
                if failure.is_none() && current.reads.workspace_states().get(&unreported).is_some()
                {
                    return;
                }
                changed.await;
            }
        })
        .await;
        validation.cancellation.cancel();
        supervisor.await?;
        settled.map_err(|_| "the unreported file must publish")?;
        let messages = drain
            .queued_records()
            .iter()
            .map(|record| record.message().to_owned())
            .collect();
        let captures = captures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        Ok((captures, messages))
    }

    const VALIDATION_DEFERRED: &str = "background filesystem validation deferred";

    #[tokio::test(start_paused = true)]
    async fn supervisor_runs_the_owed_rebuild_before_a_due_validation_after_a_superseded_rebuild()
    -> Result<(), Box<dyn std::error::Error>> {
        let (captures, messages) =
            captures_after_a_superseded_rebuild(Duration::from_secs(1)).await?;
        assert_eq!(
            captures,
            [["lib.rs"], ["lib.rs"], ["unreported.rs"]],
            "the rebuild the superseded one left owed runs before the due validation"
        );
        let deferred = messages
            .iter()
            .filter(|message| *message == VALIDATION_DEFERRED)
            .count();
        assert_eq!(deferred, 1, "one record for the one deferred validation");
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn supervisor_runs_a_validation_one_interval_late_before_the_owed_rebuild()
    -> Result<(), Box<dyn std::error::Error>> {
        let (captures, messages) =
            captures_after_a_superseded_rebuild(Duration::from_secs(2)).await?;
        assert_eq!(captures.len(), 2, "{captures:?}");
        assert_eq!(captures[0], ["lib.rs"]);
        assert_eq!(
            captures[1],
            ["lib.rs", "unreported.rs"],
            "a validation one interval late runs first, and one rebuild reads both files"
        );
        assert!(
            !messages
                .iter()
                .any(|message| message == VALIDATION_DEFERRED),
            "nothing was deferred"
        );
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn held_lock_defers_and_retained_lock_expires_without_renewal() {
        let mut hold = VersionControlHold::new(None, &ServerConfiguration::default());
        let now = Instant::now();
        assert_eq!(
            hold.decision(true, now),
            HoldDecision::WaitUntil(now + Duration::from_secs(3))
        );
        tokio::time::advance(Duration::from_secs(3)).await;
        assert_eq!(hold.decision(true, Instant::now()), HoldDecision::Expired);
        tokio::time::advance(Duration::from_secs(30)).await;
        assert_eq!(hold.decision(true, Instant::now()), HoldDecision::Expired);
        assert_eq!(hold.decision(false, Instant::now()), HoldDecision::Proceed);
        assert!(matches!(
            hold.decision(true, Instant::now()),
            HoldDecision::WaitUntil(_)
        ));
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
            lanes: crate::blocking::WorkerLanes::isolated(1, 60_000),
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
            lanes: crate::blocking::WorkerLanes::isolated(1, 60_000),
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
            lanes: crate::blocking::WorkerLanes::isolated(1, 60_000),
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
            for index in 0..1000 {
                std::fs::write(
                    root.join(format!("added-{index}.rs")),
                    "pub fn added() {}\n",
                )?;
            }
            let mut background = BackgroundValidation::new(&ServerConfiguration::default());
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
            "[server]\nvalidation_interval = \"1s\"\nversion_control_timeout = \"1ms\"\n",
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
            lanes: crate::blocking::WorkerLanes::isolated(1, 60_000),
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
                    .map(|(path, digest)| (path.clone(), digest)),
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
                                .map(|(path, digest)| (path.clone(), digest)),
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
