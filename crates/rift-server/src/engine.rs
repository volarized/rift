//! The pool of language engine sessions the server holds across requests.
//!
//! One [`EngineSlot`] exists per accepted LSP process definition. A slot
//! spawns its engine on the first request for a language bound to it, reuses
//! the running session across requests, and replaces an engine that ended,
//! failed to start, or stopped answering within the budget its
//! `restart` table states. The pool never invents an engine: a language no
//! accepted binding names a process for answers no slot, and the caller turns
//! that absence into its own refusal.
//!
//! The slot is also where every transient condition between Rift and one
//! engine is absorbed. [`EngineSlot::request`] runs the caller's operation
//! again while the engine answers provisionally, with nothing, or with a refusal, under
//! that process's `retry` table, and starts a replacement engine under its
//! `restart` table when the one it has
//! dies. It also sends an operation again under configured retry policy
//! when an engine answers nothing. Progress does not bind announced work
//! to one semantic request, so an empty answer stays provisional.
//! Callers hold no retry loop of their own: an operation returns
//! either the engine's settled answer or the failure that outlasted the
//! whole budget.
//!
//! Locking: each slot owns one Tokio mutex over its own session and its own
//! restart budget, and the pool holds no lock spanning two slots. A request
//! holds that slot's lock for the whole conversation - across a spawn, a
//! restart, and any wait an operation takes between its own attempts - so
//! requests for one engine serialize while requests for other engines
//! proceed untouched. No std lock is held across an await anywhere in the
//! pool.

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use lsp_types::FileChangeType;
use rift_core::ProjectPath;
use rift_error::{RiftError, errors};
use rift_index::{PathChange, PathChanges};
use rift_lsp::session::{EngineLaunch, EngineSession};
use rift_protocol::configuration::{
    CommandInput, EmbeddedEngine, LspConfiguration, LspPackageManager,
};
use rift_protocol::map::LspState;
use rift_protocol::read::Language;
use rift_protocol::retry::{RETRY_ATTEMPTS_MAX, RestartPolicy, RetryPolicy};
use tokio::sync::{Mutex, watch};
use tokio::task::JoinSet;
use tokio::time::Instant;

use rift_lsp::session::EngineReadiness;

/// One step of an engine exchange: a future borrowing the session it runs on.
pub(crate) type SessionFuture<'session, T> =
    std::pin::Pin<Box<dyn Future<Output = T> + Send + 'session>>;

/// Where one engine walk stops waiting for an answer.
#[derive(Clone, Copy, Debug)]
pub enum EngineWalkDeadline {
    /// An exchange may make its first attempt when the slot is free. The instant bounds retries.
    RetryUntil(Instant),
    /// The slot must be acquired before the instant. The same instant bounds retries.
    AdmitBefore(Instant),
}

impl EngineWalkDeadline {
    const fn end(self) -> Instant {
        match self {
            Self::RetryUntil(end) | Self::AdmitBefore(end) => end,
        }
    }
}

impl From<Instant> for EngineWalkDeadline {
    fn from(end: Instant) -> Self {
        Self::RetryUntil(end)
    }
}

/// How many distinct changed paths one slot holds for its live session before it
/// replaces the session instead: a replacement reads every file from disk at its start.
const OWED_CHANGES_MAX: usize = 16_384;

fn begin_immediately(_session: &mut EngineSession) -> SessionFuture<'_, Result<(), RiftError>> {
    Box::pin(async { Ok(()) })
}

fn finish_immediately(_session: &mut EngineSession) -> SessionFuture<'_, ()> {
    Box::pin(async {})
}

/// The language engines one workspace serves, spawned lazily and reused.
///
/// Dropping the pool without [`EnginePool::shutdown`] still kills every
/// running child through the session's kill-on-drop arming; `shutdown` is
/// the graceful path that also asks each engine to exit first.
#[derive(Debug)]
pub struct EnginePool {
    admission: Arc<Admission>,
    engines: BTreeMap<LspProcessKey, Arc<EngineSlot>>,
    served: BTreeMap<String, LspProcessKey>,
}

/// Identity of one accepted LSP process definition.
///
/// Named definitions and inline definitions remain different even when
/// their visible text is equal. Inline text is one exact language identity
/// segment.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum LspProcessKey {
    /// Key from one shared top-level `[lsp.<name>]` definition.
    Named(String),
    /// Exact language identity owning one inline LSP definition.
    Inline(String),
}

impl LspProcessKey {
    /// Key for one named top-level LSP definition.
    #[must_use]
    pub fn named(name: impl Into<String>) -> Self {
        Self::Named(name.into())
    }

    /// Key for an inline definition owned by one exact language.
    #[must_use]
    pub fn inline(language: &Language) -> Self {
        Self::Inline(language.identity_segment())
    }

    /// Configured name or exact language identity segment.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Named(name) | Self::Inline(name) => name,
        }
    }
}

impl EnginePool {
    /// Builds a pool from accepted process definitions and exact language
    /// bindings, spawning nothing.
    #[must_use]
    pub fn new(
        workspace_root: &Path,
        definitions: BTreeMap<LspProcessKey, LspConfiguration>,
        bindings: BTreeMap<String, LspProcessKey>,
    ) -> Self {
        Self::build(None, workspace_root, definitions, bindings)
    }

    /// Builds a replacement pool, reusing slots whose process key,
    /// configuration, and workspace root are unchanged.
    #[must_use]
    pub fn reconfigure(
        &self,
        workspace_root: &Path,
        definitions: BTreeMap<LspProcessKey, LspConfiguration>,
        bindings: BTreeMap<String, LspProcessKey>,
    ) -> Self {
        Self::build(Some(self), workspace_root, definitions, bindings)
    }

    fn build(
        prior: Option<&Self>,
        workspace_root: &Path,
        definitions: BTreeMap<LspProcessKey, LspConfiguration>,
        bindings: BTreeMap<String, LspProcessKey>,
    ) -> Self {
        for identity in bindings.keys() {
            if let Ok(language) = Language::from_identity_segment(identity)
                && rift_protocol::language::ShippedLanguage::of(&language).is_none()
                && prior.is_none_or(|pool| !pool.served.contains_key(identity))
            {
                rift_tracing::warn!(
                    component = "server",
                    operation = "engine.configure",
                    language = identity.as_str(),
                    "{}",
                    errors::server::read_text_only()
                        .language(identity.as_str())
                        .error()
                );
            }
        }
        let admission = prior.map_or_else(Arc::default, |prior| Arc::clone(&prior.admission));
        let engines = definitions
            .into_iter()
            .map(|(key, configuration)| {
                let reusable = prior
                    .and_then(|pool| pool.engines.get(&key))
                    .filter(|slot| {
                        slot.configuration == configuration && slot.workspace_root == workspace_root
                    })
                    .cloned();
                let slot = reusable.unwrap_or_else(|| {
                    let (reported_state, _state_receiver) = watch::channel(LspState::Stopped);
                    Arc::new(EngineSlot {
                        admission: Arc::clone(&admission),
                        python_inputs: Arc::default(),
                        key: key.clone(),
                        configuration,
                        workspace_root: workspace_root.to_path_buf(),
                        state: Mutex::new(SlotState::default()),
                        last_start_failure: std::sync::Mutex::default(),
                        owed: std::sync::Mutex::new(OwedChanges::default()),
                        reported_state,
                    })
                });
                (key, slot)
            })
            .collect();
        Self {
            admission,
            engines,
            served: bindings,
        }
    }

    /// Connects this pool and its replacements to the server's shared memory budget.
    pub fn set_python_budget(
        &self,
        reserve: impl Fn(u64) -> Result<PythonMemoryGuard, RiftError> + Send + Sync + 'static,
    ) {
        let _installed = self.admission.0.set(Box::new(reserve));
    }

    /// The slot serving `language`, absent when no engine claims its
    /// identity segment.
    #[must_use]
    pub fn engine_for(&self, language: &Language) -> Option<&EngineSlot> {
        let name = self.served.get(&language.identity_segment())?;
        self.engines.get(name).map(Arc::as_ref)
    }

    /// The tree the embedded Python engine reads, when it serves `language`.
    #[must_use]
    pub fn embedded_root(&self, language: &Language) -> Option<&Path> {
        let slot = self.engine_for(language)?;
        let embedded = slot.configuration.embedded;
        embedded.map(|_| slot.workspace_root.as_path())
    }

    /// Whether an engine of this pool serves a language.
    #[must_use]
    pub fn serves_a_language(&self) -> bool {
        self.served_slots().next().is_some()
    }

    /// Whether this pool was built from exactly these process definitions
    /// and language bindings.
    #[must_use]
    pub fn built_from(
        &self,
        definitions: &BTreeMap<LspProcessKey, LspConfiguration>,
        bindings: &BTreeMap<String, LspProcessKey>,
    ) -> bool {
        self.served == *bindings
            && self.engines.len() == definitions.len()
            && definitions.iter().all(|(name, table)| {
                self.engines
                    .get(name)
                    .is_some_and(|slot| &slot.configuration == table)
            })
    }

    /// Slot for one accepted process key.
    #[must_use]
    pub fn engine_by_key(&self, key: &LspProcessKey) -> Option<&EngineSlot> {
        self.engines.get(key).map(Arc::as_ref)
    }

    /// Each exact language identity segment this pool binds, with the slot serving it.
    pub(crate) fn served_slots(&self) -> impl Iterator<Item = (&str, &EngineSlot)> {
        self.served.iter().filter_map(|(language, key)| {
            let slot = self.engines.get(key)?;
            Some((language.as_str(), slot.as_ref()))
        })
    }

    /// Whether any slot reports an engine it started and has not stopped.
    #[must_use]
    pub fn runs_an_engine(&self) -> bool {
        self.engines.values().any(|slot| {
            !matches!(
                *slot.reported_state.borrow(),
                LspState::Stopped | LspState::Failed
            )
        })
    }

    /// Records one publication's changed files for every slot, without waiting.
    ///
    /// Each slot sends what it holds as one `workspace/didChangeWatchedFiles` batch
    /// to its live session before that session's next exchange, so a request that
    /// reads the publication naming these changes asks an engine that was told of
    /// them. A slot with no live session drops them when it starts one, since a
    /// new session reads every file from disk.
    pub fn owe_changed_paths(&self, changes: &PathChanges) {
        if changes.is_empty() {
            return;
        }
        for slot in self.engines.values() {
            slot.owe(changes);
        }
    }

    /// Current state of one accepted process definition.
    #[must_use]
    pub fn state_for_key(&self, key: &LspProcessKey) -> Option<LspState> {
        let slot = self.engines.get(key)?;
        Some(*slot.reported_state.borrow())
    }

    /// Stops idle language servers. An exchange or start keeps its session.
    pub async fn shutdown_idle(&self) {
        let mut ending = JoinSet::new();
        for slot in self.engines.values() {
            let slot = Arc::clone(slot);
            ending.spawn(async move {
                let Ok(mut held) = slot.state.try_lock() else {
                    return;
                };
                if held.starting.is_none()
                    && let Some(session) = held.session.take()
                {
                    slot.shutdown_session(session).await;
                }
            });
        }
        while ending.join_next().await.is_some() {}
    }

    /// Ends every running engine at once, each with the session's own bounded shutdown.
    ///
    /// Each engine ends under its own slot's lock, so a request in flight on
    /// it finishes - or times out - first; the engines end side by side, so
    /// the pool's shutdown takes one session's bound rather than their sum.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future aborts every shutdown still running: a session an
    /// aborted shutdown had taken is dropped with kill-on-drop armed, and one
    /// still in its slot is killed the same way when the pool drops.
    pub async fn shutdown(&self) {
        let mut ending = JoinSet::new();
        for slot in self.engines.values() {
            ending.spawn(Arc::clone(slot).end_session());
        }
        while let Some(ended) = ending.join_next().await {
            if let Err(error) = ended {
                rift_tracing::warn!(component = "engine", %error, "an engine shutdown task failed");
            }
        }
    }

    /// Ends sessions not shared with one replacement pool.
    ///
    /// A reused slot remains live because both pools point to the same allocation.
    pub async fn shutdown_replaced_by(&self, replacement: &Self) {
        for (key, slot) in &self.engines {
            let reused = replacement
                .engines
                .get(key)
                .is_some_and(|replacement| Arc::ptr_eq(slot, replacement));
            if reused {
                continue;
            }
            Arc::clone(slot).end_session().await;
        }
    }
}

/// The name the slot lock's waits and holds are recorded under: a request holds it for
/// its whole exchange, and a stop holds it across the engine's shutdown.
const ENGINE_SLOT_LOCK: &str = "engine.slot";

/// Admission for one internal process. The returned guard tests the shared
/// budget while the process runs and releases the reservation on drop.
pub type PythonMemoryGuard = Box<dyn Fn() -> bool + Send + Sync>;

type AdmitPython = dyn Fn(u64) -> Result<PythonMemoryGuard, RiftError> + Send + Sync;
#[derive(Default)]
struct Admission(std::sync::OnceLock<Box<AdmitPython>>);

impl std::fmt::Debug for Admission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Admission")
    }
}

impl Admission {
    fn reserve(&self) -> Result<PythonMemoryGuard, RiftError> {
        const START_BYTES: u64 = 64 << 20;
        rift_tracing::forget_memory_sample();
        if let Some(reserve) = self.0.get() {
            return reserve(START_BYTES);
        }
        // A standalone pool has no MCP operation budget.
        let limit = rift_protocol::configuration::SERVER_MEMORY_DEFAULT;
        if rift_tracing::server_memory_bytes().saturating_add(START_BYTES) > limit {
            return rift_error::errors::core::server_memory_limit().fail();
        }
        Ok(Box::new(move || {
            rift_tracing::server_memory_bytes() <= limit
        }))
    }
}

/// One accepted LSP process definition and the session state behind it.
#[derive(Debug)]
pub struct EngineSlot {
    admission: Arc<Admission>,
    pub(crate) python_inputs: Arc<crate::embedded::SlotInputs>,
    key: LspProcessKey,
    configuration: LspConfiguration,
    workspace_root: PathBuf,
    state: Mutex<SlotState>,
    /// Readable at the deadline even while another request holds the slot for a restart.
    last_start_failure: std::sync::Mutex<Option<RiftError>>,
    /// Changed files the live session was not told of yet. A std lock, taken
    /// only for a push or a take and never across an await, so a publication
    /// records changes without waiting for a request that holds `state`.
    owed: std::sync::Mutex<OwedChanges>,
    reported_state: watch::Sender<LspState>,
}

impl Drop for EngineSlot {
    fn drop(&mut self) {
        // Shutdown can be cancelled while it waits on an earlier slot. Only
        // the last owner closes the window of a slot shared across pools.
        let requests = self.state.get_mut().restarts.counts().take_refused(None);
        self.report_refusals(requests);
    }
}

/// Changed files one slot owes its live session, one classification per path.
///
/// A later change to the same path replaces the earlier one. Past
/// [`OWED_CHANGES_MAX`] paths the slot stops recording and replaces the
/// session at its next request instead.
#[derive(Debug, Default)]
struct OwedChanges {
    paths: BTreeMap<ProjectPath, FileChangeType>,
    overflowed: bool,
}

impl OwedChanges {
    /// Records `changes`, or marks the bound spent.
    fn record(&mut self, changes: &PathChanges) {
        if self.overflowed {
            return;
        }
        for (path, change) in changes.iter() {
            if self.paths.len() >= OWED_CHANGES_MAX && !self.paths.contains_key(path) {
                self.paths.clear();
                self.overflowed = true;
                return;
            }
            self.paths.insert(path.clone(), watched_change(change));
        }
    }

    /// Sends the held changes to `session` as one batch, before its next exchange.
    ///
    /// Every failure leaves the session ended: a write that fails or times out ends it
    /// inside the notification, and a project path always forms a document URI. The
    /// caller then starts a replacement, which reads every file from disk.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the session ended or the connection broke.
    async fn send(self, session: &mut EngineSession) -> Result<(), RiftError> {
        if self.paths.is_empty() {
            return Ok(());
        }
        let changes: Vec<(ProjectPath, FileChangeType)> = self.paths.into_iter().collect();
        session
            .notify_changed_paths(&changes)
            .await
            .map(|_matched| ())
    }
}

/// The watched-file event one index classification names.
fn watched_change(change: PathChange) -> FileChangeType {
    match change {
        PathChange::Added => FileChangeType::CREATED,
        PathChange::Modified => FileChangeType::CHANGED,
        PathChange::Removed | PathChange::Rewritten => FileChangeType::DELETED,
    }
}

/// Everything one slot's lock guards: the running engine, a start still in flight,
/// and the restarts already spent on it.
#[derive(Debug, Default)]
struct SlotState {
    session: Option<EngineSession>,
    /// A start running as a task the slot owns. A request that is dropped while it
    /// waits for the start leaves it here, and the next request waits for the same
    /// start instead of claiming another: the start ends when the engine answers
    /// `initialize` or `timeouts.start` passes, whatever happens to the requests.
    starting: Option<tokio::task::JoinHandle<Result<EngineSession, RiftError>>>,
    restarts: RestartBudget,
    /// The slot discarded a live session because an exchange was dropped midway
    /// ([`RequestSessionGuard`]); the start that replaces it is not charged.
    discarded: bool,
}

/// Decides, under the slot lock, whether a session outlives an exchange dropped midway.
///
/// A dropped exchange can skip its asynchronous document close, leave a request
/// pending, or cut a frame part-written. The session records the first and discards the
/// answer to the second at its next exchange, so it survives both: it stays in the slot
/// while it reads intact ([`EngineSession::is_intact`]), and the next exchange closes
/// the documents the dropped one left open before anything else. A cut frame, an ended
/// engine, or a drop while the slot hands the session its owed changes drops the session
/// under the slot lock instead, so the next request starts a replacement. Owed changes
/// left the slot's record when the hand-over began, so a session that missed part of
/// them would answer about files it was never told had moved.
struct RequestSessionGuard<'slot> {
    state: &'slot mut SlotState,
    reported_state: &'slot watch::Sender<LspState>,
    finished: bool,
    sending_owed_changes: bool,
}

impl Drop for RequestSessionGuard<'_> {
    fn drop(&mut self) {
        let survives = self.finished
            || (!self.sending_owed_changes
                && self
                    .state
                    .session
                    .as_ref()
                    .is_some_and(EngineSession::is_intact));
        if !survives {
            // A session Rift discards here still ran: its replacement is not charged to
            // the restart budget, which counts engines that exit, break framing or stay
            // silent.
            self.state.discarded |= self
                .state
                .session
                .as_ref()
                .is_some_and(|session| !session.is_ended());
            drop(self.state.session.take());
            if self.state.starting.is_none() {
                self.reported_state.send_replace(LspState::Failed);
            }
        }
    }
}

/// The restarts one slot spent, and whether it ever started an engine.
///
/// A slot's first start is the start, not a restart, so it is free. Every
/// start after it replaces an engine that ended, failed to start, or
/// stopped answering, and must fit the configured budget; a restart older
/// than the window stops counting against it.
#[derive(Debug, Default)]
struct RestartBudget {
    started: bool,
    spent: VecDeque<Instant>,
    refusals: Arc<std::sync::Mutex<Refusals>>,
    report: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for RestartBudget {
    fn drop(&mut self) {
        self.cancel_report();
    }
}

/// A timer can take the count even while a request owns the session.
#[derive(Debug, Default)]
struct Refusals {
    refused_at: Option<Instant>,
    refused: u64,
    /// The first refusal can name an exchange failure that a later start replaces.
    failure: Option<RiftError>,
}

impl Refusals {
    /// Counts a refused request, and answers whether it is the first in this window.
    fn refuse(&mut self, now: Instant, failure: Option<&RiftError>) -> bool {
        let first = self.refused_at.is_none();
        if first {
            self.refused_at = Some(now);
            self.failure = failure.cloned();
        }
        self.refused = self.refused.saturating_add(1);
        first
    }

    /// Takes the count once the reporting window ends, or when the slot stops.
    fn take_refused(&mut self, end: Option<(Instant, Duration)>) -> Option<Self> {
        let began = self.refused_at?;
        if end.is_some_and(|(now, window)| now.saturating_duration_since(began) < window) {
            return None;
        }
        Some(std::mem::take(self))
    }

    fn record(&self, workspace: &Path, engine: &str, program: &str, attempts: u64) {
        let failure = self.failure.as_ref();
        rift_tracing::warn!(
            component = "engine",
            workspace = %workspace.display(),
            engine,
            program,
            attempts,
            requests = self.refused,
            error = failure.map_or_else(String::new, ToString::to_string),
            cause = failure.map_or_else(String::new, start_cause),
            "language engine restart budget is spent for this window"
        );
    }
}

impl RestartBudget {
    fn counts(&self) -> std::sync::MutexGuard<'_, Refusals> {
        self.refusals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn cancel_report(&mut self) {
        if let Some(task) = self.report.take() {
            task.abort();
        }
    }

    /// Claims one start against `policy`, `false` when the budget is spent.
    ///
    /// The queue holds at most `policy.attempts` instants, because a claim
    /// that would exceed the bound is refused instead of recorded.
    fn claim(&mut self, policy: &RestartPolicy, now: Instant) -> bool {
        if !self.started {
            self.started = true;
            return true;
        }
        let window = policy.window();
        while self
            .spent
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) >= window)
        {
            self.spent.pop_front();
        }
        if self.spent.len() as u64 >= policy.attempts {
            return false;
        }
        self.spent.push_back(now);
        true
    }
}

/// Whether one diagnostic report can be returned.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Settlement {
    /// Report can be returned.
    Ready,
    /// The engine announced no work since the last change and stayed quiet
    /// past `settle_delay`, and the full report repeated: the read takes it
    /// and records the engine unconfirmed, as a walk does.
    Unconfirmed,
    /// Report must be requested again.
    Retry,
}

/// Shape of one diagnostic report.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ReportShape {
    /// Report carries only a partial result.
    Partial,
    /// Full report carries no finding.
    FullEmpty,
    /// Full report carries at least one finding.
    FullNonempty,
}

impl ReportShape {
    fn from_report(full: bool, empty: bool) -> Self {
        if !full {
            Self::Partial
        } else if empty {
            Self::FullEmpty
        } else {
            Self::FullNonempty
        }
    }
}

/// Evidence around one diagnostic report attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct DiagnosticEvidence {
    shape: ReportShape,
    repeated: bool,
    final_attempt: bool,
    /// The session read engine output at least `settle_delay` after the last
    /// change ([`EngineSession::walk_is_quiet`]).
    quiet: bool,
}

/// Decides whether one diagnostic report is ready to return.
///
/// An unconfirmed engine's repeated full report is taken once the session is
/// quiet past `settle_delay`: after a file change it was told of,
/// rust-analyzer announces no progress, so the first incoming read after
/// each edit would otherwise spend the whole retry table.
fn diagnostic_settlement(readiness: EngineReadiness, evidence: DiagnosticEvidence) -> Settlement {
    if evidence.shape == ReportShape::Partial || readiness == EngineReadiness::Analyzing {
        return Settlement::Retry;
    }
    if readiness == EngineReadiness::Unconfirmed && evidence.repeated && evidence.quiet {
        Settlement::Unconfirmed
    } else if (readiness == EngineReadiness::Ready && evidence.shape == ReportShape::FullNonempty)
        || (evidence.repeated && evidence.final_attempt)
    {
        Settlement::Ready
    } else {
        Settlement::Retry
    }
}

/// What one outgoing calls answer decides for a walk.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OutgoingSettlement {
    /// The engine read ready; its answer is final.
    Ready,
    /// The engine announced no work since the last change and stayed quiet
    /// past `settle_delay`; the walk trusts its answer and warns.
    Unconfirmed,
    /// The answer is provisional; ask again.
    Retry,
}

/// Decides whether one outgoing calls answer is final for a walk.
///
/// An outgoing answer has no evidence of its own, unlike an incoming one
/// that holds the declaration's own occurrence: rust-analyzer answers an
/// empty prepare or `content modified` while it loads, never a partial
/// callee list, so readiness alone decides. Once the engine reads ready, an
/// empty prepare and an empty callee list are both final: the first refuses
/// the seed, the second is a walk with no callee. Whether prepare gave
/// an item does not change the verdict; [`EngineSlot::request_outgoing`]
/// reads it after.
fn outgoing_settlement(readiness: EngineReadiness, quiet: bool) -> OutgoingSettlement {
    match readiness {
        EngineReadiness::Ready => OutgoingSettlement::Ready,
        EngineReadiness::Unconfirmed if quiet => OutgoingSettlement::Unconfirmed,
        EngineReadiness::Unconfirmed | EngineReadiness::Analyzing => OutgoingSettlement::Retry,
    }
}

/// Whether a walk's wait between two attempts can end: the next attempt's
/// answer would be final.
fn walk_settled(session: &EngineSession) -> bool {
    outgoing_settlement(session.walk_readiness(), session.walk_is_quiet())
        != OutgoingSettlement::Retry
}

/// What one outgoing calls exchange settled on.
#[derive(Debug, Eq, PartialEq)]
pub enum OutgoingAnswer<T> {
    /// The engine read ready and prepared an item; the answer is final.
    Ready(T),
    /// The engine announced no work since the last change and stayed quiet
    /// past `settle_delay`: the walk takes the answer and warns.
    Unconfirmed(T),
    /// The engine read ready and prepared no call hierarchy item at the
    /// seed, so the walk refuses the seed and names its kind.
    Unprepared,
}

/// The wait before the next attempt, capped by the remaining read deadline.
/// No wait remains at the deadline or after [`RETRY_ATTEMPTS_MAX`] attempts.
///
/// The retry table's waits apply as they do to every request, and hold at
/// `delay_limit` once its attempt bound is spent: a walk waits under
/// `server.timeouts.index`, not under `retry.attempts`, since a
/// loading engine's readiness, not its answer, is what the walk waits for.
fn walk_wait(
    retry: &RetryPolicy,
    attempt: u64,
    now: Instant,
    deadline: Instant,
) -> Option<Duration> {
    if attempt >= RETRY_ATTEMPTS_MAX || now >= deadline {
        return None;
    }
    let wait = retry
        .delay_after(attempt)
        .unwrap_or_else(|| Duration::from_millis(retry.delay_limit.milliseconds()));
    Some(wait.min(deadline.saturating_duration_since(now)))
}

/// One condition the slot absorbs: the engine may answer the same request
/// differently, so the operation is worth sending again.
///
/// A dead engine is not one of these. It is answered by starting a
/// replacement under the restart budget, not by waiting.
#[derive(Debug)]
enum Transient<T> {
    /// The engine answered while it still had work-done progress
    /// outstanding, so what it answered - a result or a refusal - is
    /// provisional.
    Analyzing,
    /// The engine refused the request. A refusal can precede its settled
    /// verdict, so every refusal receives the same bounded retry schedule.
    Refused(RiftError),
    /// The engine answered nothing where something was expected, so its
    /// silence proves nothing about semantic settlement.
    ///
    /// Answer rides along: once retry table ends, this is only answer.
    AnsweredNothing(T),
    /// A full diagnostic report has not yet repeated without progress.
    Unready,
}

impl<T> Transient<T> {
    /// Whether the condition can mean the engine is still loading, so a walk
    /// keeps waiting for it past the retry table's attempt bound.
    ///
    /// A refusal whose code does not invite the same request again is the
    /// engine's verdict on the request, which no wait changes: it ends a
    /// walk at the retry table's bound, as it ends every other request.
    fn is_loading(&self) -> bool {
        match self {
            Self::Analyzing | Self::Unready => true,
            Self::Refused(refusal) => refusal.slug() == errors::lsp::engine_refused_retryable::SLUG,
            Self::AnsweredNothing(_) => false,
        }
    }

    /// The next retry's spacing, bounded by the same deadline as the read.
    fn wait_after(
        &self,
        retry: &RetryPolicy,
        attempt: u64,
        now: Instant,
        deadline: Instant,
    ) -> Option<Duration> {
        if self.is_loading() {
            walk_wait(retry, attempt, now, deadline)
        } else if now < deadline {
            retry
                .delay_after(attempt)
                .map(|wait| wait.min(deadline.saturating_duration_since(now)))
        } else {
            None
        }
    }
}

/// What one spawned start ended with: the session or the start's failure, a panic
/// resumed on the waiting request, or an ended error for a start the slot
/// aborted while shutting down.
fn joined_start(
    joined: Result<Result<EngineSession, RiftError>, tokio::task::JoinError>,
) -> Result<EngineSession, RiftError> {
    match joined {
        Ok(started) => started,
        Err(failure) => match failure.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            Err(_aborted) => errors::lsp::engine_ended().fail(),
        },
    }
}

/// Closes the documents the slot's live session holds open, before an exchange begins.
///
/// An exchange's `finish` closes what its `begin` opened, so a document still open here
/// was left by an exchange dropped midway. A failed close ends the session inside the
/// notification, and the failure comes back as the one the slot reports if no
/// replacement can start.
async fn close_left_open(state: &mut SlotState) -> Option<RiftError> {
    let running = state
        .session
        .as_mut()
        .filter(|running| !running.is_ended())?;
    running.close_open_documents().await.err()
}

/// How one attempt of an exchange ended.
enum AttemptEnd<T> {
    /// The operation returned: the engine answered or refused, or the exchange broke.
    Completed(Result<T, RiftError>),
    /// The walk's wait was spent with this retry in flight; carries the condition the
    /// retry was sent for.
    Spent(Transient<T>),
}

/// The operation and the final check of its cached imports share one deadline.
async fn validated_operation<T>(
    session: &mut EngineSession,
    operation: &mut impl for<'a> FnMut(&'a mut EngineSession) -> SessionFuture<'a, Result<T, RiftError>>,
) -> Result<T, RiftError> {
    let answer = operation(session).await?;
    session.refresh_internal_inputs(true).await?;
    Ok(answer)
}

/// Runs one attempt, abandoning a walk's retry still in flight once the walk's deadline
/// passes.
///
/// `retrying` holds the walk's deadline and the condition an earlier attempt answered
/// with. It holds nothing for a walk's first attempt, which is the request itself and is
/// bounded by the engine's `timeouts.request` as every request is, and nothing for an
/// exchange that is no walk. A retry belongs to the readiness wait: the wait before it
/// already ends before the deadline, and a retry started just before the deadline would
/// otherwise hold the walk a whole round trip past it, and the request past its own
/// deadline, which refuses the request in place of the walk's warning. Dropping an
/// engine operation leaves its request pending, and the session discards the engine's
/// late answer at its next exchange, so the session stays live. A retry that completes
/// hands `retrying` back unchanged, so a rerun on a replacement session stays bounded by
/// the same deadline.
async fn attempt_within<T>(
    retrying: &mut Option<(Instant, Transient<T>)>,
    operation: impl Future<Output = Result<T, RiftError>>,
) -> AttemptEnd<T> {
    let Some((deadline, retried)) = retrying.take() else {
        return AttemptEnd::Completed(operation.await);
    };
    match tokio::time::timeout_at(deadline, operation).await {
        // The session cancels its own unanswered request at the same deadline. If
        // that timer returns first, the condition this retry was sent for still holds.
        Ok(Err(error))
            if error.slug() == errors::lsp::engine_analyzing::SLUG
                && Instant::now() >= deadline =>
        {
            AttemptEnd::Spent(retried)
        }
        Ok(outcome) => {
            *retrying = Some((deadline, retried));
            AttemptEnd::Completed(outcome)
        }
        Err(_elapsed) => AttemptEnd::Spent(retried),
    }
}

/// The condition one failed attempt on a live session leaves for the retry loop, or the
/// failure itself when no retry can change it.
///
/// An analyzing failure means the engine is working and the session cancelled the request
/// at its timeout or at the caller's deadline: the same session retries inside the
/// deadline. A refusal gets the retry schedule.
fn absorbed_failure<T>(error: RiftError) -> Result<Transient<T>, RiftError> {
    let slug = error.slug();
    if slug == errors::lsp::engine_analyzing::SLUG {
        Ok(Transient::Analyzing)
    } else if slug == errors::lsp::engine_refused_retryable::SLUG
        || slug == errors::lsp::engine_refused_terminal::SLUG
    {
        Ok(Transient::Refused(error))
    } else {
        Err(error)
    }
}

/// What the retry loop does with one answer.
enum Answer<T> {
    /// Return this answer.
    Ready(T),
    /// Request same operation again.
    Retry(Transient<T>),
}

/// The sources of a start failure, joined for the log record.
fn start_cause(failure: &RiftError) -> String {
    rift_error::causes(failure).join(": ")
}

/// A failure before the session is ready belongs to startup, including a failed
/// write of `initialized`. Keep specific configuration refusals and spawn errors.
fn launch_failure(program: &str, failure: RiftError) -> RiftError {
    if failure.slug() == errors::lsp::engine_launch_failed::SLUG || !restart_may_help(&failure) {
        return failure;
    }
    errors::lsp::engine_launch_failed()
        .program(program)
        .reason(failure.detail())
        .source(failure)
        .error()
}

/// Whether restarting the engine could change this failure's answer.
///
/// A configuration error - an empty program, an absolute one - answers the
/// same way every time, so it surfaces at once instead of spending the
/// restart budget on a start that cannot succeed.
fn restart_may_help(error: &RiftError) -> bool {
    error.slug() != errors::lsp::engine_program_empty::SLUG
        && error.slug() != errors::lsp::engine_program_absolute::SLUG
}

impl EngineSlot {
    /// Which analysis produces this engine's edges.
    #[must_use]
    pub(crate) const fn edge_provider(&self) -> rift_protocol::read::EdgeProvider {
        match self.configuration.embedded {
            Some(_) => rift_protocol::read::EdgeProvider::Engine,
            None => rift_protocol::read::EdgeProvider::Lsp,
        }
    }

    /// Records `changes` for the live session's next exchange.
    fn owe(&self, changes: &PathChanges) {
        self.owed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .record(changes);
    }

    /// Takes every change recorded so far.
    fn take_owed(&self) -> OwedChanges {
        std::mem::take(
            &mut *self
                .owed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// Takes the slot's lock, recording the wait and the hold as `engine.slot`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future gives up its place in the lock's queue.
    async fn hold(&self) -> rift_tracing::Held<tokio::sync::MutexGuard<'_, SlotState>> {
        rift_tracing::lock(ENGINE_SLOT_LOCK)
            .acquire(self.state.lock())
            .await
    }

    fn admission_failure(&self) -> RiftError {
        self.last_start_failure()
            .unwrap_or_else(|| errors::lsp::engine_analyzing().attempts(0_u64).error())
    }

    fn last_start_failure(&self) -> Option<RiftError> {
        self.last_start_failure
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn remember_start(&self, failure: Option<RiftError>) {
        *self
            .last_start_failure
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = failure;
    }

    async fn hold_for_walk(
        &self,
        deadline: EngineWalkDeadline,
    ) -> Result<rift_tracing::Held<tokio::sync::MutexGuard<'_, SlotState>>, RiftError> {
        let EngineWalkDeadline::AdmitBefore(cutoff) = deadline else {
            return Ok(self.hold().await);
        };
        if Instant::now() >= cutoff {
            return Err(self.admission_failure());
        }
        // A timeout polls the lock first, so also check the clock after acquisition.
        match tokio::time::timeout_at(cutoff, self.hold()).await {
            Ok(held) if Instant::now() < cutoff => Ok(held),
            _ => Err(self.admission_failure()),
        }
    }

    /// Ends the running session under the slot's lock and reports the slot stopped.
    ///
    /// A start still in flight is aborted, and a start that already finished is shut
    /// down as a running session is.
    async fn end_session(self: Arc<Self>) {
        let mut held = self.hold().await;
        held.restarts.cancel_report();
        self.report_refusals(held.restarts.counts().take_refused(None));
        // Both shutdowns are boxed: `EngineSession::shutdown` owns the session and its
        // bounded `shutdown` exchange (9,920 bytes on aarch64), and a request that
        // replaces a pool awaits this stop through `EnginePool::shutdown_replaced_by`.
        // One allocation per stopped session.
        if let Some(start) = held.starting.take() {
            start.abort();
            if let Ok(Ok(started)) = start.await {
                let engine = self.name().to_owned();
                let program = self.program().to_owned();
                Box::pin(rift_tracing::traced!(
                    component = "engine",
                    operation = "EngineSession::shutdown",
                    engine = engine,
                    program = program,
                    async move { started.shutdown().await }
                ))
                .await;
            }
        }
        let Some(session) = held.session.take() else {
            return;
        };
        self.shutdown_session(session).await;
    }

    async fn shutdown_session(&self, session: EngineSession) {
        let engine = self.name().to_owned();
        let program = self.program().to_owned();
        let stderr = Box::pin(rift_tracing::traced!(
            component = "engine",
            operation = "EngineSession::shutdown",
            engine = engine,
            program = program,
            async move { session.shutdown().await }
        ))
        .await;
        self.report_state(LspState::Stopped);
        let engine = self.name();
        rift_tracing::debug!(
            component = "engine",
            engine,
            stderr_bytes = stderr.total_bytes,
            "language engine shut down"
        );
    }

    /// Publishes one nonblocking workspace-resource state observation.
    fn report_state(&self, state: LspState) {
        self.reported_state.send_replace(state);
    }

    /// Publishes readiness from one live LSP session.
    fn report_readiness(&self, readiness: EngineReadiness) {
        let state = match readiness {
            EngineReadiness::Unconfirmed => LspState::Starting,
            EngineReadiness::Analyzing => LspState::Analyzing,
            EngineReadiness::Ready => LspState::Ready,
        };
        self.report_state(state);
    }

    /// The workspace root spelling used in this engine's document URIs.
    #[must_use]
    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    /// Named process key or inline exact language identity segment.
    #[must_use]
    pub fn name(&self) -> &str {
        self.key.as_str()
    }

    /// Identity of this accepted process definition.
    #[must_use]
    pub fn process_key(&self) -> &LspProcessKey {
        &self.key
    }

    /// The accepted LSP process configuration this slot serves under.
    #[must_use]
    pub fn configuration(&self) -> &LspConfiguration {
        &self.configuration
    }

    /// Names the configured server and language on a failed launch or refused request.
    /// Only the executable is shown: arguments and environment can carry secrets.
    pub(crate) fn request_failure(&self, language: &Language, error: RiftError) -> RiftError {
        let error = match error.slug() {
            errors::lsp::engine_launch_failed::SLUG => {
                let cause = start_cause(&error);
                error.with(rift_error::ErrorContext::new("cause", cause))
            }
            errors::lsp::engine_refused_terminal::SLUG => error,
            _ => return error,
        };
        let language = language.identity_segment();
        error
            .with(rift_error::ErrorContext::new("language", language))
            .with(rift_error::ErrorContext::new("command", self.program()))
    }

    /// Runs one operation within the caller's read deadline.
    ///
    /// Empty answers receive requests through configured retry table.
    ///
    /// # Errors
    ///
    /// Returns operation failure, retry refusal, start failure, or ended session.
    /// A spent read deadline returns `read_unavailable` with engine progress.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future keeps the session while it reads intact
    /// ([`EngineSession::is_intact`]): its pending request's late answer is discarded at
    /// the next exchange. A session with a frame cut part-written, or one dropped while
    /// the slot hands it its owed changes, is discarded, and the next request starts a
    /// replacement within the configured restart budget.
    pub async fn request<T>(
        &self,
        operation: impl for<'session> FnMut(
            &'session mut EngineSession,
        ) -> std::pin::Pin<
            Box<dyn Future<Output = Result<T, RiftError>> + Send + 'session>,
        >,
        deadline: Instant,
    ) -> Result<T, RiftError> {
        self.request_exchange(begin_immediately, operation, finish_immediately, deadline)
            .await
    }

    /// Runs one document exchange within the caller's read deadline.
    ///
    /// `begin` runs once for each live session, retries repeat only
    /// `operation`, and `finish` runs once before that session returns or
    /// exhausts its retry table.
    ///
    /// # Errors
    ///
    /// Returns operation failure, exhausted refusal, start failure, or ended session.
    /// A spent read deadline returns `read_unavailable` with engine progress.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future can skip `finish`. The session stays while it reads intact
    /// ([`EngineSession::is_intact`]), and the next exchange closes the documents this
    /// one left open before its own `begin`. A session with a frame cut part-written,
    /// or one dropped while the slot hands it its owed changes, is discarded, and the
    /// next request starts a replacement within the configured restart budget.
    pub async fn request_exchange<T>(
        &self,
        begin: impl for<'session> FnMut(
            &'session mut EngineSession,
        ) -> SessionFuture<'session, Result<(), RiftError>>,
        operation: impl for<'session> FnMut(
            &'session mut EngineSession,
        ) -> SessionFuture<'session, Result<T, RiftError>>,
        finish: impl for<'session> FnMut(&'session mut EngineSession) -> SessionFuture<'session, ()>,
        deadline: Instant,
    ) -> Result<T, RiftError> {
        let exchanged = tokio::time::timeout_at(
            deadline,
            self.request_deciding(
                begin,
                operation,
                finish,
                EngineWalkDeadline::AdmitBefore(deadline),
                |_session| false,
                |session, _session_generation, answer, _final_attempt| {
                    if session.is_analyzing() {
                        Answer::Retry(Transient::Analyzing)
                    } else if session.latest_answer_is_empty() {
                        Answer::Retry(Transient::AnsweredNothing(answer))
                    } else {
                        Answer::Ready(answer)
                    }
                },
            ),
        )
        .await;
        match exchanged {
            Ok(Err(failure)) if failure.slug() == errors::lsp::engine_analyzing::SLUG => {
                Err(self.readiness_failure(Some(&failure)))
            }
            Ok(answer) => answer,
            Err(_elapsed) => Err(self.readiness_failure(None)),
        }
    }

    fn readiness_failure(&self, cause: Option<&RiftError>) -> RiftError {
        if let Some(known) = self.last_start_failure() {
            return known;
        }
        let state = *self.reported_state.borrow();
        let attempts = cause
            .and_then(|failure| {
                failure
                    .context()
                    .find(|(key, _)| *key == "attempts")
                    .map(|(_, count)| format!(" after {count} attempts"))
            })
            .unwrap_or_default();
        // The state after a change is `Starting` until the engine confirms the change.
        let state = match state {
            LspState::Ready => "is ready but did not answer in time",
            LspState::Analyzing => "is still analyzing the project",
            LspState::Starting => "has not reported yet that it is ready",
            LspState::Stopped | LspState::Failed => "is not running",
        };
        errors::server::read_unavailable()
            .operation("language engine read")
            .detail(format!(
                "language engine {} {state}{attempts}; the read readiness deadline elapsed",
                self.name()
            ))
            .error()
    }

    /// Runs one document exchange until a nonempty report follows completed
    /// progress or two equal full reports reach the configured bound.
    ///
    /// `begin` runs once on each live session before the first operation.
    /// Retries repeat only `operation`. `finish` runs once before a live
    /// session returns or exhausts its retry table. A replacement session
    /// receives its own begin call.
    ///
    /// The exchange is an incoming walk's, and waits as an outgoing one does
    /// ([`EngineSlot::request_outgoing`]): past the retry table's attempt
    /// bound, up to `deadline`, so a spent wait ends inside the loop with
    /// a readiness error and the session kept. A retry still in
    /// flight at `deadline` is abandoned there and counts among the attempts
    /// the walk reports. A wait that follows an attempt the engine answered
    /// while analyzing ends once the session no longer reads analyzing, and
    /// one that follows an unconfirmed attempt read before the quiet ends
    /// once the session reads quiet.
    ///
    /// An unconfirmed engine's repeated full report is taken once the session
    /// is quiet past `settle_delay`, and the answer comes back with `true`, so
    /// the read records the engine unconfirmed. An unconfirmed session
    /// has seen no progress transition since the change, so the walk's quiet
    /// ([`EngineSession::walk_is_quiet`]) is the quiet of every token,
    /// flycheck included.
    ///
    /// # Errors
    ///
    /// Returns operation failure, retry refusal, unready exhaustion, start
    /// failure, or ended session.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future can skip `finish`. The session stays while it reads intact
    /// ([`EngineSession::is_intact`]), and the next exchange closes the documents this
    /// one left open before its own `begin`. A session with a frame cut part-written,
    /// or one dropped while the slot hands it its owed changes, is discarded, and the
    /// next request starts a replacement within the configured restart budget.
    pub async fn request_settled<T: PartialEq>(
        &self,
        begin: impl for<'session> FnMut(
            &'session mut EngineSession,
        ) -> SessionFuture<'session, Result<(), RiftError>>,
        operation: impl for<'session> FnMut(
            &'session mut EngineSession,
        ) -> SessionFuture<'session, Result<T, RiftError>>,
        finish: impl for<'session> FnMut(&'session mut EngineSession) -> SessionFuture<'session, ()>,
        mut report_state: impl FnMut(&T) -> (bool, bool),
        deadline: Instant,
    ) -> Result<(T, bool), RiftError> {
        use std::sync::atomic::{AtomicBool, Ordering};
        let mut previous = None;
        let mut settled = Settlement::Retry;
        let analyzing = AtomicBool::new(false);
        let awaiting_quiet = AtomicBool::new(false);
        let answer = self
            .request_deciding(
                begin,
                operation,
                finish,
                deadline.into(),
                |session| {
                    (analyzing.load(Ordering::Relaxed) && !session.is_analyzing())
                        || (awaiting_quiet.load(Ordering::Relaxed)
                            && session.readiness() == EngineReadiness::Unconfirmed
                            && session.walk_is_quiet())
                },
                |session, session_generation, answer, final_attempt| {
                    analyzing.store(session.is_analyzing(), Ordering::Relaxed);
                    let quiet = session.walk_is_quiet();
                    awaiting_quiet.store(
                        session.readiness() == EngineReadiness::Unconfirmed && !quiet,
                        Ordering::Relaxed,
                    );
                    let repeated = previous.as_ref().is_some_and(|(prior_generation, prior)| {
                        *prior_generation == session_generation && prior == &answer
                    });
                    let (full, empty) = report_state(&answer);
                    settled = diagnostic_settlement(
                        session.readiness(),
                        DiagnosticEvidence {
                            shape: ReportShape::from_report(full, empty),
                            repeated,
                            final_attempt,
                            quiet,
                        },
                    );
                    if settled == Settlement::Retry {
                        previous = Some((session_generation, answer));
                        Answer::Retry(Transient::Unready)
                    } else {
                        Answer::Ready(answer)
                    }
                },
            )
            .await
            .map_err(|error| {
                if error.slug() == errors::lsp::engine_analyzing::SLUG {
                    self.readiness_failure(Some(&error))
                } else {
                    error
                }
            })?;
        Ok((answer, settled == Settlement::Unconfirmed))
    }

    /// Runs one outgoing calls exchange until the engine reads ready for a
    /// walk, or `deadline` passes.
    ///
    /// `operation` answers `None` when prepare gave no item at the seed and
    /// the callees otherwise. Readiness is the walk's
    /// ([`EngineSession::walk_readiness`]): rust-analyzer's `cargo check`
    /// does not hold a walk back. The waits between attempts follow the
    /// retry table and continue past its attempt bound up to `deadline`, so a
    /// spent wait ends inside the loop: `finish` runs, the session stays
    /// live, and the read fails with its readiness progress. A retry still in flight at
    /// `deadline` is abandoned there and fails the read the same way.
    /// [`EngineWalkDeadline::AdmitBefore`] also bounds admission to the slot.
    /// [`EngineWalkDeadline::RetryUntil`] permits a first probe when no retry time remains.
    ///
    /// # Errors
    ///
    /// Returns operation failure, exhausted refusal, start failure, or ended
    /// session.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future can skip `finish`. The session stays while it reads intact
    /// ([`EngineSession::is_intact`]), and the next exchange closes the documents this
    /// one left open before its own `begin`. A session with a frame cut part-written,
    /// or one dropped while the slot hands it its owed changes, is discarded, and the
    /// next request starts a replacement within the configured restart budget.
    pub async fn request_outgoing<T>(
        &self,
        begin: impl for<'session> FnMut(
            &'session mut EngineSession,
        ) -> SessionFuture<'session, Result<(), RiftError>>,
        operation: impl for<'session> FnMut(
            &'session mut EngineSession,
        )
            -> SessionFuture<'session, Result<Option<T>, RiftError>>,
        finish: impl for<'session> FnMut(&'session mut EngineSession) -> SessionFuture<'session, ()>,
        deadline: impl Into<EngineWalkDeadline>,
    ) -> Result<OutgoingAnswer<T>, RiftError> {
        let mut settled = OutgoingSettlement::Retry;
        let answer = self
            .request_deciding(
                begin,
                operation,
                finish,
                deadline.into(),
                walk_settled,
                |session, _session_generation, answer, _final_attempt| {
                    settled =
                        outgoing_settlement(session.walk_readiness(), session.walk_is_quiet());
                    match settled {
                        OutgoingSettlement::Retry => Answer::Retry(Transient::Analyzing),
                        OutgoingSettlement::Ready | OutgoingSettlement::Unconfirmed => {
                            Answer::Ready(answer)
                        }
                    }
                },
            )
            .await;
        match answer {
            Ok(None) => Ok(OutgoingAnswer::Unprepared),
            Ok(Some(callees)) if settled == OutgoingSettlement::Unconfirmed => {
                Ok(OutgoingAnswer::Unconfirmed(callees))
            }
            Ok(Some(callees)) => Ok(OutgoingAnswer::Ready(callees)),
            Err(error) if error.slug() == errors::lsp::engine_analyzing::SLUG => {
                Err(self.readiness_failure(Some(&error)))
            }
            Err(error) => error.fail(),
        }
    }

    /// Shared bounded request loop.
    ///
    /// The absorbed condition decides the wait between two attempts and when
    /// the loop ends ([`Transient::wait_after`]). The wait reads engine output
    /// ([`EngineSession::read_output`]), so progress is stamped when it
    /// arrives; the wait also ends once `wake` holds. With `deadline`, a retry
    /// still in flight when it passes ends the loop on the condition that
    /// retry was sent for ([`attempt_within`]).
    ///
    /// A live session first closes the documents an earlier, dropped exchange left
    /// open, then receives its owed changes, and only then does `begin` run.
    /// [`RequestSessionGuard`] decides whether a session survives this exchange
    /// being dropped.
    async fn request_deciding<T>(
        &self,
        mut begin: impl for<'session> FnMut(
            &'session mut EngineSession,
        ) -> SessionFuture<'session, Result<(), RiftError>>,
        mut operation: impl for<'session> FnMut(
            &'session mut EngineSession,
        )
            -> SessionFuture<'session, Result<T, RiftError>>,
        mut finish: impl for<'session> FnMut(&'session mut EngineSession) -> SessionFuture<'session, ()>,
        deadline: EngineWalkDeadline,
        wake: impl Fn(&EngineSession) -> bool,
        mut decide: impl FnMut(&mut EngineSession, u64, T, bool) -> Answer<T>,
    ) -> Result<T, RiftError> {
        let retry = self.configuration.retry;
        let mut held = Box::pin(self.hold_for_walk(deadline)).await?;
        let deadline = deadline.end();
        let mut guarded = RequestSessionGuard {
            state: &mut held,
            reported_state: &self.reported_state,
            finished: false,
            sending_owed_changes: false,
        };
        let mut attempt: u64 = 1;
        let mut retrying: Option<(Instant, Transient<T>)> = None;
        let mut exchange_started = false;
        let mut session_generation = 0_u64;
        let mut reported = Box::pin(close_left_open(&mut *guarded.state)).await;
        loop {
            // Keep the replacement and reaping futures out of the caller's session type.
            let exchange: SessionFuture<'_, _> = Box::pin(self.exchange_session(
                &mut guarded,
                &mut exchange_started,
                &mut reported,
                deadline,
            ));
            let Some(session) = exchange.await? else {
                continue;
            };
            session.set_deadline(Some(deadline));
            if !exchange_started {
                if let Err(error) = begin(session).await {
                    if !session.is_ended() || self.embedded_wait_failure(&error) {
                        return error.fail();
                    }
                    reported = Some(error);
                    continue;
                }
                exchange_started = true;
                session_generation = session_generation.saturating_add(1);
            }
            self.report_readiness(session.readiness());
            let operation = validated_operation(session, &mut operation);
            let attempted = Box::pin(attempt_within(&mut retrying, operation)).await;
            let ended = session.is_ended();
            if ended {
                self.report_state(LspState::Failed);
            } else {
                self.report_readiness(session.readiness());
            }
            let final_attempt = retry.delay_after(attempt).is_none();
            let absorbed = match attempted {
                // A spent retry ends at the walk's deadline, so no wait fits after it and
                // the loop ends below on the condition the retry was sent for.
                // A dropped input check can leave a change notification unsent.
                // Let the guard discard the child before another operation can run.
                AttemptEnd::Spent(retried) if !session.is_intact() => {
                    return self.exhausted(retried, attempt);
                }
                AttemptEnd::Spent(retried) => retried,
                AttemptEnd::Completed(Ok(answer)) => {
                    match decide(session, session_generation, answer, final_attempt) {
                        Answer::Ready(answer) => {
                            finish(session).await;
                            guarded.finished = true;
                            return Ok(answer);
                        }
                        Answer::Retry(absorbed) => absorbed,
                    }
                }
                AttemptEnd::Completed(Err(error))
                    if ended && self.embedded_wait_failure(&error) =>
                {
                    return Err(error);
                }
                AttemptEnd::Completed(Err(error)) if ended => {
                    exchange_started = false;
                    reported = Some(error);
                    continue;
                }
                AttemptEnd::Completed(Err(error)) => match absorbed_failure(error) {
                    Ok(absorbed) => absorbed,
                    Err(error) => {
                        finish(session).await;
                        guarded.finished = true;
                        return error.fail();
                    }
                },
            };
            // One clock read decides the wait and schedules its end, so the end
            // checked against the deadline is the end the wait keeps.
            let now = Instant::now();
            if let Some(wait) = absorbed.wait_after(&retry, attempt, now, deadline) {
                // Boxed: the wait reads engine frames, which would otherwise size every exchange.
                let waited = Box::pin(session.read_output(now + wait, &wake)).await;
                if Instant::now() < deadline {
                    retrying = Some((deadline, absorbed));
                    if let Err(error) = waited {
                        exchange_started = false;
                        reported = Some(error);
                    }
                    attempt += 1;
                    continue;
                }
            }
            finish(session).await;
            guarded.finished = true;
            return self.exhausted(absorbed, attempt);
        }
    }

    fn embedded_wait_failure(&self, error: &RiftError) -> bool {
        self.configuration.embedded.is_some()
            && matches!(
                error.slug(),
                rift_error::errors::lsp::engine_timed_out::SLUG
                    | rift_error::errors::lsp::engine_analyzing::SLUG
            )
    }

    async fn exchange_session<'state>(
        &self,
        guarded: &'state mut RequestSessionGuard<'_>,
        exchange_started: &mut bool,
        reported: &mut Option<RiftError>,
        deadline: Instant,
    ) -> Result<Option<&'state mut EngineSession>, RiftError> {
        let state = &mut *guarded.state;
        let owed = self.take_owed();
        let session = match state.session.take() {
            Some(running) if !running.is_ended() && !owed.overflowed => {
                let running = state.session.insert(running);
                guarded.sending_owed_changes = true;
                let sent = owed.send(running).await;
                if sent.is_ok() && !*exchange_started {
                    running.set_deadline(Some(deadline));
                    running.refresh_internal_inputs(false).await?;
                }
                guarded.sending_owed_changes = false;
                if let Err(error) = sent {
                    *reported = Some(error);
                    return Ok(None);
                }
                running
            }
            dead => {
                // A replacement opens nothing on its own, so `begin` runs on it
                // again, even when the session it replaces was still live.
                *exchange_started = false;
                Box::pin(self.start_replacement(state, dead, reported.take(), deadline)).await?
            }
        };
        Ok(Some(session))
    }

    /// What one absorbed condition surfaces once attempt bound is spent.
    ///
    /// A walk's wait spent on a retryable refusal surfaces as
    /// an analyzing error, as a wait spent on analyzing answers does:
    /// rust-analyzer answers `-32801` content modified while it loads, and an
    /// empty prepare at the same moment means the same load.
    fn exhausted<T>(&self, absorbed: Transient<T>, attempts: u64) -> Result<T, RiftError> {
        let engine = self.name();
        match absorbed {
            Transient::Refused(refusal)
                if refusal.slug() == errors::lsp::engine_refused_retryable::SLUG =>
            {
                rift_tracing::warn!(
                    component = "engine",
                    engine,
                    attempts,
                    refusal = %refusal,
                    "language engine refused with a retryable code when the walk's wait was spent"
                );
                errors::lsp::engine_analyzing().attempts(attempts).fail()
            }
            Transient::Analyzing | Transient::Unready => {
                rift_tracing::warn!(
                    component = "engine",
                    engine,
                    attempts,
                    "language engine was not ready on every attempt"
                );
                errors::lsp::engine_analyzing().attempts(attempts).fail()
            }
            Transient::Refused(refusal) => {
                rift_tracing::warn!(
                    component = "engine",
                    engine,
                    attempts,
                    "language engine refused every configured attempt"
                );
                Err(refusal)
            }
            Transient::AnsweredNothing(answer) => {
                rift_tracing::debug!(
                    component = "engine",
                    engine,
                    attempts,
                    "language engine answered nothing through every configured attempt"
                );
                Ok(answer)
            }
        }
    }

    /// Starts one engine, restarting past a failed start while the budget
    /// allows.
    ///
    /// Each start runs as a task the slot owns ([`EngineSlot::spawn_start`]), kept in
    /// `state` until it ends, so a request dropped while it waits leaves the start
    /// running, and the next request waits for that start instead of claiming
    /// another. After the start it may find in flight, the loop claims at most
    /// `restart.attempts` + 1 starts, and a refused claim ends it. A refused claim
    /// surfaces the last failed start, including one an earlier request waited for.
    /// A session that started and then died keeps its own exchange error.
    async fn start_within_budget(
        &self,
        state: &mut SlotState,
        reported: Option<RiftError>,
        deadline: Instant,
    ) -> Result<EngineSession, RiftError> {
        loop {
            if let Some(start) = state.starting.as_mut() {
                // The slot owns the restart. A caller whose deadline expires first
                // can still report the last completed attempt and leave the task running.
                let joined = if let Some(known) = self.last_start_failure() {
                    match tokio::time::timeout_at(deadline, start).await {
                        Ok(joined) => joined,
                        Err(_) => return Err(known),
                    }
                } else {
                    start.await
                };
                let started = joined_start(joined);
                state.starting = None;
                let started = started.map_err(|failure| self.start_failure(failure));
                self.remember_start(started.as_ref().err().cloned());
                if let ControlFlow::Break(outcome) = self.settled_start(started) {
                    return outcome;
                }
            }
            let now = Instant::now();
            let window = self.configuration.restart.window();
            self.report_refusals(state.restarts.counts().take_refused(Some((now, window))));
            let discarded = std::mem::take(&mut state.discarded);
            if !discarded && !state.restarts.claim(&self.configuration.restart, now) {
                self.report_state(LspState::Failed);
                let reported = self.last_start_failure().or(reported);
                if state.restarts.counts().refuse(now, reported.as_ref()) {
                    self.schedule_report(&mut state.restarts, now, window, reported.as_ref());
                }
                if let Some(reported) = reported {
                    return reported.fail();
                }
                return errors::lsp::engine_ended().fail();
            }
            self.report_state(LspState::Starting);
            state.starting = Some(self.spawn_start());
        }
    }

    /// The first refusal starts one timer. An earlier timer that wakes late
    /// can only close the window that ended at its own deadline.
    fn schedule_report(
        &self,
        budget: &mut RestartBudget,
        now: Instant,
        window: Duration,
        failure: Option<&RiftError>,
    ) {
        budget.cancel_report();
        let counts = Arc::clone(&budget.refusals);
        let engine = self.name().to_owned();
        let program = self.start_program(failure);
        let attempts = self.configuration.restart.attempts;
        let workspace = self.workspace_root.clone();
        let end = now + window;
        budget.report = Some(tokio::spawn(async move {
            tokio::time::sleep_until(end).await;
            let mut held = counts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(refusals) = held.take_refused(Some((end, window))) {
                refusals.record(&workspace, &engine, &program, attempts);
            }
        }));
    }

    /// A start at the boundary or a slot ending can reach the count before the timer.
    fn report_refusals(&self, pending: Option<Refusals>) {
        if let Some(refusals) = pending {
            refusals.record(
                &self.workspace_root,
                self.name(),
                &self.start_program(refusals.failure.as_ref()),
                self.configuration.restart.attempts,
            );
        }
    }

    /// A failed handshake prevents the whole session from starting. Preserve the cause
    /// and identify the configuration without printing arguments or environment entries.
    fn start_failure(&self, failure: RiftError) -> RiftError {
        let setting = match &self.key {
            LspProcessKey::Named(name) => format!("[lsp.{name}]"),
            LspProcessKey::Inline(language) if language.contains(':') => {
                format!("[languages.\"{language}\".lsp]")
            }
            LspProcessKey::Inline(language) => format!("[languages.{language}.lsp]"),
        };
        // A silent retry adds no diagnosis to the preceding concrete refusal.
        if failure.slug() == errors::lsp::engine_timed_out::SLUG
            && let Some(known) = self.last_start_failure()
        {
            return known;
        }
        let failure = launch_failure(self.program(), failure);
        failure.with(rift_error::ErrorContext::new(
            "setting",
            format!("{setting} in `rift.toml`"),
        ))
    }

    /// Settles what one start ended with: a session, or a failure no restart can fix,
    /// ends the start loop; a failure a restart may fix is recorded and continues it.
    fn settled_start(
        &self,
        started: Result<EngineSession, RiftError>,
    ) -> ControlFlow<Result<EngineSession, RiftError>> {
        match started {
            Ok(session) => {
                self.report_readiness(session.readiness());
                ControlFlow::Break(Ok(session))
            }
            Err(failure) if !restart_may_help(&failure) => {
                self.report_state(LspState::Failed);
                self.record_start_failure(&failure, false);
                ControlFlow::Break(Err(failure))
            }
            Err(failure) => {
                self.record_start_failure(&failure, true);
                ControlFlow::Continue(())
            }
        }
    }

    /// Spawns one start of this slot's engine as a task the slot owns.
    ///
    /// The task ends when the engine answers `initialize` or `timeouts.start` passes;
    /// a request that waits for it can be dropped without ending it.
    fn spawn_start(&self) -> tokio::task::JoinHandle<Result<EngineSession, RiftError>> {
        let root = self.workspace_root.clone();
        let parent = rift_tracing::Span::current();
        let engine_name = self.name().to_owned();
        let program_name = self.program().to_owned();
        match (
            self.configuration.embedded,
            self.configuration.command.as_ref(),
        ) {
            (Some(engine), _) => {
                let launch = self.embedded_launch(engine);
                let admission = Arc::clone(&self.admission);
                let inputs = Arc::clone(&self.python_inputs);
                tokio::spawn(async move {
                    rift_tracing::traced!(
                        parent: &parent,
                        component = "engine",
                        operation = "engine.start",
                        engine = engine_name,
                        program = program_name,
                        async move {
                            let guard = tokio::task::spawn_blocking(move || admission.reserve())
                                .await
                                .map_err(|_| rift_error::errors::core::server_memory_limit().error())??;
                            Box::pin(crate::embedded::started_session(launch, &root, &inputs, guard)).await
                        }
                    )
                    .await
                })
            }
            (None, Some(command)) => {
                let launch = self.launch(command);
                tokio::spawn(async move {
                    rift_tracing::traced!(
                        parent: &parent,
                        component = "engine",
                        operation = "engine.start",
                        engine = engine_name,
                        program = program_name,
                        async move { Box::pin(EngineSession::start(launch, &root)).await }
                    )
                    .await
                })
            }
            (None, None) => {
                let manager = self
                    .configuration
                    .package_manager
                    .expect("acceptance requires one engine selector");
                let launch = self.package_manager_launch(manager);
                let preserve_cause = self.last_start_failure().is_some();
                let program_name = launch
                    .as_ref()
                    .map(|launch| launch.program.clone())
                    .unwrap_or(program_name);
                tokio::spawn(async move {
                    rift_tracing::traced!(
                        parent: &parent,
                        component = "engine",
                        operation = "engine.start",
                        engine = engine_name,
                        program = program_name,
                        async move {
                            let launch = launch?;
                            let program = launch.program.clone();
                            Box::pin(EngineSession::start(launch, &root)).await
                                .map_err(|failure| {
                                    if preserve_cause && failure.slug() == errors::lsp::engine_timed_out::SLUG {
                                        failure
                                    } else {
                                        launch_failure(&program, failure)
                                    }
                                })
                        }
                    )
                    .await
                })
            }
        }
    }

    /// A resolved package server can have a different name from its selector.
    fn start_program(&self, failure: Option<&RiftError>) -> String {
        failure
            .and_then(|error| error.context().find(|(key, _)| *key == "program"))
            .map_or_else(|| self.program().to_owned(), |(_, program)| program)
    }

    /// Configured executable or package manager before resolution.
    /// The start span records the installed executable selected for a package manager.
    fn program(&self) -> &str {
        match (
            self.configuration.embedded,
            self.configuration.command.as_ref(),
        ) {
            (Some(EmbeddedEngine::Ty), _) => "ty",
            (None, Some(command)) => command.program(),
            (None, None) => self
                .configuration
                .package_manager
                .expect("acceptance requires one engine selector")
                .as_str(),
        }
    }

    /// Records one start that failed, naming the program and the cause.
    ///
    /// A start gives up in three places, and the budget's own record names the
    /// budget. Without this, a missing program reached the caller as
    /// `launch_failed` and left the workspace log holding nothing that says
    /// which program was missing.
    fn record_start_failure(&self, failure: &RiftError, retrying: bool) {
        rift_tracing::warn!(
            component = "engine",
            engine = self.name(),
            program = self.start_program(Some(failure)),
            retrying,
            error = %failure,
            cause = start_cause(failure),
            "language engine did not start"
        );
    }

    /// Resolves an installed server before spawning. An absent Windows batch file
    /// otherwise starts cmd.exe and fails only during the LSP handshake.
    fn package_manager_launch(
        &self,
        manager: LspPackageManager,
    ) -> Result<EngineLaunch, RiftError> {
        let search = self
            .configuration
            .environment
            .get("PATH")
            .map(std::ffi::OsString::from)
            .or_else(|| std::env::var_os("PATH"));
        let command = crate::package_manager::installed_command(
            manager,
            &self.workspace_root,
            search.as_deref(),
        )
        .ok_or_else(|| {
            let reason = format!(
                "installed language server for package manager {} is unavailable",
                manager.as_str()
            );
            errors::lsp::engine_launch_failed()
                .program(manager.as_str())
                .reason(reason.as_str())
                .source(std::io::Error::new(std::io::ErrorKind::NotFound, reason))
                .error()
        })?;
        let mut launch = self.launch(&command);
        if manager == LspPackageManager::Cargo {
            launch
                .environment
                .insert("RUSTUP_AUTO_INSTALL".to_owned(), "0".to_owned());
            launch
                .environment
                .insert("MISE_AUTO_INSTALL".to_owned(), "0".to_owned());
        }
        Ok(launch)
    }

    /// The launch derived from this accepted LSP process configuration;
    /// `command` is the program the session spawns.
    fn launch(&self, command: &CommandInput) -> EngineLaunch {
        EngineLaunch {
            program: command.program().to_owned(),
            arguments: command.arguments().to_vec(),
            environment: self.configuration.environment.clone(),
            initialization_options: self.configuration.initialization_options.clone(),
            startup_timeout: Duration::from_millis(
                self.configuration.timeouts.start.milliseconds(),
            ),
            request_timeout: Duration::from_millis(
                self.configuration.timeouts.request.milliseconds(),
            ),
            settle_delay: Duration::from_millis(self.configuration.settle_delay.milliseconds()),
            stderr_capture_bytes: usize::try_from(self.configuration.output_limit.bytes())
                .unwrap_or(usize::MAX),
        }
    }

    /// The launch for an embedded engine: the engine's name stands in for
    /// a program, and the session's bounds come from the accepted table.
    /// Acceptance refuses `environment` and `initialization_options`
    /// beside `embedded`, so both stay empty here.
    fn embedded_launch(&self, engine: EmbeddedEngine) -> EngineLaunch {
        EngineLaunch {
            program: match engine {
                EmbeddedEngine::Ty => "ty".to_owned(),
            },
            arguments: Vec::new(),
            environment: BTreeMap::new(),
            initialization_options: None,
            startup_timeout: Duration::from_millis(
                self.configuration.timeouts.start.milliseconds(),
            ),
            request_timeout: Duration::from_millis(
                self.configuration.timeouts.request.milliseconds(),
            ),
            settle_delay: Duration::from_millis(self.configuration.settle_delay.milliseconds()),
            stderr_capture_bytes: usize::try_from(self.configuration.output_limit.bytes())
                .unwrap_or(usize::MAX),
        }
    }

    /// Reaps `replaced`, if any, and starts the session that takes its place in `state`
    /// within the restart budget, surfacing `reported` when the budget is spent.
    ///
    /// The exchange loop awaits this boxed: a start holds a whole session and its
    /// handshake, which would otherwise size every exchange's future.
    async fn start_replacement<'state>(
        &self,
        state: &'state mut SlotState,
        replaced: Option<EngineSession>,
        reported: Option<RiftError>,
        deadline: Instant,
    ) -> Result<&'state mut EngineSession, RiftError> {
        if let Some(replaced) = replaced {
            // Boxed: a reap awaits the session's shutdown request.
            Box::pin(self.reap(replaced)).await;
        }
        // Boxed: a start's wait and its failure records stay out of every exchange's future.
        let started = Box::pin(self.start_within_budget(state, reported, deadline)).await?;
        Ok(state.session.insert(started))
    }

    /// Reaps one session the slot replaces, and keeps an ended engine's
    /// captured standard error visible in the log.
    ///
    /// A live session reaches here only when more files changed between two
    /// requests than [`OWED_CHANGES_MAX`] allows telling it of: its replacement
    /// reads every file from disk.
    async fn reap(&self, replaced: EngineSession) {
        let ended = replaced.is_ended();
        // Boxed for the reason `end_session` boxes it: the shutdown future is 9,920 bytes
        // on aarch64. One allocation per replaced session.
        let engine = self.name().to_owned();
        let program = self.program().to_owned();
        let stderr = Box::pin(rift_tracing::traced!(
            component = "engine",
            operation = "EngineSession::shutdown",
            engine = engine,
            program = program,
            async move { replaced.shutdown().await }
        ))
        .await;
        let engine = self.name();
        if ended {
            rift_tracing::warn!(
                component = "engine",
                engine,
                stderr = %stderr.text,
                "language engine ended and was reaped"
            );
        } else {
            rift_tracing::info!(
                component = "engine",
                engine,
                owed_changes_max = OWED_CHANGES_MAX,
                "more files changed between two requests than the language engine is told of, so its session was replaced"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rift_protocol::configuration::{ByteSize, CommandInput, Duration as ConfiguredDuration};
    use rift_protocol::retry::RetryPolicy;
    use rift_tracing::LogRecord;

    #[test]
    fn text_only_language_warns_once_per_pool_start() {
        let directory = tempfile::tempdir().expect("workspace");
        let configuration: LspConfiguration = serde_json::from_value(serde_json::json!({
            "command": ["gopls"]
        }))
        .expect("configuration");
        let definitions = BTreeMap::from([(LspProcessKey::named("gopls"), configuration)]);
        let bindings = BTreeMap::from([("go".to_owned(), LspProcessKey::named("gopls"))]);
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .install()
            .expect("recorder");
        let pool = EnginePool::new(directory.path(), definitions.clone(), bindings.clone());
        let language = Language::from_identity_segment("go").expect("language");
        for _read in 0..3 {
            let slot = pool.engine_for(&language).expect("configured slot");
            assert_eq!(pool.state_for_key(&slot.key), Some(LspState::Stopped));
        }
        let _reloaded = pool.reconfigure(directory.path(), definitions, bindings);
        drop(recorder);
        let records = drain.queued_records();
        let warnings: Vec<_> = records
            .iter()
            .filter(|record| record.message().contains("go files as text only"))
            .collect();
        assert_eq!(warnings.len(), 1, "{records:?}");
        assert_eq!(warnings[0].level(), "warn");
        assert_eq!(
            warnings[0].message(),
            "Rift reads go files as text only because no syntax provider is available for this language; use search for their text, or sources with the address of a file"
        );
    }

    /// The one record whose message says `message`, or a panic naming every message seen.
    fn naming<'records>(records: &'records [LogRecord], message: &str) -> &'records LogRecord {
        records
            .iter()
            .find(|record| record.message().contains(message))
            .unwrap_or_else(|| {
                let messages: Vec<&str> = records.iter().map(LogRecord::message).collect();
                panic!("no record says {message:?}: {messages:#?}")
            })
    }

    /// The fields `record` carried, as the JSON object the store holds.
    fn fields(record: &LogRecord) -> serde_json::Value {
        serde_json::from_str(record.fields()).expect("a record's fields are a JSON object")
    }

    /// Serves one slot whose configured program is `command`, and returns the refusal
    /// a request earns beside every record the attempt emitted.
    async fn start_refusal(command: &str, attempts: u64) -> (RiftError, Vec<LogRecord>) {
        let directory = tempfile::tempdir().expect("workspace");
        let configuration: LspConfiguration = serde_json::from_value(serde_json::json!({
            "command": [command], "restart": { "attempts": attempts }
        }))
        .expect("configuration");
        let key = LspProcessKey::named("rust");
        let pool = EnginePool::new(
            directory.path(),
            BTreeMap::from([(key.clone(), configuration)]),
            BTreeMap::from([("rust".to_owned(), key.clone())]),
        );
        let slot = pool.engine_by_key(&key).expect("slot");
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .install()
            .expect("the default filter parses");
        let failure = slot
            .request(
                |session| Box::pin(async move { Ok(session.document_version()) }),
                read_deadline(),
            )
            .await
            .expect_err("a program that cannot start answers nothing");
        pool.shutdown().await;
        drop(recorder);
        (failure, drain.queued_records())
    }

    fn read_deadline() -> Instant {
        Instant::now() + Duration::from_secs(30)
    }

    #[tokio::test]
    async fn missing_package_manager_server_preserves_typed_launch_failure()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let configuration: LspConfiguration = serde_json::from_value(serde_json::json!({
            "package_manager": "bun", "environment": { "PATH": "" }, "restart": { "attempts": 1 }
        }))?;
        let key = LspProcessKey::named("typescript");
        let pool = EnginePool::new(
            directory.path(),
            BTreeMap::from([(key.clone(), configuration)]),
            BTreeMap::from([("typescript".to_owned(), key.clone())]),
        );
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let failure = pool
            .engine_by_key(&key)
            .ok_or("missing slot")?
            .request(
                |session| Box::pin(async move { Ok(session.document_version()) }),
                read_deadline(),
            )
            .await
            .expect_err("the local server is not installed");
        assert_eq!(failure.slug(), errors::lsp::engine_launch_failed::SLUG);
        drop(recorder);
        let records = drain.queued_records();
        assert!(
            !records
                .iter()
                .any(|record| record.message().contains("engine child spawned"))
        );

        pool.shutdown().await;
        Ok(())
    }

    #[test]
    fn cargo_package_manager_launch_preserves_environment_and_disables_installation()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let bin = directory.path().join("bin");
        std::fs::create_dir(&bin)?;
        let executable = bin.join(if cfg!(windows) {
            "rust-analyzer.exe"
        } else {
            "rust-analyzer"
        });
        std::fs::write(&executable, "installed executable")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755))?;
        }
        let configuration: LspConfiguration = serde_json::from_value(serde_json::json!({
            "package_manager":"cargo",
            "environment":{"PATH":bin,"RUSTUP_AUTO_INSTALL":"1","MISE_AUTO_INSTALL":"1","ENGINE_TEST":"retained"}
        }))?;
        let key = LspProcessKey::named("rust");
        let pool = EnginePool::new(
            directory.path(),
            BTreeMap::from([(key.clone(), configuration)]),
            BTreeMap::from([("rust".to_owned(), key.clone())]),
        );
        let launch = pool
            .engine_by_key(&key)
            .ok_or("missing slot")?
            .package_manager_launch(LspPackageManager::Cargo)?;
        assert_eq!(launch.program, "rust-analyzer");
        assert!(launch.arguments.is_empty());
        assert_eq!(launch.environment["RUSTUP_AUTO_INSTALL"], "0");
        assert_eq!(launch.environment["MISE_AUTO_INSTALL"], "0");
        assert_eq!(launch.environment["ENGINE_TEST"], "retained");
        assert_eq!(launch.environment["PATH"], bin.to_string_lossy());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn package_manager_starts_the_installed_project_server()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt as _;
        let directory = tempfile::tempdir()?;
        let mut configuration = analyzing_engine(directory.path(), 1);
        let executable = directory
            .path()
            .join("node_modules/.bin/typescript-language-server");
        std::fs::create_dir_all(executable.parent().ok_or("executable has no parent")?)?;
        let script = std::fs::read_to_string(directory.path().join("engine.sh"))?;
        std::fs::write(&executable, format!("#!/bin/sh\n{script}"))?;
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755))?;
        configuration.command = None;
        configuration.package_manager = Some(LspPackageManager::Npm);
        let key = LspProcessKey::named("typescript");
        let pool = EnginePool::new(
            directory.path(),
            BTreeMap::from([(key.clone(), configuration)]),
            BTreeMap::from([("typescript".to_owned(), key.clone())]),
        );
        let slot = pool.engine_by_key(&key).ok_or("missing slot")?;
        slot.remember_start(Some(
            slot.start_failure(errors::lsp::engine_ended().error()),
        ));
        let version = slot
            .request(
                |session| Box::pin(async move { Ok(session.document_version()) }),
                read_deadline(),
            )
            .await?;
        assert!(slot.last_start_failure().is_none());
        assert_eq!(version, 0);
        pool.shutdown().await;
        let refusal =
            r#"{"jsonrpc":"2.0","id":0,"error":{"code":-32603,"message":"toolchain unavailable"}}"#;
        std::fs::write(
            &executable,
            format!(
                "#!/bin/sh\nprintf 'Content-Length: {}\\r\\n\\r\\n%s' '{}'\nsleep 0.2\n",
                refusal.len(),
                refusal
            ),
        )?;
        let mut broken = table("server");
        broken.command = None;
        broken.package_manager = Some(LspPackageManager::Npm);
        broken.restart.attempts = 0;
        let pool = EnginePool::new(
            directory.path(),
            BTreeMap::from([(key.clone(), broken)]),
            BTreeMap::from([("typescript".to_owned(), key.clone())]),
        );
        let error = pool
            .engine_by_key(&key)
            .ok_or("missing slot")?
            .request(
                |session| Box::pin(async move { Ok(session.document_version()) }),
                read_deadline(),
            )
            .await
            .expect_err("the installed server refused initialize");
        assert_eq!(
            error.detail().matches("typescript-language-server").count(),
            1,
            "{error}"
        );
        let slot = pool.engine_by_key(&key).ok_or("missing slot")?;
        assert!(
            slot.start_program(Some(&error))
                .ends_with("typescript-language-server")
        );
        assert!(error.detail().contains("toolchain unavailable"), "{error}");
        pool.shutdown().await;
        Ok(())
    }

    /// An embedded engine is named by the program it stands for. It has no command line, and
    /// a record naming an empty program would say nothing about which engine failed.
    #[tokio::test]
    async fn an_embedded_engine_is_named_by_the_program_it_stands_for() {
        let directory = tempfile::tempdir().expect("workspace");
        let configuration: LspConfiguration =
            serde_json::from_value(serde_json::json!({ "embedded": "ty" })).expect("configuration");
        let key = LspProcessKey::named("python");
        let pool = EnginePool::new(
            directory.path(),
            BTreeMap::from([(key.clone(), configuration)]),
            BTreeMap::from([("python".to_owned(), key.clone())]),
        );
        let slot = pool.engine_by_key(&key).expect("slot");
        assert_eq!(slot.program(), "ty");
        pool.shutdown().await;
    }

    /// A program no machine running these tests provides.
    const MISSING_PROGRAM: &str = "rift-engine-that-does-not-exist";

    /// What the platform answers when asked to start [`MISSING_PROGRAM`].
    ///
    /// The cause a record carries is the platform's own: Unix reports the operating error
    /// `No such file or directory (os error 2)`, and Rust's Windows spawn searches `PATH`
    /// itself and answers `program not found` before any operating call.
    fn missing_program_cause() -> String {
        std::process::Command::new(MISSING_PROGRAM)
            .spawn()
            .map_or_else(
                |error| error.to_string(),
                |_child| "the program must not exist".to_owned(),
            )
    }

    /// A stop that finds the slot taken records its wait on `engine.slot`, names the
    /// operation holding the slot, and records the time it then held the slot.
    #[tokio::test]
    async fn a_stop_waiting_for_the_slot_records_the_wait_and_the_holder() {
        let directory = tempfile::tempdir().expect("workspace");
        let configuration: LspConfiguration =
            serde_json::from_value(serde_json::json!({ "embedded": "ty" })).expect("configuration");
        let key = LspProcessKey::named("python");
        let pool = EnginePool::new(
            directory.path(),
            BTreeMap::from([(key.clone(), configuration)]),
            BTreeMap::from([("python".to_owned(), key.clone())]),
        );
        let slot = pool.engines.get(&key).expect("slot");
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .install()
            .expect("the default filter parses");
        let holding =
            rift_tracing::traced!(component = "engine", operation = "search.request", async {
                slot.hold().await
            })
            .await;
        let mut stop = Box::pin(Arc::clone(slot).end_session());
        let waiting = tokio::select! {
            biased;
            () = &mut stop => false,
            () = std::future::ready(()) => true,
        };
        assert!(waiting, "the stop waits while the slot is held");
        drop(holding);
        stop.await;
        drop(recorder);
        pool.shutdown().await;

        let records = drain.queued_records();
        let holds = records
            .iter()
            .filter(|record| record.message() == "lock.held")
            .map(fields)
            .filter(|hold| {
                hold["span"] == "closed"
                    && hold["lock.name"] == ENGINE_SLOT_LOCK
                    && hold["lock.mode"] == "exclusive"
            })
            .count();
        assert_eq!(holds, 2, "both acquisitions were released");
        let wait = records
            .iter()
            .find(|record| {
                record.message() == "lock.wait" && record.fields().contains("\"span\":\"closed\"")
            })
            .expect("the contended stop opened a wait span");
        let wait = fields(wait);
        assert_eq!(wait["lock.name"], ENGINE_SLOT_LOCK, "{wait}");
        assert_eq!(wait["outcome"], "acquired", "{wait}");
        assert_eq!(wait["holder"], "search.request", "{wait}");
    }

    /// A configured program that does not exist reaches the caller as `launch_failed`, and
    /// the workspace log names the program and the operating error behind it. Cold first use
    /// read `rift server logs --component engine` after exactly this refusal and found it empty.
    #[tokio::test]
    async fn a_missing_program_is_recorded_with_its_cause() {
        let (failure, recorded) = start_refusal(MISSING_PROGRAM, 1).await;
        assert!(
            failure.slug() == errors::lsp::engine_launch_failed::SLUG,
            "a missing program answers launch_failed: {failure:?}"
        );
        let record = naming(&recorded, "language engine did not start");
        assert_eq!(record.level(), "warn", "{record:?}");
        assert_eq!(record.component(), "engine", "{record:?}");
        assert_eq!(fields(record)["program"], MISSING_PROGRAM, "{record:?}");
        assert!(
            record.fields().contains(&missing_program_cause()),
            "the record names the cause: {record:?}"
        );
    }

    /// The spent budget names the failure it is surfacing. On its own it said the budget was
    /// spent, which is the outcome and not the reason the caller was refused.
    #[tokio::test]
    async fn the_spent_restart_budget_names_the_failure_it_surfaces() {
        let (_, recorded) = start_refusal(MISSING_PROGRAM, 1).await;
        let record = naming(&recorded, "restart budget is spent");
        assert_eq!(fields(record)["program"], MISSING_PROGRAM, "{record:?}");
        assert!(
            record.fields().contains(&missing_program_cause()),
            "the budget record carries the cause: {record:?}"
        );
    }

    async fn refuse_three_restarts(slot: &EngineSlot) -> tokio::sync::MutexGuard<'_, SlotState> {
        let mut state = slot.state.lock().await;
        state.restarts.started = true;
        for _ in 0..3 {
            assert!(
                slot.start_within_budget(&mut state, None, read_deadline())
                    .await
                    .is_err()
            );
        }
        state
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_pool_shutdown_reports_the_next_engines_refusals_once() {
        let directory = tempfile::tempdir().expect("workspace");
        let first = LspProcessKey::named("a");
        let next = LspProcessKey::named("b");
        let mut configuration = table(MISSING_PROGRAM);
        configuration.restart.attempts = 0;
        let window = configuration.restart.window();
        let pool = EnginePool::new(
            directory.path(),
            BTreeMap::from([
                (first.clone(), configuration.clone()),
                (next.clone(), configuration),
            ]),
            BTreeMap::new(),
        );
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .install()
            .expect("capture engine records");
        let slot = pool.engine_by_key(&next).expect("second engine");
        drop(refuse_three_restarts(slot).await);

        let replacement = pool.reconfigure(directory.path(), BTreeMap::new(), BTreeMap::new());
        let held = pool
            .engine_by_key(&first)
            .expect("first engine")
            .state
            .lock()
            .await;
        // Poll shutdown once while the first engine is busy, then cancel it.
        tokio::select! {
            biased;
            () = pool.shutdown_replaced_by(&replacement) => panic!("the first engine is busy"),
            () = std::future::ready(()) => {}
        }
        drop(held);
        let mut reports = || {
            drain
                .queued_records()
                .into_iter()
                .filter(|record| record.message().contains("restart budget"))
                .collect::<Vec<_>>()
        };
        assert!(reports().is_empty());
        drop(pool);
        let sent = reports();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].level(), "warn");
        assert_eq!(fields(&sent[0])["engine"], "b");
        assert_eq!(fields(&sent[0])["requests"], "3");
        tokio::time::advance(window).await;
        tokio::task::yield_now().await;
        assert!(reports().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn idle_engine_reports_refusals_at_the_end_of_the_window() {
        let directory = tempfile::tempdir().expect("workspace");
        let key = LspProcessKey::named("rust");
        let mut configuration = table(MISSING_PROGRAM);
        configuration.restart.attempts = 0;
        let window = configuration.restart.window();
        let pool = EnginePool::new(
            directory.path(),
            BTreeMap::from([(key.clone(), configuration)]),
            BTreeMap::from([("rust".to_owned(), key.clone())]),
        );
        let slot = pool.engine_by_key(&key).expect("engine");
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .install()
            .expect("capture engine records");
        let mut state = refuse_three_restarts(slot).await;
        let message = "restart budget";
        tokio::task::yield_now().await;
        let before = drain.queued_records();
        assert!(before.iter().all(|r| !r.message().contains(message)));
        // A request can still own the slot. Reporting must need no exchange or shutdown.
        tokio::time::advance(window + Duration::from_millis(1)).await;
        tokio::task::yield_now().await;
        let ended = drain.queued_records();
        let report = naming(&ended, message);
        assert_eq!(report.level(), "warn");
        assert_eq!(
            report.message(),
            "language engine restart budget is spent for this window"
        );
        assert_eq!(fields(report)["requests"], "3");
        assert_eq!(fields(report)["program"], MISSING_PROGRAM);
        assert_eq!(fields(report)["engine"], "rust");
        assert_eq!(
            ended
                .iter()
                .filter(|r| r.message().contains(message))
                .count(),
            1
        );
        assert!(
            slot.start_within_budget(&mut state, None, read_deadline())
                .await
                .is_err()
        );
        drop(state);
        pool.shutdown().await;
        tokio::time::advance(window + Duration::from_millis(1)).await;
        tokio::task::yield_now().await;
        let stopped = drain.queued_records();
        assert_eq!(fields(naming(&stopped, message))["requests"], "1");
        assert_eq!(
            stopped
                .iter()
                .filter(|r| r.message().contains(message))
                .count(),
            1
        );
    }

    /// A warning filtered by level still names the cause and the count for the whole window.
    #[tokio::test]
    async fn repeated_failed_engine_requests_share_one_warning_and_a_count() {
        let directory = tempfile::tempdir().expect("workspace");
        let configuration: LspConfiguration = serde_json::from_value(serde_json::json!({
            "command": [MISSING_PROGRAM], "restart": { "attempts": 0 }
        }))
        .expect("configuration");
        let key = LspProcessKey::named("rust");
        let pool = EnginePool::new(
            directory.path(),
            BTreeMap::from([(key.clone(), configuration)]),
            BTreeMap::from([("rust".to_owned(), key.clone())]),
        );
        let slot = pool.engine_by_key(&key).expect("slot");
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .install()
            .expect("capture engine records");
        for _file in 0..8 {
            let answer = slot
                .request(
                    |session| Box::pin(async move { Ok(session.document_version()) }),
                    read_deadline(),
                )
                .await;
            assert!(answer.is_err());
        }
        pool.shutdown().await;
        let records = drain.queued_records();
        let budget = records
            .iter()
            .filter(|record| record.message().contains("restart budget"))
            .collect::<Vec<_>>();
        let [warning] = budget.as_slice() else {
            panic!("expected one restart budget record: {budget:?}");
        };
        assert_eq!(warning.level(), "warn");
        assert_eq!(
            warning.message(),
            "language engine restart budget is spent for this window"
        );
        let counts = fields(warning);
        assert_eq!(counts["requests"], "8");
        assert_eq!(counts["attempts"], "0");
        assert_eq!(counts["engine"], "rust");
        assert_eq!(counts["program"], MISSING_PROGRAM);
        assert_eq!(counts["workspace"], directory.path().display().to_string());
        assert!(warning.fields().contains(&missing_program_cause()));
    }

    /// A program no restart can fix returns at once, and records before it does. That arm
    /// never reaches the budget, so nothing else would have recorded it.
    #[tokio::test]
    async fn a_program_no_restart_can_fix_is_recorded_before_it_refuses() {
        let (failure, recorded) = start_refusal("/rift-engine-absolute", 4).await;
        assert!(
            !restart_may_help(&failure),
            "an absolute program is refused without spending a restart: {failure:?}"
        );
        let record = naming(&recorded, "language engine did not start");
        let carried = fields(record);
        assert_eq!(carried["retrying"], "false", "{record:?}");
        assert_eq!(carried["program"], "/rift-engine-absolute", "{record:?}");
        assert!(
            !recorded
                .iter()
                .any(|record| record.message().contains("restart budget is spent")),
            "the budget is untouched: {recorded:#?}"
        );
    }

    /// A `sh` engine that appends what it reads to the file its first argument names:
    /// `start` once, `open <file>` and `close <file>` per document notification, and
    /// each request's method. It answers every request with one location, and once it
    /// has answered `deaf_after` requests, `initialize` included, it stops reading its
    /// input, as a hung engine does; `0` keeps it reading. With `watching`, it
    /// registers one `**/*.rs` file watcher once initialized.
    #[cfg(unix)]
    fn logging_slot(directory: &Path, watching: bool, deaf_after: u32) -> EnginePool {
        const SCRIPT: &str = r#"log="$1"
echo start >> "$log"
answered=0
frame() { printf 'Content-Length: %d\r\n\r\n%s' "${#1}" "$1"; }
answer() {
  frame "$1"
  answered=$((answered + 1))
  if [ "$answered" -eq DEAF_AFTER ]; then exec sleep 60; fi
}
while IFS= read -r header; do
  IFS= read -r blank
  length=${header%?}; length=${length##*[!0-9]}
  body=$(dd bs=1 count="$length" 2>/dev/null)
  case "$body" in *'"id":'*) id=${body#*\"id\":}; id=${id%%[!0-9]*} ;; *) id= ;; esac
  case "$body" in *'"uri":"'*) file=${body#*\"uri\":\"}; file=${file%%\"*}; file=${file##*/} ;; *) file= ;; esac
  case "$body" in
    *'"method":"initialize"'*)
      answer "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"capabilities\":{\"referencesProvider\":true}}}" ;;
    *'"method":"initialized"'*)
      REGISTER ;;
    *'"method":"textDocument/didOpen"'*)
      echo "open $file" >> "$log" ;;
    *'"method":"textDocument/didClose"'*)
      echo "close $file" >> "$log" ;;
    *'"method":"shutdown"'*)
      frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":null}" ;;
    *'"method":"exit"'*)
      exit 0 ;;
    *'"id":'[0-9]*)
      method=${body#*\"method\":\"}; echo "${method%%\"*}" >> "$log"
      answer "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":[{\"uri\":\"file:///lib.rs\",\"range\":{\"start\":{\"line\":0,\"character\":0},\"end\":{\"line\":0,\"character\":1}}}]}" ;;
  esac
done
"#;
        const REGISTER: &str = r#"frame '{"jsonrpc":"2.0","id":"watch","method":"client/registerCapability","params":{"registrations":[{"id":"watch-rust","method":"workspace/didChangeWatchedFiles","registerOptions":{"watchers":[{"globPattern":"**/*.rs"}]}}]}}'"#;
        let script = directory.join("engine.sh");
        std::fs::write(
            &script,
            SCRIPT
                .replace("DEAF_AFTER", &deaf_after.to_string())
                .replace("REGISTER", if watching { REGISTER } else { ":" }),
        )
        .expect("engine script");
        let mut configuration = table("sh");
        configuration.command = Some(CommandInput::ProgramAndArguments(vec![
            "sh".to_owned(),
            script.display().to_string(),
            directory.join("engine.log").display().to_string(),
        ]));
        configuration.initialization_options = None;
        let key = LspProcessKey::named("rust");
        EnginePool::new(
            directory,
            BTreeMap::from([(key.clone(), configuration)]),
            BTreeMap::from([("rust".to_owned(), key)]),
        )
    }

    /// The `finish` step of an exchange about `lib.rs`: closes it.
    #[cfg(unix)]
    fn close_lib(session: &mut EngineSession) -> SessionFuture<'_, ()> {
        Box::pin(async move {
            let _closed = session
                .close(&rift_core::ProjectPath::new("lib.rs").expect("path"))
                .await;
        })
    }

    /// An operation that asks the engine nothing and answers the session's document
    /// version, so a request runs it on a session without waiting on the engine.
    #[cfg(unix)]
    fn document_version(session: &mut EngineSession) -> SessionFuture<'_, Result<i32, RiftError>> {
        Box::pin(async move { Ok(session.document_version()) })
    }

    /// The lines the `logging_slot` engine appended.
    #[cfg(unix)]
    fn engine_log(directory: &Path) -> Vec<String> {
        std::fs::read_to_string(directory.join("engine.log"))
            .expect("the engine records what it reads")
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// An exchange dropped while its request waits for the engine keeps the session:
    /// nothing was cut part-written, so the slot keeps it live and spends no restart,
    /// and the next exchange sends `didClose` for the document the dropped one left
    /// open before its own `didOpen`, on the same engine.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_dropped_exchange_keeps_its_session_and_the_next_one_closes_its_document() {
        let directory = tempfile::tempdir().expect("workspace");
        let pool = logging_slot(directory.path(), false, 0);
        let key = LspProcessKey::named("rust");
        let slot = pool.engine_by_key(&key).expect("slot");
        let asked = Arc::new(tokio::sync::Notify::new());
        {
            let operation_started = Arc::clone(&asked);
            let exchange = slot.request_exchange(
                open_lib,
                move |_session| {
                    let started = Arc::clone(&operation_started);
                    Box::pin(async move {
                        started.notify_one();
                        std::future::pending::<Result<(), RiftError>>().await
                    })
                },
                close_lib,
                read_deadline(),
            );
            tokio::pin!(exchange);
            tokio::select! {
                result = &mut exchange => panic!("the operation must wait: {result:?}"),
                () = asked.notified() => {},
            }
        }
        let state = slot.state.lock().await;
        assert!(
            state.session.as_ref().is_some_and(EngineSession::is_intact),
            "the dropped exchange cut no frame, so its session stays"
        );
        assert!(state.restarts.spent.is_empty(), "no restart was spent");
        drop(state);
        assert_ne!(pool.state_for_key(&key), Some(LspState::Failed));

        let attempts = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let answered = slot
            .request_exchange(
                open_lib,
                counted_references(&attempts),
                close_lib,
                read_deadline(),
            )
            .await
            .expect("the kept session serves the next exchange");
        assert_eq!(answered, Some(1));
        pool.shutdown().await;
        assert_eq!(
            engine_log(directory.path()),
            [
                "start",
                "open lib.rs",
                "close lib.rs",
                "open lib.rs",
                "textDocument/references",
                "close lib.rs",
            ],
            "one engine, and the left-open document closed before it opens again"
        );
    }

    /// Polls `exchange` until `reached` holds, as a barrier that proves where the
    /// exchange waits before the test drops it. Each poll runs the exchange to its next
    /// wait, and an engine that stopped reading holds a large write there, so the first
    /// poll normally reaches it; the bound turns a wait elsewhere into a failure.
    #[cfg(unix)]
    async fn poll_until<T: std::fmt::Debug>(
        exchange: &mut std::pin::Pin<&mut impl Future<Output = Result<T, RiftError>>>,
        reached: impl Fn() -> bool,
    ) {
        const POLLS_MAX: usize = 64;
        for _poll in 0..POLLS_MAX {
            tokio::select! {
                biased;
                result = exchange.as_mut() => panic!("the exchange must wait: {result:?}"),
                () = tokio::task::yield_now() => {}
            }
            if reached() {
                return;
            }
        }
        panic!("the exchange never reached the wait under test in {POLLS_MAX} polls");
    }

    /// An exchange dropped while its `didOpen` frame is part-written to an engine that
    /// stopped reading discards the session, and the next request starts a replacement
    /// that spends no restart: Rift discarded a session whose engine still ran.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_exchange_dropped_mid_frame_discards_its_session() {
        let directory = tempfile::tempdir().expect("workspace");
        let pool = logging_slot(directory.path(), false, 1);
        let key = LspProcessKey::named("rust");
        let slot = pool.engine_by_key(&key).expect("slot");
        slot.request(document_version, read_deadline())
            .await
            .expect("the engine answers initialize before it stops reading");
        let opening = Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            let began = Arc::clone(&opening);
            let exchange = slot.request_exchange(
                move |session| {
                    began.store(true, std::sync::atomic::Ordering::SeqCst);
                    Box::pin(async move {
                        session
                            .open(
                                &rift_core::ProjectPath::new("lib.rs").expect("path"),
                                "rust",
                                "x".repeat(1 << 20),
                            )
                            .await
                    })
                },
                |_session| Box::pin(async { Ok(()) }),
                close_lib,
                read_deadline(),
            );
            tokio::pin!(exchange);
            poll_until(&mut exchange, || {
                opening.load(std::sync::atomic::Ordering::SeqCst)
            })
            .await;
        }
        assert!(
            slot.state.lock().await.session.is_none(),
            "a didOpen frame cut part-written discards the session"
        );
        assert_eq!(pool.state_for_key(&key), Some(LspState::Failed));

        let reopened = slot
            .request(document_version, read_deadline())
            .await
            .expect("a replacement starts within the restart budget");
        assert_eq!(reopened, 0, "the replacement opened nothing");
        assert_eq!(
            slot.state.lock().await.restarts.spent.len(),
            0,
            "the replacement of a session Rift discarded spends no restart"
        );
        assert_eq!(
            engine_log(directory.path()),
            ["start", "start"],
            "the cut didOpen never reached the engine whole"
        );
    }

    /// An exchange dropped while the slot hands its live session the owed changes
    /// discards the session: the changes already left the slot's record, so the
    /// session would answer about files it was never told had moved.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_exchange_dropped_while_sending_owed_changes_discards_its_session() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::an_exchange_dropped_while_sending_owed_changes_discards_its_session"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let directory = tempfile::tempdir().expect("workspace");
        let pool = logging_slot(directory.path(), true, 2);
        let key = LspProcessKey::named("rust");
        let slot = pool.engine_by_key(&key).expect("slot");
        let attempts = Arc::new(std::sync::atomic::AtomicU64::new(0));
        slot.request_exchange(
            open_lib,
            counted_references(&attempts),
            close_lib,
            read_deadline(),
        )
        .await
        .expect("the engine registers its watcher and answers before it stops reading");
        let changed =
            rift_index::FileRecord::Identity(fixture_file_key_1.clone().file_state(false));
        let many = PathChanges::resolve(
            (0..4_096).map(|index| {
                let path = ProjectPath::new(format!("f{index}.rs")).expect("path");
                (path, Some(changed.clone()))
            }),
            |_path| None,
        );
        pool.owe_changed_paths(&many);
        {
            let exchange = slot.request_exchange(
                open_lib,
                counted_references(&attempts),
                close_lib,
                read_deadline(),
            );
            tokio::pin!(exchange);
            poll_until(&mut exchange, || {
                slot.owed
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .paths
                    .is_empty()
            })
            .await;
        }
        assert!(
            slot.state.lock().await.session.is_none(),
            "a drop while sending owed changes discards the session"
        );
        assert_eq!(pool.state_for_key(&key), Some(LspState::Failed));
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the dropped exchange never reached its own request"
        );
    }

    /// A start whose request is dropped keeps running as the slot's own task, and the
    /// next request waits for that start instead of claiming another: one engine
    /// process, no restart spent, and the slot never reads failed.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_start_outlives_the_request_dropped_while_it_waits() {
        let directory = tempfile::tempdir().expect("workspace");
        let pool = logging_slot(directory.path(), false, 0);
        let key = LspProcessKey::named("rust");
        let slot = pool.engine_by_key(&key).expect("slot");
        {
            let exchange = slot.request(document_version, read_deadline());
            tokio::pin!(exchange);
            poll_until(&mut exchange, || {
                pool.state_for_key(&key) == Some(LspState::Starting)
            })
            .await;
        }
        assert_eq!(
            pool.state_for_key(&key),
            Some(LspState::Starting),
            "a start in flight is no failure"
        );
        let version = slot
            .request(document_version, read_deadline())
            .await
            .expect("the next request meets the start in flight");
        assert_eq!(version, 0, "the started session opened nothing");
        assert!(
            slot.state.lock().await.restarts.spent.is_empty(),
            "the one start claimed no restart"
        );
        pool.shutdown().await;
        assert_eq!(
            engine_log(directory.path()),
            ["start"],
            "one engine process"
        );
    }

    /// A pool shut down while a start is in flight ends that start with the slot.
    #[cfg(unix)]
    #[tokio::test]
    async fn shutting_down_the_pool_ends_a_start_in_flight() {
        let directory = tempfile::tempdir().expect("workspace");
        let pool = logging_slot(directory.path(), false, 0);
        let key = LspProcessKey::named("rust");
        let slot = pool.engine_by_key(&key).expect("slot");
        {
            let exchange = slot.request(document_version, read_deadline());
            tokio::pin!(exchange);
            poll_until(&mut exchange, || {
                pool.state_for_key(&key) == Some(LspState::Starting)
            })
            .await;
        }
        pool.shutdown().await;
        let state = slot.state.lock().await;
        assert!(state.starting.is_none(), "the shutdown took the start");
        assert!(state.session.is_none(), "no session outlives the shutdown");
    }

    #[tokio::test(start_paused = true)]
    async fn a_pending_restart_reports_its_own_previous_failure_at_the_deadline() {
        let directory = tempfile::tempdir().expect("workspace");
        let key = LspProcessKey::named("rust");
        let pool = EnginePool::new(
            directory.path(),
            BTreeMap::from([(key.clone(), table("server"))]),
            BTreeMap::from([("rust".to_owned(), key.clone())]),
        );
        let slot = pool.engine_by_key(&key).expect("engine");
        let mut state = SlotState::default();
        for method in ["initialize", "initialized"] {
            let timeout = errors::lsp::engine_timed_out()
                .method(method)
                .timeout_ms(500_u64)
                .error();
            let refused = slot.start_failure(timeout);
            assert_eq!(refused.slug(), errors::lsp::engine_launch_failed::SLUG);
            assert!(refused.detail().contains(method));
        }
        let failure = slot.start_failure(
            errors::lsp::engine_refused_terminal()
                .method("initialize")
                .code(-32603_i64)
                .message("toolchain unavailable")
                .error(),
        );
        slot.remember_start(Some(failure.clone()));
        let later = slot.start_failure(
            errors::lsp::engine_timed_out()
                .method("initialize")
                .timeout_ms(500_u64)
                .error(),
        );
        assert_eq!(later.to_string(), failure.to_string());
        assert_eq!(slot.admission_failure().to_string(), failure.to_string());
        state.starting = Some(tokio::spawn(std::future::pending()));
        let deadline = Instant::now() + Duration::from_secs(1);
        let Err(refused) = slot.start_within_budget(&mut state, None, deadline).await else {
            panic!("a pending start has no session");
        };
        assert_eq!(Instant::now(), deadline);
        assert_eq!(refused.to_string(), failure.to_string());
        assert!(refused.detail().contains("toolchain unavailable"));
        assert!(refused.detail().contains("[lsp.rust]"));
        let start = state
            .starting
            .take()
            .expect("the next caller still owns the start");
        assert!(!start.is_finished());
        start.abort();
        pool.shutdown().await;
    }

    fn table(program: &str) -> LspConfiguration {
        LspConfiguration {
            command: Some(CommandInput::Program(program.to_owned())),
            embedded: None,
            package_manager: None,
            environment: BTreeMap::new(),
            initialization_options: Some(serde_json::json!({ "engine": "fake" })),
            timeouts: rift_protocol::configuration::LspTimeouts {
                start: ConfiguredDuration::from_millis(10_000),
                request: ConfiguredDuration::from_millis(20_000),
            },
            settle_delay: ConfiguredDuration::from_millis(500),
            output_limit: ByteSize::from_bytes(2_048),
            retry: RetryPolicy::default(),
            restart: RestartPolicy::default(),
        }
    }

    /// The spawned program a test fixture's table names.
    fn fixture_program(configuration: &LspConfiguration) -> &str {
        configuration
            .command
            .as_ref()
            .expect("the fixture names a command")
            .program()
    }

    fn language(name: &str, dialect: Option<&str>) -> Language {
        Language {
            name: name.to_owned(),
            dialect: dialect.map(str::to_owned),
        }
    }

    fn pool(entries: Vec<(&str, LspConfiguration, &[&str])>) -> EnginePool {
        let mut definitions = BTreeMap::new();
        let mut bindings = BTreeMap::new();
        for (name, configuration, languages) in entries {
            let key = LspProcessKey::named(name);
            definitions.insert(key.clone(), configuration);
            for language in languages {
                bindings.insert((*language).to_owned(), key.clone());
            }
        }
        EnginePool::new(Path::new("/rift-test-root"), definitions, bindings)
    }

    /// Past the deadline, the failure names what the engine was doing: one that is ready has
    /// no analysis to wait for.
    #[test]
    fn a_spent_deadline_names_the_state_of_the_engine() {
        let built = pool(vec![("ty", table("uvx"), &["python"])]);
        let slot = built
            .engine_by_key(&LspProcessKey::named("ty"))
            .expect("slot");
        for (state, said) in [
            (LspState::Ready, "ty is ready but did not answer in time;"),
            (LspState::Analyzing, "ty is still analyzing the project;"),
            (
                LspState::Starting,
                "ty has not reported yet that it is ready;",
            ),
            (LspState::Failed, "ty is not running;"),
        ] {
            slot.report_state(state);
            let text = slot.readiness_failure(None).detail();
            assert!(text.contains(said), "{text}");
        }
    }

    #[test]
    fn engine_for_maps_identity_segments_and_answers_nothing_else() {
        let built = pool(vec![
            ("ty", table("uvx"), &["python"]),
            (
                "typescript",
                table("bunx"),
                &["typescript", "typescript:tsx"],
            ),
        ]);
        let python = built
            .engine_for(&language("python", None))
            .expect("python is served");
        assert_eq!(python.name(), "ty");
        assert_eq!(fixture_program(python.configuration()), "uvx");
        let tsx = built
            .engine_for(&language("typescript", Some("tsx")))
            .expect("the tsx dialect segment is served");
        assert_eq!(tsx.name(), "typescript");
        assert!(
            built.engine_for(&language("go", None)).is_none(),
            "an unclaimed language answers no engine"
        );
        assert!(
            built
                .engine_for(&language("python", Some("cython")))
                .is_none(),
            "a dialect segment is not covered by its bare name"
        );
    }

    #[test]
    fn named_and_inline_process_keys_with_equal_text_remain_separate() {
        let named = LspProcessKey::named("rust");
        let inline = LspProcessKey::inline(&language("rust", None));
        let definitions = BTreeMap::from([
            (named.clone(), table("shared")),
            (inline.clone(), table("inline")),
        ]);
        let bindings = BTreeMap::from([
            ("python".to_owned(), named.clone()),
            ("rust".to_owned(), inline.clone()),
        ]);
        let built = EnginePool::new(Path::new("/rift-test-root"), definitions, bindings);
        assert_eq!(
            built
                .engine_for(&language("python", None))
                .expect("python binding")
                .configuration()
                .command
                .as_ref()
                .expect("the fixture names a command")
                .program(),
            "shared"
        );
        assert_eq!(
            built
                .engine_for(&language("rust", None))
                .expect("rust binding")
                .configuration()
                .command
                .as_ref()
                .expect("the fixture names a command")
                .program(),
            "inline"
        );
        assert_eq!(
            built
                .engine_for(&language("python", None))
                .expect("python binding")
                .process_key(),
            &named,
            "a named definition keeps the name it was configured under"
        );
        assert_eq!(
            built
                .engine_for(&language("rust", None))
                .expect("rust binding")
                .process_key(),
            &inline,
            "an inline definition is keyed by the exact language identity owning it"
        );
    }

    #[test]
    fn built_from_compares_definitions_and_bindings() {
        let key = LspProcessKey::named("ty");
        let definitions = BTreeMap::from([(key.clone(), table("uvx"))]);
        let bindings = BTreeMap::from([("python".to_owned(), key.clone())]);
        let built = EnginePool::new(
            Path::new("/rift-test-root"),
            definitions.clone(),
            bindings.clone(),
        );
        assert!(built.built_from(&definitions, &bindings));
        let renamed = BTreeMap::from([(LspProcessKey::named("pyright"), table("uvx"))]);
        assert!(!built.built_from(&renamed, &bindings));
        let mut retimed = definitions.clone();
        if let Some(engine) = retimed.get_mut(&key) {
            engine.timeouts.request = ConfiguredDuration::from_millis(30_000);
        }
        assert!(!built.built_from(&retimed, &bindings));
        assert!(!built.built_from(&definitions, &BTreeMap::new()));
    }

    #[tokio::test]
    async fn an_active_ready_slot_reports_ready_without_waiting_for_its_request() {
        let key = LspProcessKey::named("ty");
        let definitions = BTreeMap::from([(key.clone(), table("uvx"))]);
        let bindings = BTreeMap::from([("python".to_owned(), key.clone())]);
        let built = EnginePool::new(Path::new("/rift-test-root"), definitions, bindings);
        let slot = built.engine_by_key(&key).expect("configured slot");
        slot.report_readiness(EngineReadiness::Ready);

        let held = slot.state.lock().await;
        assert_eq!(built.state_for_key(&key), Some(LspState::Ready));
        drop(held);

        slot.report_readiness(EngineReadiness::Analyzing);
        assert_eq!(built.state_for_key(&key), Some(LspState::Analyzing));
        assert_eq!(built.state_for_key(&LspProcessKey::named("absent")), None);
    }

    #[test]
    fn reconfigure_reuses_only_unchanged_slots() {
        let kept = LspProcessKey::named("kept");
        let changed = LspProcessKey::named("changed");
        let definitions = BTreeMap::from([
            (kept.clone(), table("kept")),
            (changed.clone(), table("before")),
        ]);
        let bindings = BTreeMap::from([
            ("rust".to_owned(), kept.clone()),
            ("python".to_owned(), changed.clone()),
        ]);
        let built = EnginePool::new(
            Path::new("/rift-test-root"),
            definitions.clone(),
            bindings.clone(),
        );
        let kept_before = Arc::clone(built.engines.get(&kept).expect("kept slot"));
        let changed_before = Arc::clone(built.engines.get(&changed).expect("changed slot"));

        let mut replacement = definitions;
        replacement.insert(changed.clone(), table("after"));
        let rebuilt = built.reconfigure(Path::new("/rift-test-root"), replacement, bindings);
        assert!(Arc::ptr_eq(
            &kept_before,
            rebuilt.engines.get(&kept).expect("reused slot")
        ));
        assert!(!Arc::ptr_eq(
            &changed_before,
            rebuilt.engines.get(&changed).expect("new slot")
        ));

        let moved = rebuilt.reconfigure(
            Path::new("/other-root"),
            BTreeMap::from([
                (kept.clone(), table("kept")),
                (changed.clone(), table("after")),
            ]),
            BTreeMap::new(),
        );
        assert!(!Arc::ptr_eq(
            rebuilt.engines.get(&kept).expect("old root slot"),
            moved.engines.get(&kept).expect("new root slot")
        ));
    }

    fn restart_policy(attempts: u64, window_ms: u64) -> RestartPolicy {
        RestartPolicy {
            attempts,
            window: ConfiguredDuration::from_millis(window_ms),
        }
    }

    #[test]
    fn a_slots_first_start_is_the_start_not_a_restart() {
        let policy = restart_policy(0, 60_000);
        let mut budget = RestartBudget::default();
        let start = Instant::now();
        assert!(
            budget.claim(&policy, start),
            "a slot that never started an engine starts one with no budget at all"
        );
        assert!(
            !budget.claim(&policy, start),
            "every later start is a restart, and this policy allows none"
        );
    }

    #[test]
    fn restarts_spend_the_budget_and_stop_at_the_bound() {
        let policy = restart_policy(2, 60_000);
        let mut budget = RestartBudget::default();
        let start = Instant::now();
        assert!(budget.claim(&policy, start), "the start is free");
        assert!(budget.claim(&policy, start), "the first restart fits");
        assert!(budget.claim(&policy, start), "the second restart fits");
        assert!(!budget.claim(&policy, start), "the third is past the bound");
        assert_eq!(
            budget.spent.len(),
            2,
            "a refused claim is never recorded, so the queue stays bounded"
        );
    }

    #[test]
    fn a_restart_older_than_the_window_stops_counting() {
        let policy = restart_policy(1, 60_000);
        let mut budget = RestartBudget::default();
        let start = Instant::now();
        assert!(budget.claim(&policy, start));
        assert!(budget.claim(&policy, start), "the one restart fits");
        let inside = start + Duration::from_millis(59_999);
        assert!(
            !budget.claim(&policy, inside),
            "a restart still inside the window keeps the budget spent"
        );
        let past = start + Duration::from_mins(1);
        assert!(
            budget.claim(&policy, past),
            "the earlier restart left the window, so the budget is free again"
        );
        assert_eq!(budget.spent.len(), 1);
    }

    #[test]
    fn restart_refusals_are_counted_once_per_window_and_flushed_at_stop() {
        let mut budget = Refusals::default();
        let start = Instant::now();
        let window = Duration::from_secs(60);
        assert!(budget.refuse(start, None));
        for _request in 0..100 {
            assert!(!budget.refuse(start, None));
        }
        assert!(budget.take_refused(Some((start, window))).is_none());
        assert_eq!(
            budget
                .take_refused(Some((start + window, window)))
                .map(|report| report.refused),
            Some(101)
        );
        assert!(budget.refuse(start + window, None));
        assert!(!budget.refuse(start + window, None));
        assert_eq!(
            budget.take_refused(None).map(|report| report.refused),
            Some(2)
        );
        assert!(budget.take_refused(None).is_none());
    }

    #[test]
    fn a_configuration_error_is_the_one_failure_no_restart_helps() {
        let absolute = errors::lsp::engine_program_absolute()
            .program("/usr/bin/engine")
            .error();
        assert!(!restart_may_help(&absolute));
        assert!(!restart_may_help(
            &errors::lsp::engine_program_empty().error()
        ));
        assert!(restart_may_help(&errors::lsp::engine_ended().error()));
        assert!(restart_may_help(
            &errors::lsp::engine_timed_out()
                .method("textDocument/rename")
                .timeout_ms(1_000_u64)
                .error()
        ));
    }

    #[test]
    fn outgoing_settlement_trusts_ready_and_a_quiet_unconfirmed_engine_alone() {
        use EngineReadiness::{Analyzing, Ready, Unconfirmed};
        for (readiness, quiet, expected) in [
            (Analyzing, false, OutgoingSettlement::Retry),
            (Analyzing, true, OutgoingSettlement::Retry),
            (Unconfirmed, false, OutgoingSettlement::Retry),
            (Unconfirmed, true, OutgoingSettlement::Unconfirmed),
            (Ready, false, OutgoingSettlement::Ready),
            (Ready, true, OutgoingSettlement::Ready),
        ] {
            assert_eq!(
                outgoing_settlement(readiness, quiet),
                expected,
                "{readiness:?} quiet={quiet}"
            );
        }
    }

    /// A retry still in flight is abandoned at the walk deadline. This paused-clock unit
    /// owns the deadline check; the LSP integration test checks the exchange the dropped
    /// retry leaves behind.
    #[tokio::test(start_paused = true)]
    async fn a_retry_in_flight_ends_at_the_walk_deadline() {
        let started = Instant::now();
        let deadline = started + Duration::from_secs(1);
        let mut retrying: Option<(Instant, Transient<()>)> = Some((deadline, Transient::Analyzing));

        let ended = attempt_within(
            &mut retrying,
            std::future::pending::<Result<(), RiftError>>(),
        )
        .await;

        assert!(matches!(ended, AttemptEnd::Spent(Transient::Analyzing)));
        assert_eq!(
            Instant::now(),
            deadline,
            "the retry ends at the walk deadline"
        );
        assert!(retrying.is_none(), "the spent retry has no later exchange");
    }

    #[tokio::test(start_paused = true)]
    async fn graph_slot_expiry_never_starts_an_exchange() {
        use std::future::{Future as _, poll_fn};
        use std::task::Poll;

        fn unexpected_request(
            _session: &mut EngineSession,
        ) -> SessionFuture<'_, Result<Option<()>, RiftError>> {
            panic!("the elapsed walk sent its first request");
        }

        let key = LspProcessKey::named("rust");
        let pool = EnginePool::new(
            Path::new("/rift-test-root"),
            BTreeMap::from([(key.clone(), table("unlaunched-test-engine"))]),
            BTreeMap::new(),
        );
        let slot = pool.engine_by_key(&key).expect("slot");
        let held = slot.state.lock().await;
        let cutoff = Instant::now() + Duration::from_millis(100);
        let mut queued = Box::pin(slot.request_outgoing(
            begin_immediately,
            unexpected_request,
            finish_immediately,
            EngineWalkDeadline::AdmitBefore(cutoff),
        ));
        poll_fn(|context| {
            assert!(queued.as_mut().poll(context).is_pending());
            Poll::Ready(())
        })
        .await;
        tokio::time::advance(Duration::from_millis(100)).await;
        let refused = queued
            .await
            .expect_err("the queued read reached its deadline");
        assert_eq!(refused.slug(), errors::server::read_unavailable::SLUG);
        assert!(
            refused
                .to_string()
                .contains("read readiness deadline elapsed")
        );
        assert_eq!(Instant::now(), cutoff);
        let late = slot
            .request_outgoing(
                begin_immediately,
                unexpected_request,
                finish_immediately,
                EngineWalkDeadline::AdmitBefore(cutoff),
            )
            .await;
        let refused = late.expect_err("the read deadline already elapsed");
        assert_eq!(refused.slug(), errors::server::read_unavailable::SLUG);
        assert!(
            refused
                .to_string()
                .contains("read readiness deadline elapsed")
        );
        drop(held);

        let state = slot.state.lock().await;
        assert!(state.session.is_none() && state.starting.is_none());
        assert!(!state.restarts.started && state.restarts.spent.is_empty());
        assert!(!state.discarded);
    }

    /// The retry table shapes spacing, including the final interval up to the deadline.
    #[test]
    fn walk_wait_follows_the_retry_table_up_to_the_deadline() {
        let retry = RetryPolicy::default();
        let schedule = |next: &dyn Fn(u64, Duration) -> Option<Duration>| {
            let (mut attempt, mut elapsed) = (1_u64, Duration::ZERO);
            while let Some(wait) = next(attempt, elapsed) {
                elapsed += wait;
                attempt += 1;
            }
            (attempt, elapsed)
        };
        assert_eq!(
            schedule(&|attempt, _| retry.delay_after(attempt)),
            (8, Duration::from_millis(9_750))
        );
        let start = Instant::now();
        let deadline = start + Duration::from_secs(30);
        assert_eq!(
            schedule(&|attempt, elapsed| walk_wait(&retry, attempt, start + elapsed, deadline)),
            (19, Duration::from_secs(30))
        );
        let never = start + Duration::from_hours(24);
        assert_eq!(
            schedule(&|attempt, elapsed| walk_wait(&retry, attempt, start + elapsed, never)).0,
            RETRY_ATTEMPTS_MAX,
            "the attempt bound still holds a far deadline"
        );
    }

    /// Every retry draws its spacing from the remaining read deadline.
    #[test]
    fn the_absorbed_condition_decides_the_wait_after_an_attempt() {
        let retry = RetryPolicy::default();
        let first = retry
            .delay_after(1)
            .expect("the table waits after the first attempt");
        let limit = Duration::from_millis(retry.delay_limit.milliseconds());
        let past_the_table = retry.attempts;
        let now = Instant::now();
        let far = now + Duration::from_secs(60);
        let near = now + first / 2;
        let loading = Transient::<()>::Analyzing;
        let answered_nothing = Transient::AnsweredNothing(());
        for (transient, attempt, deadline, expected) in [
            (&loading, 1, far, Some(first)),
            (&loading, 1, near, Some(first / 2)),
            (&loading, past_the_table, far, Some(limit)),
            (&answered_nothing, 1, far, Some(first)),
            (&answered_nothing, 1, near, Some(first / 2)),
            (&answered_nothing, past_the_table, far, None),
        ] {
            assert_eq!(
                transient.wait_after(&retry, attempt, now, deadline),
                expected,
                "{transient:?} after attempt {attempt} with deadline {:?}",
                deadline - now
            );
        }
    }

    /// A `sh` engine that answers `initialize` and then announces work, answers
    /// each request with no location once it is sent, and ends its work with its
    /// answer to request number `analyzing_requests`, counted from the first
    /// request after `initialize`: the `$/progress` end and that request's
    /// answer arrive in one read, as they would from an engine whose end landed
    /// between two requests. Counting requests, not time, fixes the attempt
    /// that reads the end whatever each request costs. It leaves on `exit`, so
    /// a pool shutdown ends with the engine instead of at the shutdown timeout.
    #[cfg(unix)]
    fn analyzing_engine(directory: &Path, analyzing_requests: u64) -> LspConfiguration {
        const SCRIPT: &str = r#"frame() { printf 'Content-Length: %d\r\n\r\n%s' "${#1}" "$1"; }
asked=0
while IFS= read -r header; do
  IFS= read -r blank
  length=${header%?}; length=${length##*[!0-9]}
  body=$(dd bs=1 count="$length" 2>/dev/null)
  case "$body" in *'"id":'*) id=${body#*\"id\":}; id=${id%%[!0-9]*} ;; *) id= ;; esac
  case "$body" in
    *'"method":"initialize"'*)
      frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"capabilities\":{\"referencesProvider\":true}}}"
      frame '{"jsonrpc":"2.0","method":"$/progress","params":{"token":"fake/analysis","value":{"kind":"begin","title":"analysis"}}}' ;;
    *'"method":"exit"'*)
      exit 0 ;;
    *'"id":'*)
      asked=$((asked + 1))
      if [ "$asked" -eq ANALYZING_REQUESTS ]; then
        frame '{"jsonrpc":"2.0","method":"$/progress","params":{"token":"fake/analysis","value":{"kind":"end"}}}'
      fi
      frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":[]}" ;;
  esac
done
"#;
        let script = directory.join("engine.sh");
        std::fs::write(
            &script,
            SCRIPT.replace("ANALYZING_REQUESTS", &analyzing_requests.to_string()),
        )
        .expect("engine script");
        let mut configuration = table("sh");
        configuration.command = Some(CommandInput::ProgramAndArguments(vec![
            "sh".to_owned(),
            script.display().to_string(),
        ]));
        configuration.initialization_options = None;
        configuration
    }

    #[cfg(unix)]
    fn analyzing_slot(directory: &Path, analyzing_requests: u64) -> EnginePool {
        let key = LspProcessKey::named("rust");
        EnginePool::new(
            directory,
            BTreeMap::from([(key.clone(), analyzing_engine(directory, analyzing_requests))]),
            BTreeMap::from([("rust".to_owned(), key)]),
        )
    }

    /// One references request against the analyzing engine, counted.
    fn counted_references(
        attempts: &Arc<std::sync::atomic::AtomicU64>,
    ) -> impl for<'session> FnMut(
        &'session mut EngineSession,
    ) -> SessionFuture<'session, Result<Option<usize>, RiftError>> {
        let attempts = Arc::clone(attempts);
        move |session: &mut EngineSession| {
            attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move {
                let path = rift_core::ProjectPath::new("lib.rs").expect("path");
                let position = lsp_types::Position {
                    line: 0,
                    character: 3,
                };
                session
                    .references(&path, position)
                    .await
                    .map(|locations| Some(locations.len()))
            })
        }
    }

    fn open_lib(session: &mut EngineSession) -> SessionFuture<'_, Result<(), RiftError>> {
        Box::pin(async move {
            session
                .open(
                    &rift_core::ProjectPath::new("lib.rs").expect("path"),
                    "rust",
                    "fn beacon() {}\n".to_owned(),
                )
                .await
        })
    }

    /// Starts `slot`'s engine with one walk whose deadline has already passed.
    ///
    /// A walk's first attempt is bounded by no deadline, so this walk waits out
    /// the engine's start, makes that one attempt, and ends with the session
    /// kept. A walk after it takes its deadline on a running engine, and the
    /// start's cost never decides whether that walk reaches a second attempt.
    #[cfg(unix)]
    async fn start_engine(slot: &EngineSlot) {
        let attempts = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let started = slot
            .request_outgoing(
                begin_immediately,
                counted_references(&attempts),
                finish_immediately,
                EngineWalkDeadline::RetryUntil(Instant::now()),
            )
            .await;
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(
            slot.state.lock().await.session.is_some(),
            "the engine runs once its first walk ends: {started:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn an_exchange_ends_at_its_read_deadline_with_engine_progress() {
        let directory = tempfile::tempdir().expect("workspace");
        let pool = analyzing_slot(directory.path(), 9);
        let slot = pool
            .engine_by_key(&LspProcessKey::named("rust"))
            .expect("slot");
        let held = slot.state.lock().await;
        slot.report_state(LspState::Analyzing);
        let deadline = Instant::now() + Duration::from_millis(100);
        let exchange = slot.request_exchange(
            begin_immediately,
            document_version,
            finish_immediately,
            deadline,
        );
        tokio::pin!(exchange);
        std::future::poll_fn(|context| {
            assert!(std::future::Future::poll(exchange.as_mut(), context).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        tokio::time::advance(Duration::from_millis(100)).await;
        let failure = exchange
            .await
            .expect_err("the shared read deadline ends admission");
        assert_eq!(Instant::now(), deadline);
        assert_eq!(failure.slug(), errors::server::read_unavailable::SLUG);
        let text = failure.to_string();
        assert!(
            text.contains("language engine rust is still analyzing the project"),
            "{text}"
        );
        drop(held);
        pool.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_analyzing_exchange_stops_at_the_read_deadline() {
        let directory = tempfile::tempdir().expect("workspace");
        let pool = analyzing_slot(directory.path(), 99);
        let slot = pool
            .engine_by_key(&LspProcessKey::named("rust"))
            .expect("slot");
        start_engine(slot).await;
        {
            let mut state = slot.state.lock().await;
            let session = state.session.as_mut().expect("the engine is running");
            session.set_deadline(None);
            session
                .read_output(
                    Instant::now() + Duration::from_secs(30),
                    &EngineSession::is_analyzing,
                )
                .await
                .expect("the engine announces analysis before the deadline starts");
            assert!(session.is_analyzing());
            slot.report_readiness(session.readiness());
        }
        tokio::time::pause();
        let attempts = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let deadline = Instant::now() + Duration::from_millis(100);
        let exchange = slot.request_exchange(
            open_lib,
            counted_references(&attempts),
            finish_immediately,
            deadline,
        );
        tokio::pin!(exchange);
        poll_until(&mut exchange, || {
            attempts.load(std::sync::atomic::Ordering::SeqCst) > 0
        })
        .await;
        tokio::time::advance(deadline.saturating_duration_since(Instant::now())).await;
        let failure = exchange
            .await
            .expect_err("analysis remains outstanding at the deadline");
        // Tokio timers operate at millisecond granularity.
        assert!((deadline..=deadline + Duration::from_millis(1)).contains(&Instant::now()));
        assert_eq!(failure.slug(), errors::server::read_unavailable::SLUG);
        let text = failure.to_string();
        assert!(
            text.contains("language engine rust is still analyzing the project"),
            "{text}"
        );
        tokio::time::resume();
        pool.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_exchange_waits_for_admission_then_answers() {
        let directory = tempfile::tempdir().expect("workspace");
        let pool = logging_slot(directory.path(), false, 0);
        let slot = pool
            .engine_by_key(&LspProcessKey::named("rust"))
            .expect("slot");
        let held = slot.state.lock().await;
        let attempts = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let deadline = Instant::now() + Duration::from_secs(30);
        let exchange =
            slot.request_exchange(open_lib, counted_references(&attempts), close_lib, deadline);
        tokio::pin!(exchange);
        std::future::poll_fn(|context| {
            assert!(std::future::Future::poll(exchange.as_mut(), context).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        drop(held);
        assert_eq!(
            exchange.await.expect("admission opens before the deadline"),
            Some(1)
        );
        pool.shutdown().await;
    }

    /// One references request against the analyzing engine, stamped with the
    /// instant it starts.
    #[cfg(unix)]
    fn stamped_references(
        stamps: &Arc<std::sync::Mutex<Vec<Instant>>>,
    ) -> impl for<'session> FnMut(
        &'session mut EngineSession,
    ) -> SessionFuture<'session, Result<Option<usize>, RiftError>> {
        let stamps = Arc::clone(stamps);
        move |session: &mut EngineSession| {
            stamps.lock().expect("attempt stamps").push(Instant::now());
            Box::pin(async move {
                let path = rift_core::ProjectPath::new("lib.rs").expect("path");
                let position = lsp_types::Position {
                    line: 0,
                    character: 3,
                };
                session
                    .references(&path, position)
                    .await
                    .map(|locations| Some(locations.len()))
            })
        }
    }

    /// `operation`, with each attempt's start and end pushed to `times`.
    fn timed<T: Send + 'static>(
        times: &Arc<std::sync::Mutex<Vec<(Instant, Instant)>>>,
        mut operation: impl for<'session> FnMut(
            &'session mut EngineSession,
        )
            -> SessionFuture<'session, Result<T, RiftError>>,
    ) -> impl for<'session> FnMut(
        &'session mut EngineSession,
    ) -> SessionFuture<'session, Result<T, RiftError>> {
        let times = Arc::clone(times);
        move |session: &mut EngineSession| {
            let start = Instant::now();
            let answer = operation(session);
            let times = Arc::clone(&times);
            Box::pin(async move {
                let answer = answer.await;
                times
                    .lock()
                    .expect("attempt times")
                    .push((start, Instant::now()));
                answer
            })
        }
    }

    /// Asserts what a walk's deadline bounds, from each answered attempt's
    /// start and end and the instant the walk returned: the wait after every
    /// attempt but the last was scheduled to end before `deadline`, and the
    /// wait after the last would have passed it. A walk's first attempt runs
    /// unbounded by the deadline and a retry still in flight at it is
    /// abandoned there, so a walk returns past it only by what its first
    /// attempt takes.
    ///
    /// The loop decides a wait after its attempt ends and before the walk
    /// returns, so a wait [`walk_wait`] allows from the attempt's end was
    /// allowed, and one it refuses from the return was refused.
    #[cfg(unix)]
    fn assert_waits_under_the_deadline(
        retry: &RetryPolicy,
        deadline: Instant,
        times: &[(Instant, Instant)],
        returned: Instant,
    ) {
        let Some((_last, earlier)) = times.split_last() else {
            panic!("the walk made no attempt");
        };
        for (index, (_start, end)) in earlier.iter().enumerate() {
            let attempt = u64::try_from(index + 1).expect("an attempt number");
            assert!(
                walk_wait(retry, attempt, *end, deadline).is_some(),
                "the wait after attempt {attempt} was scheduled to end before the deadline: \
                 attempt ended {:?} before it",
                deadline.saturating_duration_since(*end)
            );
        }
        let attempts = u64::try_from(times.len()).expect("an attempt count");
        assert!(
            walk_wait(retry, attempts, returned, deadline).is_none(),
            "the walk ended once the wait after attempt {attempts} would pass the deadline: \
             returned {:?} before it",
            deadline.saturating_duration_since(returned)
        );
    }

    /// A walk waits under the deadline, past the retry table's attempt
    /// bound, and reads ready one `settle_delay` after the attempt that read
    /// the engine's end: this engine sends its end with its answer to the
    /// 10th request, attempt 10, 13.75 s of waits in, and the wait that
    /// follows reads the engine quiet 0.5 s later and ends there, so attempt
    /// 11 settles.
    ///
    /// The assertions read the gaps between attempt starts, so the time each
    /// request takes cannot move them: every wait before the end ran its
    /// scheduled length, and the last one ended between `settle_delay` and
    /// its own scheduled length.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_walk_waits_under_the_deadline_until_the_engine_reads_ready() {
        let directory = tempfile::tempdir().expect("workspace");
        let pool = analyzing_slot(directory.path(), 10);
        let slot = pool
            .engine_by_key(&LspProcessKey::named("rust"))
            .expect("slot");
        let stamps = Arc::new(std::sync::Mutex::new(Vec::new()));
        let started = Instant::now();
        let deadline = started + Duration::from_secs(30);
        let answer = slot
            .request_outgoing(
                open_lib,
                stamped_references(&stamps),
                finish_immediately,
                deadline,
            )
            .await
            .expect("the walk settles");
        let stamps = stamps.lock().expect("attempt stamps").clone();
        rift_tracing::info!(
            component = "engine",
            attempts = stamps.len(),
            elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
            answer = ?answer,
            "walk"
        );
        assert_eq!(answer, OutgoingAnswer::Ready(0));
        assert_eq!(
            stamps.len(),
            11,
            "the end arrives with attempt 10, and attempt 11 settles"
        );

        // The analyzing engine keeps this table's retry schedule and settle_delay.
        let configuration = table("sh");
        let retry = configuration.retry;
        let settle = Duration::from_millis(configuration.settle_delay.milliseconds());
        let scheduled = |attempt: usize, start: Instant| {
            let attempt = u64::try_from(attempt).expect("an attempt number");
            walk_wait(&retry, attempt, start, deadline).expect("a wait under the deadline")
        };
        let gaps: Vec<(Instant, Instant)> =
            stamps.windows(2).map(|pair| (pair[0], pair[1])).collect();
        let Some(((end_read, settled), earlier)) = gaps.split_last() else {
            panic!("the walk made more than one attempt: {stamps:?}");
        };
        for (index, (start, next)) in earlier.iter().enumerate() {
            let attempt = index + 1;
            let wait = scheduled(attempt, *start);
            assert!(
                *next - *start >= wait,
                "the wait after attempt {attempt} ran its {wait:?}: {:?}",
                *next - *start
            );
        }
        let last_wait = scheduled(earlier.len() + 1, *end_read);
        let gap = *settled - *end_read;
        assert!(
            gap >= settle && gap < last_wait,
            "the last wait ends one settle_delay after the end, before its {last_wait:?}: {gap:?}"
        );
        pool.shutdown().await;
    }

    /// A read whose engine stays unready fails at its deadline and keeps the session.
    ///
    /// The deadline bounds the waits between attempts and the retries they
    /// lead to: the second attempt starts under it and is held past it, and
    /// the walk abandons that attempt at the deadline and reports progress. The
    /// engine starts before the deadline is taken ([`start_engine`]).
    #[cfg(unix)]
    #[tokio::test]
    async fn a_spent_walk_wait_refuses_with_progress_and_keeps_the_session() {
        let directory = tempfile::tempdir().expect("workspace");
        let pool = analyzing_slot(directory.path(), 50);
        let key = LspProcessKey::named("rust");
        let slot = pool.engine_by_key(&key).expect("slot");
        start_engine(slot).await;
        let attempts = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let times = Arc::new(std::sync::Mutex::new(Vec::new()));
        let started = Instant::now();
        let deadline = started + Duration::from_secs(1);
        let held_until = deadline + Duration::from_secs(5);
        let mut references = counted_references(&attempts);
        let counted = Arc::clone(&attempts);
        let answer = slot
            .request_outgoing(
                open_lib,
                timed(&times, move |session: &mut EngineSession| {
                    let answer = references(session);
                    let later_attempt = counted.load(std::sync::atomic::Ordering::SeqCst) >= 2;
                    Box::pin(async move {
                        let answer = answer.await;
                        if later_attempt {
                            tokio::time::sleep_until(held_until).await;
                        }
                        answer
                    })
                }),
                finish_immediately,
                deadline,
            )
            .await
            .expect_err("the read stayed unready until its deadline");
        let returned = Instant::now();
        let times = times.lock().expect("attempt times").clone();
        rift_tracing::info!(
            component = "engine",
            completed = times.len(),
            elapsed_ms = (returned - started).as_secs_f64() * 1000.0,
            answer = ?answer,
            "spent walk"
        );
        assert_eq!(answer.slug(), errors::server::read_unavailable::SLUG);
        assert!(answer.to_string().contains("after 2 attempts"), "{answer}");
        assert!(
            answer
                .to_string()
                .contains("read readiness deadline elapsed")
        );
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "the answer counts every attempt the walk sent"
        );
        assert_eq!(times.len(), 1, "the held second attempt never completed");
        assert!(
            returned >= deadline && returned < held_until,
            "the walk returns at the deadline, not when the held attempt ends: returned {:?} \
             past the deadline",
            returned.saturating_duration_since(deadline)
        );
        assert_waits_under_the_deadline(&table("sh").retry, deadline, &times, returned);
        assert!(
            slot.state.lock().await.session.is_some(),
            "the session survives the spent wait"
        );
        assert_eq!(pool.state_for_key(&key), Some(LspState::Analyzing));
        pool.shutdown().await;
    }

    /// A running engine that answers each walk request with its next refusal code,
    /// or leaves the request unanswered when its script gives no code.
    async fn refusing_slot(
        directory: &Path,
        refusals: Vec<Option<i64>>,
    ) -> (EnginePool, LspProcessKey, tokio::task::JoinHandle<()>) {
        use rift_lsp::Framing;
        use serde_json::{Value, json};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (client, mut engine) = tokio::io::duplex(8192);
        let server = tokio::spawn(async move {
            let mut refusals = refusals.into_iter();
            let mut framing = Framing::new();
            let mut buffer = [0; 2048];
            loop {
                let size = engine.read(&mut buffer).await.expect("request bytes");
                assert_ne!(size, 0, "the engine exits on notification");
                for frame in framing.feed(&buffer[..size]).expect("request frames") {
                    let request: Value = serde_json::from_slice(&frame).expect("request JSON");
                    let id = &request["id"];
                    let mut response = match request["method"].as_str() {
                        Some("initialize") => json!({"result": {"capabilities": {
                            "referencesProvider": true, "callHierarchyProvider": true
                        }}}),
                        Some(
                            "textDocument/references"
                            | "textDocument/prepareCallHierarchy"
                            | "callHierarchy/outgoingCalls"
                            | "callHierarchy/incomingCalls",
                        ) => {
                            let Some(code) = refusals.next().expect("scripted walk request") else {
                                continue;
                            };
                            json!({"error": {"code": code, "message": "refused"}})
                        }
                        Some("shutdown") => json!({"result": null}),
                        Some("exit") => return,
                        _ if id.is_null() => continue,
                        _ => panic!("unexpected request {request}"),
                    };
                    response["jsonrpc"] = json!("2.0");
                    response["id"] = id.clone();
                    let bytes = serde_json::to_vec(&response).expect("response JSON");
                    engine
                        .write_all(&Framing::frame(&bytes))
                        .await
                        .expect("response bytes");
                }
            }
        });
        let key = LspProcessKey::named("rust");
        let configuration = table("refusing-test-engine");
        let pool = EnginePool::new(
            directory,
            BTreeMap::from([(key.clone(), configuration)]),
            BTreeMap::from([("rust".to_owned(), key.clone())]),
        );
        let slot = pool.engine_by_key(&key).expect("slot");
        let command = slot.configuration.command.as_ref().expect("test command");
        let session = EngineSession::start_over_transport(
            slot.launch(command),
            directory,
            client,
            tokio::io::empty(),
        )
        .await
        .expect("engine initializes");
        slot.state.lock().await.session = Some(session);
        (pool, key, server)
    }

    /// Every call and reference refusal carries the configured executable and language.
    #[tokio::test]
    async fn refused_requests_name_the_server_without_starting_a_process() {
        let directory = tempfile::tempdir().expect("workspace");
        let (pool, key, server) = refusing_slot(directory.path(), vec![Some(-32603); 4]).await;
        let slot = pool.engine_by_key(&key).expect("slot");
        let mut held = slot.state.lock().await;
        let session = held.session.as_mut().expect("scripted session");
        let path = ProjectPath::new("lib.rs").expect("document path");
        let position = lsp_types::Position::new(0, 3);
        let item: lsp_types::CallHierarchyItem = serde_json::from_value(serde_json::json!({
            "name": "beacon", "kind": 12, "uri": "file:///lib.rs",
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 14}},
            "selectionRange": {"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 9}}
        })).expect("call hierarchy item");
        let answers = [
            session
                .prepare_call_hierarchy(&path, position)
                .await
                .map(|_| ()),
            session.outgoing_calls(item.clone()).await.map(|_| ()),
            session.incoming_calls(item).await.map(|_| ()),
            session.references(&path, position).await.map(|_| ()),
        ];
        for (answer, method) in answers.into_iter().zip([
            "textDocument/prepareCallHierarchy",
            "callHierarchy/outgoingCalls",
            "callHierarchy/incomingCalls",
            "textDocument/references",
        ]) {
            let error = slot.request_failure(&language("rust", None), answer.expect_err("refused"));
            for text in [
                method,
                "code -32603: refused",
                "language rust",
                "command refusing-test-engine",
                "check the language server's log or settings",
                "remove the `lsp` entry of this language from the project's `rift.toml`",
            ] {
                assert!(error.to_string().contains(text), "missing {text}: {error}");
            }
        }
        assert!(!session.is_ended(), "a refusal leaves the session serving");
        drop(held);
        pool.shutdown().await;
        server.await.expect("scripted server exits");
    }

    #[test]
    fn a_refusal_names_the_dialect_and_no_argument_or_environment() {
        let directory = tempfile::tempdir().expect("workspace");
        let key = LspProcessKey::named("shared");
        let configuration = serde_json::from_value(serde_json::json!({
            "command": ["bin/language-server", "argument-secret"],
            "environment": {"REFUSAL_TEST": "environment-secret"}
        }))
        .expect("configuration");
        let pool = EnginePool::new(
            directory.path(),
            BTreeMap::from([(key.clone(), configuration)]),
            BTreeMap::new(),
        );
        let slot = pool.engine_by_key(&key).expect("slot");
        let refusal = errors::lsp::engine_refused_terminal()
            .method("textDocument/references")
            .code(-32603)
            .message("refused")
            .error();
        let error = slot.request_failure(&language("typescript", Some("tsx")), refusal);
        let text = error.to_string();
        assert!(text.contains("command bin/language-server"), "{text}");
        assert!(text.contains("language typescript:tsx"), "{text}");
        assert!(
            !text.contains("argument-secret") && !text.contains("environment-secret"),
            "{text}"
        );
        let ended =
            slot.request_failure(&language("rust", None), errors::lsp::engine_ended().error());
        assert_eq!(
            ended.to_string(),
            errors::lsp::engine_ended().error().to_string()
        );
    }

    /// One call hierarchy prepare at `lib.rs`'s `beacon`, counted: the item
    /// count, `None` for an empty prepare.
    fn counted_prepare(
        attempts: &Arc<std::sync::atomic::AtomicU64>,
    ) -> impl for<'session> FnMut(
        &'session mut EngineSession,
    ) -> SessionFuture<'session, Result<Option<usize>, RiftError>> {
        let attempts = Arc::clone(attempts);
        move |session: &mut EngineSession| {
            attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move {
                let path = rift_core::ProjectPath::new("lib.rs").expect("path");
                let position = lsp_types::Position {
                    line: 0,
                    character: 3,
                };
                let items = session.prepare_call_hierarchy(&path, position).await?;
                Ok((!items.is_empty()).then_some(items.len()))
            })
        }
    }

    /// A retryable refusal spends the read deadline and reports progress while
    /// preserving the session for outgoing and incoming walks.
    #[tokio::test(start_paused = true)]
    async fn a_retryable_refusal_at_a_spent_walk_wait_reports_progress() {
        const CONTENT_MODIFIED: i64 = -32_801;
        let directory = tempfile::tempdir().expect("workspace");
        let mut refusals = vec![Some(CONTENT_MODIFIED); 5];
        refusals.push(None);
        refusals.extend(refusals.clone());
        let (pool, key, server) = refusing_slot(directory.path(), refusals).await;
        let slot = pool.engine_by_key(&key).expect("slot");
        let attempts = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let outgoing_deadline = Instant::now() + Duration::from_secs(1);
        let answer = slot
            .request_outgoing(
                open_lib,
                counted_prepare(&attempts),
                finish_immediately,
                outgoing_deadline,
            )
            .await
            .expect_err("the retryable refusal spent the read deadline");
        let outgoing_attempts = attempts.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(answer.slug(), errors::server::read_unavailable::SLUG);
        assert!(
            answer
                .to_string()
                .contains(&format!("after {outgoing_attempts} attempts"))
        );
        assert_eq!(Instant::now(), outgoing_deadline);
        assert!(
            slot.state.lock().await.session.is_some(),
            "the session survives the spent wait"
        );

        let deadline = Instant::now() + Duration::from_secs(1);
        let incoming = slot
            .request_settled(
                open_lib,
                counted_references(&attempts),
                finish_immediately,
                |_count| (true, false),
                deadline,
            )
            .await
            .expect_err("the incoming walk reports the spent wait");
        assert_eq!(incoming.slug(), errors::server::read_unavailable::SLUG);
        assert_eq!(Instant::now(), deadline, "the last reply was withheld");
        let incoming_attempts =
            attempts.load(std::sync::atomic::Ordering::SeqCst) - outgoing_attempts;
        assert!(incoming_attempts > 0);
        assert!(
            incoming
                .to_string()
                .contains(&format!("after {incoming_attempts} attempts"))
        );
        assert!(slot.state.lock().await.session.is_some());
        pool.shutdown().await;
        server.await.expect("engine exits");
    }

    #[tokio::test(start_paused = true)]
    async fn a_terminal_refusal_stays_terminal_at_a_spent_walk_wait() {
        const INVALID_REQUEST: i64 = -32_600;
        const METHOD_NOT_FOUND: i64 = -32_601;
        for last in [Some(METHOD_NOT_FOUND), None] {
            let directory = tempfile::tempdir().expect("workspace");
            let mut refusals = vec![Some(INVALID_REQUEST), Some(INVALID_REQUEST)];
            refusals.extend(std::iter::repeat_n(last, 8));
            let (pool, key, server) = refusing_slot(directory.path(), refusals).await;
            let slot = pool.engine_by_key(&key).expect("slot");
            let attempts = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let times = Arc::new(std::sync::Mutex::new(Vec::new()));
            let deadline = Instant::now() + Duration::from_secs(1);
            let answer = slot
                .request_outgoing(
                    open_lib,
                    timed(&times, counted_prepare(&attempts)),
                    finish_immediately,
                    deadline,
                )
                .await;
            let times = times.lock().expect("attempt times").clone();
            assert_eq!(
                attempts.load(std::sync::atomic::Ordering::SeqCst),
                u64::try_from(times.len()).expect("attempt count")
            );
            let [first, second, third, ..] = times.as_slice() else {
                panic!("all three session requests returned: {times:?}");
            };
            assert!(first.1 < deadline && second.1 < deadline);
            if last.is_none() {
                assert_eq!(
                    third.1, deadline,
                    "the session's deadline ended the request"
                );
                assert_eq!(Instant::now(), deadline, "the last reply was withheld");
            } else {
                assert!(
                    Instant::now() <= deadline,
                    "the refusal returns by the deadline"
                );
            }
            let refused = answer.expect_err("an answered terminal refusal stays an error");
            assert_eq!(refused.slug(), errors::lsp::engine_refused_terminal::SLUG);
            let code = last.unwrap_or(INVALID_REQUEST).to_string();
            assert!(
                refused
                    .context()
                    .any(|(key, value)| key == "code" && value == code)
            );
            assert!(slot.state.lock().await.session.is_some());
            pool.shutdown().await;
            server.await.expect("engine exits");
        }
    }

    /// A fake engine that announces one begin and end once initialized, then
    /// no progress again, appends every `workspace/didChangeWatchedFiles` body
    /// to `notified.log` and one line per start to `starts.log`, and answers
    /// every request with no location. With
    /// `watching`, it registers one `**/*.rs` file watcher, as rust-analyzer
    /// does; without, it registers none, as typescript-language-server does.
    #[cfg(unix)]
    fn fed_slot(directory: &Path, watching: bool) -> EnginePool {
        const SCRIPT: &str = r#"printf 'start\n' >> "$2"
frame() { printf 'Content-Length: %d\r\n\r\n%s' "${#1}" "$1"; }
while IFS= read -r header; do
  IFS= read -r blank
  length=${header%?}; length=${length##*[!0-9]}
  body=$(dd bs=1 count="$length" 2>/dev/null)
  case "$body" in *'"id":'*) id=${body#*\"id\":}; id=${id%%[!0-9]*} ;; *) id= ;; esac
  case "$body" in
    *'"method":"initialize"'*)
      frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"capabilities\":{\"referencesProvider\":true}}}" ;;
    *'"method":"initialized"'*)
      REGISTER
      frame '{"jsonrpc":"2.0","method":"$/progress","params":{"token":"fake/analysis","value":{"kind":"begin","title":"analysis"}}}'
      frame '{"jsonrpc":"2.0","method":"$/progress","params":{"token":"fake/analysis","value":{"kind":"end"}}}' ;;
    *'"method":"workspace/didChangeWatchedFiles"'*)
      printf '%s\n' "$body" >> "$1" ;;
    *'"method":"exit"'*)
      exit 0 ;;
    *'"id":'[0-9]*)
      frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":[]}" ;;
  esac
done
"#;
        const REGISTER: &str = r#"frame '{"jsonrpc":"2.0","id":"watch","method":"client/registerCapability","params":{"registrations":[{"id":"watch-rust","method":"workspace/didChangeWatchedFiles","registerOptions":{"watchers":[{"globPattern":"**/*.rs"}]}}]}}'"#;
        let script = directory.join("engine.sh");
        std::fs::write(
            &script,
            SCRIPT.replace("REGISTER", if watching { REGISTER } else { ":" }),
        )
        .expect("engine script");
        let mut configuration = table("sh");
        configuration.command = Some(CommandInput::ProgramAndArguments(vec![
            "sh".to_owned(),
            script.display().to_string(),
            directory.join("notified.log").display().to_string(),
            directory.join("starts.log").display().to_string(),
        ]));
        configuration.initialization_options = None;
        let key = LspProcessKey::named("rust");
        EnginePool::new(
            directory,
            BTreeMap::from([(key.clone(), configuration)]),
            BTreeMap::from([("rust".to_owned(), key)]),
        )
    }

    /// One incoming read against `slot` under the default retry table: the
    /// answer's unconfirmed record, the attempts it took, and its time.
    #[cfg(unix)]
    async fn fed_read(slot: &EngineSlot) -> (bool, u64, Duration) {
        let attempts = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let started = Instant::now();
        let (_answer, unconfirmed) = slot
            .request_settled(
                open_lib,
                counted_references(&attempts),
                finish_immediately,
                |_count| (true, false),
                started + Duration::from_secs(30),
            )
            .await
            .expect("the read answers");
        (
            unconfirmed,
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            started.elapsed(),
        )
    }

    /// One modified file no read opens, as a publication hands it on.
    fn edited_other() -> PathChanges {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(module_path!(), "::edited_other").to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );
        let fixture_file_key_2 = rift_core::FileKey::released(
            concat!(module_path!(), "::edited_other").to_owned(),
            "2".to_owned(),
            "source".to_owned(),
        );

        PathChanges::resolve(
            [(
                ProjectPath::new("other.rs").expect("path"),
                Some(rift_index::FileRecord::Identity(
                    fixture_file_key_1.clone().file_state(false),
                )),
            )],
            |_path| {
                Some(rift_index::FileRecord::Identity(
                    fixture_file_key_2.clone().file_state(false),
                ))
            },
        )
    }

    /// After a feed resets readiness, an engine that announces no progress
    /// reads unconfirmed, and the incoming read takes its repeated full report
    /// once the session is quiet past the 500 ms `settle_delay`, with the
    /// unconfirmed record, instead of spending the 9.75 s retry table.
    ///
    /// The attempt count carries the bound, not the clock: the first attempt
    /// has no report to repeat, and the wait after the second runs the table's
    /// 500 ms, one whole `settle_delay`, unless the session reads quiet sooner,
    /// so the third attempt's answer is read quiet and settles however long
    /// each request takes.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_incoming_read_after_a_feed_settles_once_quiet_past_the_settle_delay() {
        let directory = tempfile::tempdir().expect("workspace");
        let pool = fed_slot(directory.path(), true);
        let slot = pool
            .engine_by_key(&LspProcessKey::named("rust"))
            .expect("slot");
        let (unconfirmed, attempts, elapsed) = fed_read(slot).await;
        rift_tracing::info!(
            component = "engine",
            attempts,
            elapsed_ms = elapsed.as_secs_f64() * 1000.0,
            unconfirmed,
            "before the feed"
        );
        assert!(!unconfirmed, "the engine read ready before the feed");

        pool.owe_changed_paths(&edited_other());
        let (unconfirmed, attempts, elapsed) = fed_read(slot).await;
        rift_tracing::info!(
            component = "engine",
            attempts,
            elapsed_ms = elapsed.as_secs_f64() * 1000.0,
            unconfirmed,
            "after the feed"
        );
        let notified = std::fs::read_to_string(directory.path().join("notified.log"))
            .expect("the engine was told");
        assert!(notified.contains("other.rs"), "{notified}");
        assert!(unconfirmed, "the read records the engine unconfirmed");
        assert!(
            elapsed >= Duration::from_millis(500),
            "the read settles once quiet past the `settle_delay` after the feed: {elapsed:?}"
        );
        assert!(
            (2..=3).contains(&attempts),
            "the read takes its repeated report on its second or third attempt: {attempts}"
        );
        pool.shutdown().await;
    }

    /// An engine that registered no watcher is told nothing of a feed, so its
    /// readiness stands: the next incoming read settles ready on its first attempt,
    /// with no unconfirmed record.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_engine_with_no_watcher_keeps_its_readiness_after_a_feed() {
        let directory = tempfile::tempdir().expect("workspace");
        let pool = fed_slot(directory.path(), false);
        let slot = pool
            .engine_by_key(&LspProcessKey::named("rust"))
            .expect("slot");
        let (unconfirmed, _attempts, _elapsed) = fed_read(slot).await;
        assert!(!unconfirmed, "the engine read ready before the feed");

        pool.owe_changed_paths(&edited_other());
        let (unconfirmed, attempts, elapsed) = fed_read(slot).await;
        rift_tracing::info!(
            component = "engine",
            attempts,
            elapsed_ms = elapsed.as_secs_f64() * 1000.0,
            unconfirmed,
            "unwatched after the feed"
        );
        assert!(
            !directory.path().join("notified.log").exists(),
            "no registered watcher matched, so nothing was sent"
        );
        assert!(!unconfirmed);
        assert_eq!(attempts, 1, "the engine still reads ready");
        pool.shutdown().await;
    }

    /// An incoming report that never settles - a ready engine answering no reference
    /// beyond the seed's own - keeps the walk waiting until its deadline, and the spent
    /// wait reports readiness progress with the session kept, as a wait spent on
    /// an engine still analyzing does. The engine starts before the deadline is taken
    /// ([`start_engine`]).
    #[cfg(unix)]
    #[tokio::test]
    async fn an_incoming_report_that_never_settles_ends_at_the_spent_wait_with_the_session_kept() {
        let directory = tempfile::tempdir().expect("workspace");
        let pool = fed_slot(directory.path(), false);
        let key = LspProcessKey::named("rust");
        let slot = pool.engine_by_key(&key).expect("slot");
        start_engine(slot).await;
        let attempts = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let times = Arc::new(std::sync::Mutex::new(Vec::new()));
        let deadline = Instant::now() + Duration::from_secs(1);
        let spent = slot
            .request_settled(
                open_lib,
                timed(&times, counted_references(&attempts)),
                finish_immediately,
                |_count| (true, true),
                deadline,
            )
            .await
            .expect_err("an empty report from a ready engine never settles inside a second");
        let returned = Instant::now();
        let times = times.lock().expect("attempt times").clone();
        let made = attempts.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(spent.slug(), errors::server::read_unavailable::SLUG);
        assert!(made >= 2);
        assert!(
            spent
                .to_string()
                .contains(&format!("after {made} attempts")),
            "{spent}"
        );
        assert_waits_under_the_deadline(&table("sh").retry, deadline, &times, returned);
        assert!(
            slot.state.lock().await.session.is_some(),
            "the session survives the spent wait"
        );
        assert_ne!(pool.state_for_key(&key), Some(LspState::Failed));
        pool.shutdown().await;
    }

    /// More changed paths than `OWED_CHANGES_MAX`, recorded while a request
    /// waits between two attempts, tell the live session nothing: the slot
    /// replaces it at the next attempt, which claims one restart, and `begin`
    /// opens the document again on the replacement.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_slot_past_the_owed_changes_bound_replaces_its_live_session() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::a_slot_past_the_owed_changes_bound_replaces_its_live_session"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let directory = tempfile::tempdir().expect("workspace");
        let pool = fed_slot(directory.path(), true);
        let slot = pool
            .engine_by_key(&LspProcessKey::named("rust"))
            .expect("slot");
        fed_read(slot).await;

        let begins = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let counted_begins = Arc::clone(&begins);
        let asked = Arc::new(tokio::sync::Notify::new());
        let first_ask = Arc::clone(&asked);
        let attempts = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let mut references = counted_references(&attempts);
        let held = rift_index::FileRecord::Identity(fixture_file_key_1.clone().file_state(false));
        let beyond_the_bound = PathChanges::resolve(
            (0..=OWED_CHANGES_MAX).map(|index| {
                let path = ProjectPath::new(format!("f{index}.rs")).expect("path");
                (path, Some(held.clone()))
            }),
            |_path| None,
        );
        let request = slot.request_settled(
            move |session: &mut EngineSession| {
                counted_begins.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                open_lib(session)
            },
            move |session: &mut EngineSession| {
                first_ask.notify_one();
                references(session)
            },
            finish_immediately,
            |_count| (false, false),
            Instant::now() + Duration::from_secs(2),
        );
        let owe = async {
            asked.notified().await;
            pool.owe_changed_paths(&beyond_the_bound);
        };
        let (spent, ()) = tokio::join!(request, owe);
        let spent = spent.expect_err("a partial report never settles");
        assert_eq!(spent.slug(), errors::server::read_unavailable::SLUG);
        assert!(spent.to_string().contains("attempts"), "{spent}");
        assert!(
            !directory.path().join("notified.log").exists(),
            "past the bound the live session is told nothing"
        );
        let starts = std::fs::read_to_string(directory.path().join("starts.log"))
            .expect("the engine records its starts");
        assert_eq!(starts.lines().count(), 2, "the slot replaced its session");
        assert_eq!(
            begins.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "the replacement opened the document again"
        );
        pool.shutdown().await;
    }

    /// One embedded walk from `root` in `directory`'s `graph.py`, opened as
    /// it stands on disk: the answer, the attempts it took, and its time.
    async fn walk_from_root(slot: &EngineSlot, directory: &Path) -> (OutgoingAnswer<usize>, u64) {
        let source = std::fs::read_to_string(directory.join("graph.py")).expect("source reads");
        let attempts = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let counted = Arc::clone(&attempts);
        let started = Instant::now();
        let answer = slot
            .request_outgoing(
                move |session: &mut EngineSession| {
                    let source = source.clone();
                    Box::pin(async move {
                        let path = rift_core::ProjectPath::new("graph.py").expect("path");
                        session.open(&path, "python", source).await
                    })
                },
                move |session: &mut EngineSession| {
                    counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Box::pin(async move {
                        let path = rift_core::ProjectPath::new("graph.py").expect("path");
                        let position = lsp_types::Position {
                            line: 3,
                            character: 4,
                        };
                        let items = session.prepare_call_hierarchy(&path, position).await?;
                        let Some(item) = items.into_iter().next() else {
                            return Ok(None);
                        };
                        Ok(Some(session.outgoing_calls(item).await?.len()))
                    })
                },
                finish_immediately,
                started + Duration::from_secs(30),
            )
            .await
            .expect("the walk settles");
        (answer, attempts.load(std::sync::atomic::Ordering::SeqCst))
    }

    /// A pool serving the embedded engine for Python over `directory`, and
    /// the key of its one slot.
    fn embedded_pool(directory: &Path) -> (EnginePool, LspProcessKey) {
        let mut configuration = table("ty");
        configuration.command = None;
        configuration.embedded = Some(EmbeddedEngine::Ty);
        configuration.initialization_options = None;
        let key = LspProcessKey::named("python");
        let pool = EnginePool::new(
            directory,
            BTreeMap::from([(key.clone(), configuration)]),
            BTreeMap::from([("python".to_owned(), key.clone())]),
        );
        (pool, key)
    }

    /// The embedded engine declares itself ready at its start, so its
    /// first walk answers `Ready` on the first attempt instead of reading
    /// unconfirmed until the 500 ms `settle_delay` passes. `Ready` is the
    /// settlement of an engine reading ready alone, and one attempt means no
    /// wait ran before it.
    #[tokio::test]
    async fn the_embedded_engine_walks_ready_on_its_first_attempt() {
        let directory = tempfile::tempdir().expect("workspace");
        let source = "def leaf() -> int:\n    return 1\n\ndef root() -> int:\n    return leaf()\n";
        std::fs::write(directory.path().join("graph.py"), source).expect("source");
        let (pool, key) = embedded_pool(directory.path());
        let slot = pool.engine_by_key(&key).expect("slot");
        let (answer, attempts) = walk_from_root(slot, directory.path()).await;
        assert_eq!(answer, OutgoingAnswer::Ready(1), "root calls leaf");
        assert_eq!(attempts, 1);
        assert_eq!(pool.state_for_key(&key), Some(LspState::Ready));
        pool.shutdown().await;
    }

    /// The embedded engine's ready declaration survives a file change,
    /// since it answers from its database at request time. A walk right after
    /// an edit answers `Ready` with the edit's callees on its first attempt,
    /// not `Unconfirmed` after the 500 ms `settle_delay`.
    #[tokio::test]
    async fn the_embedded_engine_walks_ready_on_its_first_attempt_after_a_change() {
        let directory = tempfile::tempdir().expect("workspace");
        let graph = directory.path().join("graph.py");
        std::fs::write(
            &graph,
            "def leaf() -> int:\n    return 1\n\ndef root() -> int:\n    return leaf()\n",
        )
        .expect("source");
        let (pool, key) = embedded_pool(directory.path());
        let slot = pool.engine_by_key(&key).expect("slot");
        let (before, _) = walk_from_root(slot, directory.path()).await;
        assert_eq!(before, OutgoingAnswer::Ready(1), "root calls leaf");

        std::fs::write(
            &graph,
            "def leaf() -> int:\n    return 1\n\ndef root() -> int:\n    return leaf() + twig()\n\ndef twig() -> int:\n    return 2\n",
        )
        .expect("edit");
        let readiness = slot
            .request(
                |session: &mut EngineSession| {
                    Box::pin(async move {
                        let path = rift_core::ProjectPath::new("graph.py").expect("path");
                        session
                            .notify_changed_paths(&[(path, lsp_types::FileChangeType::CHANGED)])
                            .await?;
                        Ok((session.readiness(), session.walk_readiness()))
                    })
                },
                read_deadline(),
            )
            .await
            .expect("the change reaches the session");
        assert_eq!(
            readiness,
            (EngineReadiness::Ready, EngineReadiness::Ready),
            "the declaration survives the change"
        );

        let (after, attempts) = walk_from_root(slot, directory.path()).await;
        assert_eq!(after, OutgoingAnswer::Ready(2), "root calls leaf and twig");
        assert_eq!(attempts, 1);
        assert_eq!(pool.state_for_key(&key), Some(LspState::Ready));
        pool.shutdown().await;
    }

    /// The index's three classifications reach the engine as created, changed and
    /// deleted; a later change to one path replaces the earlier one; past
    /// `OWED_CHANGES_MAX` paths the slot stops recording and marks the bound spent.
    #[test]
    fn owed_changes_classify_merge_and_mark_the_bound_spent() {
        let path = |name: &str| ProjectPath::new(name).expect("path");
        let record = |generation: u64| {
            rift_index::FileRecord::Identity(
                rift_core::FileKey::released(
                    "engine-fixture".into(),
                    generation.to_string(),
                    "source".into(),
                )
                .file_state(false),
            )
        };
        let held = record(1);
        let first = PathChanges::resolve(
            [
                (path("added.rs"), Some(record(2))),
                (path("changed.rs"), Some(record(3))),
                (path("removed.rs"), None),
            ],
            |observed| (observed.as_str() != "added.rs").then(|| held.clone()),
        );
        let mut owed = OwedChanges::default();
        owed.record(&first);
        let recorded = |owed: &OwedChanges| {
            owed.paths
                .iter()
                .map(|(path, change)| (path.as_str().to_owned(), *change))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            recorded(&owed),
            [
                ("added.rs".to_owned(), FileChangeType::CREATED),
                ("changed.rs".to_owned(), FileChangeType::CHANGED),
                ("removed.rs".to_owned(), FileChangeType::DELETED),
            ]
        );
        owed.record(&PathChanges::resolve([(path("added.rs"), None)], |_| {
            Some(held.clone())
        }));
        assert_eq!(
            owed.paths.get(&path("added.rs")),
            Some(&FileChangeType::DELETED),
            "the later change replaces the earlier one"
        );

        let many = PathChanges::resolve(
            (0..=OWED_CHANGES_MAX).map(|index| (path(&format!("f{index}.rs")), Some(held.clone()))),
            |_| None,
        );
        let mut owed = OwedChanges::default();
        owed.record(&many);
        assert!(
            owed.overflowed && owed.paths.is_empty(),
            "{:?}",
            owed.paths.len()
        );
        owed.record(&first);
        assert!(
            owed.overflowed && owed.paths.is_empty(),
            "a spent bound records nothing more"
        );
    }

    #[test]
    fn diagnostic_settlement_covers_progress_and_stable_full_reports() {
        use EngineReadiness::{Analyzing, Ready, Unconfirmed};
        // (name, readiness, full, empty, repeated, final attempt, quiet, expected)
        let rows = [
            (
                "stale nonempty",
                Unconfirmed,
                true,
                false,
                false,
                false,
                false,
                Settlement::Retry,
            ),
            (
                "stale empty",
                Unconfirmed,
                true,
                true,
                false,
                true,
                false,
                Settlement::Retry,
            ),
            (
                "progress start",
                Analyzing,
                true,
                false,
                true,
                true,
                true,
                Settlement::Retry,
            ),
            (
                "progress end",
                Ready,
                true,
                false,
                false,
                false,
                false,
                Settlement::Ready,
            ),
            (
                "progress end empty",
                Ready,
                true,
                true,
                false,
                false,
                true,
                Settlement::Retry,
            ),
            (
                "oscillating",
                Unconfirmed,
                true,
                false,
                false,
                true,
                false,
                Settlement::Retry,
            ),
            (
                "stable before bound",
                Unconfirmed,
                true,
                false,
                true,
                false,
                false,
                Settlement::Retry,
            ),
            (
                "stable at bound",
                Unconfirmed,
                true,
                false,
                true,
                true,
                false,
                Settlement::Ready,
            ),
            (
                "partial",
                Unconfirmed,
                false,
                false,
                true,
                true,
                true,
                Settlement::Retry,
            ),
        ];
        assert_settlements(&rows);
    }

    /// An unconfirmed engine's repeated full report settles once quiet past
    /// `settle_delay`, empty or not, and a ready engine's rules are unchanged.
    #[test]
    fn diagnostic_settlement_takes_a_quiet_unconfirmed_repeated_report() {
        use EngineReadiness::{Ready, Unconfirmed};
        let rows = [
            (
                "quiet once",
                Unconfirmed,
                true,
                false,
                false,
                false,
                true,
                Settlement::Retry,
            ),
            (
                "quiet repeated",
                Unconfirmed,
                true,
                false,
                true,
                false,
                true,
                Settlement::Unconfirmed,
            ),
            (
                "quiet repeated empty",
                Unconfirmed,
                true,
                true,
                true,
                false,
                true,
                Settlement::Unconfirmed,
            ),
            (
                "quiet repeated at bound",
                Unconfirmed,
                true,
                false,
                true,
                true,
                true,
                Settlement::Unconfirmed,
            ),
            (
                "quiet partial",
                Unconfirmed,
                false,
                false,
                true,
                false,
                true,
                Settlement::Retry,
            ),
            (
                "ready quiet repeated empty",
                Ready,
                true,
                true,
                true,
                false,
                true,
                Settlement::Retry,
            ),
        ];
        assert_settlements(&rows);
    }

    /// One settlement row: name, readiness, full, empty, repeated, final attempt,
    /// quiet, and the expected verdict.
    type SettlementRow = (
        &'static str,
        EngineReadiness,
        bool,
        bool,
        bool,
        bool,
        bool,
        Settlement,
    );

    fn assert_settlements(rows: &[SettlementRow]) {
        for &(name, readiness, full, empty, repeated, final_attempt, quiet, expected) in rows {
            assert_eq!(
                diagnostic_settlement(
                    readiness,
                    DiagnosticEvidence {
                        shape: ReportShape::from_report(full, empty),
                        repeated,
                        final_attempt,
                        quiet,
                    },
                ),
                expected,
                "{name}"
            );
        }
    }

    #[test]
    fn launch_carries_the_accepted_table_verbatim() {
        let mut configuration = table("uvx");
        configuration.command = Some(CommandInput::ProgramAndArguments(vec![
            "uvx".to_owned(),
            "ty".to_owned(),
            "server".to_owned(),
        ]));
        let built = pool(vec![("ty", configuration, &["python"])]);
        let slot = built
            .engine_for(&language("python", None))
            .expect("python is served");
        let launch = slot.launch(
            slot.configuration()
                .command
                .as_ref()
                .expect("the fixture names a command"),
        );
        assert_eq!(launch.program, "uvx");
        assert_eq!(launch.arguments, ["ty", "server"]);
        assert_eq!(launch.startup_timeout, Duration::from_secs(10));
        assert_eq!(launch.request_timeout, Duration::from_secs(20));
        assert_eq!(launch.stderr_capture_bytes, 2_048);
        assert_eq!(
            launch.initialization_options,
            Some(serde_json::json!({ "engine": "fake" }))
        );
    }
}
