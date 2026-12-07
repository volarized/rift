//! The serving process's handles on the workspace's databases below `.rift`.
//!
//! The metrics database at `.rift/metrics` holds the server's own log records. Git
//! worktrees share the index in their common Git directory. An unversioned workspace
//! keeps its index at `.rift/index`. Each opens on its own.

use std::path::Path;
use std::sync::{Arc, Weak};

use rift_core::constants::{METRICS_DATABASE_FILE_NAME, RIFT_STATE_DIRECTORY};
use rift_index::{DatabaseName, DatabasePool, WorkspaceContentCache, WorkspaceDatabase};
use rift_tracing::{LogReader, LogStore};

pub(crate) mod owner;
pub use owner::workspace_state_directory;

/// One serving process's storage handles for a workspace.
#[derive(Clone, Debug)]
pub struct WorkspaceStorage {
    owner: rift_protocol::identity::SymbolNamespace,
    database: Arc<WorkspaceDatabase>,
    logs: Arc<LogStore>,
    election: Option<Arc<crate::ElectionGuard>>,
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
        Self::open_with_owner(root, None).await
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
        guard.validate_workspace(root)?;
        Self::open_with_owner(root, Some(guard)).await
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
        guard.validate_workspace_owner(root, owner)?;
        let directory = workspace_state_directory(root, owner)?;
        Self::open_at(root, directory, Some(guard), owner.clone()).await
    }

    /// Opens workspace storage with an owner held by each database thread until it ends.
    ///
    pub(crate) async fn open_with_owner(
        root: &Path,
        election: Option<Arc<crate::ElectionGuard>>,
    ) -> Result<Self, rift_error::RiftError> {
        Self::open_at(
            root,
            state_directory(root).await?,
            election,
            rift_protocol::identity::SymbolNamespace::Local,
        )
        .await
    }

    async fn open_at(
        root: &Path,
        directory: std::path::PathBuf,
        election: Option<Arc<crate::ElectionGuard>>,
        owner_identity: rift_protocol::identity::SymbolNamespace,
    ) -> Result<Self, rift_error::RiftError> {
        let owner = election.as_ref().map(|guard| {
            let owner: Arc<dyn Send + Sync> = Arc::<crate::ElectionGuard>::clone(guard);
            owner
        });
        // A failed metrics open answers once its writer released the owner.
        let logs = open_log_store(&directory, owner.clone()).await?;
        let database = match open_index_database(root, &directory, owner).await {
            Ok(database) => database,
            Err(error) => {
                // The metrics writer holds the owner: the refusal answers once it closed,
                // bounded by the workspace's `[server] worker_queue_timeout`.
                let timeout = crate::validation::ConfigurationState::accept(root)
                    .server_configuration()
                    .worker_queue_timeout;
                let deadline = tokio::time::Instant::now()
                    + std::time::Duration::from_millis(timeout.milliseconds());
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
            owner: owner_identity,
            database,
            logs,
            election,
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

    /// The recorded diagnostics store.
    #[must_use]
    pub fn logs(&self) -> Arc<LogStore> {
        Arc::clone(&self.logs)
    }

    /// A reader of this workspace's metrics database, when the file exists.
    ///
    /// Nothing is opened or created: no writer thread starts, no schema changes, and no
    /// state directory appears. The reader needs no server and no valid `rift.toml`.
    #[must_use]
    pub fn open_logs(root: &Path) -> Option<LogReader> {
        let path = root
            .join(RIFT_STATE_DIRECTORY)
            .join(METRICS_DATABASE_FILE_NAME);
        path.exists().then(|| LogReader::new(&path))
    }
}

/// The pool the workspace asks for, or the default pool while `rift.toml` is invalid.
pub(crate) fn configured_pool(root: &Path) -> DatabasePool {
    let search = crate::validation::ConfigurationState::accept(root).search_configuration();
    DatabasePool::new(
        u32::try_from(search.pool_slots).unwrap_or(u32::MAX),
        u32::try_from(search.busy_timeout.milliseconds()).unwrap_or(u32::MAX),
    )
    .memory_mapped(search.lexical.mmap_size.bytes())
    .journal_size_limited(search.journal_size_limit.bytes())
}

/// The workspace state directory, created when absent.
async fn state_directory(root: &Path) -> Result<std::path::PathBuf, rift_error::RiftError> {
    let directory = root.join(RIFT_STATE_DIRECTORY);
    match tokio::fs::create_dir(&directory).await {
        Ok(()) => Ok(directory),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(directory),
        Err(error) => Err(database_failure(
            DatabaseName::Index.label(),
            &DatabaseName::Index.path(&directory),
            error,
        )),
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

/// Opens the metrics database without replacing a failed file.
async fn open_log_store(
    state_directory: &Path,
    owner: Option<Arc<dyn Send + Sync>>,
) -> Result<Arc<LogStore>, rift_error::RiftError> {
    let path = state_directory.join(METRICS_DATABASE_FILE_NAME);
    LogStore::open(&path, owner)
        .await
        .map(Arc::new)
        .map_err(|error| database_failure(METRICS_DATABASE_FILE_NAME, &path, error))
}

/// Opens the index database without replacing a failed file.
async fn open_index_database(
    root: &Path,
    state_directory: &Path,
    owner: Option<Arc<dyn Send + Sync>>,
) -> Result<Arc<WorkspaceDatabase>, rift_error::RiftError> {
    let local_path = DatabaseName::Index.path(state_directory);
    let repository_root = root.to_path_buf();
    let database_path = tokio::task::spawn_blocking(move || {
        WorkspaceContentCache::repository_database_path(&repository_root)
    })
    .await
    .map_err(|error| database_failure(DatabaseName::Index.label(), &local_path, error))?
    .map_err(|error| database_failure(DatabaseName::Index.label(), &local_path, error))?
    .unwrap_or(local_path);
    if let Some(parent) = database_path.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(|error| {
            database_failure(DatabaseName::Index.label(), &database_path, error)
        })?;
    }
    WorkspaceDatabase::open_with_owner(
        &database_path,
        DatabaseName::Index,
        configured_pool(root),
        owner,
    )
    .await
}

#[cfg(test)]
mod tests {
    use rift_error::errors;
    use std::sync::Arc;

    use rift_core::constants::{
        INDEX_DATABASE_FILE_NAME, METRICS_DATABASE_FILE_NAME, RIFT_STATE_DIRECTORY,
    };

    use super::WorkspaceStorage;

    /// A metrics database that cannot open refuses storage with the database, its path,
    /// and the source error; the file stays byte-identical and the election is released
    /// before the refusal answers.
    #[tokio::test]
    async fn elected_storage_refuses_a_metrics_database_that_cannot_open() {
        let directory = tempfile::tempdir().expect("workspace");
        let state = directory.path().join(RIFT_STATE_DIRECTORY);
        std::fs::create_dir_all(&state).expect("the state directory");
        let metrics = state.join(METRICS_DATABASE_FILE_NAME);
        let corrupt = b"not a database page ".repeat(256);
        std::fs::write(&metrics, &corrupt).expect("invalid bytes in the metrics database");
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
        assert_eq!(
            std::fs::read(&metrics).expect("the metrics database stays"),
            corrupt,
            "the failed file stays in place unchanged"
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
        let cloud = SymbolNamespace::NamedLocal {
            name: "cloud".to_owned(),
        };
        let other = SymbolNamespace::NamedLocal {
            name: "other".to_owned(),
        };
        let guard = Arc::new(
            crate::election::claim_with_owner(root.path(), &cloud).expect("named election"),
        );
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
            WorkspaceStorage::open_elected_for_owner(other_root.path(), &cloud, guard)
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
        let cloud = SymbolNamespace::NamedLocal {
            name: "cloud".to_owned(),
        };
        let primary_guard =
            Arc::new(crate::election::claim(root.path()).expect("primary election"));
        let named_guard = Arc::new(
            crate::election::claim_with_owner(root.path(), &cloud).expect("named election"),
        );
        let primary = WorkspaceStorage::open_elected(root.path(), primary_guard)
            .await
            .expect("primary storage");
        let named = WorkspaceStorage::open_elected_for_owner(root.path(), &cloud, named_guard)
            .await
            .expect("named storage");
        assert!(!Arc::ptr_eq(&primary.database(), &named.database()));
        assert!(!Arc::ptr_eq(&primary.logs(), &named.logs()));
        assert!(
            named
                .validate_owner(root.path(), &SymbolNamespace::Local)
                .is_err()
        );
        assert!(primary.validate_owner(root.path(), &cloud).is_err());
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

    /// An elected start beside the single database of an earlier release creates the
    /// metrics and index databases and leaves the four old
    /// files byte-identical: nothing reads, migrates, or removes them.
    #[tokio::test]
    async fn an_elected_start_leaves_an_earlier_database_untouched() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let state = directory.path().join(RIFT_STATE_DIRECTORY);
        std::fs::create_dir_all(&state).expect("the state directory");
        let earlier = [
            ("db", b"earlier pages".as_slice()),
            ("db-wal", b"earlier log".as_slice()),
            ("db-shm", b"earlier index".as_slice()),
            ("db.lock", b"".as_slice()),
        ];
        for (name, bytes) in earlier {
            std::fs::write(state.join(name), bytes).expect("an earlier file");
        }
        let guard = Arc::new(crate::claim(directory.path()).expect("the election"));

        let _storage = WorkspaceStorage::open_elected(directory.path(), Arc::clone(&guard))
            .await
            .expect("elected storage opens");

        assert!(state.join(INDEX_DATABASE_FILE_NAME).is_file());
        assert!(state.join("metrics").is_file());
        for (name, bytes) in earlier {
            assert_eq!(
                std::fs::read(state.join(name)).expect("the earlier file stays"),
                bytes,
                "{name} is byte-identical"
            );
        }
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
