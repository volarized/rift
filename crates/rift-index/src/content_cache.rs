//! Shared content and syntax facts for workspace files.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock, Weak};

use rift_analysis::{BuildPathRequest, PackageSource};
use rift_core::{FileKey, ProjectPath};
use rift_error::{RiftError, errors};
use rift_protocol::file_identity::FileIdentity;
use rift_syntax::{
    HeldTree, SyntaxDocument, SyntaxFacts, SyntaxLimits, SyntaxProvider, SyntaxSource, registry,
};

use crate::held_trees::{HELD_FILE_BYTES_MIN, HeldSizeReading, HeldTrees};
use crate::repository_content::RepositoryContent;

/// `cache.entry.count`: entries held by each bounded content cache.
pub(crate) static ENTRY_COUNT: rift_tracing::ObservableUpDownCounter<1> =
    rift_tracing::ObservableUpDownCounter::declare(
        crate::database_thread::SCOPE,
        "cache.entry.count",
        "{entry}",
        &["cache.name"],
    );

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ContentKey {
    identity: FileKey,
    language_identity: usize,
    path_mode: u8,
    limits: SyntaxLimits,
    analyzer: usize,
}

#[derive(Debug)]
struct ContentEntry {
    source: Weak<String>,
    syntax: Weak<SyntaxFacts>,
}

#[derive(Debug, Default)]
struct ContentCacheState {
    entries: HashMap<ContentKey, ContentEntry>,
    insertions_since_prune: usize,
}

const CACHE_PRUNE_INTERVAL: usize = 1_024;

/// Estimated space for a declaration in the graph and its read tables.
const DECLARATION_BYTES: u64 = 3 << 10;

/// What the build manifest at one path requests, for the text it was read from.
#[derive(Debug)]
struct HeldRequest {
    source: Weak<String>,
    source_bytes_max: usize,
    request: Option<Arc<BuildPathRequest>>,
}

/// The requests of the build manifests by path. A manifest whose text no index holds any
/// more leaves with the next pruning.
#[derive(Debug, Default)]
struct BuildPathRequests {
    held: BTreeMap<ProjectPath, HeldRequest>,
    insertions_since_prune: usize,
}

type Turn = Arc<dyn Fn() + Send + Sync>;

thread_local! {
    static READ_TURN: std::cell::RefCell<Option<Turn>> = const { std::cell::RefCell::new(None) };
}

struct RestoreTurn(Option<Turn>);

impl Drop for RestoreTurn {
    fn drop(&mut self) {
        READ_TURN.replace(self.0.take());
    }
}

/// Let the calling worker answer one queued read between build batches.
/// A read itself runs without this callback, including on unwind.
pub fn with_read_turns<T>(turn: Option<Turn>, work: impl FnOnce() -> T) -> T {
    let _restore = RestoreTurn(READ_TURN.replace(turn));
    work()
}

/// Capture the build's callback once, before Rayon divides the files.
/// A worker that takes a branch can offer a turn between files too.
pub(crate) fn file_turn() -> impl Fn() + Sync {
    let turn = READ_TURN.with_borrow(Clone::clone);
    move || {
        if let Some(run) = &turn {
            run();
        }
    }
}

/// Offer a turn between phases, once the previous phase has released its locks.
pub fn read_turn() {
    file_turn()();
}

/// The server's CPU workers and the queue for building a published index's tables.
pub trait WorkspaceWorkers: std::fmt::Debug + Send + Sync {
    /// Workers shared by the index and its readers.
    fn pool(&self) -> &rayon::ThreadPool;

    /// Starts a whole preparation when a worker is free.
    fn submit(&self, build: Box<dyn FnOnce() + Send>);
}

/// Source content and syntax facts shared by workspace builds and byte reads.
///
/// Syntax entries hold weak references and release files with their workspace snapshots.
/// Immutable Git object bytes use a separate cache bounded by the selected workspace's
/// file-count and aggregate-byte limits.
#[derive(Debug, Clone)]
pub struct WorkspaceContentCache {
    pub(crate) path_rules: Arc<crate::WorkspacePathRules>,
    state: Arc<RwLock<ContentCacheState>>,
    workers: Option<Arc<dyn WorkspaceWorkers>>,
    pub(crate) memory_limit: Option<u64>,
    pub(crate) syntax_memory: crate::syntax_memory::SyntaxMemory,
    pressure: Arc<std::sync::atomic::AtomicUsize>,
    pub(crate) object_bytes: Arc<Mutex<crate::source_bytes::ObjectBytes>>,
    held_trees: Arc<Mutex<HeldTrees>>,
    held_size: HeldSizeReading,
    /// Edited files that were parsed with a tree at hand.
    #[cfg(test)]
    pub(crate) edits_through_a_tree: Arc<AtomicU64>,
    build_path_requests: Arc<Mutex<BuildPathRequests>>,
    entry_count: Arc<AtomicU64>,
    _entry_count_reading: Option<Arc<rift_tracing::ObservationGuard>>,
    repositories: Arc<Mutex<HashMap<PathBuf, Weak<RepositoryContent>>>>,
    /// Set at most once and shared by every clone, so a repository created after the
    /// server started is attached by one publication and read by every later one.
    repository: Arc<OnceLock<AttachedRepository>>,
    #[cfg(feature = "fixtures")]
    restored: Arc<AtomicU64>,
    replay: Option<crate::repository_generation::RepositoryView>,
}

impl Default for WorkspaceContentCache {
    fn default() -> Self {
        let entry_count = Arc::new(AtomicU64::new(0));
        let observed_entry_count = Arc::downgrade(&entry_count);
        let entry_count_reading = ENTRY_COUNT
            .observe(move |observation| {
                if let Some(entry_count) = observed_entry_count.upgrade() {
                    observation.observe(
                        ["WorkspaceContentCache"],
                        entry_count.load(Ordering::Relaxed),
                    );
                }
            })
            .map(Arc::new);
        Self {
            path_rules: Arc::default(),
            state: Arc::new(RwLock::new(ContentCacheState::default())),
            workers: None,
            memory_limit: None,
            syntax_memory: crate::syntax_memory::SyntaxMemory::default(),
            pressure: Arc::default(),
            object_bytes: Arc::default(),
            held_trees: Arc::default(),
            held_size: HeldSizeReading::default(),
            #[cfg(test)]
            edits_through_a_tree: Arc::default(),
            build_path_requests: Arc::default(),
            entry_count,
            _entry_count_reading: entry_count_reading,
            repositories: Arc::default(),
            repository: Arc::default(),
            #[cfg(feature = "fixtures")]
            restored: Arc::default(),
            replay: None,
        }
    }
}

/// The Git repository a cache writes provider facts and generations into.
#[derive(Debug)]
struct AttachedRepository {
    content: Arc<RepositoryContent>,
    location: Arc<crate::repository_generation::Location>,
}

impl WorkspaceContentCache {
    /// Path matchers shared with the workspace configuration that owns this cache.
    #[must_use]
    pub fn path_rules(&self) -> &crate::WorkspacePathRules {
        &self.path_rules
    }

    /// Shares the accepted configuration's matchers with each build of this workspace.
    #[must_use]
    pub fn with_path_rules(mut self, rules: Arc<crate::WorkspacePathRules>) -> Self {
        self.path_rules = rules;
        self
    }

    /// Shares the server pool with work scheduled after publication.
    #[must_use]
    pub fn with_workers(
        mut self,
        workers: Arc<dyn WorkspaceWorkers>,
        memory_limit: u64,
        pressure: Arc<std::sync::atomic::AtomicUsize>,
        reserve: impl Fn(u64) -> Option<Box<dyn Send>> + Send + Sync + 'static,
        competing: impl Fn() -> bool + Send + Sync + 'static,
        alone: impl Fn() -> Option<Box<dyn Send>> + Send + Sync + 'static,
    ) -> Self {
        let cache = self.clone();
        self.syntax_memory = crate::syntax_memory::SyntaxMemory::new(memory_limit, move |bytes| {
            let reservation = reserve(bytes);
            if reservation.is_none() {
                cache.clear_objects();
                let mut trees = cache.held_trees();
                trees.release_ahead();
                cache.held_size.record(&trees);
            }
            reservation
        })
        .with_competition(competing)
        .with_exclusive(alone);
        self.pressure = pressure;
        self.memory_limit = Some(memory_limit);
        self.workers = Some(workers);
        self
    }

    pub(crate) fn under_pressure(&self) -> bool {
        self.pressure.load(Ordering::Acquire) > 0
            || self
                .memory_limit
                .is_some_and(|limit| rift_tracing::server_memory_bytes() >= limit)
    }

    pub(crate) fn batch_size(&self, usual: usize) -> usize {
        if self.under_pressure() { 1 } else { usual }
    }

    /// The workers that prepare tables after publication, absent for standalone indexes.
    #[must_use]
    pub fn workers(&self) -> Option<&dyn WorkspaceWorkers> {
        self.workers.as_deref()
    }

    /// Runs on the attached server pool, or on the caller for standalone indexes.
    pub fn on_workers<T: Send>(&self, work: impl FnOnce() -> T + Send) -> T {
        match &self.workers {
            Some(workers) => workers.pool().install(work),
            None => work(),
        }
    }

    /// What the build manifest at `path` requests of the file system, parsed again only
    /// when `source` is another text than the one it was read from.
    pub(crate) fn build_path_request(
        &self,
        path: &ProjectPath,
        source: &Arc<String>,
        limits: SyntaxLimits,
    ) -> Option<Arc<BuildPathRequest>> {
        let source_bytes_max = limits.source_bytes_max();
        let mut requests = self
            .build_path_requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(held) = requests.held.get(path)
            && std::ptr::eq(held.source.as_ptr(), Arc::as_ptr(source))
            && held.source_bytes_max == source_bytes_max
        {
            return held.request.clone();
        }
        let request = BuildPathRequest::read(PackageSource::new(path, source), limits);
        let request = request.map(Arc::new);
        requests.held.insert(
            path.clone(),
            HeldRequest {
                source: Arc::downgrade(source),
                source_bytes_max,
                request: request.clone(),
            },
        );
        requests.insertions_since_prune += 1;
        if requests.insertions_since_prune >= CACHE_PRUNE_INTERVAL {
            requests.insertions_since_prune = 0;
            requests
                .held
                .retain(|_, held| held.source.strong_count() > 0);
        }
        request
    }

    pub(crate) fn has_repository(&self) -> bool {
        self.repository.get().is_some()
    }

    fn content(&self) -> Option<&Arc<RepositoryContent>> {
        self.repository.get().map(|attached| &attached.content)
    }

    /// Attaches the Git repository that contains `root`. Linked worktrees share one path.
    ///
    /// # Errors
    /// Returns repository discovery or database errors. An unversioned root uses memory only.
    pub fn for_workspace(&self, root: &Path) -> Result<Self, RiftError> {
        Ok(Self {
            repository: Arc::new(
                self.discover(root)?
                    .map_or_else(OnceLock::new, OnceLock::from),
            ),
            replay: None,
            ..self.clone()
        })
    }

    /// Attaches the Git repository that contains `root` when this cache holds none, for
    /// every clone of it. A cache that holds one discovers nothing.
    ///
    /// # Errors
    /// Returns repository discovery or database errors.
    pub(crate) fn attach_repository(&self, root: &Path) -> Result<(), RiftError> {
        if self.repository.get().is_none()
            && let Some(attached) = self.discover(root)?
        {
            let _ = self.repository.set(attached);
        }
        Ok(())
    }

    /// The Git repository that contains `root`, or none for an unversioned root.
    fn discover(&self, root: &Path) -> Result<Option<AttachedRepository>, RiftError> {
        let repository = match rift_history::Repository::open(root) {
            Ok(repository) => repository,
            Err(error) if rift_history::is_live_only(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        if repository.require_history().is_err() {
            return Ok(None);
        }
        self.attach(Arc::new(crate::repository_generation::Location::new(
            &repository,
        )?))
        .map(Some)
    }

    /// Attaches the index that admission selected, without discovering Git again.
    ///
    /// # Errors
    /// Returns a database error if the admitted index cannot be opened.
    pub fn for_location(
        &self,
        location: Arc<crate::repository_generation::Location>,
    ) -> Result<Self, RiftError> {
        Ok(Self {
            repository: Arc::new(if location.reads_history {
                OnceLock::from(self.attach(location)?)
            } else {
                OnceLock::new()
            }),
            replay: None,
            ..self.clone()
        })
    }

    fn attach(
        &self,
        location: Arc<crate::repository_generation::Location>,
    ) -> Result<AttachedRepository, RiftError> {
        let path = location.index_path();
        let mut repositories = self
            .repositories
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let content = if let Some(cached) = repositories.get(&path).and_then(Weak::upgrade) {
            cached
        } else {
            let cached = Arc::new(RepositoryContent::open(path.clone())?);
            repositories.retain(|_, repository| repository.strong_count() > 0);
            repositories.insert(path, Arc::downgrade(&cached));
            cached
        };
        Ok(AttachedRepository { content, location })
    }

    pub(crate) fn has_repository_location(&self) -> bool {
        self.has_repository()
    }

    /// Opens this checkout's generation view for a local owner and index policy.
    ///
    /// # Errors
    /// Returns an error if a Git registration or its on-disk index cannot be read.
    pub fn repository_view(
        &self,
        owner: &rift_protocol::identity::SymbolNamespace,
        policy: &str,
    ) -> Result<Option<crate::repository_generation::RepositoryView>, RiftError> {
        self.repository
            .get()
            .map(|attached| {
                crate::repository_generation::RepositoryView::open(
                    Arc::clone(&attached.content),
                    &attached.location,
                    owner,
                    policy,
                )
            })
            .transpose()
    }

    /// Selects semantic replay candidates for a local owner and index policy.
    ///
    /// # Errors
    /// Returns a storage error if the checkout registration cannot be opened.
    pub fn with_repository_replay(
        mut self,
        owner: &rift_protocol::identity::SymbolNamespace,
        policy: &str,
    ) -> Result<Self, RiftError> {
        self.replay = self.repository_view(owner, policy)?;
        Ok(self)
    }

    pub(crate) fn semantic_candidate(
        &self,
        path: &rift_core::ProjectPath,
        source: &FileKey,
        context: &Arc<rift_analysis::StaticReplayContext>,
    ) -> Option<Arc<[u8]>> {
        self.replay
            .as_ref()?
            .semantic_candidate(path, source, context)
            .ok()
            .flatten()
    }

    /// Flushes accepted provider facts to the repository's index.
    ///
    /// # Errors
    /// Returns a database error when the pending records cannot be written.
    pub fn flush_repository(&self) -> Result<(), RiftError> {
        self.content()
            .map_or(Ok(()), |repository| repository.flush())
    }

    /// Schedules a repository write after an in-memory publication.
    pub fn schedule_repository_flush(&self) {
        if let Some(repository) = self.content() {
            repository.schedule_flush();
        }
    }

    /// Returns the shared index path of the Git repository containing `root`.
    ///
    /// # Errors
    /// Returns a history error if repository discovery fails.
    pub fn repository_database_path(root: &Path) -> Result<Option<PathBuf>, RiftError> {
        match rift_history::Repository::open(root) {
            Ok(repository) => Ok(Some(Self::index_path_in(&repository))),
            Err(error) if rift_history::is_live_only(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// The shared index path when the caller already located the repository.
    #[must_use]
    pub fn index_path_in(repository: &rift_history::Repository) -> PathBuf {
        RepositoryContent::path(repository.common_directory())
    }

    /// Removes outdated analyzer data and views of deleted checkouts once a read
    /// finds either. Reports removal and disk reclamation through `action`.
    ///
    /// # Errors
    /// Reports an unreadable registration or repository index.
    pub fn prune_checkouts(
        repository: &rift_history::Repository,
        action: &dyn Fn(&'static str, Option<(usize, usize)>),
    ) -> Result<(), RiftError> {
        let path = Self::index_path_in(repository);
        if !path.try_exists().map_err(|error| {
            crate::repository_content::storage_error(&path, "locate index", error)
        })? {
            return Ok(());
        }
        RepositoryContent::prune(&path, repository.common_directory(), action).map_err(|error| {
            crate::repository_content::storage_error(&path, "prune checkouts", error)
        })
    }

    /// Compacts the saved provider facts and generations of the repository containing `root`.
    ///
    /// # Errors
    /// Returns a repository discovery or database error if compaction cannot finish.
    pub fn compact_repository(root: &Path) -> Result<bool, RiftError> {
        Self::compact_repository_with_progress(root, &|_| {})
    }

    /// Compacts the repository and reports each completed search table.
    ///
    /// # Errors
    /// Returns a repository discovery or database error if compaction cannot finish.
    pub fn compact_repository_with_progress(
        root: &Path,
        progress: &dyn Fn(rift_protocol::lock::IndexCompactStep),
    ) -> Result<bool, RiftError> {
        let repository = match rift_history::Repository::open(root) {
            Ok(repository) => repository,
            Err(error) if rift_history::is_live_only(&error) => return Ok(false),
            Err(error) => return Err(error),
        };
        Self::compact_in(repository.common_directory(), progress)
    }

    /// Compacts the admitted common directory's shared index.
    ///
    /// # Errors
    /// Returns a database error when compaction cannot finish.
    pub fn compact_in(
        common: &Path,
        progress: &dyn Fn(rift_protocol::lock::IndexCompactStep),
    ) -> Result<bool, RiftError> {
        let path = RepositoryContent::path(common);
        if !path.exists() {
            return Ok(false);
        }
        RepositoryContent::compact(&path, common, progress)?;
        Ok(true)
    }

    pub(crate) fn restore(
        &self,
        identity: &FileKey,
        source: (&str, FileKey),
        context: (SyntaxLimits, u8),
        provider: &dyn SyntaxProvider,
    ) -> Option<Arc<SyntaxFacts>> {
        let facts = self
            .content()
            .filter(|_| is_registered_provider(provider))?
            .restore(identity, source, context, provider)?;
        #[cfg(feature = "fixtures")]
        self.restored.fetch_add(1, Ordering::Relaxed);
        Some(facts)
    }

    /// File facts this cache read from the repository database.
    #[cfg(feature = "fixtures")]
    #[must_use]
    pub fn restored_files(&self) -> u64 {
        self.restored.load(Ordering::Relaxed)
    }

    /// The first key from `key` on, over the contents found under its stat record, that names
    /// no other bytes than `bytes` in the repository's store. A key that holds no stat record
    /// names one content and answers itself.
    pub(crate) fn unshared_key(&self, mut key: FileKey, bytes: &[u8]) -> FileKey {
        let Some(repository) = self.content() else {
            return key;
        };
        if !matches!(key.capture_identity(), Some(FileIdentity::Stat(_))) {
            return key;
        }
        while repository.stores_other_bytes(&key, bytes) {
            key = key.rewritten();
        }
        key
    }

    /// Whether the repository content table holds the syntax facts `restore` would answer
    /// for `identity`. Reads no payload.
    pub(crate) fn holds_syntax(
        &self,
        identity: &FileKey,
        context: (SyntaxLimits, u8),
        provider: &dyn SyntaxProvider,
    ) -> bool {
        self.content()
            .filter(|_| is_registered_provider(provider))
            .is_some_and(|content| content.holds(identity, context, provider))
    }

    /// Whether the seed of the default branch `head` over `commits_max` commits under
    /// `policy` finished in this repository's content table, for any checkout.
    pub(crate) fn syntax_seeded(&self, head: &str, commits_max: usize, policy: &str) -> bool {
        self.content()
            .is_some_and(|content| content.seeded(head, commits_max, policy))
    }

    /// Records the finished seed of `head`, once every fact of it is flushed.
    ///
    /// # Errors
    /// Returns a database error when the record cannot be written.
    pub(crate) fn mark_syntax_seeded(
        &self,
        head: &str,
        commits_max: usize,
        policy: &str,
    ) -> Result<(), RiftError> {
        self.content().map_or(Ok(()), |content| {
            content.mark_seeded(head, commits_max, policy)
        })
    }

    pub(crate) fn remember(
        &self,
        identity: &FileKey,
        context: (SyntaxLimits, u8),
        provider: &dyn SyntaxProvider,
        facts: &Arc<SyntaxFacts>,
        entries_max: usize,
        reused: bool,
    ) {
        if let Some(repository) = self.content()
            && is_registered_provider(provider)
        {
            repository.remember(identity, context, provider, facts, entries_max, reused);
        }
    }

    /// A single file may use up to an eighth of the budget for declarations.
    /// Apply this to the complete file, including facts from an earlier build.
    pub(crate) fn check_declarations(
        &self,
        path: &ProjectPath,
        count: usize,
    ) -> Result<(), RiftError> {
        let declarations = u64::try_from(count).unwrap_or(u64::MAX);
        let limit = self
            .memory_limit
            .unwrap_or(rift_protocol::configuration::SERVER_MEMORY_DEFAULT);
        if declarations.saturating_mul(DECLARATION_BYTES) > limit / 8 {
            return errors::index::workspace_syntax()
                .path(path)
                .cause(errors::core::server_memory_limit().error())
                .fail();
        }
        Ok(())
    }

    /// Evict optional walks before assembling a large graph across all files.
    pub(crate) fn make_room_for_graph(&self, declarations: u64) {
        if self.under_pressure()
            || self
                .memory_limit
                .is_some_and(|limit| declarations.saturating_mul(DECLARATION_BYTES) > limit / 2)
        {
            let mut trees = self.held_trees();
            trees.release_ahead();
            self.held_size.record(&trees);
        }
    }

    /// Keep a small share of the server for incremental parsing. A tree
    /// duplicates the source and walk already in the index, and outlives
    /// the parser reservation. All worktrees share this allowance.
    fn tree_budget(&self) -> u64 {
        self.memory_limit
            .map_or(self.syntax_memory.limit(), |limit| limit / 16)
    }

    /// Avoid building an optional walk when even the estimated parser
    /// storage would fill the pool. Check actual retained bytes on insertion.
    fn room_ahead(&self, source: &str) -> bool {
        let needed = crate::syntax_memory::parser_allowance(source)
            .saturating_sub(u64::try_from(source.len()).unwrap_or(u64::MAX));
        self.held_trees().total().saturating_add(needed) <= self.tree_budget()
    }

    /// Every large parse reserves working space, even if the pool cannot keep the result.
    pub(crate) fn analyze_edited(
        &self,
        source: SyntaxSource<'_>,
        provider: &dyn SyntaxProvider,
        limits: SyntaxLimits,
        cancelled: &(dyn Fn() -> bool + Sync),
        edited: bool,
    ) -> Result<SyntaxDocument, RiftError> {
        let keep = source.text.len() >= HELD_FILE_BYTES_MIN
            && is_registered_provider(provider)
            && (edited
                || (source.text.len() >= crate::held_trees::HELD_ON_BUILD_BYTES_MIN
                    && self.room_ahead(source.text)));
        if !keep {
            return self.analyze_unheld(source, provider, limits, cancelled);
        }
        self.analyze_held(
            source,
            provider,
            limits,
            cancelled,
            edited,
            &self.syntax_memory.for_publication(),
        )
        .0
    }

    /// Reserve the same parser space without retaining a tree for a later edit.
    pub(crate) fn analyze_unheld(
        &self,
        source: SyntaxSource<'_>,
        provider: &dyn SyntaxProvider,
        limits: SyntaxLimits,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<SyntaxDocument, RiftError> {
        if source.text.len() < HELD_FILE_BYTES_MIN {
            return provider.analyze(source, limits);
        }
        rift_tracing::traced!(
            component = "index",
            operation = "index.analyze_edited",
            bytes = source.text.len(),
            {
                self.syntax_memory.for_publication().analyze(
                    source,
                    cancelled,
                    &mut HeldTree::default(),
                    |_| provider.analyze(source, limits),
                )
            }
        )
    }

    fn analyze_held(
        &self,
        source: SyntaxSource<'_>,
        provider: &dyn SyntaxProvider,
        limits: SyntaxLimits,
        cancelled: &(dyn Fn() -> bool + Sync),
        edited: bool,
        memory: &crate::syntax_memory::SyntaxMemory,
    ) -> (Result<SyntaxDocument, RiftError>, bool) {
        let mut held = if edited {
            let mut trees = self.held_trees();
            let held = trees.take(source.path, provider);
            self.held_size.record(&trees);
            held
        } else {
            HeldTree::default()
        };
        #[cfg(test)]
        if !held.is_empty() {
            self.edits_through_a_tree.fetch_add(1, Ordering::Relaxed);
        }
        let document = rift_tracing::traced!(
            component = "index",
            operation = "index.analyze_edited",
            bytes = source.text.len(),
            {
                memory.analyze(source, cancelled, &mut held, |held| {
                    provider.analyze_held(source, limits, held)
                })
            }
        );
        if document.as_ref().is_err_and(|error| {
            matches!(
                error.slug(),
                errors::core::server_memory_limit::SLUG | errors::index::workspace_cancelled::SLUG
            )
        }) {
            return (document, false);
        }
        let limit = self.tree_budget();
        let mut trees = self.held_trees();
        let kept = if edited {
            trees.hold(source.path, provider, limit, held);
            trees.contains(source.path, provider)
        } else {
            trees.hold_ahead(source.path, provider, limit, held)
        };
        self.held_size.record(&trees);
        (document, kept)
    }

    /// Idle preparation never displaces a tree kept for an edited file.
    pub(crate) fn hold_ahead(
        &self,
        source: SyntaxSource<'_>,
        provider: &dyn SyntaxProvider,
        limits: SyntaxLimits,
    ) -> bool {
        if self.under_pressure()
            || self
                .memory_limit
                .is_some_and(|limit| rift_tracing::server_memory_bytes() >= limit / 2)
            || !is_registered_provider(provider)
            || self.held_trees().contains(source.path, provider)
            || !self.room_ahead(source.text)
        {
            return false;
        }
        self.analyze_held(
            source,
            provider,
            limits,
            &|| false,
            false,
            &self.syntax_memory,
        )
        .1
    }

    fn held_trees(&self) -> MutexGuard<'_, HeldTrees> {
        self.held_trees
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn get(
        &self,
        identity: &FileKey,
        context: (SyntaxLimits, u8),
        provider: &dyn SyntaxProvider,
    ) -> (Option<Arc<String>>, Option<Arc<SyntaxFacts>>) {
        if !is_registered_provider(provider) {
            return (None, None);
        }
        let key = content_key(identity, context, provider);
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.entries.get(&key).map_or((None, None), |entry| {
            (entry.source.upgrade(), entry.syntax.upgrade())
        })
    }

    pub(crate) fn insert(
        &self,
        identity: &FileKey,
        context: (SyntaxLimits, u8),
        provider: &dyn SyntaxProvider,
        source: &Arc<String>,
        syntax: &Arc<SyntaxFacts>,
        entries_max: usize,
    ) -> (Arc<String>, Arc<SyntaxFacts>) {
        if entries_max == 0 || !is_registered_provider(provider) {
            return (Arc::clone(source), Arc::clone(syntax));
        }
        let key = content_key(identity, context, provider);
        let mut state = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.insertions_since_prune = state.insertions_since_prune.saturating_add(1);
        let prune_interval = entries_max
            .max(state.entries.capacity())
            .max(CACHE_PRUNE_INTERVAL);
        if state.entries.len() >= entries_max && state.insertions_since_prune >= prune_interval {
            state.entries.retain(|_, entry| {
                entry.source.strong_count() > 0 || entry.syntax.strong_count() > 0
            });
            state.insertions_since_prune = 0;
        }
        let shared_source = state
            .entries
            .get(&key)
            .and_then(|entry| entry.source.upgrade())
            .unwrap_or_else(|| Arc::clone(source));
        let shared_syntax = state
            .entries
            .get(&key)
            .and_then(|entry| entry.syntax.upgrade())
            .unwrap_or_else(|| Arc::clone(syntax));
        if state.entries.len() > entries_max {
            let mut retained_entries = 0;
            state.entries.retain(|candidate, _| {
                if candidate == &key {
                    true
                } else if retained_entries < entries_max.saturating_sub(1) {
                    retained_entries += 1;
                    true
                } else {
                    false
                }
            });
        }
        if !state.entries.contains_key(&key) {
            while state.entries.len() >= entries_max {
                if let Some(expired) = state.entries.keys().next().cloned() {
                    state.entries.remove(&expired);
                } else {
                    break;
                }
            }
        }
        state.entries.insert(
            key,
            ContentEntry {
                source: Arc::downgrade(&shared_source),
                syntax: Arc::downgrade(&shared_syntax),
            },
        );
        self.entry_count.store(
            u64::try_from(state.entries.len()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
        (shared_source, shared_syntax)
    }

    #[cfg(test)]
    pub(crate) fn entry_count(&self) -> usize {
        self.state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .len()
    }
}

fn content_key(
    identity: &FileKey,
    (limits, path_mode): (SyntaxLimits, u8),
    provider: &dyn SyntaxProvider,
) -> ContentKey {
    ContentKey {
        identity: identity.clone(),
        language_identity: std::ptr::from_ref(provider.language()).cast::<()>() as usize,
        path_mode,
        limits,
        analyzer: std::ptr::from_ref(provider).cast::<()>() as usize,
    }
}

fn is_registered_provider(provider: &dyn SyntaxProvider) -> bool {
    registry::provider_for_language(provider.language())
        .is_some_and(|registered| std::ptr::eq(provider, registered))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rift_protocol::file_identity::GitBlobId;

    fn identity(id: u8, length: usize) -> FileKey {
        FileKey::captured(
            Path::new("lib.rs"),
            FileIdentity::Blob {
                id: GitBlobId::from_bytes([id; 20]),
                length: u64::try_from(length).expect("source length"),
            },
        )
    }
    use rift_syntax::RustSyntaxProvider;

    #[test]
    fn stat_cache_keys_distinguish_paths_and_replacement_files()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let first = directory.path().join("first.rs");
        let alias = directory.path().join("alias.rs");
        let replacement = directory.path().join("replacement.rs");
        let text = "pub fn beacon() {}\n";
        std::fs::write(&first, text)?;
        std::fs::hard_link(&first, &alias)?;
        let capture = |path: &Path| -> Result<_, std::io::Error> {
            Ok(FileKey::captured(
                path,
                FileIdentity::Stat(rift_protocol::file_identity::FileStat::of(
                    &std::fs::metadata(path)?,
                )),
            ))
        };
        let first_key = capture(&first)?;
        let alias_key = capture(&alias)?;
        std::fs::write(&replacement, text)?;
        // NTFS tunnels the creation time of a name replaced within seconds and may record the
        // same modification tick, so the replacement carries a later modification time of its
        // own: the keys must tell apart any stat that differs, on every platform.
        let later = std::fs::metadata(&first)?.modified()? + std::time::Duration::from_secs(2);
        std::fs::File::options()
            .write(true)
            .open(&replacement)?
            .set_modified(later)?;
        std::fs::rename(&replacement, &first)?;
        let replacement_key = capture(&first)?;
        let provider = registry::provider_for_extension("rs").ok_or("Rust provider")?;
        let path = ProjectPath::new("first.rs")?;
        let limits = SyntaxLimits::default();
        let syntax = provider
            .analyze(
                SyntaxSource {
                    path: &path,
                    text,
                    identity: Some(&FileKey::released(
                        "fixture-record".into(),
                        "7".into(),
                        "source".into(),
                    )),
                },
                limits,
            )?
            .into_facts();
        let cache = WorkspaceContentCache::default();
        let sources = [first_key, alias_key, replacement_key].map(|key| {
            let source = Arc::new(text.to_owned());
            let (retained, _) = cache.insert(&key, (limits, 0), provider, &source, &syntax, 8);
            assert!(Arc::ptr_eq(&retained, &source));
            (key, source)
        });
        assert_eq!(cache.entry_count(), 3);
        for (key, source) in sources {
            let (retained, _) = cache.get(&key, (limits, 0), provider);
            assert!(Arc::ptr_eq(&retained.expect("captured source"), &source));
            assert!(
                cache
                    .get(&key, (limits.for_index(), 0), provider)
                    .0
                    .is_none()
            );
        }
        Ok(())
    }

    #[test]
    fn a_build_manifest_is_parsed_once_for_each_text() {
        let cache = WorkspaceContentCache::default();
        let path = ProjectPath::new("one/Cargo.toml").expect("path");
        let manifest =
            |name: &str| Arc::new(format!("[package]\nname = '{name}'\nversion = '0.1.0'\n"));
        let limits = SyntaxLimits::DEFAULT;
        let first = manifest("one");
        let read = cache
            .build_path_request(&path, &first, limits)
            .expect("the library root is requested");
        let again = cache
            .clone()
            .build_path_request(&path, &first, limits)
            .expect("the held request");
        assert!(Arc::ptr_eq(&read, &again));

        let edited = manifest("two");
        let current = cache
            .build_path_request(&path, &edited, limits)
            .expect("the edited manifest requests its root");
        assert!(!Arc::ptr_eq(&read, &current));

        // A text that requests nothing is held as such, and a bound is part of the answer.
        let library = Arc::new("[package]\nname = 'one'\n[lib]\npath = 'lib.rs'\n".to_owned());
        assert!(cache.build_path_request(&path, &library, limits).is_none());
        let small = SyntaxLimits::new(8, 64, 512).expect("syntax bounds");
        assert!(cache.build_path_request(&path, &edited, small).is_none());
        assert!(cache.build_path_request(&path, &edited, limits).is_some());
    }

    #[test]
    fn a_large_edited_file_answers_as_a_whole_parse_does() {
        let provider = registry::provider_for_extension("rs").expect("the Rust provider");
        let path = ProjectPath::new("large.rs").expect("path");
        let limits = SyntaxLimits::DEFAULT;
        let function = "pub fn beacon() -> &'static str {\n    \"A long line of light.\"\n}\n";
        let mut text = function.repeat(HELD_FILE_BYTES_MIN / function.len() + 1);
        let cache = WorkspaceContentCache::default();
        for name in ["first", "second"] {
            let middle = function.len() * 100;
            text.insert_str(middle, &format!("pub struct {name};\n"));
            let source = SyntaxSource {
                path: &path,
                text: &text,
                identity: None,
            };
            assert_eq!(
                cache
                    .analyze_edited(source, provider, limits, &|| false, true)
                    .expect("facts"),
                provider.analyze(source, limits).expect("facts"),
            );
            let held = cache.held_trees().take(&path, provider);
            assert!(!held.is_empty(), "the edit left its tree");
            cache
                .held_trees()
                .hold(&path, provider, cache.syntax_memory.limit(), held);
        }
    }

    #[test]
    fn trees_for_future_edits_leave_room_for_the_graph() {
        let provider = registry::provider_for_extension("rs").expect("Rust");
        let cache = WorkspaceContentCache {
            memory_limit: Some(64 << 20),
            ..WorkspaceContentCache::default()
        };
        let limits = SyntaxLimits::DEFAULT.for_index();
        let text = format!("fn beacon() {{}}{}", " ".repeat(3 << 19));
        let paths =
            ["first.rs", "second.rs", "third.rs"].map(|name| ProjectPath::new(name).expect("path"));
        for path in &paths {
            let source = SyntaxSource {
                path,
                text: &text,
                identity: None,
            };
            let document = cache
                .analyze_edited(source, provider, limits, &|| false, false)
                .expect("syntax");
            assert_eq!(document.symbols()[0].name, "beacon");
        }
        let held = |path| cache.held_trees().contains(path, provider);
        assert!(held(&paths[0]));
        assert!(held(&paths[1]));
        assert!(
            !held(&paths[2]),
            "initial parse spent the graph's share on trees"
        );
        let source = SyntaxSource {
            path: &paths[2],
            text: &text,
            identity: None,
        };
        assert!(!cache.hold_ahead(source, provider, limits));
        cache
            .analyze_edited(source, provider, limits, &|| false, true)
            .expect("edit");
        assert!(held(&paths[2]), "an edit takes priority over an idle tree");
        assert!(held(&paths[0]));
        assert!(!held(&paths[1]), "most recent speculative parse goes first");
        assert!(cache.held_trees().total() <= cache.tree_budget());
    }

    #[test]
    fn trees_for_future_edits_leave_room_under_pressure() -> Result<(), Box<dyn std::error::Error>>
    {
        let cache = WorkspaceContentCache::default();
        let root = tempfile::tempdir()?;
        let text = format!("fn beacon() {{}}{}", " ".repeat(1 << 20));
        let provider = registry::provider_for_extension("rs").expect("Rust");
        let edited = ProjectPath::new("edited.rs")?;
        let ahead = ProjectPath::new("ahead.rs")?;
        for (path, changed) in [(&edited, true), (&ahead, false)] {
            cache.analyze_edited(
                SyntaxSource {
                    path,
                    text: &text,
                    identity: None,
                },
                provider,
                SyntaxLimits::DEFAULT.for_index(),
                &|| false,
                changed,
            )?;
            assert!(cache.held_trees().contains(path, provider));
        }
        std::fs::write(root.path().join("lib.rs"), "pub fn visible() {}")?;
        let mut build = crate::WorkspaceIndexPreparation::new(
            root.path(),
            crate::WorkspaceIndexLimits::default(),
            &rift_core::TextFileInclusion::default(),
            &rift_core::LanguageFileSelections::default(),
        )?
        .with_content_cache(cache.clone());
        let total = build.discover(&rift_core::SourceVisibility::default(), &|| false)?;
        cache.pressure.store(1, Ordering::Release);
        let index = build.advance_to(total, &|| false)?;
        assert_eq!(index.symbols("visible")?.len(), 1);
        assert!(cache.held_trees().contains(&edited, provider));
        assert!(!cache.held_trees().contains(&ahead, provider));
        Ok(())
    }

    #[test]
    fn alternating_five_mib_edits_take_both_trees() {
        let provider = registry::provider_for_extension("rs").expect("Rust");
        let paths = ["first.rs", "second.rs"].map(|path| ProjectPath::new(path).expect("path"));
        let cache = WorkspaceContentCache::default();
        let padding = " ".repeat(5 << 20);
        for (round, name) in ["one", "two", "one"].into_iter().enumerate() {
            let text = format!("fn {name}() {{}}{padding}");
            for path in &paths {
                let source = SyntaxSource {
                    path,
                    text: &text,
                    identity: None,
                };
                cache
                    .analyze_edited(
                        source,
                        provider,
                        SyntaxLimits::DEFAULT.for_index(),
                        &|| false,
                        round != 0,
                    )
                    .expect("document");
            }
            assert_eq!(
                cache.edits_through_a_tree.load(Ordering::Relaxed),
                u64::try_from(round * 2).expect("round")
            );
        }
    }

    #[test]
    fn a_cancelled_parser_does_not_leave_a_tree() {
        let provider = registry::provider_for_extension("rs").expect("Rust");
        let path = ProjectPath::new("source.rs").expect("path");
        let cache = WorkspaceContentCache::default();
        let text = "fn kept() {}\n".repeat(25_000);
        let source = SyntaxSource {
            path: &path,
            text: &text,
            identity: None,
        };
        let polls = AtomicU64::new(0);
        let result = cache.analyze_edited(
            source,
            provider,
            SyntaxLimits::DEFAULT.for_index(),
            &|| polls.fetch_add(1, Ordering::Relaxed) != 0,
            true,
        );
        assert_eq!(
            result.expect_err("cancelled").slug(),
            errors::index::workspace_cancelled::SLUG
        );
        assert!(polls.load(Ordering::Relaxed) >= 2);
        assert!(!cache.held_trees().contains(&path, provider));
    }

    #[test]
    fn worktrees_share_the_held_files_and_report_their_bytes()
    -> Result<(), Box<dyn std::error::Error>> {
        let (recorder, _drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let directory = tempfile::tempdir()?;
        let provider = registry::provider_for_extension("py").expect("the Python provider");
        let path = ProjectPath::new("large.py")?;
        let statement = "limit = 1\n";
        let text = statement.repeat(HELD_FILE_BYTES_MIN / statement.len() + 1);
        let cache = WorkspaceContentCache::default();
        let source = SyntaxSource {
            path: &path,
            text: &text,
            identity: None,
        };
        for name in ["main", "linked"] {
            let root = directory.path().join(name);
            std::fs::create_dir(&root)?;
            let worktree = cache.for_workspace(&root)?;
            worktree.analyze_edited(
                source,
                provider,
                SyntaxLimits::new(1 << 22, 1 << 20, 512)?,
                &|| false,
                true,
            )?;
        }
        let metrics = recorder.metrics();
        let size = |name| {
            let labels = [("cache.name", name)];
            let series = metrics.find("cache.held.size", &labels).expect("a reading");
            series.value().clone()
        };
        let bytes = u32::try_from(text.len())?;
        assert_eq!(
            size("HeldSources"),
            rift_tracing::SeriesValue::Sum(f64::from(bytes)),
            "both worktrees hold the file once",
        );
        assert_ne!(size("HeldTrees"), rift_tracing::SeriesValue::Sum(0.0));
        assert_ne!(size("HeldRows"), rift_tracing::SeriesValue::Sum(0.0));
        Ok(())
    }

    #[test]
    fn linked_worktree_restores_facts_after_the_first_cache_is_dropped()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let main = directory.path().join("main");
        let linked = directory.path().join("linked");
        std::fs::create_dir(&main)?;
        rift_history::fixture::init(&main);
        let source = "pub fn beacon() {}\n";
        std::fs::write(main.join("lib.rs"), source)?;
        rift_history::fixture::commit_all(&main, "baseline");
        rift_history::fixture::git(
            &main,
            &[
                "worktree",
                "add",
                "--detach",
                linked.to_str().ok_or("fixture path")?,
            ],
        );
        let provider = registry::provider_for_extension("rs").ok_or("Rust provider")?;
        let path = ProjectPath::new("lib.rs")?;
        let limits = SyntaxLimits::default();
        let file_key = identity(7, source.len());
        let facts = provider
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: source,
                    identity: Some(&FileKey::released(
                        "fixture-record".into(),
                        "7".into(),
                        "source".into(),
                    )),
                },
                limits,
            )?
            .into_facts();
        let cache = WorkspaceContentCache::default().for_workspace(&main)?;
        cache.remember(&file_key, (limits, 0), provider, &facts, 2, false);
        cache.flush_repository()?;
        drop(cache);

        let cache = WorkspaceContentCache::default().for_workspace(&linked)?;
        let restored = cache
            .restore(
                &file_key,
                (
                    source,
                    FileKey::released("fixture-record".into(), "7".into(), "source".into()),
                ),
                (limits, 0),
                provider,
            )
            .ok_or("saved syntax")?;
        assert_eq!(restored.as_ref(), facts.as_ref());
        assert!(!Arc::ptr_eq(&restored, &facts));
        assert!(
            cache.holds_syntax(&file_key, (limits, 0), provider),
            "a linked worktree finds the saved facts without reading them"
        );
        assert!(!cache.holds_syntax(&file_key, (limits, 1), provider));
        assert!(!cache.holds_syntax(&file_key, (limits.for_index(), 0), provider));
        assert!(!cache.holds_syntax(&identity(9, source.len()), (limits, 0), provider));
        assert!(
            cache
                .restore(
                    &file_key,
                    (
                        source,
                        FileKey::released("fixture-record".into(), "7".into(), "source".into())
                    ),
                    (limits, 1),
                    provider
                )
                .is_none()
        );
        let moved = identity(9, source.len());
        assert!(
            cache
                .restore(
                    &moved,
                    (
                        source,
                        FileKey::released("fixture-record".into(), "7".into(), "source".into())
                    ),
                    (limits, 0),
                    provider
                )
                .is_none(),
            "the same bytes under another identity key are parsed again"
        );
        let main_repo = rift_history::Repository::open(&main)?;
        let linked_repo = rift_history::Repository::open(&linked)?;
        assert_eq!(main_repo.common_directory(), linked_repo.common_directory());
        assert!(RepositoryContent::path(main_repo.common_directory()).is_file());
        Ok(())
    }

    #[test]
    fn custom_provider_with_shipped_language_does_not_reuse_registered_facts() {
        let registered = registry::provider_for_extension("rs").expect("Rust provider");
        let custom = RustSyntaxProvider::default();
        assert_eq!(registered.language(), custom.language());
        assert!(!is_registered_provider(&custom));

        let path = ProjectPath::new("src/lib.rs").expect("source path");
        let source = Arc::new("pub fn beacon() {}\n".to_owned());
        let syntax = registered
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: &source,
                    identity: Some(&FileKey::released(
                        "fixture-record".into(),
                        "7".into(),
                        "source".into(),
                    )),
                },
                SyntaxLimits::default(),
            )
            .expect("source parses")
            .into_facts();
        let file_key = identity(7, source.len());
        let cache = WorkspaceContentCache::default();
        cache.insert(
            &file_key,
            (SyntaxLimits::default(), 0),
            registered,
            &source,
            &syntax,
            4,
        );

        let (custom_source, custom_syntax) =
            cache.get(&file_key, (SyntaxLimits::default(), 0), &custom);
        assert!(custom_source.is_none());
        assert!(custom_syntax.is_none());
        let (registered_source, registered_syntax) =
            cache.get(&file_key, (SyntaxLimits::default(), 0), registered);
        assert!(registered_source.is_some());
        assert!(registered_syntax.is_some());
        assert_eq!(cache.entry_count(), 1);
    }

    #[test]
    fn lowering_entry_bound_trims_in_one_pass_and_keeps_requested_facts() {
        let provider = registry::provider_for_extension("rs").expect("Rust provider");
        let path = ProjectPath::new("src/cache.rs").expect("source path");
        let limits = SyntaxLimits::default();
        let cache = WorkspaceContentCache::default();
        let mut live = Vec::new();

        for index in 0..128 {
            let source = Arc::new(format!("pub fn beacon_{index}() {{}}\n"));
            let syntax = provider
                .analyze(
                    SyntaxSource {
                        path: &path,
                        text: &source,
                        identity: Some(&FileKey::released(
                            "fixture-record".into(),
                            "7".into(),
                            "source".into(),
                        )),
                    },
                    limits,
                )
                .expect("source parses")
                .into_facts();
            let file_key = identity(u8::try_from(index).expect("fixture id"), source.len());
            cache.insert(&file_key, (limits, 0), provider, &source, &syntax, 128);
            live.push((file_key, source, syntax));
        }
        assert_eq!(cache.entry_count(), 128);

        let (file_key, source, syntax) = live.last().expect("last live source");
        let (shared_source, shared_syntax) =
            cache.insert(file_key, (limits, 0), provider, source, syntax, 8);

        assert_eq!(cache.entry_count(), 8);
        assert!(Arc::ptr_eq(source, &shared_source));
        assert!(Arc::ptr_eq(syntax, &shared_syntax));
        assert_eq!(shared_source.as_str(), "pub fn beacon_127() {}\n");
        assert_eq!(shared_syntax.symbols()[0].name, "beacon_127");
        let (reused_source, reused_syntax) = cache.get(file_key, (limits, 0), provider);
        assert!(Arc::ptr_eq(
            &reused_source.expect("cached source remains live"),
            source
        ));
        assert!(Arc::ptr_eq(
            &reused_syntax.expect("cached syntax remains live"),
            syntax
        ));
    }

    #[test]
    fn entry_count_observation_follows_cache_clones_and_bound()
    -> Result<(), rift_tracing::LogFilterError> {
        let (recorder, _drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let provider = registry::provider_for_extension("rs").expect("Rust provider");
        let path = ProjectPath::new("src/cache.rs").expect("source path");
        let limits = SyntaxLimits::default();
        let cache = WorkspaceContentCache::default();
        let clone = cache.clone();
        let mut live = Vec::new();

        for index in 0..3 {
            let source = Arc::new(format!("pub fn beacon_{index}() {{}}\n"));
            let syntax = provider
                .analyze(
                    SyntaxSource {
                        path: &path,
                        text: &source,
                        identity: Some(&FileKey::released(
                            "fixture-record".into(),
                            "7".into(),
                            "source".into(),
                        )),
                    },
                    limits,
                )
                .expect("source parses")
                .into_facts();
            cache.insert(
                &identity(u8::try_from(index).expect("fixture id"), source.len()),
                (limits, 0),
                provider,
                &source,
                &syntax,
                2,
            );
            live.push((source, syntax));
        }

        let labels = [("cache.name", "WorkspaceContentCache")];
        let held = recorder.metrics();
        let count = held
            .find("cache.entry.count", &labels)
            .expect("cache count is observed");
        assert_eq!(count.unit(), "{entry}");
        assert_eq!(count.scope_name(), env!("CARGO_PKG_NAME"));
        assert_eq!(count.value(), &rift_tracing::SeriesValue::Sum(2.0));

        drop(cache);
        let cloned = recorder.metrics();
        assert_eq!(
            cloned
                .find("cache.entry.count", &labels)
                .expect("clone keeps cache count observed")
                .value(),
            &rift_tracing::SeriesValue::Sum(2.0)
        );

        drop(clone);
        assert!(
            recorder
                .metrics()
                .find("cache.entry.count", &labels)
                .is_none(),
            "last cache clone removes its observation"
        );
        Ok(())
    }
    #[test]
    fn reftable_live_files_need_no_commit_seed_or_shared_store()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        if !rift_history::fixture::init_reftable(directory.path()) {
            return Ok(());
        }
        let cache = WorkspaceContentCache::default();
        cache.attach_repository(directory.path())?;
        assert!(!cache.has_repository());
        Ok(())
    }
}
