//! The serving process's handles on the workspace's databases below `.rift`.
//!
//! Each workspace has a metrics database for its own log records. Git
//! worktrees share the index in their common Git directory. An unversioned workspace
//! keeps its index at `.rift/index`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use rift_core::constants::{METRICS_DATABASE_FILE_NAME, RIFT_STATE_DIRECTORY, VCS_IGNORE_FILE};
use rift_index::{DatabaseName, DatabasePool, WorkspaceDatabase};
use rift_tracing::{LogReader, LogStore};
use tokio::io::AsyncWriteExt as _;

/// Time to close storage after the server refused a workspace.
pub(crate) const REFUSAL_CLOSE_BOUND: std::time::Duration = std::time::Duration::from_secs(30);

pub(crate) mod linked_logs;
pub(crate) mod owner;
pub(crate) mod refusal;
pub use owner::workspace_state_directory;
pub use refusal::request_storage_refusal;

/// The index pools shared by the workspaces one repository server serves.
#[derive(Debug, Default)]
pub(crate) struct RepositoryDatabases {
    databases: tokio::sync::Mutex<BTreeMap<PathBuf, RepositoryDatabase>>,
}

#[derive(Debug)]
struct RepositoryDatabase {
    database: Weak<WorkspaceDatabase>,
    workspaces: BTreeMap<PathBuf, Weak<()>>,
    elections: BTreeMap<PathBuf, Weak<crate::ElectionGuard>>,
    closing_owner: Arc<std::sync::Mutex<Option<Arc<crate::ElectionGuard>>>>,
    closing: bool,
}

impl RepositoryDatabases {
    async fn open(
        &self,
        root: &Path,
        path: &Path,
        election: &Arc<crate::ElectionGuard>,
    ) -> Result<(Arc<WorkspaceDatabase>, Arc<()>), rift_error::RiftError> {
        let mut databases = self.databases.lock().await;
        let user = Arc::new(());
        if let Some(shared) = databases.get_mut(path)
            && let Some(database) = shared.database.upgrade()
        {
            if !shared.closing {
                shared
                    .workspaces
                    .insert(root.to_path_buf(), Arc::downgrade(&user));
                shared
                    .elections
                    .insert(root.to_path_buf(), Arc::downgrade(election));
                return Ok((database, user));
            }
            // A cancelled last stop may have queued the worker's close already.
            let deadline = tokio::time::Instant::now()
                + std::time::Duration::from_millis(u64::from(
                    configured_pool(root).busy_timeout_ms(),
                ));
            database.shutdown(deadline).await?;
        }
        // The worker retains the opening election through cancellation. While serving,
        // the pool holds no one workspace's election; its last close supplies an owner.
        let closing_owner = Arc::new(std::sync::Mutex::new(Some(Arc::clone(election))));
        let worker_owner = Arc::clone(&closing_owner);
        let database = WorkspaceDatabase::open_with_owner(
            path,
            DatabaseName::Index,
            configured_pool(root),
            Some(worker_owner),
        )
        .await?;
        closing_owner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        databases.insert(
            path.to_path_buf(),
            RepositoryDatabase {
                database: Arc::downgrade(&database),
                workspaces: BTreeMap::from([(root.to_path_buf(), Arc::downgrade(&user))]),
                elections: BTreeMap::from([(root.to_path_buf(), Arc::downgrade(election))]),
                closing_owner,
                closing: false,
            },
        );
        Ok((database, user))
    }

    /// Releases one workspace's pool, closing it when its last workspace stops.
    pub(crate) async fn release(
        &self,
        root: &Path,
        database: &Arc<WorkspaceDatabase>,
        registration: Option<&Arc<()>>,
        deadline: tokio::time::Instant,
    ) -> Result<(), rift_error::RiftError> {
        let mut databases = self.databases.lock().await;
        let Some((path, shared)) = databases.iter_mut().find(|(_, shared)| {
            shared.database.ptr_eq(&Arc::downgrade(database))
                && shared.workspaces.contains_key(root)
        }) else {
            return Ok(());
        };
        if let Some(registration) = registration
            && shared
                .workspaces
                .get(root)
                .is_some_and(|user| !user.ptr_eq(&Arc::downgrade(registration)))
        {
            return Ok(());
        }
        shared.workspaces.retain(|_, user| user.strong_count() > 0);
        if shared.workspaces.len() > 1 {
            shared.workspaces.remove(root);
            shared.elections.remove(root);
            return Ok(());
        }
        // Keep the entry locked until close completes: a new workspace must open a new
        // pool, rather than take a clone of the pool that is closing.
        shared.closing = true;
        *shared
            .closing_owner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            shared.elections.get(root).and_then(Weak::upgrade);
        database.shutdown(deadline).await?;
        // The worker has its own owner clone until it exits, including after a deadline.
        // Leave no additional election owner in the registry.
        let path = path.clone();
        databases.remove(&path);
        Ok(())
    }
}

/// One serving process's storage handles for a workspace.
#[derive(Clone, Debug)]
pub struct WorkspaceStorage {
    pub(crate) identity: Arc<WorkspaceIdentity>,
    owner: rift_protocol::identity::SymbolNamespace,
    database: Arc<WorkspaceDatabase>,
    logs: Arc<LogStore>,
    election: Option<Arc<crate::ElectionGuard>>,
    database_use: Option<Arc<()>>,
}

impl WorkspaceStorage {
    /// Opens the metrics database, then the index database.
    ///
    /// A database that cannot open refuses storage with `index.database_failed`, naming
    /// that database. Existing files stay in place.
    ///
    /// # Errors
    /// Returns `index.database_failed` when the state directory, the metrics database, or
    /// the index database cannot open.
    ///
    /// # Cancel safety
    ///
    /// Cancellation may leave the state directory or database file created. A later open
    /// prepares the layout again and never removes the existing file.
    pub async fn open(root: &Path) -> Result<Self, rift_error::RiftError> {
        let path = root.to_path_buf();
        let identity = tokio::task::spawn_blocking(move || WorkspaceIdentity::open(&path))
            .await
            .map_err(|error| database_failure(DatabaseName::Index.label(), root, error))??;
        Self::open_admitted(root, Arc::new(identity)).await
    }

    pub(crate) async fn open_admitted(
        root: &Path,
        identity: Arc<WorkspaceIdentity>,
    ) -> Result<Self, rift_error::RiftError> {
        Self::open_at(
            root,
            identity,
            None,
            rift_protocol::identity::SymbolNamespace::Local,
            None,
        )
        .await
    }

    /// Opens storage only while this process holds the workspace election.
    ///
    /// Each database's worker thread and the metrics writer thread keep the guard until
    /// they exit, including after cancellation or a shutdown timeout.
    ///
    /// # Errors
    ///
    /// Returns an election storage error when `guard` belongs to another workspace
    /// or its state directory cannot be read. Returns `index.database_failed` when
    /// the metrics or index database cannot open.
    pub async fn open_elected(
        root: &Path,
        guard: Arc<crate::ElectionGuard>,
    ) -> Result<Self, rift_error::RiftError> {
        Self::open_elected_for_owner(
            root,
            &rift_protocol::identity::SymbolNamespace::Local,
            guard,
        )
        .await
    }

    /// Opens independent storage under the election for a fixed local owner.
    ///
    /// # Errors
    /// Returns an election storage error before opening any database when the
    /// root, owner, or held election does not match. Returns `index.database_failed`
    /// when the metrics or index database cannot open.
    pub async fn open_elected_for_owner(
        root: &Path,
        owner: &rift_protocol::identity::SymbolNamespace,
        guard: Arc<crate::ElectionGuard>,
    ) -> Result<Self, rift_error::RiftError> {
        let identity = guard.validate_workspace_owner(root, owner)?;
        Self::open_at(root, identity, Some(guard), owner.clone(), None).await
    }

    /// Opens workspace metrics and shares the repository's index pool.
    pub(crate) async fn open_shared(
        root: &Path,
        election: Arc<crate::ElectionGuard>,
        databases: &RepositoryDatabases,
    ) -> Result<Self, rift_error::RiftError> {
        let identity = election.validate_workspace(root)?;
        Self::open_at(
            root,
            identity,
            Some(election),
            rift_protocol::identity::SymbolNamespace::Local,
            Some(databases),
        )
        .await
    }

    async fn open_at(
        root: &Path,
        identity: Arc<WorkspaceIdentity>,
        election: Option<Arc<crate::ElectionGuard>>,
        owner_identity: rift_protocol::identity::SymbolNamespace,
        databases: Option<&RepositoryDatabases>,
    ) -> Result<Self, rift_error::RiftError> {
        let owner = election.as_ref().map(|guard| {
            let owner: Arc<dyn Send + Sync> = Arc::<crate::ElectionGuard>::clone(guard);
            owner
        });
        let lease = identity.lease()?;
        let path = identity.prepare(root).await?;
        let local = root.join(RIFT_STATE_DIRECTORY);
        if identity.state.starts_with(&local)
            && let Err(error) = keep_state_out_of_git(&local).await
        {
            rift_tracing::warn!(
                component = "storage",
                %error,
                "the state folder has no .gitignore; Git lists its files"
            );
        }
        let logs = open_log_store(&identity.state, owner.clone(), lease).await?;
        let opened = async {
            match databases.zip(election.as_ref()) {
                Some((databases, election)) => databases
                    .open(root, &path, election)
                    .await
                    .map(|(database, user)| (database, Some(user))),
                None => WorkspaceDatabase::open_with_owner(
                    &path,
                    DatabaseName::Index,
                    configured_pool(root),
                    owner,
                )
                .await
                .map(|database| (database, None)),
            }
        };
        let (database, database_use) = match opened.await {
            Ok(database) => database,
            Err(error) => {
                // The metrics writer holds the owner: the refusal answers once it closed,
                let deadline = tokio::time::Instant::now() + REFUSAL_CLOSE_BOUND;
                if let Err(close) = crate::http::close_logs(Some(&*logs), deadline).await {
                    rift_tracing::warn!(
                        component = "storage",
                        error = %close,
                        "the refused workspace's metrics database did not close"
                    );
                }
                return Err(error);
            }
        };
        Ok(Self {
            identity,
            owner: owner_identity,
            database,
            logs,
            election,
            database_use,
        })
    }

    pub(crate) fn validate_owner(
        &self,
        root: &Path,
        owner: &rift_protocol::identity::SymbolNamespace,
    ) -> Result<(), rift_error::RiftError> {
        if &self.owner != owner {
            return rift_error::errors::mcp::election_storage_failed()
                .operation("validate workspace storage")
                .path(root)
                .source(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "storage belongs to another owner",
                ))
                .fail();
        }
        if let Some(election) = &self.election {
            election.validate_workspace_owner(root, owner)?;
        } else {
            self.identity.check(root)?;
        }
        Ok(())
    }

    /// Whether storage opened under this held election.
    pub(crate) fn holds_election(&self, guard: &Arc<crate::ElectionGuard>) -> bool {
        self.election
            .as_ref()
            .is_some_and(|owner| Arc::ptr_eq(owner, guard))
    }

    /// The workspace election held by these storage workers, when supplied.
    pub(crate) fn election(&self) -> Option<Weak<crate::ElectionGuard>> {
        self.election.as_ref().map(Arc::downgrade)
    }

    /// The workspace's index database.
    pub(crate) fn database(&self) -> Arc<WorkspaceDatabase> {
        Arc::clone(&self.database)
    }

    /// Keeps this workspace registered while its repository index is in use.
    pub(crate) fn database_use(&self) -> Option<Arc<()>> {
        self.database_use.clone()
    }

    /// The recorded diagnostics store.
    #[must_use]
    pub fn logs(&self) -> Arc<LogStore> {
        Arc::clone(&self.logs)
    }

    /// A reader of this workspace's metrics database, when the file exists.
    ///
    /// A reader creates no checkout identifier or state directory. It needs no server
    /// and no valid `rift.toml`.
    #[must_use]
    pub fn open_logs(root: &Path) -> Option<LogReader> {
        let directory = WorkspaceIdentity::open(root).ok()?.state;
        let lease =
            rift_index::repository_generation::lease_linked_store(&directory, false).ok()?;
        let path = directory.join(METRICS_DATABASE_FILE_NAME);
        path.exists()
            .then(|| LogReader::new(&path).with_lease(lease))
    }
}

/// The checkout and both of its storage paths, selected together before any wait.
#[derive(Debug)]
pub(crate) struct WorkspaceIdentity {
    pub(crate) checking: std::sync::Mutex<Option<tokio::sync::watch::Sender<bool>>>,
    pub(crate) path: PathBuf,
    root: same_file::Handle,
    git: Option<(PathBuf, same_file::Handle)>,
    pub(crate) repository: Option<Arc<rift_index::repository_generation::Location>>,
    pub(crate) state: PathBuf,
}

impl WorkspaceIdentity {
    pub(crate) fn open(root: &Path) -> Result<Self, rift_error::RiftError> {
        let failure = |error| database_failure(DatabaseName::Index.label(), root, error);
        let held = same_file::Handle::from_path(root).map_err(failure)?;
        let path = root.canonicalize().map_err(failure)?;
        let git = path
            .ancestors()
            .map(|dir| dir.join(".git"))
            .find(|path| path.exists())
            .map(|path| same_file::Handle::from_path(&path).map(|handle| (path, handle)))
            .transpose()
            .map_err(failure)?;
        let mut state = root.join(RIFT_STATE_DIRECTORY);
        let repository = if let Some(repo) = rift_history::Repository::discover_for_storage(root)? {
            // While Git is emptying a nested worktree, discovery can step past
            // its missing .git file into the enclosing checkout.
            if repo.root() != repo.worktree_root()
                && repo.worktree_roots()?.iter().any(|other| {
                    other != repo.worktree_root()
                        && other.starts_with(repo.worktree_root())
                        && repo.root().starts_with(other)
                })
            {
                return Err(failure(std::io::Error::other(
                    "linked worktree lost its Git entry",
                )));
            }
            let location = rift_index::repository_generation::Location::new(&repo)?;
            if let Some(linked) = location.linked_state(repo.root()) {
                state = linked;
            }
            Some(Arc::new(location))
        } else {
            None
        };
        let identity = Self {
            checking: std::sync::Mutex::default(),
            path,
            root: held,
            git,
            repository,
            state,
        };
        identity.check(root)?;
        Ok(identity)
    }

    pub(crate) fn lease(&self) -> Result<Option<Arc<std::fs::File>>, rift_error::RiftError> {
        self.check(&self.path)?;
        rift_index::repository_generation::lease_linked_store(&self.state, true)
            .map_err(|error| database_failure(DatabaseName::Index.label(), &self.state, error))
    }

    pub(crate) fn worktree_root(&self) -> Option<&Path> {
        self.git.as_ref().and_then(|(entry, _)| entry.parent())
    }

    pub(crate) fn matches(&self, root: &Path) -> bool {
        same_file::Handle::from_path(root).is_ok_and(|current| current == self.root)
            && self.git.as_ref().is_none_or(|(entry, held)| {
                same_file::Handle::from_path(entry).is_ok_and(|current| current == *held)
            })
            && self.repository.as_ref().is_none_or(|repo| repo.current())
    }

    pub(crate) fn check(&self, root: &Path) -> Result<(), rift_error::RiftError> {
        if self.matches(root) {
            Ok(())
        } else {
            Err(database_failure(
                DatabaseName::Index.label(),
                root,
                std::io::Error::other("workspace changed during admission"),
            ))
        }
    }

    pub(crate) fn compact(
        &self,
        progress: &dyn Fn(rift_protocol::lock::IndexCompactStep),
    ) -> Result<bool, rift_error::RiftError> {
        self.check(&self.path)?;
        match &self.repository {
            Some(repo) => {
                rift_index::WorkspaceContentCache::compact_in(repo.common_directory(), progress)
            }
            None => Ok(false),
        }
    }

    async fn prepare(&self, root: &Path) -> Result<PathBuf, rift_error::RiftError> {
        self.check(root)?;
        let index = self.repository.as_ref().map_or_else(
            || DatabaseName::Index.path(&self.state),
            |repo| repo.index_path(),
        );
        let failure = |error| database_failure(DatabaseName::Index.label(), &index, error);
        if self.state == root.join(RIFT_STATE_DIRECTORY) {
            state_directory(root)?;
        } else {
            tokio::fs::create_dir_all(&self.state)
                .await
                .map_err(failure)?;
        }
        if let Some(repo) = &self.repository {
            tokio::fs::create_dir_all(repo.common_directory().join(RIFT_STATE_DIRECTORY))
                .await
                .map_err(failure)?;
        }
        Ok(index)
    }
}

/// The pool the workspace asks for, or the default pool while `rift.toml` is invalid.
pub(crate) fn configured_pool(root: &Path) -> DatabasePool {
    let search = crate::validation::ConfigurationState::accept(root).search_configuration();
    DatabasePool::new(
        u32::try_from(search.pool_slots).unwrap_or(u32::MAX),
        u32::try_from(search.timeouts.database.milliseconds()).unwrap_or(u32::MAX),
    )
    .memory_mapped(search.lexical.mmap_size.bytes())
    .journal_size_limited(search.journal_size_limit.bytes())
}

/// The workspace state directory, created when absent.
fn state_directory(root: &Path) -> Result<(), rift_error::RiftError> {
    let directory = root.join(RIFT_STATE_DIRECTORY);
    match std::fs::create_dir(&directory) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(database_failure(
            DatabaseName::Index.label(),
            &DatabaseName::Index.path(&directory),
            error,
        )),
    }
}

/// Writes the state folder's own `.gitignore`, which leaves out every file in the folder,
/// itself included: `git status` lists none of them and `git add --all` adds none. A file that
/// exists is kept as it is.
async fn keep_state_out_of_git(state_directory: &Path) -> std::io::Result<()> {
    let created = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(state_directory.join(VCS_IGNORE_FILE))
        .await;
    match created {
        Ok(mut file) => {
            file.write_all(b"*\n").await?;
            file.flush().await
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

fn database_failure(
    database: &str,
    path: &Path,
    source: impl std::error::Error + Send + Sync + 'static,
) -> rift_error::RiftError {
    rift_error::errors::index::database_failed()
        .database(database)
        .path(path)
        .source(source)
        .error()
}

/// Writes command diagnostics to the same metrics store a server would use,
/// without opening its index or taking the workspace election.
pub(crate) async fn command_logs(
    identity: &WorkspaceIdentity,
) -> Result<Arc<LogStore>, rift_error::RiftError> {
    let root = &identity.path;
    let lease = identity.lease()?;
    identity.prepare(root).await?;
    if identity.state == root.join(RIFT_STATE_DIRECTORY) {
        keep_state_out_of_git(&identity.state)
            .await
            .map_err(|error| {
                database_failure(METRICS_DATABASE_FILE_NAME, &identity.state, error)
            })?;
    }
    open_log_store(&identity.state, None, lease).await
}

/// Opens the metrics database, setting aside a corrupt file before creating a new one.
async fn open_log_store(
    state_directory: &Path,
    owner: Option<Arc<dyn Send + Sync>>,
    lease: Option<Arc<std::fs::File>>,
) -> Result<Arc<LogStore>, rift_error::RiftError> {
    let path = state_directory.join(METRICS_DATABASE_FILE_NAME);
    let writer: Option<Arc<dyn Send + Sync>> = match &lease {
        Some(file) => Some(Arc::new((owner, Arc::clone(file)))),
        None => owner,
    };
    LogStore::open(&path, writer)
        .await
        .map(|store| Arc::new(store.with_lease(lease)))
        .map_err(|error| database_failure(METRICS_DATABASE_FILE_NAME, &path, error))
}

#[cfg(test)]
mod tests {
    use rift_error::errors;
    use std::sync::Arc;

    use rift_core::constants::{
        INDEX_DATABASE_FILE_NAME, METRICS_DATABASE_FILE_NAME, RIFT_STATE_DIRECTORY,
    };

    use super::{RepositoryDatabases, WorkspaceStorage};

    #[test]
    fn linked_sha256_worktrees_admit_storage_and_live_symbols()
    -> Result<(), Box<dyn std::error::Error>> {
        use rift_history::fixture::{commit_all, git};

        let directory = tempfile::tempdir()?;
        let root = directory.path();
        git(root, &["init", "-q", "--object-format=sha256"]);
        std::fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        commit_all(root, "source");
        git(
            root,
            &["worktree", "add", "-q", "--detach", "linked", "HEAD"],
        );
        let linked = root.join("linked").canonicalize()?;
        assert!(rift_history::Repository::is_linked_worktree(&linked));
        let identity = super::WorkspaceIdentity::open(&linked)?;
        assert!(identity.repository.is_none());
        let index = rift_index::WorkspaceIndex::build(
            &linked,
            rift_index::WorkspaceIndexLimits::default(),
            &rift_core::SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
        )?;
        assert_eq!(index.symbols("beacon")?.len(), 1);
        let error = rift_history::Repository::open(&linked).expect_err("history needs SHA-1");
        assert_eq!(error.slug(), errors::history::object_format::SLUG);
        Ok(())
    }

    /// Three workspace stores keep one index pool open until the last release, while each
    /// stopped workspace releases its election and each metrics store closes independently.
    #[tokio::test]
    async fn repository_storage_shares_one_pool_until_the_last_release()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let main = directory.path().join("main");
        std::fs::create_dir(&main)?;
        rift_history::fixture::init(&main);
        std::fs::write(main.join("lib.rs"), "pub fn amber() {}\n")?;
        rift_history::fixture::commit_all(&main, "add source");
        let mut roots = vec![std::fs::canonicalize(&main)?];
        for name in ["agent-a", "codex-1"] {
            let root = directory.path().join(name);
            rift_history::fixture::git(
                &main,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "--detach",
                    root.to_str().ok_or("temporary path is UTF-8")?,
                    "HEAD",
                ],
            );
            roots.push(std::fs::canonicalize(root)?);
        }
        let shared = roots[0].join(".git/.rift/linked");
        let mut paths = std::collections::BTreeSet::new();
        for root in &roots[1..] {
            for project in [root.clone(), root.join("docs")] {
                std::fs::create_dir_all(&project)?;
                let metrics = super::WorkspaceIdentity::open(&project)?.state;
                assert!(metrics.starts_with(&shared), "{metrics:?}");
                assert!(paths.insert(metrics));
            }
        }
        let databases = RepositoryDatabases::default();
        let mut stores = Vec::new();
        for root in &roots {
            stores.push(
                WorkspaceStorage::open_shared(root, Arc::new(crate::claim(root)?), &databases)
                    .await?,
            );
        }
        for (root, storage) in roots.iter().zip(&stores) {
            let reader = WorkspaceStorage::open_logs(root).ok_or("workspace log reader")?;
            assert_eq!(reader.path(), storage.logs().path());
        }
        let database = stores[0].database();
        let reading = database.readings();
        for storage in &stores {
            assert!(Arc::ptr_eq(&reading, &storage.database().readings()));
        }
        for (position, (root, storage)) in roots.iter().zip(stores).enumerate() {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
            databases
                .release(root, &database, storage.database_use().as_ref(), deadline)
                .await?;
            crate::http::close_logs(Some(&*storage.logs()), deadline).await?;
            drop(storage);
            let _lease = crate::claim(root).expect("the stopped workspace releases its election");
            if position < roots.len() - 1 {
                database.compact_index(&|_| {}).await?;
            }
        }
        assert!(
            database.compact_index(&|_| {}).await.is_err(),
            "the final release closes the shared pool"
        );
        Ok(())
    }

    /// A project that becomes a Git repository while its storage is open: Git lists and adds
    /// the project's files alone, in a state folder Rift created and in one that existed.
    #[tokio::test]
    async fn git_leaves_the_state_folder_of_an_open_workspace_out()
    -> Result<(), Box<dyn std::error::Error>> {
        for state_exists in [false, true] {
            let directory = tempfile::tempdir()?;
            let root = directory.path();
            std::fs::write(root.join("lib.rs"), "pub fn amber() {}\n")?;
            if state_exists {
                std::fs::create_dir(root.join(RIFT_STATE_DIRECTORY))?;
            }
            let storage = WorkspaceStorage::open(root).await?;
            rift_history::fixture::init(root);
            rift_history::fixture::git(root, &["add", "--all"]);
            let listed = std::process::Command::new("git")
                .args(["ls-files", "--cached", "--others", "--exclude-standard"])
                .current_dir(root)
                .output()?;
            assert!(listed.status.success(), "{listed:?}");
            assert_eq!(String::from_utf8(listed.stdout)?, "lib.rs\n");
            drop(storage);
        }
        Ok(())
    }

    /// #2066: an elected open repairs damaged metrics before opening the index database.
    #[tokio::test]
    async fn elected_storage_replaces_damaged_metrics() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let state = directory.path().join(RIFT_STATE_DIRECTORY);
        std::fs::create_dir(&state)?;
        let metrics = state.join(METRICS_DATABASE_FILE_NAME);
        let damaged = b"not a SQLite database";
        std::fs::write(&metrics, damaged)?;
        let guard = Arc::new(crate::claim(directory.path())?);
        let storage = WorkspaceStorage::open_elected(directory.path(), guard).await?;
        assert_eq!(std::fs::read(state.join("metrics.damaged"))?, damaged);
        let logs = storage.logs();
        let record = rift_tracing::LogRecord::new(
            1,
            "info",
            "rift",
            "storage",
            "database.open",
            "opened",
            "{}",
        );
        logs.append([record], 10).await?;
        assert_eq!(logs.reader().connect()?.count()?, 1);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        storage.database().shutdown(deadline).await?;
        assert!(matches!(
            logs.close(deadline).await?,
            rift_tracing::StoreClose::Closed(_)
        ));
        drop(storage);
        let _lease = crate::claim(directory.path())?;
        Ok(())
    }

    /// A metrics database that cannot open refuses storage with the database, its path,
    /// and the source error; a folder stays in place and the election is released
    /// before the refusal answers.
    #[tokio::test]
    async fn elected_storage_refuses_a_metrics_database_that_cannot_open() {
        let directory = tempfile::tempdir().expect("workspace");
        let state = directory.path().join(RIFT_STATE_DIRECTORY);
        std::fs::create_dir_all(&state).expect("the state directory");
        let metrics = state.join(METRICS_DATABASE_FILE_NAME);
        std::fs::create_dir(&metrics).expect("a folder occupies the metrics database path");
        let guard = Arc::new(crate::claim(directory.path()).expect("the election"));

        let error = WorkspaceStorage::open_elected(directory.path(), guard)
            .await
            .expect_err("a metrics database that cannot open refuses storage");

        assert_eq!(error.slug(), errors::index::database_failed::SLUG);
        let context: Vec<(&str, String)> = error.context().collect();
        assert!(
            context.contains(&("database", "metrics".to_owned())),
            "{context:?}"
        );
        assert!(
            context.contains(&("path", metrics.to_string_lossy().into_owned())),
            "{context:?}"
        );
        assert!(
            rift_error::causes(&error)
                .iter()
                .any(|cause| cause.contains("metrics database operation failed")),
            "the source error is kept: {error:?}"
        );
        assert!(
            std::fs::metadata(&metrics)
                .expect("the folder stays")
                .is_dir()
        );
        let _lease = crate::claim(directory.path())
            .expect("a refused open releases the election before answering");
    }

    #[tokio::test]
    async fn a_server_refuses_an_index_database_that_cannot_open() {
        let directory = tempfile::tempdir().expect("workspace");
        let database_path = directory
            .path()
            .join(RIFT_STATE_DIRECTORY)
            .join(INDEX_DATABASE_FILE_NAME);
        std::fs::create_dir_all(&database_path).expect("a directory occupies the database path");
        let Err(error) = crate::RiftMcp::build(
            directory.path(),
            rift_index::WorkspaceIndexLimits::default(),
        )
        .await
        else {
            panic!("an unusable index refuses the server");
        };
        assert_eq!(error.slug(), errors::index::database_failed::SLUG);
        assert!(
            error
                .context()
                .any(|(key, value)| key == "database" && value == "index")
        );
        assert!(
            error
                .context()
                .any(|(key, value)| key == "path" && value == database_path.to_string_lossy())
        );
        assert!(
            database_path.is_dir(),
            "the failed path stays available for inspection"
        );
    }

    #[tokio::test]
    async fn named_storage_refuses_another_owner_before_database_open() {
        use rift_protocol::identity::SymbolNamespace;
        let root = tempfile::tempdir().expect("workspace");
        let api = SymbolNamespace::NamedLocal {
            name: "api".to_owned(),
        };
        let other = SymbolNamespace::NamedLocal {
            name: "other".to_owned(),
        };
        let guard =
            Arc::new(crate::election::claim_with_owner(root.path(), &api).expect("named election"));
        let refused =
            super::workspace_state_directory(root.path(), &other).expect("other directory");
        assert!(
            WorkspaceStorage::open_elected_for_owner(root.path(), &other, Arc::clone(&guard))
                .await
                .is_err()
        );
        assert!(
            WorkspaceStorage::open_elected(root.path(), Arc::clone(&guard))
                .await
                .is_err()
        );
        assert!(!refused.exists(), "wrong owner opens no storage");
        let other_root = tempfile::tempdir().expect("other workspace");
        assert!(
            WorkspaceStorage::open_elected_for_owner(other_root.path(), &api, guard)
                .await
                .is_err()
        );
        assert!(
            !other_root.path().join(".rift").exists(),
            "wrong root opens no storage"
        );
    }

    #[tokio::test]
    async fn named_and_primary_storage_hold_independent_databases() {
        use rift_protocol::identity::SymbolNamespace;
        let root = tempfile::tempdir().expect("workspace");
        let api = SymbolNamespace::NamedLocal {
            name: "api".to_owned(),
        };
        let primary_guard =
            Arc::new(crate::election::claim(root.path()).expect("primary election"));
        let named_guard =
            Arc::new(crate::election::claim_with_owner(root.path(), &api).expect("named election"));
        let primary = WorkspaceStorage::open_elected(root.path(), primary_guard)
            .await
            .expect("primary storage");
        let named = WorkspaceStorage::open_elected_for_owner(root.path(), &api, named_guard)
            .await
            .expect("named storage");
        assert!(!Arc::ptr_eq(&primary.database(), &named.database()));
        assert!(!Arc::ptr_eq(&primary.logs(), &named.logs()));
        assert!(
            named
                .validate_owner(root.path(), &SymbolNamespace::Local)
                .is_err()
        );
        assert!(primary.validate_owner(root.path(), &api).is_err());
    }

    #[tokio::test]
    async fn one_storage_owner_clones_the_same_database_handle() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let storage = WorkspaceStorage::open(directory.path())
            .await
            .expect("storage opens");
        let cloned = storage.clone();
        let first = storage.database;
        let second = cloned.database;

        assert!(Arc::ptr_eq(&first, &second));
    }

    #[tokio::test]
    async fn an_open_failure_keeps_the_existing_database_path() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let database_path = directory
            .path()
            .join(RIFT_STATE_DIRECTORY)
            .join(INDEX_DATABASE_FILE_NAME);
        std::fs::create_dir_all(&database_path).expect("a directory occupies the database path");

        let error = WorkspaceStorage::open(directory.path())
            .await
            .expect_err("the index must open");
        assert_eq!(error.slug(), errors::index::database_failed::SLUG);
        assert!(
            database_path.is_dir(),
            "the failed path must not be deleted"
        );
    }

    /// The election outlasts every database thread of elected storage: with the index
    /// database closed and every guard handle dropped, the metrics writer held in
    /// its close keeps the election, and a claim succeeds once it is released.
    #[tokio::test]
    async fn the_election_outlasts_a_held_metrics_writer() {
        const STEP_MAX: std::time::Duration = std::time::Duration::from_secs(10);
        let directory = tempfile::tempdir().expect("a temporary directory");
        let guard = Arc::new(crate::claim(directory.path()).expect("the election"));
        let storage = WorkspaceStorage::open_elected(directory.path(), Arc::clone(&guard))
            .await
            .expect("elected storage opens");
        let index = storage.database();
        let logs = storage.logs();
        drop(storage);
        drop(guard);

        let closed = tokio::time::Instant::now() + STEP_MAX;
        index.shutdown(closed).await.expect("the index closes");
        let (holding, release) = logs.hold_next_close();
        let short = tokio::time::Instant::now() + std::time::Duration::from_millis(50);
        let (close, holding) = tokio::join!(logs.close(short), holding);
        holding.expect("the writer holds its checkpoint");
        let close = close.expect("a held checkpoint ends the close at its deadline");
        assert!(
            matches!(close, rift_tracing::StoreClose::Timeout { .. }),
            "the held writer outlasts its close: {close:?}"
        );
        let refused =
            crate::claim(directory.path()).expect_err("the held metrics writer keeps the election");
        assert_eq!(refused.slug(), errors::mcp::election_already_serving::SLUG);

        release.send(()).expect("the held writer resumes");
        tokio::time::timeout(STEP_MAX, async {
            while crate::claim(directory.path()).is_err() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the released writer frees the election");
    }

    #[test]
    fn a_workspace_without_a_metrics_database_has_no_log_reader() {
        let directory = tempfile::tempdir().expect("a temporary directory");

        assert!(WorkspaceStorage::open_logs(directory.path()).is_none());
        assert!(!directory.path().join(RIFT_STATE_DIRECTORY).exists());
    }

    #[tokio::test]
    async fn elected_storage_refuses_another_workspaces_guard_before_opening() {
        let held = tempfile::tempdir().expect("held workspace");
        let requested = tempfile::tempdir().expect("requested workspace");
        let guard = Arc::new(crate::claim(held.path()).expect("held election"));
        let _requested_guard = crate::claim(requested.path()).expect("requested election");
        let error = WorkspaceStorage::open_elected(requested.path(), guard)
            .await
            .expect_err("a mismatched guard cannot open the database");
        assert_eq!(error.slug(), errors::mcp::election_storage_failed::SLUG);
        assert!(
            error
                .context()
                .any(|(key, value)| key == "operation" && value == "validate workspace election")
        );
        for name in ["index", "metrics"] {
            assert!(
                !requested.path().join(".rift").join(name).exists(),
                "{name}"
            );
        }
    }

    #[test]
    fn the_pool_maps_what_search_lexical_mmap_size_names() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        assert_eq!(
            super::configured_pool(directory.path()).mmap_bytes(),
            rift_protocol::configuration::LEXICAL_MMAP_BYTES_DEFAULT,
            "an absent key maps the default"
        );
        std::fs::write(
            directory.path().join("rift.toml"),
            "[search.lexical]\nmmap_size = \"8mb\"\n",
        )
        .expect("the workspace configuration writes");
        assert_eq!(
            super::configured_pool(directory.path()).mmap_bytes(),
            8 << 20
        );
    }

    #[test]
    fn the_pool_limits_the_write_ahead_log_to_search_journal_size_limit() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let default = rift_protocol::configuration::SearchConfiguration::default()
            .journal_size_limit
            .bytes();
        assert_eq!(
            super::configured_pool(directory.path()).journal_size_limit_bytes(),
            Some(default),
            "an absent key limits the log to the default"
        );
        std::fs::write(
            directory.path().join("rift.toml"),
            "[search]\njournal_size_limit = \"8mb\"\n",
        )
        .expect("the workspace configuration writes");
        assert_eq!(
            super::configured_pool(directory.path()).journal_size_limit_bytes(),
            Some(8 << 20)
        );
    }

    #[tokio::test]
    async fn opening_storage_does_not_create_a_missing_workspace_root() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let missing = directory.path().join("missing");

        let error = WorkspaceStorage::open(&missing)
            .await
            .expect_err("a missing root refuses storage");
        assert_eq!(error.slug(), errors::index::database_failed::SLUG);
        assert!(
            !missing.exists(),
            "storage must not fabricate the workspace root"
        );
    }
}
