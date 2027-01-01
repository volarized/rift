//! Immutable file generations shared by the checkouts of a Git repository.

mod pinned;
mod read;
mod schema;
mod stage;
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

/// The longest wait on another process that seeds commits or writes between two
/// transactions of a staged generation.
const LOCK_WAIT_MAX: Duration = Duration::from_secs(60);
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
}

/// Edits queued behind a staged checkout write.
pub trait PublicationEdits: std::fmt::Debug + Sync {
    /// Wake searches after all rows of one edit have committed.
    fn visible(&self) {}

    /// Returns the newest publication and all paths changed since the write started.
    fn pending(
        &self,
        revision: &crate::WorkspaceRevision,
    ) -> Option<(
        Arc<crate::WorkspaceIndex>,
        std::collections::BTreeSet<ProjectPath>,
    )>;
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

#[derive(Debug)]
pub(crate) struct Location {
    common: Arc<Path>,
    directory: PathBuf,
    relative: PathBuf,
}

impl Location {
    pub(crate) fn new(repo: &rift_history::Repository) -> Self {
        Self {
            common: Arc::from(repo.common_directory()),
            directory: repo.administrative_directory().to_owned(),
            relative: repo
                .root()
                .strip_prefix(repo.worktree_root())
                .expect("repository discovery established the worktree root")
                .to_owned(),
        }
    }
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
    capacity: Option<Arc<dyn WorkCapacity>>,
    common: Arc<Path>,
    scope: Arc<[u8]>,
    selection: Arc<str>,
    registration: [u8; 16],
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
        let registration = registration(&location.directory, &store)?;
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
    pub(crate) fn claim_commit_seed(
        &self,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<std::fs::File, RiftError> {
        use std::fs::{File, TryLockError};
        use std::time::Instant;

        let scope = self.seed_scope()?;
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
                }
            }
        }
    }

    fn seed_scope(&self) -> Result<i64, RiftError> {
        // The seed lock is waited for after this turn, so that wait holds no capacity either.
        let _turn = self.write_turn();
        let mut connection = crate::repository_content::open_connection(&self.store.path, false)
            .map_err(|error| storage_error(&self.store.path, "open commit seed scope", error))?;
        let mut allocate = || -> rusqlite::Result<i64> {
            let tx =
                connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            tx.execute(
                "INSERT INTO repo_seed_scopes(inputs) VALUES(?1) ON CONFLICT(inputs) DO NOTHING",
                [self.scope.as_ref()],
            )?;
            let id = tx.query_row(
                "SELECT id FROM repo_seed_scopes WHERE inputs=?1",
                [self.scope.as_ref()],
                |row| row.get(0),
            )?;
            tx.commit()?;
            Ok(id)
        };
        allocate()
            .map_err(|error| storage_error(&self.store.path, "record commit seed scope", error))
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
                if live.contains(&row.get::<_, [u8; 16]>(3)?) {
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
            self.committed(connection, oid)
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

    fn committed(&self, db: &Connection, oid: &str) -> rusqlite::Result<Option<GenerationHead>> {
        db.query_row(
            "SELECT g.id,g.revision,g.git_commit FROM repo_commits c
            JOIN repo_generations g ON g.id=c.generation
            WHERE c.scope=?1 AND c.selection=?2 AND c.oid=?3",
            params![self.scope.as_ref(), self.selection, oid],
            head,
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
