use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, OnceLock};

use rift_core::ProjectPath as CoreProjectPath;
use rift_core::{LanguageFileSelections, SourceVisibility, TextFileInclusion};
use rift_dependency::{DependencyContext, StandardLibrary};
pub(crate) use rift_error::RiftError;
use rift_error::errors;
use rift_history::Repository;
use rift_index::repository_generation::RepositoryRead;
use rift_index::{
    FileKey, FileRecord, IndexedFile, PathChange, PathChanges, ReadableSymbol, SymbolMatch,
    WorkspaceContentCache, WorkspaceFileKeys, WorkspaceIndex, WorkspaceIndexLimits,
    WorkspaceIndexPreparation, WorkspaceIndexWarning, WorkspaceRevision, WorkspaceSourcePolicy,
};
use rift_protocol::configuration::HistoryConfiguration;
use rift_protocol::dependencies::{
    DependenciesConfiguration, DependencyResolution, REQUESTED_PACKAGES_MAX, RequestedPackage,
};
use rift_protocol::map::WorkspaceMap;
use rift_protocol::read::{
    ExactKind, Language, PAGE_LIMIT_MAX, Pagination, ProjectPath, ReadWarning, RevisionId,
    SOURCE_WARNINGS_MAX, SearchScope, SourceAddress, Symbol, SymbolAddress, TextRange,
    TreeRevision,
};
use rift_protocol::revision::{Revision, RevisionPoint};
use rift_syntax::{ByteRange, SyntaxProvider, registry};

use crate::history::StoredHistory;

mod adjacent;
mod canonical;
mod captured;
mod committed;
mod edges;
mod flows;
mod holders;
mod named;
mod source_bytes;
mod symbol;
mod text_only;
use adjacent::HeldEdges;
pub use adjacent::{AddressEdges, AddressUses};
pub use canonical::{
    InventoryCoverage, LocalSymbolViewInput, LocalSymbolViews, RetainedViewLimits,
    StagedSourceState,
};
pub use captured::{CapturedEdge, CapturedEdges};
pub(crate) use committed::CommitRules;
use committed::CommitTrees;
pub use committed::{AwaitedCommit, CommitPreparation, ComparisonInProgress};
pub use edges::{CandidateEdgeProjection, page_candidate_edges};
pub use holders::DependencyHolders;
pub use named::NamedFacts;
pub use source_bytes::{SourceFiles, source_refusal};
pub use symbol::{ProjectUse, SymbolPresence};

/// Inputs for one cancellable current-tree read-service build.
pub struct ReadServiceBuild<'a> {
    /// Workspace root to index.
    pub root: &'a Path,
    /// Limits applied while indexing and reading.
    pub limits: WorkspaceIndexLimits,
    /// Accepted path visibility policy.
    pub visibility: &'a SourceVisibility,
    /// Accepted text and documentation file selection.
    pub text_inclusion: &'a TextFileInclusion,
    /// Accepted language path selections.
    pub languages: &'a LanguageFileSelections,
    /// History behavior served from this snapshot.
    pub history: HistoryConfiguration,
    /// Dependency context inputs and version probe behavior.
    pub dependencies: DependenciesConfiguration,
    /// Returns true when indexing work should stop.
    pub cancelled: &'a (dyn Fn() -> bool + Sync),
    /// Shared source and syntax facts cache for workspace builds.
    pub content_cache: Option<&'a WorkspaceContentCache>,
}

/// Whether a snapshot's dependency context is the one read for its file set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DependencyContextState {
    /// The context was read for the file set this snapshot serves.
    Known,
    /// The context reader failed. Reads of package facts report the cause.
    Failed(String),
    /// The context reader is still running.
    Pending,
}

/// The identity of the one dependency context read a pending snapshot awaits.
///
/// Snapshots that hold the same identity await the same read: no change between them
/// touched an input of the context or the set of languages it reads standard libraries
/// for, so the context that read answers holds for each of them.
#[derive(Debug, Clone)]
struct AwaitedContextRead(Arc<crate::dependency::VersionCommands>);

impl AwaitedContextRead {
    /// A read no other snapshot awaits.
    fn fresh() -> Self {
        Self(Arc::default())
    }
}

/// Immutable direct-filesystem workspace read service.
#[derive(Debug)]
pub struct ReadService {
    /// The index this snapshot answers from, shared with every snapshot that differs
    /// from it in dependency context alone.
    index: Arc<WorkspaceIndex>,
    tree_revision: String,
    /// The resolved commit this service serves, or null for the current tree.
    revision: Option<RevisionId>,
    /// The submodule and index selectors of the Git state this service serves; both empty
    /// for the current tree and for a workspace commit.
    source_state: SourceStateSelectors,
    /// The accepted `[providers.history]` table: whether symbol history is
    /// served from this snapshot, and how far its walks may reach.
    history: HistoryConfiguration,
    /// The compiled `[source]` policy this snapshot resolved: `Some` for the current
    /// tree, `None` for a revision snapshot, which has no filesystem tree to be
    /// visible in.
    source_policy: Option<Arc<WorkspaceSourcePolicy>>,
    /// The packages the workspace's manifests, lockfiles, and languages name, read from
    /// those files and shared across incremental rebuilds until one of them changes.
    /// Empty for a revision snapshot, which has no working tree to read.
    context: Arc<DependencyContext>,
    /// The context read this snapshot awaits, or `None` when `context` is the one read
    /// for its file set.
    awaited_context: Option<AwaitedContextRead>,
    /// The accepted `[dependencies]` table: the configured packages, and whether the
    /// standard library version probes run.
    dependency_configuration: DependenciesConfiguration,
    /// The history store symbol-history reads answer from, attached by the serving
    /// layer; with none attached, a timeline walks git per request.
    stored_history: OnceLock<StoredHistory>,
    /// The captured uses this snapshot read as edges: at the addresses reads asked for, and
    /// all of them once a read needs every one.
    captured_edges: HeldEdges,
    /// Distinct unnamed addresses in graph order, shared by reads of this index.
    blank_names: Arc<canonical::BlankNames>,
    /// The commits this checkout and its main checkout stand on, held over the index this
    /// snapshot reads the unchanged files from. The snapshots of one such index share them.
    commit_trees: Arc<CommitTrees>,
}

impl ReadService {
    /// Builds one in-memory snapshot from real workspace files, applying
    /// `visibility`'s `.gitignore` and `[source]` policy on top of the hard
    /// floor. `history` gates and bounds later symbol-history reads served
    /// from this snapshot. The dependency context reads the static inputs alone,
    /// as `[dependencies] resolution = "static"` does, so no version probe runs and
    /// the snapshot answers the same on every machine.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when root cannot be indexed within bounds.
    pub fn build(
        root: &Path,
        limits: WorkspaceIndexLimits,
        visibility: &SourceVisibility,
        text_inclusion: &TextFileInclusion,
        history: HistoryConfiguration,
    ) -> Result<Self, RiftError> {
        Self::build_with_languages(
            root,
            limits,
            visibility,
            text_inclusion,
            &LanguageFileSelections::default(),
            history,
            DependenciesConfiguration {
                resolution: DependencyResolution::Static,
                ..DependenciesConfiguration::default()
            },
        )
    }

    /// Builds one current-tree snapshot with configured language entries.
    ///
    /// `dependencies` names the configured packages, whether the standard library
    /// version probes run, and how long one probe may take.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when configuration or root cannot be indexed
    /// within bounds.
    pub fn build_with_languages(
        root: &Path,
        limits: WorkspaceIndexLimits,
        visibility: &SourceVisibility,
        text_inclusion: &TextFileInclusion,
        languages: &LanguageFileSelections,
        history: HistoryConfiguration,
        dependencies: DependenciesConfiguration,
    ) -> Result<Self, RiftError> {
        let cancelled = || false;
        Self::build_with_languages_cancellable(ReadServiceBuild {
            root,
            limits,
            visibility,
            text_inclusion,
            languages,
            history,
            dependencies,
            cancelled: &cancelled,
            content_cache: None,
        })
    }

    /// Builds one current-tree snapshot, checking `cancelled` between files.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when configuration or root cannot be indexed within bounds,
    /// or when indexing is cancelled.
    pub fn build_with_languages_cancellable(
        build: ReadServiceBuild<'_>,
    ) -> Result<Self, RiftError> {
        Self::build_with_owner(build, rift_protocol::identity::SymbolNamespace::Local)
    }

    /// Builds a current-tree snapshot under one fixed local owner, then reads its
    /// dependency context as the context reader of a served workspace does and shares
    /// the built index with it. A served workspace builds with
    /// [`Self::build_awaiting_context`] and reads the context off the build path.
    ///
    /// # Errors
    /// Returns [`RiftError`] for invalid owner, configuration, root, bounds, or cancellation.
    pub fn build_with_owner(
        build: ReadServiceBuild<'_>,
        owner: rift_protocol::identity::SymbolNamespace,
    ) -> Result<Self, RiftError> {
        let (root, cancelled) = (build.root, build.cancelled);
        let awaiting = Self::built(build, owner)?;
        let context = Self::dependency_context_for_policy(
            root,
            awaiting.filesystem_policy("read the dependency context")?,
            &awaiting,
            cancelled,
        )?;
        Ok(awaiting.with_dependency_context(Arc::new(context)))
    }

    /// Builds one current-tree snapshot that awaits its dependency context: no manifest
    /// is read and no version probe runs, so a probe that hangs holds no build. The
    /// snapshot holds the empty context until a later one shares its index with the
    /// context read for it; see [`Self::with_dependency_context`].
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when configuration or root cannot be indexed within bounds,
    /// or when indexing is cancelled.
    pub fn build_awaiting_context(build: ReadServiceBuild<'_>) -> Result<Self, RiftError> {
        Self::built(build, rift_protocol::identity::SymbolNamespace::Local)
    }

    /// Builds a current-tree snapshot that awaits its dependency context with the empty
    /// one. No build reads a context: [`Self::dependency_context_for_policy`] is the one
    /// read, and [`Self::with_dependency_context`] shares the index with its answer.
    fn built(
        build: ReadServiceBuild<'_>,
        owner: rift_protocol::identity::SymbolNamespace,
    ) -> Result<Self, RiftError> {
        let ReadServiceBuild {
            root,
            limits,
            visibility,
            text_inclusion,
            languages,
            history,
            dependencies,
            cancelled,
            content_cache,
        } = build;
        let limits = limits.with_record_size(dependencies.collection.record_size);
        let span = rift_tracing::info_span!(
            "index.build",
            component = "index",
            files_count = rift_tracing::empty!(),
            text_files_count = rift_tracing::empty!(),
            left_out_count = rift_tracing::empty!(),
            tree_revision = rift_tracing::empty!(),
            outcome = rift_tracing::empty!(),
        );
        span.in_scope(|| -> Result<Self, RiftError> {
            let index = WorkspaceIndex::build_with_owner(
                (root, owner),
                limits,
                visibility,
                text_inclusion,
                languages,
                content_cache,
                cancelled,
            )
            .inspect_err(|_| {
                span.record("outcome", "error");
            })?;
            let source_policy = index
                .content_cache()
                .path_rules()
                .policy(
                    root,
                    limits,
                    visibility,
                    (text_inclusion, languages),
                    cancelled,
                )
                .inspect_err(|_| {
                    span.record("outcome", "error");
                })?;
            let tree_revision = index.tree_revision();
            span.record("files_count", index.file_count());
            span.record("text_files_count", index.text_file_count());
            span.record("left_out_count", index.left_out_file_count());
            span.record("tree_revision", tree_revision.as_str());
            span.record("outcome", "ok");
            Ok(Self {
                index: Arc::new(index),
                tree_revision,
                revision: None,
                source_state: SourceStateSelectors::default(),
                history,
                source_policy: Some(Arc::new(source_policy)),
                context: Arc::new(DependencyContext::default()),
                awaited_context: Some(AwaitedContextRead::fresh()),
                dependency_configuration: dependencies,
                stored_history: OnceLock::new(),
                captured_edges: HeldEdges::default(),
                blank_names: Arc::default(),
                commit_trees: Arc::default(),
            })
        })
    }

    /// Serves one prepared immutable index without walking or reading the workspace again.
    ///
    /// The caller supplies the source policy and dependency context captured for the same
    /// selected file set. Partial publications use an empty dependency context until their
    /// full selected set is prepared.
    #[must_use]
    pub fn from_prepared_index(
        index: WorkspaceIndex,
        source_policy: Option<Arc<WorkspaceSourcePolicy>>,
        context: Arc<DependencyContext>,
        history: HistoryConfiguration,
        dependencies: DependenciesConfiguration,
    ) -> Self {
        let tree_revision = index.tree_revision();
        Self {
            index: Arc::new(index),
            tree_revision,
            revision: None,
            source_state: SourceStateSelectors::default(),
            history,
            source_policy,
            context,
            awaited_context: None,
            dependency_configuration: dependencies,
            stored_history: OnceLock::new(),
            captured_edges: HeldEdges::default(),
            blank_names: Arc::default(),
            commit_trees: Arc::default(),
        }
    }

    /// Only a pending snapshot can share its empty context with a new read.
    fn empty_context(&self) -> Arc<DependencyContext> {
        if self.awaited_context.is_some() {
            Arc::clone(&self.context)
        } else {
            Arc::default()
        }
    }

    /// The same snapshot with its dependency context marked as still being read.
    #[must_use]
    pub fn awaiting_dependency_context(mut self) -> Self {
        self.context = self.empty_context();
        self.awaited_context = Some(AwaitedContextRead::fresh());
        self
    }

    /// A snapshot over the same index with `context` as its known dependency context.
    ///
    /// The index is shared, not rebuilt: no file is read and no row is built again.
    #[must_use]
    pub fn with_dependency_context(&self, context: Arc<DependencyContext>) -> Self {
        Self {
            index: Arc::clone(&self.index),
            tree_revision: self.tree_revision.clone(),
            revision: self.revision.clone(),
            source_state: self.source_state.clone(),
            history: self.history.clone(),
            source_policy: self.source_policy.clone(),
            context,
            awaited_context: None,
            dependency_configuration: self.dependency_configuration.clone(),
            stored_history: self.carried_history(),
            captured_edges: HeldEdges::default(),
            blank_names: Arc::clone(&self.blank_names),
            commit_trees: Arc::clone(&self.commit_trees),
        }
    }

    /// Whether this snapshot's dependency context is known or still being read.
    #[must_use]
    pub fn dependency_context_state(&self) -> DependencyContextState {
        if self.awaited_context.is_some() {
            DependencyContextState::Pending
        } else if let Some(failure) = self
            .context
            .degradations()
            .iter()
            .find(|failure| failure.resolver == rift_dependency::Degraded::Context)
        {
            DependencyContextState::Failed(failure.reason.clone())
        } else {
            DependencyContextState::Known
        }
    }

    /// Whether this snapshot and `other` both await one and the same dependency context
    /// read, whose answer then holds for either.
    ///
    /// A rebuild keeps the read its base awaits when no changed path is a context input
    /// and the set of languages in the index stays the same; any other rebuild, and every
    /// rescan, awaits a read of its own.
    #[must_use]
    pub fn awaits_same_context_read(&self, other: &Self) -> bool {
        match (&self.awaited_context, &other.awaited_context) {
            (Some(own), Some(other)) => Arc::ptr_eq(&own.0, &other.0),
            _ => false,
        }
    }

    /// Reads dependency context through one compiled source policy, checking `cancelled`
    /// before each version probe and while each one runs.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] if the policy cannot list visible paths, dependency
    /// resolution refuses its configured input, or the read is cancelled; a cancelled read
    /// answers no context.
    pub fn dependency_context_for_policy(
        root: &Path,
        source_policy: &WorkspaceSourcePolicy,
        snapshot: &Self,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<DependencyContext, RiftError> {
        resolved_context(
            root,
            source_policy,
            &snapshot.dependency_configuration,
            snapshot
                .awaited_context
                .as_ref()
                .map(|read| read.0.as_ref()),
            cancelled,
        )
    }

    /// The version commands running for this snapshot at the request deadline.
    #[must_use]
    pub fn version_command_status(&self) -> String {
        if self.dependency_configuration.resolution
            == rift_protocol::dependencies::DependencyResolution::Static
        {
            return "This project disables version commands.".to_owned();
        }
        let running = self
            .awaited_context
            .as_ref()
            .map(|read| read.0.names())
            .unwrap_or_default();
        if running.is_empty() {
            "No version commands are running.".to_owned()
        } else {
            format!("Running version commands: {}.", running.join(", "))
        }
    }

    /// Every file's identity key and executable state, in project-path order.
    ///
    /// A request that captured the tree itself compares its capture with this to name the
    /// files that moved, instead of asking for the whole workspace.
    #[must_use]
    pub fn workspace_states(&self) -> WorkspaceFileKeys<rift_core::FileState> {
        self.index.file_states()
    }

    /// Effective bounds this index was built under.
    #[must_use]
    pub fn workspace_limits(&self) -> WorkspaceIndexLimits {
        self.index.limits()
    }

    /// Every file's captured identity this snapshot indexed, the files it left out included,
    /// in project-path order, without hashing any file again.
    #[must_use]
    pub fn file_keys(&self) -> WorkspaceFileKeys {
        self.index.file_keys()
    }

    /// What every file's lexical rows are derived from in this snapshot, the files it left
    /// out included, in project-path order.
    #[must_use]
    pub fn lexical_sources(&self) -> WorkspaceFileKeys<rift_index::LexicalSource> {
        self.index.lexical_sources()
    }

    /// Number of normalized symbol records captured across the workspace.
    #[must_use]
    pub fn symbol_count(&self) -> usize {
        self.index.symbol_count()
    }

    /// Workspace orientation snapshot: language totals, the directory tree indexed files sit
    /// under, the most-referenced symbols, entry points, and docs - computed once from this
    /// snapshot's already-loaded index.
    #[must_use]
    pub fn workspace_map(&self) -> WorkspaceMap {
        self.workspace_map_until(&|| false)
            .unwrap_or_else(|_| unreachable!("the map was never cancelled"))
    }

    /// Builds the map while the caller waits for it.
    ///
    /// # Errors
    /// Returns a cancelled read if the caller stopped waiting.
    pub fn workspace_map_until(
        &self,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<WorkspaceMap, RiftError> {
        crate::map::build_workspace_map(
            &self.index,
            &self.context,
            TreeRevision(self.tree_revision.clone()),
            cancelled,
        )
        .ok_or_else(|| errors::server::read_cancelled().error())
    }

    /// The packages of this publication, refreshed independently of its map structure.
    #[must_use]
    pub fn workspace_map_packages(&self) -> Vec<rift_protocol::map::MapPackage> {
        self.context
            .entries()
            .iter()
            .map(|entry| crate::map::map_package(&self.context, entry))
            .collect()
    }

    /// Observes installed language servers for this snapshot's captured source catalog.
    ///
    /// The caller runs this on the blocking publication lane and retains the result.
    /// It reuses the compiled source policy and never walks the project tree again.
    /// No language server is started.
    ///
    /// # Errors
    /// Returns the configuration or filesystem failure that prevented a recommendation.
    pub fn workspace_recommendations(
        &self,
        configuration: &rift_protocol::configuration::WorkspaceConfiguration,
    ) -> Result<Vec<rift_protocol::map::MapRecommendation>, RiftError> {
        let Some(policy) = self.source_policy() else {
            return Ok(Vec::new());
        };
        let root = self.index.root();
        let paths = self
            .file_keys()
            .iter()
            .map(|(path, _)| path.clone())
            .collect::<Vec<_>>();
        let mut inputs = crate::LspRecommendationInputs::new(root, configuration.clone())?;
        inputs.include_project(root, &paths, policy)?;
        Ok(inputs
            .finish_available()?
            .into_iter()
            .filter_map(map_recommendation)
            .collect())
    }

    /// Whether static edge producers completed captured sources within their bounds.
    ///
    /// # Errors
    /// Returns the captured identity directory failure.
    pub fn static_edges_complete(&self) -> Result<bool, RiftError> {
        Ok(self.index.symbol_view()?.objects_complete())
    }

    /// Captured objects whose identities are unestablished, which edge inventories omit.
    fn edge_identity_omissions(&self) -> usize {
        self.index
            .graph_layers()
            .map(|layer| {
                layer
                    .records()
                    .filter(|&position| {
                        layer
                            .graph()
                            .record_state(position)
                            .is_some_and(|(_, identity)| identity.is_none())
                    })
                    .count()
            })
            .sum()
    }

    /// Whether edge inventories omit no captured object for an unestablished identity.
    ///
    /// An inventory that omits one still answers its edges between identified endpoints, but
    /// cannot establish an absence or an aggregate.
    #[must_use]
    pub fn edge_identities_complete(&self) -> bool {
        self.edge_identity_omissions() == 0
    }

    /// Reports captured objects omitted from edges because their identities are unestablished.
    #[must_use]
    pub fn edge_identity_warning(&self) -> Option<ReadWarning> {
        let omitted = self.edge_identity_omissions();
        (omitted > 0).then(|| ReadWarning::EdgeCoverageMissing {
            kinds: Vec::new(),
            detail: format!(
                "captured objects without established identities: {omitted}; edge inventories omit these objects and retain edges between identified endpoints"
            ),
        })
    }

    /// Sites static analysis left without a target, counted per edge kind. A whole-inventory
    /// edge read reports them, since its rows cannot name those targets.
    #[must_use]
    pub fn static_targets_omitted(&self) -> BTreeMap<rift_protocol::read::EdgeKind, u64> {
        self.index.static_targets_omitted()
    }

    /// Whether a configured engine serves a captured source language.
    #[must_use]
    pub fn uses_edge_engines(&self, engines: &crate::EnginePool) -> bool {
        self.index
            .files()
            .any(|file| engines.engine_for(file.syntax().language()).is_some())
    }

    /// Lets the embedded Python engine take in the files that changed since it read them, such
    /// as those of installed packages, and returns the number of the state it then stands at.
    /// `None` when that engine serves no captured file.
    ///
    /// Blocks for one stat record for each file and folder the engine has looked for.
    #[must_use]
    pub fn python_files_revision(&self, engines: &crate::EnginePool) -> Option<u64> {
        let mut files = self.index.files();
        let language = files.find_map(|file| {
            engines
                .embedded_root(file.syntax().language())
                .map(|root| (file.syntax().language(), root))
        })?;
        Some(
            engines
                .engine_for(language.0)?
                .python_inputs
                .for_tree(language.1),
        )
    }

    /// The captured static uses of this snapshot as edges between symbols, in both
    /// directions, read from its occurrence records. The read goes over the whole project: a
    /// read of a few addresses asks [`Self::edges_at`].
    ///
    /// # Errors
    /// Returns the context failure and a refused record read.
    pub fn edges(&self) -> Result<&CapturedEdges, RiftError> {
        if let Some(edges) = self.captured_edges.whole.get() {
            return Ok(edges);
        }
        // A caller preparing this snapshot may be on a blocking thread. Assemble
        // the project on the same workers as its index and graph queries.
        self.index.content_cache().on_workers(|| {
            let records = self.occurrence_records()?.map_err(|reason| {
                reason.read_error(
                    "edges",
                    &rift_protocol::symbol_read::SymbolReadErrorContext::new(
                        "captured occurrence records",
                    ),
                )
            })?;
            let mut edges = CapturedEdges::new(self.index(), &records)?;
            let owners = self
                .index
                .external_target_owners()
                .into_iter()
                .map(|(target, owner)| (target, owner.address_namespace()))
                .collect();
            edges.retain_target_owners(&owners);
            Ok(self.captured_edges.whole.get_or_init(|| edges))
        })
    }

    /// Whether [`Self::edges`] has them already and answers at once.
    #[must_use]
    pub fn holds_edges(&self) -> bool {
        self.captured_edges.whole.get().is_some()
    }

    /// The turn to assemble [`Self::edges`]. The holder keeps it until it has them, so whoever
    /// waits for the turn finds them held.
    #[must_use]
    pub fn edge_assembly(&self) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(&self.captured_edges.assembly)
    }

    /// How many static uses this snapshot captured.
    #[must_use]
    pub fn static_use_count(&self) -> usize {
        self.index.static_use_count()
    }

    /// The visibility policy this snapshot reads the filesystem through.
    ///
    /// A revision snapshot answers from version control alone and carries none,
    /// so every capture that touches the tree refuses here first, naming the
    /// operation the caller asked for.
    fn filesystem_policy(
        &self,
        operation: &'static str,
    ) -> Result<&WorkspaceSourcePolicy, RiftError> {
        self.source_policy.as_deref().ok_or_else(|| {
            errors::server::read_task()
                .operation(operation)
                .detail("a revision snapshot has no filesystem tree")
                .error()
        })
    }

    /// Returns every visible regular file's captured identity.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when this is a revision snapshot or capture fails.
    pub fn visible_workspace_keys(&self) -> Result<WorkspaceFileKeys, RiftError> {
        self.filesystem_policy("capture visible workspace identities")?
            .visible_keys()
    }

    /// The captured identity of the file this snapshot indexed at `path`, or nothing when it indexes
    /// no file there.
    ///
    /// Lexical projections use this identity to recognize unchanged contents.
    #[must_use]
    pub fn file_key(&self, path: &CoreProjectPath) -> Option<&FileKey> {
        self.index.file_key(path)
    }

    /// Returns the identity key and executable state of the indexed file.
    #[must_use]
    pub fn file_state(&self, path: &CoreProjectPath) -> Option<rift_core::FileState> {
        self.index.file_state(path)
    }

    /// The index this snapshot reads, which request-time captures compare the tree with.
    #[must_use]
    pub fn workspace_index(&self) -> &WorkspaceIndex {
        &self.index
    }

    /// The index this snapshot reads, as a shared handle: the complete index of one
    /// checkout seeds the preparation of another checkout of the same repository.
    #[must_use]
    pub fn workspace_index_handle(&self) -> Arc<WorkspaceIndex> {
        Arc::clone(&self.index)
    }

    /// What this snapshot records at `path`, as a change set compares it: the identity
    /// key of the file it read, or the warning naming a file it left out before keying one.
    #[must_use]
    pub fn file_record(&self, path: &CoreProjectPath) -> Option<FileRecord> {
        self.index.record(path)
    }

    /// The exact warning this snapshot holds for a file it left out, before wire warning
    /// limits are applied. Index construction keeps these warnings in project-path order.
    #[must_use]
    pub fn file_warning(&self, path: &CoreProjectPath) -> Option<&WorkspaceIndexWarning> {
        let warnings = self.index.warnings();
        warnings
            .binary_search_by(|warning| warning.path().cmp(path))
            .ok()
            .map(|position| &warnings[position])
    }

    /// Whether this snapshot holds at least one file below `directory`, the files it
    /// left out included.
    ///
    /// A filesystem event names a path, and whether that path is a directory the index
    /// holds files under decides whether one file or the whole workspace is read again.
    #[must_use]
    pub fn holds_files_below(&self, directory: &CoreProjectPath) -> bool {
        self.index.holds_files_below(directory)
    }

    /// Whether this snapshot left out `path` itself, or anything below it, because the
    /// process had no permission to read it.
    #[must_use]
    pub fn denied_at_or_below(&self, path: &CoreProjectPath) -> bool {
        self.index.denied_at_or_below(path)
    }

    /// Whether something this snapshot left out at `path` or below it, for want of
    /// permission, can be read now or is gone.
    #[must_use]
    pub fn opened_at_or_below(&self, path: &CoreProjectPath) -> bool {
        self.index.opened_at_or_below(path)
    }

    /// Builds the next snapshot from a whole scan of the tree, sharing every file whose bytes
    /// this snapshot already parsed.
    ///
    /// The source policy is compiled again, so a rewritten ignore file decides what is
    /// visible. The snapshot awaits a new read of the dependency context, which runs off
    /// this path. Package reads wait for it. The language entries, bounds,
    /// text selection, history, and dependency configuration carry over, which is why a caller rescans only while the
    /// index-owned configuration is unchanged.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the root, the policy, or a visible file cannot be indexed
    /// within bounds.
    pub fn rescanned(
        &self,
        root: &Path,
        visibility: &SourceVisibility,
        text_inclusion: &TextFileInclusion,
        languages: &LanguageFileSelections,
    ) -> Result<Self, RiftError> {
        self.rescanned_cancellable(root, visibility, text_inclusion, languages, &|| false)
    }

    /// Rescans one current-tree snapshot, checking `cancelled` between files.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the root, policy, or a visible file cannot be indexed
    /// within bounds, or when indexing is cancelled.
    pub fn rescanned_cancellable(
        &self,
        root: &Path,
        visibility: &SourceVisibility,
        text_inclusion: &TextFileInclusion,
        languages: &LanguageFileSelections,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Self, RiftError> {
        let rescanned = self.rescan(
            root,
            (visibility, text_inclusion, languages),
            None,
            cancelled,
        )?;
        Ok(rescanned.unwrap_or_else(|| unreachable!("a rescan lies over no new base")))
    }

    /// Rescans one current-tree snapshot as an overlay of `base`, a publication of the main
    /// checkout: the one that replaces the base this snapshot lies over, or the first one
    /// for a snapshot that holds every file. Answers `None` when `base` was derived under
    /// other inputs.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] as [`Self::rescanned_cancellable`] does.
    pub fn rebased_cancellable(
        &self,
        root: &Path,
        base: &rift_index::WorkspaceBase,
        (visibility, text_inclusion, languages): (
            &SourceVisibility,
            &TextFileInclusion,
            &LanguageFileSelections,
        ),
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Option<Self>, RiftError> {
        self.rescan(
            root,
            (visibility, text_inclusion, languages),
            Some(base),
            cancelled,
        )
    }

    fn rescan(
        &self,
        root: &Path,
        (visibility, text_inclusion, languages): (
            &SourceVisibility,
            &TextFileInclusion,
            &LanguageFileSelections,
        ),
        rebase: Option<&rift_index::WorkspaceBase>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Option<Self>, RiftError> {
        let span = rift_tracing::info_span!(
            "index.build",
            component = "index",
            mode = if rebase.is_some() { "rebase" } else { "rescan" },
            files_count = rift_tracing::empty!(),
            tree_revision = rift_tracing::empty!(),
            outcome = rift_tracing::empty!(),
        );
        span.in_scope(|| -> Result<Option<Self>, RiftError> {
            let scanned = match rebase {
                Some(base) => self.index.rebased_cancellable(base, visibility, cancelled),
                None => self
                    .index
                    .rescanned_cancellable(visibility, cancelled)
                    .map(Some),
            };
            let Some(index) = scanned.inspect_err(|_| {
                span.record("outcome", "error");
            })?
            else {
                span.record("outcome", "kept");
                return Ok(None);
            };
            let source_policy = index
                .content_cache()
                .path_rules()
                .policy(
                    root,
                    self.index.limits(),
                    visibility,
                    (text_inclusion, languages),
                    cancelled,
                )
                .inspect_err(|_| {
                    span.record("outcome", "error");
                })?;
            let tree_revision = index.tree_revision();
            // A rescan may move any input of the context, so the snapshot awaits a read
            // of its own before it can answer package reads. The read runs off
            // this path: a version probe that hangs must hold no rescan.
            let awaited_context = Some(AwaitedContextRead::fresh());
            let context = self.empty_context();
            let commit_trees = self.commit_trees.after(&self.index, &index);
            span.record("files_count", index.file_count());
            span.record("tree_revision", tree_revision.as_str());
            span.record("outcome", "ok");
            Ok(Some(Self {
                index: Arc::new(index),
                tree_revision,
                revision: self.revision.clone(),
                source_state: self.source_state.clone(),
                history: self.history.clone(),
                source_policy: Some(Arc::new(source_policy)),
                context,
                awaited_context,
                dependency_configuration: self.dependency_configuration.clone(),
                stored_history: self.carried_history(),
                captured_edges: HeldEdges::default(),
                blank_names: Arc::default(),
                commit_trees,
            }))
        })
    }

    /// Builds the next snapshot by reading only the paths `changes` names, sharing every
    /// other file with this one.
    ///
    /// The history configuration and the served revision carry over: an incremental
    /// rebuild answers for the same workspace tree this snapshot did, with the named files
    /// replaced.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when this is a revision snapshot, which has no filesystem tree
    /// to read the named paths from, or when a named path cannot be read or indexed within
    /// bounds.
    pub fn rebuilt(&self, changes: &PathChanges) -> Result<Self, RiftError> {
        self.rebuilt_cancellable(changes, &|| false)
    }

    /// Rebuilds the named paths, checking `cancelled` between files.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when a named path cannot be indexed within bounds, or when
    /// indexing is cancelled.
    pub fn rebuilt_cancellable(
        &self,
        changes: &PathChanges,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Self, RiftError> {
        self.rebuilt_by(changes, &|| {
            self.index.rebuilt_cancellable(changes, cancelled)
        })
    }

    /// Rebuilds the named paths of a complete snapshot as [`Self::rebuilt_cancellable`]
    /// does, sharing what this snapshot derived and built for every other file.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] as [`Self::rebuilt_cancellable`] does.
    pub fn edited_cancellable(
        &self,
        changes: &PathChanges,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Self, RiftError> {
        self.rebuilt_by(changes, &|| {
            self.index.edited_cancellable(changes, cancelled)
        })
    }

    /// Collects the selected documentation after applying any file edits.
    ///
    /// # Errors
    /// Returns the edit or collection failure.
    pub fn reselect_documentation(
        &self,
        changes: &PathChanges,
        inclusion: &TextFileInclusion,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Self, RiftError> {
        self.rebuilt_by(changes, &|| {
            if changes.is_empty() {
                self.index
                    .reselect_documentation(inclusion.documentation(), cancelled)
            } else {
                self.index
                    .edited_cancellable(changes, cancelled)?
                    .reselect_documentation(inclusion.documentation(), cancelled)
            }
        })
    }

    /// This snapshot under the `[dependencies]` table `dependencies`, before it is published:
    /// a rescan carries the table of the snapshot it was made from, and awaits a read of the
    /// dependency context in any case. The `[providers.history]` table stays the one the
    /// attached history store was opened under: another one holds from the next server start.
    #[must_use]
    pub fn under_dependencies(self, dependencies: DependenciesConfiguration) -> Self {
        Self {
            dependency_configuration: dependencies,
            ..self
        }
    }

    /// This snapshot under `source_policy` and the `[dependencies]` table `dependencies`, in
    /// place of its own: the same index, before a rebuild takes in or drops the files whose
    /// inclusion the policy moves.
    ///
    /// The snapshot awaits a new read of the dependency context: the table is an input of it,
    /// and the hidden and shown files may be the first or the last of a language.
    #[must_use]
    pub fn under_rules(
        &self,
        source_policy: Arc<WorkspaceSourcePolicy>,
        dependencies: DependenciesConfiguration,
    ) -> Self {
        Self {
            index: Arc::clone(&self.index),
            tree_revision: self.index.tree_revision(),
            revision: self.revision.clone(),
            source_state: self.source_state.clone(),
            history: self.history.clone(),
            source_policy: Some(source_policy),
            context: self.empty_context(),
            awaited_context: Some(AwaitedContextRead::fresh()),
            dependency_configuration: dependencies,
            stored_history: self.carried_history(),
            captured_edges: HeldEdges::default(),
            blank_names: Arc::clone(&self.blank_names),
            commit_trees: Arc::clone(&self.commit_trees),
        }
    }

    /// Rebuilds as [`Self::edited_cancellable`] does over the base of `laid`, an index an
    /// earlier snapshot of this checkout was laid over a new base as, or folded into. The
    /// edit builds on `laid` itself while that holds the tree of this snapshot. A base
    /// derived under other inputs is left aside.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] as [`Self::rebuilt_cancellable`] does.
    pub fn edited_as_cancellable(
        &self,
        laid: &Arc<WorkspaceIndex>,
        changes: &PathChanges,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Self, RiftError> {
        self.rebuilt_by(changes, &|| {
            if self.holds_tree_of(laid) {
                return laid.edited_cancellable(changes, cancelled);
            }
            match self
                .index
                .edited_over_cancellable(&base_of(laid), changes, cancelled)?
            {
                Some(index) => Ok(index),
                None => self.index.edited_cancellable(changes, cancelled),
            }
        })
    }

    /// This snapshot of the same tree over the base of `laid`, without a read of a file:
    /// `laid` itself while that holds the tree of this snapshot. `None` when the base was
    /// derived under other inputs.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] as [`Self::rebuilt_cancellable`] does.
    pub fn relaid_as(
        &self,
        laid: &Arc<WorkspaceIndex>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Option<Self>, RiftError> {
        let index = if self.holds_tree_of(laid) {
            Arc::clone(laid)
        } else {
            match self.index.relaid_over(&base_of(laid), cancelled)? {
                Some(index) => Arc::new(index),
                None => return Ok(None),
            }
        };
        let commit_trees = self.commit_trees.after(&self.index, &index);
        Ok(Some(Self {
            tree_revision: index.tree_revision(),
            index,
            revision: self.revision.clone(),
            source_state: self.source_state.clone(),
            history: self.history.clone(),
            source_policy: self.source_policy.clone(),
            context: Arc::clone(&self.context),
            awaited_context: self.awaited_context.clone(),
            dependency_configuration: self.dependency_configuration.clone(),
            stored_history: self.carried_history(),
            captured_edges: HeldEdges::default(),
            blank_names: Arc::default(),
            commit_trees,
        }))
    }

    /// Whether `laid`, an index of this checkout, answers for the tree of this snapshot.
    fn holds_tree_of(&self, laid: &WorkspaceIndex) -> bool {
        laid.tree_revision() == self.index.tree_revision()
    }

    fn rebuilt_by(
        &self,
        changes: &PathChanges,
        build: &dyn Fn() -> Result<WorkspaceIndex, RiftError>,
    ) -> Result<Self, RiftError> {
        let source_policy = self.filesystem_policy("incremental rebuild")?;
        let span = rift_tracing::info_span!(
            "index.build",
            component = "index",
            changed_count = changes.len(),
            files_count = rift_tracing::empty!(),
            tree_revision = rift_tracing::empty!(),
            outcome = rift_tracing::empty!(),
        );
        span.in_scope(|| -> Result<Self, RiftError> {
            let index = build().inspect_err(|_| {
                span.record("outcome", "error");
            })?;
            let tree_revision = index.tree_revision();
            let (context, awaited_context) = self.context_after(source_policy, changes, &index);
            let commit_trees = self.commit_trees.after(&self.index, &index);
            span.record("files_count", index.file_count());
            span.record("tree_revision", tree_revision.as_str());
            span.record("outcome", "ok");
            Ok(Self {
                index: Arc::new(index),
                tree_revision,
                revision: self.revision.clone(),
                source_state: self.source_state.clone(),
                history: self.history.clone(),
                source_policy: self.source_policy.clone(),
                context,
                awaited_context,
                dependency_configuration: self.dependency_configuration.clone(),
                stored_history: self.carried_history(),
                captured_edges: HeldEdges::default(),
                blank_names: Arc::default(),
                commit_trees,
            })
        })
    }

    /// Whether resolution reads this path beside the parsed sources.
    fn reads_context(&self, path: &CoreProjectPath) -> bool {
        let input = project_path(path);
        rift_analysis::BuildPathRequest::is_manifest(path)
            || self.context.depends_on(&input)
            || rift_dependency::is_context_input(&input)
    }

    /// The dependency context an incremental rebuild over `changes` serves, and the read it
    /// awaits, or `None` when that context answers for the rebuilt snapshot.
    ///
    /// No rebuild reads the context: the read costs one pass over the workspace's
    /// manifests and lockfiles and may run version probes, and one that hangs must hold
    /// no rebuild. A known context stays known while it outlives the change (see
    /// [`Self::dependency_context_after`]); otherwise the rebuilt snapshot awaits a
    /// new read before it can answer package reads. A snapshot that awaits a read
    /// keeps that read while the change leaves the context as it was, and awaits a new
    /// one otherwise.
    ///
    /// `index` is the rebuilt index: a removed path's language counts as gone only when
    /// no file it still holds is of that language.
    fn context_after(
        &self,
        source_policy: &WorkspaceSourcePolicy,
        changes: &PathChanges,
        index: &WorkspaceIndex,
    ) -> (Arc<DependencyContext>, Option<AwaitedContextRead>) {
        let awaited = match &self.awaited_context {
            Some(awaited) if self.awaits_unchanged_context(source_policy, changes, index) => {
                awaited.clone()
            }
            Some(_) => AwaitedContextRead::fresh(),
            None => match self.dependency_context_after(changes, index) {
                Some(context) => return (context, None),
                None => AwaitedContextRead::fresh(),
            },
        };
        (self.empty_context(), Some(awaited))
    }

    /// This snapshot's dependency context where it still answers for the snapshot
    /// `changes` leads to, whose index is `rebuilt`: every changed path that is one of its
    /// inputs, or a manifest a resolver claims, states what the context was read from, no
    /// change adds a language's first visible path or removes its last, and no project
    /// environment it listed lists differently now.
    ///
    /// An edited input is read again and the values its readers take are compared; see
    /// [`DependencyContext::after_edits_to`]. An edit to a comment or to a key no reader
    /// takes therefore starts no read of the context, and the context answered carries the
    /// identity the edited file has now.
    ///
    /// A revision snapshot has no source policy to place a path's language with and
    /// answers `None`. An incomplete resolver observation capture also answers `None`:
    /// an omitted input cannot establish that the dependency context is unchanged.
    #[must_use]
    pub fn dependency_context_after(
        &self,
        changes: &PathChanges,
        rebuilt: &WorkspaceIndex,
    ) -> Option<Arc<DependencyContext>> {
        let source_policy = self.source_policy.as_deref()?;
        if matches!(
            self.dependency_context_state(),
            DependencyContextState::Failed(_)
        ) {
            return self
                .awaits_unchanged_context(source_policy, changes, rebuilt)
                .then(|| Arc::clone(&self.context));
        }
        self.context.resolver_inputs()?;
        // Never compare a manifest by reopening bytes that the capture had to omit.
        if changes.rewritten().any(|path| self.reads_context(path)) {
            return None;
        }
        let inputs: Vec<ProjectPath> = changes
            .paths()
            .map(project_path)
            .filter(|path| {
                self.context.depends_on(path) || rift_dependency::is_claimed_manifest(path)
            })
            .collect();
        if self.changes_standard_libraries(source_policy, changes, rebuilt)
            || self.project_environment_moved()
        {
            return None;
        }
        if inputs.is_empty() {
            return Some(Arc::clone(&self.context));
        }
        rift_tracing::traced!(
            component = "dependency",
            operation = "dependency.compare",
            {
                self.context.after_edits_to(
                    rebuilt.root(),
                    &inputs,
                    &mut crate::dependency::FilesystemInputs::new(
                        crate::dependency::ResolutionPolicy::from(&self.dependency_configuration),
                    ),
                )
            }
        )
        .map(Arc::new)
    }

    /// Whether the dependency context listed a project environment, so
    /// [`Self::project_environment_moved`] has one to observe. A snapshot that awaits
    /// its context observes none: the read under way lists the environment.
    #[must_use]
    pub fn observes_project_environment(&self) -> bool {
        self.awaited_context.is_none() && self.context.observes_project_environment()
    }

    /// Whether a project environment the dependency context listed lists differently now:
    /// a distribution `uv sync` installed, removed, or upgraded while the lockfile stood
    /// still. The environment sits outside every visible path, so no changed path reports
    /// it, and a context that listed no environment answers `false` without a read. So
    /// does a snapshot that awaits its context: the read under way lists the environment.
    #[must_use]
    pub fn project_environment_moved(&self) -> bool {
        self.observes_project_environment()
            && self.context.project_environment_moved(
                &mut crate::dependency::FilesystemInputs::new(
                    crate::dependency::ResolutionPolicy::from(&self.dependency_configuration),
                ),
            )
    }

    /// Whether the read this pending snapshot awaits still answers for the snapshot
    /// `changes` leads to, whose index is `rebuilt`: no changed path is a context input,
    /// and no change adds the first path of a language with a standard library or removes
    /// its last one, judged from this index and `rebuilt`.
    ///
    /// The pending context names no input or library yet, so the judgment rests on the
    /// paths and indexes alone. Each library a change names is looked up in one pass over
    /// the index it must be found in, and a rebuild that only modifies non-input paths
    /// reads no index.
    fn awaits_unchanged_context(
        &self,
        source_policy: &WorkspaceSourcePolicy,
        changes: &PathChanges,
        rebuilt: &WorkspaceIndex,
    ) -> bool {
        if changes
            .paths()
            .any(|path| rift_dependency::is_context_input(&project_path(path)))
        {
            return false;
        }
        let added = changed_libraries(source_policy, changes, PathChange::Added);
        let removed = changed_libraries(source_policy, changes, PathChange::Removed);
        rely_on_all(source_policy, added, indexed_paths(&self.index))
            && rely_on_all(source_policy, removed, indexed_paths(rebuilt))
    }

    /// Whether `changes` adds the first visible path of a language whose standard
    /// library the standing context does not name, or removes the last path of one it
    /// does. A Rust workspace gaining `scripts/tool.py` then names `stdlib/python` on
    /// the next read.
    ///
    /// The removed paths are looked up by library, in one walk of `index`: a branch change
    /// or a deleted folder removes thousands of them.
    fn changes_standard_libraries(
        &self,
        source_policy: &WorkspaceSourcePolicy,
        changes: &PathChanges,
        index: &WorkspaceIndex,
    ) -> bool {
        let named = self.context.standard_libraries();
        if !changed_libraries(source_policy, changes, PathChange::Added).is_subset(named) {
            return true;
        }
        let mut removed = changed_libraries(source_policy, changes, PathChange::Removed);
        removed.retain(|library| named.contains(library));
        !rely_on_all(source_policy, removed, indexed_paths(index))
    }

    /// Builds one in-memory snapshot of the workspace at a version-control
    /// revision, read in place from the workspace's repository with no
    /// checkout. The revision tree passes the same `[source]` policy and
    /// bounds as the workspace scan. `history` gates and bounds later
    /// symbol-history reads served from this snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the spelling breaks the advertised
    /// charset, the workspace has no repository, the revision does not
    /// resolve to a commit, or the revision tree cannot be indexed within
    /// bounds.
    pub fn at_revision(
        root: &Path,
        rev: &RevisionId,
        limits: WorkspaceIndexLimits,
        visibility: &SourceVisibility,
        history: HistoryConfiguration,
    ) -> Result<Self, RiftError> {
        Self::at_revision_with_languages(
            root,
            rev,
            limits,
            visibility,
            &TextFileInclusion::default(),
            &LanguageFileSelections::default(),
            history,
        )
    }

    /// Builds one revision snapshot with configured language entries.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when revision or configuration cannot be served.
    pub fn at_revision_with_languages(
        root: &Path,
        rev: &RevisionId,
        limits: WorkspaceIndexLimits,
        visibility: &SourceVisibility,
        text_inclusion: &TextFileInclusion,
        languages: &LanguageFileSelections,
        history: HistoryConfiguration,
    ) -> Result<Self, RiftError> {
        Self::at_revision_with_owner(
            (root, rift_protocol::identity::SymbolNamespace::Local),
            rev,
            limits,
            visibility,
            text_inclusion,
            languages,
            history,
        )
    }

    /// Builds a revision snapshot under one fixed local owner.
    ///
    /// # Errors
    /// Returns [`RiftError`] for an invalid owner, revision, or configuration.
    pub fn at_revision_with_owner(
        (root, owner): (&Path, rift_protocol::identity::SymbolNamespace),
        rev: &RevisionId,
        limits: WorkspaceIndexLimits,
        visibility: &SourceVisibility,
        text_inclusion: &TextFileInclusion,
        languages: &LanguageFileSelections,
        history: HistoryConfiguration,
    ) -> Result<Self, RiftError> {
        Self::at_revision_with_owner_and_cache(
            (root, owner),
            rev,
            limits,
            visibility,
            (text_inclusion, languages),
            history,
            WorkspaceContentCache::default(),
        )
    }

    /// Builds a revision snapshot, restoring saved provider facts when available.
    ///
    /// # Errors
    /// Returns an error for an invalid owner, revision, or configuration.
    pub fn at_revision_with_owner_and_cache(
        (root, owner): (&Path, rift_protocol::identity::SymbolNamespace),
        rev: &RevisionId,
        limits: WorkspaceIndexLimits,
        visibility: &SourceVisibility,
        (text_inclusion, languages): (&TextFileInclusion, &LanguageFileSelections),
        history: HistoryConfiguration,
        cache: WorkspaceContentCache,
    ) -> Result<Self, RiftError> {
        Self::at_source_state(
            (root, owner),
            &SourceStateSelection {
                revision: Some(rev.clone()),
                cached: false,
                submodule: None,
            },
            limits,
            visibility,
            (text_inclusion, languages),
            history,
            (cache, rift_index::SnapshotDocumentation::Collected),
            (&|| false, &|| {}),
            &|_| Ok(()),
        )
    }

    /// Builds the snapshot of the Git state one local source address selects: a commit
    /// or the index's unconflicted entries, inside the child checkout a submodule names.
    ///
    /// Files are named by the blobs their entries record and read from the object store,
    /// so no working-tree file is read and no content is hashed. Inside a submodule the
    /// state is the child commit the parent records in the selected commit or index, or,
    /// with neither selected, the commit the child checkout has checked out. Child files
    /// pass the workspace's `[source]` policy at their parent path. The service serves the
    /// workspace commit when one is selected, else the tree it built. It holds the
    /// documentation `documentation` names: a search asks for all of it, and a read of symbols,
    /// edges or flows for none.
    ///
    /// # Errors
    /// Returns an error for an invalid owner or revision, an unavailable submodule, or a
    /// state that cannot be indexed within bounds.
    #[expect(
        clippy::too_many_arguments,
        reason = "One Git snapshot and its preparation"
    )]
    pub fn at_source_state(
        (root, owner): (&Path, rift_protocol::identity::SymbolNamespace),
        selection: &SourceStateSelection,
        limits: WorkspaceIndexLimits,
        visibility: &SourceVisibility,
        (text_inclusion, languages): (&TextFileInclusion, &LanguageFileSelections),
        history: HistoryConfiguration,
        (cache, documentation): (WorkspaceContentCache, rift_index::SnapshotDocumentation),
        (cancelled, file_read): (&(dyn Fn() -> bool + Sync), &(dyn Fn() + Sync)),
        listing: &dyn Fn(usize) -> Result<(), RiftError>,
    ) -> Result<Self, RiftError> {
        rift_index::validate_project_owner(&owner)?;
        let repository = Repository::open(root)?;
        let submodule = selection.submodule.as_deref();
        let (state, revision) = match &selection.revision {
            None if !selection.cached => {
                let Some(child) = submodule else {
                    return errors::server::read_invalid()
                        .field("source")
                        .violation("a source state selects a revision, the index or a submodule")
                        .fail();
                };
                let visible = rift_index::RevisionPaths::build(root, visibility)?.below(child)?;
                let (repository, state) = repository.child_checkout(child)?;
                return Self::in_source_state(
                    (&repository, owner),
                    (&state, None, selection),
                    (&visible, limits, text_inclusion, languages),
                    history,
                    (cache, documentation),
                    (cancelled, file_read),
                    listing,
                );
            }
            Some(rev) => {
                let resolved = resolved_commit(&repository, rev)?;
                let commit = RevisionId(resolved.commit_id());
                (rift_history::GitSourceState::Commit(resolved), Some(commit))
            }
            None => (rift_history::GitSourceState::Index, None),
        };
        let mut visible = rift_index::RevisionPaths::build(root, visibility)?;
        if let Some(child) = submodule {
            visible = visible.below(child)?;
        }
        let (repository, state) = repository.selected_state(state, submodule)?;
        Self::in_source_state(
            (&repository, owner),
            (&state, revision, selection),
            (&visible, limits, text_inclusion, languages),
            history,
            (cache, documentation),
            (cancelled, file_read),
            listing,
        )
    }

    /// The commit `rev` names now in the workspace at `root`: a branch or `HEAD` names
    /// another one after a commit.
    ///
    /// # Errors
    /// Returns an error for a workspace without a repository or an invalid revision.
    pub fn commit_of(root: &Path, rev: &RevisionId) -> Result<RevisionId, RiftError> {
        let repository = Repository::open(root)?;
        Ok(RevisionId(resolved_commit(&repository, rev)?.commit_id()))
    }

    /// Builds the snapshot of `state` in `repository`, the workspace's or a child's,
    /// holding the files `visible` keeps.
    fn in_source_state(
        (repository, owner): (&Repository, rift_protocol::identity::SymbolNamespace),
        (state, revision, selection): (
            &rift_history::GitSourceState,
            Option<RevisionId>,
            &SourceStateSelection,
        ),
        (visible, limits, text_inclusion, languages): (
            &rift_index::RevisionPaths,
            WorkspaceIndexLimits,
            &TextFileInclusion,
            &LanguageFileSelections,
        ),
        history: HistoryConfiguration,
        (cache, documentation): (WorkspaceContentCache, rift_index::SnapshotDocumentation),
        (cancelled, file_read): (&(dyn Fn() -> bool + Sync), &(dyn Fn() + Sync)),
        listing: &dyn Fn(usize) -> Result<(), RiftError>,
    ) -> Result<Self, RiftError> {
        let index = WorkspaceIndex::at_revision_with_owner_and_cache(
            (repository, owner),
            state,
            limits,
            visible,
            (text_inclusion, languages),
            &|_| true,
            &mut |file, bytes_max| {
                let bytes = repository.blob_bytes(file, bytes_max)?;
                file_read();
                Ok(Some(bytes))
            },
            (cache, documentation),
            (cancelled, cancelled),
            listing,
        )?;
        let tree_revision = index.tree_revision();
        Ok(Self {
            index: Arc::new(index),
            tree_revision,
            source_state: SourceStateSelectors {
                submodule: selection.submodule.clone(),
                cached: selection.cached,
            },
            revision,
            history,
            source_policy: None,
            context: Arc::new(DependencyContext::default()),
            awaited_context: None,
            dependency_configuration: DependenciesConfiguration::default(),
            stored_history: OnceLock::new(),
            captured_edges: HeldEdges::default(),
            blank_names: Arc::default(),
            commit_trees: Arc::default(),
        })
    }

    /// Returns the immutable workspace index this snapshot serves.
    pub(crate) fn index(&self) -> &WorkspaceIndex {
        &self.index
    }

    /// Builds what the first read of this snapshot builds: the declaration inventory,
    /// the symbol view, and the documentation layer of its index.
    ///
    /// The publication that completes preparation calls this before it is published.
    pub fn prepare_reads(&self) {
        self.index.prepare_reads();
    }

    /// The file rows a checkout generation of this publication holds: the files a sync
    /// writes or refreshes.
    #[must_use]
    pub fn repository_file_count(&self) -> usize {
        self.index.repository_file_count()
    }

    /// Saves source facts for the default branch's newest `commits_max` commits under
    /// the derivation `policy`, counting the files it writes in `files`. A seed that
    /// finished for the same branch tip, window, policy and selected files writes nothing
    /// again.
    ///
    /// # Errors
    /// Returns a repository, syntax, or database error if the seed cannot finish.
    pub fn seed_repository_syntax(
        &self,
        visibility: &SourceVisibility,
        window: (usize, &str),
        cache: &WorkspaceContentCache,
        progress: (&rift_index::FileProgress, &(dyn Fn() -> bool + Sync)),
    ) -> Result<(), RiftError> {
        self.index
            .seed_repository_syntax(visibility, window, cache, progress)
    }

    /// Derives lexical rows for retained commit file versions the served generation does
    /// not serve.
    ///
    /// # Errors
    /// Returns a storage, syntax or cancellation error.
    pub fn fill_commit_history(
        &self,
        (visibility, policy): (&SourceVisibility, &str),
        derive: (usize, Option<&rayon::ThreadPool>),
        cache: &WorkspaceContentCache,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<rift_index::HistoryFill, RiftError> {
        match cache.repository_view(self.index.namespace(), policy)? {
            Some(view) => self
                .index
                .fill_commit_history(visibility, &view, derive, cancelled),
            None => Ok(rift_index::HistoryFill::default()),
        }
    }

    /// Fills history with the supplied wait budget and reports when each lock wait starts and ends.
    ///
    /// # Errors
    /// As [`Self::fill_commit_history`].
    pub async fn fill_commit_history_with_wait(
        &self,
        (visibility, policy): (&SourceVisibility, &str),
        (unit_bytes_max, capacity): (
            usize,
            Arc<dyn rift_index::repository_generation::WorkCapacity>,
        ),
        cache: &WorkspaceContentCache,
        wait: (std::time::Duration, impl Fn(bool)),
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<rift_index::HistoryFill, RiftError> {
        match cache.repository_view(self.index.namespace(), policy)? {
            Some(view) => {
                self.index
                    .history_in_turns(
                        visibility,
                        &view.with_capacity(capacity),
                        (unit_bytes_max, None),
                        wait,
                        cancelled,
                    )
                    .await
            }
            None => Ok(rift_index::HistoryFill::default()),
        }
    }

    /// Publishes the complete captured source inventory in the shared repository index.
    ///
    /// # Errors
    /// Returns an error when the generation cannot be committed.
    pub fn publish_repository_generation(
        &self,
        policy: &str,
        bounds: rift_index::repository_generation::RepositoryLexicalBounds,
        refresh: bool,
        changed: Option<(&WorkspaceRevision, &BTreeSet<CoreProjectPath>)>,
        base: (&SourceVisibility, usize),
        cancelled: &dyn Fn() -> bool,
    ) -> Result<bool, RiftError> {
        self.publish_repository_generation_on(
            policy,
            (
                bounds,
                rift_index::repository_generation::PublicationWork::default(),
            ),
            refresh,
            changed,
            base,
            (&Arc::default(), cancelled),
        )
        .map(|published| published.is_some())
    }

    /// Returns the revision committed, including an edit written between batches,
    /// or None when this workspace uses its standalone store.
    /// Publishes on the caller's blocking thread and derives lexical projections with the
    /// supplied [`PublicationWork`](rift_index::repository_generation::PublicationWork).
    /// `progress` carries the count of the files written, and whether to stop.
    ///
    /// # Errors
    /// Returns the same Git, index and storage errors as [`Self::publish_repository_generation`].
    pub fn publish_repository_generation_on(
        &self,
        policy: &str,
        projections: (
            rift_index::repository_generation::RepositoryLexicalBounds,
            rift_index::repository_generation::PublicationWork<'_>,
        ),
        refresh: bool,
        changed: Option<(&WorkspaceRevision, &BTreeSet<CoreProjectPath>)>,
        base: (&SourceVisibility, usize),
        progress: (&Arc<rift_index::FileProgress>, &dyn Fn() -> bool),
    ) -> Result<Option<WorkspaceRevision>, RiftError> {
        self.index.publish_repository_generation_on(
            policy,
            projections,
            refresh,
            changed,
            base,
            progress,
        )
    }

    /// Reads the repository generation matching this captured source inventory.
    ///
    /// # Errors
    /// Returns an error when the shared index cannot be read.
    pub fn repository_generation(&self, policy: &str) -> Result<Option<RepositoryRead>, RiftError> {
        self.index.repository_generation(policy)
    }

    /// Imports the default branch's newest `commits_max` commits into the shared repository index,
    /// counting the file rows it writes in `files`.
    ///
    /// # Errors
    /// Returns an error when Git or SQLite cannot complete the import.
    pub async fn seed_repository_generations(
        &self,
        visibility: &SourceVisibility,
        commits_max: usize,
        policy: &str,
        cache: &WorkspaceContentCache,
        (files, cancelled): (
            &Arc<rift_index::FileProgress>,
            impl Fn() -> bool + Send + 'static,
        ),
    ) -> Result<(), RiftError> {
        let index = self.workspace_index_handle();
        let cache = cache.clone();
        let visibility = visibility.clone();
        let policy = policy.to_owned();
        let files = Arc::clone(files);
        tokio::task::spawn_blocking(move || {
            if let Some(view) = cache.repository_view(index.namespace(), &policy)? {
                let view = view.with_files(Arc::clone(&files), rift_index::WriteStep::Generations);
                index.seed_repository_generations(&visibility, commits_max, &view, &cancelled)?;
            }
            files.grow(rift_index::WriteStep::Generations, 0);
            Ok(())
        })
        .await
        .map_err(|error| {
            errors::server::read_task()
                .operation("seed repository generations")
                .detail(error.to_string())
                .error()
        })?
    }

    /// Whether the declaration inventory, the symbol view, and the documentation layer of
    /// this snapshot's index are built.
    #[must_use]
    pub fn reads_prepared(&self) -> bool {
        self.index.reads_prepared()
    }

    pub(crate) fn engine_revision(&self) -> &str {
        &self.tree_revision
    }

    /// Returns at most two established identities retained during this snapshot's capture.
    ///
    /// # Errors
    /// Returns [`RiftError`] for an invalid result limit.
    pub fn canonical_examples(
        &self,
        limit: usize,
    ) -> Result<Vec<rift_protocol::identity::SymbolAddress>, RiftError> {
        self.index.canonical_examples(limit)
    }

    /// Relative metadata paths, including absent files and directory listings.
    #[must_use]
    pub fn python_inputs(&self) -> &BTreeMap<std::path::PathBuf, Option<rift_core::FileStat>> {
        self.index.python_inputs()
    }

    /// Paths whose captured entry kinds decide the Python import roots.
    #[must_use]
    pub fn build_path_requests(&self) -> &BTreeSet<ProjectPath> {
        self.index.build_path_requests()
    }

    /// Entry kinds captured before this immutable read snapshot was built.
    /// A missing key is unknown; a present `None` records a missing path.
    #[must_use]
    pub fn build_paths(&self) -> &BTreeMap<ProjectPath, Option<rift_index::ArchiveMemberKind>> {
        self.index.build_paths()
    }

    /// Advances local workspace preparation, reusing derived data from this snapshot when
    /// its accepted workspace inputs match.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for an invalid target, read, syntax, bound, or
    /// cancellation.
    ///
    /// # Panics
    ///
    /// Panics before discovery or when `target` moves backward or exceeds selected files.
    pub fn advance_workspace_preparation(
        &self,
        preparation: &mut WorkspaceIndexPreparation,
        target: usize,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<WorkspaceIndex, RiftError> {
        preparation.advance_to_with_previous(target, Some(&self.index), cancelled)
    }

    /// Returns this snapshot's compiled `[source]` policy: the hard floor, the
    /// `[source]` matcher, and the workspace's `.gitignore` chain. `None` for a
    /// revision snapshot, which has no filesystem tree to be visible in.
    #[must_use]
    pub fn source_policy(&self) -> Option<&WorkspaceSourcePolicy> {
        self.source_policy.as_deref()
    }

    /// Returns this snapshot's compiled `[source]` policy as a shared handle, so a
    /// caller publishing this snapshot beside the workspace index carries the same
    /// value rather than compiling a second one.
    #[must_use]
    pub fn source_policy_handle(&self) -> Option<Arc<WorkspaceSourcePolicy>> {
        self.source_policy.clone()
    }

    /// Attaches the history store symbol-history reads answer from. The serving layer
    /// opens one store and attaches it to every snapshot it serves; the first attach
    /// stays, and an incremental rebuild carries it forward.
    pub fn attach_history_store(&self, store: &StoredHistory) {
        // The cell holds the one store the server opened, so a second attach of the same
        // store has nothing to replace.
        let _attached = self.stored_history.get_or_init(|| store.clone());
    }

    /// The history store the serving layer attached, which symbol-history reads and
    /// commit searches answer from.
    pub(crate) fn stored_history(&self) -> Option<&StoredHistory> {
        self.stored_history.get()
    }

    /// The accepted `[providers.history]` table this snapshot serves under.
    pub(crate) const fn history_configuration(&self) -> &HistoryConfiguration {
        &self.history
    }

    /// The attached history store, for a snapshot built from this one.
    fn carried_history(&self) -> OnceLock<StoredHistory> {
        self.stored_history
            .get()
            .map_or_else(OnceLock::new, |store| OnceLock::from(store.clone()))
    }

    /// The packages the workspace's manifests and lockfiles name, as this snapshot read
    /// them.
    #[must_use]
    pub const fn dependency_context(&self) -> &Arc<DependencyContext> {
        &self.context
    }

    /// The dependency context one current-tree read resolves through the global API:
    /// this snapshot's own, with the request's `packages` applied through
    /// [`DependencyContext::with_requested`] under the compiled entry bound
    /// [`rift_dependency::PACKAGES_MAX`]. A request naming no package reads the snapshot's
    /// context as it is. A caller that learns a smaller bound from the global API applies
    /// the same packages to [`Self::dependency_context`] under it.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] naming `packages` for an argument the read cannot send:
    /// beside the `local` scope, beside a git revision, past `REQUESTED_PACKAGES_MAX`
    /// entries, or with an entry outside its advertised lengths.
    pub fn read_context(
        &self,
        scope: &SearchScope,
        revision: Option<&Revision>,
        packages: &[RequestedPackage],
    ) -> Result<Arc<DependencyContext>, RiftError> {
        let git = is_git_revision(revision);
        validate_requested_packages(scope, git, packages)?;
        self.validate_dependency_scope(scope, git)?;
        if packages.is_empty() {
            return Ok(Arc::clone(&self.context));
        }
        Ok(Arc::new(
            self.context
                .with_requested(packages, rift_dependency::PACKAGES_MAX),
        ))
    }

    /// The accepted `[dependencies]` table this snapshot was built under.
    #[must_use]
    pub const fn dependency_configuration(&self) -> &DependenciesConfiguration {
        &self.dependency_configuration
    }

    /// Report unavailable sources up to [`SOURCE_WARNINGS_MAX`].
    ///
    /// Report parser address refusals with the searchable source.
    /// Other configured exclusions are recorded when the index is built.
    pub(crate) fn warnings(&self) -> Vec<ReadWarning> {
        published_source_warnings(self.index.warnings())
    }

    /// Files omitted from this publication because they kept changing.
    #[must_use]
    pub fn moving_sources(&self) -> Vec<ReadWarning> {
        self.index
            .warnings()
            .iter()
            .filter(|warning| matches!(warning, WorkspaceIndexWarning::Rewritten(_)))
            .map(wire_index_warning)
            .collect()
    }

    /// Returns the resolved commit this service serves, or none for the
    /// current tree.
    pub(crate) const fn revision(&self) -> Option<&RevisionId> {
        self.revision.as_ref()
    }

    /// The revision this service answers at: the commit it was built at, or the working
    /// tree it captured.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the captured commit id or tree revision is not valid.
    pub fn served_revision(&self) -> Result<Revision, RiftError> {
        match &self.revision {
            Some(commit) => Revision::commit(&commit.0),
            None => Revision::tree(&self.tree_revision),
        }
    }

    /// The name an answer computed from this service keeps while the indexed text stays: the
    /// commit it was built at, or the revision since which no indexed text of the working
    /// tree moved. [`Self::served_revision`] moves with the stat of a file too.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the captured commit id or tree revision is not valid.
    pub fn text_revision(&self) -> Result<Revision, RiftError> {
        match &self.revision {
            Some(commit) => Revision::commit(&commit.0),
            None => Revision::tree(&self.index.text_revision().to_string()),
        }
    }

    /// Whether this service answers from the staged files.
    #[must_use]
    pub const fn serves_staged(&self) -> bool {
        self.source_state.cached
    }

    /// Refuses a requested `revision` this service does not serve. A git reference is
    /// honored by building the service at the commit it resolves to, and the staged files by
    /// building it from the Git index; a commit or a tree
    /// must equal the one this service captured; a release names no project tree.
    ///
    /// # Errors
    ///
    /// Returns `read_revision_unserved` naming the requested and the served revision.
    pub fn accept_revision(&self, requested: Option<&Revision>) -> Result<(), RiftError> {
        let Some(requested) = requested else {
            return Ok(());
        };
        let served = self.served_revision()?;
        let accepted = match requested.point() {
            RevisionPoint::Reference(_) => self.revision.is_some(),
            RevisionPoint::Commit(_) | RevisionPoint::Tree(_) => requested == &served,
            RevisionPoint::Staged => self.serves_staged(),
            RevisionPoint::Release(..) => false,
        };
        if accepted {
            return Ok(());
        }
        errors::server::read_revision_unserved()
            .revision(requested.to_string())
            .served(served.to_string())
            .fail()
    }

    /// Returns the tree revision of the publication this service reads.
    #[must_use]
    pub fn workspace_revision(&self) -> &WorkspaceRevision {
        self.index.revision()
    }

    /// Whether this workspace was discovered inside a Git repository.
    #[must_use]
    pub fn has_git_repository(&self) -> bool {
        self.index.has_git_repository()
    }

    /// Returns the tree revision this service captured, `<origin>.<serial>`. A lexical
    /// population stamps this exact string, and a search request compares its query-time
    /// lexical revision against it, so the two never drift apart.
    #[must_use]
    pub fn tree_revision(&self) -> &str {
        &self.tree_revision
    }

    /// Derives this snapshot's lexical search units: one per indexed
    /// symbol and baseline text file, chunked where text exceeds
    /// `[search.text].max_chunk`.
    #[must_use]
    pub fn index_documents(&self) -> Vec<rift_ranking::IndexDocument> {
        self.index.index_documents()
    }

    /// Shares this captured tree's validated documentation metadata for atomic publication.
    #[must_use]
    pub fn documentation_snapshot(&self) -> Arc<rift_index::DocumentationCollection> {
        self.index.documentation_snapshot()
    }

    /// Returns each baseline text file split into more than one lexical
    /// chunk, paired with its chunk count, so a caller can warn about the
    /// split instead of it passing silently.
    #[must_use]
    pub fn chunked_text_files(&self) -> Vec<(CoreProjectPath, usize)> {
        self.index.chunked_text_files()
    }

    /// Refuses a `scope` that reaches packages on a revision read - a git `revision` the
    /// request names, or the commit this snapshot already serves - since package facts
    /// are served for the current tree alone. `symbols` and `search` share the rule.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] naming `scope` for a scope beyond `local` beside a
    /// revision.
    pub(crate) fn validate_dependency_scope(
        &self,
        scope: &SearchScope,
        git: bool,
    ) -> Result<(), RiftError> {
        if scope == &SearchScope::Local {
            return Ok(());
        }
        if git || self.revision.is_some() {
            return errors::server::read_invalid()
                .field("scope")
                .violation(LOCAL_SCOPE_NEEDED)
                .fail();
        }
        Ok(())
    }
}

/// Accepts a caller-supplied page size within the served limit.
///
/// # Errors
///
/// Returns `invalid_request` naming `limit` when the size is outside its bounds.
pub fn accepted_limit(requested: u64) -> Result<usize, RiftError> {
    accepted_max_results(requested, PAGE_LIMIT_MAX)
}

/// Accepts a result count within its surface bound.
///
/// # Errors
/// Returns a typed invalid request for an out-of-range count.
pub fn accepted_max_results(requested: u64, maximum: u64) -> Result<usize, RiftError> {
    if requested == 0 || requested > maximum {
        return errors::server::read_invalid()
            .field("max_results")
            .violation(format!("expected 1..={maximum}, received {requested}"))
            .fail();
    }
    Ok(usize::try_from(requested).unwrap_or(usize::MAX))
}

/// Accepts a 1-based page.
///
/// # Errors
/// Returns a typed invalid request for page zero.
pub fn accept_page(page: u64) -> Result<(), RiftError> {
    if page == 0 {
        return errors::server::read_invalid()
            .field("page")
            .violation("expected a 1-based page")
            .fail();
    }
    Ok(())
}

const _: () = assert!(PAGE_LIMIT_MAX <= usize::MAX as u64);

/// Whether a request's `revision` names a git commit, a reference or the staged files: the
/// states a read answers from a snapshot of its own, which serves no package fact and no
/// engine.
pub(crate) fn is_git_revision(revision: Option<&Revision>) -> bool {
    revision.is_some_and(|revision| {
        revision.git_revision().is_some() || revision.point() == RevisionPoint::Staged
    })
}

/// Why a read refuses a `packages` argument beside a revision.
const CURRENT_TREE_ALONE: &str = "package facts are served for the current tree alone";

/// Why a read refuses a `scope` past `local` beside a revision or a comparison. The scope can
/// come from `[search] default_scope`, so the text says which one to name.
pub(crate) const LOCAL_SCOPE_NEEDED: &str = "package facts are served for the current tree alone; \
     at a revision, in staged files or in a comparison name the scope `local`";

/// Why a `local` read refuses a `packages` argument.
const LOCAL_SCOPE_ALONE: &str = "the local scope reads the project alone";

/// Refuses a `packages` argument no read can send: `symbols` and `search` share the
/// rule.
///
/// A `local` scope reads the project alone, and a revision read serves no package fact,
/// so either leaves the argument nothing to change. The list is bounded by
/// [`REQUESTED_PACKAGES_MAX`], and each entry is classified against the lengths its
/// schema advertises before it can reach the global API.
///
/// # Errors
///
/// Returns [`RiftError`] naming `packages` for the first rule the argument breaks.
pub(crate) fn validate_requested_packages(
    scope: &SearchScope,
    rev: bool,
    packages: &[RequestedPackage],
) -> Result<(), RiftError> {
    match requested_packages_violation(scope, rev, packages) {
        Some(violation) => errors::server::read_invalid()
            .field("packages")
            .violation(violation)
            .fail(),
        None => Ok(()),
    }
}

/// The first rule a `packages` argument breaks, in precedence order: the read it rides
/// on, then the list bound, then each entry in list order.
fn requested_packages_violation(
    scope: &SearchScope,
    rev: bool,
    packages: &[RequestedPackage],
) -> Option<String> {
    match packages {
        [] => None,
        _ if rev => Some(CURRENT_TREE_ALONE.to_owned()),
        _ if scope == &SearchScope::Local => Some(LOCAL_SCOPE_ALONE.to_owned()),
        _ if packages.len() > REQUESTED_PACKAGES_MAX => Some(format!(
            "{} entries exceed the maximum {REQUESTED_PACKAGES_MAX}",
            packages.len()
        )),
        _ => packages.iter().enumerate().find_map(|(index, package)| {
            package
                .violation()
                .map(|violation| format!("entry {index} breaks {}", violation.as_ref()))
        }),
    }
}

/// Cuts one page out of a fully collected result set and states where the page sits.
///
/// `limit` is positive, as `accepted_limit` refuses zero, so
/// `pages` is `results.len().div_ceil(limit)`, zero for an empty set. A
/// `page` past the last page yields an empty page carrying the requested index
/// and the true page count.
pub(crate) fn page<T>(results: Vec<T>, page: u64, limit: usize) -> (Vec<T>, Pagination) {
    assert!(
        limit > 0,
        "page limit must be positive after acceptance: limit={limit}"
    );
    let total = results.len();
    let pagination = Pagination::new(page, limit as u64, total as u64);
    let start = Some(pagination.offset());
    let window = match start {
        Some(start) if start < total => results.into_iter().skip(start).take(limit).collect(),
        _ => Vec::new(),
    };
    (window, pagination)
}

/// Builds one hit's wire symbol, and the `symbol_disagreement` warning its retained
/// presentation disagreements raise, when it has an established identity to name in
/// one.
pub(crate) fn wire_symbol(
    index: &WorkspaceIndex,
    matched: SymbolMatch<'_>,
) -> Result<(Symbol, Option<ReadWarning>), RiftError> {
    if !rift_core::is_portable_name(&matched.symbol.name)
        || !rift_core::is_portable_name(&matched.symbol.qualified_name)
    {
        let placement = rift_syntax::DocumentPlacement::project_path(matched.file.path())?;
        let facts = matched.symbol.facts(matched.file.syntax().language());
        return Ok((
            rift_provider::AssembledSymbol::wire_facts(&facts, placement.origin()),
            None,
        ));
    }
    let readable = index.assembled_symbol(matched)?;
    let symbol = assembled_wire_symbol(&readable);
    let disagreement = symbol_disagreement_warning(readable.assembled());
    Ok((symbol, disagreement))
}

fn assembled_wire_symbol(readable: &ReadableSymbol) -> Symbol {
    readable.to_protocol_symbol()
}

/// The map entry of a recommendation with steps to run: the install step of a missing server,
/// then the command that selects it. `None` when nothing is to run or the folder is not a
/// project path.
fn map_recommendation(
    recommendation: crate::LspRecommendation,
) -> Option<rift_protocol::map::MapRecommendation> {
    let install = recommendation.status.install().map(str::to_owned);
    let commands = recommendation.status.commands().to_vec();
    let settings = recommendation.settings;
    if commands.is_empty() && settings.is_empty() {
        return None;
    }
    if recommendation.root != "." && CoreProjectPath::new(recommendation.root.as_str()).is_err() {
        return None;
    }
    Some(rift_protocol::map::MapRecommendation {
        language: Language::from_identity_segment(&recommendation.language).ok()?,
        root: recommendation.root,
        install,
        commands,
        settings,
    })
}

/// The `symbol_disagreement` warning one assembled symbol raises, when normalization
/// retained a presentation disagreement and the symbol has an established identity to
/// name in it. An unestablished symbol already says as much through its missing `fqdn`;
/// the warning adds nothing there, so it stays silent.
fn symbol_disagreement_warning(assembled: &rift_provider::AssembledSymbol) -> Option<ReadWarning> {
    if assembled.disagreements().is_empty() {
        return None;
    }
    let identity = assembled.identity()?;
    let providers: Vec<String> = assembled
        .disagreements()
        .iter()
        .map(|disagreement| {
            disagreement
                .contribution()
                .reference()
                .provider()
                .as_str()
                .to_owned()
        })
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    let detail = format!(
        "normalization selected one presentation for this symbol; {} disagree on at \
         least one field",
        providers.join(", "),
    );
    Some(ReadWarning::SymbolDisagreement {
        symbol: SymbolAddress::parse(identity.as_str()).expect("canonical symbol FQDN"),
        providers,
        detail,
    })
}

pub(crate) fn excerpt(file: &IndexedFile, range: ByteRange) -> &str {
    let start = usize::try_from(range.start)
        .unwrap_or(file.source().len())
        .min(file.source().len());
    let end = usize::try_from(range.end)
        .unwrap_or(file.source().len())
        .min(file.source().len());
    file.source().get(start..end).unwrap_or_default()
}

pub(crate) fn text_range(range: ByteRange) -> TextRange {
    TextRange {
        start: range.start,
        end: range.end,
    }
}

/// Composes the wire kind for one grammar fact: the provider's own kind word, as in
/// `function_item`. `language` rides beside `kind` in every payload that carries one, so
/// the wire kind carries no language prefix of its own.
fn wire_kind(kind: &str) -> ExactKind {
    ExactKind(kind.to_owned())
}

/// The registered provider filing facts under `language`.
///
/// Panics when no registered provider serves it: the index only produces
/// documents through registered providers, so an unserved language here is a
/// programmer invariant break, not a reachable operating state.
pub(crate) fn language_provider(language: &Language) -> &'static dyn SyntaxProvider {
    registry::provider_for_language(language).unwrap_or_else(|| {
        panic!(
            "an indexed document's language must have a registered syntax provider: language={}",
            language.identity_segment()
        )
    })
}

pub(crate) fn file_id(path: &CoreProjectPath) -> SourceAddress {
    SourceAddress::local_file(path.as_str()).unwrap_or_else(|error| {
        panic!("a nonempty validated project file path must form a source address: {error}")
    })
}

/// Projects one index-build warning onto its wire form.
pub(crate) fn wire_index_warning(warning: &WorkspaceIndexWarning) -> ReadWarning {
    let path = warning.path();
    if let WorkspaceIndexWarning::FrameworkContextUnresolved {
        framework, detail, ..
    } = warning
    {
        return ReadWarning::FrameworkContextUnresolved {
            unit: file_id(path),
            framework: *framework,
            detail: detail.clone(),
        };
    }
    if let WorkspaceIndexWarning::Rewritten(_) = warning {
        return ReadWarning::SourceChanging {
            unit: file_id(path),
            detail: warning.reason(),
        };
    }
    let absent = match warning {
        WorkspaceIndexWarning::UnreadableSource(_) => {
            "the file is absent from the index; give the server permission to read it, and it \
             is read without a restart"
        }
        WorkspaceIndexWarning::UnreadableFolder(_) => {
            "its files are absent from the index; give the server permission to read the \
             folder, and they are read without a restart"
        }
        _ => "the file is absent from the index",
    };
    ReadWarning::SourceUnavailable {
        unit: Some(file_id(path)),
        detail: format!(
            "{path} {reason}, so {absent}",
            path = path.as_str(),
            reason = warning.reason(),
        ),
    }
}

/// The warnings one answer carries for the files the index left out, whole or in part:
/// the `source_unavailable` warnings for the files left out whole, the first
/// [`SOURCE_WARNINGS_MAX`] in project-path order, the order the index keeps them in, then -
/// when more were left out - one more counting the rest, which `rift server logs` names one by
/// one; and one `large_file_unparsed` naming the files held as text alone.
pub(crate) fn source_warnings(warnings: &[WorkspaceIndexWarning]) -> Vec<ReadWarning> {
    selected_source_warnings(warnings.iter())
}

fn published_source_warnings(warnings: &[WorkspaceIndexWarning]) -> Vec<ReadWarning> {
    selected_source_warnings(warnings.iter().filter(|warning| {
        !warning.is_left_out_by_bound()
            || matches!(warning, WorkspaceIndexWarning::ParserOffsets(_))
    }))
}

/// [`source_warnings`] for the files `warnings` selects.
pub(crate) fn selected_source_warnings<'warning>(
    warnings: impl Iterator<Item = &'warning WorkspaceIndexWarning> + Clone,
) -> Vec<ReadWarning> {
    let framework = warnings
        .clone()
        .filter(|warning| {
            matches!(
                warning,
                WorkspaceIndexWarning::FrameworkContextUnresolved { .. }
            )
        })
        .collect::<Vec<_>>();
    let (unparsed, left_out): (Vec<&WorkspaceIndexWarning>, Vec<&WorkspaceIndexWarning>) = warnings
        .filter(|warning| {
            !matches!(
                warning,
                WorkspaceIndexWarning::FrameworkContextUnresolved { .. }
            )
        })
        .partition(|warning| warning.holds_text());
    let (moving, left_out): (Vec<_>, Vec<_>) = left_out
        .into_iter()
        .partition(|warning| matches!(warning, WorkspaceIndexWarning::Rewritten(_)));
    let mut warnings: Vec<ReadWarning> = left_out
        .iter()
        .take(SOURCE_WARNINGS_MAX)
        .map(|warning| wire_index_warning(warning))
        .collect();
    let rest = left_out.len().saturating_sub(SOURCE_WARNINGS_MAX);
    if rest > 0 {
        warnings.push(ReadWarning::SourceUnavailable {
            unit: None,
            detail: format!(
                "{rest} more files are absent from the index; rift server logs records them"
            ),
        });
    }
    warnings.extend(moving.into_iter().map(wire_index_warning));
    warnings.extend(unparsed_warning(&unparsed));
    warnings.extend(
        framework
            .into_iter()
            .take(SOURCE_WARNINGS_MAX)
            .map(wire_index_warning),
    );
    warnings
}

/// The one warning naming the files held as text the syntax provider does not parse, at
/// most [`SOURCE_WARNINGS_MAX`] of them, or none when no file is. Its detail counts the
/// files past each limit.
fn unparsed_warning(unparsed: &[&WorkspaceIndexWarning]) -> Option<ReadWarning> {
    if unparsed.is_empty() {
        return None;
    }
    let files = unparsed
        .iter()
        .take(SOURCE_WARNINGS_MAX)
        .map(|warning| file_id(warning.path()))
        .collect();
    let mut past = BTreeMap::<String, usize>::new();
    for warning in unparsed {
        let reason = match warning {
            WorkspaceIndexWarning::ParserOffsets(_) => {
                "at or above the parser's 4 GiB limit for 32-bit byte offsets".to_owned()
            }
            _ => warning.syntax_limit_key().map_or_else(
                || "past a fixed limit of the parser".to_owned(),
                |key| format!("past [providers.syntax] {key}"),
            ),
        };
        *past.entry(reason).or_default() += 1;
    }
    let limits = past
        .iter()
        .map(|(reason, count)| format!("{count} {reason}"))
        .collect::<Vec<_>>()
        .join(", ");
    let detail = format!(
        "The index holds the text of these files but could not extract their declarations ({limits})."
    );
    Some(ReadWarning::LargeFileUnparsed { files, detail })
}

/// Project-relative path, as the wire model carries it.
pub(crate) fn project_path(path: &CoreProjectPath) -> ProjectPath {
    ProjectPath(path.as_str().to_owned())
}

pub(crate) fn symbol_fqdn(
    index: &WorkspaceIndex,
    matched: SymbolMatch<'_>,
) -> Result<Option<SymbolAddress>, RiftError> {
    Ok(index
        .assembled_symbol(matched)?
        .identity()
        .map(|identity| SymbolAddress::parse(identity.as_str()).expect("canonical symbol FQDN")))
}

/// Reads the dependency context over every path `source_policy` makes visible.
///
/// The resolvers read manifests and lockfiles, and the Python `RECORD` lists that name
/// install folders; the one program the pass runs is a standard library version probe,
/// under `[dependencies] resolution = "auto"` alone and bounded by `dependencies.timeouts.command`.
/// The walk is the policy's own, so a manifest the `[source]` policy or `.gitignore`
/// hides reaches no resolver.
fn resolved_context(
    root: &Path,
    source_policy: &WorkspaceSourcePolicy,
    configuration: &DependenciesConfiguration,
    commands: Option<&crate::dependency::VersionCommands>,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<DependencyContext, RiftError> {
    let visible: Vec<ProjectPath> =
        rift_tracing::traced!(component = "dependency", operation = "dependency.walk", {
            source_policy.visible_paths()
        })?
        .iter()
        .map(project_path)
        .collect();
    let libraries = standard_libraries(source_policy, &visible);
    crate::dependency::read_workspace_context(
        root,
        &visible,
        &configuration.packages,
        crate::dependency::ResolutionPolicy::from(configuration),
        &libraries,
        commands,
        cancelled,
    )
}

/// The standard libraries the workspace's languages rely on: one per library whose
/// language the `[languages]` policy selects, enabled and with its `stdlib` key on, for
/// at least one visible path. A Rust workspace holding one `.py` file therefore names
/// `stdlib/python` too, and a library two languages name goes out while either keeps
/// the key on. A path two language entries claim names neither; the index refuses it on
/// its own.
fn standard_libraries(
    source_policy: &WorkspaceSourcePolicy,
    visible: &[ProjectPath],
) -> Vec<StandardLibrary> {
    let mut libraries: Vec<StandardLibrary> = visible
        .iter()
        .filter_map(|path| path_library(source_policy, &path.0))
        .collect();
    libraries.sort_unstable();
    libraries.dedup();
    libraries
}

/// The standard libraries the paths `changes` classifies as `wanted` rely on.
fn changed_libraries(
    source_policy: &WorkspaceSourcePolicy,
    changes: &PathChanges,
    wanted: PathChange,
) -> BTreeSet<StandardLibrary> {
    changes
        .iter()
        .filter(|(_, change)| {
            *change == wanted || (wanted == PathChange::Removed && *change == PathChange::Rewritten)
        })
        .filter_map(|(path, _)| path_library(source_policy, path.as_str()))
        .collect()
}

/// Whether each of `libraries` has one of `paths` that relies on it. The one walk of `paths`
/// ends at the path that names the last of them, and takes no path when there is none to find.
fn rely_on_all<'paths>(
    source_policy: &WorkspaceSourcePolicy,
    mut libraries: BTreeSet<StandardLibrary>,
    mut paths: impl Iterator<Item = &'paths str>,
) -> bool {
    while !libraries.is_empty() {
        let Some(path) = paths.next() else {
            return false;
        };
        if let Some(library) = path_library(source_policy, path) {
            libraries.remove(&library);
        }
    }
    true
}

/// The paths of the source files `index` holds, in project-path order.
fn indexed_paths(index: &WorkspaceIndex) -> impl Iterator<Item = &str> {
    index.files().map(|file| file.path().as_str())
}

/// The standard library the language `[languages]` selects, enabled and with its
/// `stdlib` key on, for one path relies on; `None` for a path of no such language.
fn path_library(source_policy: &WorkspaceSourcePolicy, path: &str) -> Option<StandardLibrary> {
    source_policy
        .language_policy()
        .language_for_path(Path::new(path))
        .ok()
        .flatten()
        .filter(|language| language.enabled() && language.stdlib())
        .and_then(|language| StandardLibrary::for_language(language.identity()))
}

/// The commit `rev` names in `repository`.
fn resolved_commit(
    repository: &Repository,
    rev: &RevisionId,
) -> Result<rift_history::ResolvedRevision, RiftError> {
    if let Some(violation) = rev.violation() {
        return errors::server::read_invalid()
            .field("revision")
            .violation(violation.as_str())
            .fail();
    }
    repository.resolve(&rev.0)
}

/// The Git state one local source address selects with its `revision`, `cached` and
/// `submodule` selectors.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceStateSelection {
    /// The workspace commit the state is read at, resolved by the workspace's repository.
    pub revision: Option<RevisionId>,
    /// Whether the workspace index's unconflicted entries are read, as `cached=true`
    /// selects; excludes `revision`.
    pub cached: bool,
    /// The child checkout below the workspace root whose recorded commit is read.
    pub submodule: Option<String>,
}

/// The submodule and index selectors a snapshot's local source context carries.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct SourceStateSelectors {
    submodule: Option<String>,
    cached: bool,
}

/// The base `laid` lies over, or `laid` itself when it holds every file.
fn base_of(laid: &Arc<WorkspaceIndex>) -> rift_index::WorkspaceBase {
    laid.base()
        .cloned()
        .unwrap_or_else(|| rift_index::WorkspaceBase::new(None, Arc::clone(laid)))
}

#[cfg(test)]
pub(crate) mod tests {
    use std::error::Error;
    use std::fs::{self, OpenOptions};
    use std::path::Path;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use rift_core::{LanguageFileSelections, SourceVisibility, TextFileInclusion};
    use rift_index::{LastCapture, capture_changes_with_languages};
    use rift_protocol::configuration::{LanguageConfiguration, WorkspaceConfiguration};
    use rift_protocol::read::{
        Language, PAGE_LIMIT_MAX, ProjectPath, ReadWarning, RevisionId, SearchScope, SyntaxKind,
        TextRange,
    };
    use serde_json::json;
    use tempfile::TempDir;

    use super::{
        Arc, DependenciesConfiguration, DependencyContextState, DependencyResolution,
        HistoryConfiguration, REQUESTED_PACKAGES_MAX, ReadService, RequestedPackage, RiftError,
        WorkspaceIndex, WorkspaceIndexLimits, accepted_limit, errors, validate_requested_packages,
    };

    type TestResult<T = ()> = Result<T, Box<dyn Error>>;

    pub(crate) fn local_identity(language: &str, names: &[&str]) -> String {
        use rift_protocol::identity::SymbolPath;

        let (&namespace, declarations) = names.split_first().expect("fixture namespace");
        let declarations = declarations.iter().map(|name| (*name).to_owned()).collect();
        let path = match language {
            "markdown" | "toml" | "json" | "yaml" => SymbolPath::file(namespace, declarations),
            _ => SymbolPath::declaration(vec![namespace.into()], declarations),
        };
        rift_protocol::identity::SymbolAddress::new(
            &Language::from_identity_segment(language).expect("fixture language"),
            &path,
        )
        .expect("canonical fixture identity")
        .as_str()
        .to_owned()
    }

    pub(crate) fn captured_rust_library(root: &Path, path: &str) -> TestResult {
        fs::write(
            root.join("Cargo.toml"),
            format!(
                "[package]\nname = \"beacon\"\nversion = \"1.0.0\"\n[lib]\npath = \"{path}\"\n"
            ),
        )?;
        Ok(())
    }

    fn captured_rust_package(root: &Path) -> TestResult {
        captured_rust_library(root, "src/lib.rs")
    }

    fn captured_typescript_package(root: &Path) -> TestResult {
        fs::write(
            root.join("package.json"),
            r#"{"name":"beacon","version":"1.0.0","types":"./src/routes.ts"}"#,
        )?;
        Ok(())
    }

    #[test]
    fn structural_declaration_contributions_change_across_commits() -> TestResult {
        let directory = tempfile::tempdir()?;
        rift_history::fixture::init(directory.path());
        let files = [
            (
                "docs.md",
                "Install",
                "# Install\n\nRun.\n",
                "# Install\n\nRun twice.\n",
            ),
            (
                "settings.json",
                "server",
                "{\"server\":{\"port\":1}}",
                "{\"server\":{\"port\":2}}",
            ),
            ("deploy.yml", "retries", "retries: 3\n", "retries: 5\n"),
        ];
        for (path, _, older, _) in files {
            fs::write(directory.path().join(path), older)?;
        }
        rift_history::fixture::commit_all(directory.path(), "introduce declarations");
        for (path, _, _, newer) in files {
            fs::write(directory.path().join(path), newer)?;
        }
        rift_history::fixture::commit_all(directory.path(), "change declarations");
        for (path, name, _, _) in files {
            structural_changes(directory.path(), path, name)?;
        }
        Ok(())
    }

    fn structural_changes(root: &Path, path: &str, name: &str) -> TestResult {
        let older = revision_service(root, "HEAD~1")?;
        let newer = revision_service(root, "HEAD")?;
        let state = |service: &ReadService| -> TestResult<String> {
            let path = rift_core::ProjectPath::new(path)?;
            let file = service
                .index()
                .file(&path)
                .ok_or("captured structural file")?;
            let symbol = file
                .syntax()
                .symbols()
                .iter()
                .find(|symbol| symbol.qualified_name == name)
                .ok_or("captured structural declaration")?;
            let identity = local_identity(
                &file.syntax().language().identity_segment(),
                &[path.as_str(), name],
            );
            assert_eq!(
                super::symbol_fqdn(service.index(), crate::search::declared(file, symbol))?
                    .as_ref()
                    .map(rift_protocol::identity::SymbolAddress::as_str),
                Some(identity.as_str())
            );
            Ok(file.source()[usize::try_from(symbol.item_range.start)?
                ..usize::try_from(symbol.item_range.end)?]
                .to_owned())
        };
        let older = state(&older)?;
        let newer = state(&newer)?;
        assert_ne!(older, newer, "captured declaration contribution changed");
        Ok(())
    }

    #[test]
    fn canonical_symbol_lookup_uses_the_selected_publication_context() -> TestResult {
        let (directory, service) = fixture()?;
        let address = rift_protocol::identity::SymbolAddress::parse(&local_identity(
            "rust",
            &["beacon", "Beacon"],
        ))?;
        let owner = rift_protocol::identity::parse_local_scope("local@api")?;
        let named = rift_index::WorkspaceIndex::build_with_owner(
            (directory.path(), owner.clone()),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
            &LanguageFileSelections::default(),
            None,
            &|| false,
        )?;
        assert_eq!(named.namespace(), &owner);
        for index in [service.index(), &named] {
            let matches = index.symbols_by_identity(&address, 10)?;
            assert!(!matches.is_empty());
            assert!(
                matches
                    .iter()
                    .all(|matched| matched.file.path().as_str() == "src/lib.rs")
            );
        }
        Ok(())
    }

    /// A read snapshot over `root` under `limits` and `languages`, built through the
    /// same entry point the server itself uses.
    fn reads_with(
        root: &std::path::Path,
        limits: WorkspaceIndexLimits,
        text_inclusion: &rift_core::TextFileInclusion,
        languages: &LanguageFileSelections,
    ) -> Result<ReadService, super::RiftError> {
        ReadService::build_with_languages(
            root,
            limits,
            &SourceVisibility::default(),
            text_inclusion,
            languages,
            HistoryConfiguration::default(),
            DependenciesConfiguration {
                resolution: DependencyResolution::Static,
                ..DependenciesConfiguration::default()
            },
        )
    }
    /// The snapshot the context reader makes of `pending`: the same index with the
    /// dependency context read for it. No rebuild reads the context itself.
    fn with_read_context(pending: &ReadService) -> TestResult<ReadService> {
        let context = ReadService::dependency_context_for_policy(
            pending.index.root(),
            pending.filesystem_policy("read the dependency context")?,
            pending,
            &|| false,
        )?;
        Ok(pending.with_dependency_context(Arc::new(context)))
    }

    #[test]
    fn all_resolver_observations_are_retained_and_invalidate_a_changed_input() -> TestResult {
        use rift_dependency::{FileObservation, StaticInputs};
        use rift_protocol::dependencies::DependenciesCollectionConfiguration;

        struct Manifests;
        impl StaticInputs for Manifests {
            fn collection(&self) -> DependenciesCollectionConfiguration {
                DependenciesCollectionConfiguration::default()
            }
            fn read_file(&mut self, path: &std::path::Path, _: u64) -> FileObservation {
                if path.file_name().is_some_and(|name| name == "package.json") {
                    let bytes = br#"{"name":"beacon","version":"1.0.0"}"#.to_vec();
                    let identity = rift_core::FileIdentity::Blob {
                        id: rift_core::GitBlobId::from_bytes([1; 20]),
                        length: bytes.len() as u64,
                    };
                    FileObservation::Bytes { bytes, identity }
                } else {
                    FileObservation::Absent
                }
            }
            fn canonical_path(&mut self, _: &std::path::Path) -> Option<std::path::PathBuf> {
                None
            }
            fn list_directory(&mut self, _: &std::path::Path) -> Vec<String> {
                Vec::new()
            }
        }
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::incomplete_resolver_observations_cannot_outlive_a_runtime_rebuild"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );
        let directory = TempDir::new()?;
        let service = ReadService::build_awaiting_context(super::ReadServiceBuild {
            root: directory.path(),
            limits: WorkspaceIndexLimits::default(),
            visibility: &SourceVisibility::default(),
            text_inclusion: &rift_core::TextFileInclusion::default(),
            languages: &LanguageFileSelections::default(),
            history: HistoryConfiguration::default(),
            dependencies: DependenciesConfiguration::default(),
            cancelled: &|| false,
            content_cache: None,
        })?;
        let resolve = |count| {
            let visible = (0..count)
                .map(|index| ProjectPath(format!("p{index:04}/package.json")))
                .collect::<Vec<_>>();
            rift_dependency::resolve_context(
                directory.path(),
                &visible,
                &[&rift_dependency::NpmResolver, &rift_dependency::BunResolver],
                &mut Manifests,
                &[],
            )
        };
        let complete = resolve(1);
        assert!(complete.resolver_inputs().is_some());
        let overflow = resolve(4096);
        assert!(
            overflow.resolver_inputs().is_some(),
            "every resolver observation is retained"
        );
        let omitted = ProjectPath("p4095/bun.lock".into());
        assert!(
            overflow.inputs().any(|path| path == &omitted),
            "the last negative probe is retained"
        );
        let changes = rift_index::PathChanges::between(
            &rift_index::WorkspaceFileKeys::new([]),
            &rift_index::WorkspaceFileKeys::new([(
                rift_core::ProjectPath::new(&omitted.0)?,
                fixture_file_key_1.clone(),
            )]),
        );
        let lockfile = directory.path().join(&omitted.0);
        fs::create_dir_all(lockfile.parent().ok_or("a member folder")?)?;
        fs::write(lockfile, r#"{"packages": {"zod": ["zod@4.0.0", ""]}}"#)?;
        let after = |service: &ReadService, changes: &rift_index::PathChanges| {
            service.dependency_context_after(changes, service.workspace_index())
        };
        let complete = service.with_dependency_context(Arc::new(complete));
        assert!(after(&complete, &changes).is_some());
        let incomplete = service.with_dependency_context(Arc::new(overflow));
        assert!(after(&incomplete, &changes).is_none());
        assert!(
            after(
                &incomplete,
                &rift_index::PathChanges::between(
                    &rift_index::WorkspaceFileKeys::new([]),
                    &rift_index::WorkspaceFileKeys::<rift_core::FileState>::new([])
                ),
            )
            .is_some(),
            "an unchanged capture keeps its resolver observations"
        );
        Ok(())
    }

    #[test]
    fn the_context_is_reread_only_when_one_of_its_inputs_changes() -> TestResult {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::the_context_is_reread_only_when_one_of_its_inputs_changes"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let directory = TempDir::new()?;
        fs::write(
            directory.path().join("Cargo.toml"),
            "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )?;
        fs::create_dir_all(directory.path().join("src"))?;
        fs::write(directory.path().join("src/lib.rs"), "pub fn beacon() {}\n")?;
        let service = ReadService::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;

        let changed = |path: &str| {
            rift_index::PathChanges::between(
                &rift_index::WorkspaceFileKeys::new([]),
                &rift_index::WorkspaceFileKeys::new([(
                    rift_core::ProjectPath::new(path).expect("fixture path"),
                    fixture_file_key_1.clone(),
                )]),
            )
        };

        let policy = service.filesystem_policy("read the dependency context")?;
        let awaited = |path: &str| {
            let (context, awaited) = service.context_after(policy, &changed(path), &service.index);
            (context, awaited.is_some())
        };
        let (kept, reread) = awaited("src/lib.rs");
        assert!(
            !reread && Arc::ptr_eq(&kept, &service.context),
            "a change outside the context's inputs keeps the standing context"
        );
        fs::write(
            directory.path().join("Cargo.toml"),
            "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [dependencies]\nserde = \"1\"\n",
        )?;
        let (held, reread) = awaited("Cargo.toml");
        assert!(
            reread && *held == rift_dependency::DependencyContext::default(),
            "a dependency change awaits a new read of the context"
        );
        Ok(())
    }

    /// An edit to an input of the context starts a new read when it moves a value the
    /// context was read from, and none otherwise: the kept context equals one read again,
    /// with the edited file's new identity.
    #[test]
    fn the_context_follows_the_values_it_was_read_from() -> TestResult {
        const MANIFEST: &str = "[package]\nname = \"probe\"\nversion = \"0.1.0\"\n\
                                edition = \"2021\"\n[dependencies]\nserde = \"1\"\n";
        const LOCKFILE: &str = "version = 4\n[[package]]\nname = \"serde\"\n\
                                version = \"1.0.228\"\n\
                                source = \"registry+https://github.com/rust-lang/crates.io-index\"\n";
        let directory = TempDir::new()?;
        let write = |path: &str, text: &str| fs::write(directory.path().join(path), text);
        fs::create_dir_all(directory.path().join("src"))?;
        write("src/lib.rs", "pub fn beacon() {}\n")?;
        write("Cargo.toml", MANIFEST)?;
        write("Cargo.lock", LOCKFILE)?;
        write(
            "package.json",
            r#"{"name": "web", "dependencies": {"zod": "^4.0.0"}}"#,
        )?;
        write(
            "pyproject.toml",
            "[project]\nname = \"tool\"\ndependencies = [\"httpx>=0.27\"]\n",
        )?;
        let service = ReadService::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;
        let key = |path: &str, generation: &str| {
            rift_index::WorkspaceFileKeys::new([(
                rift_core::ProjectPath::new(path).expect("fixture path"),
                rift_core::FileKey::released(
                    "server-fixture".into(),
                    generation.to_owned(),
                    path.into(),
                ),
            )])
        };
        let after = |service: &ReadService, path: &str| {
            let changes = rift_index::PathChanges::between(&key(path, "1"), &key(path, "2"));
            service.dependency_context_after(&changes, service.workspace_index())
        };

        for (path, text) in [
            (
                "Cargo.toml",
                format!("# A comment.\n{MANIFEST}[features]\ndefault = []\n"),
            ),
            (
                "Cargo.lock",
                format!("{LOCKFILE}dependencies = [\"serde_core\"]\n"),
            ),
            (
                "package.json",
                r#"{"name": "web", "scripts": {}, "dependencies": {"zod": "^4.0.0"}}"#.to_owned(),
            ),
            (
                "pyproject.toml",
                "[tool.ruff]\nline-length = 100\n[project]\nname = \"tool\"\n\
                 dependencies = [\"httpx>=0.27\"]\n"
                    .to_owned(),
            ),
        ] {
            // Writing a file back gives it another stat record, so each edit starts from a
            // context read of the files as they stand.
            let service = with_read_context(&service)?;
            let before = fs::read_to_string(directory.path().join(path))?;
            write(path, &text)?;
            let kept = after(&service, path).ok_or("the context is kept")?;
            let read = with_read_context(&service)?;
            assert_eq!(kept.as_ref(), read.context.as_ref(), "{path}");
            write(path, &before)?;
        }

        for (path, from, to) in [
            ("Cargo.toml", "serde = \"1\"", "serde = \"1.0.200\""),
            ("Cargo.lock", "1.0.228", "1.0.229"),
            ("package.json", "^4.0.0", "^4.1.0"),
            ("pyproject.toml", ">=0.27", ">=0.28"),
            ("Cargo.toml", "[package]", "[package"),
        ] {
            let before = fs::read_to_string(directory.path().join(path))?;
            write(path, &before.replace(from, to))?;
            assert!(after(&service, path).is_none(), "{path}: {to}");
            write(path, &before)?;
        }

        // The context was read while an edit stood that the index never saw; the edit back
        // is an edit against what the context was read from.
        write(
            "Cargo.toml",
            &MANIFEST.replace("serde = \"1\"", "log = \"0.4\""),
        )?;
        let between = with_read_context(&service)?;
        write("Cargo.toml", MANIFEST)?;
        assert!(after(&between, "Cargo.toml").is_none());

        fs::remove_file(directory.path().join("Cargo.lock"))?;
        assert!(
            after(&service, "Cargo.lock").is_none(),
            "a removed lockfile"
        );
        Ok(())
    }

    #[test]
    fn the_context_is_reread_when_a_language_gains_its_first_path_or_loses_its_last() -> TestResult
    {
        let directory = TempDir::new()?;
        let manifest = "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        fs::write(directory.path().join("Cargo.toml"), manifest)?;
        fs::create_dir_all(directory.path().join("src"))?;
        fs::write(directory.path().join("src/lib.rs"), "pub fn beacon() {}\n")?;
        fs::write(directory.path().join("src/extra.rs"), "pub fn extra() {}\n")?;
        let (limits, visibility) = (WorkspaceIndexLimits::default(), SourceVisibility::default());
        let text = rift_core::TextFileInclusion::default();
        let history = HistoryConfiguration::default();
        let service = ReadService::build(directory.path(), limits, &visibility, &text, history)?;
        let file_keys = |paths: &[(&str, u64)]| {
            rift_index::WorkspaceFileKeys::new(paths.iter().map(|(path, generation)| {
                (
                    rift_core::ProjectPath::new(*path).expect("fixture path"),
                    rift_core::FileKey::released(
                        "server-fixture".into(),
                        generation.to_string(),
                        (*path).into(),
                    ),
                )
            }))
        };
        let python = |service: &ReadService| {
            service
                .context
                .standard_libraries()
                .contains(&rift_dependency::StandardLibrary::Python)
        };
        assert!(
            !python(&service),
            "a Rust workspace names no Python library"
        );

        let tool: &[u8] = b"print('probe')\n";
        fs::write(directory.path().join("tool.py"), tool)?;
        let gained = service.rebuilt(&rift_index::PathChanges::between(
            &file_keys(&[]),
            &file_keys(&[("tool.py", 1)]),
        ))?;
        assert_eq!(
            gained.dependency_context_state(),
            DependencyContextState::Pending,
            "the first Python path awaits a new read of the context"
        );
        let gained = with_read_context(&gained)?;
        assert!(
            python(&gained),
            "the context read for the first Python path names `stdlib/python`"
        );

        fs::remove_file(directory.path().join("src/extra.rs"))?;
        let kept = gained.rebuilt(&rift_index::PathChanges::between(
            &file_keys(&[("src/extra.rs", 1)]),
            &file_keys(&[]),
        ))?;
        assert!(
            std::sync::Arc::ptr_eq(&kept.context, &gained.context),
            "removing one Rust path of two keeps the standing context"
        );

        fs::remove_file(directory.path().join("tool.py"))?;
        let lost = kept.rebuilt(&rift_index::PathChanges::between(
            &file_keys(&[("tool.py", 1)]),
            &file_keys(&[]),
        ))?;
        assert_eq!(
            lost.dependency_context_state(),
            DependencyContextState::Pending,
            "removing the last Python path awaits a new read of the context"
        );
        assert!(
            !python(&with_read_context(&lost)?),
            "the context read after the last Python path went names no Python library"
        );
        Ok(())
    }

    /// A rebuild that removes files of several languages at once keeps the context while each
    /// of them has a file left, and awaits a new read when one of them has none, whichever
    /// other languages stay.
    #[test]
    fn the_context_is_reread_when_one_of_several_removed_languages_has_no_file_left() -> TestResult
    {
        let directory = TempDir::new()?;
        for folder in ["src", "web"] {
            fs::create_dir(directory.path().join(folder))?;
        }
        let files = [
            ("a.py", "A = 1\n"),
            ("b.py", "B = 1\n"),
            ("src/extra.rs", "pub fn extra() {}\n"),
            ("src/lib.rs", "pub fn beacon() {}\n"),
            ("web/app.ts", "export const app = 1;\n"),
            ("web/more.ts", "export const more = 1;\n"),
        ];
        for (path, text) in files {
            fs::write(directory.path().join(path), text)?;
        }
        let service = reads_with(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &TextFileInclusion::default(),
            &LanguageFileSelections::default(),
        )?;
        let state_without = |removed: &[&str]| -> TestResult<DependencyContextState> {
            let mut changes = rift_index::PathChanges::default();
            for path in removed {
                fs::remove_file(directory.path().join(path))?;
                changes.record(
                    rift_core::ProjectPath::new(*path)?,
                    rift_index::PathChange::Removed,
                );
            }
            let state = service.rebuilt(&changes)?.dependency_context_state();
            for (path, text) in files {
                fs::write(directory.path().join(path), text)?;
            }
            Ok(state)
        };

        for (removed, expected) in [
            (
                &["b.py", "src/extra.rs", "web/more.ts"][..],
                DependencyContextState::Known,
            ),
            (
                &["web/app.ts", "web/more.ts"][..],
                DependencyContextState::Pending,
            ),
            (
                &["b.py", "src/extra.rs", "web/app.ts", "web/more.ts"][..],
                DependencyContextState::Pending,
            ),
            (
                &["a.py", "b.py", "web/app.ts", "web/more.ts"][..],
                DependencyContextState::Pending,
            ),
        ] {
            assert_eq!(state_without(removed)?, expected, "without {removed:?}");
        }
        Ok(())
    }

    /// Many removed files of one language are one library to look for, and the walk that looks
    /// for it takes each path once, up to the first that relies on it.
    #[test]
    fn many_removed_files_are_looked_up_in_one_walk() -> TestResult {
        let directory = TempDir::new()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let service = reads_with(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &TextFileInclusion::default(),
            &LanguageFileSelections::default(),
        )?;
        let source_policy = service.filesystem_policy("look libraries up")?;
        let mut changes = rift_index::PathChanges::default();
        for file in 0..100 {
            changes.record(
                rift_core::ProjectPath::new(format!("web/gone{file}.ts"))?,
                rift_index::PathChange::Removed,
            );
        }
        let removed =
            super::changed_libraries(source_policy, &changes, rift_index::PathChange::Removed);
        let held = ["a.py", "b.py", "src/lib.rs", "web/app.ts", "web/more.ts"];
        for (paths, expected) in [(&held[..], (true, 4)), (&held[..3], (false, 3))] {
            let mut taken = 0;
            let walked = paths.iter().copied().inspect(|_| taken += 1);
            let found = super::rely_on_all(source_policy, removed.clone(), walked);
            assert_eq!((found, taken), expected, "{paths:?}");
        }
        Ok(())
    }

    /// `[languages.<name>] stdlib = false` leaves that language's library out of the
    /// context, while a library another present language names with the key on stays: a
    /// `.ts` and a `.js` file with the key off on `typescript` still name `stdlib/node`.
    #[test]
    fn the_stdlib_key_leaves_a_library_out_unless_another_present_language_names_it() -> TestResult
    {
        use rift_dependency::StandardLibrary::{Node, Python};

        let directory = TempDir::new()?;
        fs::write(directory.path().join("tool.py"), "print('probe')\n")?;
        fs::write(directory.path().join("app.ts"), "export const a = 1;\n")?;
        fs::write(directory.path().join("app.js"), "export const b = 2;\n")?;
        let read = |switches: &[(&str, bool)]| -> TestResult<ReadService> {
            let mut configuration = WorkspaceConfiguration::default();
            for (name, stdlib) in switches {
                configuration.languages.insert(
                    (*name).to_owned(),
                    LanguageConfiguration {
                        stdlib: *stdlib,
                        ..LanguageConfiguration::default()
                    },
                );
            }
            let languages = LanguageFileSelections::from(&configuration);
            let text_inclusion = rift_core::TextFileInclusion::default();
            let limits = WorkspaceIndexLimits::default();
            let reads = reads_with(directory.path(), limits, &text_inclusion, &languages)?;
            Ok(reads)
        };
        let named = |service: &ReadService| -> Vec<String> {
            service
                .context
                .entries()
                .iter()
                .map(|entry| format!("{}/{}", entry.manager, entry.name))
                .collect()
        };

        let defaults = read(&[])?;
        let python_off = read(&[("python", false)])?;
        let typescript_off = read(&[("typescript", false)])?;
        let both_off = read(&[("typescript", false), ("javascript", false)])?;

        assert_eq!(
            named(&defaults),
            ["npm/typescript", "stdlib/node", "stdlib/python"]
        );
        assert_eq!(
            python_off
                .context
                .standard_libraries()
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            [Node]
        );
        assert_eq!(
            typescript_off
                .context
                .standard_libraries()
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            [Node, Python],
            "`javascript` names the Node.js library with its key on"
        );
        assert_eq!(named(&both_off), ["stdlib/python"]);
        Ok(())
    }

    #[test]
    fn a_gitignore_chain_past_the_file_bound_refuses_the_snapshot() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join(".gitignore"), "build\n")?;
        fs::create_dir(directory.path().join("nested"))?;
        fs::write(directory.path().join("nested/.gitignore"), "out\n")?;
        let limits = WorkspaceIndexLimits::new(1, 1_024, 1_048_576, 16)?;
        // No text pattern selects the ignore files themselves, so the index reads none of
        // them and the file bound is spent on the chain the source policy compiles.
        let text_inclusion = rift_core::TextFileInclusion::new(Vec::new(), 1_024);
        let languages = LanguageFileSelections::default();

        let error = reads_with(directory.path(), limits, &text_inclusion, &languages)
            .expect_err("an ignore chain past the file bound cannot be compiled");

        assert_eq!(error.slug(), errors::index::workspace_too_many_files::SLUG);
        assert!(
            error
                .context()
                .any(|(key, value)| key == "maximum" && value == "1")
        );
        Ok(())
    }

    /// The bytes a name lookup hit's `range` spans in the file its `path` names below `root`.
    fn declared_text(root: &Path, hit: &serde_json::Value) -> TestResult<String> {
        let path = hit["path"].as_str().ok_or("hit path")?;
        let start = usize::try_from(hit["range"]["start"].as_u64().ok_or("range start")?)?;
        let end = usize::try_from(hit["range"]["end"].as_u64().ok_or("range end")?)?;
        let source = fs::read_to_string(root.join(path))?;
        Ok(source
            .get(start..end)
            .ok_or("range inside the file")?
            .to_owned())
    }

    /// The outermost declaration syntax element a name lookup hit spans, with its source text.
    struct ItemSyntax {
        contribution: Option<rift_protocol::identity::SourceAddress>,
        unit: rift_protocol::identity::SourceAddress,
        range: TextRange,
        source: String,
    }

    /// The item syntax element `service`'s publication holds over the bytes a name lookup hit
    /// spans.
    fn item_syntax_element(
        service: &ReadService,
        hit: &serde_json::Value,
    ) -> TestResult<ItemSyntax> {
        use rift_protocol::identity::SourceAddress;
        use rift_protocol::source_bytes::SourceContent;
        let path = rift_core::ProjectPath::new(hit["path"].as_str().ok_or("hit path")?)?;
        let range = TextRange {
            start: hit["range"]["start"].as_u64().ok_or("range start")?,
            end: hit["range"]["end"].as_u64().ok_or("range end")?,
        };
        let read = service
            .publication_sources(&path, std::iter::once(range.clone()))?
            .remove(0);
        let [SourceContent::Text { text, .. }] = read.contents.as_slice() else {
            return Err("source text".into());
        };
        let item = read
            .syntax
            .iter()
            .flatten()
            .find(|element| {
                element.contribution.as_ref().and_then(SourceAddress::range) == Some(&element.range)
            })
            .ok_or("the symbol's item syntax element")?;
        let start = usize::try_from(item.range.start - range.start)?;
        let end = usize::try_from(item.range.end - range.start)?;
        Ok(ItemSyntax {
            contribution: item.contribution.clone(),
            unit: item.unit.clone(),
            range: item.range.clone(),
            source: text.get(start..end).ok_or("item bytes")?.to_owned(),
        })
    }

    fn fixture() -> TestResult<(TempDir, ReadService)> {
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("Cargo.toml"),
            "[package]\nname = \"beacon\"\nversion = \"1.0.0\"\n",
        )?;
        fs::create_dir(directory.path().join("src"))?;
        fs::write(
            directory.path().join("src/lib.rs"),
            "pub struct Beacon;\nimpl Beacon { pub fn signal(&self) {} }\n",
        )?;
        fs::write(directory.path().join("README.md"), "Beacon docs")?;
        let service = ReadService::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;
        Ok((directory, service))
    }

    /// The content keys are the identity keys the build recorded for each file, so a
    /// comparison against the lexical store's recorded keys reads no file again.
    #[test]
    fn file_keys_answer_the_identity_key_of_each_indexed_file() -> TestResult {
        let (_directory, service) = fixture()?;
        let path = rift_core::ProjectPath::new("src/lib.rs")?;
        assert_eq!(
            service.file_keys().get(&path),
            service.file_key(&path).cloned()
        );
        assert!(service.file_keys().get(&path).is_some());
        Ok(())
    }

    /// `ReadService::edges` serves a captured call from its owner and to its target.
    #[test]
    fn edges_serve_a_captured_call_in_both_directions() -> TestResult {
        let directory = tempfile::tempdir()?;
        captured_rust_package(directory.path())?;
        fs::create_dir(directory.path().join("src"))?;
        fs::write(
            directory.path().join("src/lib.rs"),
            "pub fn alpha() {}\npub fn beta() { alpha(); }\n",
        )?;
        let service = ReadService::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;
        let independent_index = WorkspaceIndex::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
        )?;

        let beta = rift_protocol::identity::SymbolAddress::parse(&local_identity(
            "rust",
            &["beacon", "beta"],
        ))?;
        let alpha = rift_protocol::identity::SymbolAddress::parse(&local_identity(
            "rust",
            &["beacon", "alpha"],
        ))?;
        let calls = |edges: Vec<&crate::CapturedEdge>| {
            edges
                .into_iter()
                .filter(|edge| edge.kind() == rift_protocol::read::EdgeKind::Calls)
                .map(|edge| (edge.from().clone(), edge.to().clone()))
                .collect::<Vec<_>>()
        };
        let call = vec![(beta.clone(), alpha.clone())];
        assert_eq!(calls(service.edges()?.outgoing(&beta)), call);
        assert_eq!(calls(service.edges()?.incoming(&alpha)), call);
        let records = independent_index
            .occurrence_records(&service.local_context()?)
            .map_err(|reason| format!("independent occurrences: {reason:?}"))?;
        let independent = crate::CapturedEdges::new(service.index(), &records)?;
        assert_eq!(calls(independent.outgoing(&beta)), call);
        Ok(())
    }

    const DOCUMENTED_SOURCE: &str = "/// A beacon.\n#[derive(Debug)]\npub struct Beacon;\n";

    fn documented_fixture() -> TestResult<(TempDir, ReadService)> {
        let directory = tempfile::tempdir()?;
        captured_rust_package(directory.path())?;
        fs::create_dir(directory.path().join("src"))?;
        fs::write(directory.path().join("src/lib.rs"), DOCUMENTED_SOURCE)?;
        let service = ReadService::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;
        Ok((directory, service))
    }

    /// The wire carries the full tree revision.
    #[test]
    fn workspace_revision_reaches_the_wire_whole() -> TestResult {
        let (_directory, service) = fixture()?;
        let full = service.index().tree_revision();
        assert_eq!(service.tree_revision(), full);
        assert!(rift_protocol::revision::is_tree_revision(&full), "{full}");
        Ok(())
    }

    #[test]
    fn symbol_read_returns_normalized_identity_and_omits_the_common_origin() -> TestResult {
        let (directory, service) = fixture()?;
        let value = json!({"hits": declared(&service, "Beacon")?});
        let symbol = &value["hits"][0]["symbol"];

        assert_eq!(symbol["name"], "Beacon");
        assert_eq!(symbol["visibility"], "pub");
        assert!(
            symbol["kinds"]
                .as_array()
                .is_some_and(|contributions| contributions.contains(&json!("public")))
        );
        assert!(
            symbol["fqdn"]
                .as_str()
                .is_some_and(|id| id.ends_with("#Beacon"))
        );
        assert!(
            symbol.get("origin").is_none(),
            "a project-authored symbol with no package must omit origin entirely: {symbol}"
        );
        assert_eq!(
            declared_text(directory.path(), &value["hits"][0])?,
            "pub struct Beacon;"
        );
        assert!(
            value.get("warnings").is_none(),
            "a single-provider fixture with no disagreement raises no warning: {value}"
        );
        Ok(())
    }

    /// Pins the serialized symbol and syntax element shape: the document's generic
    /// kind, contribution, visibility, and container fields must serve the exact
    /// bytes the per-kind helpers served before them.
    #[test]
    fn symbol_and_syntax_element_wire_shape_is_unchanged() -> TestResult {
        let (_directory, service) = fixture()?;
        let value = json!({"hits": declared(&service, "signal")?});

        let symbol = &value["hits"][0]["symbol"];
        assert_eq!(symbol["language"], json!("rust"));
        assert_eq!(symbol["kind"], json!("function"));
        assert_eq!(symbol["kinds"], json!(["value", "callable", "public"]));
        assert_eq!(symbol["visibility"], json!("pub"));
        assert_eq!(
            symbol["container"],
            json!(local_identity("rust", &["beacon", "Beacon"]))
        );

        let item = item_syntax_element(&service, &value["hits"][0])?;
        let contribution = item
            .contribution
            .as_ref()
            .ok_or("the item belongs to a contribution")?;
        assert_eq!(contribution.without_range(), item.unit);
        assert_eq!(contribution.range(), Some(&item.range));

        let top_value = json!({"hits": declared(&service, "Beacon")?});
        let beacon = &top_value["hits"][0]["symbol"];
        assert_eq!(beacon["kind"], json!("struct"));
        assert_eq!(
            beacon["kinds"],
            json!(["type", "public", "member_container"])
        );
        assert!(
            beacon.get("container").is_none(),
            "a top-level declaration serves no container"
        );
        Ok(())
    }

    #[test]
    fn invalid_root_preserves_index_error_source() {
        let error = ReadService::build(
            std::path::Path::new("not-a-real-rift-workspace"),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )
        .expect_err("missing root must fail");

        assert_eq!(
            error.slug(),
            rift_error::errors::index::workspace_invalid_root::SLUG
        );
        assert!(std::error::Error::source(&error).is_some());
    }

    /// The declarations matching `name`, ranked, each with its wire symbol, path, and range.
    pub(crate) fn declared(service: &ReadService, name: &str) -> TestResult<serde_json::Value> {
        let index = service.index();
        let mut matches = index.symbols(name)?;
        matches.extend(index.left_out_symbols(name)?);
        matches.sort_by_key(|matched| (matched.rank, matched.symbol.qualified_name.as_str()));
        let hits = matches
            .into_iter()
            .map(|matched| {
                let (symbol, _) = super::wire_symbol(index, matched)?;
                Ok(json!({
                    "symbol": symbol,
                    "path": matched.file.path().as_str(),
                    "range": super::text_range(matched.symbol.range),
                }))
            })
            .collect::<TestResult<Vec<_>>>()?;
        Ok(serde_json::Value::Array(hits))
    }

    /// The FQDN of the best declaration matching `name`.
    pub(crate) fn declared_fqdn(
        service: &ReadService,
        name: &str,
    ) -> TestResult<rift_protocol::identity::SymbolAddress> {
        Ok(serde_json::from_value(
            declared(service, name)?[0]["symbol"]["fqdn"].clone(),
        )?)
    }

    /// One project whose `src/lib.rs` holds `source` alone.
    pub(crate) fn project_fixture(source: &str) -> TestResult<(TempDir, ReadService)> {
        let directory = tempfile::tempdir()?;
        captured_rust_package(directory.path())?;
        fs::create_dir(directory.path().join("src"))?;
        fs::write(directory.path().join("src/lib.rs"), source)?;
        let visibility = SourceVisibility::default();
        let text_inclusion = rift_core::TextFileInclusion::default();
        let history = HistoryConfiguration::default();
        let limits = WorkspaceIndexLimits::default();
        let root = directory.path();
        let service = ReadService::build(root, limits, &visibility, &text_inclusion, history)?;
        Ok((directory, service))
    }

    #[test]
    fn raw_four_byte_names_answer_physical_reads_with_canonical_identity() -> TestResult {
        let retained = "𐐀".repeat(3000);
        let long = "𐐀".repeat(4097);
        let source = format!(
            "/// Retained declaration.\npub fn {retained}() -> u8 {{ 1 }}\n\
             /// Long declaration.\npub fn {long}() -> u8 {{ 2 }}\n\
             pub fn finish() {{}}\n"
        );
        let (_directory, service) = project_fixture(&source)?;
        let hits = declared(&service, &retained)?;
        assert_eq!(
            hits.as_array().map(Vec::len),
            Some(2),
            "the exact name, then the long name it prefixes"
        );
        assert_eq!(hits[1]["symbol"]["name"], json!(long));
        let hit = &hits[0];
        assert_eq!(hit["symbol"]["name"], json!(retained));
        assert!(hit["symbol"].get("fqdn").is_some());
        assert_eq!(hit["path"], json!("src/lib.rs"));
        let range: TextRange = serde_json::from_value(hit["range"].clone())?;
        let span = usize::try_from(range.start)?..usize::try_from(range.end)?;
        assert!(
            source
                .get(span)
                .is_some_and(|text| text.contains(&retained))
        );
        assert!(
            hit["symbol"]["signatures"]
                .as_array()
                .is_some_and(|rows| !rows.is_empty())
        );
        assert!(
            hit["symbol"]["documentation"]
                .as_array()
                .is_some_and(|rows| !rows.is_empty())
        );
        let raw_address = format!(
            "rift://symbol/rust/beacon#{}",
            rift_core::encode_path(&retained),
        );
        let address = rift_protocol::identity::SymbolAddress::new(
            &Language::from_identity_segment("rust")?,
            &rift_protocol::identity::SymbolPath::declaration(
                vec!["beacon".into()],
                vec![retained],
            ),
        );
        assert_eq!(address?.as_str(), raw_address);
        let exact: rift_protocol::symbol_read::SymbolCandidatesParams =
            serde_json::from_value(json!({"fqdn": raw_address}))?;
        assert_eq!(exact.fqdn.as_str(), raw_address);
        let neighbor = declared(&service, "finish")?;
        assert_eq!(neighbor.as_array().map(Vec::len), Some(1));
        let symbol = &neighbor[0]["symbol"];
        assert!(symbol.get("fqdn").is_some());
        let mut edge = json!({
            "from": symbol["fqdn"],
            "to": symbol["fqdn"],
            "kind": symbol["kind"],
            "kinds": ["calls"],
            "providers": ["static"], "derivation": "syntax"
        });
        assert!(serde_json::from_value::<rift_protocol::read::Edge>(edge.clone()).is_ok());
        edge["to"] = json!(raw_address);
        assert!(serde_json::from_value::<rift_protocol::read::Edge>(edge).is_ok());
        Ok(())
    }

    /// One project holding `pub fn beacon` alone.
    fn beacon_fixture() -> TestResult<(TempDir, ReadService)> {
        project_fixture("pub fn beacon() {}\n")
    }

    fn packages_violation(error: &RiftError) -> Option<String> {
        if error.slug() != errors::server::read_invalid::SLUG
            || !error
                .context()
                .any(|(key, value)| key == "field" && value == "packages")
        {
            return None;
        }
        error
            .context()
            .find_map(|(key, value)| (key == "violation").then_some(value))
    }

    /// The argument holds at most `REQUESTED_PACKAGES_MAX` entries, and the first entry
    /// outside its advertised lengths is named by position and rule.
    #[test]
    fn requested_packages_refuse_past_the_bound_and_name_a_malformed_entry() {
        let package = |name: &str| RequestedPackage {
            manager: "cargo".to_owned(),
            registry: None,
            name: name.to_owned(),
            version: None,
        };
        let at_bound = vec![package("serde"); REQUESTED_PACKAGES_MAX];
        assert!(validate_requested_packages(&SearchScope::All, false, &at_bound).is_ok());
        assert!(validate_requested_packages(&SearchScope::Local, true, &[]).is_ok());

        let past_bound = vec![package("serde"); REQUESTED_PACKAGES_MAX + 1];
        let error = validate_requested_packages(&SearchScope::Global, false, &past_bound)
            .expect_err("one entry past the bound refuses");
        assert_eq!(
            packages_violation(&error),
            Some("65 entries exceed the maximum 64".to_owned())
        );

        let error = validate_requested_packages(
            &SearchScope::All,
            false,
            &[package("serde"), package(""), package("")],
        )
        .expect_err("an empty name refuses");
        assert_eq!(
            packages_violation(&error),
            Some("entry 1 breaks name_length".to_owned())
        );
    }

    /// A rebuild or a rescan of a snapshot that awaits its dependency context keeps the
    /// pending context and reads none itself, whatever the changes name: the read under
    /// way owns the version probes, so one that hangs holds no rebuild.
    #[test]
    fn a_rebuild_from_a_pending_context_reads_no_context() -> TestResult {
        let (directory, service) = beacon_fixture()?;
        let pending = service.awaiting_dependency_context();
        let file_keys = |paths: &[(&str, u64)]| {
            rift_index::WorkspaceFileKeys::new(paths.iter().map(|(path, generation)| {
                (
                    rift_core::ProjectPath::new(*path).expect("fixture path"),
                    rift_core::FileKey::released(
                        "server-fixture".into(),
                        generation.to_string(),
                        (*path).into(),
                    ),
                )
            }))
        };
        let after: &[u8] =
            b"[package]\nname = \"beacon\"\nversion = \"1.0.1\"\n[lib]\npath = \"src/lib.rs\"\n";
        let tool: &[u8] = b"print('probe')\n";
        fs::write(directory.path().join("Cargo.toml"), after)?;
        fs::write(directory.path().join("tool.py"), tool)?;

        let rebuilt = pending.rebuilt(&rift_index::PathChanges::between(
            &file_keys(&[("Cargo.toml", 1)]),
            &file_keys(&[("Cargo.toml", 2), ("tool.py", 1)]),
        ))?;
        assert!(
            Arc::ptr_eq(&rebuilt.context, &pending.context),
            "a manifest edit and a first Python path keep the pending context"
        );
        assert_eq!(
            rebuilt.dependency_context_state(),
            DependencyContextState::Pending
        );

        let rescanned = pending.rescanned(
            directory.path(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            &rift_core::LanguageFileSelections::default(),
        )?;
        assert!(
            Arc::ptr_eq(&rescanned.context, &pending.context),
            "a full rescan keeps the pending context"
        );
        assert_eq!(
            rescanned.dependency_context_state(),
            DependencyContextState::Pending
        );
        Ok(())
    }

    /// A rebuild of a pending snapshot awaits the same read as its base while no changed
    /// path is a context input and the set of languages in the index stays the same: a
    /// source edit or a further file of a present language keeps it. A manifest, a
    /// lockfile, a registry setting, a first path of another language, the removal of a language's last path,
    /// and a full rescan await a read of their own.
    #[test]
    fn a_pending_rebuild_keeps_the_awaited_read_while_no_context_input_moves() -> TestResult {
        let (directory, service) = beacon_fixture()?;
        assert!(!service.awaits_same_context_read(&service));
        let pending = service.awaiting_dependency_context();
        assert!(pending.awaits_same_context_read(&pending));
        let file_keys = |paths: &[(&str, u64)]| {
            rift_index::WorkspaceFileKeys::new(paths.iter().map(|(path, generation)| {
                (
                    rift_core::ProjectPath::new(*path).expect("fixture path"),
                    rift_core::FileKey::released(
                        "server-fixture".into(),
                        generation.to_string(),
                        (*path).into(),
                    ),
                )
            }))
        };
        let edited: &[u8] = b"pub fn beacon() {}\npub fn signal() {}\n";
        let other: &[u8] = b"pub fn other() {}\n";
        let tool: &[u8] = b"print('probe')\n";
        let manifest: &[u8] =
            b"[package]\nname = \"beacon\"\nversion = \"1.0.1\"\n[lib]\npath = \"src/lib.rs\"\n";
        let lockfile: &[u8] = b"version = 4\n";
        let registry: &[u8] = b"registry=https://registry.example/releases/\n";
        fs::write(directory.path().join("src/lib.rs"), edited)?;
        fs::write(directory.path().join("src/other.rs"), other)?;
        fs::write(directory.path().join("tool.py"), tool)?;
        fs::write(directory.path().join("Cargo.toml"), manifest)?;
        fs::write(directory.path().join("Cargo.lock"), lockfile)?;
        fs::write(directory.path().join(".npmrc"), registry)?;
        let rebuilt = |before: &[&str], after: &[&str]| {
            pending.rebuilt(&rift_index::PathChanges::between(
                &file_keys(&before.iter().map(|path| (*path, 1)).collect::<Vec<_>>()),
                &file_keys(&after.iter().map(|path| (*path, 2)).collect::<Vec<_>>()),
            ))
        };

        for (case, before, after, keeps) in [
            (
                "a source edit",
                &["src/lib.rs"][..],
                &["src/lib.rs"][..],
                true,
            ),
            ("a further Rust file", &[][..], &["src/other.rs"][..], true),
            (
                "a manifest edit",
                &["Cargo.toml"][..],
                &["Cargo.toml"][..],
                false,
            ),
            ("a lockfile", &[][..], &["Cargo.lock"][..], false),
            ("a registry setting", &[][..], &[".npmrc"][..], false),
            ("a first Python path", &[][..], &["tool.py"][..], false),
        ] {
            let rebuilt = rebuilt(before, after)?;
            assert_eq!(
                rebuilt.dependency_context_state(),
                DependencyContextState::Pending,
                "{case}"
            );
            assert_eq!(rebuilt.awaits_same_context_read(&pending), keeps, "{case}");
        }

        fs::remove_file(directory.path().join("src/lib.rs"))?;
        let removed = rebuilt(&["src/lib.rs"], &[])?;
        assert!(
            !removed.awaits_same_context_read(&pending),
            "the removal of the last Rust path"
        );

        let rescanned = pending.rescanned(
            directory.path(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            &rift_core::LanguageFileSelections::default(),
        )?;
        assert_eq!(
            rescanned.dependency_context_state(),
            DependencyContextState::Pending
        );
        assert!(
            !rescanned.awaits_same_context_read(&pending),
            "a full rescan"
        );
        Ok(())
    }

    /// A context whose read failed knows none of its inputs, so an edit to any file a
    /// read takes as input reads it again: a lockfile and a toolchain pin as much as a
    /// manifest. A source edit keeps it.
    #[test]
    fn a_rebuild_reads_an_unavailable_context_again_after_a_lockfile_edit() -> TestResult {
        let (directory, service) = beacon_fixture()?;
        let unavailable = service.with_dependency_context(Arc::new(
            rift_dependency::DependencyContext::unavailable("the read failed".to_owned()),
        ));
        let file_keys = |paths: &[(&str, u64)]| {
            rift_index::WorkspaceFileKeys::new(paths.iter().map(|(path, generation)| {
                (
                    rift_core::ProjectPath::new(*path).expect("fixture path"),
                    rift_core::FileKey::released(
                        "server-fixture".into(),
                        generation.to_string(),
                        (*path).into(),
                    ),
                )
            }))
        };
        let source_after: &[u8] = b"pub fn beacon() {}\npub fn signal() {}\n";
        fs::write(directory.path().join("src/lib.rs"), source_after)?;
        let source_edit = unavailable.rebuilt(&rift_index::PathChanges::between(
            &file_keys(&[("src/lib.rs", 1)]),
            &file_keys(&[("src/lib.rs", 2)]),
        ))?;
        assert!(
            Arc::ptr_eq(&source_edit.context, &unavailable.context),
            "a source edit keeps the unavailable context"
        );

        for (input, _, after) in [
            ("Cargo.lock", &b"version = 3\n"[..], &b"version = 4\n"[..]),
            ("uv.lock", &b"version = 1\n"[..], &b"version = 2\n"[..]),
            (
                "rust-toolchain.toml",
                &b"[toolchain]\nchannel = \"1.90\"\n"[..],
                &b"[toolchain]\nchannel = \"1.91\"\n"[..],
            ),
        ] {
            fs::write(directory.path().join(input), after)?;
            let rebuilt = unavailable.rebuilt(&rift_index::PathChanges::between(
                &file_keys(&[(input, 1)]),
                &file_keys(&[(input, 2)]),
            ))?;
            assert_eq!(
                rebuilt.dependency_context_state(),
                DependencyContextState::Pending,
                "an edit to {input} awaits a new read of the unavailable context"
            );
            assert!(
                !Arc::ptr_eq(&with_read_context(&rebuilt)?.context, &unavailable.context),
                "the read after an edit to {input} replaces the unavailable context"
            );
        }
        Ok(())
    }

    /// A snapshot given a new dependency context serves the index it had, and the
    /// pending state ends with the context that replaces the awaited one.
    #[test]
    fn a_new_dependency_context_shares_the_published_index() -> TestResult {
        let (_directory, service) = beacon_fixture()?;
        assert_eq!(
            service.dependency_context_state(),
            DependencyContextState::Known
        );
        let pending = service.awaiting_dependency_context();
        assert_eq!(
            pending.dependency_context_state(),
            DependencyContextState::Pending
        );

        let requested = [RequestedPackage {
            manager: "cargo".to_owned(),
            registry: None,
            name: "serde".to_owned(),
            version: Some("1.0.228".to_owned()),
        }];
        let context = Arc::new(
            pending
                .dependency_context()
                .with_requested(&requested, rift_dependency::PACKAGES_MAX),
        );
        let shared = pending.with_dependency_context(Arc::clone(&context));

        assert!(
            Arc::ptr_eq(&shared.index, &pending.index),
            "the new snapshot serves the same index"
        );
        assert!(Arc::ptr_eq(shared.dependency_context(), &context));
        assert!(!Arc::ptr_eq(
            shared.dependency_context(),
            pending.dependency_context()
        ));
        assert_eq!(
            shared.dependency_context_state(),
            DependencyContextState::Known
        );
        assert_eq!(shared.workspace_states(), pending.workspace_states());
        assert_eq!(shared.symbol_count(), pending.symbol_count());
        Ok(())
    }

    /// A read naming packages resolves a context of its own, and one naming none reads
    /// the snapshot's context itself.
    #[test]
    fn read_context_applies_the_requested_packages_for_one_read() -> TestResult {
        let (_directory, service) = beacon_fixture()?;
        let unchanged = service.read_context(&SearchScope::Global, None, &[])?;
        assert!(Arc::ptr_eq(&unchanged, service.dependency_context()));

        let requested = [RequestedPackage {
            manager: "cargo".to_owned(),
            registry: None,
            name: "serde".to_owned(),
            version: Some("1.0.228".to_owned()),
        }];
        let held = service.dependency_context().entries().to_vec();
        let mut expected = held.clone();
        expected.push(requested[0].context_entry());
        expected.sort();
        let read = service.read_context(&SearchScope::All, None, &requested)?;
        assert_eq!(read.entries(), expected);
        assert_eq!(service.dependency_context().entries(), held);

        let error = service
            .read_context(&SearchScope::Local, None, &requested)
            .expect_err("a local read names no package");
        assert!(packages_violation(&error).is_some(), "{error}");
        Ok(())
    }

    #[test]
    fn documentation_error_keeps_its_identity_and_evidence() {
        let candidate = rift_index::DocumentationCollection::from_candidate_blocks(
            rift_protocol::read::DerivationRevision("0000000000000000.1".to_owned()),
            Vec::new(),
            Vec::new(),
        )
        .expect("stored documentation revision");
        let failure = rift_index::DocumentationCollection::new(candidate.index().clone())
            .expect_err("incompatible documentation revision");
        let error = failure;

        assert_eq!(
            error.slug(),
            rift_error::errors::analysis::documentation_revision_invalid::SLUG
        );
        assert!(
            error
                .context()
                .any(|(key, value)| { key == "field" && value == "documentation_revision" })
        );
        assert!(std::error::Error::source(&error).is_none());
    }

    #[test]
    fn storage_fault_renders_path_operation_and_io_in_order() {
        let io = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "sealed");
        let error = errors::server::read_storage()
            .path("src/lib.rs")
            .operation("stage")
            .io(&io)
            .error();
        assert_eq!(error.slug(), errors::server::read_storage::SLUG);
        let context = error.context().collect::<Vec<_>>();
        assert!(context.contains(&("path", "src/lib.rs".to_owned())));
        assert!(context.contains(&("operation", "stage".to_owned())));
        assert!(context.contains(&("io", "sealed".to_owned())));
    }

    #[test]
    fn task_fault_is_internal_and_names_the_blocking_operation() {
        let error = errors::server::read_task()
            .operation("initial index build")
            .detail("worker panicked")
            .error();
        assert_eq!(error.slug(), errors::server::read_task::SLUG);
        let context = error.context().collect::<Vec<_>>();
        assert!(context.contains(&("operation", "initial index build".to_owned())));
        assert!(context.contains(&("detail", "worker panicked".to_owned())));
    }

    /// A module holding a function, then a second function, each documented.
    const NESTED_SOURCE: &str = "/// Lamp.\npub mod lamp {\n    /// Light.\n    pub fn light() -> u8 {\n        1\n    }\n}\n\npub fn dim() {}\n";

    fn service_over(source: &str) -> TestResult<(TempDir, ReadService)> {
        let directory = tempfile::tempdir()?;
        captured_rust_package(directory.path())?;
        fs::create_dir(directory.path().join("src"))?;
        fs::write(directory.path().join("src/lib.rs"), source)?;
        let service = ReadService::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;
        Ok((directory, service))
    }

    /// An edit that moves a contribution's bytes preserves its syntax preorder below its item.
    #[test]
    fn an_edit_in_one_declaration_leaves_another_declarations_indexes() -> TestResult {
        let (_before_directory, before) = service_over(NESTED_SOURCE)?;
        let edited = NESTED_SOURCE.replace("        1\n", "        let one = 1;\n        one\n");
        let (_after_directory, after) = service_over(&edited)?;
        let read = |service: &ReadService, source: &str| -> TestResult<_> {
            let start = u64::try_from(source.find("pub fn dim").ok_or("dim")?)?;
            let range = TextRange {
                start,
                end: u64::try_from(source.len())?,
            };
            let read = service
                .publication_sources(
                    &rift_core::ProjectPath::new("src/lib.rs")?,
                    std::iter::once(range),
                )?
                .remove(0);
            let elements = read.syntax.ok_or("syntax")?;
            let root = elements.first().ok_or("dim item")?.clone();
            let contribution = root.contribution.clone().ok_or("dim contribution")?;
            assert_eq!(contribution.range(), Some(&root.range));
            let item = usize::try_from(root.range.start)?..usize::try_from(root.range.end)?;
            assert_eq!(&source[item], "pub fn dim() {}");
            assert!(
                elements
                    .iter()
                    .all(|element| element.contribution.as_ref() == Some(&contribution))
            );
            let preorder = elements
                .iter()
                .map(|element| {
                    (
                        element.kind.0.clone(),
                        element.index - root.index,
                        element.parent.map(|parent| parent - root.index),
                    )
                })
                .collect::<Vec<_>>();
            Ok((contribution, root.index, preorder))
        };
        let (dim_before, index_before, preorder_before) = read(&before, NESTED_SOURCE)?;
        let (dim_after, index_after, preorder_after) = read(&after, &edited)?;
        assert_ne!(before.served_revision()?, after.served_revision()?);
        assert_eq!(
            preorder_before, preorder_after,
            "the edit inside `light` preserves `dim`'s syntax preorder"
        );
        assert_ne!(
            dim_before, dim_after,
            "the edit moved the contribution's bytes"
        );
        assert_ne!(
            index_before, index_after,
            "the edit moved `dim` in the file"
        );
        Ok(())
    }

    /// A declaration's item syntax element spans the declaration without the attached documentation
    /// and attributes the declaration's own range covers.
    #[test]
    fn a_documented_declaration_names_its_item_syntax_element() -> TestResult {
        let (directory, service) = documented_fixture()?;
        let value = json!({"hits": declared(&service, "Beacon")?});
        let hit = &value["hits"][0];
        let item = item_syntax_element(&service, hit)?;
        let contribution = item
            .contribution
            .as_ref()
            .ok_or("the item belongs to a contribution")?;
        assert_eq!(contribution.without_range(), item.unit);
        assert_eq!(contribution.range(), Some(&item.range));
        assert_eq!(item.source, "pub struct Beacon;");
        assert_eq!(
            declared_text(directory.path(), hit)?,
            DOCUMENTED_SOURCE.trim_end()
        );
        Ok(())
    }

    /// One workspace holding every shipped source language.
    fn multi_language_fixture() -> TestResult<(TempDir, ReadService)> {
        let directory = tempfile::tempdir()?;
        captured_typescript_package(directory.path())?;
        captured_rust_package(directory.path())?;
        fs::create_dir(directory.path().join("src"))?;
        fs::write(directory.path().join("src/lib.rs"), "pub fn beacon() {}\n")?;
        fs::write(
            directory.path().join("src/routes.ts"),
            "export interface Route {\n  path: string;\n}\n",
        )?;
        fs::write(
            directory.path().join("src/App.tsx"),
            "export function App() {\n  return <main>beacon</main>;\n}\n",
        )?;
        fs::write(
            directory.path().join("src/banner.js"),
            "export function banner() { return 1; }\n",
        )?;
        let guide_md = "# Beacon Guide\n\nHow the beacon works.\n";
        fs::write(directory.path().join("src/guide.md"), guide_md)?;
        let settings_json = "{\"beacon settings\": {\"port\": 8080}}\n";
        fs::write(directory.path().join("settings.json"), settings_json)?;
        let pipeline_yaml = "beacon pipeline:\n  retries: 3\n";
        fs::write(directory.path().join("pipeline.yaml"), pipeline_yaml)?;
        let service = ReadService::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;
        Ok((directory, service))
    }

    #[test]
    fn symbol_lookup_finds_a_typescript_interface_beside_other_languages() -> TestResult {
        let (directory, service) = multi_language_fixture()?;
        let value = json!({"hits": declared(&service, "Route")?});
        let symbol = &value["hits"][0]["symbol"];
        assert_eq!(symbol["language"], json!("typescript"));
        assert_eq!(symbol["kind"], json!("interface"));
        assert_eq!(symbol["kinds"], json!(["type", "public"]));
        assert_eq!(
            symbol["fqdn"],
            json!(local_identity("typescript", &["beacon", "Route"]))
        );
        assert_eq!(
            declared_text(directory.path(), &value["hits"][0])?,
            "export interface Route {\n  path: string;\n}",
            "the range starts at the `export` statement carrying the declaration"
        );
        Ok(())
    }

    /// A markdown heading answers a name lookup like any declaration: the
    /// provider's kind word, empty kinds, physical path, and a range over
    /// the whole section.
    #[test]
    fn symbol_lookup_finds_a_markdown_heading_beside_other_languages() -> TestResult {
        let (directory, service) = multi_language_fixture()?;
        let value = json!({"hits": declared(&service, "Beacon Guide")?});
        let symbol = &value["hits"][0]["symbol"];
        assert_eq!(symbol["language"], json!("markdown"));
        assert_eq!(symbol["kind"], json!("heading"));
        assert!(
            symbol.get("kinds").is_none(),
            "no kinds must omit the member"
        );
        assert_eq!(
            symbol["fqdn"],
            json!(local_identity(
                "markdown",
                &["src/guide.md", "Beacon Guide"]
            ))
        );
        assert_eq!(value["hits"][0]["path"], json!("src/guide.md"));
        assert_eq!(
            declared_text(directory.path(), &value["hits"][0])?,
            "# Beacon Guide\n\nHow the beacon works.\n"
        );
        Ok(())
    }

    /// A JSON member answers a name lookup like any declaration: the
    /// provider's kind word, empty kinds, physical path, and a range over
    /// the whole pair.
    #[test]
    fn symbol_lookup_finds_a_json_member_beside_other_languages() -> TestResult {
        let (directory, service) = multi_language_fixture()?;
        let value = json!({"hits": declared(&service, "beacon settings")?});
        let symbol = &value["hits"][0]["symbol"];
        assert_eq!(symbol["language"], json!("json"));
        assert_eq!(symbol["kind"], json!("member"));
        assert!(
            symbol.get("kinds").is_none(),
            "no kinds must omit the member"
        );
        assert_eq!(
            symbol["fqdn"],
            json!(local_identity(
                "json",
                &["settings.json", "beacon settings"]
            ))
        );
        assert_eq!(value["hits"][0]["path"], json!("settings.json"));
        assert_eq!(
            declared_text(directory.path(), &value["hits"][0])?,
            "\"beacon settings\": {\"port\": 8080}"
        );

        let value = json!({"hits": declared(&service, "port")?});
        assert_eq!(
            value["hits"][0]["symbol"]["fqdn"],
            json!(local_identity(
                "json",
                &["settings.json", "beacon settings > port"]
            ))
        );
        assert_eq!(value["hits"][0]["symbol"]["name"], json!("port"));
        let file = service
            .index()
            .files()
            .find(|file| file.path().as_str() == "settings.json")
            .ok_or("captured structural file required")?;
        let declaration = file
            .syntax()
            .symbols()
            .iter()
            .find(|declaration| {
                Some(declaration.range.start) == value["hits"][0]["range"]["start"].as_u64()
                    && Some(declaration.range.end) == value["hits"][0]["range"]["end"].as_u64()
            })
            .ok_or("captured structural declaration required")?;
        assert_eq!(declaration.qualified_name, "beacon settings > port");
        assert_eq!(value["hits"][0]["path"], json!("settings.json"));
        assert!(value["hits"][0]["range"]["end"].as_u64().is_some());
        Ok(())
    }

    /// A YAML mapping entry answers a name lookup like any declaration: the
    /// composed wire kind, empty kinds, physical path, and a range over the
    /// whole pair.
    #[test]
    fn symbol_lookup_finds_a_yaml_entry_beside_other_languages() -> TestResult {
        let (directory, service) = multi_language_fixture()?;
        let value = json!({"hits": declared(&service, "beacon pipeline")?});
        let symbol = &value["hits"][0]["symbol"];
        assert_eq!(symbol["language"], json!("yaml"));
        assert_eq!(symbol["kind"], json!("mapping_entry"));
        assert!(
            symbol.get("kinds").is_none(),
            "no kinds must omit the member"
        );
        assert_eq!(
            symbol["fqdn"],
            json!(local_identity(
                "yaml",
                &["pipeline.yaml", "beacon pipeline"]
            ))
        );
        assert_eq!(value["hits"][0]["path"], json!("pipeline.yaml"));
        assert_eq!(
            declared_text(directory.path(), &value["hits"][0])?,
            "beacon pipeline:\n  retries: 3\n",
            "the range covers whole lines, so the pair's last line ends it"
        );
        Ok(())
    }

    /// One committed source file, then uncommitted working-tree drift on top
    /// of it, so a revision read and a working-tree read answer differently.
    fn committed_fixture() -> TestResult<TempDir> {
        let directory = tempfile::tempdir()?;
        captured_rust_package(directory.path())?;
        rift_history::fixture::init(directory.path());
        fs::create_dir(directory.path().join("src"))?;
        fs::write(directory.path().join("src/lib.rs"), "pub fn beacon() {}\n")?;
        rift_history::fixture::commit_all(directory.path(), "introduce beacon");
        fs::write(
            directory.path().join("src/lib.rs"),
            "pub fn beacon() -> u8 {\n    7\n}\n",
        )?;
        Ok(directory)
    }

    fn revision_service(
        root: &std::path::Path,
        rev: &str,
    ) -> Result<ReadService, super::RiftError> {
        ReadService::at_revision(
            root,
            &RevisionId(rev.to_owned()),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            HistoryConfiguration::default(),
        )
    }

    #[test]
    fn a_revision_snapshot_names_the_capture_it_refuses() -> TestResult {
        let directory = committed_fixture()?;
        let service = revision_service(directory.path(), "main")?;

        let refusal = service
            .visible_workspace_keys()
            .expect_err("a revision snapshot has no filesystem tree to capture");

        assert_eq!(refusal.slug(), rift_error::errors::server::read_task::SLUG);
        assert!(refusal.context().any(|(key, value)| {
            key == "operation" && value == "capture visible workspace identities"
        }));
        Ok(())
    }

    /// A revision snapshot has no filesystem tree to read changed paths from, so an
    /// incremental rebuild refuses before it reads one, naming the operation.
    #[test]
    fn a_revision_snapshot_refuses_an_incremental_rebuild() -> TestResult {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::a_revision_snapshot_refuses_an_incremental_rebuild"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let directory = committed_fixture()?;
        let service = revision_service(directory.path(), "main")?;
        let path = rift_core::ProjectPath::new("src/lib.rs")?;
        let edited = fixture_file_key_1.clone();
        let before = rift_index::WorkspaceFileKeys::new([]);
        let after = rift_index::WorkspaceFileKeys::new([(path, edited)]);

        let error = service
            .rebuilt(&rift_index::PathChanges::between(&before, &after))
            .expect_err("a revision snapshot has no filesystem tree to rebuild from");

        let context = error.context().collect::<Vec<_>>();
        assert_eq!(error.slug(), errors::server::read_task::SLUG);
        assert!(
            context
                .iter()
                .any(|(key, value)| { *key == "operation" && value == "incremental rebuild" })
        );
        assert!(context.iter().any(|(key, value)| {
            *key == "detail" && value == "a revision snapshot has no filesystem tree"
        }));
        Ok(())
    }

    #[test]
    fn revision_read_serves_the_committed_declaration() -> TestResult {
        let directory = committed_fixture()?;
        let service = revision_service(directory.path(), "main")?;
        let value = json!({"hits": declared(&service, "beacon")?});
        assert_eq!(
            item_syntax_element(&service, &value["hits"][0])?.source,
            "pub fn beacon() {}",
            "the committed body answers, not the drifted working tree"
        );
        assert!(
            value.get("warnings").is_none(),
            "a live lookup result must omit warnings when there is nothing to warn about"
        );
        Ok(())
    }

    /// An ancestry suffix resolves through git's own revision syntax, and the snapshot
    /// names the commit it resolved to rather than the spelling it was asked with.
    #[test]
    fn revision_read_resolves_an_ancestry_suffix_to_its_commit() -> TestResult {
        let directory = committed_fixture()?;
        rift_history::fixture::commit_all(directory.path(), "return seven");
        let eight = "pub fn beacon() -> u8 {\n    8\n}\n";
        fs::write(directory.path().join("src/lib.rs"), eight)?;
        rift_history::fixture::commit_all(directory.path(), "return eight");
        let first = rift_history::Repository::open(directory.path())?
            .resolve("main~2")?
            .commit_id();
        for spelling in ["HEAD~2", "HEAD^^", "main^1~1"] {
            let service = revision_service(directory.path(), spelling)?;
            assert_eq!(
                service.revision(),
                Some(&RevisionId(first.clone())),
                "{spelling}"
            );
            let value = json!({"hits": declared(&service, "beacon")?});
            assert_eq!(
                item_syntax_element(&service, &value["hits"][0])?.source,
                "pub fn beacon() {}",
                "{spelling}"
            );
        }
        Ok(())
    }

    #[test]
    fn revision_read_includes_declarations_across_depth_bands() -> TestResult {
        let directory = committed_fixture()?;
        let deep = format!(
            "pub fn deep() -> i32 {{ {open}1{close} }}\n",
            open = "(".repeat(600),
            close = ")".repeat(600),
        );
        fs::write(directory.path().join("src/deep.rs"), deep)?;
        rift_history::fixture::commit_all(
            directory.path(),
            "commit a source past the syntax depth bound",
        );
        let service = revision_service(directory.path(), "HEAD")?;
        assert_eq!(
            declared(&service, "beacon")?.as_array().map(Vec::len),
            Some(1),
            "the committed declaration beside the deep file answers"
        );
        let deep_path = rift_core::ProjectPath::new("src/deep.rs")?;
        assert!(service.file_warning(&deep_path).is_none());
        assert_eq!(
            declared(&service, "deep")?.as_array().map(Vec::len),
            Some(1)
        );
        Ok(())
    }

    #[test]
    fn the_tree_revision_of_a_commit_differs_from_the_drifted_working_tree() -> TestResult {
        let directory = committed_fixture()?;
        let at_head = revision_service(directory.path(), "main")?;
        let working = ReadService::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;
        assert_ne!(
            at_head.tree_revision(),
            working.tree_revision(),
            "drifted bytes must produce a different tree revision"
        );
        assert_eq!(
            working.revision(),
            None,
            "a working-tree read serves no resolved commit"
        );
        Ok(())
    }

    /// Each service answers at the point it captured: a git snapshot at the commit its
    /// reference resolved to, a working-tree service at its tree revision, and a request
    /// naming any other point refuses with both revisions named.
    #[test]
    fn a_service_accepts_its_own_revision_and_refuses_every_other() -> TestResult {
        use rift_protocol::revision::{Revision, RevisionPoint};
        let directory = committed_fixture()?;
        let at_head = revision_service(directory.path(), "main")?;
        let working = ReadService::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;
        let commit = at_head.served_revision()?;
        let RevisionPoint::Commit(id) = commit.point() else {
            return Err(format!("a git snapshot answers at a commit: {commit}").into());
        };
        assert_eq!(
            Some(id),
            at_head.revision().map(|revision| revision.0.as_str())
        );
        let tree = working.served_revision()?;
        assert!(matches!(tree.point(), RevisionPoint::Tree(_)), "{tree}");
        let reference = Revision::parse("main")?;
        at_head.accept_revision(Some(&reference))?;
        at_head.accept_revision(Some(&commit))?;
        working.accept_revision(Some(&tree))?;
        working.accept_revision(None)?;
        let release = Revision::parse("pkg:cargo/demo@1.0.0")?;
        let moved = Revision::tree("0000000000000000.1")?;
        for (service, requested) in [
            (&working, &reference),
            (&working, &commit),
            (&working, &moved),
            (&working, &release),
            (&at_head, &tree),
        ] {
            let refused = service
                .accept_revision(Some(requested))
                .expect_err("a service serves its own revision alone");
            assert_eq!(refused.slug(), errors::server::read_revision_unserved::SLUG);
            let served = service.served_revision()?.to_string();
            let named = |key: &str, expected: &str| {
                refused
                    .context()
                    .any(|(field, value)| field == key && value == expected)
            };
            assert!(
                named("revision", &requested.to_string()) && named("served", &served),
                "the refusal names both revisions: {refused}"
            );
        }
        Ok(())
    }

    #[test]
    fn reftable_worktrees_answer_live_symbols_without_history() -> TestResult {
        let directory = tempfile::tempdir()?;
        let main = directory.path().join("main");
        fs::create_dir(&main)?;
        let root = main.as_path();
        let linked = directory.path().join("linked");
        if !rift_history::fixture::init_reftable(root) {
            return Ok(());
        }
        captured_rust_package(root)?;
        fs::create_dir(root.join("src"))?;
        fs::write(root.join("src/lib.rs"), "pub fn beacon() {}\n")?;
        rift_history::fixture::commit_all(root, "source");
        rift_history::fixture::git(
            root,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "topic",
                linked.to_str().ok_or("linked path")?,
            ],
        );
        for root in [root.to_path_buf(), linked] {
            let service = ReadService::build(
                &root,
                WorkspaceIndexLimits::default(),
                &SourceVisibility::default(),
                &TextFileInclusion::default(),
                HistoryConfiguration::default(),
            )?;
            assert_eq!(
                declared(&service, "beacon")?
                    .as_array()
                    .ok_or("symbol rows")?
                    .len(),
                1
            );
            let error = revision_service(&root, "HEAD").expect_err("reftable commits");
            assert_eq!(error.slug(), errors::history::reference_format::SLUG);
        }
        Ok(())
    }

    #[test]
    fn sha256_reads_live_symbols_and_refuses_commits() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        captured_rust_package(root)?;
        fs::create_dir(root.join("src"))?;
        fs::write(root.join("src/lib.rs"), "pub fn beacon() {}\n")?;
        rift_history::fixture::git(root, &["init", "-q", "--object-format=sha256"]);
        rift_history::fixture::commit_all(root, "source");
        let service = ReadService::build(
            root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;
        assert_eq!(
            declared(&service, "beacon")?
                .as_array()
                .ok_or("symbol rows")?
                .len(),
            1
        );
        let error = revision_service(root, "HEAD").expect_err("SHA-256 commits");
        assert_eq!(error.slug(), errors::history::object_format::SLUG);
        Ok(())
    }

    #[test]
    fn revision_read_refuses_an_unversioned_workspace_with_the_actionable_message() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let error = revision_service(directory.path(), "main")
            .expect_err("a workspace without a repository must refuse");
        assert_eq!(error.slug(), errors::history::unversioned::SLUG);
        let context = error.context().collect::<Vec<_>>();
        let canonical = fs::canonicalize(directory.path())?;
        assert!(context.contains(&("workspace", canonical.display().to_string())));
        assert!(
            context
                .iter()
                .any(|(key, value)| { *key == "requires" && value.contains("run `git init`") })
        );
        assert_eq!(
            error.to_string(),
            format!(
                "workspace has no git repository: {}: \
                 requires a git repository - run `git init`, or omit `revision` to \
                 read the current tree; run `git init`, or omit `revision` to read current tree",
                canonical.display()
            )
        );
        Ok(())
    }

    /// An engine answer the served bytes cannot carry is a condition of the
    /// tree, not a failure of the server: it classifies as content the caller
    /// cannot have, and no resend of the same request clears it.
    #[test]
    fn an_unmappable_engine_answer_classifies_as_content_the_request_cannot_have() {
        let error = errors::server::read_engine_answer()
            .operation("engine references")
            .detail("character out of range")
            .error();
        assert_eq!(error.slug(), errors::server::read_engine_answer::SLUG);
        assert_eq!(
            error.to_string(),
            "the addressed content exists but its bytes cannot be served: \
             operation engine references, detail character out of range; read \
             the request again once the engine has read the served revision"
        );
        assert!(
            Error::source(&error).is_none(),
            "the fault carries the engine's account, not the engine's failure"
        );
    }

    #[test]
    fn revision_read_refuses_an_unknown_revision_as_not_found() -> TestResult {
        let directory = committed_fixture()?;
        let error = revision_service(directory.path(), "feature/absent")
            .expect_err("an unknown revision must refuse");
        assert_eq!(error.slug(), errors::history::revision_unknown::SLUG);
        let context = error.context().collect::<Vec<_>>();
        assert!(context.contains(&("rev", "feature/absent".to_owned())));
        assert!(context.iter().any(|(key, value)| {
            *key == "requires" && value.contains("branch, tag, or commit id")
        }));
        Ok(())
    }

    #[test]
    fn revision_read_refuses_a_forbidden_spelling_as_invalid() -> TestResult {
        let directory = committed_fixture()?;
        let error = revision_service(directory.path(), "HEAD@{1}")
            .expect_err("a spelling outside the advertised charset must refuse");
        assert_eq!(
            error.to_string(),
            "the request does not match the documented form: field revision, \
             violation charset_forbidden; correct the reported field and \
             resend the request"
        );
        Ok(())
    }

    #[test]
    fn page_of_an_empty_set_reports_zero_pages() {
        let (window, pagination) = super::page(Vec::<u8>::new(), 1, 5);
        assert_eq!(window, Vec::<u8>::new());
        assert_eq!(pagination.page, 1);
        assert_eq!(pagination.pages, 0);
    }

    #[test]
    fn page_one_serves_the_first_window_by_default() {
        let (window, pagination) = super::page(vec![1, 2, 3, 4, 5], 1, 2);
        assert_eq!(window, vec![1, 2]);
        assert_eq!(pagination.page, 1);
        assert_eq!(pagination.pages, 3);
    }

    #[test]
    fn page_count_is_exact_for_a_set_that_divides_evenly() {
        let (window, pagination) = super::page(vec![1, 2, 3, 4, 5, 6], 2, 3);
        assert_eq!(window, vec![4, 5, 6]);
        assert_eq!(pagination.pages, 2);
    }

    #[test]
    fn page_count_rounds_up_and_the_last_page_carries_the_remainder() {
        let (window, pagination) = super::page(vec![1, 2, 3, 4, 5, 6, 7], 3, 3);
        assert_eq!(window, vec![7]);
        assert_eq!(pagination.pages, 3);
    }

    #[test]
    fn page_past_the_end_is_empty_and_keeps_the_true_page_count() {
        let (window, pagination) = super::page(vec![1, 2, 3], 9, 2);
        assert_eq!(window, Vec::<i32>::new());
        assert_eq!(pagination.page, 9);
        assert_eq!(pagination.pages, 2);
    }

    /// The window offset is `page * limit` at checked boundaries: an index whose
    /// offset cannot be represented is past every collectable page, never a panic.
    #[test]
    fn page_beyond_arithmetic_range_is_an_empty_page() {
        let (window, pagination) = super::page(vec![1, 2, 3], u64::MAX, usize::MAX);
        assert_eq!(window, Vec::<i32>::new());
        assert_eq!(pagination.page, u64::MAX);
        assert_eq!(pagination.pages, 1);
    }

    /// `limit` at the advertised maximum is accepted; one over is refused naming the field
    /// and the maximum.
    #[test]
    fn accepted_limit_admits_the_maximum_and_refuses_one_over() {
        assert_eq!(
            accepted_limit(PAGE_LIMIT_MAX).ok(),
            usize::try_from(PAGE_LIMIT_MAX).ok()
        );
        let error =
            accepted_limit(PAGE_LIMIT_MAX + 1).expect_err("one over the maximum must refuse");
        assert_eq!(error.slug(), rift_error::errors::server::read_invalid::SLUG);
        assert_eq!(
            error.to_string(),
            "the request does not match the documented form: field max_results, violation expected 1..=10000, received 10001; correct the reported field and resend the request"
        );
    }

    /// The wire kind is the provider's own kind word alone: `language` rides beside
    /// `kind` in every payload, so the wire kind carries no language prefix.
    #[test]
    fn wire_kind_carries_the_provider_kind_word_unprefixed() {
        assert_eq!(super::wire_kind("function_item").0, "function_item");
        assert_eq!(super::wire_kind("class").0, "class");
    }

    #[test]
    fn language_provider_routes_syntax_element_kinds_through_the_registry() {
        let rust = Language {
            name: "rust".to_owned(),
            dialect: None,
        };
        assert_eq!(
            super::language_provider(&rust).syntax_element_kinds("function_item"),
            [SyntaxKind::Declaration, SyntaxKind::Definition]
        );
    }

    #[test]
    #[should_panic(expected = "must have a registered syntax provider: language=stub:mock")]
    fn language_provider_panics_naming_an_unregistered_language() {
        let stub = Language {
            name: "stub".to_owned(),
            dialect: Some("mock".to_owned()),
        };
        let _ = super::language_provider(&stub);
    }

    /// One contribution for the disagreement fixtures, anchored when `identity` is given.
    fn disagreement_contribution(
        provider_id: &str,
        symbol: &str,
        name: &str,
        identity: Option<&str>,
        equivalent_to: Option<(&str, &str)>,
    ) -> rift_core::Contribution {
        let facts = rift_core::PortableSymbolFacts::new(
            rift_core::Language {
                name: "rust".to_owned(),
                dialect: None,
            },
            name,
            format!("crate::{name}"),
            rift_core::ExactKind("function".to_owned()),
        );
        let mut builder = rift_core::Contribution::builder(
            rift_core::ContributionKey::new(
                rift_core::ProviderId::new(provider_id).expect("provider"),
                rift_core::ProviderRevision::new(1).expect("revision"),
                rift_core::ProviderSymbolId::new(symbol).expect("provider symbol"),
            ),
            rift_core::SourceApplicability::Independent,
            facts,
            rift_core::ContributionOrigin::new(
                Some(rift_core::SourceLocation::Project { package: None }),
                rift_core::SourceKind::Authored,
            )
            .expect("origin"),
        );
        if let Some(identity) = identity {
            builder = builder
                .source(rift_core::DeclarationBinding::new(
                    rift_core::SourceUnitId::parse("rift://source?namespace=local&path=src/lib.rs")
                        .expect("source unit"),
                    rift_core::SourceRange::new(0, 8).expect("range"),
                ))
                .identity_anchor(
                    rift_protocol::identity::SymbolAddress::parse(identity).expect("identity"),
                );
        }
        if let Some((provider_id, symbol)) = equivalent_to {
            builder = builder.equivalence(vec![rift_core::EquivalenceEvidence::Explicit(
                rift_core::ContributionReference::new(
                    rift_core::ProviderId::new(provider_id).expect("provider"),
                    rift_core::ProviderSymbolId::new(symbol).expect("provider symbol"),
                ),
            )]);
        }
        builder.build().expect("contribution")
    }

    /// Normalizes one two-provider graph whose contributions disagree on the name.
    fn disagreeing_assembly(identity: Option<&str>) -> rift_provider::AssembledSymbol {
        let syntax = rift_provider::ProviderPublication::new(
            rift_core::ProviderId::new("syntax").expect("provider"),
            rift_core::ProviderRevision::new(1).expect("revision"),
            vec![disagreement_contribution(
                "syntax",
                "syntax-beacon",
                "Beacon",
                identity,
                None,
            )],
        )
        .expect("syntax publication");
        let binding = rift_provider::ProviderPublication::new(
            rift_core::ProviderId::new("binding").expect("provider"),
            rift_core::ProviderRevision::new(1).expect("revision"),
            vec![disagreement_contribution(
                "binding",
                "binding-beacon",
                "beacon",
                None,
                Some(("syntax", "syntax-beacon")),
            )],
        )
        .expect("binding publication");
        let set = rift_provider::PublicationSet::empty()
            .replaced(syntax)
            .replaced(binding);
        let graph = rift_provider::Normalizer::normalize(
            rift_core::IndexRevision::new(1).expect("index"),
            rift_core::SourceRevision::new(1).expect("source"),
            rift_core::TreeRevision::new(1).expect("tree"),
            &std::sync::Arc::new(set),
            None,
        )
        .expect("graph");
        let record = graph
            .records()
            .iter()
            .find(|record| record.contributions().len() == 2)
            .expect("merged record")
            .clone();
        rift_provider::SymbolAssembler::assemble(
            &graph,
            &record,
            &[rift_core::ProviderId::new("syntax").expect("provider")],
        )
        .expect("assembled symbol")
    }

    #[test]
    fn held_text_names_the_fixed_offset_limit() {
        let path = rift_core::ProjectPath::new("source.rs").expect("path");
        let warning = super::WorkspaceIndexWarning::ParserOffsets(path.clone());
        let warnings = super::published_source_warnings(&[warning]);
        let [super::ReadWarning::LargeFileUnparsed { files, detail }] = warnings.as_slice() else {
            panic!("expected unparsed text warning");
        };
        assert_eq!(files.as_slice(), &[super::file_id(&path)]);
        for part in ["4 GiB", "32-bit"] {
            assert!(detail.contains(part), "{detail}");
        }
    }

    #[test]
    fn a_retained_disagreement_becomes_one_symbol_disagreement_warning() {
        let identity = local_identity("rust", &["crate", "Beacon"]);
        let assembled = disagreeing_assembly(Some(&identity));
        assert!(
            !assembled.disagreements().is_empty(),
            "the two-provider fixture must disagree on the name"
        );
        let warning = super::symbol_disagreement_warning(&assembled)
            .expect("an established disagreeing symbol warns");
        let ReadWarning::SymbolDisagreement {
            symbol,
            providers,
            detail,
        } = warning
        else {
            panic!("the warning must carry the symbol_disagreement code");
        };
        assert_eq!(symbol.as_str().to_owned(), identity);
        assert_eq!(
            providers,
            ["binding"],
            "the warning names the providers whose presentation lost the selection"
        );
        assert!(detail.contains("binding"), "{detail}");
    }

    #[test]
    fn a_disagreement_without_an_established_identity_stays_silent() {
        let assembled = disagreeing_assembly(None);
        assert!(!assembled.disagreements().is_empty());
        assert_eq!(super::symbol_disagreement_warning(&assembled), None);
    }

    const GIT_TIMEOUT: Duration = Duration::from_secs(10);
    const GIT_CAPTURE_BYTES: usize = 32 << 10;

    fn bounded_git(
        root: &Path,
        global_config: &Path,
        options: &[&str],
        arguments: &[&str],
    ) -> TestResult<String> {
        let mut command = crate::process::Command::new("git");
        command
            .current_dir(root)
            .env("GIT_CONFIG_GLOBAL", global_config)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_AUTHOR_NAME", "Rift Fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@rift.invalid")
            .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00 +0000")
            .env("GIT_COMMITTER_NAME", "Rift Fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@rift.invalid")
            .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00 +0000")
            .args([
                "-c",
                "core.autocrlf=false",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.untrackedCache=false",
            ]);
        for option in options {
            command.args(["-c", option]);
        }
        command.args(arguments);

        let run =
            crate::process::run_bounded(&mut command, GIT_TIMEOUT, GIT_CAPTURE_BYTES, &|| false)?;
        assert_eq!(
            run.ending,
            crate::process::RunEnding::Exited,
            "git {arguments:?} exceeded {GIT_TIMEOUT:?}"
        );
        assert!(
            !run.stdout.truncated && !run.stderr.truncated,
            "git {:?} output exceeded {GIT_CAPTURE_BYTES} bytes: stdout={:?}, stderr={:?}",
            arguments,
            run.stdout,
            run.stderr
        );
        let status = run.exit?;
        assert!(
            status.success(),
            "git {:?} failed with {status}: stdout={:?}, stderr={:?}",
            arguments,
            run.stdout.text,
            run.stderr.text
        );
        Ok(run.stdout.text)
    }

    fn set_modified(path: &Path, modified: SystemTime) -> TestResult {
        OpenOptions::new()
            .write(true)
            .open(path)?
            .set_modified(modified)?;
        assert_eq!(
            fs::metadata(path)?.modified()?,
            modified,
            "filesystem retains exact requested modification time for {}",
            path.display()
        );
        Ok(())
    }

    fn git_cached_modified(root: &Path, global_config: &Path) -> TestResult<SystemTime> {
        let debug = bounded_git(
            root,
            global_config,
            &[],
            &["ls-files", "--debug", "--", "source.rs"],
        )?;
        let value = debug
            .lines()
            .find_map(|line| line.trim().strip_prefix("mtime:"))
            .ok_or("git ls-files --debug omitted cached mtime")?
            .trim();
        let (seconds, nanoseconds) = value
            .split_once(':')
            .ok_or("git ls-files --debug returned malformed cached mtime")?;
        let modified = UNIX_EPOCH
            .checked_add(Duration::new(seconds.parse()?, nanoseconds.parse()?))
            .ok_or("cached mtime is outside SystemTime range")?;
        Ok(modified)
    }

    /// Every held text file's bytes, keyed by path: what two publications of one tree
    /// share, whatever revision each answers for.
    fn held_contents(index: &WorkspaceIndex) -> std::collections::BTreeMap<String, String> {
        index
            .text_files()
            .map(|file| (file.path().as_str().to_owned(), file.content().to_owned()))
            .collect()
    }

    /// Captures the tree against `published` reusing `last`, checks the capture against a
    /// fresh one, and publishes what it found: the publication then holds what a cold
    /// build of the tree holds.
    fn paired_capture(
        root: &Path,
        (last, published): (&LastCapture, &mut WorkspaceIndex),
        git_status: &str,
        case: &str,
    ) -> TestResult<(rift_index::TreeCapture, LastCapture)> {
        let capture = |last: &LastCapture, published: &WorkspaceIndex| {
            capture_changes_with_languages(
                root,
                WorkspaceIndexLimits::default(),
                &SourceVisibility::default(),
                (
                    &TextFileInclusion::default(),
                    &LanguageFileSelections::default(),
                ),
                published,
                last,
            )
        };
        let (captured, next) = capture(last, published)?;
        let (fresh, _) = capture(&LastCapture::default(), published)?;
        assert_eq!(
            captured, fresh,
            "incremental capture must match a fresh capture after {case}; \
             Git status={git_status:?}"
        );
        *published = published.rebuilt(captured.changes())?;
        let cold = WorkspaceIndex::build(
            root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )?;
        assert_eq!(
            held_contents(published),
            held_contents(&cold),
            "the publication must hold what a cold build holds after {case}; \
             Git status={git_status:?}"
        );
        Ok((captured, next))
    }

    fn stage_source(root: &Path, global_config: &Path) -> TestResult {
        bounded_git(root, global_config, &[], &["add", "-A"])?;
        Ok(())
    }

    fn commit_staged(root: &Path, global_config: &Path, allow_empty: bool) -> TestResult {
        let mut arguments = vec!["commit", "--quiet", "-m", "fixture"];
        if allow_empty {
            arguments.push("--allow-empty");
        }
        bounded_git(root, global_config, &[], &arguments)?;
        Ok(())
    }

    fn commit_source(root: &Path, global_config: &Path, allow_empty: bool) -> TestResult {
        stage_source(root, global_config)?;
        commit_staged(root, global_config, allow_empty)
    }

    fn check_ordinary_git_edit(
        root: &Path,
        global_config: &Path,
        source: &Path,
        previous: &mut WorkspaceIndex,
        last: &mut LastCapture,
    ) -> TestResult {
        let same_size = fs::metadata(source)?.len();
        fs::write(source, b"fn bravo() {}\n")?;
        assert_eq!(
            fs::metadata(source)?.len(),
            same_size,
            "ordinary edit retains file size"
        );
        let ordinary_status = bounded_git(
            root,
            global_config,
            &[],
            &["status", "--porcelain=v1", "--untracked-files=all"],
        )?;
        assert!(
            !ordinary_status.is_empty(),
            "ordinary edit must appear in Git status: {ordinary_status:?}"
        );
        let (captured, next) =
            paired_capture(root, (last, previous), &ordinary_status, "ordinary edit")?;
        assert!(!captured.is_current(), "ordinary edit moves the capture");
        *last = next;
        rift_tracing::info!(
            component = "index",
            git_status = ?ordinary_status,
            "paired Git status, ordinary edit"
        );
        commit_source(root, global_config, false)
    }

    fn check_racy_git_baseline(
        root: &Path,
        global_config: &Path,
        source: &Path,
        previous: &mut WorkspaceIndex,
        last: &mut LastCapture,
    ) -> TestResult<SystemTime> {
        let racy_time = UNIX_EPOCH + Duration::from_secs(1_750_000_000);
        set_modified(source, racy_time)?;
        commit_source(root, global_config, true)?;
        assert_eq!(git_cached_modified(root, global_config)?, racy_time);
        let index = root.join(".git/index");
        set_modified(&index, racy_time)?;
        assert_eq!(fs::metadata(&index)?.modified()?, racy_time);
        let racy_options = ["core.trustctime=false"];
        let racy_baseline = bounded_git(
            root,
            global_config,
            &racy_options,
            &["status", "--porcelain=v1", "--untracked-files=all"],
        )?;
        assert!(
            racy_baseline.is_empty(),
            "racy Git baseline={racy_baseline:?}"
        );
        assert_eq!(
            git_cached_modified(root, global_config)?,
            racy_time,
            "Git cached mtime remains exact before racy rewrite"
        );
        assert_eq!(
            fs::metadata(source)?.modified()?,
            fs::metadata(&index)?.modified()?,
            "source mtime equals index mtime before racy rewrite"
        );
        let (baseline_capture, next) = paired_capture(
            root,
            (last, previous),
            &racy_baseline,
            "racy control baseline",
        )?;
        assert!(
            !baseline_capture.is_current(),
            "the racy baseline captures the staged file under its current stat"
        );
        assert_eq!(
            previous.captured_file_identity(&rift_core::ProjectPath::new("source.rs")?),
            Some(rift_core::FileIdentity::Stat(rift_core::FileStat::of(
                &fs::metadata(source)?,
            )))
        );
        *last = next;
        Ok(racy_time)
    }

    fn check_racy_git_rewrite(
        root: &Path,
        global_config: &Path,
        source: &Path,
        racy_time: SystemTime,
        previous: &mut WorkspaceIndex,
        last: &mut LastCapture,
    ) -> TestResult {
        let index = root.join(".git/index");
        let racy_size = fs::metadata(source)?.len();
        fs::write(source, b"fn delta() {}\n")?;
        assert_eq!(
            fs::metadata(source)?.len(),
            racy_size,
            "racy rewrite retains file size"
        );
        set_modified(source, racy_time)?;
        assert_eq!(
            fs::metadata(source)?.modified()?,
            fs::metadata(&index)?.modified()?,
            "source mtime equals index mtime after racy rewrite"
        );
        assert_eq!(git_cached_modified(root, global_config)?, racy_time);
        let racy_options = ["core.trustctime=false"];
        let racy_status = bounded_git(
            root,
            global_config,
            &racy_options,
            &["status", "--porcelain=v1", "--untracked-files=all"],
        )?;
        assert!(
            !racy_status.is_empty(),
            "Git racy content check must report equal-stat rewrite: {racy_status:?}"
        );
        let (captured, next) =
            paired_capture(root, (last, previous), &racy_status, "racy rewrite")?;
        assert!(!captured.is_current(), "racy rewrite moves the capture");
        *last = next;
        rift_tracing::info!(
            component = "index",
            git_status = ?racy_status,
            "paired Git status, racy rewrite"
        );
        commit_source(root, global_config, false)
    }

    /// The publication read source.rs dirty, under its stat; committed, clean and tracked,
    /// it rekeys to its Git blob, and the capture names that path alone.
    fn assert_rekeys_source(capture: &rift_index::TreeCapture) {
        assert_eq!(
            capture
                .changes()
                .paths()
                .map(rift_core::ProjectPath::as_str)
                .collect::<Vec<_>>(),
            ["source.rs"]
        );
    }

    fn assert_saved_source_identity(
        root: &Path,
        global_config: &Path,
        source: &Path,
        previous: &WorkspaceIndex,
    ) -> TestResult {
        let identity = previous
            .captured_file_identity(&rift_core::ProjectPath::new("source.rs")?)
            .ok_or("captured source identity")?;
        match identity {
            rift_core::FileIdentity::Stat(stat) => {
                assert_eq!(stat, rift_core::FileStat::of(&fs::metadata(source)?));
            }
            rift_core::FileIdentity::Blob { id, .. } => {
                let blob = bounded_git(root, global_config, &[], &["rev-parse", "HEAD:source.rs"])?;
                assert_eq!(id.to_string(), blob.trim());
            }
        }
        Ok(())
    }

    fn check_old_mtime_baseline(
        root: &Path,
        global_config: &Path,
        source: &Path,
        old_time: SystemTime,
        previous: &mut WorkspaceIndex,
        last: &mut LastCapture,
    ) -> TestResult {
        set_modified(source, old_time)?;
        commit_source(root, global_config, true)?;
        let index = root.join(".git/index");
        let old_mtime_index_time = fs::metadata(&index)?.modified()?;
        assert!(old_time < old_mtime_index_time);
        assert_eq!(git_cached_modified(root, global_config)?, old_time);
        let old_baseline = bounded_git(
            root,
            global_config,
            &[],
            &["status", "--porcelain=v1", "--untracked-files=all"],
        )?;
        assert!(
            old_baseline.is_empty(),
            "old-mtime baseline={old_baseline:?}"
        );
        let (baseline_capture, next) =
            paired_capture(root, (last, previous), &old_baseline, "old-mtime baseline")?;
        assert!(
            !baseline_capture.is_current(),
            "the racy baseline captures the staged file under its current stat"
        );
        assert_saved_source_identity(root, global_config, source, previous)?;
        assert_rekeys_source(&baseline_capture);
        *last = next;
        Ok(())
    }

    fn check_restored_old_mtime_rewrite(
        root: &Path,
        global_config: &Path,
        source: &Path,
        old_time: SystemTime,
        previous: &mut WorkspaceIndex,
        last: &mut LastCapture,
    ) -> TestResult {
        let old_mtime_size = fs::metadata(source)?.len();
        fs::write(source, b"fn gamma() {}\n")?;
        assert_eq!(
            fs::metadata(source)?.len(),
            old_mtime_size,
            "old-mtime rewrite retains file size"
        );
        set_modified(source, old_time)?;
        let old_mtime_status = bounded_git(
            root,
            global_config,
            &[],
            &["status", "--porcelain=v1", "--untracked-files=all"],
        )?;
        assert_eq!(fs::metadata(source)?.modified()?, old_time);
        assert_eq!(git_cached_modified(root, global_config)?, old_time);
        let (captured, next) = paired_capture(
            root,
            (last, previous),
            &old_mtime_status,
            "restored old mtime",
        )?;
        assert!(
            !captured.is_current(),
            "restored old-mtime rewrite moves the capture"
        );
        *last = next;
        rift_tracing::info!(
            component = "index",
            git_status = ?old_mtime_status,
            "paired Git status, restored old mtime"
        );
        Ok(())
    }

    fn repair_old_mtime_git_status(
        root: &Path,
        global_config: &Path,
        source: &Path,
        old_time: SystemTime,
    ) -> TestResult {
        let refreshed_time = old_time + Duration::from_secs(1);
        set_modified(source, refreshed_time)?;
        assert_ne!(
            fs::metadata(source)?.modified()?,
            git_cached_modified(root, global_config)?,
            "commit repair must move source mtime past stale cached stat"
        );
        stage_source(root, global_config)?;
        let staged_status = bounded_git(
            root,
            global_config,
            &[],
            &["status", "--porcelain=v1", "--untracked-files=all"],
        )?;
        assert!(
            !staged_status.is_empty(),
            "Git stages changed bytes after mtime moves past cached stat: {staged_status:?}"
        );
        commit_staged(root, global_config, false)?;
        let repaired_status = bounded_git(
            root,
            global_config,
            &[],
            &["status", "--porcelain=v1", "--untracked-files=all"],
        )?;
        assert!(
            repaired_status.is_empty(),
            "Git status after old-mtime fixture repair={repaired_status:?}"
        );
        Ok(())
    }

    fn check_case_only_rename(
        root: &Path,
        global_config: &Path,
        source: &Path,
        previous: &mut WorkspaceIndex,
        last: &mut LastCapture,
    ) -> TestResult {
        let (baseline_capture, next) =
            paired_capture(root, (last, previous), "", "case-rename baseline")?;
        assert!(
            !baseline_capture.is_current(),
            "the racy baseline captures the staged file under its current stat"
        );
        assert_saved_source_identity(root, global_config, source, previous)?;
        *last = next;
        let temporary_name = root.join("temporary.rs");
        let case_name = root.join("Source.rs");
        fs::rename(source, &temporary_name)?;
        fs::rename(&temporary_name, &case_name)?;
        let case_status = bounded_git(
            root,
            global_config,
            &[],
            &["status", "--porcelain=v1", "--untracked-files=all"],
        )?;
        let (captured, _) =
            paired_capture(root, (last, previous), &case_status, "case-only rename")?;
        assert!(!captured.is_current(), "case-only rename moves the capture");
        rift_tracing::info!(
            component = "index",
            git_status = ?case_status,
            "paired Git status, case-only rename"
        );
        Ok(())
    }

    #[test]
    fn retained_capture_matches_git_and_cold_build_across_file_mutations() -> TestResult {
        let temporary = tempfile::tempdir()?;
        let root = temporary.path().join("workspace");
        fs::create_dir(&root)?;
        let global_config = temporary.path().join("empty.gitconfig");
        fs::write(&global_config, "")?;
        let source = root.join("source.rs");
        fs::write(&source, b"fn alpha() {}\n")?;
        bounded_git(&root, &global_config, &[], &["init", "-q", "-b", "main"])?;
        fs::write(root.join(".git/info/exclude"), ".rift/\n")?;
        commit_source(&root, &global_config, false)?;
        let baseline_status = bounded_git(
            &root,
            &global_config,
            &[],
            &["status", "--porcelain=v1", "--untracked-files=all"],
        )?;
        assert!(
            baseline_status.is_empty(),
            "initial Git status={baseline_status:?}"
        );
        let mut previous = WorkspaceIndex::build(
            &root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )?;
        let (initial, mut last) = paired_capture(
            &root,
            (&LastCapture::default(), &mut previous),
            &baseline_status,
            "initial capture",
        )?;
        assert!(initial.is_current(), "{initial:?}");

        check_ordinary_git_edit(&root, &global_config, &source, &mut previous, &mut last)?;
        let racy_time =
            check_racy_git_baseline(&root, &global_config, &source, &mut previous, &mut last)?;
        check_racy_git_rewrite(
            &root,
            &global_config,
            &source,
            racy_time,
            &mut previous,
            &mut last,
        )?;
        let old_time = UNIX_EPOCH + Duration::from_hours(438_288);
        check_old_mtime_baseline(
            &root,
            &global_config,
            &source,
            old_time,
            &mut previous,
            &mut last,
        )?;
        check_restored_old_mtime_rewrite(
            &root,
            &global_config,
            &source,
            old_time,
            &mut previous,
            &mut last,
        )?;
        repair_old_mtime_git_status(&root, &global_config, &source, old_time)?;
        check_case_only_rename(&root, &global_config, &source, &mut previous, &mut last)
    }

    /// A missing server becomes a map entry with its install step before the commands that
    /// select it; an installed one carries the commands alone, and a decided status none.
    #[test]
    fn test_map_recommendation_keeps_install_before_command() {
        use crate::{LspRecommendation, LspRecommendationStatus};
        use rift_protocol::map::MapRecommendation;

        let install = "npm install --ignore-scripts --prefix docs --save-dev typescript-language-server typescript";
        let commands = vec![
            "rift config set profiles.docs.root docs".to_owned(),
            "rift config set profiles.docs.languages.typescript.lsp.package_manager npm".to_owned(),
        ];
        let recommendation = |status| LspRecommendation {
            language: "typescript".to_owned(),
            root: "docs".to_owned(),
            origin: "docs/page.ts".to_owned(),
            status,
            settings: Vec::new(),
        };
        let scope = SearchScope::ProfileLocal {
            name: "docs".to_owned(),
        };
        let typescript = Language::from_identity_segment("typescript").expect("language identity");
        assert_eq!(
            super::map_recommendation(recommendation(LspRecommendationStatus::Missing {
                program: "typescript-language-server".to_owned(),
                install: Some(install.to_owned()),
                commands: commands.clone(),
                scope: scope.clone(),
            })),
            Some(MapRecommendation {
                language: typescript.clone(),
                root: "docs".to_owned(),
                install: Some(install.to_owned()),
                commands: commands.clone(),
                settings: Vec::new(),
            })
        );
        assert_eq!(
            super::map_recommendation(recommendation(LspRecommendationStatus::Available {
                program: "node_modules/.bin/typescript-language-server".to_owned(),
                commands: commands.clone(),
                scope,
            })),
            Some(MapRecommendation {
                language: typescript,
                root: "docs".to_owned(),
                install: None,
                commands,
                settings: Vec::new(),
            })
        );
        assert_eq!(
            super::map_recommendation(recommendation(LspRecommendationStatus::Unavailable {
                program: "jdtls".to_owned(),
            })),
            None
        );
    }
}

#[cfg(test)]
mod text_only_tests {
    use super::ReadService;
    use rift_core::{LanguageFileSelections, SourceVisibility, TextFileInclusion};
    use rift_index::{ProviderClaims, WorkspaceIndexLimits};
    use rift_protocol::configuration::WorkspaceConfiguration;
    use rift_protocol::language::ShippedLanguage;
    use rift_protocol::mcp_flows::FlowsToolParams;
    use rift_protocol::symbol_read::SymbolCandidatesParams;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn build(root: &std::path::Path) -> TestResult<ReadService> {
        let configuration: WorkspaceConfiguration = serde_json::from_value(serde_json::json!({
            "languages": {"go": {"include": ["**/*.go"], "lsp": "gopls"}},
            "lsp": {"gopls": {"command": ["gopls"]}}
        }))?;
        Ok(ReadService::build_with_languages(
            root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
            &LanguageFileSelections::from(&configuration),
            configuration.providers.history,
            configuration.dependencies,
        )?)
    }

    fn request(address: &str) -> TestResult<SymbolCandidatesParams> {
        Ok(serde_json::from_value(
            serde_json::json!({"fqdn": address}),
        )?)
    }

    #[test]
    fn text_only_reads_name_the_language_and_working_tools() -> TestResult {
        let directory = tempfile::tempdir()?;
        std::fs::write(
            directory.path().join("main.go"),
            "package main\nfunc helper() {}\n",
        )?;
        let reads = build(directory.path())?;
        let request = request("rift://symbol/go/main.go#helper")?;
        let expected = "Rift reads go files as text only because no syntax provider is available for this language; use search for their text, or sources with the address of a file";
        let context = reads.local_context()?;
        let refusal = reads
            .require_syntax_of_any(&[request.clone(), request.clone()])
            .expect_err("Go is text only");
        assert_eq!(refusal.to_string(), expected);
        let source = "rift://source?namespace=local&path=main.go";
        for endpoint in [
            serde_json::json!(request.fqdn),
            serde_json::json!(source),
            serde_json::json!({"fqdn": request.fqdn, "source": source}),
        ] {
            for (from, to) in [
                (
                    endpoint.clone(),
                    serde_json::json!("rift://symbol/python/main#helper"),
                ),
                (
                    serde_json::json!("rift://symbol/python/main#helper"),
                    endpoint,
                ),
            ] {
                let flow: FlowsToolParams =
                    serde_json::from_value(serde_json::json!({"from": from, "to": to}))?;
                let error = reads
                    .flows_in_context(
                        &flow,
                        &context,
                        &ProviderClaims::default(),
                        |record| record,
                        None,
                    )
                    .expect_err("a text-only endpoint is reported before the walk");
                assert_eq!(error.to_string(), expected);
            }
        }
        Ok(())
    }

    #[test]
    fn go_file_counts_keep_python_answers_unchanged() -> TestResult {
        let directory = tempfile::tempdir()?;
        std::fs::write(
            directory.path().join("main.py"),
            "def helper():\n    return 1\n",
        )?;
        let before = build(directory.path())?;
        let request = request("rift://symbol/python/main#helper")?;
        let expected = before.symbol_candidates(&request, &before.local_context()?)?;
        assert_eq!(expected.pagination.total, 1);
        for name in ["main.go", "leaf.go"] {
            std::fs::write(
                directory.path().join(name),
                "package main\nfunc leaf() {}\n",
            )?;
        }
        let after = build(directory.path())?;
        assert_eq!(
            after.symbol_candidates(&request, &after.local_context()?)?,
            expected
        );
        let map = after.workspace_map();
        let language = rift_protocol::read::Language::from_identity_segment("go")?;
        let go = map
            .languages
            .iter()
            .find(|entry| entry.language == language)
            .ok_or("Go count")?;
        assert_eq!(go.files, 2);
        let python = map
            .languages
            .iter()
            .find(|entry| ShippedLanguage::of(&entry.language) == Some(ShippedLanguage::Python))
            .ok_or("Python count")?;
        assert_eq!(python.files, 1);
        Ok(())
    }
}
