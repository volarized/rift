use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, OnceLock};

use rift_core::ProjectPath as CoreProjectPath;
use rift_core::constants::DIGEST_WIRE_CHARS;
use rift_core::{LanguageFileSelections, SourceVisibility, TextFileInclusion, line};
use rift_dependency::{DependencyContext, StandardLibrary};
pub(crate) use rift_error::RiftError;
use rift_error::errors;
use rift_history::Repository;
use rift_index::repository_generation::RepositoryRead;
use rift_index::{
    EdgeStore, FileDigest, FileRecord, IndexedFile, PathChange, PathChanges, ReadableSymbol,
    SymbolMatch, WorkspaceContentCache, WorkspaceDigests, WorkspaceIndex, WorkspaceIndexLimits,
    WorkspaceIndexPreparation, WorkspaceIndexWarning, WorkspaceRevision, WorkspaceSourcePolicy,
};
use rift_protocol::configuration::HistoryConfiguration;
use rift_protocol::dependencies::{
    DependenciesConfiguration, DependencyResolution, REQUESTED_PACKAGES_MAX, RequestedPackage,
};
use rift_protocol::map::WorkspaceMap;
use rift_protocol::read::{
    Digest, ExactKind, Language, PAGE_LIMIT_MAX, Pagination, ProjectPath, ReadWarning, RevisionId,
    SOURCE_WARNINGS_MAX, SearchScope, SourceLocationKind, SourceUnitId, Symbol, SymbolFqdn,
    SymbolLookupHit, SymbolLookupParams, SymbolLookupResult, SymbolSyntaxPage, SymbolSyntaxParams,
    TextRange, TreeRevision,
};
use rift_protocol::revision::{Revision, RevisionPoint};
use rift_syntax::{ByteRange, SyntaxProvider, registry};

use crate::history::{StoredHistory, SymbolTimelines};

mod canonical;
mod contributions;
mod source_bytes;
mod symbol;
pub use canonical::{
    InventoryCoverage, LocalSymbolViewInput, LocalSymbolViews, RetainedViewLimits,
};
pub use symbol::SymbolPresence;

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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DependencyContextState {
    /// The context was read for the file set this snapshot serves.
    Known,
    /// The read of the context is still under way: the snapshot serves the context it
    /// holds until a later snapshot shares its index with the context that read answers.
    Pending,
}

/// The identity of the one dependency context read a pending snapshot awaits.
///
/// Snapshots that hold the same identity await the same read: no change between them
/// touched an input of the context or the set of languages it reads standard libraries
/// for, so the context that read answers holds for each of them.
#[derive(Debug, Clone)]
struct AwaitedContextRead(Arc<()>);

impl AwaitedContextRead {
    /// A read no other snapshot awaits.
    fn fresh() -> Self {
        Self(Arc::new(()))
    }
}

/// Immutable direct-filesystem workspace read service.
#[derive(Debug)]
pub struct ReadService {
    /// The index this snapshot answers from, shared with every snapshot that differs
    /// from it in dependency context alone.
    index: Arc<WorkspaceIndex>,
    revisions: CapturedRevisions,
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
            &awaiting.dependency_configuration,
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
            let source_policy = WorkspaceSourcePolicy::build_with_languages_cancellable(
                root,
                limits,
                visibility,
                text_inclusion,
                languages,
                cancelled,
            )
            .inspect_err(|_| {
                span.record("outcome", "error");
            })?;
            let revisions = captured_revisions(&index);
            span.record("files_count", index.file_count());
            span.record("text_files_count", index.text_file_count());
            span.record("left_out_count", index.left_out_file_count());
            span.record("tree_revision", revisions.wire_tree_revision());
            span.record("outcome", "ok");
            Ok(Self {
                index: Arc::new(index),
                revisions,
                revision: None,
                source_state: SourceStateSelectors::default(),
                history,
                source_policy: Some(Arc::new(source_policy)),
                context: Arc::new(DependencyContext::default()),
                awaited_context: Some(AwaitedContextRead::fresh()),
                dependency_configuration: dependencies,
                stored_history: OnceLock::new(),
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
        let revisions = captured_revisions(&index);
        Self {
            index: Arc::new(index),
            revisions,
            revision: None,
            source_state: SourceStateSelectors::default(),
            history,
            source_policy,
            context,
            awaited_context: None,
            dependency_configuration: dependencies,
            stored_history: OnceLock::new(),
        }
    }

    /// The same snapshot with its dependency context marked as still being read.
    #[must_use]
    pub fn awaiting_dependency_context(mut self) -> Self {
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
            revisions: self.revisions.clone(),
            revision: self.revision.clone(),
            source_state: self.source_state.clone(),
            history: self.history.clone(),
            source_policy: self.source_policy.clone(),
            context,
            awaited_context: None,
            dependency_configuration: self.dependency_configuration.clone(),
            stored_history: self.carried_history(),
        }
    }

    /// Whether this snapshot's dependency context is known or still being read.
    #[must_use]
    pub const fn dependency_context_state(&self) -> DependencyContextState {
        if self.awaited_context.is_some() {
            DependencyContextState::Pending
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
        dependencies: &DependenciesConfiguration,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<DependencyContext, RiftError> {
        resolved_context(root, source_policy, dependencies, cancelled)
    }

    /// Every file's digest this snapshot indexed, in project-path order.
    ///
    /// A request that captured the tree itself compares its capture with this to name the
    /// files that moved, instead of asking for the whole workspace.
    #[must_use]
    pub fn workspace_digests(&self) -> WorkspaceDigests {
        self.index.digests()
    }

    /// Effective bounds this index was built under.
    #[must_use]
    pub fn workspace_limits(&self) -> WorkspaceIndexLimits {
        self.index.limits()
    }

    /// Every file's content digest this snapshot indexed, the files it left out included,
    /// in project-path order, without hashing any file again.
    #[must_use]
    pub fn content_digests(&self) -> WorkspaceDigests {
        self.index.content_digests()
    }

    /// Number of normalized symbol records captured across the workspace.
    #[must_use]
    pub fn symbol_count(&self) -> usize {
        self.index.normalized_graph().record_count()
    }

    /// Workspace orientation snapshot: language totals, the directory tree indexed files sit
    /// under, the most-referenced symbols, entry points, and docs - computed once from this
    /// snapshot's already-loaded index.
    #[must_use]
    pub fn workspace_map(&self) -> WorkspaceMap {
        crate::map::build_workspace_map(
            &self.index,
            &self.context,
            self.revisions.wire_index_tree_revision(),
        )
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
            .content_digests()
            .iter()
            .map(|(path, _)| path.clone())
            .collect::<Vec<_>>();
        let mut inputs = crate::LspRecommendationInputs::new(root, configuration.clone())?;
        inputs.include_project(root, &paths, policy)?;
        let batch = inputs.finish_available()?;
        if batch.truncated {
            rift_tracing::warn!(
                component = "index",
                operation = "index.recommendations",
                "language server recommendations reached the map limit"
            );
        }
        Ok(batch
            .items
            .into_iter()
            .filter_map(map_recommendation)
            .collect())
    }

    /// Builds file counts for paths already selected by workspace discovery. Symbol facts
    /// and dependency entries remain empty until the prepared index is complete.
    #[must_use]
    pub fn workspace_preparation_map(
        &self,
        source: &[(CoreProjectPath, Language)],
        text: &[CoreProjectPath],
    ) -> WorkspaceMap {
        crate::map::build_preparation_map(source, text, self.revisions.wire_index_tree_revision())
    }

    /// Whether static edge producers completed captured sources within their bounds.
    ///
    /// # Errors
    /// Returns the captured identity directory failure.
    pub fn static_edges_complete(&self) -> Result<bool, RiftError> {
        Ok(self.index.edges().is_complete() && self.index.symbol_view()?.objects_complete())
    }

    /// Captured objects whose identities are unestablished, which edge inventories omit.
    fn edge_identity_omissions(&self) -> usize {
        let graph = self.index.normalized_graph();
        (0..graph.record_count())
            .filter(|&position| {
                graph
                    .record_state(position)
                    .is_some_and(|(_, identity)| identity.is_none())
            })
            .count()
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
    pub fn static_targets_omitted(&self) -> &BTreeMap<rift_protocol::read::EdgeKind, u64> {
        self.index.static_targets_omitted()
    }

    /// Whether a configured engine serves a captured source language.
    #[must_use]
    pub fn uses_edge_engines(&self, engines: &crate::EnginePool) -> bool {
        self.index
            .files()
            .any(|file| engines.engine_for(file.syntax().language()).is_some())
    }

    /// The symbol reference adjacency built from this snapshot's normalized graph: which
    /// symbols reference which, in both directions.
    #[must_use]
    pub fn edges(&self) -> &EdgeStore {
        self.index.edges()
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

    /// Returns every visible regular file's content digest.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when this is a revision snapshot or capture fails.
    pub fn visible_workspace_digests(&self) -> Result<WorkspaceDigests, RiftError> {
        self.filesystem_policy("capture visible workspace digests")?
            .visible_digests()
    }

    /// The digest of the bytes this snapshot indexed at `path`, or nothing when it indexes
    /// no file there.
    ///
    /// Lexical projections use this identity to recognize unchanged contents.
    #[must_use]
    pub fn file_digest(&self, path: &CoreProjectPath) -> Option<FileDigest> {
        self.index.digest(path)
    }

    /// Returns the observation digest for the source bytes and executable state.
    #[must_use]
    pub fn file_state_digest(&self, path: &CoreProjectPath) -> Option<FileDigest> {
        self.index.file_state_digest(path)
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

    /// Builds the next snapshot from a whole scan of the tree, sharing every file whose bytes
    /// this snapshot already parsed.
    ///
    /// The source policy is compiled again, so a rewritten ignore file decides what is
    /// visible. The snapshot awaits a new read of the dependency context, which runs off
    /// this path, and serves the context it holds meanwhile. The language entries, bounds,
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
        let span = rift_tracing::info_span!(
            "index.build",
            component = "index",
            mode = "rescan",
            files_count = rift_tracing::empty!(),
            tree_revision = rift_tracing::empty!(),
            outcome = rift_tracing::empty!(),
        );
        span.in_scope(|| -> Result<Self, RiftError> {
            let built = self
                .index
                .rescanned_cancellable(visibility, cancelled)
                .and_then(|index| {
                    let source_policy = WorkspaceSourcePolicy::build_with_languages_cancellable(
                        root,
                        self.index.limits(),
                        visibility,
                        text_inclusion,
                        languages,
                        cancelled,
                    )?;
                    Ok((index, source_policy))
                });
            let (index, source_policy) = built.inspect_err(|_| {
                span.record("outcome", "error");
            })?;
            let revisions = captured_revisions(&index);
            // A rescan may move any input of the context, so the snapshot awaits a read
            // of its own and serves the context it holds meanwhile. The read runs off
            // this path: a version probe that hangs must hold no rescan.
            let awaited_context = Some(AwaitedContextRead::fresh());
            let context = Arc::clone(&self.context);
            span.record("files_count", index.file_count());
            span.record("tree_revision", revisions.wire_tree_revision());
            span.record("outcome", "ok");
            Ok(Self {
                index: Arc::new(index),
                revisions,
                revision: self.revision.clone(),
                source_state: self.source_state.clone(),
                history: self.history.clone(),
                source_policy: Some(Arc::new(source_policy)),
                context,
                awaited_context,
                dependency_configuration: self.dependency_configuration.clone(),
                stored_history: self.carried_history(),
            })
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
            let index = self
                .index
                .rebuilt_cancellable(changes, cancelled)
                .inspect_err(|_| {
                    span.record("outcome", "error");
                })?;
            let revisions = captured_revisions(&index);
            let awaited_context = self.awaited_context_after(source_policy, changes, &index);
            let context = Arc::clone(&self.context);
            span.record("files_count", index.file_count());
            span.record("tree_revision", revisions.wire_tree_revision());
            span.record("outcome", "ok");
            Ok(Self {
                index: Arc::new(index),
                revisions,
                revision: self.revision.clone(),
                source_state: self.source_state.clone(),
                history: self.history.clone(),
                source_policy: self.source_policy.clone(),
                context,
                awaited_context,
                dependency_configuration: self.dependency_configuration.clone(),
                stored_history: self.carried_history(),
            })
        })
    }

    /// The context read an incremental rebuild over `changes` awaits, or `None` when the
    /// context this snapshot holds answers for the rebuilt one too.
    ///
    /// No rebuild reads the context: the read costs one pass over the workspace's
    /// manifests and lockfiles and may run version probes, and one that hangs must hold
    /// no rebuild. A known context stays known while it outlives the change (see
    /// [`Self::dependency_context_outlives`]); otherwise the rebuilt snapshot awaits a
    /// new read and serves the context it holds meanwhile. A snapshot that awaits a read
    /// keeps that read while the change leaves the context as it was, and awaits a new
    /// one otherwise.
    ///
    /// `index` is the rebuilt index: a removed path's language counts as gone only when
    /// no file it still holds is of that language.
    fn awaited_context_after(
        &self,
        source_policy: &WorkspaceSourcePolicy,
        changes: &PathChanges,
        index: &WorkspaceIndex,
    ) -> Option<AwaitedContextRead> {
        match &self.awaited_context {
            Some(awaited) if self.awaits_unchanged_context(source_policy, changes, index) => {
                Some(awaited.clone())
            }
            None if self.dependency_context_outlives(changes, index) => None,
            Some(_) | None => Some(AwaitedContextRead::fresh()),
        }
    }

    /// Whether this snapshot's dependency context still answers for the snapshot
    /// `changes` leads to, whose index is `rebuilt`: no changed path is one of its inputs
    /// or a manifest a resolver claims, no change adds a language's first visible path or
    /// removes its last, and no project environment it listed lists differently now.
    ///
    /// A revision snapshot has no source policy to place a path's language with and
    /// answers `false`. An incomplete resolver observation capture also answers `false`:
    /// an omitted input cannot establish that the dependency context is unchanged.
    #[must_use]
    pub fn dependency_context_outlives(
        &self,
        changes: &PathChanges,
        rebuilt: &WorkspaceIndex,
    ) -> bool {
        let Some(source_policy) = self.source_policy.as_deref() else {
            return false;
        };
        if self.context.resolver_inputs().is_none() {
            return false;
        }
        let touches_input = changes.paths().any(|path| {
            let path = project_path(path);
            self.context.depends_on(&path) || rift_dependency::is_claimed_manifest(&path)
        });
        !touches_input
            && !self.changes_standard_libraries(source_policy, changes, rebuilt)
            && !self.project_environment_moved()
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
        let libraries_of = |wanted: PathChange| -> BTreeSet<StandardLibrary> {
            changes
                .iter()
                .filter(|(_, change)| *change == wanted)
                .filter_map(|(path, _)| path_library(source_policy, path.as_str()))
                .collect()
        };
        let present_in = |libraries: BTreeSet<StandardLibrary>, index: &WorkspaceIndex| {
            let mut missing = libraries;
            for file in index.files() {
                if missing.is_empty() {
                    break;
                }
                if let Some(library) = path_library(source_policy, file.path().as_str()) {
                    missing.remove(&library);
                }
            }
            missing.is_empty()
        };
        present_in(libraries_of(PathChange::Added), &self.index)
            && present_in(libraries_of(PathChange::Removed), rebuilt)
    }

    /// Whether `changes` adds the first visible path of a language whose standard
    /// library the standing context does not name, or removes the last path of one it
    /// does. A Rust workspace gaining `scripts/tool.py` then names `stdlib/python` on
    /// the next read.
    fn changes_standard_libraries(
        &self,
        source_policy: &WorkspaceSourcePolicy,
        changes: &PathChanges,
        index: &WorkspaceIndex,
    ) -> bool {
        let named = self.context.standard_libraries();
        changes.iter().any(|(path, change)| {
            let Some(library) = path_library(source_policy, path.as_str()) else {
                return false;
            };
            match change {
                PathChange::Added => !named.contains(&library),
                PathChange::Removed => {
                    named.contains(&library)
                        && !index.files().any(|file| {
                            path_library(source_policy, file.path().as_str()) == Some(library)
                        })
                }
                PathChange::Modified => false,
            }
        })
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
            cache,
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
    /// workspace commit when one is selected, else the tree it built.
    ///
    /// # Errors
    /// Returns an error for an invalid owner or revision, an unavailable submodule, or a
    /// state that cannot be indexed within bounds.
    pub fn at_source_state(
        (root, owner): (&Path, rift_protocol::identity::SymbolNamespace),
        selection: &SourceStateSelection,
        limits: WorkspaceIndexLimits,
        visibility: &SourceVisibility,
        (text_inclusion, languages): (&TextFileInclusion, &LanguageFileSelections),
        history: HistoryConfiguration,
        cache: WorkspaceContentCache,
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
                let visible = rift_index::RevisionPaths::build(root, visibility)?.below(child);
                let (repository, state) = repository.child_checkout(child)?;
                return Self::in_source_state(
                    (&repository, owner),
                    (&state, None, selection),
                    (&visible, limits, text_inclusion, languages),
                    history,
                    cache,
                );
            }
            Some(rev) => {
                if let Some(violation) = rev.violation() {
                    return errors::server::read_invalid()
                        .field("revision")
                        .violation(violation.as_str())
                        .fail();
                }
                let resolved = repository.resolve(&rev.0)?;
                let commit = RevisionId(resolved.commit_id());
                (rift_history::GitSourceState::Commit(resolved), Some(commit))
            }
            None => (rift_history::GitSourceState::Index, None),
        };
        let mut visible = rift_index::RevisionPaths::build(root, visibility)?;
        if let Some(child) = submodule {
            visible = visible.below(child);
        }
        let (repository, state) = repository.selected_state(state, submodule)?;
        Self::in_source_state(
            (&repository, owner),
            (&state, revision, selection),
            (&visible, limits, text_inclusion, languages),
            history,
            cache,
        )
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
        cache: WorkspaceContentCache,
    ) -> Result<Self, RiftError> {
        let limits = limits.with_revision_tree_entries(
            usize::try_from(history.tree_entries).unwrap_or(usize::MAX),
        )?;
        let index = WorkspaceIndex::at_revision_with_owner_and_cache(
            (repository, owner),
            state,
            limits,
            visible,
            (text_inclusion, languages),
            &|_| true,
            &mut |file, bytes_max| repository.blob_bytes(file, bytes_max).map(Some),
            cache,
        )?;
        let revisions = captured_revisions(&index);
        Ok(Self {
            index: Arc::new(index),
            revisions,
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

    /// Saves source facts for the default branch's latest commits, counting the files it
    /// writes in `files`.
    ///
    /// # Errors
    /// Returns a repository, syntax, or database error if the seed cannot finish.
    pub fn seed_repository_syntax(
        &self,
        visibility: &SourceVisibility,
        commits_max: usize,
        cache: &WorkspaceContentCache,
        progress: (&rift_index::FileProgress, &dyn Fn() -> bool),
    ) -> Result<(), RiftError> {
        self.index
            .seed_repository_syntax(visibility, commits_max, cache, progress)
    }

    /// Derives lexical rows for retained commit file versions the served generation does
    /// not serve.
    ///
    /// # Errors
    /// Returns a storage, syntax or cancellation error.
    pub fn fill_commit_history(
        &self,
        policy: &str,
        derive: (usize, Option<&rayon::ThreadPool>),
        cache: &WorkspaceContentCache,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<rift_index::HistoryFill, RiftError> {
        match cache.repository_view(self.index.namespace(), policy)? {
            Some(view) => self.index.fill_commit_history(&view, derive, cancelled),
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
            (bounds, None),
            refresh,
            changed,
            base,
            (&Arc::default(), cancelled),
        )
    }

    /// Publishes on the caller's blocking thread and uses the supplied pool for parallel
    /// lexical projection. With no pool it uses the caller's existing Rayon context.
    /// `progress` carries the count of the files written, and whether to stop.
    ///
    /// # Errors
    /// Returns the same Git, index and storage errors as [`Self::publish_repository_generation`].
    pub fn publish_repository_generation_on(
        &self,
        policy: &str,
        projections: (
            rift_index::repository_generation::RepositoryLexicalBounds,
            Option<&rayon::ThreadPool>,
        ),
        refresh: bool,
        changed: Option<(&WorkspaceRevision, &BTreeSet<CoreProjectPath>)>,
        base: (&SourceVisibility, usize),
        progress: (&Arc<rift_index::FileProgress>, &dyn Fn() -> bool),
    ) -> Result<bool, RiftError> {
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

    /// Imports the retained default-branch window into the shared repository index,
    /// counting the file rows it writes in `files`.
    ///
    /// # Errors
    /// Returns an error when Git or SQLite cannot complete the import.
    pub fn seed_repository_generations(
        &self,
        visibility: &SourceVisibility,
        commits_max: usize,
        policy: &str,
        cache: &WorkspaceContentCache,
        (files, cancelled): (&Arc<rift_index::FileProgress>, &dyn Fn() -> bool),
    ) -> Result<(), RiftError> {
        if let Some(view) = cache.repository_view(self.index.namespace(), policy)? {
            let view = view.with_files(Arc::clone(files), rift_index::WriteStep::Generations);
            self.index
                .seed_repository_generations(visibility, commits_max, &view, cancelled)?;
        }
        files.grow(rift_index::WriteStep::Generations, 0);
        Ok(())
    }

    /// Whether the declaration inventory, the symbol view, and the documentation layer of
    /// this snapshot's index are built.
    #[must_use]
    pub fn reads_prepared(&self) -> bool {
        self.index.reads_prepared()
    }

    pub(crate) fn engine_revision(&self) -> &str {
        &self.revisions.tree_revision
    }

    /// Returns at most two established identities retained during this snapshot's capture.
    ///
    /// # Errors
    /// Returns [`RiftError`] for an invalid result limit.
    pub fn canonical_examples(
        &self,
        limit: usize,
    ) -> Result<Vec<rift_protocol::identity::SymbolFqdn>, RiftError> {
        self.index.canonical_examples(limit)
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

    /// Returns the warnings every answer from this service carries: one
    /// `stale_index` when the published index lags the captured tree, one
    /// `source_unavailable` for each file the index left out although no bound
    /// excluded it, bounded by [`SOURCE_WARNINGS_MAX`], and none of either when
    /// nothing applies.
    ///
    /// A file a bound left out is outside the indexed set, as a file the source
    /// policy excludes is: the build names it in the log, and no answer carries it.
    pub(crate) fn warnings(&self) -> Vec<ReadWarning> {
        let mut warnings = self.revisions.warnings();
        warnings.extend(selected_source_warnings(
            self.index
                .warnings()
                .iter()
                .filter(|warning| !warning.is_left_out_by_bound()),
        ));
        warnings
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
    /// Returns [`RiftError`] when the captured commit id or tree digest is not complete.
    pub fn served_revision(&self) -> Result<Revision, RiftError> {
        match &self.revision {
            Some(commit) => Revision::commit(&commit.0),
            None => Revision::tree(&self.revisions.index_tree_revision),
        }
    }

    /// Refuses a requested `revision` this service does not serve. A git reference is
    /// honored by building the service at the commit it resolves to; a commit or a tree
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
        self.revisions.wire_tree_revision()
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

    /// Whether this captured tree's documentation holds the pages alone or the blocks
    /// declarations attach.
    #[must_use]
    pub fn documentation_phase(&self) -> rift_index::DocumentationPhase {
        self.index.documentation_phase()
    }

    /// Returns each baseline text file split into more than one lexical
    /// chunk, paired with its chunk count, so a caller can warn about the
    /// split instead of it passing silently.
    #[must_use]
    pub fn chunked_text_files(&self) -> Vec<(CoreProjectPath, usize)> {
        self.index.chunked_text_files()
    }

    /// Reads every declaration of one symbol with its source and syntax structure. A caller
    /// reading several symbols reads each one on its own.
    ///
    /// # Errors
    /// Returns [`RiftError`] for an invalid symbol or revision, a `page` or `max_results` outside
    /// its bounds, an absent symbol, or a request naming more than one symbol.
    pub fn symbol_syntax(
        &self,
        params: &SymbolSyntaxParams,
    ) -> Result<SymbolSyntaxPage, RiftError> {
        if params.registry.is_some() {
            return errors::server::read_invalid()
                .field("registry")
                .violation("registry selects a package symbol")
                .fail();
        }
        self.accept_revision(params.revision.as_ref())?;
        let [id] = params.fqdn.as_slice() else {
            return errors::server::read_invalid()
                .field("fqdn")
                .violation("one read names one symbol")
                .fail();
        };
        accept_page(params.page)?;
        let limit =
            accepted_max_results(params.max_results, rift_protocol::read::SYNTAX_MAX_RESULTS)?;
        let pagination = Pagination::new(params.page, params.max_results, 0);
        let bounds = contributions::PageBounds {
            contributions_max: limit,
            source_bytes_max: rift_protocol::read::SOURCE_READ_BYTES_MAX,
        };
        let direct = if pagination.offset() == 0 && params.revision.is_none() {
            contributions::direct_singleton_page(&self.index, id, bounds)?
        } else {
            None
        };
        let Some(page) = direct.map_or_else(
            || contributions::symbol_page(self.index(), id, pagination.offset(), bounds),
            |page| Ok(Some(page)),
        )?
        else {
            return errors::server::read_symbol_not_found()
                .fqdn(id.as_str())
                .fail();
        };
        Ok(contributions_result(
            page,
            self.served_revision()?,
            self.revisions.warnings(),
            params.page,
            params.max_results,
        ))
    }

    /// Finds declarations by name, with each hit's version-control timeline
    /// when the request asks for history. The project index answers `local` and
    /// `all`; package facts come from the global index, so a `global` lookup
    /// answers no project hit. A scope beyond `local` refuses a git `revision`, since
    /// package facts are served for the current tree alone.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for a `revision` this service does not serve, a scope beyond
    /// `local` beside a git `revision`, a `packages`
    /// argument the read cannot send, and symbol history the workspace's version control
    /// cannot serve.
    pub fn lookup_symbol(
        &self,
        params: &SymbolLookupParams,
    ) -> Result<SymbolLookupResult, RiftError> {
        accept_page(params.page)?;
        accepted_symbol_name(&params.name)?;
        let limit = accepted_limit(params.max_results)?;
        let git = is_git_revision(params.revision.as_ref());
        validate_requested_packages(&params.scope, git, &params.packages)?;
        self.validate_dependency_scope(&params.scope, git)?;
        self.accept_revision(params.revision.as_ref())?;
        // The whole ranked match set is collected up to the project index's own
        // `results_max` bound, so `pagination.pages` counts the full result set the
        // pages divide.
        let results_max = self.index.results_max();
        let mut candidates = if params.scope == SearchScope::Global {
            Vec::new()
        } else {
            let mut candidates = self.index.symbols(&params.name, results_max)?;
            candidates.extend(self.index.left_out_symbols(&params.name, results_max)?);
            candidates
                .sort_by_key(|matched| (matched.rank, matched.symbol.qualified_name.as_str()));
            candidates.truncate(results_max);
            candidates
        };
        let bound_reached = candidates.len() >= results_max;
        if let Some(language) = &params.language {
            candidates
                .retain(|matched| language_selects(language, matched.file.syntax().language()));
        }
        let mut public_candidates = Vec::with_capacity(candidates.len());
        let mut object_warnings = Vec::new();
        for matched in candidates {
            let assembled = wire_symbol(&self.index, matched)?;
            if assembled.0.name_is_public() {
                public_candidates.push((matched, assembled));
            } else {
                object_warnings.push(object_unavailable(matched));
            }
        }
        let absent = public_candidates.is_empty() && object_warnings.is_empty();
        let (window, pagination) = page(public_candidates, params.page, limit);
        let include_history = params.include.history;
        let include_documentation = params.include.documentation;
        let mut documentation_bytes_left =
            rift_protocol::documentation::DOCUMENTATION_EXCERPT_BYTES_MAX as usize;
        let mut timelines = if include_history {
            Some(self.symbol_timelines()?)
        } else {
            None
        };
        let mut hits = Vec::with_capacity(window.len());
        let mut disagreements = Vec::new();
        for (matched, assembled) in window {
            let (mut hit, disagreement) =
                Self::project_hit(&self.index, matched, assembled, timelines.as_mut())?;
            disagreements.extend(disagreement);
            if include_documentation && let Some(symbol) = &hit.symbol.fqdn {
                hit.documentation = Some(rift_index::documentation_context_with_budget(
                    self.index.documentation(),
                    symbol,
                    |source| self.index.documentation_content(source),
                    &mut documentation_bytes_left,
                ));
            }
            hits.push(hit);
        }
        let mut warnings = self.warnings();
        warnings.extend(object_warnings);
        warnings.extend(disagreements);
        if absent {
            warnings.push(self.symbol_not_found(params)?);
        }
        if bound_reached {
            warnings.push(results_truncation_warning(results_max));
        }
        Ok(SymbolLookupResult {
            hits,
            pagination,
            warnings,
        })
    }

    /// Names an absent lookup and complete alternatives, or their work-bound failure.
    fn symbol_not_found(&self, params: &SymbolLookupParams) -> Result<ReadWarning, RiftError> {
        let proposed = if params.scope == SearchScope::Global {
            Ok(Vec::new())
        } else {
            crate::alternatives::symbols(
                &self.index,
                self.index.files(),
                &params.name,
                params.language.as_ref(),
                self.index.limits(),
            )
        };
        let (alternatives, detail) = match proposed {
            Ok(alternatives) => (alternatives, None),
            Err(error)
                if error.slug() == errors::server::read_symbol_alternatives_unavailable::SLUG =>
            {
                (Vec::new(), Some(error.to_string()))
            }
            Err(error) => return error.fail(),
        };
        Ok(ReadWarning::SymbolNotFound {
            name: params.name.clone(),
            alternatives,
            detail,
        })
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
                .violation(CURRENT_TREE_ALONE)
                .fail();
        }
        Ok(())
    }

    /// One name lookup hit from the project index, with the `symbol_disagreement`
    /// warning its assembly raised.
    fn project_hit(
        index: &WorkspaceIndex,
        matched: SymbolMatch<'_>,
        assembled: (Symbol, Option<ReadWarning>),
        timelines: Option<&mut SymbolTimelines>,
    ) -> Result<(SymbolLookupHit, Option<ReadWarning>), RiftError> {
        let (symbol, disagreement) = assembled;
        let history = match (timelines, symbol.fqdn.as_ref()) {
            (Some(timelines), Some(identity)) => Some(timelines.timeline(
                index,
                language_provider(matched.file.syntax().language()),
                matched,
                identity.clone(),
            )?),
            _ => None,
        };
        let (path, unit) = hit_location(symbol.origin.location, matched.file.path());
        let hit = SymbolLookupHit {
            symbol,
            path,
            unit,
            range: text_range(matched.symbol.range),
            line: line::line_number_at(matched.file.source(), matched.symbol.range.start),
            history,
            documentation: None,
        };
        Ok((hit, disagreement))
    }

    /// Opens this snapshot's timeline composition, starting at the served
    /// commit for a revision read and at `HEAD` for a current-tree read, and
    /// reading the attached history store when there is one.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when `[providers.history]` is disabled, the
    /// workspace's version control cannot serve a start, or the attached
    /// store cannot be read.
    pub(crate) fn symbol_timelines(&self) -> Result<SymbolTimelines, RiftError> {
        SymbolTimelines::open(
            self.index.root(),
            self.revision.as_ref(),
            &self.history,
            self.index.limits().syntax(),
            self.stored_history.get(),
        )
    }
}

/// Accepts a nonempty lookup name within the served character bound.
fn accepted_symbol_name(name: &str) -> Result<(), RiftError> {
    let maximum = rift_protocol::read::SYMBOL_NAME_CHARACTERS_MAX;
    let characters = name.chars().take(maximum + 1).count();
    if characters == 0 || characters > maximum {
        return errors::server::read_invalid()
            .field("name")
            .violation(format!("expected 1 to {maximum} characters"))
            .fail();
    }
    Ok(())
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

/// Whether a request's `revision` names a git commit or reference: the revisions a read
/// answers from a committed snapshot, which serves no package fact and no engine.
pub(crate) fn is_git_revision(revision: Option<&Revision>) -> bool {
    revision.is_some_and(|revision| revision.git_revision().is_some())
}

/// Why a read refuses a `scope` past `local`, or a `packages` argument, beside a revision.
pub(crate) const CURRENT_TREE_ALONE: &str = "package facts are served for the current tree alone";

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
/// Work is bounded upstream: every caller collects at most the index's `results_max`
/// results before paging. `limit` is positive - `accepted_limit` refuses zero - so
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

/// The warning a read that reached `results_max` carries: whatever the bound cut,
/// a candidate before ranking or a hit after it, never reaches a page, so the
/// caller narrows the request rather than paging on.
pub(crate) fn results_truncation_warning(results_max: usize) -> ReadWarning {
    ReadWarning::ResultsTruncated {
        results_max: u64::try_from(results_max).unwrap_or(u64::MAX),
    }
}

/// The wire answer of one page, the revision it was read at, and the warnings the read
/// carries.
fn contributions_result(
    page: contributions::ContributionsPage,
    revision: Revision,
    warnings: Vec<ReadWarning>,
    requested_page: u64,
    max_results: u64,
) -> SymbolSyntaxPage {
    SymbolSyntaxPage {
        fqdn: page.symbol,
        declarations: page.declarations,
        pagination: Pagination::new(requested_page, max_results, page.total as u64),
        revision,
        origin: None,
        warnings,
    }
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

/// A name lookup hit's own location: `path` for a project declaration or a declaration
/// whose location is unestablished, `unit` for one that belongs to a dependency, the
/// standard library, or source external to the workspace. `matched.file.path()` is the
/// project-relative path the declaration was indexed at either way; `unit` re-addresses
/// it through the source catalog for a location the hit's own `path` cannot name.
fn hit_location(
    location: Option<SourceLocationKind>,
    path: &CoreProjectPath,
) -> (Option<ProjectPath>, Option<SourceUnitId>) {
    match location {
        None | Some(SourceLocationKind::Project) => (Some(project_path(path)), None),
        Some(
            SourceLocationKind::Dependency
            | SourceLocationKind::Stdlib
            | SourceLocationKind::External,
        ) => (None, Some(source_unit_id(path))),
    }
}

/// The map entry of a recommendation with steps to run: the install step of a missing server,
/// then the command that selects it. `None` when nothing is to run or the folder is not a
/// project path.
fn map_recommendation(
    recommendation: crate::LspRecommendation,
) -> Option<rift_protocol::map::MapRecommendation> {
    let install = recommendation.status.install().map(str::to_owned);
    let commands = recommendation.status.commands().to_vec();
    if commands.is_empty() {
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
    })
}

#[cfg(test)]
fn wire_source_location_kind(location: &rift_core::SourceLocation) -> SourceLocationKind {
    match location {
        rift_core::SourceLocation::Project { .. } => SourceLocationKind::Project,
        rift_core::SourceLocation::Dependency { .. } => SourceLocationKind::Dependency,
        rift_core::SourceLocation::Stdlib { .. } => SourceLocationKind::Stdlib,
        rift_core::SourceLocation::External {} => SourceLocationKind::External,
    }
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
        symbol: SymbolFqdn::parse(identity.as_str()).expect("canonical symbol FQDN"),
        providers,
        detail,
    })
}

pub(crate) fn excerpt(file: &IndexedFile, range: ByteRange) -> String {
    let start = usize::try_from(range.start)
        .unwrap_or(file.source().len())
        .min(file.source().len());
    let end = usize::try_from(range.end)
        .unwrap_or(file.source().len())
        .min(file.source().len());
    file.source().get(start..end).unwrap_or_default().to_owned()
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

/// A caller's `language` filter selects a document language when the names
/// match and, where the filter states a dialect, the dialects match too. A
/// filter without a dialect selects every dialect of its name.
pub(crate) fn language_selects(filter: &Language, candidate: &Language) -> bool {
    filter.name == candidate.name
        && (filter.dialect.is_none() || filter.dialect == candidate.dialect)
}

pub(crate) fn file_id(path: &CoreProjectPath) -> SourceUnitId {
    SourceUnitId::project(path.as_str())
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
    ReadWarning::SourceUnavailable {
        unit: Some(file_id(path)),
        detail: format!(
            "{path} {reason}, so the file is absent from the index",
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

/// [`source_warnings`] for the files `warnings` selects.
fn selected_source_warnings<'warning>(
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
/// most [`SOURCE_WARNINGS_MAX`] of them, or none when no file is.
fn unparsed_warning(unparsed: &[&WorkspaceIndexWarning]) -> Option<ReadWarning> {
    if unparsed.is_empty() {
        return None;
    }
    let files = unparsed
        .iter()
        .take(SOURCE_WARNINGS_MAX)
        .map(|warning| file_id(warning.path()))
        .collect();
    let detail = format!(
        "{count} files are past [providers.syntax] max_file, so the index holds their text \
         alone: search reads it, and none of their declarations were extracted; raising \
         max_file parses them",
        count = unparsed.len(),
    );
    Some(ReadWarning::LargeFileUnparsed { files, detail })
}

/// The public name bound omitted this retained physical declaration.
pub(crate) fn object_unavailable(matched: SymbolMatch<'_>) -> ReadWarning {
    object_unavailable_at(
        &matched.symbol.qualified_name,
        Some(source_unit_id(matched.file.path())),
        Some(text_range(matched.symbol.range)),
    )
}

pub(crate) fn object_unavailable_at(
    qualified_name: &str,
    unit: Option<SourceUnitId>,
    range: Option<TextRange>,
) -> ReadWarning {
    ReadWarning::ObjectUnavailable(rift_protocol::read::ObjectUnavailable {
        unit,
        range,
        qualified_name: qualified_name.to_owned(),
        field: "name".to_owned(),
        bound: u64::try_from(rift_protocol::read::SYMBOL_NAME_CHARACTERS_MAX)
            .expect("the public name bound fits u64"),
    })
}

/// Mints the project resolver's source-unit identity: the resolver name, then the
/// project-relative path as the resolver's own canonical unit key.
pub(crate) fn source_unit_id(path: &CoreProjectPath) -> SourceUnitId {
    SourceUnitId(format!(
        "rift://source/project/{}",
        rift_core::encode_path(path.as_str())
    ))
}

/// Project-relative path, as the wire model carries it.
pub(crate) fn project_path(path: &CoreProjectPath) -> ProjectPath {
    ProjectPath(path.as_str().to_owned())
}

pub(crate) fn symbol_fqdn(
    index: &WorkspaceIndex,
    matched: SymbolMatch<'_>,
) -> Result<Option<SymbolFqdn>, RiftError> {
    Ok(index
        .assembled_symbol(matched)?
        .identity()
        .map(|identity| SymbolFqdn::parse(identity.as_str()).expect("canonical symbol FQDN")))
}

/// Tree revisions captured when one read service is built, `<origin>.<serial>` each.
#[derive(Clone, Debug)]
pub(crate) struct CapturedRevisions {
    /// Revision of the targeted tree when the read began.
    tree_revision: String,
    /// Revision of the tree the published index covers.
    index_tree_revision: String,
}

impl CapturedRevisions {
    /// Warnings for an answer served from these revisions: one `stale_index`
    /// when the published index lags the tree the read captured, none when
    /// the two digests match.
    pub(crate) fn warnings(&self) -> Vec<ReadWarning> {
        if self.index_tree_revision == self.tree_revision {
            return Vec::new();
        }
        let index_tree_revision = TreeRevision(self.index_tree_revision.clone());
        let captured_tree_revision = TreeRevision(self.tree_revision.clone());
        let detail = format!(
            "the answer was computed from an index at tree revision {} that lags the \
             captured tree revision {}; resend the request after the server publishes a \
             fresh snapshot",
            index_tree_revision.0, captured_tree_revision.0,
        );
        vec![ReadWarning::StaleIndex {
            index_tree_revision,
            captured_tree_revision,
            detail,
        }]
    }

    /// The captured tree revision as it reaches the wire.
    pub(crate) fn wire_tree_revision(&self) -> &str {
        &self.tree_revision
    }

    /// The published index's own tree revision as it reaches the wire. Distinct from
    /// [`Self::wire_tree_revision`], the tree revision a read captured at request time -
    /// the two agree exactly when the index is not stale.
    pub(crate) fn wire_index_tree_revision(&self) -> TreeRevision {
        TreeRevision(self.index_tree_revision.clone())
    }
}

/// Reads the dependency context over every path `source_policy` makes visible.
///
/// The resolvers read manifests and lockfiles, and the Python `RECORD` lists that name
/// install folders; the one program the pass runs is a standard library version probe,
/// under `[dependencies] resolution = "auto"` alone and bounded by `command_timeout`.
/// The walk is the policy's own, so a manifest the `[source]` policy or `.gitignore`
/// hides reaches no resolver.
fn resolved_context(
    root: &Path,
    source_policy: &WorkspaceSourcePolicy,
    configuration: &DependenciesConfiguration,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<DependencyContext, RiftError> {
    let visible: Vec<ProjectPath> = source_policy
        .visible_paths()?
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

/// The revisions one read service captures at build time. The captured tree
/// and the indexed tree both derive from the one index the service holds, so
/// a service built here observes them equal; `CapturedRevisions::warnings`
/// guards the comparison all the same, so an index resolved apart from its
/// capture cannot lag silently.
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

fn captured_revisions(index: &WorkspaceIndex) -> CapturedRevisions {
    let digest = index.tree_revision();
    CapturedRevisions {
        tree_revision: digest.clone(),
        index_tree_revision: digest,
    }
}

/// Truncates an already-hashed full-length hex digest to its wire form. `full` keeps
/// collision resistance for internal identity computation; only the truncated form crosses
/// the wire boundary.
///
/// # Panics
///
/// Panics when `full` is shorter than the wire form: every caller hands it a full SHA-256
/// hex rendering.
#[must_use]
pub fn wire_digest(full: &str) -> Digest {
    Digest(full[..DIGEST_WIRE_CHARS].to_owned())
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
        Language, PAGE_LIMIT_MAX, Pagination, ProjectPath, ReadWarning, RevisionId,
        SOURCE_WARNINGS_MAX, SearchScope, SymbolFqdn, SymbolLookupParams, SymbolSyntaxParams,
        SyntaxElement, SyntaxKind,
    };
    use serde_json::json;
    use tempfile::TempDir;

    use super::{
        Arc, DependenciesConfiguration, DependencyContextState, DependencyResolution,
        HistoryConfiguration, REQUESTED_PACKAGES_MAX, ReadService, RequestedPackage, RiftError,
        WorkspaceIndex, WorkspaceIndexLimits, accepted_limit, errors, file_id,
        validate_requested_packages,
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
        rift_protocol::identity::SymbolFqdn::new(
            rift_protocol::identity::SymbolNamespace::Local,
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

    fn structural_changes(root: &Path, path: &str, name: &str) -> TestResult {
        let older = revision_service(root, "HEAD~1")?;
        let newer = revision_service(root, "HEAD")?;
        let state = |service: &ReadService| -> TestResult<crate::history::SymbolState> {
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
                    .map(rift_protocol::identity::SymbolFqdn::as_str),
                Some(identity.as_str())
            );
            Ok(crate::history::SymbolState::Present(vec![
                crate::history::SymbolShape::from_source(file.source(), symbol),
            ]))
        };
        let older = state(&older)?;
        let newer = state(&newer)?;
        assert_eq!(
            crate::history::classify(&older, &newer),
            Some(rift_protocol::read::SymbolVersionKind::BodyChanged)
        );
        assert_eq!(
            crate::history::classify(&crate::history::SymbolState::Absent, &older),
            Some(rift_protocol::read::SymbolVersionKind::Introduced)
        );
        Ok(())
    }

    #[test]
    fn canonical_symbol_lookup_refuses_another_captured_owner() -> TestResult {
        let (_, service) = fixture()?;
        let local = rift_protocol::identity::SymbolFqdn::parse(&local_identity(
            "rust",
            &["beacon", "Beacon"],
        ))?;
        let local_matches = service.index().symbols_by_identity(&local, 10)?;
        assert!(!local_matches.is_empty());
        assert!(
            local_matches
                .iter()
                .all(|matched| matched.file.path().as_str() == "src/lib.rs")
        );
        let owner = rift_protocol::identity::parse_local_scope("local@api")
            .expect("registered local scope");
        let foreign = rift_protocol::identity::SymbolFqdn::new(
            owner,
            &Language {
                name: "rust".into(),
                dialect: None,
            },
            &rift_protocol::identity::SymbolPath::declaration(
                vec!["beacon".into()],
                vec!["Beacon".into()],
            ),
        )
        .expect("canonical named identity");
        assert!(
            service
                .index()
                .symbols_by_identity(&foreign, 10)?
                .is_empty()
        );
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
            &pending.dependency_configuration,
            &|| false,
        )?;
        Ok(pending.with_dependency_context(Arc::new(context)))
    }

    #[test]
    fn incomplete_resolver_observations_cannot_outlive_a_runtime_rebuild() -> TestResult {
        use rift_dependency::{FileObservation, StaticInputs};
        use rift_protocol::dependencies::DependenciesCollectionConfiguration;

        struct Manifests;
        impl StaticInputs for Manifests {
            fn collection(&self) -> DependenciesCollectionConfiguration {
                DependenciesCollectionConfiguration {
                    manifests: 4096,
                    ..Default::default()
                }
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
            fn list_directory(&mut self, _: &std::path::Path, _: usize) -> Vec<String> {
                Vec::new()
            }
        }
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
            overflow.resolver_inputs().is_none(),
            "five probes per manifest exceed the observation bound"
        );
        let omitted = ProjectPath("p4095/bun.lock".into());
        assert!(
            !overflow.inputs().any(|path| path == &omitted),
            "negative probe was omitted"
        );
        let changes = rift_index::PathChanges::between(
            &rift_index::WorkspaceDigests::new([]),
            &rift_index::WorkspaceDigests::new([(
                rift_core::ProjectPath::new(&omitted.0)?,
                rift_index::FileDigest::of(b"created"),
            )]),
        );
        let complete = service.with_dependency_context(Arc::new(complete));
        assert!(complete.dependency_context_outlives(&changes, complete.workspace_index()));
        let incomplete = service.with_dependency_context(Arc::new(overflow));
        assert!(!incomplete.dependency_context_outlives(&changes, incomplete.workspace_index()));
        assert!(
            !incomplete.dependency_context_outlives(
                &rift_index::PathChanges::between(
                    &rift_index::WorkspaceDigests::new([]),
                    &rift_index::WorkspaceDigests::new([])
                ),
                incomplete.workspace_index()
            ),
            "an incomplete capture cannot establish reuse"
        );
        Ok(())
    }

    #[test]
    fn the_context_is_reread_only_when_one_of_its_inputs_changes() -> TestResult {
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
                &rift_index::WorkspaceDigests::new([]),
                &rift_index::WorkspaceDigests::new([(
                    rift_core::ProjectPath::new(path).expect("fixture path"),
                    rift_index::FileDigest::of(b"changed"),
                )]),
            )
        };

        let policy = service.filesystem_policy("read the dependency context")?;
        let kept = service.awaited_context_after(policy, &changed("src/lib.rs"), &service.index);
        let reread = service.awaited_context_after(policy, &changed("Cargo.toml"), &service.index);

        assert!(
            kept.is_none(),
            "a change outside the context's inputs keeps the standing context"
        );
        assert!(
            reread.is_some(),
            "a manifest change awaits a new read of the context"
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
        let digests = |paths: &[(&str, &[u8])]| {
            rift_index::WorkspaceDigests::new(paths.iter().map(|(path, bytes)| {
                (
                    rift_core::ProjectPath::new(*path).expect("fixture path"),
                    rift_index::FileDigest::of(bytes),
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
            &digests(&[]),
            &digests(&[("tool.py", tool)]),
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
            &digests(&[("src/extra.rs", b"pub fn extra() {}\n".as_slice())]),
            &digests(&[]),
        ))?;
        assert!(
            std::sync::Arc::ptr_eq(&kept.context, &gained.context),
            "removing one Rust path of two keeps the standing context"
        );

        fs::remove_file(directory.path().join("tool.py"))?;
        let lost = kept.rebuilt(&rift_index::PathChanges::between(
            &digests(&[("tool.py", tool)]),
            &digests(&[]),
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
        let limits = WorkspaceIndexLimits::new(1, 1_024, 1_048_576, 16, 64)?;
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

    /// The item syntax element `service` lists for the symbol a name lookup hit names.
    fn item_syntax_element(
        service: &ReadService,
        hit: &serde_json::Value,
    ) -> TestResult<SyntaxElement> {
        let id = SymbolFqdn::parse(hit["symbol"]["fqdn"].as_str().ok_or("hit identity")?)
            .expect("canonical symbol FQDN");
        service
            .symbol_syntax(&SymbolSyntaxParams::of(id))?
            .declarations
            .into_iter()
            .flat_map(|declaration| declaration.syntax)
            .find(|syntax_element| syntax_element.index == 0)
            .ok_or_else(|| "the symbol's item syntax element".into())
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
    fn content_digests_answer_the_identity_key_of_each_indexed_file() -> TestResult {
        let (_directory, service) = fixture()?;
        let path = rift_core::ProjectPath::new("src/lib.rs")?;
        assert_eq!(
            service.content_digests().get(&path),
            service.file_digest(&path)
        );
        assert!(service.content_digests().get(&path).is_some());
        Ok(())
    }

    /// `ReadService::edges` is a pass-through onto the underlying index's own
    /// store: an independently built [`WorkspaceIndex`] over the identical source must
    /// report the same adjacency the service serves.
    #[test]
    fn edges_pass_through_serves_the_same_edges_the_index_holds() -> TestResult {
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

        let beta = rift_protocol::identity::SymbolFqdn::parse(&local_identity(
            "rust",
            &["beacon", "beta"],
        ))?;
        let alpha = rift_protocol::identity::SymbolFqdn::parse(&local_identity(
            "rust",
            &["beacon", "alpha"],
        ))?;
        assert_eq!(
            service.edges().is_empty(),
            independent_index.edges().is_empty(),
            "no provider publishes a resolved reference, so both stores are empty"
        );
        assert_eq!(
            service.edges().outgoing(&beta),
            independent_index.edges().outgoing(&beta)
        );
        assert_eq!(
            service.edges().incoming(&alpha),
            independent_index.edges().incoming(&alpha)
        );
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

    /// Exercises every Rust declaration kind, a private and a restricted
    /// visibility, and a comment plus an expression statement.

    #[test]
    fn contributions_keep_stale_index_warning_without_unrelated_source_warnings() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("Cargo.toml"),
            "[package]\nname='beacon'\nversion='1.0.0'\n[lib]\npath='kept.rs'\n",
        )?;
        fs::write(directory.path().join("kept.rs"), "pub fn kept() {}\n")?;
        fs::write(directory.path().join("invalid.rs"), [0xff])?;
        let mut service = contributions_service(directory.path(), &SourceVisibility::default())?;
        service.revisions = super::CapturedRevisions {
            tree_revision: "bbbbbbbbbbbbbbbb.2".to_owned(),
            index_tree_revision: "bbbbbbbbbbbbbbbb.1".to_owned(),
        };

        let matched = service.index().symbols("kept", 10)?[0];
        let id = super::symbol_fqdn(service.index(), matched)?.ok_or("kept identity")?;
        let result = service.symbol_syntax(&SymbolSyntaxParams::of(id))?;
        assert_eq!(result.warnings, service.revisions.warnings());
        assert!(matches!(
            result.warnings.as_slice(),
            [ReadWarning::StaleIndex { .. }]
        ));
        Ok(())
    }

    #[test]
    fn hit_location_answers_exactly_one_address_for_every_location_kind() -> TestResult {
        let path = rift_core::ProjectPath::new("src/lib.rs")?;
        for kind in [
            None,
            Some(rift_protocol::read::SourceLocationKind::Project),
            Some(rift_protocol::read::SourceLocationKind::Dependency),
            Some(rift_protocol::read::SourceLocationKind::Stdlib),
            Some(rift_protocol::read::SourceLocationKind::External),
        ] {
            let (project, unit) = super::hit_location(kind, &path);
            assert!(
                project.is_some() != unit.is_some(),
                "exactly one of path and unit per hit: kind={kind:?}, path={project:?}, unit={unit:?}"
            );
        }
        let (project, unit) = super::hit_location(
            Some(rift_protocol::read::SourceLocationKind::Project),
            &path,
        );
        assert_eq!(project.map(|p| p.0), Some("src/lib.rs".to_owned()));
        assert_eq!(unit, None);
        let (project, unit) = super::hit_location(
            Some(rift_protocol::read::SourceLocationKind::Dependency),
            &path,
        );
        assert_eq!(project, None);
        assert!(
            unit.is_some(),
            "a dependency hit re-addresses through the source catalog"
        );
        Ok(())
    }

    #[test]
    fn symbol_lookup_hit_names_the_declaration_range_and_carries_no_source() -> TestResult {
        let (directory, service) = fixture()?;
        let params: SymbolLookupParams = serde_json::from_value(json!({ "name": "signal" }))?;
        let value = serde_json::to_value(service.lookup_symbol(&params)?)?;
        let hit = &value["hits"][0];
        assert!(
            hit.get("source").is_none() && hit.get("syntax_element").is_none(),
            "a hit carries no source and no syntax element identity: {hit:#}"
        );
        assert_eq!(hit["path"], json!("src/lib.rs"));
        assert!(
            declared_text(directory.path(), hit)?.contains("fn signal"),
            "the range must name the declaration's bytes: {value:#}"
        );
        Ok(())
    }

    /// The wire carries the tree revision whole, `<origin>.<serial>`: the `stale_index`
    /// comparison and a pinned read compare the same string.
    #[test]
    fn workspace_revision_reaches_the_wire_whole() -> TestResult {
        let (_directory, service) = fixture()?;
        let full = service.index().tree_revision();
        assert_eq!(service.tree_revision(), full);
        assert!(rift_protocol::revision::is_tree_revision(&full), "{full}");
        Ok(())
    }

    /// Equal index and capture revisions warn nothing: the answer's index covers the tree
    /// the read captured.
    #[test]
    fn captured_revisions_matching_digests_carry_no_warnings() {
        let digest = "aaaaaaaaaaaaaaaa.1".to_owned();
        let revisions = super::CapturedRevisions {
            tree_revision: digest.clone(),
            index_tree_revision: digest,
        };
        assert_eq!(revisions.warnings(), Vec::new());
    }

    /// A lagging index emits one `stale_index` warning carrying both wire digests, so the
    /// caller sees which two trees disagree.
    #[test]
    fn captured_revisions_lagging_index_emits_stale_index_with_both_digests() -> TestResult {
        let revisions = super::CapturedRevisions {
            tree_revision: "aaaaaaaaaaaaaaaa.2".to_owned(),
            index_tree_revision: "aaaaaaaaaaaaaaaa.1".to_owned(),
        };
        let warnings = serde_json::to_value(revisions.warnings())?;
        assert_eq!(warnings.as_array().map(Vec::len), Some(1));
        let warning = &warnings[0];
        assert_eq!(warning["code"], json!("stale_index"));
        assert_eq!(warning["index_tree_revision"], json!("aaaaaaaaaaaaaaaa.1"));
        assert_eq!(
            warning["captured_tree_revision"],
            json!("aaaaaaaaaaaaaaaa.2")
        );
        let detail = warning["detail"].as_str().ok_or("detail must be prose")?;
        assert!(
            detail.contains("aaaaaaaaaaaaaaaa.1") && detail.contains("aaaaaaaaaaaaaaaa.2"),
            "the detail must state both revisions: {detail}"
        );
        Ok(())
    }

    #[test]
    fn symbol_read_returns_normalized_identity_and_omits_the_common_origin() -> TestResult {
        let (directory, service) = fixture()?;
        let params: SymbolLookupParams = serde_json::from_value(json!({"name": "Beacon"}))?;
        let value = serde_json::to_value(service.lookup_symbol(&params)?)?;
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
        assert_eq!(
            value["pagination"],
            json!({"page": 1, "pages": 1, "max_results": 10, "total": 3})
        );
        Ok(())
    }

    /// `helper` is exact, `helper_alpha` is a name prefix, and `cafe_helper` is a qualified-
    /// name substring - the order `SymbolLookupParams.name`'s own doc states: "An exact symbol
    /// name ranks first, then prefix matches, then qualified-name substrings."
    #[test]
    fn symbol_lookup_ranks_exact_then_prefix_then_substring() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::create_dir(directory.path().join("src"))?;
        fs::write(
            directory.path().join("src/lib.rs"),
            "pub fn helper() {}\npub fn helper_alpha() {}\npub fn cafe_helper() {}\n",
        )?;
        let service = ReadService::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;
        let params: SymbolLookupParams =
            serde_json::from_value(json!({"name": "helper", "max_results": 10}))?;
        let result = service.lookup_symbol(&params)?;
        let names: Vec<&str> = result
            .hits
            .iter()
            .map(|hit| hit.symbol.name.as_str())
            .collect();
        assert_eq!(names, ["helper", "helper_alpha", "cafe_helper"]);
        Ok(())
    }

    /// Pins the serialized symbol and syntax element shape: the document's generic
    /// kind, contribution, visibility, and container fields must serve the exact
    /// bytes the per-kind helpers served before them.
    #[test]
    fn symbol_and_syntax_element_wire_shape_is_unchanged() -> TestResult {
        let (_directory, service) = fixture()?;
        let params: SymbolLookupParams = serde_json::from_value(json!({"name": "signal"}))?;
        let value = serde_json::to_value(service.lookup_symbol(&params)?)?;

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
        assert_eq!(
            item.index, 0,
            "the contribution's item syntax element comes first"
        );
        let contribution = item
            .contribution
            .as_ref()
            .ok_or("the item belongs to a contribution")?;
        assert_eq!(contribution.unit, item.unit);
        assert_eq!(contribution.range, item.range);

        let top_level: SymbolLookupParams = serde_json::from_value(json!({"name": "Beacon"}))?;
        let top_value = serde_json::to_value(service.lookup_symbol(&top_level)?)?;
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

    /// `projection` left `SymbolSyntaxParams`'s served fields; a request naming it is refused as an
    /// unknown field, not accepted and silently ignored.
    #[test]
    fn contributions_rejects_projection_as_an_unknown_field() {
        let result: Result<SymbolSyntaxParams, _> = serde_json::from_value(json!({
            "path": "src/lib.rs",
            "position": 0,
            "projection": "rift://projection/my-feature-one"
        }));
        assert!(
            result.is_err(),
            "a withdrawn projection field must fail deserialization"
        );
    }

    #[test]
    fn symbol_history_on_an_unversioned_workspace_is_a_history_fault() -> TestResult {
        let (_directory, service) = fixture()?;
        let mut params: SymbolLookupParams = serde_json::from_value(json!({"name": "Beacon"}))?;
        params.include.history = true;
        let error = service
            .lookup_symbol(&params)
            .expect_err("a workspace without a repository cannot serve history");
        assert_eq!(error.slug(), errors::history::unversioned::SLUG);
        Ok(())
    }

    #[test]
    fn symbol_history_with_the_provider_disabled_is_unsupported() -> TestResult {
        let directory = committed_fixture()?;
        let service = ReadService::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            HistoryConfiguration {
                enabled: false,
                ..HistoryConfiguration::default()
            },
        )?;
        let mut params: SymbolLookupParams = serde_json::from_value(json!({"name": "beacon"}))?;
        params.include.history = true;
        let error = service
            .lookup_symbol(&params)
            .expect_err("a disabled history provider must refuse");
        assert_eq!(error.slug(), errors::server::read_unsupported::SLUG);
        assert!(error.context().any(|(key, value)| {
            key == "capability" && value == "symbol history (providers.history disabled)"
        }));
        Ok(())
    }

    /// One symbol changed four ways across four commits: introduced, body
    /// grown, signature widened, decorated. The timeline lists them newest
    /// first with the classifier's kinds.
    fn timeline_fixture() -> TestResult<TempDir> {
        let directory = tempfile::tempdir()?;
        rift_history::fixture::init(directory.path());
        fs::write(
            directory.path().join("Cargo.toml"),
            "[package]\nname = \"beacon\"\nversion = \"1.0.0\"\n",
        )?;
        fs::create_dir(directory.path().join("src"))?;
        fs::write(directory.path().join("src/lib.rs"), "pub fn beacon() {}\n")?;
        rift_history::fixture::commit_all(directory.path(), "introduce beacon");
        fs::write(
            directory.path().join("src/lib.rs"),
            "pub fn beacon() { let _shift = 1; }\n",
        )?;
        rift_history::fixture::commit_all(directory.path(), "grow beacon body");
        fs::write(
            directory.path().join("src/lib.rs"),
            "pub fn beacon() -> u8 { 7 }\n",
        )?;
        rift_history::fixture::commit_all(directory.path(), "widen beacon signature");
        fs::write(
            directory.path().join("src/lib.rs"),
            "#[inline]\npub fn beacon() -> u8 { 7 }\n",
        )?;
        rift_history::fixture::commit_all(directory.path(), "decorate beacon");
        Ok(directory)
    }

    /// Each wire history edge as its `edge` tag, followed by its `change` when it has one.
    fn edge_labels(edges: &[serde_json::Value]) -> Vec<String> {
        edges
            .iter()
            .map(|edge| {
                let tag = edge["edge"].as_str().unwrap_or_default();
                match edge["change"].as_str() {
                    Some(change) => format!("{tag} {change}"),
                    None => tag.to_owned(),
                }
            })
            .collect()
    }

    #[test]
    fn symbol_history_lists_the_committed_timeline_newest_first() -> TestResult {
        let directory = timeline_fixture()?;
        let service = ReadService::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;
        let params: SymbolLookupParams =
            serde_json::from_value(json!({"name": "beacon", "include": {"history": true}}))?;
        let value = serde_json::to_value(service.lookup_symbol(&params)?)?;
        let history = &value["hits"][0]["history"];
        assert_eq!(
            history["symbol"],
            json!(local_identity("rust", &["beacon", "beacon"]))
        );
        let edges = history["edges"]
            .as_array()
            .ok_or("history must carry edges")?;
        let kinds = edge_labels(edges);
        assert_eq!(
            kinds,
            [
                "changed_in decorators_changed",
                "changed_in signature_changed",
                "changed_in body_changed",
                "introduced_in"
            ]
        );
        let summaries: Vec<&str> = edges
            .iter()
            .filter_map(|edge| edge["commit"]["summary"].as_str())
            .collect();
        assert_eq!(
            summaries,
            [
                "decorate beacon",
                "widen beacon signature",
                "grow beacon body",
                "introduce beacon"
            ]
        );
        for edge in edges {
            let commit = &edge["commit"];
            assert_eq!(commit["path"], json!("src/lib.rs"));
            assert_eq!(commit["timestamp"], json!("2026-01-01T00:00:00+00:00"));
            assert_eq!(
                commit["revision"]
                    .as_str()
                    .and_then(|revision| revision.strip_prefix("rift://revision/git/"))
                    .map(str::len),
                Some(40),
                "a commit edge names the full hex commit id as a git revision"
            );
        }
        Ok(())
    }

    #[test]
    fn symbol_history_revision_read_starts_at_the_addressed_commit() -> TestResult {
        let directory = timeline_fixture()?;
        rift_history::fixture::git(directory.path(), &["tag", "grown", "main~2"]);
        let service = revision_service(directory.path(), "grown")?;
        let params: SymbolLookupParams =
            serde_json::from_value(json!({"name": "beacon", "include": {"history": true}}))?;
        let value = serde_json::to_value(service.lookup_symbol(&params)?)?;
        let edges = value["hits"][0]["history"]["edges"]
            .as_array()
            .ok_or("history must carry edges")?;
        assert_eq!(
            edge_labels(edges),
            ["changed_in body_changed", "introduced_in"],
            "the walk starts at the addressed commit, not the branch head"
        );
        Ok(())
    }

    #[test]
    fn symbol_history_stays_off_the_wire_without_the_request_flag() -> TestResult {
        let directory = timeline_fixture()?;
        let service = ReadService::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;
        let params: SymbolLookupParams = serde_json::from_value(json!({"name": "beacon"}))?;
        let value = serde_json::to_value(service.lookup_symbol(&params)?)?;
        assert!(
            value["hits"][0].get("history").is_none(),
            "an unrequested timeline never rides a hit"
        );
        Ok(())
    }

    /// `include: ["history"]` carries the timeline and nothing of the declaration's source.
    #[test]
    fn symbol_lookup_include_history_carries_history_without_source() -> TestResult {
        let directory = timeline_fixture()?;
        let service = ReadService::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;
        let params: SymbolLookupParams =
            serde_json::from_value(json!({"name": "beacon", "include": {"history": true}}))?;
        let value = serde_json::to_value(service.lookup_symbol(&params)?)?;
        let hit = &value["hits"][0];
        assert!(
            !hit["history"].is_null(),
            "include: [\"history\"] must carry history: {hit:#}"
        );
        assert!(
            hit.get("source").is_none() && hit.get("syntax_element").is_none(),
            "a hit carries no source and no syntax element identity: {hit:#}"
        );
        Ok(())
    }

    /// An omitted `include` serves exactly what `[]` serves: neither history nor source.
    #[test]
    fn symbol_lookup_include_omitted_matches_empty() -> TestResult {
        let (_directory, service) = fixture()?;
        let omitted: SymbolLookupParams = serde_json::from_value(json!({"name": "beacon"}))?;
        let empty: SymbolLookupParams =
            serde_json::from_value(json!({"name": "beacon", "include": {}}))?;
        let omitted = serde_json::to_value(service.lookup_symbol(&omitted)?)?;
        let empty = serde_json::to_value(service.lookup_symbol(&empty)?)?;
        assert_eq!(omitted, empty, "an omitted include answers as include: []");
        let hit = &empty["hits"][0];
        assert!(
            hit.get("source").is_none() && hit.get("history").is_none(),
            "an empty include serves neither source nor history: {hit:#}"
        );
        Ok(())
    }

    /// One read service over `directory` under `visibility`, the shape every
    /// `kinds` classification test builds.
    fn contributions_service(
        directory: &std::path::Path,
        visibility: &SourceVisibility,
    ) -> Result<ReadService, super::RiftError> {
        let limits = WorkspaceIndexLimits::default();
        let inclusion = rift_core::TextFileInclusion::default();
        ReadService::build(
            directory,
            limits,
            visibility,
            &inclusion,
            HistoryConfiguration::default(),
        )
    }

    #[test]
    fn symbol_lookup_over_a_workspace_with_an_invalid_utf8_file_still_warns_and_serves_others()
    -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::create_dir(directory.path().join("src"))?;
        fs::write(directory.path().join("src/lib.rs"), "pub struct Beacon;\n")?;
        fs::write(directory.path().join("src/invalid.rs"), [0xff])?;
        let service = contributions_service(directory.path(), &SourceVisibility::default())?;

        let params: SymbolLookupParams = serde_json::from_value(json!({"name": "Beacon"}))?;
        let result = service.lookup_symbol(&params)?;
        assert_eq!(
            result.hits.len(),
            1,
            "the valid file's declaration is still found"
        );
        let invalid_path = rift_core::ProjectPath::new("src/invalid.rs")?;
        assert!(
            result.warnings.contains(&ReadWarning::SourceUnavailable {
                unit: Some(file_id(&invalid_path)),
                detail: "src/invalid.rs holds bytes that are not valid UTF-8, so the file is \
                         absent from the index"
                    .to_owned(),
            }),
            "the lookup's answer names the skipped file too: {:?}",
            result.warnings
        );
        Ok(())
    }

    /// Nine files the index leaves out produce eight `source_unavailable` warnings in
    /// project-path order and one more counting the rest; eight produce eight alone.
    #[test]
    fn source_warnings_are_bounded_per_answer_with_one_counting_the_rest() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub struct Beacon;\n")?;
        for index in 0..=SOURCE_WARNINGS_MAX {
            fs::write(directory.path().join(format!("invalid-{index}.rs")), [0xff])?;
        }
        let service = contributions_service(directory.path(), &SourceVisibility::default())?;
        let params: SymbolLookupParams = serde_json::from_value(json!({"name": "Beacon"}))?;
        let result = service.lookup_symbol(&params)?;
        assert_eq!(result.hits.len(), 1);
        assert_eq!(result.warnings.len(), SOURCE_WARNINGS_MAX + 1);
        let named: Vec<&str> = result
            .warnings
            .iter()
            .filter_map(|warning| match warning {
                ReadWarning::SourceUnavailable {
                    unit: Some(unit), ..
                } => Some(unit.0.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(named.len(), SOURCE_WARNINGS_MAX);
        assert!(
            named.windows(2).all(|pair| pair[0] < pair[1]),
            "the named files come in project-path order: {named:?}"
        );
        assert_eq!(
            result.warnings.last(),
            Some(&ReadWarning::SourceUnavailable {
                unit: None,
                detail: "1 more files are absent from the index; rift server logs records them"
                    .to_owned(),
            })
        );

        let past_the_bound = format!("invalid-{SOURCE_WARNINGS_MAX}.rs");
        fs::remove_file(directory.path().join(past_the_bound))?;
        let service = contributions_service(directory.path(), &SourceVisibility::default())?;
        let result = service.lookup_symbol(&params)?;
        assert_eq!(result.warnings.len(), SOURCE_WARNINGS_MAX);
        assert!(
            result.warnings.iter().all(|warning| matches!(
                warning,
                ReadWarning::SourceUnavailable { unit: Some(_), .. }
            )),
            "exactly the bound leaves no count warning: {:?}",
            result.warnings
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

    /// `scope` is served again: every member parses under its `snake_case` spelling.
    #[test]
    fn symbol_lookup_accepts_scope_values() -> TestResult {
        for (spelling, scope) in [
            ("local", SearchScope::Local),
            ("global", SearchScope::Global),
            ("all", SearchScope::All),
        ] {
            let params: SymbolLookupParams =
                serde_json::from_value(json!({"name": "Beacon", "scope": spelling}))?;
            assert_eq!(params.scope, scope, "scope {spelling}");
        }
        Ok(())
    }

    #[test]
    fn symbol_lookup_scope_defaults_to_local() -> TestResult {
        let params: SymbolLookupParams = serde_json::from_value(json!({"name": "Beacon"}))?;
        assert_eq!(params.scope, SearchScope::Local);
        Ok(())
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
    fn raw_four_byte_names_answer_physical_reads_without_canonical_identity() -> TestResult {
        let retained = "𐐀".repeat(3000);
        let unavailable = "𐐀".repeat(4097);
        let source = format!(
            "/// Retained declaration.\npub fn {retained}() -> u8 {{ 1 }}\n\
             /// Unavailable declaration.\npub fn {unavailable}() -> u8 {{ 2 }}\n\
             pub fn finish() {{}}\n"
        );
        let (_directory, service) = project_fixture(&source)?;
        let request = serde_json::from_value(json!({"name": retained}))?;
        let result = service.lookup_symbol(&request)?;
        assert_eq!(result.hits.len(), 1);
        let hit = &result.hits[0];
        assert_eq!(hit.symbol.name, retained);
        assert!(hit.symbol.fqdn.is_none());
        assert_eq!(hit.path, Some(ProjectPath("src/lib.rs".to_owned())));
        let declared = usize::try_from(hit.range.start)?..usize::try_from(hit.range.end)?;
        assert!(
            source
                .get(declared)
                .is_some_and(|declared| declared.contains(&retained))
        );
        assert!(!hit.symbol.signatures.is_empty());
        assert!(!hit.symbol.documentation.is_empty());
        assert!(result.warnings.iter().any(|warning| matches!(
            warning,
            ReadWarning::ObjectUnavailable(object)
                if object.qualified_name == unavailable && object.bound == 4096
        )));
        assert!(
            !result
                .warnings
                .iter()
                .any(|warning| matches!(warning, ReadWarning::SymbolNotFound { .. }))
        );
        let raw_address = format!(
            "rift://symbol/local/~/rust/beacon#{}",
            rift_core::encode_path(&retained),
        );
        let refused = rift_protocol::identity::SymbolFqdn::new(
            rift_protocol::identity::SymbolNamespace::Local,
            &Language::from_identity_segment("rust")?,
            &rift_protocol::identity::SymbolPath::declaration(
                vec!["beacon".into()],
                vec![retained],
            ),
        );
        assert!(refused.is_err());
        assert!(
            serde_json::from_value::<rift_protocol::symbol_read::ExactSymbolParams>(
                json!({"fqdn": raw_address})
            )
            .is_err()
        );
        let neighbor =
            service.lookup_symbol(&serde_json::from_value(json!({"name": "finish"}))?)?;
        assert_eq!(neighbor.hits.len(), 1);
        assert!(neighbor.hits[0].symbol.fqdn.is_some());
        let symbol = &neighbor.hits[0].symbol;
        let mut edge = json!({
            "from": symbol.fqdn,
            "to": symbol.fqdn,
            "kind": symbol.kind,
            "kinds": ["calls"],
            "providers": ["static"], "derivation": "syntax"
        });
        assert!(serde_json::from_value::<rift_protocol::read::Edge>(edge.clone()).is_ok());
        edge["to"] = json!(raw_address);
        assert!(serde_json::from_value::<rift_protocol::read::Edge>(edge).is_err());
        Ok(())
    }

    /// One project holding `pub fn beacon` alone.
    fn beacon_fixture() -> TestResult<(TempDir, ReadService)> {
        project_fixture("pub fn beacon() {}\n")
    }

    fn scoped(name: &str, scope: &str) -> TestResult<SymbolLookupParams> {
        let request = json!({"name": name, "scope": scope, "max_results": 10});
        Ok(serde_json::from_value(request)?)
    }

    /// An omitted `scope` answers the project index alone, by path, and no dependency
    /// warning rides.
    #[test]
    fn symbol_lookup_default_scope_answers_the_project_alone() -> TestResult {
        let (_directory, service) = beacon_fixture()?;
        let params: SymbolLookupParams = serde_json::from_value(json!({"name": "beacon"}))?;
        let result = service.lookup_symbol(&params)?;

        assert_eq!(result.hits.len(), 1);
        assert_eq!(
            result.hits[0].path,
            Some(ProjectPath("src/lib.rs".to_owned()))
        );
        assert_eq!(result.hits[0].unit, None);
        assert!(
            result.warnings.is_empty(),
            "the project scope carries no dependency warning: {:?}",
            result.warnings
        );
        Ok(())
    }

    /// Package facts come from the global index, so the snapshot answers a `global`
    /// lookup with no hit and an `all` lookup with the project's own, and neither
    /// carries a package warning of its own: the global route adds those.
    #[test]
    fn symbol_lookup_global_scope_answers_no_project_hit_and_all_answers_the_project() -> TestResult
    {
        let (_directory, service) = beacon_fixture()?;

        let global = service.lookup_symbol(&scoped("beacon", "global")?)?;
        let all = service.lookup_symbol(&scoped("beacon", "all")?)?;

        assert!(global.hits.is_empty(), "{global:?}");
        assert_eq!(global.pagination, Pagination::new(1, 10, 0));
        assert_eq!(
            global.warnings,
            vec![ReadWarning::SymbolNotFound {
                name: "beacon".to_owned(),
                alternatives: Vec::new(),
                detail: None,
            }]
        );
        assert_eq!(all.hits.len(), 1);
        assert_eq!(all.hits[0].path, Some(ProjectPath("src/lib.rs".to_owned())));
        assert!(all.warnings.is_empty(), "{:?}", all.warnings);
        Ok(())
    }

    #[test]
    fn symbol_lookup_rev_with_a_global_scope_refuses_naming_scope() -> TestResult {
        let (_directory, service) = beacon_fixture()?;
        for scope in ["global", "all"] {
            let params: SymbolLookupParams = serde_json::from_value(
                json!({"name": "beacon", "scope": scope, "revision": "rift://revision/git/main"}),
            )?;

            let error = service
                .lookup_symbol(&params)
                .expect_err("rev pairs with the project scope alone");

            assert!(
                (error.slug() == rift_error::errors::server::read_invalid::SLUG),
                "scope {scope}: {error}"
            );
            assert_eq!(error.slug(), errors::server::read_invalid::SLUG);
        }
        Ok(())
    }

    /// One name lookup request, `arguments` laid over `name: "beacon"`.
    fn lookup(arguments: &serde_json::Value) -> TestResult<SymbolLookupParams> {
        let mut request = json!({"name": "beacon"});
        for (key, value) in arguments.as_object().ok_or("arguments are an object")? {
            request[key] = value.clone();
        }
        Ok(serde_json::from_value(request)?)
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

    /// A `local` read consults no package, so `packages` beside it, spelled or omitted,
    /// refuses naming the field.
    #[test]
    fn symbol_lookup_packages_beside_the_local_scope_refuses_naming_packages() -> TestResult {
        let (_directory, service) = beacon_fixture()?;
        let packages = json!([{"manager": "cargo", "name": "serde"}]);
        for request in [
            json!({"packages": packages}),
            json!({"packages": packages, "scope": "local"}),
        ] {
            let error = service
                .lookup_symbol(&lookup(&request)?)
                .expect_err("a local read names no package");
            assert_eq!(
                packages_violation(&error),
                Some("the local scope reads the project alone".to_owned()),
                "{request}: {error}"
            );
            assert_eq!(error.slug(), errors::server::read_invalid::SLUG);
        }
        Ok(())
    }

    /// Package facts follow the current tree alone, so `packages` beside `rev` refuses
    /// naming the field, whatever the scope.
    #[test]
    fn symbol_lookup_packages_beside_rev_refuses_naming_packages() -> TestResult {
        let (_directory, service) = beacon_fixture()?;
        for scope in ["local", "global", "all"] {
            let request = json!({
                "scope": scope,
                "revision": "rift://revision/git/main",
                "packages": [{"manager": "cargo", "name": "serde", "version": "1.0.228"}]
            });
            let error = service
                .lookup_symbol(&lookup(&request)?)
                .expect_err("a revision read names no package");
            assert_eq!(
                packages_violation(&error),
                Some("package facts are served for the current tree alone".to_owned()),
                "scope {scope}: {error}"
            );
        }
        Ok(())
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
        let digests = |paths: &[(&str, &[u8])]| {
            rift_index::WorkspaceDigests::new(paths.iter().map(|(path, bytes)| {
                (
                    rift_core::ProjectPath::new(*path).expect("fixture path"),
                    rift_index::FileDigest::of(bytes),
                )
            }))
        };
        let before: &[u8] =
            b"[package]\nname = \"beacon\"\nversion = \"1.0.0\"\n[lib]\npath = \"src/lib.rs\"\n";
        let after: &[u8] =
            b"[package]\nname = \"beacon\"\nversion = \"1.0.1\"\n[lib]\npath = \"src/lib.rs\"\n";
        let tool: &[u8] = b"print('probe')\n";
        fs::write(directory.path().join("Cargo.toml"), after)?;
        fs::write(directory.path().join("tool.py"), tool)?;

        let rebuilt = pending.rebuilt(&rift_index::PathChanges::between(
            &digests(&[("Cargo.toml", before)]),
            &digests(&[("Cargo.toml", after), ("tool.py", tool)]),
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
        let digests = |paths: &[(&str, &[u8])]| {
            rift_index::WorkspaceDigests::new(paths.iter().map(|(path, bytes)| {
                (
                    rift_core::ProjectPath::new(*path).expect("fixture path"),
                    rift_index::FileDigest::of(bytes),
                )
            }))
        };
        let source: &[u8] = b"pub fn beacon() {}\n";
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
        let rebuilt = |before: &[(&str, &[u8])], after: &[(&str, &[u8])]| {
            pending.rebuilt(&rift_index::PathChanges::between(
                &digests(before),
                &digests(after),
            ))
        };

        for (case, before, after, keeps) in [
            (
                "a source edit",
                &[("src/lib.rs", source)][..],
                &[("src/lib.rs", edited)][..],
                true,
            ),
            (
                "a further Rust file",
                &[][..],
                &[("src/other.rs", other)][..],
                true,
            ),
            (
                "a manifest edit",
                &[("Cargo.toml", source)][..],
                &[("Cargo.toml", manifest)][..],
                false,
            ),
            (
                "a lockfile",
                &[][..],
                &[("Cargo.lock", lockfile)][..],
                false,
            ),
            (
                "a registry setting",
                &[][..],
                &[(".npmrc", registry)][..],
                false,
            ),
            (
                "a first Python path",
                &[][..],
                &[("tool.py", tool)][..],
                false,
            ),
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
        let removed = rebuilt(&[("src/lib.rs", source)], &[])?;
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
        let digests = |paths: &[(&str, &[u8])]| {
            rift_index::WorkspaceDigests::new(paths.iter().map(|(path, bytes)| {
                (
                    rift_core::ProjectPath::new(*path).expect("fixture path"),
                    rift_index::FileDigest::of(bytes),
                )
            }))
        };
        let source_before: &[u8] = b"pub fn beacon() {}\n";
        let source_after: &[u8] = b"pub fn beacon() {}\npub fn signal() {}\n";
        fs::write(directory.path().join("src/lib.rs"), source_after)?;
        let source_edit = unavailable.rebuilt(&rift_index::PathChanges::between(
            &digests(&[("src/lib.rs", source_before)]),
            &digests(&[("src/lib.rs", source_after)]),
        ))?;
        assert!(
            Arc::ptr_eq(&source_edit.context, &unavailable.context),
            "a source edit keeps the unavailable context"
        );

        for (input, before, after) in [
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
                &digests(&[(input, before)]),
                &digests(&[(input, after)]),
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
        assert_eq!(shared.workspace_digests(), pending.workspace_digests());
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
            rift_protocol::read::Digest("00000000".to_owned()),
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

    /// Every internal `SourceLocation` variant maps to its wire `SourceLocationKind`.
    #[test]
    fn wire_source_location_kind_maps_every_internal_variant() {
        let package = || rift_protocol::read::PackageIdentity {
            manager: "cargo".to_owned(),
            registry: "crates.io".to_owned(),
            name: "beacon-core".to_owned(),
            version: "0.1.0".to_owned(),
        };
        let cases = [
            (
                rift_core::SourceLocation::Project { package: None },
                rift_protocol::read::SourceLocationKind::Project,
            ),
            (
                rift_core::SourceLocation::Dependency { package: package() },
                rift_protocol::read::SourceLocationKind::Dependency,
            ),
            (
                rift_core::SourceLocation::Stdlib { runtime: None },
                rift_protocol::read::SourceLocationKind::Stdlib,
            ),
            (
                rift_core::SourceLocation::External {},
                rift_protocol::read::SourceLocationKind::External,
            ),
        ];
        for (internal, wire) in cases {
            assert_eq!(super::wire_source_location_kind(&internal), wire);
        }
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

    /// An edit that moves a contribution's bytes preserves its syntax preorder positions.
    #[test]
    fn an_edit_in_one_declaration_leaves_another_declarations_indexes() -> TestResult {
        let (_before_directory, before) = service_over(NESTED_SOURCE)?;
        let edited = NESTED_SOURCE.replace("        1\n", "        let one = 1;\n        one\n");
        let (_after_directory, after) = service_over(&edited)?;
        let address = |syntax_element: &rift_protocol::read::SyntaxElement| {
            (
                syntax_element.kind.0.clone(),
                syntax_element.index,
                syntax_element.parent,
            )
        };
        let dim_before = before.symbol_syntax(&SymbolSyntaxParams::of(
            SymbolFqdn::parse(&(local_identity("rust", &["beacon", "dim"])))
                .expect("canonical symbol FQDN"),
        ))?;
        let dim_after = after.symbol_syntax(&SymbolSyntaxParams::of(dim_before.fqdn.clone()))?;
        assert_eq!(dim_before.fqdn, dim_after.fqdn);
        assert_ne!(dim_before.revision, dim_after.revision);
        assert_eq!(
            dim_before.declarations[0]
                .syntax
                .iter()
                .map(address)
                .collect::<Vec<_>>(),
            dim_after.declarations[0]
                .syntax
                .iter()
                .map(address)
                .collect::<Vec<_>>(),
            "the edit inside `light` preserves `dim`'s syntax preorder"
        );
        assert_ne!(
            dim_before.declarations[0].span, dim_after.declarations[0].span,
            "the edit moved the contribution's bytes"
        );
        for (page, source) in [(&dim_before, NESTED_SOURCE), (&dim_after, edited.as_str())] {
            let contribution = &page.declarations[0];
            let span = &contribution.span;
            assert_eq!(span.unit.as_str(), "rift://source/project/src/lib.rs");
            let range = usize::try_from(span.range.start)?..usize::try_from(span.range.end)?;
            assert_eq!(&source[range], "pub fn dim() {}");
            assert!(
                contribution
                    .syntax
                    .iter()
                    .all(|element| element.contribution.as_ref() == Some(span))
            );
        }
        Ok(())
    }

    /// A declaration's item syntax element spans the declaration without the attached documentation
    /// and attributes the declaration's own range covers.
    #[test]
    fn a_documented_declaration_names_its_item_syntax_element() -> TestResult {
        let (directory, service) = documented_fixture()?;
        let params: SymbolLookupParams = serde_json::from_value(json!({"name": "Beacon"}))?;
        let value = serde_json::to_value(service.lookup_symbol(&params)?)?;
        let hit = &value["hits"][0];
        let item = item_syntax_element(&service, hit)?;
        assert_eq!(item.index, 0);
        let contribution = item
            .contribution
            .as_ref()
            .ok_or("the item belongs to a contribution")?;
        assert_eq!(contribution.unit, item.unit);
        assert_eq!(contribution.range, item.range);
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
        let params: SymbolLookupParams = serde_json::from_value(json!({"name": "Route"}))?;
        let value = serde_json::to_value(service.lookup_symbol(&params)?)?;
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

    /// One name declared in two languages; the `language` filter narrows the
    /// hits and the pagination counts the filtered set.
    #[test]
    fn symbol_lookup_language_filter_narrows_the_hits() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::create_dir(directory.path().join("src"))?;
        fs::write(directory.path().join("src/lib.rs"), "pub fn beacon() {}\n")?;
        fs::write(
            directory.path().join("src/beacon.ts"),
            "export function beacon() {}\n",
        )?;
        let service = ReadService::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;
        let unfiltered: SymbolLookupParams = serde_json::from_value(json!({"name": "beacon"}))?;
        assert_eq!(service.lookup_symbol(&unfiltered)?.hits.len(), 2);
        let filtered: SymbolLookupParams =
            serde_json::from_value(json!({"name": "beacon", "language": "rust"}))?;
        let result = service.lookup_symbol(&filtered)?;
        let value = serde_json::to_value(&result)?;
        assert_eq!(result.hits.len(), 1);
        assert_eq!(value["hits"][0]["symbol"]["language"], json!("rust"));
        assert_eq!(
            value["pagination"],
            json!({"page": 1, "pages": 1, "max_results": 10, "total": 1})
        );
        let dialect_filtered: SymbolLookupParams = serde_json::from_value(json!({
            "name": "beacon",
            "language": "typescript:tsx"
        }))?;
        assert!(
            service.lookup_symbol(&dialect_filtered)?.hits.is_empty(),
            "a dialect-stated filter must not select the dialect-free typescript document"
        );
        Ok(())
    }

    /// A filter without a dialect selects every dialect of its name.
    #[test]
    fn symbol_lookup_language_filter_without_a_dialect_selects_every_dialect() -> TestResult {
        let (_directory, service) = multi_language_fixture()?;
        let params: SymbolLookupParams = serde_json::from_value(json!({
            "name": "App",
            "language": "typescript"
        }))?;
        let value = serde_json::to_value(service.lookup_symbol(&params)?)?;
        assert_eq!(
            value["hits"][0]["symbol"]["language"],
            json!("typescript:tsx")
        );
        Ok(())
    }

    /// One TypeScript declaration introduced and then body-edited across two
    /// commits; the timeline classifies both through the typescript provider.
    #[test]
    fn typescript_symbol_history_lists_the_committed_timeline() -> TestResult {
        let directory = tempfile::tempdir()?;
        captured_typescript_package(directory.path())?;
        rift_history::fixture::init(directory.path());
        fs::create_dir(directory.path().join("src"))?;
        fs::write(
            directory.path().join("src/routes.ts"),
            "export function lookup(route: string): string {\n  return route;\n}\n",
        )?;
        rift_history::fixture::commit_all(directory.path(), "introduce lookup");
        fs::write(
            directory.path().join("src/routes.ts"),
            "export function lookup(route: string): string {\n  return route + \"/v2\";\n}\n",
        )?;
        rift_history::fixture::commit_all(directory.path(), "grow lookup body");
        let service = ReadService::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;
        let params: SymbolLookupParams =
            serde_json::from_value(json!({"name": "lookup", "include": {"history": true}}))?;
        let value = serde_json::to_value(service.lookup_symbol(&params)?)?;
        let history = &value["hits"][0]["history"];
        assert_eq!(
            history["symbol"],
            json!(local_identity("typescript", &["beacon", "lookup"]))
        );
        let edges = history["edges"]
            .as_array()
            .ok_or("history must carry edges")?;
        let kinds = edge_labels(edges);
        assert_eq!(kinds, ["changed_in body_changed", "introduced_in"]);
        let summaries: Vec<&str> = edges
            .iter()
            .filter_map(|edge| edge["commit"]["summary"].as_str())
            .collect();
        assert_eq!(summaries, ["grow lookup body", "introduce lookup"]);
        Ok(())
    }

    /// A markdown heading answers a name lookup like any declaration: the
    /// provider's kind word, empty kinds, physical path, and a range over
    /// the whole section.
    #[test]
    fn symbol_lookup_finds_a_markdown_heading_beside_other_languages() -> TestResult {
        let (directory, service) = multi_language_fixture()?;
        let params: SymbolLookupParams = serde_json::from_value(json!({"name": "Beacon Guide"}))?;
        let value = serde_json::to_value(service.lookup_symbol(&params)?)?;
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

    /// One heading introduced and then content-edited across two commits;
    /// the timeline retains both changes with the document identity.
    #[test]
    fn markdown_symbol_history_lists_the_committed_timeline() -> TestResult {
        let directory = tempfile::tempdir()?;
        rift_history::fixture::init(directory.path());
        let introduced = "# Install\n\nRun the beacon.\n";
        fs::write(directory.path().join("docs.md"), introduced)?;
        rift_history::fixture::commit_all(directory.path(), "introduce install guide");
        let grown = "# Install\n\nRun the beacon twice.\n";
        fs::write(directory.path().join("docs.md"), grown)?;
        rift_history::fixture::commit_all(directory.path(), "grow install guide");
        let limits = WorkspaceIndexLimits::default();
        let visibility = SourceVisibility::default();
        let inclusion = rift_core::TextFileInclusion::default();
        let history = HistoryConfiguration::default();
        let service =
            ReadService::build(directory.path(), limits, &visibility, &inclusion, history)?;
        let request = json!({"name": "Install", "include": {"history": true}});
        let params: SymbolLookupParams = serde_json::from_value(request)?;
        let value = serde_json::to_value(service.lookup_symbol(&params)?)?;
        let hit = &value["hits"][0];
        let identity = local_identity("markdown", &["docs.md", "Install"]);
        assert_eq!(hit["symbol"]["fqdn"], json!(identity));
        assert_eq!(hit["history"]["symbol"], json!(identity));
        let edges = hit["history"]["edges"]
            .as_array()
            .ok_or("history edges required")?;
        assert_eq!(
            edge_labels(edges),
            ["changed_in body_changed", "introduced_in"]
        );
        assert_eq!(hit["path"], json!("docs.md"));
        structural_changes(directory.path(), "docs.md", "Install")?;
        let repository = rift_history::Repository::open(directory.path())?;
        let start = repository.resolve("HEAD")?;
        let revisions = repository.path_revisions(&start, "docs.md", 2)?;
        let summaries = revisions
            .revisions()
            .iter()
            .filter_map(|revision| revision.summary())
            .collect::<Vec<_>>();
        assert_eq!(summaries, ["grow install guide", "introduce install guide"]);
        Ok(())
    }

    /// A JSON member answers a name lookup like any declaration: the
    /// provider's kind word, empty kinds, physical path, and a range over
    /// the whole pair.
    #[test]
    fn symbol_lookup_finds_a_json_member_beside_other_languages() -> TestResult {
        let (directory, service) = multi_language_fixture()?;
        let params: SymbolLookupParams =
            serde_json::from_value(json!({"name": "beacon settings"}))?;
        let value = serde_json::to_value(service.lookup_symbol(&params)?)?;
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

        let nested: SymbolLookupParams = serde_json::from_value(json!({
            "name": "port",
            "language": "json"
        }))?;
        let value = serde_json::to_value(service.lookup_symbol(&nested)?)?;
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
        let params: SymbolLookupParams =
            serde_json::from_value(json!({"name": "beacon pipeline"}))?;
        let value = serde_json::to_value(service.lookup_symbol(&params)?)?;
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

    /// One JSON member introduced and then value-edited across two commits;
    /// the timeline retains both changes with the document identity.
    #[test]
    fn json_symbol_history_lists_the_committed_timeline() -> TestResult {
        let directory = tempfile::tempdir()?;
        rift_history::fixture::init(directory.path());
        fs::write(
            directory.path().join("settings.json"),
            "{\"server\": {\"port\": 1}}\n",
        )?;
        rift_history::fixture::commit_all(directory.path(), "introduce settings");
        fs::write(
            directory.path().join("settings.json"),
            "{\"server\": {\"port\": 2}}\n",
        )?;
        rift_history::fixture::commit_all(directory.path(), "grow settings");
        let limits = WorkspaceIndexLimits::default();
        let visibility = SourceVisibility::default();
        let inclusion = rift_core::TextFileInclusion::default();
        let history = HistoryConfiguration::default();
        let service =
            ReadService::build(directory.path(), limits, &visibility, &inclusion, history)?;
        let request = json!({"name": "server", "include": {"history": true}});
        let params: SymbolLookupParams = serde_json::from_value(request)?;
        let value = serde_json::to_value(service.lookup_symbol(&params)?)?;
        let hit = &value["hits"][0];
        let identity = local_identity("json", &["settings.json", "server"]);
        assert_eq!(hit["symbol"]["fqdn"], json!(identity));
        assert_eq!(hit["history"]["symbol"], json!(identity));
        let edges = hit["history"]["edges"]
            .as_array()
            .ok_or("history edges required")?;
        assert_eq!(
            edge_labels(edges),
            ["changed_in body_changed", "introduced_in"]
        );
        assert_eq!(hit["path"], json!("settings.json"));
        structural_changes(directory.path(), "settings.json", "server")?;
        let repository = rift_history::Repository::open(directory.path())?;
        let start = repository.resolve("HEAD")?;
        let revisions = repository.path_revisions(&start, "settings.json", 2)?;
        let summaries = revisions
            .revisions()
            .iter()
            .filter_map(|revision| revision.summary())
            .collect::<Vec<_>>();
        assert_eq!(summaries, ["grow settings", "introduce settings"]);
        Ok(())
    }

    /// One YAML entry introduced and then value-edited across two commits
    /// in a `.yml` file; the timeline classifies both through the YAML
    /// provider with the document identity.
    #[test]
    fn yaml_symbol_history_lists_the_committed_timeline() -> TestResult {
        let directory = tempfile::tempdir()?;
        rift_history::fixture::init(directory.path());
        fs::write(directory.path().join("deploy.yml"), "retries: 3\n")?;
        rift_history::fixture::commit_all(directory.path(), "introduce deploy");
        fs::write(directory.path().join("deploy.yml"), "retries: 5\n")?;
        rift_history::fixture::commit_all(directory.path(), "grow deploy");
        let limits = WorkspaceIndexLimits::default();
        let visibility = SourceVisibility::default();
        let inclusion = rift_core::TextFileInclusion::default();
        let history = HistoryConfiguration::default();
        let service =
            ReadService::build(directory.path(), limits, &visibility, &inclusion, history)?;
        let request = json!({"name": "retries", "include": {"history": true}});
        let params: SymbolLookupParams = serde_json::from_value(request)?;
        let value = serde_json::to_value(service.lookup_symbol(&params)?)?;
        let hit = &value["hits"][0];
        let identity = local_identity("yaml", &["deploy.yml", "retries"]);
        assert_eq!(hit["symbol"]["fqdn"], json!(identity));
        assert_eq!(hit["history"]["symbol"], json!(identity));
        let edges = hit["history"]["edges"]
            .as_array()
            .ok_or("history edges required")?;
        assert_eq!(
            edge_labels(edges),
            ["changed_in body_changed", "introduced_in"]
        );
        assert_eq!(hit["path"], json!("deploy.yml"));
        structural_changes(directory.path(), "deploy.yml", "retries")?;
        let repository = rift_history::Repository::open(directory.path())?;
        let start = repository.resolve("HEAD")?;
        let revisions = repository.path_revisions(&start, "deploy.yml", 2)?;
        let summaries = revisions
            .revisions()
            .iter()
            .filter_map(|revision| revision.summary())
            .collect::<Vec<_>>();
        assert_eq!(summaries, ["grow deploy", "introduce deploy"]);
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

        let digests = service
            .visible_workspace_digests()
            .expect_err("a revision snapshot has no filesystem tree to digest");

        assert_eq!(digests.slug(), rift_error::errors::server::read_task::SLUG);
        assert!(digests.context().any(|(key, value)| {
            key == "operation" && value == "capture visible workspace digests"
        }));
        Ok(())
    }

    /// A revision snapshot has no filesystem tree to read changed paths from, so an
    /// incremental rebuild refuses before it reads one, naming the operation.
    #[test]
    fn a_revision_snapshot_refuses_an_incremental_rebuild() -> TestResult {
        let directory = committed_fixture()?;
        let service = revision_service(directory.path(), "main")?;
        let path = rift_core::ProjectPath::new("src/lib.rs")?;
        let edited = rift_index::FileDigest::of(b"pub fn beacon() -> u8 {\n    7\n}\n");
        let before = rift_index::WorkspaceDigests::new([]);
        let after = rift_index::WorkspaceDigests::new([(path, edited)]);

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
        let params: SymbolLookupParams = serde_json::from_value(json!({"name": "beacon"}))?;
        let value = serde_json::to_value(service.lookup_symbol(&params)?)?;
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
        let params: SymbolLookupParams = serde_json::from_value(json!({"name": "beacon"}))?;

        for spelling in ["HEAD~2", "HEAD^^", "main^1~1"] {
            let service = revision_service(directory.path(), spelling)?;
            assert_eq!(
                service.revision(),
                Some(&RevisionId(first.clone())),
                "{spelling}"
            );
            let value = serde_json::to_value(service.lookup_symbol(&params)?)?;
            assert_eq!(
                item_syntax_element(&service, &value["hits"][0])?.source,
                "pub fn beacon() {}",
                "{spelling}"
            );
        }
        Ok(())
    }

    /// A committed file the syntax provider refuses under its depth bound is left out of
    /// the revision index the way the workspace scan leaves it out, so `symbols` at
    /// the revision still answers from the file beside it. A bound left the file out, so
    /// the answer carries nothing for it (D37) while the revision index keeps the omission.
    #[test]
    fn revision_read_leaves_out_a_file_past_a_syntax_bound_and_serves_the_rest() -> TestResult {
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
        let params: SymbolLookupParams = serde_json::from_value(
            json!({"name": "beacon", "revision": "rift://revision/git/HEAD"}),
        )?;
        let result = service.lookup_symbol(&params)?;
        assert_eq!(
            result.hits.len(),
            1,
            "the committed declaration beside the refused file answers"
        );
        let deep_path = rift_core::ProjectPath::new("src/deep.rs")?;
        assert!(
            !result.warnings.iter().any(|warning| matches!(
                warning,
                ReadWarning::SourceUnavailable { unit: Some(unit), .. } if *unit == file_id(&deep_path)
            )),
            "the answer carries nothing for the refused file: {:?}",
            result.warnings
        );
        assert!(
            service.file_warning(&deep_path).is_some_and(
                |warning| warning.is_left_out_by_bound() && warning.reason().contains("depth")
            ),
            "the revision index keeps the omission and its bound"
        );
        Ok(())
    }

    #[test]
    fn revision_tree_digest_differs_from_the_drifted_working_tree() -> TestResult {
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
            "drifted bytes must produce a different tree digest"
        );
        assert_eq!(
            working.revision(),
            None,
            "a working-tree read serves no resolved commit"
        );
        Ok(())
    }

    /// Each service answers at the point it captured: a git snapshot at the commit its
    /// reference resolved to, a working-tree service at its tree digest, and a request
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
        let reference = Revision::parse("rift://revision/git/main")?;
        at_head.accept_revision(Some(&reference))?;
        at_head.accept_revision(Some(&commit))?;
        working.accept_revision(Some(&tree))?;
        working.accept_revision(None)?;
        let release = Revision::parse("rift://revision/cargo/demo@1.0.0")?;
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

    #[test]
    fn symbol_lookup_pages_walk_the_full_match_set_without_overlap() -> TestResult {
        let (_directory, service) = fixture()?;
        let first: SymbolLookupParams =
            serde_json::from_value(json!({"name": "Beacon", "max_results": 1}))?;
        let first_value = serde_json::to_value(service.lookup_symbol(&first)?)?;
        assert_eq!(
            first_value["pagination"],
            json!({"page": 1, "pages": 3, "max_results": 1, "total": 3})
        );
        let second: SymbolLookupParams =
            serde_json::from_value(json!({"name": "Beacon", "max_results": 1, "page": 2}))?;
        let second_value = serde_json::to_value(service.lookup_symbol(&second)?)?;
        assert_eq!(
            second_value["pagination"],
            json!({"page": 2, "pages": 3, "max_results": 1, "total": 3})
        );
        assert_eq!(second_value["hits"].as_array().map(Vec::len), Some(1));
        assert_ne!(
            first_value["hits"][0]["range"], second_value["hits"][0]["range"],
            "consecutive pages must serve distinct declarations"
        );
        assert_eq!(
            first_value["hits"][0]["symbol"]["fqdn"], second_value["hits"][0]["symbol"]["fqdn"],
            "the type declaration and its implementation are contributions of one symbol"
        );
        let third: SymbolLookupParams =
            serde_json::from_value(json!({"name": "Beacon", "max_results": 1, "page": 3}))?;
        let third_value = serde_json::to_value(service.lookup_symbol(&third)?)?;
        assert_eq!(third_value["hits"][0]["symbol"]["name"], "signal");
        Ok(())
    }

    #[test]
    fn symbol_lookup_page_past_the_end_is_empty_with_the_true_page_count() -> TestResult {
        let (_directory, service) = fixture()?;
        let params: SymbolLookupParams =
            serde_json::from_value(json!({"name": "Beacon", "max_results": 1, "page": 40}))?;
        let value = serde_json::to_value(service.lookup_symbol(&params)?)?;
        assert_eq!(value["hits"], json!([]));
        assert_eq!(
            value["pagination"],
            json!({"page": 40, "pages": 3, "max_results": 1, "total": 3})
        );
        Ok(())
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

    /// Each index's match set is collected up to `results_max`; a set that reached it warns
    /// `results_truncated` naming the bound, and `pages` counts only what fit.
    #[test]
    fn symbol_lookup_at_the_result_bound_warns_results_truncated() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::create_dir(directory.path().join("src"))?;
        fs::write(
            directory.path().join("src/lib.rs"),
            "pub struct Beacon;\nimpl Beacon { pub fn signal(&self) {} }\n",
        )?;
        let service = ReadService::build(
            directory.path(),
            WorkspaceIndexLimits::new(10, 4_096, 8_192, 8, 1)?,
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;
        let params: SymbolLookupParams =
            serde_json::from_value(json!({"name": "Beacon", "max_results": 5}))?;
        let value = serde_json::to_value(service.lookup_symbol(&params)?)?;
        assert_eq!(value["hits"].as_array().map(Vec::len), Some(1));
        assert_eq!(
            value["pagination"],
            json!({"page": 1, "pages": 1, "max_results": 5, "total": 1})
        );
        assert!(
            value["warnings"].as_array().is_some_and(|warnings| {
                warnings.contains(&json!({ "code": "results_truncated", "results_max": 1 }))
            }),
            "{value:#}"
        );
        Ok(())
    }

    /// A match set under `results_max` carries no `results_truncated` warning.
    #[test]
    fn symbol_lookup_under_the_result_bound_carries_no_results_truncated_warning() -> TestResult {
        let (_directory, service) = fixture()?;
        let params: SymbolLookupParams = serde_json::from_value(json!({"name": "Beacon"}))?;
        let result = service.lookup_symbol(&params)?;
        assert!(
            !result
                .warnings
                .iter()
                .any(|warning| matches!(warning, ReadWarning::ResultsTruncated { .. })),
            "{:?}",
            result.warnings
        );
        Ok(())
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

    /// `projection` left `SymbolLookupParams`'s served fields; a request naming it is refused as
    /// an unknown field, not accepted and silently ignored - whether or not `rev` rides
    /// alongside it.
    #[test]
    fn symbol_lookup_rejects_projection_as_an_unknown_field() {
        let cases = [
            json!({"name": "Beacon", "projection": "rift://projection/my-feature-one"}),
            json!({
                "name": "Beacon",
                "revision": "rift://revision/git/main",
                "projection": "rift://projection/my-feature-one"
            }),
        ];
        for case in cases {
            let result: Result<SymbolLookupParams, _> = serde_json::from_value(case.clone());
            assert!(
                result.is_err(),
                "a withdrawn projection field must fail deserialization: {case}"
            );
        }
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
                    rift_core::SourceUnitId::parse("rift://source/rift.sources.project/src/lib.rs")
                        .expect("source unit"),
                    rift_core::SourceRange::new(0, 8).expect("range"),
                ))
                .identity_anchor(
                    rift_protocol::identity::SymbolFqdn::parse(identity).expect("identity"),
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
        let limits = rift_provider::PublicationLimits::default();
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
            limits,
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
            limits,
        )
        .expect("binding publication");
        let set = rift_provider::PublicationSet::empty(limits)
            .replaced(syntax)
            .and_then(|set| set.replaced(binding))
            .expect("publications");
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
            baseline_capture.is_current(),
            "racy setup preserves file contents"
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
            baseline_capture.is_current(),
            "old-mtime setup preserves file contents"
        );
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
            baseline_capture.is_current(),
            "commit preserves capture contents"
        );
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
        };
        let scope = SearchScope::ProfileLocal {
            name: "docs".to_owned(),
        };
        let typescript = Language::from_identity_segment("typescript").expect("language identity");
        assert_eq!(
            super::map_recommendation(recommendation(LspRecommendationStatus::Missing {
                program: "typescript-language-server".to_owned(),
                install: install.to_owned(),
                commands: commands.clone(),
                scope: scope.clone(),
            })),
            Some(MapRecommendation {
                language: typescript.clone(),
                root: "docs".to_owned(),
                install: Some(install.to_owned()),
                commands: commands.clone(),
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
