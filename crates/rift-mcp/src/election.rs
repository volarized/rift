//! Election and lock-file plumbing for one rift server.
//!
//! One server serves every worktree of a Git repository, and its election lives under
//! `<common git directory>/.rift`. A folder outside Git has its own server, whose election
//! lives under `<root>/.rift`. [`crate::repository::serving_state_directory`] selects the
//! folder. Inside a repository, the server also holds each served worktree's own
//! `server.lock`, the lease on that worktree's databases.
//!
//! Two files under the state directory carry the election. `server.lock` is a
//! zero-byte file the serving process holds an exclusive advisory lock on
//! for its whole life; `server.json` is the published [`ServerLock`]
//! document, always written through a temp file and an atomic rename so a
//! reader never observes a partial document. The election lock lives on a
//! file nobody reads because a Windows `LockFileEx` over the data file
//! would block other processes' reads of its content.

use std::fs::{OpenOptions, TryLockError};
use std::io::{self, Write as _};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rift_core::constants::RIFT_STATE_DIRECTORY;
use rift_error::{ErrorContext, RiftError, causes, errors};
use rift_index::WorkspaceIndexLimits;
use rift_protocol::lock::{
    SERVER_LOCK_FILE_NAME, ServerLock, ServerLockViolation, ServerRegistration,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

#[cfg(test)]
use crate::http::serve_http;
use crate::http::{DeferredDatabaseShutdown, HttpServer, TokenCheck, serve_repository_http};
use crate::identity::BuildCheckout;
use crate::metrics::SCOPE;
use crate::repository::{RepositoryServing, serving_state_directory};
use crate::storage::owner::workspace_location;
use crate::storage::{WorkspaceIdentity, WorkspaceStorage};

/// The zero-byte election file's name under the `.rift` state directory.
///
/// The claim that makes the file sets its modification time, and nothing writes to it later.
pub const SERVER_ELECTION_FILE_NAME: &str = "server.lock";
/// The election record's name under the `.rift` state directory: the holder's process id,
/// written when the election is claimed, so a stop reaches a server that has published no
/// document yet.
const ELECTION_RECORD_FILE_NAME: &str = "server.pid";
/// The stop mark's name under the `.rift` state directory: locked while a stop runs, and
/// written by a stop that finished. It then stands until the next asked start.
const STOP_MARK_FILE_NAME: &str = "server.stop";
/// Most bytes read from one election record: a decimal process id.
const ELECTION_RECORD_BYTES_MAX: u64 = 32;
/// Most bytes read from one lock or registration document. Both carry only server fields
/// and paths. Leave room for the longest absolute paths on supported platforms.
const SERVER_DOCUMENT_BYTES_MAX: u64 = 1_048_576;

/// The lock the claim and each probe of `server.lock` are recorded under, through
/// [`rift_tracing::lock`]: the claim in exclusive mode, held lifelong for the guard's life,
/// and a probe in shared mode, held from its shared lock to that lock's release.
const SERVER_ELECTION_LOCK: &str = "server.election";

/// `lock.wait.duration`, declared as `rift-tracing` declares it: same name, unit, kind,
/// label keys, and boundaries, so the OpenTelemetry SDK serves both declarations from one
/// aggregation. A probe that finds the election held records here directly:
/// `Lock::try_acquire` closes a `lock.wait` record for every refusal, and the lock
/// builder has no option that records a refusal in the metric alone, so a poll of
/// probes would write one record per round.
static PROBE_WAIT_DURATION: rift_tracing::Histogram<3> = rift_tracing::Histogram::declare(
    SCOPE,
    "lock.wait.duration",
    &["lock.name", "lock.mode", "error.type"],
);
/// The `lock.mode` of a probe's attempt.
const PROBE_LOCK_MODE: &str = "shared";
/// The `error.type` of a probe that found no free election.
const PROBE_REFUSED: &str = "refused";

/// The pauses of a claim whose lock file only probes hold, about one second in all. A probe
/// holds its shared lock for a moment only.
const PROBE_PAUSES_MAX: usize = 100;
const PROBE_PAUSE: Duration = Duration::from_millis(10);

/// Longest wait for a server that failed to publish to shut down again.
const UNPUBLISHED_SHUTDOWN_DEADLINE: Duration = Duration::from_secs(10);

/// Bound on one probe's connect to the recorded port.
///
/// The port is a loopback one, where a connect is accepted or refused at
/// once; the bound only keeps a probe from hanging on a filtered socket.
const PRESENCE_CONNECT_TIMEOUT: Duration = Duration::from_millis(500);

fn election_document_invalid(violation: &ServerLockViolation) -> RiftError {
    let mut builder = errors::mcp::election_document_invalid();
    for (key, value) in violation.evidence() {
        builder = builder.with(ErrorContext::new(key, value));
    }
    builder.error()
}

/// Claims the workspace election for this process: the serving election of a
/// folder outside Git, and inside a repository the lease on one worktree's databases.
///
/// Creates the `.rift` state directory when absent, opens or creates the
/// election file, and takes its exclusive advisory lock without blocking.
/// The lock is held for the guard's lifetime and releases with the file
/// handle, so a crashed holder never leaves a held election behind.
///
/// The attempt is recorded as the lock `server.election`: a wait that ends
/// `acquired` and a lifelong hold, or a wait that ends `refused` beside a
/// `workspace election refused` record naming the holder's `pid` when its
/// `server.json` names one.
///
/// # Errors
///
/// Returns a registered error when another process holds the election or
/// the state directory or election file cannot be prepared.
pub fn claim(root: &Path) -> Result<ElectionGuard, RiftError> {
    claim_location(claim_identity(root)?, std::fs::File::try_lock)
}

fn claim_identity(root: &Path) -> Result<Arc<WorkspaceIdentity>, RiftError> {
    // A standalone folder server may start in a new directory.
    if !root.exists() {
        std::fs::create_dir_all(root).map_err(|source| {
            errors::mcp::election_storage_failed()
                .operation("create state directory")
                .path(root)
                .source(source)
                .error()
        })?;
    }
    WorkspaceIdentity::open(root).map(Arc::new)
}

/// Claims a folder for a foreground server, waiting only for shared probes.
///
/// # Errors
/// Returns the errors of [`claim`] if the election stays busy or the wait is cancelled.
pub async fn claim_foreground(
    root: &Path,
    shutdown: &CancellationToken,
) -> Result<ElectionGuard, RiftError> {
    let identity = claim_identity(root)?;
    claim_for_start(&identity.state, shutdown, Some(&identity)).await
}

/// Claims the election as [`claim`] does, and waits for probes that hold its file, as
/// [`lock_past_probes`] does. It blocks the calling thread, so it runs on a blocking one.
///
/// # Errors
///
/// Returns the same failures as [`claim`].
pub(crate) fn claim_past_probes(root: &Path) -> Result<ElectionGuard, RiftError> {
    claim_location(Arc::new(WorkspaceIdentity::open(root)?), lock_past_probes)
}

/// Claims the independent election for a validated local owner and root.
///
/// # Errors
/// Returns the existing election error for an invalid root or owner, or a held election.
pub fn claim_with_owner(
    root: &Path,
    owner: &rift_protocol::identity::SymbolNamespace,
) -> Result<ElectionGuard, RiftError> {
    let canonical = crate::storage::owner::validated_root(root, owner)?;
    let mut guard = claim_location(
        Arc::new(workspace_location(&canonical, owner)?),
        std::fs::File::try_lock,
    )?;
    guard.workspace = Some((canonical, owner.clone()));
    Ok(guard)
}

/// Claims an election whose files live in `state_directory`, in one attempt.
#[cfg(test)]
pub(crate) fn claim_state_directory(state_directory: &Path) -> Result<ElectionGuard, RiftError> {
    claim_with_lock(state_directory, std::fs::File::try_lock)
}

/// Keep the checkout leased from the claim through the last database close.
pub(crate) fn claim_location(
    identity: Arc<WorkspaceIdentity>,
    lock: impl FnOnce(&std::fs::File) -> Result<(), TryLockError>,
) -> Result<ElectionGuard, RiftError> {
    let workspace = ClaimedWorkspace::lease(identity)?;
    let mut guard = claim_with_lock(&workspace.identity.state, lock)?;
    guard.claimed = Some(workspace);
    Ok(guard)
}

/// Claims the election in `state_directory`, taking the exclusive lock of its file with `lock`.
fn claim_with_lock(
    state_directory: &Path,
    lock: impl FnOnce(&std::fs::File) -> Result<(), TryLockError>,
) -> Result<ElectionGuard, RiftError> {
    let election_file = open_election_file(state_directory)?;
    let claimed = rift_tracing::lock(SERVER_ELECTION_LOCK)
        .lifelong()
        .try_acquire(|| lock(&election_file).map(|()| election_file));
    finish_claim(state_directory, claimed)
}

fn open_election_file(state_directory: &Path) -> Result<std::fs::File, RiftError> {
    std::fs::create_dir_all(state_directory).map_err(|source| {
        errors::mcp::election_storage_failed()
            .operation("create state directory")
            .path(state_directory)
            .source(source)
            .error()
    })?;
    let election_path = state_directory.join(SERVER_ELECTION_FILE_NAME);
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&election_path)
        .map_err(|source| {
            errors::mcp::election_storage_failed()
                .operation("open election file")
                .path(&election_path)
                .source(source)
                .error()
        })
}

fn finish_claim(
    state_directory: &Path,
    claimed: Result<rift_tracing::Held<std::fs::File>, TryLockError>,
) -> Result<ElectionGuard, RiftError> {
    match claimed {
        Ok(election_file) => {
            let guard = ElectionGuard {
                election_file,
                document_path: document_path_in(state_directory),
                state_directory: state_directory.to_path_buf(),
                published: std::sync::Mutex::new(None),
                workspace: None,
                claimed: None,
            };
            // The folder can be made again between the open and the lock, and claimed there.
            // The files in it are that claimer's then, so this claim must touch none of them.
            guard.require_state_directory("lock election file")?;
            // The free election proves any leftover document stale. Scrub it
            // now, before serving starts, so a concurrent probe cannot pair
            // the previous holder's document with this holder's lock.
            guard.retire();
            // A holder no stop can name is no holder: a failed record drops the guard,
            // which releases the election again.
            guard.record_holder()?;
            rift_tracing::info!(
                component = "mcp",
                operation = "server.start",
                state_directory = %guard.state_directory.display(),
                "workspace election claimed"
            );
            Ok(guard)
        }
        Err(TryLockError::WouldBlock) => {
            record_refused_claim(state_directory);
            errors::mcp::election_already_serving().fail()
        }
        Err(TryLockError::Error(source)) => errors::mcp::election_storage_failed()
            .operation("lock election file")
            .path(state_directory.join(SERVER_ELECTION_FILE_NAME))
            .source(source)
            .fail(),
    }
}

/// Takes the exclusive lock of `file` for a claim, past the shared locks of probes.
///
/// A probe reads whether a lock is held by taking it in shared mode for a moment, and refuses
/// an exclusive attempt in that moment. A refused attempt therefore asks in shared mode: a
/// second refusal names an exclusive holder and returns at once, and a shared lock that is
/// granted shows that only probes are there, so the claim tries again after a pause. It
/// blocks the calling thread for at most [`PROBE_PAUSES_MAX`] pauses.
///
/// # Errors
///
/// Returns [`TryLockError::WouldBlock`] beside an exclusive holder, or when probes held the
/// file at every attempt, and the lock's own failure.
pub(crate) fn lock_past_probes(file: &std::fs::File) -> Result<(), TryLockError> {
    lock_between_probes(file, || std::thread::sleep(PROBE_PAUSE))
}

/// [`lock_past_probes`], running `pause` between two attempts.
fn lock_between_probes(file: &std::fs::File, mut pause: impl FnMut()) -> Result<(), TryLockError> {
    for _ in 0..PROBE_PAUSES_MAX {
        match file.try_lock() {
            Err(TryLockError::WouldBlock) => {}
            settled => return settled,
        }
        file.try_lock_shared()?;
        file.unlock().map_err(TryLockError::Error)?;
        pause();
    }
    file.try_lock()
}

/// Records a claim refused because another process holds the election, with
/// the holder's `pid` when the lock document names one.
///
/// The document is read without the probe's port check: a held election and
/// a document that validates name the holder, apart from the moment between
/// a new holder's claim and its scrub of the previous holder's document.
fn record_refused_claim(state_directory: &Path) {
    let pid = published_document_in(state_directory)
        .ok()
        .map(|lock| lock.pid);
    rift_tracing::info!(
        component = "mcp",
        operation = "server.start",
        pid,
        "workspace election refused"
    );
}

/// Retain the checkout's lease for as long as its election holds the store.
#[derive(Debug)]
struct ClaimedWorkspace {
    identity: Arc<WorkspaceIdentity>,
    _lease: Option<Arc<std::fs::File>>,
}

impl ClaimedWorkspace {
    fn lease(identity: Arc<WorkspaceIdentity>) -> Result<Self, RiftError> {
        Ok(Self {
            _lease: identity.lease()?,
            identity,
        })
    }
}

/// The held election: proof this process may publish and serve the
/// workspace.
///
/// The exclusive lock releases when the guard drops its file handle;
/// dropping also retires the published document, best effort.
///
/// The guard holds the lock `server.election` lifelong. Each database
/// thread holds a clone of the guard, so the hold ends in one of two ways:
/// the last clone's drop closes the `lock.held` span and records `workspace
/// election released`, or the process exits with a clone still held, and
/// the hold ends unrecorded with the process: the table of operations in
/// flight published at stop lists it with `lifelong: true`.
#[derive(Debug)]
#[must_use = "dropping the guard releases the election"]
pub struct ElectionGuard {
    /// Held open for the guard's whole life; the advisory lock lives on it,
    /// recorded as the hold of the lock `server.election`.
    election_file: rift_tracing::Held<std::fs::File>,
    pub(crate) state_directory: PathBuf,
    claimed: Option<ClaimedWorkspace>,
    document_path: PathBuf,
    /// The document as last written, and `None` before it is published and once it is
    /// retired: nothing writes it again after that. Held across each write of the document.
    published: std::sync::Mutex<Option<Vec<u8>>>,
    workspace: Option<(PathBuf, rift_protocol::identity::SymbolNamespace)>,
}

impl ElectionGuard {
    /// Checks that this guard holds the requested workspace's election.
    pub(crate) fn validate_workspace(
        &self,
        root: &Path,
    ) -> Result<Arc<WorkspaceIdentity>, RiftError> {
        self.validate_workspace_owner(root, &rift_protocol::identity::SymbolNamespace::Local)
    }

    pub(crate) fn validate_workspace_owner(
        &self,
        root: &Path,
        owner: &rift_protocol::identity::SymbolNamespace,
    ) -> Result<Arc<WorkspaceIdentity>, RiftError> {
        let same_owner = match &self.workspace {
            Some((held_root, held_owner)) => {
                held_owner == owner
                    && &crate::storage::owner::validated_root(root, owner)? == held_root
            }
            None => matches!(owner, rift_protocol::identity::SymbolNamespace::Local),
        };
        if same_owner
            && let Some(claimed) = &self.claimed
            && claimed.identity.matches(root)
        {
            self.require_state_directory("validate workspace election")?;
            return Ok(Arc::clone(&claimed.identity));
        }
        errors::mcp::election_storage_failed()
            .operation("validate workspace election")
            .path(root)
            .source(io::Error::new(
                io::ErrorKind::InvalidInput,
                "election belongs to another workspace",
            ))
            .fail()
    }

    /// Publishes the lock document for readers, atomically.
    ///
    /// The document is validated, staged in a temp file inside `.rift`, and
    /// renamed over `server.json`, so a concurrent [`probe`] reads either
    /// the previous complete document or this one - never a partial write.
    /// Only the election holder can call this, and only while `.rift` still
    /// holds its election file, which keeps `server.json` single-writer.
    ///
    /// # Errors
    ///
    /// Returns a registered error when the document breaks the [`ServerLock`]
    /// contract, the state directory was replaced, or staging or renaming fails.
    pub fn publish(&self, lock: &ServerLock) -> Result<(), RiftError> {
        let mut published = self.published();
        self.require_state_directory("publish lock document")?;
        *published = Some(self.write_document(lock)?);
        Ok(())
    }

    /// Replaces the published document by `lock`, this process's later version of it. A
    /// document already retired stays retired, and a state directory another server took
    /// over keeps that server's document.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::publish`].
    fn publish_again(&self, lock: &ServerLock) -> Result<(), RiftError> {
        let mut published = self.published();
        if published.is_some() && self.holds_state_directory() {
            *published = Some(self.write_document(lock)?);
        }
        Ok(())
    }

    /// Writes the published document again when it is gone or no longer says what this
    /// server published, and answers whether it did.
    ///
    /// Nothing is written once `stop` is cancelled or the document is retired, so it never
    /// comes back for a server that leaves, nor in a state directory another server took
    /// over.
    ///
    /// # Errors
    ///
    /// Returns a registered error when staging or renaming fails.
    fn restore_document(&self, stop: &CancellationToken) -> Result<bool, RiftError> {
        let published = self.published();
        let Some(document) = published.as_deref() else {
            return Ok(false);
        };
        if stop.is_cancelled()
            || !self.holds_state_directory()
            || read_document_in(&self.state_directory).is_ok_and(|found| found == document)
        {
            return Ok(false);
        }
        self.stage_and_rename(document)?;
        Ok(true)
    }

    /// Whether `state_directory` still holds the election file this guard locked.
    ///
    /// A folder deleted and made again at the same path has another election file, or none,
    /// and a server that claims it writes its own `server.json` and `server.pid` there. The
    /// held handle keeps the locked file's identity from being given to another file.
    fn holds_state_directory(&self) -> bool {
        matches!(self.state_directory_replaced(), Ok(false))
    }

    /// Whether the election file this guard locked is gone from `state_directory`, or another
    /// file is in its place.
    ///
    /// # Errors
    ///
    /// Returns the failure to read either file, which says nothing about the folder.
    fn state_directory_replaced(&self) -> io::Result<bool> {
        let locked = same_file::Handle::from_file(self.election_file.try_clone()?)?;
        let path = self.state_directory.join(SERVER_ELECTION_FILE_NAME);
        match same_file::Handle::from_path(path) {
            Ok(named) => Ok(named != locked),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
            Err(error) => Err(error),
        }
    }

    /// Refuses `operation` once [`Self::holds_state_directory`] no longer holds.
    fn require_state_directory(&self, operation: &'static str) -> Result<(), RiftError> {
        if self.holds_state_directory() {
            return Ok(());
        }
        errors::mcp::election_storage_failed()
            .operation(operation)
            .path(self.state_directory.join(SERVER_ELECTION_FILE_NAME))
            .source(io::Error::new(
                io::ErrorKind::NotFound,
                "the election file this process locked is gone from the state directory",
            ))
            .fail()
    }

    /// Whether the way a client of `root` takes to its server, [`probe`], leads to the server
    /// that holds this election and answers to `token`.
    ///
    /// While the folder a client looks in still holds the locked election file, the way leads
    /// here, whatever the document there says. Otherwise the probe decides, so a file system
    /// that gives the election file another identity over time moves nothing. A probe that
    /// could not read or reach something proves no other way, and counts as leading here.
    fn found_by_clients(&self, root: &Path, token: &str) -> bool {
        if serving_state_directory(root) == self.state_directory
            && !matches!(self.state_directory_replaced(), Ok(true))
        {
            return true;
        }
        match probe(root) {
            ServerPresence::Serving(lock) => lock.token == token,
            ServerPresence::Stale(
                StaleReason::DocumentUnreadable
                | StaleReason::ElectionUnobservable
                | StaleReason::PortUnreachable { .. },
            ) => true,
            ServerPresence::Stale(
                StaleReason::DocumentMalformed
                | StaleReason::DocumentInvalid(_)
                | StaleReason::ElectionUnheld,
            )
            | ServerPresence::Starting
            | ServerPresence::Absent => false,
        }
    }

    fn published(&self) -> std::sync::MutexGuard<'_, Option<Vec<u8>>> {
        self.published
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Validates `lock`, writes it as the document, and answers the bytes written.
    fn write_document(&self, lock: &ServerLock) -> Result<Vec<u8>, RiftError> {
        if let Some((root, owner)) = &self.workspace {
            validate_workspace_lock(root, owner, lock)?;
        }
        lock.validate()
            .map_err(|violation| election_document_invalid(&violation))?;
        let bytes = serde_json::to_vec(lock).map_err(|error| {
            errors::mcp::election_storage_failed()
                .operation("serialize lock document")
                .path(&self.document_path)
                .source(io::Error::other(error))
                .error()
        })?;
        self.stage_and_rename(&bytes)?;
        Ok(bytes)
    }

    /// Writes `bytes` to a fresh temp file in `.rift` and renames it over
    /// the document path, through [`stage_and_rename_in`].
    fn stage_and_rename(&self, bytes: &[u8]) -> Result<(), RiftError> {
        stage_and_rename_in(
            &self.state_directory,
            &self.document_path,
            bytes,
            ("stage lock document", "publish lock document"),
        )
    }

    /// Removes the published document, or empties it when it cannot be removed.
    ///
    /// A removal can fail where a truncation succeeds: unlinking needs the
    /// state directory writable and, on a full volume, room for the
    /// directory's own update. An emptied document is malformed, so no
    /// [`probe`] pairs the previous holder's facts with this holder's lock.
    /// A document that cannot be emptied either is reported, not raised:
    /// once the election lock releases with this guard, [`probe`] classifies
    /// the leftover as stale and the next starter replaces it.
    ///
    /// The document in a state directory made again at the same path belongs to
    /// the server that claimed it there, and stays.
    pub fn retire(&self) {
        let mut published = self.published();
        *published = None;
        if !self.holds_state_directory() {
            return;
        }
        match std::fs::remove_file(&self.document_path) {
            Ok(()) => return,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return,
            Err(error) => rift_tracing::warn!(
                component = "mcp",
                path = %self.document_path.display(),
                %error,
                "server lock document could not be removed; emptying it instead"
            ),
        }
        if let Err(error) = std::fs::File::create(&self.document_path) {
            rift_tracing::warn!(
                component = "mcp",
                path = %self.document_path.display(),
                %error,
                "server lock document could not be emptied"
            );
        }
    }
}

impl ElectionGuard {
    /// Writes this process's id as the election record.
    ///
    /// A server that published no document yet has no stop route; the record is how a
    /// stop finds its process, so a claim succeeds only once it is written.
    ///
    /// # Errors
    ///
    /// Returns `election_storage_failed` when the record cannot be written.
    fn record_holder(&self) -> Result<(), RiftError> {
        let path = self.state_directory.join(ELECTION_RECORD_FILE_NAME);
        stage_and_rename_in(
            &self.state_directory,
            &path,
            std::process::id().to_string().as_bytes(),
            ("stage election record", "write election record"),
        )
    }

    /// Removes the election record, best effort: a leftover record beside a free election
    /// is never read. As with [`Self::retire`], another server's record stays.
    fn retire_record(&self) {
        if !self.holds_state_directory() {
            return;
        }
        let path = self.state_directory.join(ELECTION_RECORD_FILE_NAME);
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => rift_tracing::warn!(
                component = "mcp",
                path = %path.display(),
                %error,
                "election record could not be removed"
            ),
        }
    }
}

/// Writes `bytes` to a fresh owner-only temp file in `state_directory` and renames it over
/// `target`, so a reader never observes a partial file and a link planted at `target` is
/// replaced, never followed. `operations` names the staging and the rename for errors.
///
/// The rename is `std::fs::rename`, not `NamedTempFile::persist`: on
/// Windows `persist` calls `MoveFileExW` alone, which refuses with
/// `Access is denied` to replace a document a concurrent [`probe`] holds
/// open, while `std::fs::rename` retries that refusal as a POSIX-semantics
/// rename, which replaces it. A staged file the rename leaves behind is
/// removed best effort.
pub(crate) fn stage_and_rename_in(
    state_directory: &Path,
    target: &Path,
    bytes: &[u8],
    operations: (&'static str, &'static str),
) -> Result<(), RiftError> {
    let (stage, rename) = operations;
    let staging_failed = |source: io::Error| {
        errors::mcp::election_storage_failed()
            .operation(stage)
            .path(state_directory)
            .source(source)
            .error()
    };
    let staged = tempfile::NamedTempFile::new_in(state_directory).map_err(staging_failed)?;
    restrict_to_owner(staged.as_file()).map_err(staging_failed)?;
    staged.as_file().write_all(bytes).map_err(staging_failed)?;
    staged.as_file().sync_all().map_err(staging_failed)?;
    let staged = staged
        .into_temp_path()
        .keep()
        .map_err(|error| staging_failed(error.error))?;
    std::fs::rename(&staged, target).map_err(|error| {
        let _ = std::fs::remove_file(&staged);
        errors::mcp::election_storage_failed()
            .operation(rename)
            .path(target)
            .source(error)
            .error()
    })
}

/// What a finished stop leaves in its mark.
const STOP_MARK_FINISHED: &[u8] = b"stopped\n";
/// The attempts of a stop at the lock of its mark. A server that reads the mark holds the
/// lock for a moment only; another stop holds it until it ends, and its mark serves both.
const STOP_MARK_ATTEMPTS_MAX: usize = 10;
const STOP_MARK_PAUSE: Duration = Duration::from_millis(10);

/// The mark of a stop in progress: the lock this process holds on the mark's file. A stop
/// that fails, or whose process is ended, releases the lock and leaves no mark.
#[derive(Debug)]
pub struct StopMark {
    path: PathBuf,
    file: Option<std::fs::File>,
    locked: bool,
}

/// Marks in `state_directory` that a stop of its server is in progress, best effort.
///
/// A server that restarts itself leaves a moment in which no process holds the election and
/// no process can be asked to stop. A stop therefore marks first and probes after it, and the
/// replacement reads [`stop_marked`] after it claimed the election: either the replacement
/// finds the mark, or the stop finds the replacement. [`StopMark::finish`] keeps the mark
/// after the stop.
#[must_use]
pub fn mark_stop(state_directory: &Path) -> StopMark {
    let path = state_directory.join(STOP_MARK_FILE_NAME);
    match lock_stop_mark(&path) {
        Ok((file, locked)) => StopMark {
            path,
            file: Some(file),
            locked,
        },
        Err(error) => {
            // Without the directory no server ever served here.
            if error.kind() != io::ErrorKind::NotFound {
                warn_unmarked_stop(&error);
            }
            StopMark {
                path,
                file: None,
                locked: false,
            }
        }
    }
}

/// Opens the mark at `path` and keeps that file even while another stop holds its lock.
fn lock_stop_mark(path: &Path) -> io::Result<(std::fs::File, bool)> {
    // Opening for writing would follow a link planted at the path.
    if std::fs::symlink_metadata(path).is_ok_and(|held| !held.is_file()) {
        return Err(io::Error::other("the stop mark is not a regular file"));
    }
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    let locked = try_lock_stop_mark(&file)?;
    Ok((file, locked))
}

/// Tries the same open file again; an asked start may have removed it from the directory.
fn try_lock_stop_mark(file: &std::fs::File) -> io::Result<bool> {
    for _ in 0..STOP_MARK_ATTEMPTS_MAX {
        match file.try_lock() {
            Ok(()) => return Ok(true),
            Err(TryLockError::WouldBlock) => std::thread::sleep(STOP_MARK_PAUSE),
            Err(TryLockError::Error(error)) => return Err(error),
        }
    }
    Ok(false)
}

fn warn_unmarked_stop(error: &io::Error) {
    rift_tracing::warn!(
        component = "mcp",
        operation = "server.stop",
        %error,
        "the stop could not be marked; a server that restarts now may come up again"
    );
}

impl StopMark {
    /// Keeps the mark until the next asked start, so a replacement must not serve.
    ///
    /// # Errors
    ///
    /// Returns `election_storage_failed` for a lock or write error. If another stop still
    /// holds the lock, its mark serves both stops; this stop warns and succeeds.
    pub fn finish(self) -> Result<(), RiftError> {
        let failure = |source| {
            errors::mcp::election_storage_failed()
                .operation("finish stop mark")
                .path(&self.path)
                .source(source)
                .error()
        };
        let Some(mut file) = self.file else {
            return Ok(());
        };
        if !self.locked && !try_lock_stop_mark(&file).map_err(&failure)? {
            warn_unmarked_stop(&io::Error::from(io::ErrorKind::WouldBlock));
            return Ok(());
        }
        file.write_all(STOP_MARK_FINISHED).map_err(failure)
    }
}

/// Whether a stop of the server of `state_directory` is in progress, or finished since the
/// last [`clear_stop_mark`]. The mark of a stop that ended before it finished counts for
/// nothing, so it never keeps a server from coming back.
#[must_use]
pub fn stop_marked(state_directory: &Path) -> bool {
    let Ok(file) = open_regular_file(&state_directory.join(STOP_MARK_FILE_NAME)) else {
        return false;
    };
    match file.try_lock_shared() {
        // The mark is written before the lock is released, so an unlocked file is settled.
        Ok(()) => file.metadata().is_ok_and(|mark| mark.len() > 0),
        Err(TryLockError::WouldBlock) => true,
        Err(TryLockError::Error(_)) => false,
    }
}

/// Removes the stop mark: a server was started on request.
pub fn clear_stop_mark(state_directory: &Path) {
    if let Err(error) = std::fs::remove_file(state_directory.join(STOP_MARK_FILE_NAME))
        && error.kind() != io::ErrorKind::NotFound
    {
        rift_tracing::warn!(
            component = "mcp",
            operation = "server.start",
            state_directory = %state_directory.display(),
            %error,
            "the mark of an earlier stop could not be removed"
        );
    }
}

/// The process that holds an election, as its election record names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ElectionRecord {
    /// The holder's process id.
    pub pid: u32,
    /// When the holder wrote the record, right after it claimed the election.
    pub written: std::time::SystemTime,
}

/// The election record in `state_directory`, when the election there is held and its
/// record reads as a positive process id.
///
/// A server still starting has published no document; its record names the process a
/// stop ends.
#[must_use]
pub fn election_record(state_directory: &Path) -> Option<ElectionRecord> {
    if !probe_state_directory(state_directory).election_held() {
        return None;
    }
    let path = state_directory.join(ELECTION_RECORD_FILE_NAME);
    let file = open_regular_file(&path).ok()?;
    let written = file
        .metadata()
        .and_then(|metadata| metadata.modified())
        .ok()?;
    let mut text = String::new();
    std::io::Read::read_to_string(
        &mut std::io::Read::take(file, ELECTION_RECORD_BYTES_MAX),
        &mut text,
    )
    .ok()?;
    let pid = text.trim().parse::<u32>().ok().filter(|pid| *pid != 0)?;
    Some(ElectionRecord { pid, written })
}

impl Drop for ElectionGuard {
    fn drop(&mut self) {
        self.retire();
        self.retire_record();
        release_election_lock(&self.election_file);
        rift_tracing::info!(
            component = "mcp",
            operation = "server.stop",
            state_directory = %self.state_directory.display(),
            "workspace election released"
        );
    }
}

/// Releases this process's lock on the election file ahead of closing it.
///
/// Closing the handle releases the lock too, but Windows releases a closed
/// handle's locks lazily: `LockFileEx` states that "the time it takes for the
/// operating system to unlock these locks depends upon available system
/// resources". A claim that meets such a lock loses the election although no
/// process holds it, so every lock this module takes is released explicitly.
fn release_election_lock(election_file: &std::fs::File) {
    if let Err(error) = election_file.unlock() {
        rift_tracing::debug!(component = "mcp", %error, "election lock release reported a failure");
    }
}

/// What one workspace's lock state says about a serving process.
#[derive(Debug)]
pub enum ServerPresence {
    /// A live process holds the election, its published document
    /// validates, and the recorded port accepts a connect: the port and
    /// token reach a serving `rift server`.
    Serving(Box<ServerLock>),
    /// A live process holds the election but has published no document
    /// yet: the elected server is still starting, and its election record
    /// ([`election_record`]) names its process.
    Starting,
    /// Lock state exists but names no live server.
    Stale(StaleReason),
    /// No lock document exists for this workspace.
    Absent,
}

impl ServerPresence {
    /// Whether a live process holds the election, whatever it has published.
    ///
    /// A starter that spawns under a held election only loses it; a stop
    /// is complete only once the election releases.
    #[must_use]
    pub fn election_held(&self) -> bool {
        matches!(
            self,
            Self::Serving(_) | Self::Starting | Self::Stale(StaleReason::PortUnreachable { .. })
        )
    }
}

/// Why a workspace's lock state names no live server.
#[derive(Debug)]
pub enum StaleReason {
    /// `server.json` exists but could not be read.
    DocumentUnreadable,
    /// `server.json` is not a JSON document in the [`ServerLock`] shape.
    DocumentMalformed,
    /// `server.json` parsed but breaks the lock contract.
    DocumentInvalid(ServerLockViolation),
    /// The document validates but no process holds the election lock.
    ElectionUnheld,
    /// The election file exists but its lock state could not be observed.
    ElectionUnobservable,
    /// A live process holds the election and its document validates, but
    /// the recorded port refuses a connect: the holder, whose pid the
    /// document recorded, is shutting down.
    PortUnreachable {
        /// The pid the document recorded.
        pid: u32,
    },
}

/// What the election file says about a holder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ElectionState {
    /// A live process holds the exclusive lock.
    Held,
    /// Nothing holds the lock, or no election file exists.
    Unheld,
    /// The election file exists but its lock state could not be observed.
    Unobservable,
}

/// Observes the workspace's lock state without blocking.
///
/// A [`ServerPresence::Serving`] answer requires every half: a non-blocking
/// shared lock on the election file fails - proof a live process holds the
/// exclusive lock - the document reads and validates, and the recorded port
/// accepts a connect within `PRESENCE_CONNECT_TIMEOUT`. A held election
/// with no validating document is a server still starting; a held election
/// whose recorded port refuses is a server shutting down. A shared lock that
/// succeeds is released immediately. The probe itself never waits and never
/// polls; callers that need to wait poll this function.
///
/// Each probe counts under the lock `server.election` in shared mode: one
/// that finds the election held, or whose attempt the platform fails,
/// records `lock.wait.duration` with `error.type` `refused` and writes no
/// record, so a poll of probes leaves one count per round and no line per
/// round; a free election's shared hold, from its lock to its release,
/// records through [`rift_tracing::lock`] into `lock.held.duration`.
#[must_use]
pub fn probe(root: &Path) -> ServerPresence {
    let state = serving_state_directory(root);
    if let Ok(lock) = published_document_in(&state)
        && validate_workspace_lock(
            root,
            &rift_protocol::identity::SymbolNamespace::Local,
            &lock,
        )
        .is_err()
    {
        return ServerPresence::Stale(StaleReason::DocumentMalformed);
    }
    let presence = probe_state_directory(&state);
    if let ServerPresence::Serving(lock) = &presence
        && validate_workspace_lock(root, &rift_protocol::identity::SymbolNamespace::Local, lock)
            .is_err()
    {
        return ServerPresence::Stale(StaleReason::DocumentMalformed);
    }
    presence
}

/// Checks a lock against the fixed canonical root and accepted local owner.
///
/// # Errors
/// Returns the existing election storage error for a different root or owner.
pub fn validate_workspace_lock(
    root: &Path,
    owner: &rift_protocol::identity::SymbolNamespace,
    lock: &ServerLock,
) -> Result<(), RiftError> {
    let canonical = crate::storage::owner::validated_root(root, owner)?;
    let accepted = match (&lock.root, &lock.namespace) {
        (None, None) => matches!(owner, rift_protocol::identity::SymbolNamespace::Local),
        (Some(recorded_root), Some(recorded_owner)) => {
            lock.workspace_context_is_valid()
                && recorded_root == &canonical
                && recorded_owner == owner
        }
        _ => false,
    };
    if !accepted {
        return errors::mcp::election_storage_failed()
            .operation("validate workspace owner")
            .path(root)
            .source(io::Error::new(
                io::ErrorKind::InvalidInput,
                "server lock does not name this workspace root and owner",
            ))
            .fail();
    }
    Ok(())
}

/// Observes the independent election selected by a fixed local owner and root.
///
/// # Errors
/// Returns the existing election storage error for an invalid or different context.
pub fn probe_with_owner(
    root: &Path,
    owner: &rift_protocol::identity::SymbolNamespace,
) -> Result<ServerPresence, RiftError> {
    Ok(observe_with_owner(root, owner)?.presence)
}

/// One owner-bound probe with the reads that decided its presence.
pub(crate) fn observe_with_owner(
    root: &Path,
    owner: &rift_protocol::identity::SymbolNamespace,
) -> Result<ElectionObservation, RiftError> {
    let state = crate::storage::workspace_state_directory(root, owner)?;
    if let Ok(lock) = published_document_in(&state) {
        validate_workspace_lock(root, owner, &lock)?;
    }
    let observation = observe_state_directory(&state);
    if let ServerPresence::Serving(lock) = &observation.presence {
        validate_workspace_lock(root, owner, lock)?;
    }
    Ok(observation)
}

/// Observes an election whose files live in `state_directory`.
#[must_use]
#[doc(hidden)]
pub fn probe_state_directory(state_directory: &Path) -> ServerPresence {
    observe_state_directory(state_directory).presence
}

/// What a lock document and its election establish about a machine registration.
#[derive(Debug)]
#[doc(hidden)]
pub enum RegisteredServer {
    /// The lock names this server, holds its election, and accepts a loopback connection.
    Serving(Box<ServerLock>),
    /// The lock names a different process or port.
    Changed,
    /// The lock or the serving process could not be confirmed.
    Unconfirmed,
}

/// Reads one bounded registration from a regular file.
#[doc(hidden)]
#[must_use]
pub fn read_server_registration(path: &Path) -> Option<ServerRegistration> {
    serde_json::from_slice(&read_server_document(path).ok()?).ok()
}

/// Observes the current lock and election without counting an unanswered probe as a mismatch.
#[doc(hidden)]
#[must_use]
pub fn probe_registered_server(registration: &ServerRegistration) -> RegisteredServer {
    let Some(directory) = registration
        .lock
        .parent()
        .filter(|_| registration.lock.ends_with(SERVER_LOCK_FILE_NAME))
    else {
        return RegisteredServer::Unconfirmed;
    };
    let (election, _) = election_state_in(directory);
    let Ok(lock) = published_document_in(directory) else {
        return RegisteredServer::Unconfirmed;
    };
    if lock.pid != registration.pid || lock.port != registration.port {
        return RegisteredServer::Changed;
    }
    if election == ElectionState::Held && port_answers(lock.port) {
        RegisteredServer::Serving(Box::new(lock))
    } else {
        RegisteredServer::Unconfirmed
    }
}

/// One probe of the server that serves `root`, with the reads that decided it.
#[must_use]
pub(crate) fn observe(root: &Path) -> ElectionObservation {
    observe_state_directory(&serving_state_directory(root))
}

/// One probe of an election whose files live in `state_directory`, with the
/// reads that decided it. [`probe_state_directory`] answers its presence.
fn observe_state_directory(state_directory: &Path) -> ElectionObservation {
    let (election, election_failure) = election_state_in(state_directory);
    let (presence, document_failure) = match (election, published_document_in(state_directory)) {
        (ElectionState::Held, Ok(lock)) if port_answers(lock.port) => {
            (ServerPresence::Serving(Box::new(lock)), None)
        }
        (ElectionState::Held, Ok(lock)) => (
            ServerPresence::Stale(StaleReason::PortUnreachable { pid: lock.pid }),
            None,
        ),
        (ElectionState::Held, Err(miss)) => (ServerPresence::Starting, miss.failure),
        (ElectionState::Unheld, Ok(_)) => {
            (ServerPresence::Stale(StaleReason::ElectionUnheld), None)
        }
        (ElectionState::Unobservable, Ok(_)) => (
            ServerPresence::Stale(StaleReason::ElectionUnobservable),
            None,
        ),
        (_, Err(miss)) => (*miss.presence, miss.failure),
    };
    ElectionObservation {
        presence,
        reads: ProbeReads {
            election,
            election_failure,
            document_failure,
        },
        document_path: document_path_in(state_directory),
    }
}

/// One call that read the election file or the lock document and failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ReadFailure {
    /// The call that failed, as `std` names it.
    call: &'static str,
    kind: io::ErrorKind,
    raw_os_error: Option<i32>,
}

impl ReadFailure {
    fn of(call: &'static str, error: &io::Error) -> Self {
        Self {
            call,
            kind: error.kind(),
            raw_os_error: error.raw_os_error(),
        }
    }
}

/// What the reads of one probe found: the election state, and each read that
/// failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProbeReads {
    election: ElectionState,
    election_failure: Option<ReadFailure>,
    document_failure: Option<ReadFailure>,
}

/// One probe's presence and the reads that decided it.
#[derive(Debug)]
pub(crate) struct ElectionObservation {
    pub(crate) presence: ServerPresence,
    reads: ProbeReads,
    document_path: PathBuf,
}

impl ElectionObservation {
    /// The observation of a probe that did not finish: its election state
    /// could not be observed, and it read nothing.
    pub(crate) fn unobservable(root: &Path) -> Self {
        Self {
            presence: ServerPresence::Stale(StaleReason::ElectionUnobservable),
            reads: ProbeReads {
                election: ElectionState::Unobservable,
                election_failure: None,
                document_failure: None,
            },
            document_path: document_path(root),
        }
    }

    /// The proxy writes the probe to the client's stderr. Keep the workspace path private.
    pub(crate) fn for_proxy(mut self) -> Self {
        self.document_path = PathBuf::from(SERVER_LOCK_FILE_NAME);
        self
    }

    /// Logs the reads that failed when they differ from the reads `reported`
    /// holds, so a poll of repeated probes logs each change once, not once
    /// per poll round. Reads that all succeeded log nothing.
    pub(crate) fn report_change(&self, reported: &mut Option<ProbeReads>) {
        if *reported == Some(self.reads) {
            return;
        }
        *reported = Some(self.reads);
        let ProbeReads {
            election,
            election_failure,
            document_failure,
        } = self.reads;
        if election_failure.is_none() && document_failure.is_none() {
            return;
        }
        // The kind's `Debug` name (`NotFound`), recorded only for a read that failed.
        let kind = |failure: ReadFailure| format!("{:?}", failure.kind);
        rift_tracing::info!(
            component = "mcp",
            path = %self.document_path.display(),
            election = ?election,
            presence = %presence_field(&self.presence),
            election_call = election_failure.map(|failure| failure.call),
            election_error_kind = election_failure.map(kind),
            election_raw_os_error = election_failure.and_then(|failure| failure.raw_os_error),
            document_call = document_failure.map(|failure| failure.call),
            document_error_kind = document_failure.map(kind),
            document_raw_os_error = document_failure.and_then(|failure| failure.raw_os_error),
            "election probe read failed"
        );
    }
}

/// `presence` as a record field: the variant and its reason, never the
/// document's token.
pub(crate) fn presence_field(presence: &ServerPresence) -> String {
    match presence {
        ServerPresence::Serving(lock) => {
            format!("Serving {{ pid: {}, port: {} }}", lock.pid, lock.port)
        }
        other => format!("{other:?}"),
    }
}

/// Whether the recorded loopback port accepts a connect right now.
fn port_answers(port: u16) -> bool {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    TcpStream::connect_timeout(&address, PRESENCE_CONNECT_TIMEOUT).is_ok()
}

/// The lock document path of the server that serves `root`: `server.json` in the state
/// directory [`serving_state_directory`] selects.
#[must_use]
pub fn document_path(root: &Path) -> PathBuf {
    document_path_in(&serving_state_directory(root))
}

/// The lock document in an explicit `.rift` state directory.
#[must_use]
pub(crate) fn document_path_in(state_directory: &Path) -> PathBuf {
    state_directory.join(SERVER_LOCK_FILE_NAME)
}

/// Why one read of the lock document found none that validates.
struct DocumentMiss {
    /// What the miss says about a serving process.
    presence: Box<ServerPresence>,
    /// The read call that failed, when one did.
    failure: Option<ReadFailure>,
}

impl DocumentMiss {
    fn stale(reason: StaleReason) -> Self {
        Self {
            presence: Box::new(ServerPresence::Stale(reason)),
            failure: None,
        }
    }
}

/// The published document when it exists, parses, and validates.
///
/// Reads through the calls `std::fs::read` makes, so a failure names the
/// one that failed.
fn published_document_in(state_directory: &Path) -> Result<ServerLock, DocumentMiss> {
    let bytes = read_document_in(state_directory).map_err(|failure| DocumentMiss {
        presence: Box::new(if failure.kind == io::ErrorKind::NotFound {
            ServerPresence::Absent
        } else {
            ServerPresence::Stale(StaleReason::DocumentUnreadable)
        }),
        failure: Some(failure),
    })?;
    let Ok(lock) = serde_json::from_slice::<ServerLock>(&bytes) else {
        return Err(DocumentMiss::stale(StaleReason::DocumentMalformed));
    };
    match lock.validate() {
        Ok(()) => Ok(lock),
        Err(violation) => Err(DocumentMiss::stale(StaleReason::DocumentInvalid(violation))),
    }
}

/// The lock document's bytes, or the read call that failed.
fn read_document_in(state_directory: &Path) -> Result<Vec<u8>, ReadFailure> {
    read_server_document(&document_path_in(state_directory))
}

/// Opens a server file for reading. Unix refuses links and opens without waiting for a pipe.
/// Windows opens the last reparse point itself so the handle can be checked.
pub(crate) fn server_file_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;

        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    options
}

/// Opens a regular file, using the opened handle to check its type.
pub(crate) fn open_regular_file(path: &Path) -> io::Result<std::fs::File> {
    #[cfg(not(any(unix, windows)))]
    if !std::fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::from(io::ErrorKind::InvalidData));
    }
    let file = server_file_options().open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::from(io::ErrorKind::InvalidData));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::from(io::ErrorKind::InvalidData));
        }
    }
    Ok(file)
}

/// Reads one server document, preserving the failing operation for election diagnostics.
fn read_server_document(path: &Path) -> Result<Vec<u8>, ReadFailure> {
    use std::io::Read as _;

    let file = open_regular_file(path).map_err(|error| ReadFailure::of("File::open", &error))?;
    let mut bytes = Vec::new();
    file.take(SERVER_DOCUMENT_BYTES_MAX + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| ReadFailure::of("Read::read_to_end", &error))?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > SERVER_DOCUMENT_BYTES_MAX {
        let error = io::Error::from(io::ErrorKind::InvalidData);
        return Err(ReadFailure::of("Read::read_to_end", &error));
    }
    Ok(bytes)
}

/// Restricts the staged document to its owner before the token is written.
///
/// The token separates OS users, so the file that carries it is never
/// readable by another user. Windows inherits the profile's ACLs instead;
/// the mode call has nothing to narrow there.
#[cfg(unix)]
fn restrict_to_owner(file: &std::fs::File) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
}

/// See the unix arm: Windows scopes the file by the profile's ACLs.
#[cfg(not(unix))]
fn restrict_to_owner(_file: &std::fs::File) -> io::Result<()> {
    Ok(())
}

/// The election file's state, with the read call that failed when one did.
fn election_state_in(state_directory: &Path) -> (ElectionState, Option<ReadFailure>) {
    let election_path = state_directory.join(SERVER_ELECTION_FILE_NAME);
    let election_file = match open_regular_file(&election_path) {
        Ok(file) => file,
        Err(error) => {
            let state = if error.kind() == io::ErrorKind::NotFound {
                ElectionState::Unheld
            } else {
                ElectionState::Unobservable
            };
            return (state, Some(ReadFailure::of("File::open", &error)));
        }
    };
    let Ok((attempt, measurement)) =
        rift_tracing::measure_elapsed!("server.election", election_file.try_lock_shared())
    else {
        // A clock that ran backwards lost the attempt's answer: a shared lock it may have
        // taken is released ahead of the handle's close.
        release_election_lock(&election_file);
        return (ElectionState::Unobservable, None);
    };
    match attempt {
        Ok(()) => {
            release_free_probe(&election_file);
            (ElectionState::Unheld, None)
        }
        Err(TryLockError::WouldBlock) => {
            record_refused_probe(measurement.elapsed());
            (ElectionState::Held, None)
        }
        Err(TryLockError::Error(error)) => {
            record_refused_probe(measurement.elapsed());
            (
                ElectionState::Unobservable,
                Some(ReadFailure::of("File::try_lock_shared", &error)),
            )
        }
    }
}

/// Whether a process holds the election in `state_directory`. Another probe is no holder.
pub(crate) fn election_held(state_directory: &Path) -> bool {
    election_state_in(state_directory).0 == ElectionState::Held
}

/// Checks whether an existing lock blocks an exclusive election claim.
///
/// A shared presence probe succeeds alongside another shared lock. A starter
/// whose child lost the election checks for that conflict before replacing it.
/// The check releases any lock it takes immediately. The next claimant reports
/// errors opening or locking the file.
#[must_use]
pub fn election_claim_blocked(state_directory: &Path) -> bool {
    let path = state_directory.join(SERVER_ELECTION_FILE_NAME);
    let Ok(file) = OpenOptions::new().read(true).write(true).open(path) else {
        return false;
    };
    match file.try_lock() {
        Ok(()) => {
            release_election_lock(&file);
            false
        }
        Err(TryLockError::WouldBlock) => true,
        Err(TryLockError::Error(_)) => false,
    }
}

/// Records a free election's shared probe lock as a hold of the lock `server.election`,
/// then releases it ahead of the handle's close; dropping the hold records its time.
fn release_free_probe(election_file: &std::fs::File) {
    let Ok(shared) = rift_tracing::lock(SERVER_ELECTION_LOCK)
        .shared()
        .try_acquire(|| Ok::<_, std::convert::Infallible>(election_file));
    release_election_lock(&shared);
    drop(shared);
}

/// Counts one probe that found no free election into `lock.wait.duration` as a `shared`
/// wait of `server.election` ending `refused`, and writes no record.
fn record_refused_probe(waited: Duration) {
    PROBE_WAIT_DURATION
        .labeled([SERVER_ELECTION_LOCK, PROBE_LOCK_MODE, PROBE_REFUSED])
        .record(waited);
}

/// The serving server's published document, when one is live.
///
/// Convenience over [`probe`] for callers that only need the port and
/// token of a live server.
#[must_use]
pub fn read_serving(root: &Path) -> Option<ServerLock> {
    match probe(root) {
        ServerPresence::Serving(lock) => Some(*lock),
        ServerPresence::Starting | ServerPresence::Stale(_) | ServerPresence::Absent => None,
    }
}

/// The lock document this process publishes for one bound server.
fn served_document(
    port: u16,
    token: &str,
    identity: rift_protocol::lock::ProductIdentity,
    server: rift_protocol::configuration::ServerConfiguration,
) -> ServerLock {
    ServerLock {
        port,
        token: token.to_owned(),
        pid: std::process::id(),
        identity,
        server,
        root: None,
        namespace: None,
    }
}

/// Serves the workspace at `root` as its elected server.
///
/// Claims the election, starts the HTTP transport, then publishes the lock
/// document, in that order, so a published document always names a bound
/// listener. When publishing fails the just-started server is shut down
/// again - bounded by `UNPUBLISHED_SHUTDOWN_DEADLINE` - before the error
/// returns, so no unreachable serving loop survives.
///
/// Requests are served under [`TokenCheck::Required`], and the server names
/// itself as [`BuildCheckout::Unversioned`], as [`crate::RiftMcp::build`] does.
///
/// # Errors
///
/// Returns a registered error when another process holds the election or
/// the claim, transport, or publish operation fails.
///
/// # Cancel safety
///
/// The SQLite worker retains the election until its actual exit, including after
/// cancellation or a shutdown timeout. A transport already started keeps its serving
/// tasks until `shutdown` cancels.
pub async fn serve_elected(
    root: &Path,
    shutdown: CancellationToken,
) -> Result<ElectedServer, RiftError> {
    let guard = Arc::new(claim_foreground(root, &shutdown).await?);
    let storage = WorkspaceStorage::open_elected(root, Arc::clone(&guard)).await?;
    serve_elected_with_storage(
        root,
        guard,
        shutdown,
        storage,
        TokenCheck::Required,
        BuildCheckout::Unversioned,
    )
    .await
}

/// Serves the workspace through storage opened under its held election.
///
/// The caller claims `root` before calling [`WorkspaceStorage::open_elected`], then
/// passes the same guard here. A guard for another workspace is refused before serving.
/// Requests follow `check`, and the server names the build `checkout` describes.
///
/// # Errors
///
/// Returns the same failures as [`serve_elected`].
///
/// # Cancel safety
///
/// Dropping this future follows [`serve_elected`]'s cancellation behavior.
pub async fn serve_elected_with_storage(
    root: &Path,
    guard: Arc<ElectionGuard>,
    shutdown: CancellationToken,
    storage: WorkspaceStorage,
    check: TokenCheck,
    checkout: BuildCheckout,
) -> Result<ElectedServer, RiftError> {
    serve_elected_at(
        root,
        guard,
        shutdown,
        storage,
        WorkspaceIndexLimits::default(),
        check,
        checkout,
    )
    .await
}

/// Serves a fixed local owner through storage opened under its independent election.
///
/// # Errors
/// Returns the existing election error for a different root, owner, or storage guard.
pub async fn serve_elected_with_storage_for_owner(
    workspace: (&Path, rift_protocol::identity::SymbolNamespace),
    guard: Arc<ElectionGuard>,
    shutdown: CancellationToken,
    storage: WorkspaceStorage,
    check: TokenCheck,
    checkout: BuildCheckout,
) -> Result<ElectedServer, RiftError> {
    elect_and_serve_with_owner(
        workspace,
        guard,
        shutdown,
        storage,
        WorkspaceIndexLimits::default(),
        check,
        checkout,
    )
    .await
}

/// Serves every worktree of one repository under the repository's election.
///
/// The election lives in the state directory under `serving.common_directory`. The
/// process serves under the `[server]` table of `serving`. A holder that has retired its
/// document may still be exiting; the claim retries within [`crate::STOP_REQUEST_TIMEOUT`]
/// while no document is published.
///
/// # Errors
///
/// Returns a registered error when another process holds the election or the claim,
/// transport, or publish operation fails.
#[doc(hidden)]
pub async fn serve_repository_elected(
    serving: RepositoryServing,
    shutdown: CancellationToken,
    limits: WorkspaceIndexLimits,
    check: TokenCheck,
    checkout: BuildCheckout,
) -> Result<ElectedServer, RiftError> {
    let state_directory = serving.common_directory.join(RIFT_STATE_DIRECTORY);
    let root = serving.process_root().to_path_buf();
    let guard = Arc::new(claim_repository_election(&state_directory, &shutdown).await?);
    let serving_stop = shutdown.child_token();
    let server =
        serve_repository_http(serving, serving_stop.clone(), limits, check, checkout).await?;
    let document = served_document(
        server.port(),
        server.token(),
        server.product_identity().clone(),
        server.server_configuration(),
    );
    match guard.publish(&document) {
        Ok(()) => {
            follow_settings(&server, &guard, document);
            follow_election(root, &server, &guard);
            Ok(ElectedServer { server, guard })
        }
        Err(error) => shut_down_unpublished(server, &serving_stop, error)
            .await
            .fail(),
    }
}

/// Waits for an unpublished repository holder to release its election before claiming it.
/// A stopped server can retire its document while a database thread still holds its guard;
/// that guard releases only when the thread or process exits. Published holders and storage
/// failures are refused at once, and a stop signal ends the wait.
async fn claim_repository_election(
    state_directory: &Path,
    shutdown: &CancellationToken,
) -> Result<ElectionGuard, RiftError> {
    claim_for_start(state_directory, shutdown, None).await
}

/// A probe can hold a shared lock beside a previous server's document.
/// Only an exclusive holder can make the document current. A repository
/// also waits for a retiring holder to close its databases.
async fn claim_for_start(
    state_directory: &Path,
    shutdown: &CancellationToken,
    workspace: Option<&Arc<WorkspaceIdentity>>,
) -> Result<ElectionGuard, RiftError> {
    let workspace = workspace
        .cloned()
        .map(ClaimedWorkspace::lease)
        .transpose()?;
    let file = open_election_file(state_directory)?;
    // The pauses belong to one claim. Reporting each probe as a refused start
    // can crowd the actual failure out of the spawned server's diagnostics.
    let claimed = rift_tracing::lock(SERVER_ELECTION_LOCK)
        .lifelong()
        .acquire_fallible(async {
            wait_for_start_lock(&file, state_directory, shutdown, workspace.is_none())
                .await
                .map(|()| file)
                .map_err(rift_tracing::Refusal::Refused)
        })
        .await;
    if let Some(claim) = &workspace {
        claim.identity.check(&claim.identity.path)?;
    }
    let mut guard = finish_claim(state_directory, claimed)?;
    guard.claimed = workspace;
    Ok(guard)
}

async fn wait_for_start_lock(
    file: &std::fs::File,
    state_directory: &Path,
    shutdown: &CancellationToken,
    repository: bool,
) -> Result<(), TryLockError> {
    let deadline = Instant::now() + crate::http::STOP_REQUEST_TIMEOUT;
    let mut pauses = 0;
    loop {
        let attempt = file.try_lock();
        let Err(TryLockError::WouldBlock) = attempt else {
            return attempt;
        };
        let now = Instant::now();
        if now >= deadline {
            return Err(TryLockError::WouldBlock);
        }
        let pause = if repository && published_document_in(state_directory).is_err() {
            crate::spawn::PRESENCE_POLL_INTERVAL
        } else if pauses < PROBE_PAUSES_MAX
            && election_state_in(state_directory).0 == ElectionState::Unheld
        {
            pauses += 1;
            PROBE_PAUSE
        } else {
            return Err(TryLockError::WouldBlock);
        };
        tokio::select! {
            biased;
            () = shutdown.cancelled() => return Err(TryLockError::WouldBlock),
            () = tokio::time::sleep_until(deadline.min(now + pause)) => {}
        }
    }
}

/// Serves the workspace under explicit index bounds and one token policy,
/// recording a start that fails before it returns.
///
/// The caller holds the election before storage opens. Build, transport, and
/// publication failures are recorded through the workspace's log drain. An election
/// refusal occurs before that drain starts and returns to the caller for stderr.
///
/// # Errors
///
/// Returns the same failures as [`serve_elected`].
///
/// # Cancel safety
///
/// Dropping this future follows [`serve_elected`]'s cancellation behavior.
pub(crate) async fn serve_elected_at(
    root: &Path,
    guard: Arc<ElectionGuard>,
    shutdown: CancellationToken,
    storage: WorkspaceStorage,
    limits: WorkspaceIndexLimits,
    check: TokenCheck,
    checkout: BuildCheckout,
) -> Result<ElectedServer, RiftError> {
    let elected = elect_and_serve(root, guard, shutdown, storage, limits, check, checkout).await;
    if let Err(error) = &elected {
        record_start_failure(error);
    }
    elected
}

/// Records why this process will not serve, before the caller exits on it.
fn record_start_failure(error: &RiftError) {
    if error.slug() == errors::mcp::election_already_serving::SLUG {
        rift_tracing::info!(
            component = "mcp",
            operation = "server.start",
            "another rift server already serves this workspace; this process exits"
        );
        return;
    }
    let causes = causes(error).join(": ");
    rift_tracing::error!(
        component = "mcp",
        operation = "server.start",
        error = %error,
        causes,
        "the server failed to start and exits"
    );
}

/// Validates the held election, builds, binds, and publishes, in that order.
async fn elect_and_serve(
    root: &Path,
    guard: Arc<ElectionGuard>,
    shutdown: CancellationToken,
    storage: WorkspaceStorage,
    limits: WorkspaceIndexLimits,
    check: TokenCheck,
    checkout: BuildCheckout,
) -> Result<ElectedServer, RiftError> {
    elect_and_serve_with_owner(
        (root, rift_protocol::identity::SymbolNamespace::Local),
        guard,
        shutdown,
        storage,
        limits,
        check,
        checkout,
    )
    .await
}

async fn elect_and_serve_with_owner(
    (root, owner): (&Path, rift_protocol::identity::SymbolNamespace),
    guard: Arc<ElectionGuard>,
    shutdown: CancellationToken,
    storage: WorkspaceStorage,
    limits: WorkspaceIndexLimits,
    check: TokenCheck,
    checkout: BuildCheckout,
) -> Result<ElectedServer, RiftError> {
    guard.validate_workspace_owner(root, &owner)?;
    storage.validate_owner(root, &owner)?;
    let canonical_root = crate::storage::owner::validated_root(root, &owner)?;
    if !storage.holds_election(&guard) {
        return errors::mcp::election_storage_failed()
            .operation("validate workspace storage")
            .path(root)
            .source(io::Error::new(
                io::ErrorKind::InvalidInput,
                "storage opened without this workspace election",
            ))
            .fail();
    }
    let serving_stop = shutdown.child_token();
    let server = crate::http::serve_http_with_storage_for_owner(
        (root, owner.clone()),
        serving_stop.clone(),
        storage,
        limits,
        check,
        checkout,
    )
    .await?;
    let mut document = served_document(
        server.port(),
        server.token(),
        server.product_identity().clone(),
        server.server_configuration(),
    );
    let local = matches!(owner, rift_protocol::identity::SymbolNamespace::Local);
    document.root = Some(canonical_root.clone());
    document.namespace = Some(owner);
    match guard.publish(&document) {
        Ok(()) => {
            follow_settings(&server, &guard, document);
            if local {
                follow_election(canonical_root, &server, &guard);
            }
            Ok(ElectedServer { server, guard })
        }
        Err(error) => shut_down_unpublished(server, &serving_stop, error)
            .await
            .fail(),
    }
}

/// Starts the task that publishes `document` again whenever `server` took over other
/// `[server]` values: a command reads the values in force from it. The task ends with the
/// server's stop and holds no election.
fn follow_settings(server: &HttpServer, guard: &Arc<ElectionGuard>, mut document: ServerLock) {
    let mut changes = server.settings.subscribe();
    let stop = server.stop.clone();
    let guard = Arc::downgrade(guard);
    drop(tokio::spawn(async move {
        loop {
            let settings = changes.borrow_and_update().clone();
            if settings != document.server {
                document.server = settings;
                let (guard, document) = (std::sync::Weak::clone(&guard), document.clone());
                let written = tokio::task::spawn_blocking(move || {
                    guard
                        .upgrade()
                        .map_or(Ok(()), |guard| guard.publish_again(&document))
                })
                .await;
                if let Ok(Err(error)) = written {
                    rift_tracing::warn!(
                        component = "mcp",
                        operation = "server.settings",
                        %error,
                        "the lock document keeps the earlier [server] values"
                    );
                }
            }
            tokio::select! {
                () = stop.cancelled() => return,
                ended = changes.changed() => if ended.is_err() {
                    return;
                },
            }
        }
    }));
}

/// How often a server looks whether its clients still find it, see [`follow_election`].
const ELECTION_LOOK_INTERVAL: Duration = if cfg!(test) {
    Duration::from_millis(50)
} else {
    Duration::from_secs(2)
};

/// The looks of one server at whether its clients still find it, see [`follow_election`].
struct ElectionLooks {
    root: PathBuf,
    missing_before: bool,
    guard: std::sync::Weak<ElectionGuard>,
    token: String,
    /// The server's stop. The document of a server that stops is not written again.
    stop: CancellationToken,
    /// Whether the look before this one found that clients go elsewhere.
    moved_before: bool,
    /// Whether the last attempt to write the document again failed, so that a disk without
    /// space leaves one record and not one for each look.
    write_failed: bool,
}

impl ElectionLooks {
    /// Looks once, and answers whether the server restarts: this look and the one before it
    /// found that clients go elsewhere. `None` once the election is released.
    ///
    /// Clients that still look here read `server.json`, so a look that finds them here puts
    /// a missing one back.
    fn look(&mut self) -> Option<bool> {
        let guard = self.guard.upgrade()?;
        let observed = std::fs::metadata(&self.root).map(drop);
        if self.root_missing_twice(observed) {
            self.stop.cancel();
            return Some(false);
        }
        let moved = self.root.is_dir() && !guard.found_by_clients(&self.root, &self.token);
        if !moved {
            self.restore_document(&guard);
        }
        Some(std::mem::replace(&mut self.moved_before, moved) && moved)
    }

    fn root_missing_twice(&mut self, observed: io::Result<()>) -> bool {
        let missing = matches!(observed, Err(error) if error.kind() == io::ErrorKind::NotFound);
        std::mem::replace(&mut self.missing_before, missing) && missing
    }

    /// Writes the document of `guard` again when it is gone or changed, and records it.
    fn restore_document(&mut self, guard: &ElectionGuard) {
        let restored = guard.restore_document(&self.stop);
        let failed_before = std::mem::replace(&mut self.write_failed, restored.is_err());
        match restored {
            Ok(false) => {}
            Ok(true) => rift_tracing::info!(
                component = "mcp",
                operation = "server.document",
                path = %guard.document_path.display(),
                "the server lock document was gone or changed; the server wrote it again"
            ),
            Err(_) if failed_before => {}
            Err(error) => rift_tracing::warn!(
                component = "mcp",
                operation = "server.document",
                path = %guard.document_path.display(),
                %error,
                "the server lock document is gone or changed and could not be written again; \
                 new clients cannot reach this server"
            ),
        }
    }
}

/// Starts the task that restarts `server` once the clients of `root` look for their server in
/// another election than the one `guard` holds.
///
/// Clients choose the election by the folder: `git init` moves it from `<root>/.rift` to the
/// common Git directory, removing `.git` moves it back, and a state directory that was deleted
/// or made again holds none, or another one. The old server would keep the databases below
/// `<root>/.rift` that the next one needs. Its restart releases them and starts a server where
/// the clients look; clients of the old one connect to that server at their next request.
///
/// Each look compares with the election chosen at the start, so a change while the server
/// started counts too. Two looks in a row must agree, so a folder that is being replaced
/// restarts nothing. A root missing on two consecutive looks ends its server without restarting.
/// Other file errors leave the server running.
///
/// While clients still look here, each look also puts back a `server.json` that is gone: no
/// client can find the server without it.
fn follow_election(root: PathBuf, server: &HttpServer, guard: &Arc<ElectionGuard>) {
    let (stop, restart) = (server.stop.clone(), server.restart());
    let mut looks = ElectionLooks {
        root: root.clone(),
        missing_before: false,
        guard: Arc::downgrade(guard),
        token: server.token().to_owned(),
        stop: stop.clone(),
        moved_before: false,
        write_failed: false,
    };
    drop(tokio::spawn(async move {
        let mut interval = tokio::time::interval(ELECTION_LOOK_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = stop.cancelled() => return,
                _ = interval.tick() => {}
            }
            let looked = tokio::task::spawn_blocking(move || {
                let restarts = looks.look();
                (looks, restarts)
            })
            .await;
            let Ok((after, Some(restarts))) = looked else {
                return;
            };
            looks = after;
            if restarts {
                break;
            }
        }
        if stop.is_cancelled() {
            return;
        }
        rift_tracing::info!(
            component = "mcp",
            operation = "server.restart",
            root = %root.display(),
            "the folder became or left a Git repository, or its state directory was replaced; \
             the server restarts where clients look for it"
        );
        restart.request();
        stop.cancel();
    }));
}

/// Stops a server whose document never published and returns the publish
/// failure.
///
/// The shutdown wait is bounded by [`UNPUBLISHED_SHUTDOWN_DEADLINE`]; a
/// server that misses it is reported and abandoned to its cancelled token.
async fn shut_down_unpublished(
    server: HttpServer,
    serving_stop: &CancellationToken,
    publish_failure: RiftError,
) -> RiftError {
    serving_stop.cancel();
    let (_deadline, outcome) = server.stopped(UNPUBLISHED_SHUTDOWN_DEADLINE).await;
    if let Err(error) = outcome {
        rift_tracing::warn!(
            component = "mcp",
            %error,
            "unpublished server reported a shutdown failure"
        );
    }
    publish_failure
}

/// One elected serving server: the HTTP transport plus the held election.
#[derive(Debug)]
#[must_use = "an elected server is driven through `stopped`"]
pub struct ElectedServer {
    server: HttpServer,
    guard: Arc<ElectionGuard>,
}

impl ElectedServer {
    /// The loopback port the elected server accepts requests on.
    #[must_use]
    pub fn port(&self) -> u16 {
        self.server.port()
    }

    /// The mark the server sets when it stops to restart; the caller reads it once the
    /// stop released the election, and starts the new server.
    #[must_use]
    pub fn restart(&self) -> crate::ServerRestart {
        self.server.restart()
    }

    /// Waits until the server stopped, bounded by `budget` from the moment
    /// the stop began, and hands the election guard back so the caller
    /// releases it last.
    ///
    /// The document is not retired here: the caller drops the returned guard
    /// after every later stop stage, the log drain's final flush included, so
    /// the election releases immediately before the process leaves. The
    /// returned deadline is the stop's shared one, so those later stages take
    /// only what the transport shutdown left of `budget`.
    ///
    /// # Errors
    ///
    /// The third tuple element carries the transport's shutdown failure.
    ///
    /// # Cancel safety
    ///
    /// Dropping this future leaves the election held by a live SQLite worker.
    /// Serving tasks complete a shutdown already triggered in the background.
    pub async fn stopped(
        self,
        budget: Duration,
    ) -> (Arc<ElectionGuard>, Instant, Result<(), RiftError>) {
        let (guard, deadline, stopped, database) =
            self.stopped_before_database(budget, Duration::ZERO).await;
        let database = database.shutdown(deadline).await;
        (guard, deadline, stopped.and(database))
    }

    /// Stops serving before SQLite close, for a caller with final store writes; the
    /// stages here end by `reserve` before the returned deadline, which the caller keeps
    /// for its database close and log flush.
    #[doc(hidden)]
    pub async fn stopped_before_database(
        self,
        budget: Duration,
        reserve: Duration,
    ) -> (
        Arc<ElectionGuard>,
        Instant,
        Result<(), RiftError>,
        DeferredDatabaseShutdown,
    ) {
        let (deadline, outcome, database) =
            self.server.stopped_before_database(budget, reserve).await;
        (self.guard, deadline, outcome, database)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Read as _;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use rift_error::errors;
    use rift_protocol::lock::{
        SERVER_LOCK_FILE_NAME, SERVER_PORT_MIN, SERVER_TOKEN_LENGTH, ServerLock,
    };
    use tokio_util::sync::CancellationToken;

    use crate::http::TokenCheck;
    use crate::metrics::tests::recorded;

    use super::{
        ELECTION_RECORD_FILE_NAME, PROBE_PAUSE, PROBE_PAUSES_MAX, RIFT_STATE_DIRECTORY,
        SERVER_ELECTION_FILE_NAME, SERVER_ELECTION_LOCK, ServerPresence, StaleReason, claim,
        claim_past_probes, claim_state_directory, election_claim_blocked, election_held,
        election_record, lock_between_probes, probe, probe_state_directory, read_serving,
        serve_elected, serve_elected_at, serve_http, served_document, shut_down_unpublished,
    };

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    /// A loopback listener a probe's connect reaches, and the port it holds.
    fn answering_port() -> TestResult<(std::net::TcpListener, u16)> {
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port();
        Ok((listener, port))
    }

    /// A loopback port nothing listens on: bound to learn the number, then released.
    fn dead_port() -> TestResult<u16> {
        let (listener, port) = answering_port()?;
        drop(listener);
        Ok(port)
    }

    /// Publishes per round in the atomicity test.
    const PUBLISH_ROUND_COUNT: usize = 200;
    /// Caps the concurrent reader's observation loop.
    const READ_ATTEMPT_COUNT_MAX: usize = 100_000;

    fn valid_document() -> ServerLock {
        ServerLock {
            port: SERVER_PORT_MIN,
            token: "a".repeat(SERVER_TOKEN_LENGTH),
            pid: 4_242,
            identity: rift_protocol::lock::ProductIdentity {
                version: "0.0.11".to_owned(),
            },
            server: rift_protocol::configuration::ServerConfiguration::default(),
            root: None,
            namespace: None,
        }
    }

    /// The mark of a stop holds while the stop runs and after it finished. A stop that ended
    /// before that, as one whose process was killed, leaves no mark.
    #[test]
    fn a_stop_that_never_finished_leaves_no_mark() -> TestResult {
        let directory = tempfile::tempdir()?;
        let state = directory.path();
        assert!(!super::stop_marked(state));

        let interrupted = super::mark_stop(state);
        assert!(super::stop_marked(state), "a stop in progress is marked");
        drop(interrupted);
        assert!(!super::stop_marked(state), "a stop that broke off is not");

        super::mark_stop(state).finish()?;
        assert!(super::stop_marked(state), "a finished stop stays marked");
        super::clear_stop_mark(state);
        assert!(!super::stop_marked(state));
        Ok(())
    }

    #[test]
    fn a_second_stop_keeps_its_mark_when_the_first_stop_is_interrupted() -> TestResult {
        let directory = tempfile::tempdir()?;
        let first = super::mark_stop(directory.path());
        let second = super::mark_stop(directory.path());
        assert!(second.file.is_some(), "the second stop keeps its open file");
        assert!(!second.locked, "the first stop holds the lock");
        drop(first);
        assert!(
            !super::stop_marked(directory.path()),
            "the first stop never finished"
        );
        second.finish()?;
        assert!(
            super::stop_marked(directory.path()),
            "the second stop finished"
        );
        Ok(())
    }

    #[test]
    fn two_stops_succeed_when_the_first_still_holds_the_mark() -> TestResult {
        let directory = tempfile::tempdir()?;
        let first = super::mark_stop(directory.path());
        let second = super::mark_stop(directory.path());
        second.finish()?;
        assert!(
            super::stop_marked(directory.path()),
            "the first stop still holds the mark"
        );
        first.finish()?;
        assert!(super::stop_marked(directory.path()), "both stops finished");
        Ok(())
    }

    #[test]
    fn a_late_stop_finishes_only_the_file_it_opened() -> TestResult {
        let directory = tempfile::tempdir()?;
        let first = super::mark_stop(directory.path());
        let late = super::mark_stop(directory.path());
        drop(first);
        super::clear_stop_mark(directory.path());
        // A later start can use a new file at the same path. Finishing the earlier
        // stop must leave the later server's mark unchanged.
        let later = super::mark_stop(directory.path());
        drop(later);
        late.finish()?;
        assert!(
            !super::stop_marked(directory.path()),
            "the later start stays unmarked"
        );
        super::mark_stop(directory.path()).finish()?;
        assert!(
            super::stop_marked(directory.path()),
            "a later stop marks its own file"
        );
        Ok(())
    }

    #[test]
    fn server_document_size_is_checked_before_parsing() -> TestResult {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join(SERVER_LOCK_FILE_NAME);
        let mut bytes = serde_json::to_vec(&valid_document())?;
        fs::write(&path, &bytes)?;
        assert!(super::published_document_in(directory.path()).is_ok());

        bytes.resize(usize::try_from(super::SERVER_DOCUMENT_BYTES_MAX)? + 1, b' ');
        assert!(serde_json::from_slice::<ServerLock>(&bytes).is_ok());
        fs::write(path, bytes)?;
        assert!(super::published_document_in(directory.path()).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn server_readers_refuse_a_pipe_and_a_symbolic_link() -> TestResult {
        let directory = tempfile::tempdir()?;
        let pipe = directory.path().join(SERVER_LOCK_FILE_NAME);
        nix::unistd::mkfifo(&pipe, nix::sys::stat::Mode::S_IRUSR)?;
        assert!(super::read_server_registration(&pipe).is_none());
        assert!(super::published_document_in(directory.path()).is_err());

        let regular = directory.path().join("regular");
        fs::write(&regular, serde_json::to_vec(&valid_document())?)?;
        fs::remove_file(&pipe)?;
        std::os::unix::fs::symlink(regular, pipe)?;
        assert!(super::published_document_in(directory.path()).is_err());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn server_document_open_checks_the_replacement_link_handle() -> TestResult {
        use std::os::windows::fs::{MetadataExt as _, symlink_file};
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

        let directory = tempfile::tempdir()?;
        let path = directory.path().join(SERVER_LOCK_FILE_NAME);
        let target = directory.path().join("regular");
        let bytes = serde_json::to_vec(&valid_document())?;
        fs::write(&path, &bytes)?;
        assert!(super::published_document_in(directory.path()).is_ok());
        fs::rename(&path, &target)?;
        symlink_file(&target, &path)?;
        assert_eq!(fs::read(&path)?, bytes);

        let file = super::server_file_options().open(&path)?;
        assert_ne!(
            file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT,
            0
        );
        assert!(super::published_document_in(directory.path()).is_err());
        Ok(())
    }

    #[test]
    fn lock_context_refuses_wrong_root_and_owner_without_allocation() -> TestResult {
        use rift_protocol::identity::SymbolNamespace;

        let first = tempfile::tempdir()?;
        let second = tempfile::tempdir()?;
        let owner = SymbolNamespace::NamedLocal {
            name: "api".to_owned(),
        };
        let mut lock = valid_document();
        assert!(
            super::validate_workspace_lock(first.path(), &SymbolNamespace::Local, &lock).is_ok()
        );
        assert!(super::validate_workspace_lock(first.path(), &owner, &lock).is_err());
        lock.root = Some(fs::canonicalize(first.path())?);
        lock.namespace = Some(owner.clone());
        assert!(super::validate_workspace_lock(first.path(), &owner, &lock).is_ok());
        for (root, candidate) in [
            (first.path(), SymbolNamespace::Local),
            (
                first.path(),
                SymbolNamespace::NamedLocal {
                    name: "other".to_owned(),
                },
            ),
            (second.path(), owner),
        ] {
            let error = super::validate_workspace_lock(root, &candidate, &lock)
                .expect_err("a different root or owner must refuse adoption");
            assert_eq!(error.slug(), errors::mcp::election_storage_failed::SLUG);
        }
        assert!(!first.path().join(".rift").exists());
        assert!(!second.path().join(".rift").exists());
        Ok(())
    }

    #[test]
    fn named_election_publishes_only_its_fixed_context() -> TestResult {
        use rift_protocol::identity::SymbolNamespace;

        let directory = tempfile::tempdir()?;
        let other_root = tempfile::tempdir()?;
        let owner = SymbolNamespace::NamedLocal {
            name: "api".to_owned(),
        };
        let guard = super::claim_with_owner(directory.path(), &owner)?;
        let mut document = valid_document();
        assert!(guard.publish(&document).is_err());
        assert!(!guard.document_path.exists());
        document.root = Some(fs::canonicalize(directory.path())?);
        document.namespace = Some(SymbolNamespace::Local);
        assert!(guard.publish(&document).is_err());
        document.namespace = Some(owner.clone());
        document.root = Some(fs::canonicalize(other_root.path())?);
        assert!(guard.publish(&document).is_err());
        assert!(!guard.document_path.exists());
        document.root = Some(fs::canonicalize(directory.path())?);
        guard.publish(&document)?;
        assert_eq!(
            serde_json::from_slice::<ServerLock>(&fs::read(&guard.document_path)?)?,
            document
        );
        document.namespace = Some(SymbolNamespace::NamedLocal {
            name: "other".to_owned(),
        });
        fs::write(&guard.document_path, serde_json::to_vec(&document)?)?;
        assert!(super::probe_with_owner(directory.path(), &owner).is_err());
        assert!(super::observe_with_owner(directory.path(), &owner).is_err());
        Ok(())
    }

    #[test]
    fn named_observation_never_adopts_the_primary_election() -> TestResult {
        use rift_protocol::identity::SymbolNamespace;

        let directory = tempfile::tempdir()?;
        let (_listener, port) = answering_port()?;
        let primary = super::claim(directory.path())?;
        let mut document = valid_document();
        document.port = port;
        primary.publish(&document)?;
        assert!(matches!(
            super::observe(directory.path()).presence,
            ServerPresence::Serving(_)
        ));
        let owner = SymbolNamespace::NamedLocal {
            name: "api".to_owned(),
        };
        let state = crate::storage::workspace_state_directory(directory.path(), &owner)?;
        let observed = super::observe_with_owner(directory.path(), &owner)?;
        assert!(matches!(observed.presence, ServerPresence::Absent));
        let election = observed
            .reads
            .election_failure
            .ok_or("missing election read")?;
        assert_eq!(election.call, "File::open");
        assert_eq!(election.kind, std::io::ErrorKind::NotFound);
        let document = observed
            .reads
            .document_failure
            .ok_or("missing document read")?;
        assert_eq!(document.kind, std::io::ErrorKind::NotFound);
        assert!(!state.exists());
        Ok(())
    }

    fn document_path(root: &std::path::Path) -> std::path::PathBuf {
        root.join(".rift").join(SERVER_LOCK_FILE_NAME)
    }

    /// Publish calls the atomicity test's writer started and finished.
    ///
    /// `started` above `finished` means a `publish` call is running.
    #[derive(Debug, Default)]
    struct PublishProgress {
        started: AtomicUsize,
        finished: AtomicUsize,
    }

    impl PublishProgress {
        /// The `(started, finished)` counts right now.
        fn counts(&self) -> (usize, usize) {
            (
                self.started.load(Ordering::Acquire),
                self.finished.load(Ordering::Acquire),
            )
        }
    }

    /// Reads the document through the calls `fs::read` makes, naming the one that failed.
    fn read_document(path: &std::path::Path) -> Result<Vec<u8>, (&'static str, std::io::Error)> {
        let mut file = fs::File::open(path).map_err(|error| ("File::open", error))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .map_err(|error| ("Read::read_to_end", error))?;
        Ok(bytes)
    }

    /// The names and byte lengths `state_directory` lists right now.
    fn state_directory_listing(state_directory: &std::path::Path) -> String {
        match fs::read_dir(state_directory) {
            Ok(entries) => entries
                .map(|entry| match entry {
                    Ok(entry) => match entry.metadata() {
                        Ok(metadata) => {
                            format!("{:?} ({} bytes)", entry.file_name(), metadata.len())
                        }
                        Err(error) => format!("{:?} (length unread: {error:?})", entry.file_name()),
                    },
                    Err(error) => format!("unlisted entry: {error:?}"),
                })
                .collect::<Vec<_>>()
                .join(", "),
            Err(error) => format!("unlisted: {error:?}"),
        }
    }

    #[test]
    fn claim_creates_the_state_directory_and_election_file() -> TestResult {
        let directory = tempfile::tempdir()?;
        let _guard = claim(directory.path())?;
        let election_path = directory
            .path()
            .join(".rift")
            .join(SERVER_ELECTION_FILE_NAME);
        assert!(election_path.is_file(), "election file must exist");
        assert_eq!(
            fs::metadata(&election_path)?.len(),
            0,
            "the election file carries no content"
        );
        Ok(())
    }

    // The std lock is `flock` (unix) and `LockFileEx` (windows), both of
    // which attach to the open file description: a second open of the same
    // path conflicts even inside one process, so the refusal is provable
    // without spawning.
    #[test]
    fn second_claim_is_refused_while_the_first_holds() -> TestResult {
        let directory = tempfile::tempdir()?;
        let first = claim(directory.path())?;
        let refused = claim(directory.path()).expect_err("held election must refuse");
        assert_eq!(refused.slug(), errors::mcp::election_already_serving::SLUG);
        drop(first);
        let _reclaimed = claim(directory.path())?;
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_foreground_start_records_one_refusal_after_shared_probes() -> TestResult {
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let directory = tempfile::tempdir()?;
        let state = directory.path().join(RIFT_STATE_DIRECTORY);
        fs::create_dir_all(&state)?;
        let (_, probe) = lock_handles(&state)?;
        probe.try_lock_shared()?;
        let refused = super::claim_foreground(directory.path(), &CancellationToken::new())
            .await
            .expect_err("the shared lock outlives the claim");
        assert_eq!(refused.slug(), errors::mcp::election_already_serving::SLUG);
        probe.unlock()?;
        drop(recorder);
        let records = drain.queued_records();
        assert_eq!(
            records
                .iter()
                .filter(|record| record.message() == "workspace election refused")
                .count(),
            1
        );
        assert_eq!(election_lock_records(&records, "lock.wait")?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn a_foreground_folder_start_waits_for_a_probe() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        crate::server::hermetic_workspace(root, "")?;
        let state = root.join(RIFT_STATE_DIRECTORY);
        fs::create_dir_all(&state)?;
        let (_, probe) = lock_handles(&state)?;
        probe.try_lock_shared()?;
        let shutdown = CancellationToken::new();
        let starting = serve_elected(root, shutdown.clone());
        tokio::pin!(starting);
        tokio::select! {
            biased;
            result = &mut starting => panic!("a probe still holds the election: {result:?}"),
            () = std::future::ready(()) => {}
        }
        probe.unlock()?;
        let elected = starting.await?;
        assert!(election_held(&state));
        shutdown.cancel();
        let (_guard, _deadline, stopped) = elected.stopped(STOP_MAX).await;
        stopped?;
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_repository_start_waits_for_a_probe_beside_a_stale_document() -> TestResult {
        let directory = tempfile::tempdir()?;
        let state = directory.path();
        let (_, probe) = lock_handles(state)?;
        probe.try_lock_shared()?;
        let document = state.join(SERVER_LOCK_FILE_NAME);
        fs::write(&document, serde_json::to_vec(&valid_document())?)?;
        let shutdown = CancellationToken::new();
        let starting = super::claim_repository_election(state, &shutdown);
        tokio::pin!(starting);
        tokio::select! {
            biased;
            result = &mut starting => panic!("a probe still holds the election: {result:?}"),
            () = std::future::ready(()) => {}
        }
        assert!(document.is_file());
        probe.unlock()?;
        let guard = starting.await?;
        assert!(election_held(state));
        assert!(!document.exists());
        drop(guard);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn repository_claim_waits_for_a_retired_holders_last_guard() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path().to_path_buf();
        let holder = Arc::new(claim(&root)?);
        holder.publish(&valid_document())?;
        let database = Arc::clone(&holder);
        holder.retire();
        drop(holder);

        let state_directory = root.join(RIFT_STATE_DIRECTORY);
        let claiming = tokio::spawn(async move {
            super::claim_repository_election(&state_directory, &CancellationToken::new()).await
        });
        tokio::task::yield_now().await;
        assert!(
            !claiming.is_finished(),
            "the database still holds the election"
        );
        drop(database);
        let replacement = claiming.await??;
        replacement.publish(&valid_document())?;
        assert_eq!(
            super::published_document_in(&replacement.state_directory)
                .ok()
                .map(|document| document.pid),
            Some(valid_document().pid)
        );
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn repository_claim_refuses_a_published_holder_at_once() -> TestResult {
        let directory = tempfile::tempdir()?;
        let holder = claim(directory.path())?;
        holder.publish(&valid_document())?;
        let started = tokio::time::Instant::now();
        let error =
            super::claim_repository_election(&holder.state_directory, &CancellationToken::new())
                .await
                .expect_err("a published holder refuses the replacement");
        assert_eq!(error.slug(), errors::mcp::election_already_serving::SLUG);
        assert_eq!(started.elapsed(), std::time::Duration::ZERO);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn repository_claim_bounds_the_wait_for_an_unpublished_holder() -> TestResult {
        let directory = tempfile::tempdir()?;
        let holder = claim(directory.path())?;
        let started = tokio::time::Instant::now();
        let error =
            super::claim_repository_election(&holder.state_directory, &CancellationToken::new())
                .await
                .expect_err("an unpublished holder must release within the stop timeout");
        assert_eq!(error.slug(), errors::mcp::election_already_serving::SLUG);
        assert_eq!(started.elapsed(), crate::http::STOP_REQUEST_TIMEOUT);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn repository_claim_stop_ends_the_wait_for_an_unpublished_holder() -> TestResult {
        let directory = tempfile::tempdir()?;
        let holder = claim(directory.path())?;
        let shutdown = CancellationToken::new();
        let state_directory = holder.state_directory.clone();
        let stop = shutdown.clone();
        let started = tokio::time::Instant::now();
        let claiming =
            tokio::spawn(
                async move { super::claim_repository_election(&state_directory, &stop).await },
            );
        tokio::task::yield_now().await;
        assert!(!claiming.is_finished());
        shutdown.cancel();
        let error = claiming.await?.expect_err("the stop ends the claim wait");
        assert_eq!(error.slug(), errors::mcp::election_already_serving::SLUG);
        assert_eq!(started.elapsed(), std::time::Duration::ZERO);
        Ok(())
    }

    /// The fields of every record named `message` whose lock is `server.election`.
    fn election_lock_records(
        records: &[rift_tracing::LogRecord],
        message: &str,
    ) -> TestResult<Vec<serde_json::Value>> {
        let mut found = Vec::new();
        for record in records.iter().filter(|record| record.message() == message) {
            let fields: serde_json::Value = serde_json::from_str(record.fields())?;
            if fields["lock.name"] == SERVER_ELECTION_LOCK {
                found.push(fields);
            }
        }
        Ok(found)
    }

    #[test]
    fn a_refused_claim_records_its_wait_refused_and_the_holder_pid() -> TestResult {
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let directory = tempfile::tempdir()?;
        let holder = claim(directory.path())?;
        holder.publish(&valid_document())?;
        let refused = claim(directory.path()).expect_err("a held election refuses");
        assert_eq!(refused.slug(), errors::mcp::election_already_serving::SLUG);
        drop(holder);
        let metrics = recorder.metrics();
        drop(recorder);

        let records = drain.queued_records();
        let waits = election_lock_records(&records, "lock.wait")?;
        assert_eq!(waits.len(), 1, "only the refused claim waited: {waits:?}");
        assert_eq!(waits[0]["outcome"], "refused");
        assert_eq!(waits[0]["lock.mode"], "exclusive");
        let refusals: Vec<serde_json::Value> = records
            .iter()
            .filter(|record| record.message() == "workspace election refused")
            .map(|record| serde_json::from_str(record.fields()))
            .collect::<Result<_, _>>()?;
        assert_eq!(refusals.len(), 1, "{refusals:?}");
        assert_eq!(refusals[0]["pid"], valid_document().pid.to_string());
        let holds = election_lock_records(&records, "lock.held")?;
        assert_eq!(
            holds.len(),
            1,
            "the claim held until its guard dropped: {holds:?}"
        );
        assert_eq!(holds[0]["lifelong"], "true");
        let refused_waits = &[
            ("lock.name", SERVER_ELECTION_LOCK),
            ("lock.mode", "exclusive"),
            ("error.type", "refused"),
        ];
        assert_eq!(recorded(&metrics, "lock.wait.duration", refused_waits), 1);
        let held = &[
            ("lock.name", SERVER_ELECTION_LOCK),
            ("lock.mode", "exclusive"),
        ];
        assert_eq!(recorded(&metrics, "lock.held.duration", held), 1);
        Ok(())
    }

    #[test]
    fn a_refused_claim_of_an_unpublished_election_names_no_pid() -> TestResult {
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let directory = tempfile::tempdir()?;
        let holder = claim(directory.path())?;
        claim(directory.path()).expect_err("a held election refuses");
        drop(holder);
        drop(recorder);

        let records = drain.queued_records();
        let refusal = records
            .iter()
            .find(|record| record.message() == "workspace election refused")
            .ok_or("the refusal is recorded")?;
        let fields: serde_json::Value = serde_json::from_str(refusal.fields())?;
        assert!(fields.get("pid").is_none(), "{fields}");
        Ok(())
    }

    /// Probes polled against a held election, as a start window or a stop wait polls.
    const HELD_PROBE_COUNT: u64 = 3;

    #[test]
    fn probes_of_a_held_election_count_in_the_metric_and_write_no_record() -> TestResult {
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let directory = tempfile::tempdir()?;
        let holder = claim(directory.path())?;
        let claimed = drain.queued_records();
        assert!(
            claimed
                .iter()
                .any(|record| record.message() == "workspace election claimed"),
            "{claimed:?}"
        );
        for _ in 0..HELD_PROBE_COUNT {
            assert!(probe(directory.path()).election_held());
        }
        let probed = drain.queued_records();
        drop(holder);
        assert!(!probe(directory.path()).election_held());
        let metrics = recorder.metrics();
        drop(recorder);

        assert!(
            probed.is_empty(),
            "a held probe writes no record: {probed:?}"
        );
        let refused_probes = &[
            ("lock.name", SERVER_ELECTION_LOCK),
            ("lock.mode", "shared"),
            ("error.type", "refused"),
        ];
        assert_eq!(
            recorded(&metrics, "lock.wait.duration", refused_probes),
            HELD_PROBE_COUNT,
            "each probe that met the holder counts"
        );
        let shared = &[("lock.name", SERVER_ELECTION_LOCK), ("lock.mode", "shared")];
        assert_eq!(recorded(&metrics, "lock.held.duration", shared), 1);
        let records = drain.queued_records();
        assert!(election_lock_records(&records, "lock.wait")?.is_empty());
        let holds = election_lock_records(&records, "lock.held")?;
        assert!(
            holds.iter().any(|hold| hold["lock.mode"] == "shared"),
            "the free probe's hold closes: {holds:?}"
        );
        Ok(())
    }

    /// A free election proves any leftover document stale, so the claim
    /// scrubs it before serving starts and a probe in the claim-to-publish
    /// window reads absence, never the previous holder's facts.
    #[test]
    fn claim_scrubs_the_previous_holder_document() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::create_dir_all(directory.path().join(".rift"))?;
        fs::write(
            document_path(directory.path()),
            serde_json::to_vec(&valid_document())?,
        )?;
        let _guard = claim(directory.path())?;
        assert!(
            !document_path(directory.path()).exists(),
            "the claim must scrub the leftover document"
        );
        Ok(())
    }

    /// A later version replaces the published document, and never brings a retired one back.
    #[test]
    fn a_later_document_replaces_the_published_one_and_never_a_retired_one() -> TestResult {
        let directory = tempfile::tempdir()?;
        let guard = claim(directory.path())?;
        let mut document = valid_document();
        guard.publish(&document)?;

        document.server.workspaces = 5;
        guard.publish_again(&document)?;
        let written: ServerLock =
            serde_json::from_slice(&fs::read(document_path(directory.path()))?)?;
        assert_eq!(written, document);

        guard.retire();
        guard.publish_again(&document)?;
        assert!(!document_path(directory.path()).exists(), "retired");
        Ok(())
    }

    #[test]
    fn publish_writes_a_validating_document_and_retire_removes_it() -> TestResult {
        let directory = tempfile::tempdir()?;
        let guard = claim(directory.path())?;
        let document = valid_document();
        guard.publish(&document)?;
        let bytes = fs::read(document_path(directory.path()))?;
        let published: ServerLock = serde_json::from_slice(&bytes)?;
        assert_eq!(published, document);
        guard.retire();
        assert!(
            !document_path(directory.path()).exists(),
            "retire must remove the document"
        );
        guard.retire();
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn published_document_is_readable_by_its_owner_alone() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = tempfile::tempdir()?;
        let guard = claim(directory.path())?;
        guard.publish(&valid_document())?;
        let mode = fs::metadata(document_path(directory.path()))?
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o777,
            0o600,
            "the token-carrying document must be owner-only, got mode {mode:o}"
        );
        Ok(())
    }

    #[test]
    fn dropping_the_guard_retires_the_document() -> TestResult {
        let directory = tempfile::tempdir()?;
        let guard = claim(directory.path())?;
        guard.publish(&valid_document())?;
        drop(guard);
        assert!(
            !document_path(directory.path()).exists(),
            "drop must retire the document"
        );
        Ok(())
    }

    #[test]
    fn publish_refuses_a_document_breaking_the_contract() -> TestResult {
        let directory = tempfile::tempdir()?;
        let guard = claim(directory.path())?;
        let mut document = valid_document();
        document.pid = 0;
        let error = guard
            .publish(&document)
            .expect_err("invalid document must refuse");
        assert_eq!(error.slug(), errors::mcp::election_document_invalid::SLUG);
        assert!(error.context().any(|(key, _)| key == "pid"));
        assert!(
            !document_path(directory.path()).exists(),
            "a refused publish must write nothing"
        );
        Ok(())
    }

    #[test]
    fn a_shared_lock_blocks_a_claim_while_presence_is_absent() -> TestResult {
        let directory = tempfile::tempdir()?;
        let state = directory.path();
        assert!(!election_claim_blocked(state));
        let election_path = state.join(SERVER_ELECTION_FILE_NAME);
        assert!(!election_path.exists());

        let file = fs::OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(election_path)?;
        file.try_lock_shared()?;
        assert!(matches!(
            probe_state_directory(state),
            ServerPresence::Absent
        ));
        assert!(election_claim_blocked(state));
        file.unlock()?;
        assert!(!election_claim_blocked(state));
        let owner = claim_state_directory(state)?;
        assert!(election_claim_blocked(state));
        drop(owner);
        Ok(())
    }

    /// Two handles of one lock file in `directory`: a claim's, and another process's.
    fn lock_handles(directory: &std::path::Path) -> TestResult<(fs::File, fs::File)> {
        let path = directory.join(SERVER_ELECTION_FILE_NAME);
        let open = || {
            fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(&path)
        };
        Ok((open()?, open()?))
    }

    #[test]
    fn a_claim_takes_its_lock_after_the_probe_that_held_it() -> TestResult {
        let directory = tempfile::tempdir()?;
        let (claimed, probe) = lock_handles(directory.path())?;
        probe.try_lock_shared()?;
        let mut pauses = 0_usize;
        lock_between_probes(&claimed, || {
            pauses += 1;
            if pauses == 3 {
                probe.unlock().expect("the probe lets go");
            }
        })?;
        assert_eq!(pauses, 3);
        assert!(probe.try_lock_shared().is_err(), "the claim holds the lock");
        Ok(())
    }

    #[test]
    fn a_claim_beside_an_exclusive_holder_is_refused_without_a_pause() -> TestResult {
        let directory = tempfile::tempdir()?;
        let (claimed, holder) = lock_handles(directory.path())?;
        holder.try_lock()?;
        let mut pauses = 0_usize;
        let refused = lock_between_probes(&claimed, || pauses += 1);
        assert!(matches!(refused, Err(fs::TryLockError::WouldBlock)));
        assert_eq!(pauses, 0);
        Ok(())
    }

    #[test]
    fn a_claim_gives_up_on_a_shared_lock_that_stays() -> TestResult {
        let directory = tempfile::tempdir()?;
        let (claimed, probe) = lock_handles(directory.path())?;
        probe.try_lock_shared()?;
        let mut pauses = 0_usize;
        let refused = lock_between_probes(&claimed, || pauses += 1);
        assert!(matches!(refused, Err(fs::TryLockError::WouldBlock)));
        assert_eq!(pauses, PROBE_PAUSES_MAX);
        Ok(())
    }

    #[test]
    fn an_election_claim_outlasts_a_probe() -> TestResult {
        let directory = tempfile::tempdir()?;
        let state = directory.path().join(RIFT_STATE_DIRECTORY);
        fs::create_dir(&state)?;
        let (_, probe) = lock_handles(&state)?;
        probe.try_lock_shared()?;
        assert!(!election_held(&state), "a probe is no holder");
        let (claimed, released) = std::thread::scope(|scope| {
            let claiming = scope.spawn(|| claim_past_probes(directory.path()));
            std::thread::sleep(PROBE_PAUSE * 5);
            let released = probe.unlock();
            (claiming.join(), released)
        });
        released?;
        let guard = claimed.expect("the claim ends")?;
        assert!(election_held(&state));
        drop(guard);
        Ok(())
    }

    #[test]
    fn probe_reports_absent_without_lock_state() -> TestResult {
        let directory = tempfile::tempdir()?;
        assert!(matches!(probe(directory.path()), ServerPresence::Absent));
        assert!(read_serving(directory.path()).is_none());
        Ok(())
    }

    #[test]
    fn probe_classifies_defective_documents_as_stale() -> TestResult {
        let directory = tempfile::tempdir()?;
        let path = document_path(directory.path());
        fs::create_dir_all(path.parent().ok_or("document path must have a parent")?)?;

        fs::write(&path, b"not json")?;
        assert!(matches!(
            probe(directory.path()),
            ServerPresence::Stale(StaleReason::DocumentMalformed)
        ));

        let mut invalid = valid_document();
        invalid.pid = 0;
        fs::write(&path, serde_json::to_vec(&invalid)?)?;
        assert!(matches!(
            probe(directory.path()),
            ServerPresence::Stale(StaleReason::DocumentInvalid(_))
        ));
        assert!(read_serving(directory.path()).is_none());
        Ok(())
    }

    #[test]
    fn probe_classifies_a_valid_document_without_a_holder_as_stale() -> TestResult {
        let directory = tempfile::tempdir()?;
        let path = document_path(directory.path());
        fs::create_dir_all(path.parent().ok_or("document path must have a parent")?)?;
        fs::write(&path, serde_json::to_vec(&valid_document())?)?;

        // No election file at all: nobody ever claimed.
        assert!(matches!(
            probe(directory.path()),
            ServerPresence::Stale(StaleReason::ElectionUnheld)
        ));

        // An election file nobody locks: the claimer is gone.
        fs::write(
            directory
                .path()
                .join(".rift")
                .join(SERVER_ELECTION_FILE_NAME),
            b"",
        )?;
        assert!(matches!(
            probe(directory.path()),
            ServerPresence::Stale(StaleReason::ElectionUnheld)
        ));
        Ok(())
    }

    #[test]
    fn probe_reports_a_held_election_with_an_answering_document_as_serving() -> TestResult {
        let directory = tempfile::tempdir()?;
        let guard = claim(directory.path())?;
        let (_listener, port) = answering_port()?;
        let document = ServerLock {
            port,
            ..valid_document()
        };
        guard.publish(&document)?;
        match probe(directory.path()) {
            ServerPresence::Serving(lock) => assert_eq!(*lock, document),
            other => panic!("held election with an answering document must serve: {other:?}"),
        }
        let read = read_serving(directory.path()).ok_or("read_serving must see the server")?;
        assert_eq!(read, document);
        assert!(probe(directory.path()).election_held());
        Ok(())
    }

    /// The document alone is not an answer: a holder whose listener is gone is shutting
    /// down, and the recorded port says so before the election releases.
    #[test]
    fn probe_reports_a_held_election_whose_port_refuses_as_stale() -> TestResult {
        let directory = tempfile::tempdir()?;
        let guard = claim(directory.path())?;
        let document = ServerLock {
            port: dead_port()?,
            ..valid_document()
        };
        guard.publish(&document)?;
        let presence = probe(directory.path());
        assert!(
            matches!(
                presence,
                ServerPresence::Stale(StaleReason::PortUnreachable { pid: 4_242 })
            ),
            "{presence:?}"
        );
        assert!(
            presence.election_held(),
            "the holder is still alive: {presence:?}"
        );
        assert!(read_serving(directory.path()).is_none());
        Ok(())
    }

    #[test]
    fn a_held_election_names_its_holder_until_the_guard_drops() -> TestResult {
        let directory = tempfile::tempdir()?;
        let state_directory = directory.path().join(RIFT_STATE_DIRECTORY);
        let guard = claim(directory.path())?;
        let record = election_record(&state_directory).ok_or("a held election names its holder")?;
        assert_eq!(record.pid, std::process::id());
        drop(guard);
        assert!(election_record(&state_directory).is_none());
        assert!(!state_directory.join(ELECTION_RECORD_FILE_NAME).exists());
        Ok(())
    }

    /// A repository is deleted and made again at the same path while its server still runs.
    /// The server that claims the new folder keeps its document and its record when the
    /// earlier server writes its settings again and stops.
    ///
    /// Windows keeps the folder of an open election file in place, so it cannot be made again.
    #[cfg(unix)]
    #[test]
    fn a_stopping_server_leaves_the_files_of_the_server_that_replaced_its_folder() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path().join("repository");
        let state_directory = root.join(RIFT_STATE_DIRECTORY);
        let earlier = claim(&root)?;
        earlier.publish(&valid_document())?;

        fs::remove_dir_all(&root)?;
        let later = claim(&root)?;
        let mut document = valid_document();
        document.port += 1;
        later.publish(&document)?;

        earlier.publish_again(&valid_document())?;
        assert!(earlier.publish(&valid_document()).is_err());
        drop(earlier);

        let published = super::published_document_in(&state_directory)
            .map_err(|_| "the later server's document must still read")?;
        assert_eq!(published.port, document.port);
        assert!(
            election_record(&state_directory).is_some(),
            "a stop still finds the later server's process"
        );
        drop(later);
        assert!(!state_directory.join(SERVER_LOCK_FILE_NAME).exists());
        assert!(!state_directory.join(ELECTION_RECORD_FILE_NAME).exists());
        Ok(())
    }

    /// The folder is made again and claimed after a claim opened its election file and before
    /// it locks that file. The late claim is refused, and the holder's record stays.
    ///
    /// Windows keeps the folder of an open election file in place, so it cannot be made again.
    #[cfg(unix)]
    #[test]
    fn a_claim_whose_folder_was_replaced_before_its_lock_is_refused() -> TestResult {
        const HOLDER_RECORD: &str = "77\n";

        let directory = tempfile::tempdir()?;
        let state_directory = directory.path().join(RIFT_STATE_DIRECTORY);
        let record = state_directory.join(ELECTION_RECORD_FILE_NAME);
        let mut holder = None;
        let refused = super::claim_with_lock(&state_directory, |election_file| {
            fs::remove_dir_all(&state_directory).expect("the first folder is deleted");
            holder = Some(claim(directory.path()).expect("the new folder is claimed"));
            fs::write(&record, HOLDER_RECORD).expect("the holder's record");
            election_file.try_lock()
        })
        .err()
        .ok_or("a claim of a replaced folder is refused")?;

        assert_eq!(refused.slug(), errors::mcp::election_storage_failed::SLUG);
        assert_eq!(fs::read_to_string(&record)?, HOLDER_RECORD);
        assert!(probe_state_directory(&state_directory).election_held());
        drop(holder);
        Ok(())
    }

    /// A link planted in the record's place is replaced by the record, and the file it
    /// named keeps its bytes.
    #[cfg(unix)]
    #[test]
    fn a_claim_replaces_a_linked_record_without_writing_its_target() -> TestResult {
        let directory = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        let state_directory = directory.path().join(RIFT_STATE_DIRECTORY);
        fs::create_dir_all(&state_directory)?;
        let target = outside.path().join("victim");
        fs::write(&target, b"victim")?;
        let record_path = state_directory.join(ELECTION_RECORD_FILE_NAME);
        std::os::unix::fs::symlink(&target, &record_path)?;

        let guard = claim(directory.path())?;
        assert_eq!(fs::read(&target)?, b"victim");
        assert!(fs::symlink_metadata(&record_path)?.file_type().is_file());
        assert_eq!(
            fs::read_to_string(&record_path)?,
            std::process::id().to_string()
        );
        let record = election_record(&state_directory).ok_or("the record names the holder")?;
        assert_eq!(record.pid, std::process::id());
        drop(guard);
        assert_eq!(fs::read(&target)?, b"victim");
        Ok(())
    }

    /// A pipe in the record's place names no holder, and the reader does not wait on it.
    #[cfg(unix)]
    #[test]
    fn election_record_returns_at_once_for_a_pipe() -> TestResult {
        let directory = tempfile::tempdir()?;
        let state_directory = directory.path().join(RIFT_STATE_DIRECTORY);
        let _guard = claim(directory.path())?;
        let record_path = state_directory.join(ELECTION_RECORD_FILE_NAME);
        fs::remove_file(&record_path)?;
        nix::unistd::mkfifo(&record_path, nix::sys::stat::Mode::S_IRUSR)?;

        let (sender, receiver) = std::sync::mpsc::channel();
        let reader_directory = state_directory.clone();
        std::thread::spawn(move || {
            let _ = sender.send(election_record(&reader_directory));
        });
        // Nobody writes to the pipe, so a reader that waits on it never answers.
        let record = receiver
            .recv_timeout(std::time::Duration::from_secs(30))
            .map_err(|_| "the record reader blocked on a pipe")?;
        assert!(record.is_none());
        Ok(())
    }

    #[test]
    fn a_claim_whose_record_cannot_be_written_fails_and_releases_the_election() -> TestResult {
        let directory = tempfile::tempdir()?;
        let state_directory = directory.path().join(RIFT_STATE_DIRECTORY);
        // A folder in the record's place refuses the write.
        std::fs::create_dir_all(state_directory.join(ELECTION_RECORD_FILE_NAME))?;
        let refused = claim(directory.path())
            .err()
            .ok_or("a claim without its record fails")?;
        assert_eq!(refused.slug(), errors::mcp::election_storage_failed::SLUG);
        assert!(!probe_state_directory(&state_directory).election_held());
        Ok(())
    }

    #[test]
    fn probe_reports_a_held_election_without_a_document_as_starting() -> TestResult {
        let directory = tempfile::tempdir()?;
        let _guard = claim(directory.path())?;
        let presence = probe(directory.path());
        assert!(matches!(presence, ServerPresence::Starting), "{presence:?}");
        assert!(presence.election_held());
        assert!(read_serving(directory.path()).is_none());
        assert!(
            !ServerPresence::Absent.election_held()
                && !ServerPresence::Stale(StaleReason::ElectionUnheld).election_held()
        );
        Ok(())
    }

    /// A claim in a read-only state folder cannot unlink the previous holder's document,
    /// so its scrub empties it; the record cannot be staged there either, so the claim
    /// fails and releases the election, and no probe reads the previous holder's port.
    #[cfg(unix)]
    #[test]
    fn claim_empties_a_previous_document_it_cannot_remove() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = tempfile::tempdir()?;
        let state_directory = directory.path().join(".rift");
        fs::create_dir_all(&state_directory)?;
        fs::write(state_directory.join(SERVER_ELECTION_FILE_NAME), b"")?;
        let (_listener, port) = answering_port()?;
        let previous = ServerLock {
            port,
            ..valid_document()
        };
        let previous_bytes = serde_json::to_vec(&previous)?;
        fs::write(document_path(directory.path()), previous_bytes)?;
        let saved = fs::metadata(&state_directory)?.permissions();
        fs::set_permissions(&state_directory, fs::Permissions::from_mode(0o500))?;

        let claimed = claim(directory.path());
        let presence = probe(directory.path());
        let leftover = fs::read(document_path(directory.path()));
        fs::set_permissions(&state_directory, saved)?;

        let refused = claimed
            .err()
            .ok_or("a claim that cannot stage its record fails")?;
        assert_eq!(refused.slug(), errors::mcp::election_storage_failed::SLUG);
        assert!(
            !matches!(presence, ServerPresence::Serving(_)),
            "the previous holder's document must not read as serving: {presence:?}"
        );
        assert!(!presence.election_held(), "{presence:?}");
        assert!(
            leftover?.is_empty(),
            "the document the scrub could not remove is emptied"
        );
        Ok(())
    }

    #[test]
    fn concurrent_readers_never_observe_a_partial_document() -> TestResult {
        let directory = tempfile::tempdir()?;
        let guard = claim(directory.path())?;
        guard.publish(&valid_document())?;
        let path = document_path(directory.path());
        let state_directory = directory.path().join(".rift");
        let writer_done = Arc::new(AtomicBool::new(false));
        let reader_stop = Arc::clone(&writer_done);
        let progress = Arc::new(PublishProgress::default());
        let reader_progress = Arc::clone(&progress);
        let reader = std::thread::spawn(move || {
            let mut observed = 0_usize;
            let mut after_previous_read = reader_progress.counts();
            for attempt in 0..READ_ATTEMPT_COUNT_MAX {
                if reader_stop.load(Ordering::Acquire) {
                    break;
                }
                let before_read = reader_progress.counts();
                let bytes = match read_document(&path) {
                    Ok(bytes) => bytes,
                    Err((call, error)) => {
                        let at_failure = reader_progress.counts();
                        let second_open = fs::File::open(&path).map(drop);
                        let listing = state_directory_listing(&state_directory);
                        panic!(
                            "the published document must always exist: {call} returned \
                             {error:?} (raw OS error {:?}) on read attempt {attempt}, after \
                             {observed} documents; publish calls (started, finished) were \
                             {after_previous_read:?} once the previous read closed its handle, \
                             {before_read:?} before this read, {at_failure:?} at the failure; \
                             a second open returned {second_open:?}; the state directory then \
                             listed [{listing}]",
                            error.raw_os_error()
                        );
                    }
                };
                after_previous_read = reader_progress.counts();
                let lock: ServerLock = serde_json::from_slice(&bytes)
                    .expect("a reader must never observe a partial document");
                lock.validate()
                    .expect("every observed document must validate");
                observed += 1;
            }
            observed
        });
        for _ in 0..PUBLISH_ROUND_COUNT {
            progress.started.fetch_add(1, Ordering::AcqRel);
            let published = guard.publish(&valid_document());
            progress.finished.fetch_add(1, Ordering::AcqRel);
            published?;
        }
        writer_done.store(true, Ordering::Release);
        let observed = reader.join().map_err(|_panic| "reader panicked")?;
        assert!(observed > 0, "the reader must have observed documents");
        Ok(())
    }

    /// The elected server starts before its bounded workspace index finishes.
    #[tokio::test]
    async fn a_workspace_over_files_max_does_not_block_elected_server_start() -> TestResult {
        const SOURCE_FILES: usize = 1_001;
        const SOURCE_FILES_MAX: usize = 1_000;
        let directory = tempfile::tempdir()?;
        for file in 0..SOURCE_FILES {
            fs::write(directory.path().join(format!("unit_{file:04}.rs")), "")?;
        }
        crate::server::hermetic_workspace(
            directory.path(),
            &format!("[source]\nfiles = {SOURCE_FILES_MAX}\n"),
        )?;
        let guard = Arc::new(claim(directory.path())?);
        let storage =
            crate::storage::WorkspaceStorage::open_elected(directory.path(), Arc::clone(&guard))
                .await?;
        let shutdown = CancellationToken::new();
        let elected = serve_elected_at(
            directory.path(),
            guard,
            shutdown.clone(),
            storage,
            rift_index::WorkspaceIndexLimits::default(),
            TokenCheck::Required,
            crate::identity::BuildCheckout::Unversioned,
        )
        .await?;
        assert!(
            document_path(directory.path()).exists(),
            "the election publishes before background discovery refuses its file bound"
        );
        shutdown.cancel();
        let (guard, _deadline, outcome) = elected.stopped(std::time::Duration::from_secs(30)).await;
        outcome?;
        drop(guard);
        assert!(!document_path(directory.path()).exists());
        Ok(())
    }

    /// The expected outcome of a start race is recorded where an operator looks for a
    /// refusal, at `INFO`, and the process still exits on it.
    #[test]
    fn a_lost_election_is_recorded_at_info() {
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .install()
            .expect("the default filter parses");
        super::record_start_failure(&errors::mcp::election_already_serving().error());
        drop(recorder);
        let records = drain.queued_records();
        let only = records.first().expect("the lost election is recorded");
        assert_eq!(only.level(), "info");
        assert_eq!(only.operation(), "server.start");
        assert_eq!(records.len(), 1, "one record, no error event");
    }

    /// A claim records the election claimed, and the guard's drop records it released,
    /// each naming the state directory.
    #[test]
    fn a_claim_and_its_release_are_each_recorded() -> TestResult {
        let directory = tempfile::tempdir()?;
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let guard = claim(directory.path())?;
        drop(guard);
        drop(recorder);
        let records = drain.queued_records();
        let state_directory = directory
            .path()
            .join(rift_core::constants::RIFT_STATE_DIRECTORY)
            .display()
            .to_string();
        for (message, operation) in [
            ("workspace election claimed", "server.start"),
            ("workspace election released", "server.stop"),
        ] {
            let record = records
                .iter()
                .find(|record| record.message() == message)
                .ok_or(message)?;
            assert_eq!(record.level(), "info");
            assert_eq!(record.component(), "mcp");
            assert_eq!(record.operation(), operation);
            let fields: serde_json::Value = serde_json::from_str(record.fields())?;
            assert_eq!(fields["state_directory"], state_directory.as_str());
        }
        Ok(())
    }

    #[test]
    fn served_document_records_this_process_and_release() {
        let token = "a".repeat(SERVER_TOKEN_LENGTH);
        let identity = valid_document().identity;
        let document = served_document(
            SERVER_PORT_MIN,
            &token,
            identity.clone(),
            rift_protocol::configuration::ServerConfiguration::default(),
        );
        assert_eq!(document.pid, std::process::id());
        assert_eq!(document.identity, identity);
        assert_eq!(document.port, SERVER_PORT_MIN);
        assert_eq!(document.token, token);
        assert_eq!(document.validate(), Ok(()));
    }

    #[test]
    fn election_errors_carry_registered_slug_evidence_and_source() {
        let storage = errors::mcp::election_storage_failed()
            .operation("open election file")
            .path(std::path::Path::new("/workspace/.rift/server.lock"))
            .source(std::io::Error::other("disk gone"))
            .error();
        assert_eq!(storage.slug(), errors::mcp::election_storage_failed::SLUG);
        assert!(storage.context().any(|(key, _)| key == "operation"));
        assert!(storage.context().any(|(key, _)| key == "path"));
        let rendered = storage.to_string();
        assert!(rendered.contains("open election file"), "{rendered}");
        assert!(rendered.contains("server.lock"), "{rendered}");
        assert!(
            std::error::Error::source(&storage).is_some(),
            "storage errors keep their io source"
        );
    }

    #[test]
    fn already_serving_error_carries_no_evidence_and_no_source() {
        let error = errors::mcp::election_already_serving().error();
        assert!(error.context().next().is_none());
        assert!(std::error::Error::source(&error).is_none());
    }

    #[test]
    fn document_invalid_error_carries_the_violation_evidence() {
        let mut document = valid_document();
        document.pid = 0;
        let violation = document
            .validate()
            .expect_err("a zero pid must break the contract");
        let error = super::election_document_invalid(&violation);
        let context = error.context().collect::<Vec<_>>();
        assert!(
            context.iter().any(|(key, _)| *key == "pid"),
            "the violation's evidence must surface: {context:?}"
        );
        assert_eq!(error.slug(), errors::mcp::election_document_invalid::SLUG);
    }

    #[test]
    fn claim_refuses_when_a_file_obstructs_the_state_directory() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join(".rift"), b"a file in the way")?;
        let error = claim(directory.path()).expect_err("a file at .rift must refuse the claim");
        assert!(
            error
                .context()
                .any(|(key, value)| key == "operation" && value == "create state directory")
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn publish_reports_a_staging_failure() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = tempfile::tempdir()?;
        let guard = claim(directory.path())?;
        let state_directory = directory.path().join(".rift");
        let saved = fs::metadata(&state_directory)?.permissions();
        fs::set_permissions(&state_directory, fs::Permissions::from_mode(0o500))?;
        let outcome = guard.publish(&valid_document());
        fs::set_permissions(&state_directory, saved)?;
        let error = outcome.expect_err("a read-only state directory must fail the staging");
        assert!(
            error
                .context()
                .any(|(key, value)| key == "operation" && value == "stage lock document")
        );
        Ok(())
    }

    #[test]
    fn publish_reports_a_persist_failure_over_an_obstructed_path() -> TestResult {
        let directory = tempfile::tempdir()?;
        let guard = claim(directory.path())?;
        fs::create_dir_all(document_path(directory.path()))?;
        let error = guard
            .publish(&valid_document())
            .expect_err("a directory at the document path must fail the rename");
        assert!(
            error
                .context()
                .any(|(key, value)| key == "operation" && value == "publish lock document")
        );
        Ok(())
    }

    #[test]
    fn retire_reports_an_unremovable_document() -> TestResult {
        let directory = tempfile::tempdir()?;
        let guard = claim(directory.path())?;
        fs::create_dir_all(document_path(directory.path()))?;
        guard.retire();
        assert!(
            document_path(directory.path()).exists(),
            "a directory survives the best-effort removal"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn probe_classifies_an_unreadable_document_as_stale() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = tempfile::tempdir()?;
        let path = document_path(directory.path());
        fs::create_dir_all(path.parent().ok_or("document path must have a parent")?)?;
        fs::write(&path, serde_json::to_vec(&valid_document())?)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000))?;
        let presence = probe(directory.path());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        assert!(
            matches!(
                presence,
                ServerPresence::Stale(StaleReason::DocumentUnreadable)
            ),
            "an unreadable document must classify as stale: {presence:?}"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn probe_classifies_an_unopenable_election_file_as_unobservable() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = tempfile::tempdir()?;
        let path = document_path(directory.path());
        fs::create_dir_all(path.parent().ok_or("document path must have a parent")?)?;
        fs::write(&path, serde_json::to_vec(&valid_document())?)?;
        let election_path = directory
            .path()
            .join(".rift")
            .join(SERVER_ELECTION_FILE_NAME);
        fs::write(&election_path, b"")?;
        fs::set_permissions(&election_path, fs::Permissions::from_mode(0o200))?;
        let presence = probe(directory.path());
        fs::set_permissions(&election_path, fs::Permissions::from_mode(0o600))?;
        assert!(
            matches!(
                presence,
                ServerPresence::Stale(StaleReason::ElectionUnobservable)
            ),
            "an unopenable election file must classify as unobservable: {presence:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn shut_down_unpublished_returns_the_fabricated_failure() -> TestResult {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "")?;
        let shutdown = CancellationToken::new();
        let serving_stop = shutdown.child_token();
        let server =
            serve_http(directory.path(), serving_stop.clone(), TokenCheck::Required).await?;
        let failure = errors::mcp::election_already_serving().error();
        let returned = shut_down_unpublished(server, &serving_stop, failure).await;
        assert_eq!(returned.slug(), errors::mcp::election_already_serving::SLUG);
        assert!(
            serving_stop.is_cancelled(),
            "the unpublished server's token must be cancelled"
        );
        Ok(())
    }

    /// An unpublished server whose stop fails is recorded as a `warn`, and the caller
    /// still receives the publish failure. A repository idle watch that never ends holds
    /// the stop past its deadline.
    #[tokio::test(start_paused = true)]
    async fn an_unpublished_server_whose_stop_fails_records_it_and_returns_the_publish_failure()
    -> TestResult {
        let serving_stop = CancellationToken::new();
        let server = crate::http::HttpServer {
            port: SERVER_PORT_MIN,
            token: "a".repeat(SERVER_TOKEN_LENGTH),
            identity: valid_document().identity,
            settings: crate::server_settings::ServerSettings::default(),
            stop: serving_stop.clone(),
            serving: tokio::spawn(std::future::ready(Ok::<(), std::io::Error>(()))),
            idle_watch: tokio::spawn(std::future::ready(())),
            repository_idle_watch: Some(tokio::spawn(std::future::pending::<()>())),
            supervisor: None,
            engines: None,
            search_index: None,
            logs: None,
            repository_workspaces: None,
            restart: crate::ServerRestart::default(),
        };
        let failure = errors::mcp::election_already_serving().error();
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;

        let returned = shut_down_unpublished(server, &serving_stop, failure).await;
        drop(recorder);

        assert_eq!(returned.slug(), errors::mcp::election_already_serving::SLUG);
        let records = drain.queued_records();
        let failed = records
            .iter()
            .find(|record| record.message() == "unpublished server reported a shutdown failure")
            .ok_or("the failed stop is recorded")?;
        assert_eq!(failed.level(), "warn");
        let fields = failed.fields();
        assert!(fields.contains("workspace idle watch task"), "{fields}");
        Ok(())
    }

    #[tokio::test]
    async fn supplied_storage_requires_its_own_election_before_serving() -> TestResult {
        let requested = tempfile::tempdir()?;
        let other = tempfile::tempdir()?;
        let guard = Arc::new(claim(requested.path())?);
        let other_guard = Arc::new(claim(other.path())?);
        let storage = crate::WorkspaceStorage::open_elected(other.path(), other_guard).await?;
        let error = super::serve_elected_with_storage(
            requested.path(),
            guard,
            CancellationToken::new(),
            storage,
            TokenCheck::Required,
            crate::identity::BuildCheckout::Unversioned,
        )
        .await
        .expect_err("another workspace's storage cannot serve");
        assert!(
            error
                .context()
                .any(|(key, value)| key == "operation" && value == "validate workspace election")
        );
        assert!(!document_path(requested.path()).exists());
        for name in ["index", "metrics"] {
            assert!(
                !requested.path().join(".rift").join(name).exists(),
                "{name}"
            );
        }
        Ok(())
    }

    /// The longest a server may take to stop. No measure of speed.
    const STOP_MAX: std::time::Duration = std::time::Duration::from_secs(20);

    /// Requires `elected` to go on serving through several looks at its election.
    async fn keeps_serving(elected: &super::ElectedServer) {
        let stop = &elected.server.stop;
        let quiet = tokio::time::timeout(super::ELECTION_LOOK_INTERVAL * 6, stop.cancelled());
        assert!(quiet.await.is_err(), "clients still find this server");
    }

    /// Requires `elected` to stop by itself for a restart.
    async fn restarts(elected: super::ElectedServer) -> TestResult {
        tokio::time::timeout(STOP_MAX, elected.server.stop.cancelled())
            .await
            .map_err(|_| "the server that clients no longer find goes on serving")?;
        assert!(
            elected.restart().requested(),
            "a server starts where clients look"
        );
        let (guard, _deadline, stopped) = elected.stopped(STOP_MAX).await;
        stopped?;
        drop(guard);
        Ok(())
    }

    #[tokio::test]
    async fn a_server_restarts_when_its_folder_becomes_a_repository() -> TestResult {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "")?;
        let elected = serve_elected(directory.path(), CancellationToken::new()).await?;
        keeps_serving(&elected).await;

        rift_history::fixture::init(directory.path());
        restarts(elected).await
    }

    /// `git init` runs after the server chose the folder's own election and before it serves.
    #[tokio::test]
    async fn a_server_restarts_when_its_folder_became_a_repository_while_it_started() -> TestResult
    {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        crate::server::hermetic_workspace(root, "")?;
        let guard = Arc::new(claim(root)?);
        let storage = crate::WorkspaceStorage::open_elected(root, Arc::clone(&guard)).await?;
        rift_history::fixture::init(root);

        let elected = super::serve_elected_with_storage(
            root,
            guard,
            CancellationToken::new(),
            storage,
            TokenCheck::Required,
            crate::BuildCheckout::Unversioned,
        )
        .await?;
        restarts(elected).await
    }

    /// A folder that is being replaced can lead clients elsewhere for one look. Only two such
    /// looks in a row restart the server.
    #[test]
    fn one_look_that_leads_elsewhere_restarts_nothing() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let guard = Arc::new(claim(root)?);
        let mut looks = super::ElectionLooks {
            root: root.to_path_buf(),
            missing_before: false,
            guard: Arc::downgrade(&guard),
            token: valid_document().token,
            stop: CancellationToken::new(),
            moved_before: false,
            write_failed: false,
        };
        let (git, aside) = (root.join(".git"), root.join("aside"));

        rift_history::fixture::init(root);
        assert_eq!(looks.look(), Some(false), "the first look into Git");
        fs::rename(&git, &aside)?;
        assert_eq!(looks.look(), Some(false), "clients find the server again");
        fs::rename(&aside, &git)?;
        assert_eq!(looks.look(), Some(false), "the count starts again");
        assert_eq!(looks.look(), Some(true), "two looks in a row agree");
        Ok(())
    }

    /// The document of a serving server comes back with the bytes it published, whether it is
    /// gone or holds something else. A server that stops writes none, and neither does one that
    /// retired its document.
    #[test]
    fn a_look_writes_the_document_again_only_while_the_server_serves() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let guard = Arc::new(claim(root)?);
        guard.publish(&valid_document())?;
        let path = &guard.document_path;
        let published = fs::read(path)?;
        let mut looks = super::ElectionLooks {
            root: root.to_path_buf(),
            missing_before: false,
            guard: Arc::downgrade(&guard),
            token: valid_document().token,
            stop: CancellationToken::new(),
            moved_before: false,
            write_failed: false,
        };

        fs::remove_file(path)?;
        assert_eq!(looks.look(), Some(false));
        assert_eq!(fs::read(path)?, published, "a missing document comes back");
        fs::write(path, b"not json")?;
        assert_eq!(looks.look(), Some(false));
        assert_eq!(fs::read(path)?, published, "a changed document is replaced");

        let serving = std::mem::replace(&mut looks.stop, CancellationToken::new());
        looks.stop.cancel();
        fs::remove_file(path)?;
        assert_eq!(looks.look(), Some(false));
        assert!(!path.exists(), "the server stops");

        looks.stop = serving;
        guard.retire();
        assert_eq!(looks.look(), Some(false));
        assert!(!path.exists(), "the document is retired");
        Ok(())
    }

    /// A `.git` deleted in part is no repository to a client, whichever part is gone, although
    /// the server's own files are still there.
    #[tokio::test]
    async fn a_repository_server_restarts_when_git_is_deleted_in_part() -> TestResult {
        for part in ["HEAD", "objects"] {
            repository_server_restarts_without(part).await?;
        }
        Ok(())
    }

    /// Serves a repository, moves `part` out of its `.git`, and requires a restart.
    async fn repository_server_restarts_without(part: &str) -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        crate::server::hermetic_workspace(&root, "")?;
        rift_history::fixture::init(&root);
        let serving = crate::repository::repository_serving(&root).ok_or("a repository")?;
        let elected = super::serve_repository_elected(
            serving,
            CancellationToken::new(),
            rift_index::WorkspaceIndexLimits::default(),
            TokenCheck::Required,
            crate::BuildCheckout::Unversioned,
        )
        .await?;
        keeps_serving(&elected).await;

        fs::rename(root.join(".git").join(part), root.join("aside"))?;
        restarts(elected).await
    }

    /// Windows keeps the folder of an open election file in place.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_server_restarts_when_its_state_directory_is_moved_away() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        crate::server::hermetic_workspace(root, "")?;
        let elected = serve_elected(root, CancellationToken::new()).await?;

        fs::rename(root.join(RIFT_STATE_DIRECTORY), root.join("aside"))?;
        restarts(elected).await
    }

    /// Some file systems give a file another identity over time. The server stays while a
    /// client that probes the election still reaches it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_server_that_clients_still_reach_outlives_another_file_identity() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        crate::server::hermetic_workspace(root, "")?;
        let shutdown = CancellationToken::new();
        let elected = serve_elected(root, shutdown.clone()).await?;

        let state_directory = root.join(RIFT_STATE_DIRECTORY);
        let other = state_directory.join("other.lock");
        let held = fs::File::create(&other)?;
        held.try_lock()?;
        fs::rename(&other, state_directory.join(SERVER_ELECTION_FILE_NAME))?;
        keeps_serving(&elected).await;

        shutdown.cancel();
        let (guard, _deadline, stopped) = elected.stopped(STOP_MAX).await;
        stopped?;
        drop(guard);
        Ok(())
    }

    /// #2083: accepted election following also covers a repository's shared state folder.
    #[cfg(unix)]
    #[test]
    fn replacing_repository_state_retires_only_the_previous_election() -> TestResult {
        let directory = tempfile::tempdir()?;
        let canonical = fs::canonicalize(directory.path())?;
        let root = canonical.as_path();
        rift_history::fixture::init(root);
        let state = crate::repository::serving_state_directory(root);
        assert_eq!(state, root.join(".git/.rift"));
        let earlier = Arc::new(super::claim_state_directory(&state)?);
        earlier.publish(&valid_document())?;
        let mut looks = super::ElectionLooks {
            root: root.to_path_buf(),
            missing_before: false,
            guard: Arc::downgrade(&earlier),
            token: valid_document().token,
            stop: CancellationToken::new(),
            moved_before: false,
            write_failed: false,
        };
        fs::rename(&state, root.join("retired-state"))?;
        assert_eq!(looks.look(), Some(false));
        // Every later client looks at the replacement election, also before the old stop.
        for _ in 0..3 {
            assert!(matches!(probe(root), ServerPresence::Absent));
        }
        let later = super::claim_state_directory(&state)?;
        let mut document = valid_document();
        document.token = "b".repeat(document.token.len());
        let (_listener, port) = answering_port()?;
        document.port = port;
        later.publish(&document)?;
        assert_eq!(looks.look(), Some(true));
        assert!(super::claim_state_directory(&state).is_err());
        drop(looks);
        drop(earlier);
        assert_eq!(
            super::published_document_in(&state).map_err(|_| "document")?,
            document
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_lost_elected_start_does_not_open_workspace_storage() -> TestResult {
        let directory = tempfile::tempdir()?;
        let _guard = claim(directory.path())?;
        let error = serve_elected(directory.path(), CancellationToken::new())
            .await
            .expect_err("a competing owner refuses the start");
        assert_eq!(error.slug(), errors::mcp::election_already_serving::SLUG);
        for name in ["index", "metrics"] {
            assert!(
                !directory.path().join(".rift").join(name).exists(),
                "{name}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn serve_elected_shuts_down_when_the_publish_fails() -> TestResult {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "")?;
        fs::create_dir_all(document_path(directory.path()))?;
        let shutdown = CancellationToken::new();
        let error = serve_elected(directory.path(), shutdown)
            .await
            .expect_err("publishing over a directory must fail the election");
        assert!(
            error
                .context()
                .any(|(key, value)| key == "operation" && value == "publish lock document")
        );
        Ok(())
    }

    #[tokio::test]
    async fn the_document_outlives_the_transport_stop_and_the_caller_retires_it() -> TestResult {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "")?;
        let shutdown = CancellationToken::new();
        let elected = serve_elected(directory.path(), shutdown.clone()).await?;
        let document = document_path(directory.path());
        assert!(
            document.is_file(),
            "a served election publishes its document"
        );

        shutdown.cancel();
        let (guard, _deadline, outcome) = elected.stopped(std::time::Duration::from_secs(8)).await;
        outcome.map_err(|error| format!("the transport must stop cleanly: {error:?}"))?;
        assert!(
            document.is_file(),
            "the document outlives the transport stop; only the caller retires it"
        );

        guard.retire();
        assert!(
            !document.exists(),
            "the caller's retire removes the document"
        );
        Ok(())
    }

    /// A held election whose document is absent logs the failed read once - the call,
    /// the OS error, the election state it paired with, and the path - however many
    /// probes repeat it. A read that succeeds logs nothing, and the next failure after
    /// it logs again.
    #[test]
    fn a_failed_document_read_is_recorded_once_per_change() -> TestResult {
        let directory = tempfile::tempdir()?;
        let guard = claim(directory.path())?;
        let mut document = valid_document();
        document.port = dead_port()?;
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let mut presences = Vec::new();
        let mut reported = None;
        for _ in 0..3 {
            let observation = super::observe(directory.path());
            observation.report_change(&mut reported);
            presences.push(observation.presence);
        }
        guard.publish(&document)?;
        super::observe(directory.path()).report_change(&mut reported);
        guard.retire();
        super::observe(directory.path()).report_change(&mut reported);
        drop(recorder);
        assert!(
            presences
                .iter()
                .all(|presence| matches!(presence, ServerPresence::Starting)),
            "{presences:?}"
        );
        let records = drain.queued_records();
        assert_eq!(records.len(), 2, "one record per change of failed reads");
        let record = &records[0];
        assert_eq!(record.level(), "info");
        assert_eq!(record.component(), "mcp");
        assert_eq!(record.message(), "election probe read failed");
        let fields: serde_json::Value = serde_json::from_str(record.fields())?;
        assert_eq!(fields["document_call"], "File::open");
        assert_eq!(fields["document_error_kind"], "NotFound");
        assert_eq!(fields["election"], "Held");
        assert_eq!(fields["presence"], "Starting");
        assert_eq!(
            fields["path"],
            document_path(directory.path()).display().to_string()
        );
        assert!(
            fields["document_raw_os_error"].is_string(),
            "the OS error code rides the record: {fields}"
        );
        assert!(fields.get("election_call").is_none(), "{fields}");
        assert_eq!(records[1].fields(), record.fields());
        Ok(())
    }
}

#[cfg(test)]
mod moved_root_tests {
    use super::*;

    /// #2079: two missing looks end a server outside Git, including a relative start.
    #[cfg(unix)]
    #[test]
    fn a_moved_root_ends_its_server_after_two_missing_looks()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().join("project");
        std::fs::create_dir(&root)?;
        let guard = Arc::new(claim(&root)?);
        let stop = CancellationToken::new();
        let mut looks = ElectionLooks {
            root: root.canonicalize()?,
            missing_before: false,
            guard: Arc::downgrade(&guard),
            token: String::new(),
            stop: stop.clone(),
            moved_before: false,
            write_failed: false,
        };
        assert_eq!(looks.look(), Some(false));
        std::fs::rename(&root, directory.path().join("moved"))?;
        assert_eq!(looks.look(), Some(false));
        assert!(!stop.is_cancelled());
        assert_eq!(looks.look(), Some(false));
        assert!(stop.is_cancelled());
        Ok(())
    }

    #[test]
    fn root_errors_interrupt_the_missing_sequence() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let guard = Arc::new(claim(directory.path())?);
        let mut looks = ElectionLooks {
            root: directory.path().to_path_buf(),
            missing_before: false,
            guard: Arc::downgrade(&guard),
            token: String::new(),
            stop: CancellationToken::new(),
            moved_before: false,
            write_failed: false,
        };
        for kind in [io::ErrorKind::PermissionDenied, io::ErrorKind::Other] {
            assert!(!looks.root_missing_twice(Err(io::ErrorKind::NotFound.into())));
            assert!(!looks.root_missing_twice(Err(kind.into())));
            assert!(!looks.root_missing_twice(Err(io::ErrorKind::NotFound.into())));
            assert!(!looks.root_missing_twice(Ok(())));
        }
        assert!(!looks.root_missing_twice(Err(io::ErrorKind::NotFound.into())));
        assert!(looks.root_missing_twice(Err(io::ErrorKind::NotFound.into())));
        Ok(())
    }
}
