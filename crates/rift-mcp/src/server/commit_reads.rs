//! Commit preparations held until completion, independently of request waits.

use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use rift_error::{RiftError, errors};
use rift_protocol::error as wire;
use rift_server::ReadService;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{ConfigurationFileState, ResolvedWorkspace, RiftMcp, ServerSettings};
use crate::failure::{McpErrorExt as _, McpErrorFailExt as _};
use crate::output::ToolFailure;

/// One active build and at most two waiting selections per workspace.
const WAITING_COMMITS_MAX: usize = 2;

#[derive(Clone, PartialEq, Eq)]
pub(super) enum SourceStateKey {
    Commit,
    Index(Option<rift_protocol::file_identity::FileStat>),
    Checkout(Option<String>),
}
pub(super) type CommitBuild =
    std::pin::Pin<Box<dyn Future<Output = Result<Arc<ReadService>, RiftError>> + Send>>;

pub(super) fn source_key(
    root: &Path,
    selection: &rift_server::SourceStateSelection,
) -> SourceStateKey {
    if selection.cached {
        let stat = rift_history::Repository::open(root)
            .ok()
            .and_then(|repository| {
                std::fs::metadata(repository.administrative_directory().join("index"))
                    .ok()
                    .map(|metadata| rift_protocol::file_identity::FileStat::of(&metadata))
            });
        return SourceStateKey::Index(stat);
    }
    if selection.revision.is_none()
        && let Some(child) = &selection.submodule
    {
        return SourceStateKey::Checkout(
            rift_history::Repository::open(&root.join(child))
                .ok()
                .and_then(|repository| repository.resolve("HEAD").ok())
                .map(|commit| commit.commit_id()),
        );
    }
    SourceStateKey::Commit
}

pub(super) struct CommitSnapshot {
    pub(super) selection: rift_server::SourceStateSelection,
    pub(super) policy: u64,
    pub(super) source_key: SourceStateKey,
    pub(super) configuration: ConfigurationFileState,
    pub(super) documentation: rift_index::SnapshotDocumentation,
    /// The queue that holds this result until a reader takes it.
    pub(super) store: Weak<CommitSnapshots>,
    /// Only memory lookups can join an unfinished probe. A queued preparation
    /// can use its result once ready, but must never wait for a cancelled reader.
    pub(super) memory_probe: Option<tokio::sync::OnceCell<bool>>,
    pub(super) reads: OnceLock<Result<Arc<ReadService>, RiftError>>,
    pub(super) changed: tokio::sync::Notify,
    pub(super) files: Arc<AtomicUsize>,
    pub(super) readers: Arc<AtomicUsize>,
    pub(super) build: Mutex<Option<CommitBuild>>,
    pub(super) started: std::sync::atomic::AtomicBool,
}

impl CommitSnapshot {
    fn serves(&self, wanted: &Self) -> bool {
        self.selection == wanted.selection
            && self.policy == wanted.policy
            && self.source_key == wanted.source_key
            && self.configuration == wanted.configuration
            && self.documentation.serves(wanted.documentation)
    }

    fn limited(&self) -> bool {
        self.reads.get().is_some_and(|result| {
            result
                .as_ref()
                .is_ok_and(|reads| reads.workspace_index_handle().has_limited_lookups())
        })
    }

    /// The first delivery releases the queue's copy. Readers that already
    /// joined this preparation still own their handles to the same result.
    fn delivered(&self) {
        let Some(store) = self.store.upgrade() else {
            return;
        };
        let mut state = store
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state
            .ready
            .as_ref()
            .is_some_and(|(_, ready)| std::ptr::eq(ready.as_ref(), self))
        {
            state.ready = None;
            store.changed.notify_one();
        }
    }

    pub(super) fn progress(&self) -> String {
        let state = if self.selection.cached {
            "staged files".to_owned()
        } else {
            self.selection.revision.as_ref().map_or_else(
                || "selected files".to_owned(),
                |revision| format!("commit {}", revision.0),
            )
        };
        if self.started.load(Ordering::Acquire) {
            format!(
                "Preparing {state}: {} files read. Asking again continues this preparation.",
                self.files.load(Ordering::Relaxed)
            )
        } else {
            format!(
                "Waiting to prepare {state}. Asking again keeps its place; it starts when the earlier preparation ends."
            )
        }
    }

    fn preparing(&self) -> ToolFailure {
        errors::server::read_unavailable()
            .operation("revision preparation")
            .detail(self.progress())
            .error()
            .mcp()
            .tool_failure(wire::ErrorPhase::Read)
    }

    pub(super) async fn wait(&self, end: Instant) -> Result<Arc<ReadService>, ToolFailure> {
        struct Reader<'a>(&'a AtomicUsize);
        impl Drop for Reader<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::Release);
            }
        }

        self.readers.fetch_add(1, Ordering::AcqRel);
        let _reader = Reader(&self.readers);
        let ready = async {
            loop {
                let changed = self.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if let Some(reads) = self.reads.get() {
                    if self.limited() {
                        self.delivered();
                    }
                    return reads
                        .clone()
                        .map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Read));
                }
                #[cfg(test)]
                let _ = tests::WAITING.try_with(|waiting| waiting.notify_one());
                tokio::select! {
                    () = &mut changed => {},
                    () = crate::blocking::request_ended() => {
                        return errors::server::read_cancelled().error().mcp().tool_failure(wire::ErrorPhase::Read).fail();
                    }
                }
            }
        };
        Box::pin(tokio::time::timeout_at(end, ready))
            .await
            .map_err(|_| self.preparing())?
    }
}

#[derive(Default)]
struct Snapshots {
    active: Option<Arc<CommitSnapshot>>,
    waiting: std::collections::VecDeque<Arc<CommitSnapshot>>,
    // One finished commit is kept. Other finished snapshots belong only to their readers.
    ready: Option<(Instant, Arc<CommitSnapshot>)>,
    held: Vec<Weak<CommitSnapshot>>,
    running: bool,
}

impl Snapshots {
    fn existing(&mut self, wanted: &CommitSnapshot, idle: Duration) -> Option<Arc<CommitSnapshot>> {
        let now = Instant::now();
        if self.ready.as_ref().is_some_and(|(end, _)| now >= *end) {
            self.ready = None;
        }
        self.held.retain(|snapshot| snapshot.strong_count() > 0);
        if let Some(snapshot) = self
            .active
            .iter()
            .cloned()
            .chain(self.waiting.iter().cloned())
            .chain(self.ready.iter().map(|(_, ready)| Arc::clone(ready)))
            .chain(
                self.held
                    .iter()
                    .filter_map(Weak::upgrade)
                    .filter(|held| wanted.memory_probe.is_some() || held.reads.get().is_some())
                    .filter(|held| !held.limited()),
            )
            .find(|held| held.serves(wanted))
        {
            if let Some((end, held)) = self.ready.as_mut()
                && Arc::ptr_eq(held, &snapshot)
            {
                *end = now + idle;
            }
            return Some(snapshot);
        }
        None
    }
}

#[derive(Default)]
pub(crate) struct CommitSnapshots {
    state: Mutex<Snapshots>,
    changed: tokio::sync::Notify,
}

impl std::fmt::Debug for CommitSnapshots {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        output
            .debug_struct("CommitSnapshots")
            .finish_non_exhaustive()
    }
}

impl CommitSnapshots {
    /// Release the cached commit under memory pressure. Active readers
    /// retain their own handles, and no pending build loses its turn.
    pub(crate) fn release_ready(&self) -> bool {
        let released = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .ready
            .take();
        if released.is_some() {
            self.changed.notify_one();
        }
        released.is_some()
    }

    /// Reuse a preparation before probing the published index. A probe itself
    /// stays out of the queue and lives only as long as its readers.
    pub(super) fn memory(
        &self,
        server: &RiftMcp,
        resolved: &ResolvedWorkspace,
        mut wanted: CommitSnapshot,
    ) -> Arc<CommitSnapshot> {
        let idle = idle_timeout(server, resolved);
        wanted.memory_probe = Some(tokio::sync::OnceCell::new());
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(snapshot) = state.existing(&wanted, idle) {
            return snapshot;
        }
        let snapshot = Arc::new(wanted);
        state.held.push(Arc::downgrade(&snapshot));
        snapshot
    }

    pub(super) fn shared(
        self: &Arc<Self>,
        server: &RiftMcp,
        resolved: &ResolvedWorkspace,
        wanted: CommitSnapshot,
    ) -> Result<Arc<CommitSnapshot>, ToolFailure> {
        let mut task_slot = server
            .validation
            .commit_task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if server.validation.cancellation.is_cancelled() {
            return errors::server::read_cancelled()
                .error()
                .mcp()
                .tool_failure(wire::ErrorPhase::Read)
                .fail();
        }
        let (snapshot, task) = self.register(
            wanted,
            server.validation.cancellation.clone(),
            idle_timeout(server, resolved),
            |wanted| {
                server.build_source_state(
                    resolved,
                    wanted.selection.clone(),
                    wanted.documentation,
                    (Arc::clone(&wanted.files), Arc::clone(&wanted.readers)),
                    wanted.policy,
                    wanted.source_key.clone(),
                )
            },
        )?;
        if let Some(task) = task {
            *task_slot = Some(task);
        }
        Ok(snapshot)
    }

    fn register(
        self: &Arc<Self>,
        mut wanted: CommitSnapshot,
        stopping: CancellationToken,
        idle: Duration,
        build: impl FnOnce(&CommitSnapshot) -> Result<CommitBuild, ToolFailure>,
    ) -> Result<(Arc<CommitSnapshot>, Option<tokio::task::JoinHandle<()>>), ToolFailure> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(snapshot) = state.existing(&wanted, idle) {
            return Ok((snapshot, None));
        }
        if state.active.is_some() && state.waiting.len() >= WAITING_COMMITS_MAX {
            return errors::server::read_unavailable()
                .operation("revision preparation")
                .detail(
                    "The commit preparation queue is full. Ask again once a preparation finishes.",
                )
                .error()
                .mcp()
                .tool_failure(wire::ErrorPhase::Read)
                .fail();
        }
        wanted.store = Arc::downgrade(self);
        let build = build(&wanted)?;
        *wanted
            .build
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(build);
        let snapshot = Arc::new(wanted);
        if state.active.is_some() {
            state.waiting.push_back(Arc::clone(&snapshot));
        } else {
            state.active = Some(Arc::clone(&snapshot));
        }
        let task = if state.running {
            None
        } else {
            state.running = true;
            let store = Arc::clone(self);
            Some(tokio::spawn(async move {
                store.run(stopping, idle).await;
            }))
        };
        drop(state);
        self.changed.notify_one();
        Ok((snapshot, task))
    }

    async fn run(self: Arc<Self>, stopping: CancellationToken, idle: Duration) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let (snapshot, end) = {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if stopping.is_cancelled() {
                    let pending = state
                        .active
                        .take()
                        .into_iter()
                        .chain(state.waiting.drain(..));
                    for snapshot in pending {
                        let _ = snapshot
                            .reads
                            .set(Err(errors::server::read_cancelled().error()));
                        snapshot.changed.notify_waiters();
                    }
                    state.ready = None;
                    state.running = false;
                    return;
                }
                if state
                    .ready
                    .as_ref()
                    .is_some_and(|(end, _)| Instant::now() >= *end)
                {
                    state.ready = None;
                }
                if state.active.is_none() && state.ready.is_none() {
                    state.running = false;
                    return;
                }
                (
                    state.active.clone(),
                    state.ready.as_ref().map(|(end, _)| *end),
                )
            };
            if let Some(snapshot) = snapshot {
                snapshot.started.store(true, Ordering::Release);
                let build = snapshot
                    .build
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                let Some(build) = build else {
                    return;
                };
                let result = tokio::spawn(build).await.unwrap_or_else(|error| {
                    Err(errors::server::read_task()
                        .operation("revision preparation")
                        .detail(error.to_string())
                        .error())
                });
                let success = result.is_ok();
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                // Publish and retain under the same lock that delivery takes.
                // A fast reader cannot release a result before it is retained.
                let _ = snapshot.reads.set(result);
                state.active = state.waiting.pop_front();
                if success && !stopping.is_cancelled() {
                    state.ready = Some((Instant::now() + idle, Arc::clone(&snapshot)));
                    if !snapshot.limited() {
                        state.held.push(Arc::downgrade(&snapshot));
                    }
                }
                drop(state);
                snapshot.changed.notify_waiters();
            } else if let Some(end) = end {
                tokio::select! {
                    () = stopping.cancelled() => {},
                    () = &mut changed => {},
                    () = tokio::time::sleep_until(end) => {},
                }
            }
        }
    }
}

/// A preparation whose configuration or selected files changed can be asked for again.
pub(super) fn selection_changed() -> RiftError {
    errors::server::read_unavailable()
        .operation("revision preparation")
        .detail("Configuration or selected files changed during preparation. Ask again for the current selection.")
        .error()
}

fn idle_timeout(server: &RiftMcp, resolved: &ResolvedWorkspace) -> Duration {
    server.validation.server_settings().map_or_else(
        || {
            crate::server_settings::idle_timeout(
                &resolved.published.configuration.server_configuration(),
            )
        },
        ServerSettings::idle_timeout,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rift_core::SourceVisibility;
    use rift_index::WorkspaceIndexLimits;
    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    fn wanted(revision: &str) -> CommitSnapshot {
        CommitSnapshot {
            selection: rift_server::SourceStateSelection {
                revision: Some(rift_protocol::read::RevisionId(revision.to_owned())),
                cached: false,
                submodule: None,
            },
            policy: 0,
            source_key: SourceStateKey::Commit,
            configuration: ConfigurationFileState::Missing,
            documentation: rift_index::SnapshotDocumentation::LeftOut,
            store: std::sync::Weak::new(),
            memory_probe: None,
            reads: OnceLock::new(),
            changed: tokio::sync::Notify::new(),
            files: Arc::default(),
            readers: Arc::default(),
            build: Mutex::new(None),
            started: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// The revision of the build that runs now.
    fn active_revision(store: &CommitSnapshots) -> Option<String> {
        store
            .state
            .lock()
            .expect("state")
            .active
            .as_ref()
            .and_then(|held| held.selection.revision.as_ref())
            .map(|revision| revision.0.clone())
    }

    fn reads(root: &Path) -> Result<Arc<ReadService>, RiftError> {
        ReadService::build(
            root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            rift_protocol::configuration::HistoryConfiguration::default(),
        )
        .map(Arc::new)
    }

    #[tokio::test(start_paused = true)]
    async fn a_started_commit_survives_readers_and_expires_after_idle() -> TestResult {
        let directory = tempfile::tempdir()?;
        let reads = reads(directory.path())?;
        let store = Arc::new(CommitSnapshots::default());
        let stop = CancellationToken::new();
        let idle = Duration::from_secs(60);
        let (started, begun) = tokio::sync::oneshot::channel();
        let (release, held) = tokio::sync::oneshot::channel();
        let built = Arc::clone(&reads);
        let (first, task) = store.register(wanted("HEAD"), stop.clone(), idle, |_| {
            Ok(Box::pin(async move {
                let _ = started.send(());
                let _ = held.await;
                Ok(built)
            }))
        })?;
        begun.await?;
        first.files.store(3, Ordering::Relaxed);
        let refusal = first
            .wait(Instant::now())
            .await
            .expect_err("the build is held");
        assert!(refusal.to_string().contains("3 files read"));
        assert!(refusal.to_string().contains("Asking again continues"));
        let (joined, _) = store.register(wanted("HEAD"), stop.clone(), idle, |_| {
            panic!("one builder")
        })?;
        assert!(Arc::ptr_eq(&first, &joined));
        drop((first, joined));
        release.send(()).map_err(|()| "release the build")?;
        let (later, _) = store.register(wanted("HEAD"), stop.clone(), idle, |_| {
            panic!("started work stays findable")
        })?;
        assert!(Arc::ptr_eq(
            &later.wait(Instant::now() + idle).await?,
            &reads
        ));
        drop(later);
        let (repeated, _) = store.register(wanted("HEAD"), stop.clone(), idle, |_| {
            panic!("the finished commit is retained")
        })?;
        assert!(Arc::ptr_eq(&repeated.wait(Instant::now()).await?, &reads));
        drop(repeated);
        tokio::time::advance(idle).await;
        task.ok_or("owned task")?.await?;
        assert!(store.state.lock().expect("state").ready.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn pressure_releases_a_finished_commit_without_interrupting_a_reader() -> TestResult {
        let directory = tempfile::tempdir()?;
        let reads = reads(directory.path())?;
        let store = Arc::new(CommitSnapshots::default());
        let built = Arc::clone(&reads);
        let idle = Duration::from_secs(60);
        let (reader, task) =
            store.register(wanted("HEAD"), CancellationToken::new(), idle, |_| {
                Ok(Box::pin(async move { Ok(built) }))
            })?;
        let end = Instant::now() + idle;
        let _ = reader.wait(end).await?;
        assert!(store.release_ready());
        assert!(!store.release_ready());
        assert!(Arc::ptr_eq(&reader.wait(end).await?, &reads));
        tokio::time::timeout_at(end, task.ok_or("owned task")?).await??;
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_commit_is_reported_to_waiters_and_built_again() -> TestResult {
        let store = Arc::new(CommitSnapshots::default());
        let stop = CancellationToken::new();
        let idle = Duration::from_secs(60);
        let failed = || errors::server::read_cancelled().error();
        let (first, task) = store.register(wanted("HEAD"), stop.clone(), idle, |_| {
            Ok(Box::pin(async move { Err(failed()) }))
        })?;
        assert!(first.wait(Instant::now() + idle).await.is_err());
        let (again, _) = store.register(wanted("HEAD"), stop.clone(), idle, |_| {
            Ok(Box::pin(async move { Err(failed()) }))
        })?;
        assert!(!Arc::ptr_eq(&first, &again));
        assert!(again.wait(Instant::now() + idle).await.is_err());
        stop.cancel();
        task.ok_or("owned task")?.await?;
        Ok(())
    }
    #[tokio::test]
    async fn queued_commits_start_in_order_after_their_readers_leave() -> TestResult {
        let directory = tempfile::tempdir()?;
        let reads = reads(directory.path())?;
        let store = Arc::new(CommitSnapshots::default());
        let stop = CancellationToken::new();
        let idle = Duration::from_secs(60);
        let (began, first_started) = tokio::sync::oneshot::channel();
        let (release, held) = tokio::sync::oneshot::channel();
        let built = Arc::clone(&reads);
        let (first, task) = store.register(wanted("first"), stop.clone(), idle, |_| {
            Ok(Box::pin(async move {
                let _ = began.send(());
                let _ = held.await;
                Ok(built)
            }))
        })?;
        first_started.await?;
        let (began, second_started) = tokio::sync::oneshot::channel();
        let (release_second, held) = tokio::sync::oneshot::channel();
        let built = Arc::clone(&reads);
        let (second, _) = store.register(wanted("second"), stop.clone(), idle, |_| {
            Ok(Box::pin(async move {
                let _ = began.send(());
                let _ = held.await;
                Ok(built)
            }))
        })?;
        assert!(
            second
                .wait(Instant::now())
                .await
                .expect_err("queued")
                .to_string()
                .contains("Waiting to prepare commit second")
        );
        let (began, third_started) = tokio::sync::oneshot::channel();
        let stopping = stop.clone();
        let (third, _) = store.register(wanted("third"), stop.clone(), idle, |_| {
            Ok(Box::pin(async move {
                let _ = began.send(());
                stopping.cancelled().await;
                Err(errors::server::read_cancelled().error())
            }))
        })?;
        assert_eq!(
            store.state.lock().expect("state").waiting.len(),
            WAITING_COMMITS_MAX
        );
        assert!(
            store
                .register(wanted("fourth"), stop.clone(), idle, |_| panic!(
                    "queue is full"
                ))
                .is_err()
        );
        let first_weak = Arc::downgrade(&first);
        let second_weak = Arc::downgrade(&second);
        drop((first, second, third));
        release.send(()).map_err(|()| "release first")?;
        first_weak
            .upgrade()
            .ok_or("started first")?
            .wait(Instant::now() + idle)
            .await?;
        assert_eq!(active_revision(&store).as_deref(), Some("second"));
        second_started.await?;
        let (first, _) = store.register(wanted("first"), stop.clone(), idle, |_| {
            panic!("first is ready")
        })?;
        assert!(Arc::ptr_eq(&first.wait(Instant::now()).await?, &reads));
        let (second, _) = store.register(wanted("second"), stop.clone(), idle, |_| {
            panic!("second is running")
        })?;
        assert!(Arc::ptr_eq(
            &second,
            &second_weak.upgrade().ok_or("running second")?
        ));
        drop(second);
        release_second.send(()).map_err(|()| "release second")?;
        second_weak
            .upgrade()
            .ok_or("started second")?
            .wait(Instant::now() + idle)
            .await?;
        assert_eq!(active_revision(&store).as_deref(), Some("third"));
        third_started.await?;
        let (second, _) = store.register(wanted("second"), stop.clone(), idle, |_| {
            panic!("second is ready")
        })?;
        assert!(Arc::ptr_eq(&second.wait(Instant::now()).await?, &reads));
        stop.cancel();
        task.ok_or("owned task")?.await?;
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_reports_cancelled_active_and_waiting_commits() -> TestResult {
        let store = Arc::new(CommitSnapshots::default());
        let stop = CancellationToken::new();
        let idle = Duration::from_secs(60);
        let stopping = stop.clone();
        let (began, started) = tokio::sync::oneshot::channel();
        let (first, task) = store.register(wanted("first"), stop.clone(), idle, |_| {
            Ok(Box::pin(async move {
                let _ = began.send(());
                stopping.cancelled().await;
                Err(errors::server::read_cancelled().error())
            }))
        })?;
        started.await?;
        let (second, _) = store.register(wanted("second"), stop.clone(), idle, |_| {
            Ok(Box::pin(async {
                panic!("shutdown must not start a queued build")
            }))
        })?;
        stop.cancel();
        task.ok_or("owned task")?.await?;
        for snapshot in [first, Arc::clone(&second)] {
            let Err(ToolFailure::Registered(failure, phase)) = snapshot.wait(Instant::now()).await
            else {
                return Err("shutdown must retain the registered cancellation".into());
            };
            assert_eq!(
                failure.registered().slug(),
                errors::server::read_cancelled::SLUG
            );
            assert_eq!(phase, wire::ErrorPhase::Read);
        }
        assert!(!second.started.load(Ordering::Acquire));
        assert!(store.state.lock().expect("state").ready.is_none());
        Ok(())
    }

    async fn fixture(
        configuration: &str,
    ) -> TestResult<(tempfile::TempDir, RiftMcp, ResolvedWorkspace)> {
        let directory = tempfile::tempdir()?;
        rift_history::fixture::init(directory.path());
        crate::server::hermetic_workspace(directory.path(), configuration)?;
        std::fs::write(
            directory.path().join("index.ts"),
            "export function known() {}",
        )?;
        rift_history::fixture::commit_all(directory.path(), "introduce known");
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        let resolved = server
            .published_workspace(
                wire::ErrorPhase::Read,
                server.request_deadline().await,
                crate::server::StoreRead::Unread,
            )
            .await?;
        Ok((directory, server, resolved))
    }

    tokio::task_local! {
        pub(super) static WAITING: Arc<tokio::sync::Notify>;
    }

    #[tokio::test]
    async fn a_revision_search_gets_its_tool_time_after_preparation() -> TestResult {
        use rift_protocol::query::{QueryParams, QueryReadResult};

        let (directory, server, resolved) =
            fixture("[server.timeouts]\nindex = '10s'\nsearch = '2s'\n").await?;
        let commit = rift_history::Repository::open(directory.path())?
            .resolve("HEAD")?
            .commit_id();
        let mut selected = wanted(&commit);
        selected.policy = server.validation.commit_policy.load(Ordering::SeqCst);
        selected.configuration = resolved.published.configuration.file_state.clone();
        selected.documentation = rift_index::SnapshotDocumentation::Collected;
        selected.files.store(3, Ordering::Relaxed);
        let stop = server.validation.cancellation.clone();
        let _stop = stop.clone().drop_guard();
        let (started, begun) = tokio::sync::oneshot::channel();
        let (release, held) = tokio::sync::oneshot::channel();
        let (_snapshot, task) = server.commit_snapshots.register(
            selected,
            stop.clone(),
            Duration::from_secs(60),
            |snapshot| {
                let build = server.build_source_state(
                    &resolved,
                    snapshot.selection.clone(),
                    snapshot.documentation,
                    (Arc::clone(&snapshot.files), Arc::clone(&snapshot.readers)),
                    snapshot.policy,
                    snapshot.source_key.clone(),
                )?;
                Ok(Box::pin(async move {
                    let _ = started.send(());
                    let _ = held.await;
                    build.await
                }))
            },
        )?;
        begun.await?;
        let query = QueryParams {
            revision: Some(rift_protocol::revision::Revision::commit(&commit)?),
            query: "ASK { ?s a :Symbol }".to_owned(),
            ..Default::default()
        };
        let mut release = Some(release);
        for expire in [true, false] {
            let waiting = Arc::new(tokio::sync::Notify::new());
            let answer = async {
                let result = server.graph_query(query.clone()).await?;
                assert!(matches!(result.0.result, QueryReadResult::Results(_)));
                let deadline = server.request_deadline().await;
                assert_eq!(deadline.budget(), Duration::from_secs(2));
                Ok::<_, ToolFailure>(())
            };
            let mut request = Box::pin(server.timed_request(
                Instant::now(),
                "search",
                WAITING.scope(Arc::clone(&waiting), answer),
            ));
            tokio::select! {
                () = waiting.notified() => {}
                result = &mut request => panic!("search bypassed the preparation: {result:?}"),
            }
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(if expire { 11 } else { 3 })).await;
            tokio::time::resume();
            if expire {
                let failure = request.await.expect_err("the index deadline elapsed");
                let detail = failure.to_string();
                assert!(detail.contains("server.timeouts.index"), "{detail}");
                assert!(detail.contains("3 files read"), "{detail}");
            } else {
                release
                    .take()
                    .ok_or("release")?
                    .send(())
                    .map_err(|()| "build ended")?;
                request.await??;
            }
        }
        stop.cancel();
        task.ok_or("owned snapshot task")?.await?;
        Ok(())
    }

    #[tokio::test]
    async fn head_reads_use_memory_before_preparation_admission() -> TestResult {
        let (_directory, server, resolved) = fixture("[global]\nenabled = false\n").await?;
        let store = Arc::clone(&server.commit_snapshots);
        let stop = server.validation.cancellation.clone();
        let _stop = stop.clone().drop_guard();
        let idle = Duration::from_secs(60);
        let (began, started) = tokio::sync::oneshot::channel();
        let (release, held) = tokio::sync::oneshot::channel();
        let built = Arc::clone(&resolved.published.reads);
        let (first, task) = store.register(wanted("first"), stop.clone(), idle, |_| {
            Ok(Box::pin(async move {
                let _ = began.send(());
                let _ = held.await;
                Ok(built)
            }))
        })?;
        started.await?;
        for revision in ["second", "third"] {
            let _ = store.register(wanted(revision), stop.clone(), idle, |_| {
                Ok(Box::pin(async {
                    panic!("queued preparation stays behind the held build")
                }))
            })?;
        }
        assert_eq!(
            store.state.lock().expect("state").waiting.len(),
            WAITING_COMMITS_MAX
        );
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let snapshot = server
            .commit_snapshot(
                &resolved,
                wanted("HEAD").selection,
                rift_index::SnapshotDocumentation::LeftOut,
            )
            .await?;
        assert!(
            snapshot.reads.get().is_some_and(Result::is_ok),
            "HEAD answered before the held build ended"
        );
        assert!(Arc::ptr_eq(
            store
                .state
                .lock()
                .expect("state")
                .active
                .as_ref()
                .ok_or("held build")?,
            &first
        ));
        drop(recorder);
        let queues = drain
            .queued_records()
            .into_iter()
            .filter(|record| record.operation() == "worker.queue")
            .map(|record| serde_json::from_str::<serde_json::Value>(record.fields()))
            .collect::<Result<Vec<_>, _>>()?;
        let resolution = queues
            .iter()
            .find(|fields| fields["work"] == "revision resolution" && fields["lane"].is_string())
            .ok_or("revision resolution records its lane")?;
        assert_eq!(resolution["lane"], "read");
        stop.cancel();
        release.send(()).map_err(|()| "release the build")?;
        task.ok_or("owned task")?.await?;
        Ok(())
    }

    #[tokio::test]
    async fn disabled_history_refuses_before_resolving_a_revision() -> TestResult {
        let (_directory, server, resolved) =
            fixture("[providers.history]\nenabled = false\n").await?;
        let result = server
            .commit_snapshot(
                &resolved,
                wanted("missing-revision").selection,
                rift_index::SnapshotDocumentation::LeftOut,
            )
            .await;
        let Err(ToolFailure::Registered(failure, phase)) = result else {
            return Err("disabled history must refuse the revision read".into());
        };
        assert_eq!(
            failure.registered().slug(),
            errors::server::read_unsupported::SLUG
        );
        assert_eq!(phase, wire::ErrorPhase::Read);
        Ok(())
    }

    #[tokio::test]
    async fn a_changed_preparation_reports_a_registered_refusal_to_ask_again() -> TestResult {
        enum Change {
            Policy,
            Configuration,
            Staged,
        }
        for change in [Change::Policy, Change::Configuration, Change::Staged] {
            let (directory, server, resolved) = fixture("").await?;
            let mut selection = wanted("HEAD").selection;
            if matches!(change, Change::Staged) {
                selection.cached = true;
                selection.revision = None;
            }
            let staged = source_key(directory.path(), &selection);
            let build = server.build_source_state(
                &resolved,
                selection,
                rift_index::SnapshotDocumentation::Collected,
                (Arc::default(), Arc::default()),
                server.validation.commit_policy.load(Ordering::SeqCst),
                staged,
            )?;
            match change {
                Change::Policy => {
                    server
                        .validation
                        .commit_policy
                        .fetch_add(1, Ordering::SeqCst);
                }
                Change::Configuration => std::fs::write(
                    directory.path().join("rift.toml"),
                    "[global]\nenabled = false\n",
                )?,
                Change::Staged => {
                    let repository = rift_history::Repository::open(directory.path())?;
                    std::fs::write(
                        repository.administrative_directory().join("index"),
                        "changed",
                    )?;
                }
            }
            let snapshot = wanted("HEAD");
            let error = build
                .await
                .expect_err("the selection changed before preparation began");
            assert_eq!(error.slug(), errors::server::read_unavailable::SLUG);
            assert!(snapshot.reads.set(Err(error)).is_ok());
            for _ in 0..2 {
                let Err(ToolFailure::Registered(failure, phase)) =
                    snapshot.wait(Instant::now()).await
                else {
                    return Err(
                        "every reader must receive the registered preparation failure".into(),
                    );
                };
                assert_eq!(
                    failure.registered().slug(),
                    errors::server::read_unavailable::SLUG
                );
                assert_eq!(phase, wire::ErrorPhase::Read);
                assert!(failure.to_string().contains("Ask again"));
            }
        }
        Ok(())
    }

    /// #2082: staged and child snapshots survive a reader and serve later edge questions.
    #[tokio::test]
    async fn staged_and_child_edges_reuse_a_preparation_after_its_reader_leaves() -> TestResult {
        for cached in [true, false] {
            let directory = tempfile::tempdir()?;
            rift_history::fixture::init(directory.path());
            crate::server::hermetic_workspace(directory.path(), "[global]\nenabled = false\n")?;
            std::fs::write(
                directory.path().join("index.ts"),
                "export function known() {}",
            )?;
            if !cached {
                let child = directory.path().join("child");
                std::fs::create_dir(&child)?;
                rift_history::fixture::init(&child);
                std::fs::write(child.join("index.ts"), "export function known() {}")?;
                rift_history::fixture::commit_all(&child, "child source");
            }
            rift_history::fixture::commit_all(directory.path(), "source and child checkout");
            let server =
                RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
            let resolved = server
                .published_workspace(
                    wire::ErrorPhase::Read,
                    server.request_deadline().await,
                    crate::server::StoreRead::Unread,
                )
                .await?;
            let stop = server.validation.cancellation.clone();
            let _stop = stop.clone().drop_guard();
            let selection = rift_server::SourceStateSelection {
                revision: None,
                cached,
                submodule: (!cached).then(|| "child".to_owned()),
            };
            let root = server.root.clone();
            let selected = selection.clone();
            let key = server
                .lanes
                .read
                .run_while_awaited("test selection", move |_| Ok(source_key(&root, &selected)))
                .await?;
            let mut wanted = wanted("HEAD");
            wanted.selection = selection;
            wanted.source_key = key;
            wanted.configuration = resolved.published.configuration.file_state.clone();
            wanted.policy = server.validation.commit_policy.load(Ordering::SeqCst);
            let (release, held) = tokio::sync::oneshot::channel();
            let build = server.build_source_state(
                &resolved,
                wanted.selection.clone(),
                wanted.documentation,
                (Arc::clone(&wanted.files), Arc::clone(&wanted.readers)),
                wanted.policy,
                wanted.source_key.clone(),
            )?;
            let store = Arc::clone(&server.commit_snapshots);
            let (first, task) =
                store.register(wanted, stop.clone(), Duration::from_secs(60), |_| {
                    Ok(Box::pin(async move {
                        let _ = held.await;
                        build.await
                    }))
                })?;
            let refusal = first
                .wait(Instant::now())
                .await
                .expect_err("the build is held");
            assert!(refusal.to_string().contains("Asking again"));
            release.send(()).map_err(|()| "release snapshot")?;
            first.wait(Instant::now() + Duration::from_secs(30)).await?;
            let before = super::super::SOURCE_STATE_BUILDS.get();
            let selector = if cached {
                "cached=true"
            } else {
                "submodule=child"
            };
            let request = serde_json::from_value(serde_json::json!({
                "fqdn": "rift://symbol/typescript/index#known",
                "source": format!("rift://source?namespace=local&{selector}&path=index.ts")
            }))?;
            let answer = Box::pin(server.read_edges(request)).await?;
            assert!(!answer.0.symbols.is_empty());
            assert_eq!(
                super::super::SOURCE_STATE_BUILDS.get(),
                before,
                "the shared build is reused"
            );
            stop.cancel();
            task.ok_or("owned snapshot task")?.await?;
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_finished_limited_commit_waits_for_its_readers() -> TestResult {
        let directory = tempfile::tempdir()?;
        std::fs::write(
            directory.path().join("run.ts"),
            "function leaf() {} export function run() { leaf(); }",
        )?;
        let partial =
            rift_analysis::ResolutionBudget::new(1, || false).enter(|| reads(directory.path()))?;
        assert!(partial.workspace_index_handle().has_limited_lookups());
        let store = Arc::new(CommitSnapshots::default());
        let stop = CancellationToken::new();
        let idle = Duration::from_secs(60);
        let built = Arc::clone(&partial);
        let (release, held) = tokio::sync::oneshot::channel();
        let (first, task) = store.register(wanted("HEAD"), stop.clone(), idle, |_| {
            Ok(Box::pin(async move {
                let _ = held.await;
                Ok(built)
            }))
        })?;
        let refusal = first
            .wait(Instant::now())
            .await
            .expect_err("the reader times out");
        assert!(refusal.to_string().contains("Asking again"));
        drop(first);
        release.send(()).map_err(|()| "release the build")?;
        while active_revision(&store).is_some() {
            tokio::task::yield_now().await;
        }
        let ask_again = || {
            store.register(wanted("HEAD"), stop.clone(), idle, |_| {
                panic!("the finished commit must be handed to the reader")
            })
        };
        let (later, _) = ask_again()?;
        let (joined, _) = ask_again()?;
        assert!(Arc::ptr_eq(&later, &joined));
        for reader in [&later, &joined] {
            assert!(Arc::ptr_eq(&reader.wait(Instant::now()).await?, &partial));
        }
        assert!(store.state.lock().expect("state").ready.is_none());
        let complete = reads(directory.path())?;
        let built = Arc::clone(&complete);
        let (next, another) = store.register(wanted("HEAD"), stop.clone(), idle, |_| {
            Ok(Box::pin(async move { Ok(built) }))
        })?;
        assert!(Arc::ptr_eq(
            &next.wait(Instant::now() + idle).await?,
            &complete
        ));
        stop.cancel();
        task.ok_or("first task")?.await?;
        if let Some(task) = another {
            task.await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_borrowed_revision_returns_the_worker_between_files() -> TestResult {
        borrowed_revision(true).await
    }

    #[tokio::test]
    async fn a_revision_without_a_reader_stops_borrowing() -> TestResult {
        borrowed_revision(false).await
    }

    async fn borrowed_revision(wait_for_file: bool) -> TestResult {
        use futures_util::FutureExt as _;
        use rift_protocol::configuration::{ByteSize, ServerConfiguration};

        let (directory, mut server, resolved) = fixture("").await?;
        let root = directory.path();
        for n in 0..3 {
            std::fs::write(root.join(format!("more{n}.ts")), "export const beacon = 1;")?;
        }
        rift_history::fixture::commit_all(root, "more files");
        let commit = rift_history::Repository::open(root)?
            .resolve("HEAD")?
            .commit_id();
        let mut settings = ServerConfiguration::default();
        settings.limits.cpu = 1;
        settings.limits.memory =
            ByteSize::from_bytes(rift_search::sparql::COMPUTED_BYTES_MAX as u64);
        server.lanes = crate::blocking::WorkerLanes::for_configuration(&settings, None)?;
        let snapshot = wanted(&commit);
        let mut job = server.build_source_state(
            &resolved,
            snapshot.selection.clone(),
            rift_index::SnapshotDocumentation::Collected,
            (Arc::clone(&snapshot.files), Arc::clone(&snapshot.readers)),
            server.validation.commit_policy.load(Ordering::SeqCst),
            SourceStateKey::Commit,
        )?;
        let files = Arc::clone(&snapshot.files);
        let collection = server.lanes.collection.clone();
        let (entered, started) = tokio::sync::oneshot::channel();
        let (offer, turns) = std::sync::mpsc::channel();
        let (first, borrowed) = tokio::sync::oneshot::channel();
        let build = tokio::spawn(async move {
            collection
                .run("file turns", move || {
                    let _ = entered.send(());
                    turns.recv().expect("offer first turn");
                    rift_index::read_turn();
                    let _ = first.send(files.load(Ordering::Acquire));
                    turns.recv().expect("offer second turn");
                    rift_index::read_turn();
                    Ok(files.load(Ordering::Acquire))
                })
                .await
        });
        started.await?;
        let mut reader = Some(Box::pin(
            snapshot.wait(Instant::now() + Duration::from_secs(60)),
        ));
        assert!(
            reader
                .as_mut()
                .expect("reader")
                .as_mut()
                .now_or_never()
                .is_none()
        );
        assert!(job.as_mut().now_or_never().is_none());
        if !wait_for_file {
            drop(reader.take());
        }
        offer.send(())?;
        let expected = usize::from(wait_for_file);
        assert_eq!(borrowed.await?, expected, "files read on the first loan");
        assert!(job.as_mut().now_or_never().is_none());
        drop(reader);
        let count = Arc::clone(&snapshot.files);
        let mut current = Box::pin(
            server
                .lanes
                .read
                .run_while_awaited("current symbol", move |_| Ok(count.load(Ordering::Acquire))),
        );
        assert!(current.as_mut().now_or_never().is_none());
        offer.send(())?;
        assert_eq!(build.await??, expected);
        assert_eq!(current.await?, expected);
        job.await?;
        assert!(snapshot.files.load(Ordering::Acquire) >= 3);
        Ok(())
    }
}
