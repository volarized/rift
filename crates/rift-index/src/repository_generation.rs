//! Immutable file generations shared by the checkouts of a Git repository.

mod baseline;
mod pinned;
mod read;
mod schema;
mod stage;
mod templates;
mod write;

use std::collections::BTreeMap;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use rift_core::{FileKey, ProjectPath, SourceVisibility};
use rift_error::RiftError;
use rift_protocol::identity::SymbolNamespace;
use rusqlite::{Connection, OptionalExtension as _, Row, params};

use crate::repository_content::{RepositoryContent, storage_error};
pub use crate::repository_lexical::{HistoryDeclaration, HistoryMatch};
pub use pinned::RepositoryRead;
pub(crate) use schema::{
    compact, compact_checkouts, initialize, prune_checkouts, release_unreferenced, retire,
};
pub(crate) use stage::{BusyWait, StagedGeneration};
pub(crate) use templates::CommitTemplates;
pub(crate) use write::CommitWindow;

/// Drive the same write on a caller that owns its thread. These futures
/// only suspend at explicit turn boundaries, never on an external event.
pub(crate) fn complete<T>(write: impl Future<Output = T>) -> T {
    let mut write = std::pin::pin!(write);
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    loop {
        if let std::task::Poll::Ready(result) = write.as_mut().poll(&mut cx) {
            return result;
        }
    }
}

/// One turn borrows the checkout until its pending save finishes. The
/// worker can move the future between threads when the caller can do so.
pub(crate) trait PendingSave {
    fn apply(&mut self) -> impl Future<Output = Result<bool, RiftError>> + '_;
}

/// A standalone history import has no checkout to write.
impl<F: FnMut() -> Result<bool, RiftError>> PendingSave for F {
    fn apply(&mut self) -> impl Future<Output = Result<bool, RiftError>> + '_ {
        std::future::ready(self())
    }
}

/// Give one pending save its own turn, then resume the background work.
pub(crate) async fn next_turn(save: &mut impl PendingSave) -> Result<(), RiftError> {
    tokio::task::yield_now().await;
    if save.apply().await? {
        tokio::task::yield_now().await;
    }
    Ok(())
}

/// The longest wait on another process that seeds commits or writes between two
/// transactions of a staged generation.
pub(crate) const LOCK_WAIT_MAX: Duration = Duration::from_secs(60);
/// The pause between two attempts of such a wait.
const POLL: Duration = Duration::from_millis(20);

fn stored_key(key: &FileKey) -> rusqlite::Result<String> {
    serde_json::to_string(key)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

fn read_key(row: &Row<'_>, column: usize) -> rusqlite::Result<FileKey> {
    let raw: String = row.get(column)?;
    serde_json::from_str(&raw).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            column,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

/// An immutable inventory with its public revision and captured Git commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenerationHead {
    /// Repository-local generation identifier.
    pub id: i64,
    /// Source tree revision supplied at publication.
    pub revision: String,
    /// Git commit captured beneath this inventory, when the checkout has one.
    pub commit: Option<String>,
}

/// Content identities of one admitted path. Inventory reads load these columns alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenerationEntry {
    /// The key that names the source: the file identity its read or its commit recorded.
    pub file_key: FileKey,
    /// Length of the original source, in bytes.
    pub bytes: usize,
    /// Executable state of the admitted path.
    pub executable: bool,
    /// Whether the path carries a lexical projection.
    pub lexical: bool,
    /// File classification and framework inputs used to derive the lexical payload.
    pub lexical_context: Option<String>,
    /// Whether the path carries semantic replay facts.
    pub semantic: bool,
}

/// Bounds a repository generation's lexical projections are derived and published under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepositoryLexicalBounds {
    /// Content bytes one lexical unit may carry before it is left out.
    pub unit_bytes_max: usize,
}

/// The worker capacity a publication computes under, held only while it computes.
///
/// A publication waits for the database's write turn as long as another one writes. It
/// gives the capacity back before that wait and takes it again before it derives more, so
/// waiting publications leave the workers to the work that can run.
pub trait WorkCapacity: std::fmt::Debug + Send + Sync {
    /// Gives the capacity back. Without it held, nothing changes.
    fn give_back(&self);

    /// Waits for the capacity on the calling blocking thread. With it held, answers at once.
    ///
    /// # Errors
    /// Returns an error when the wait is cancelled or no capacity comes back.
    fn take(&self) -> Result<(), RiftError>;

    /// Transfer the current worker and room for one more group to a scoped
    /// projection. The writer must never wait for either. Dropping the guard
    /// on the worker gives both back, independently of the database turn.
    fn lend_projection(&self, _bytes: usize) -> Option<(&rayon::ThreadPool, Box<dyn Send>)> {
        None
    }

    /// Run the next poll on the shared workers. The following poll resumes the writer.
    fn start_compute(&self) {}
}

/// Borrow the batch's inputs on the shared CPU pool. Standalone callers drive
/// the same operation on their own thread. No lock guard crosses either yield.
pub(crate) async fn compute<T>(
    capacity: Option<&Arc<dyn WorkCapacity>>,
    work: impl FnOnce() -> Result<T, RiftError>,
) -> Result<T, RiftError> {
    on_workers(capacity).await;
    let answer = work();
    resume_writer(capacity).await;
    answer
}

pub(crate) async fn on_workers(capacity: Option<&Arc<dyn WorkCapacity>>) {
    if let Some(capacity) = capacity {
        capacity.start_compute();
        tokio::task::yield_now().await;
    }
}

pub(crate) async fn resume_writer(capacity: Option<&Arc<dyn WorkCapacity>>) {
    if capacity.is_some() {
        tokio::task::yield_now().await;
    }
}

/// Edits queued behind a staged checkout write.
pub trait PublicationEdits: std::fmt::Debug + Sync {
    /// Wake searches after all rows of one edit have committed.
    fn visible(&self) {}

    /// Takes the paths changed since the last replacement on this checkout commit.
    fn pending(
        &self,
        revision: &crate::WorkspaceRevision,
        commit: Option<&str>,
    ) -> Option<(
        Arc<crate::WorkspaceIndex>,
        std::collections::BTreeSet<ProjectPath>,
    )>;
}

/// Which `HEAD` belongs to the files being published.
#[derive(Debug)]
pub enum CheckoutHead {
    /// Resolve `HEAD` when the writer opens the repository.
    Current,
    /// The commit at capture, including a checkout with no commit yet.
    Captured(Option<String>),
}

/// What a publication derives its lexical projections with.
#[derive(Debug, Clone, Copy, Default)]
pub struct PublicationWork<'a> {
    /// The pool projections are derived on; the caller's own Rayon context without one.
    pub pool: Option<&'a rayon::ThreadPool>,
    /// The capacity the publication holds when it starts, when the caller bounds one.
    pub capacity: Option<&'a Arc<dyn WorkCapacity>>,
    /// Bounds one transaction of the write.
    pub transaction: TransactionBounds,
    /// Edits that can take the next transaction of a staged write.
    pub edits: Option<&'a dyn PublicationEdits>,
}

/// Bounds one transaction of a generation's write. One file's rows always share a
/// transaction, so a file past either bound takes one of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransactionBounds {
    /// Lexical units one transaction writes, at most. A path without units counts as one.
    pub units_max: usize,
    /// Source bytes one transaction writes, at most.
    pub bytes_max: usize,
}

impl Default for TransactionBounds {
    /// Bounds that never split a write.
    fn default() -> Self {
        Self {
            units_max: usize::MAX,
            bytes_max: usize::MAX,
        }
    }
}

impl TransactionBounds {
    /// Splits `items` in order into runs whose summed `(units, bytes)` keep both bounds.
    /// Answers at least one run, so a write without a change stays one transaction.
    pub(crate) fn runs<Item>(
        self,
        items: Vec<Item>,
        cost: impl Fn(&Item) -> (usize, usize),
    ) -> impl Iterator<Item = Vec<Item>> {
        // Keep only the current run. Under pressure each file gets a run of
        // its own, so preparing every vector up front duplicates the delta.
        let mut items = items
            .into_iter()
            .map(move |item| (cost(&item), item))
            .peekable();
        let mut first = true;
        std::iter::from_fn(move || {
            if !first && items.peek().is_none() {
                return None;
            }
            first = false;
            let mut run = Vec::new();
            let (mut units, mut bytes) = (0usize, 0usize);
            while let Some(((more_units, more_bytes), _)) = items.peek() {
                units = units.saturating_add(*more_units);
                bytes = bytes.saturating_add(*more_bytes);
                if !run.is_empty() && (units > self.units_max || bytes > self.bytes_max) {
                    break;
                }
                run.push(items.next().expect("peeked item").1);
            }
            Some(run)
        })
    }
}

/// The lexical rows of one path, as the publication that writes them takes them.
#[derive(Debug, Clone, Copy)]
pub enum LexicalRows<'a> {
    /// Encoded rows.
    Encoded(&'a [u8]),
    /// The rows of a large file as they were derived: an edit writes few of them, so encoding
    /// all of them only to decode them again is work without a use.
    Derived(DerivedRecords<'a>),
}

/// The lexical records derived for one path.
#[derive(Debug, Clone, Copy)]
pub struct DerivedRecords<'a>(pub(crate) &'a [crate::lexical::LexicalDocumentRecord]);

/// Captured source and derived projections for one added or replaced path.
#[derive(Debug, Clone)]
pub struct GenerationFile<'a> {
    /// Original UTF-8 text.
    pub source: &'a str,
    /// The key that names `source`: the file identity its read or its commit recorded.
    pub source_key: FileKey,
    /// Executable state at capture.
    pub executable: bool,
    /// Whether this file is an Angular template in the tree that holds it.
    pub angular: bool,
    /// Lexical facts under this view's policy.
    pub lexical: Option<LexicalRows<'a>>,
    /// File classification and framework inputs for these lexical facts.
    pub lexical_context: Option<String>,
    /// Encoded semantic facts under this view's policy.
    pub semantic: Option<(&'a rift_analysis::StaticReplayContext, &'a [u8])>,
}

impl<'a> GenerationFile<'a> {
    /// Source text under its key and executable state, with no derived facts.
    #[must_use]
    pub const fn source(source: &'a str, source_key: FileKey, executable: bool) -> Self {
        Self {
            source,
            source_key,
            executable,
            angular: false,
            lexical: None,
            lexical_context: None,
            semantic: None,
        }
    }
}

/// One committed file version a retained commit holds with no lexical rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryGap {
    /// Path of the version.
    pub path: ProjectPath,
    /// Committed text.
    pub source: String,
    /// The key the commit recorded for `source`.
    pub source_key: FileKey,
    /// Whether this version is an Angular template.
    pub angular: bool,
    /// Executable state in the commit.
    pub executable: bool,
}

/// One committed file version of a retained commit that holds no lexical rows yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnfilledVersion {
    /// The retained commit's generation.
    pub generation: i64,
    /// Path of the version.
    pub path: String,
    /// The key the commit recorded for the version's text.
    pub source: FileKey,
    /// Whether this version is an Angular template.
    pub angular: bool,
    /// Byte length of the version's text.
    pub bytes: usize,
}

/// Bytes restored for one path in one generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredFile {
    /// Source text.
    pub source: String,
    /// Executable state.
    pub executable: bool,
    /// Whether the path carries a lexical projection.
    pub lexical: bool,
    /// Derived semantic facts.
    pub semantic: Option<Vec<u8>>,
}

/// One path's full replacement or removal relative to a parent generation.
#[derive(Debug, Clone)]
pub struct GenerationChange<'a> {
    /// Path within the served project.
    pub path: &'a ProjectPath,
    /// A missing file removes the path from this generation.
    pub file: Option<GenerationFile<'a>>,
}

/// Result of publishing a checkout against an expected head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublishResult {
    /// The write committed or the same write was already current.
    Published(GenerationHead),
    /// Another publication advanced this checkout first.
    Conflict,
}

/// The Git paths and checkout identity retained when a workspace is admitted.
#[derive(Debug)]
pub struct Location {
    pub(crate) reads_history: bool,
    common: Arc<Path>,
    directory: PathBuf,
    relative: PathBuf,
    linked: Option<(same_file::Handle, Vec<u8>)>,
}

impl Location {
    /// Retains a linked worktree's private directory without writing to it.
    ///
    /// # Errors
    /// Returns a storage error if the directory disappeared during discovery.
    pub fn new(repo: &rift_history::Repository) -> Result<Self, RiftError> {
        let directory = repo.administrative_directory();
        let linked = (directory != repo.common_directory())
            .then(|| linked_registration(directory))
            .transpose()
            .map_err(|error| storage_error(directory, "identify linked worktree", error))?;
        Ok(Self {
            reads_history: repo.require_history().is_ok(),
            common: Arc::from(repo.common_directory()),
            directory: directory.to_owned(),
            relative: repo
                .root()
                .strip_prefix(repo.worktree_root())
                .map_err(|error| storage_error(directory, "locate worktree project", error))?
                .to_owned(),
            linked,
        })
    }

    /// The linked checkout's registration in the repository index.
    #[must_use]
    pub fn linked_registration(&self) -> Option<&[u8]> {
        self.linked.as_ref().map(|(_, id)| id.as_slice())
    }

    /// The common directory that owns the index.
    #[must_use]
    pub fn common_directory(&self) -> &Path {
        &self.common
    }

    /// The shared index of the admitted repository.
    #[must_use]
    pub fn index_path(&self) -> PathBuf {
        RepositoryContent::path(&self.common)
    }

    /// Whether Git still has the same private directory at this name.
    #[must_use]
    pub fn current(&self) -> bool {
        self.linked.as_ref().is_none_or(|(held, _)| {
            same_file::Handle::from_path(&self.directory).is_ok_and(|now| now == *held)
        })
    }

    /// The state of a project in a linked worktree, outside both removable directories.
    #[must_use]
    pub fn linked_state(&self, project: &Path) -> Option<PathBuf> {
        let (_, id) = self.linked.as_ref()?;
        Some(
            self.common
                .join(rift_core::constants::RIFT_STATE_DIRECTORY)
                .join("linked")
                .join(self.directory.file_name()?)
                .join(format!(
                    "{:032x}-{:032x}",
                    first_128_bits(id),
                    project_key(project)
                )),
        )
    }
}

/// The file number and timestamp of the registered checkout at this admin path.
///
/// # Errors
/// Returns an error when the directory or its identity cannot be read.
pub fn linked_numbers(directory: &Path) -> io::Result<u128> {
    linked_registration(directory).map(|(_, id)| first_128_bits(&id))
}

fn first_128_bits(id: &[u8]) -> u128 {
    u128::from_be_bytes(id[..16].try_into().expect("at least 128 bits"))
}

// The directory's mtime moves during ordinary Git operations. Where birth time
// is unavailable, Git creates commondir once for each new registration.
fn linked_registration(directory: &Path) -> io::Result<(same_file::Handle, Vec<u8>)> {
    let handle = same_file::Handle::from_path(directory)?;
    let created = handle
        .as_file()
        .metadata()?
        .created()
        .or_else(|_| directory.join("commondir").metadata()?.modified())?;
    #[cfg(unix)]
    let file = (handle.dev(), handle.ino());
    #[cfg(windows)]
    let file = {
        let info = winapi_util::file::information(handle.as_file())?;
        (info.volume_serial_number(), info.file_index())
    };
    Ok((handle, linked_id(file, directory, created)?))
}

// A mount can have a different device number after a restart. Only the live
// handle comparison needs it. Store the two numbers and Git's name verbatim.
fn linked_id(
    (_device, number): (u64, u64),
    directory: &Path,
    created: std::time::SystemTime,
) -> io::Result<Vec<u8>> {
    let nanos = created
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_nanos();
    let name = directory
        .file_name()
        .ok_or_else(|| io::Error::other("missing worktree name"))?;
    let mut id = number.to_be_bytes().to_vec();
    id.extend(
        u64::try_from(nanos)
            .map_err(io::Error::other)?
            .to_be_bytes(),
    );
    id.extend(native_bytes(name));
    Ok(id)
}

#[cfg(unix)]
fn native_bytes(name: &std::ffi::OsStr) -> &[u8] {
    use std::os::unix::ffi::OsStrExt as _;
    name.as_bytes()
}

#[cfg(windows)]
fn native_bytes(name: &std::ffi::OsStr) -> Vec<u8> {
    use std::os::windows::ffi::OsStrExt as _;
    name.encode_wide().flat_map(u16::to_le_bytes).collect()
}

// Bound a potentially long canonical path to one case-insensitive component.
fn project_key(project: &Path) -> u128 {
    use sha2::{Digest as _, Sha256};
    first_128_bits(&Sha256::digest(native_bytes(project.as_os_str())))
}

/// The registration numbers in a linked project directory name.
#[must_use]
pub fn linked_store_key(name: &std::ffi::OsStr) -> Option<u128> {
    let (key, path) = name.to_str()?.split_once('-')?;
    if [key, path].iter().all(|part| {
        part.len() == 32
            && part
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    }) {
        u128::from_str_radix(key, 16).ok()
    } else {
        None
    }
}

/// Lease the linked project's store, including a named owner's files, against
/// collection. Readers never create the store. Other workspaces need no lease.
///
/// # Errors
/// Returns an error when the store is being collected or the lease cannot be opened.
pub fn lease_linked_store(state: &Path, create: bool) -> io::Result<Option<Arc<std::fs::File>>> {
    let Some(store) = state.ancestors().take(2).find(|path| {
        path.file_name().and_then(linked_store_key).is_some()
            && path
                .parent()
                .and_then(Path::parent)
                .is_some_and(|parent| parent.ends_with(".rift/linked"))
    }) else {
        return Ok(None);
    };
    if create {
        std::fs::create_dir_all(store)?;
    }
    let path = store.join("active");
    match path.symlink_metadata() {
        Ok(meta) if !meta.is_file() => return Err(io::Error::other("invalid linked store lease")),
        Err(error) if error.kind() == io::ErrorKind::NotFound && !create => return Ok(None),
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let file = std::fs::File::options()
        .read(true)
        .write(create)
        .create(create)
        .truncate(false)
        .open(&path)?;
    file.try_lock_shared()?;
    // The collector may have unlinked the file between our open and lock.
    if same_file::Handle::from_file(file.try_clone()?)? != same_file::Handle::from_path(&path)? {
        return Err(io::Error::other("linked store changed while opening"));
    }
    Ok(Some(Arc::new(file)))
}

/// Names the files a source policy admits of a commit.
///
/// A commit holds no ignored file to hide, so `respect_gitignore` decides nothing here.
pub(crate) fn commit_selection(visibility: &SourceVisibility) -> Arc<str> {
    serde_json::json!([
        visibility.include(),
        visibility.exclude(),
        visibility.force_include(),
    ])
    .to_string()
    .into()
}

/// A checkout and local owner under one index policy. Commits are shared across
/// checkout registrations for the same owner, project prefix, policy and source selection.
///
/// The policy names what a file's rows are derived under. The source selection decides
/// which files a generation holds and no row of them: a checkout compares its files with
/// the generation it replaces, and a commit, which is written once, is kept per selection.
#[derive(Debug, Clone)]
pub struct RepositoryView {
    store: Arc<RepositoryContent>,
    /// Counts each path a publication writes rows for under one step, when set.
    files: Option<(Arc<crate::FileProgress>, crate::WriteStep)>,
    /// Given back before a wait for the database's write turn, when set.
    pub(crate) capacity: Option<Arc<dyn WorkCapacity>>,
    common: Arc<Path>,
    scope: Arc<[u8]>,
    selection: Arc<str>,
    registration: Vec<u8>,
    contexts: Arc<Mutex<BTreeMap<usize, ContextRow>>>,
}

#[derive(Debug)]
struct ContextRow {
    context: Weak<rift_analysis::StaticReplayContext>,
    id: Option<i64>,
}

impl RepositoryView {
    #[cfg(test)]
    pub(crate) fn wait_for_folds(&self) {
        self.store.folds.wait();
    }

    pub(crate) fn open(
        store: Arc<RepositoryContent>,
        location: &Location,
        owner: &SymbolNamespace,
        policy: &str,
    ) -> Result<Self, RiftError> {
        if !owner.is_local() || policy.is_empty() {
            return Err(storage_error(
                &store.path,
                "open generation",
                "expected a local owner and nonempty policy",
            ));
        }
        owner
            .validate()
            .map_err(|error| storage_error(&store.path, "open generation", format!("{error:?}")))?;
        let owner = serde_json::to_vec(owner)
            .map_err(|error| storage_error(&store.path, "open generation", error))?;
        let mut scope = Vec::new();
        field(&mut scope, store.analyzer.as_str().as_bytes());
        field(&mut scope, location.relative.as_os_str().as_encoded_bytes());
        field(&mut scope, &owner);
        field(&mut scope, policy.as_bytes());
        let registration = match location.linked_registration() {
            Some(id) => id.to_vec(),
            None => registration(&location.common, &store)?.to_vec(),
        };
        Ok(Self {
            store,
            files: None,
            capacity: None,
            common: Arc::clone(&location.common),
            scope: scope.into(),
            selection: commit_selection(&SourceVisibility::default()),
            registration,
            contexts: Arc::default(),
        })
    }

    /// This view with each path a publication writes rows for counted in `files` under
    /// `step`.
    #[must_use]
    pub fn with_files(&self, files: Arc<crate::FileProgress>, step: crate::WriteStep) -> Self {
        Self {
            files: Some((files, step)),
            ..self.clone()
        }
    }

    /// This view over the commits retained with the files `visibility` admits. A view that
    /// names no source policy reads those of the default one.
    #[must_use]
    pub fn selecting(&self, visibility: &SourceVisibility) -> Self {
        Self {
            selection: commit_selection(visibility),
            ..self.clone()
        }
    }

    /// This view with `capacity` given back before every wait for the write turn.
    #[must_use]
    pub fn with_capacity(&self, capacity: Arc<dyn WorkCapacity>) -> Self {
        Self {
            capacity: Some(capacity),
            ..self.clone()
        }
    }

    /// Waits for the database's write turn, with no worker capacity held.
    fn write_turn(&self) -> tokio::sync::MutexGuard<'_, ()> {
        if let Some(capacity) = &self.capacity {
            capacity.give_back();
        }
        let _waiting = crate::compaction::Waiting::new(&self.store.writer);
        self.store.writer.blocking_lock()
    }

    /// The count each path a publication writes rows for is added to, and its step.
    pub(crate) fn files(&self) -> Option<(&crate::FileProgress, crate::WriteStep)> {
        self.files.as_ref().map(|(files, step)| (&**files, *step))
    }

    /// Serializes default-branch window selection and retention across this scope's worktrees.
    /// The file is retained after unlocking so every process contends for the same inode.
    #[cfg(test)]
    pub(crate) fn claim_commit_seed(
        &self,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<std::fs::File, RiftError> {
        complete(self.claim_seed(cancelled, &mut || Ok(false)))
    }

    pub(crate) async fn claim_seed(
        &self,
        cancelled: impl Fn() -> bool,
        between: &mut impl PendingSave,
    ) -> Result<std::fs::File, RiftError> {
        use std::fs::{File, TryLockError};
        use std::time::Instant;

        let scope = self.seed_scope(&BusyWait::new(&cancelled))?;
        let path = self
            .store
            .path
            .with_file_name(format!("commit-seed-{scope}.lock"));
        let fail = |cause| storage_error(&path, "lock repository commit seed", cause);
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(fail)?;
        let start = Instant::now();
        loop {
            if cancelled() {
                return rift_error::errors::index::workspace_cancelled().fail();
            }
            match file.try_lock() {
                Ok(()) => return Ok(file),
                Err(TryLockError::Error(error)) => return Err(fail(error)),
                Err(TryLockError::WouldBlock) => {
                    let remaining = LOCK_WAIT_MAX.saturating_sub(start.elapsed());
                    if remaining.is_zero() {
                        return Err(fail(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "another worktree still holds the commit seed",
                        )));
                    }
                    std::thread::sleep(POLL.min(remaining));
                    // A different checkout holding this lock can need our only worker.
                    next_turn(between).await?;
                }
            }
        }
    }

    fn seed_scope(&self, wait: &BusyWait<'_>) -> Result<i64, RiftError> {
        self.transaction("record commit seed scope", wait, |tx| {
            tx.execute(
                "INSERT INTO repo_seed_scopes(inputs) VALUES(?1) ON CONFLICT(inputs) DO NOTHING",
                [self.scope.as_ref()],
            )?;
            tx.query_row(
                "SELECT id FROM repo_seed_scopes WHERE inputs=?1",
                [self.scope.as_ref()],
                |row| row.get(0),
            )
        })
    }

    /// Returns the current generation of this checkout.
    ///
    /// # Errors
    /// Returns a database error if the head cannot be read.
    pub fn head(&self) -> Result<Option<GenerationHead>, RiftError> {
        self.read("read checkout generation", |connection| {
            self.current(connection)
        })
    }

    pub(crate) fn has_generation(&self, id: i64) -> Result<bool, RiftError> {
        self.read("check generation ancestry", |connection| {
            self.base_exists(connection, id)
        })
    }

    /// Finds a staged checkout at this exact source inventory within the same project and policy.
    /// Removed Git worktrees and this checkout's own head are excluded.
    ///
    /// # Errors
    /// Returns an error if checkout registrations or the repository index cannot be read.
    pub fn matching_checkout(&self, revision: &str) -> Result<Option<GenerationHead>, RiftError> {
        self.staged_checkout(Some(revision), None, None)
    }

    /// Finds a staged base for a new checkout. The current Git commit takes precedence,
    /// followed by the current default-branch commit and then the latest live generation.
    /// The caller compares the selected base's complete inventory with the new checkout.
    ///
    /// # Errors
    /// Returns an error if checkout registrations or the repository index cannot be read.
    pub fn checkout_parent(
        &self,
        commit: Option<&str>,
        default_commit: Option<&str>,
    ) -> Result<Option<GenerationHead>, RiftError> {
        self.staged_checkout(None, commit, default_commit)
    }

    fn staged_checkout(
        &self,
        revision: Option<&str>,
        commit: Option<&str>,
        default_commit: Option<&str>,
    ) -> Result<Option<GenerationHead>, RiftError> {
        self.read("find staged checkout generation", |db| {
            let mut query = db.prepare(
                "SELECT g.id,g.revision,g.git_commit,v.registration FROM repo_views v
                 JOIN repo_generations g ON g.id=v.generation
                 JOIN repo_lexical_ready ready ON ready.generation=g.id
                 WHERE v.scope=?1 AND v.registration!=?2 AND (?3 IS NULL OR g.revision=?3)
                 ORDER BY (g.git_commit=?4) DESC,(g.git_commit=?5) DESC,g.id DESC",
            )?;
            let mut rows = query.query(params![
                self.scope,
                self.registration,
                revision,
                commit,
                default_commit
            ])?;
            let Some(mut row) = rows.next()? else {
                return Ok(None);
            };
            let live = schema::registrations(&self.common)
                .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
            loop {
                if live.contains(&row.get::<_, Vec<u8>>(3)?) {
                    return head(row).map(Some);
                }
                let Some(next) = rows.next()? else {
                    return Ok(None);
                };
                row = next;
            }
        })
    }

    /// Returns the generation of a retained Git commit.
    ///
    /// # Errors
    /// Returns a database error if the commit cannot be read.
    pub fn commit(&self, oid: &str) -> Result<Option<GenerationHead>, RiftError> {
        self.read("read commit generation", |connection| {
            Ok(self.committed(connection, oid)?.map(|(head, _)| head))
        })
    }

    /// The first-parent position of a retained commit of this scope.
    ///
    /// # Errors
    /// Returns a storage error if the commit cannot be read.
    pub fn commit_position(&self, oid: &str) -> Result<Option<i64>, RiftError> {
        self.read("read commit position", |db| {
            db.query_row(
                "SELECT position FROM repo_commits WHERE scope=?1 AND selection=?2 AND oid=?3",
                params![self.scope.as_ref(), self.selection, oid],
                |row| row.get(0),
            )
            .optional()
        })
    }

    /// Whether commits are retained under other source selections and none under this one.
    pub(crate) fn retains_other_selections_alone(&self) -> Result<bool, RiftError> {
        self.read("read retained source selections", |db| {
            db.query_row(
                "SELECT EXISTS(SELECT 1 FROM repo_commits WHERE scope=?1)
                    AND NOT EXISTS(SELECT 1 FROM repo_commits WHERE scope=?1 AND selection=?2)",
                params![self.scope.as_ref(), self.selection],
                |row| row.get(0),
            )
        })
    }

    fn current(&self, db: &Connection) -> rusqlite::Result<Option<GenerationHead>> {
        db.query_row(
            "SELECT g.id,g.revision,g.git_commit FROM repo_views v
            JOIN repo_generations g ON g.id=v.generation WHERE v.scope=?1 AND v.registration=?2",
            params![self.scope.as_ref(), self.registration],
            head,
        )
        .optional()
    }

    fn committed(
        &self,
        db: &Connection,
        oid: &str,
    ) -> rusqlite::Result<Option<(GenerationHead, Option<i64>)>> {
        db.query_row(
            "SELECT g.id,g.revision,g.git_commit,g.parent FROM repo_commits c
            JOIN repo_generations g ON g.id=c.generation
            WHERE c.scope=?1 AND c.selection=?2 AND c.oid=?3",
            params![self.scope.as_ref(), self.selection, oid],
            |row| Ok((head(row)?, row.get(3)?)),
        )
        .optional()
    }

    pub(crate) fn read<T>(
        &self,
        operation: &'static str,
        read: impl FnOnce(&mut Connection) -> rusqlite::Result<T>,
    ) -> Result<T, RiftError> {
        read(
            &mut self
                .store
                .reader
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        )
        .map_err(|error| storage_error(&self.store.path, operation, error))
    }
}

fn head(row: &Row<'_>) -> rusqlite::Result<GenerationHead> {
    Ok(GenerationHead {
        id: row.get(0)?,
        revision: row.get(1)?,
        commit: row.get(2)?,
    })
}

fn field(key: &mut Vec<u8>, bytes: &[u8]) {
    key.extend_from_slice(
        &u64::try_from(bytes.len())
            .expect("byte length fits u64")
            .to_le_bytes(),
    );
    key.extend_from_slice(bytes);
}

fn read_registration(path: &Path) -> io::Result<[u8; 16]> {
    let mut file = std::fs::File::open(path)?;
    let mut bytes = [0; 16];
    file.read_exact(&mut bytes)?;
    if file.read(&mut [0])? != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid worktree identifier",
        ));
    }
    Ok(bytes)
}

fn registration(directory: &Path, store: &RepositoryContent) -> Result<[u8; 16], RiftError> {
    let path = directory.join("rift-worktree-id");
    match read_registration(&path) {
        Ok(id) => return Ok(id),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(storage_error(&path, "read worktree registration", error)),
    }
    let id: [u8; 16] = store
        .reader
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .query_row("SELECT randomblob(16)", [], |row| row.get(0))
        .map_err(|error| storage_error(&path, "create worktree identifier", error))?;
    let install = || -> io::Result<[u8; 16]> {
        let mut temp = tempfile::NamedTempFile::new_in(directory)?;
        temp.write_all(&id)?;
        temp.as_file().sync_all()?;
        match temp.persist_noclobber(&path) {
            Ok(_) => Ok(id),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                read_registration(&path)
            }
            Err(error) => Err(error.error),
        }
    };
    install().map_err(|error| storage_error(&path, "register worktree", error))
}

#[cfg(test)]
mod tests;
