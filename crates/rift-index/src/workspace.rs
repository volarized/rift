use rift_core::FileState;
mod committed;
mod denied_place;
mod ignore_rules;
mod layers;
mod names;
mod overlay;
mod release;
mod revision;
mod symbol_view;
mod walk;
mod widen;
pub use committed::EarlierTree;
use ignore_rules::{compiled_gitignore, ignore_files, project_rules};
pub use layers::GraphLayer;
pub use names::composed_below;
use names::{is_representable, is_served, served_path};
pub use overlay::WorkspaceBase;
#[cfg(any(test, feature = "fixtures"))]
pub use overlay::objects_assembled;
use overlay::{DeclarationsUnder, IndexLayer, LayeredMap, RecordObjects};
pub use revision::WorkspaceRevision;
use revision::read_in_turn;
pub(crate) use revision::{BuildRead, IndexLineage, ReadProof};
pub use symbol_view::WorkspaceSymbolView;
pub(crate) use symbol_view::module_identity;

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use rayon::prelude::{
    IntoParallelIterator, IntoParallelRefIterator, ParallelIterator, ParallelSlice,
};

use ignore::gitignore::Gitignore;
use ignore::{DirEntry, Match, Walk, WalkBuilder};
pub use rift_analysis::IndexedFile;
use rift_analysis::documentation::{DocumentationCollection, DocumentationLayer};
use rift_core::constants::{
    VCS_IGNORE_FILE, WORKSPACE_BYTES_MAX_DEFAULT, WORKSPACE_CONFIGURATION_FILE,
    WORKSPACE_FILES_MAX_DEFAULT,
};
use rift_core::{
    CompositionId, FileIdentity, FileStat, LanguageFileSelections, PortableSymbolFacts,
    ProjectPath, ProviderId, SourceVisibility, TextFileInclusion,
};
use rift_error::{ErrorSlug, RiftError, ctx, errors};
use rift_protocol::configuration::{LargeFileStrategy, SyntaxConfiguration};
use rift_protocol::documentation::{
    DocumentationBlock, DocumentationContentIdentity, DocumentationSourceIdentity,
    DocumentationWarning,
};
use rift_protocol::identity::SymbolAddress;
use rift_protocol::identity::SymbolNamespace;
use rift_protocol::language::ShippedLanguage;
use rift_protocol::read::Language;
use rift_protocol::search::FORCE_INCLUDE_FIELD;
use rift_protocol::source::{SOURCE_FILES_FIELD, SOURCE_WORKSPACE_SIZE_FIELD};
use rift_provider::{
    AssembledSymbol, Component, CompositionBuilder, NormalizedGraph, ProviderComposition,
};
use rift_ranking::{
    DocumentFields, DocumentIdentity, DocumentKind, DocumentLocation, IdentifierMatch,
    IdentifierMatcher, IdentifierRanking, IndexDocument, ParsedQuery, RankingInput,
    SearchableField, identifier_terms,
};
use rift_syntax::{
    ByteRange, SyntaxDocument, SyntaxLimits, SyntaxMatch, SyntaxProvider, SyntaxSource,
    SyntaxSymbol, registry,
};
use walk::{projected_walk, selected_walk};

use crate::LocatedSyntax;
#[cfg(test)]
use crate::capture::StatusChangeTime;
#[cfg(windows)]
use crate::capture::recheck_denied_capture;
use crate::capture::{
    CaptureBoundary, CaptureProof, CaptureSelection, CapturedPath, DiscoveryInputs, HeldRecord,
    LastCapture, MovedFolder, RootIdentity, SelectionInputs, Verdict, WalkedFolders,
    after_catalog_read, capture_io_error, capture_path, closed_folder, closed_on_disk,
    in_closed_folder, open_capture_file, path_was_removed, read_denied, root_identity,
};

use crate::change_set::{FileKey, FileRecord, PathChange, PathChanges, WorkspaceFileKeys};
use crate::chunk::text_chunks;
use crate::content_cache::WorkspaceContentCache;
use crate::documentation::{
    AcceptedDeclarations, AttachmentSelection, DeclarationFiles, HeldNotebook, NotebookFiles,
};
use crate::held_trees::{HELD_AHEAD_FILE_BYTES_MAX, HELD_FILE_BYTES_MIN};
use crate::language::{ClassifiedPath, WorkspaceLanguagePolicy};
use crate::lexical::LexicalSource;
use crate::semantic::{BuiltSemantics, WorkspaceSemantics};
use rift_analysis::{DocumentationSelection, ForceIncludeReach, PathMatcher, PathVerdict};

#[derive(Debug)]
pub(crate) struct WorkspaceFiles;
#[derive(Debug)]
pub(crate) struct RustFacts;
#[derive(Debug)]
pub(crate) struct ReadIndex;

/// Direct-workspace scan and result bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::struct_field_names)]
pub struct WorkspaceIndexLimits {
    files_max: usize,
    file_bytes_max: usize,
    workspace_bytes_max: usize,
    directory_depth_max: usize,
    syntax: SyntaxLimits,
    large_files: LargeFileStrategy,
}

impl WorkspaceIndexLimits {
    /// Constructs positive direct-workspace bounds.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when any bound is zero.
    pub fn new(
        files_max: usize,
        file_bytes_max: usize,
        workspace_bytes_max: usize,
        directory_depth_max: usize,
    ) -> Result<Self, RiftError> {
        Self {
            files_max,
            file_bytes_max,
            workspace_bytes_max,
            directory_depth_max,
            syntax: SyntaxLimits::default(),
            large_files: LargeFileStrategy::default(),
        }
        .validated()
    }

    /// Refuses any bound that is zero, so no build runs under a bound it cannot meet.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when any bound is zero.
    fn validated(self) -> Result<Self, RiftError> {
        for bound in self.bounds() {
            positive_bound(bound)?;
        }
        Ok(self)
    }

    const fn bounds(self) -> [usize; 4] {
        [
            self.files_max,
            self.file_bytes_max,
            self.workspace_bytes_max,
            self.directory_depth_max,
        ]
    }

    /// The same per-file, depth, and result bounds under the `[source]` table's own
    /// `files` and `workspace_size`.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when either bound is zero.
    pub fn with_workspace_bounds(
        self,
        files_max: usize,
        workspace_bytes_max: usize,
    ) -> Result<Self, RiftError> {
        Self {
            files_max,
            workspace_bytes_max,
            ..self
        }
        .validated()
    }

    /// Sets directory scan depth.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the depth is zero.
    pub fn with_read_bounds(self, directory_depth_max: usize) -> Result<Self, RiftError> {
        Self {
            directory_depth_max,
            ..self
        }
        .validated()
    }

    /// Returns maximum source files accepted per index.
    #[must_use]
    pub const fn files_max(self) -> usize {
        self.files_max
    }

    /// Returns maximum bytes accepted for one source file.
    #[must_use]
    pub const fn file_bytes_max(self) -> usize {
        self.file_bytes_max
    }

    /// Returns maximum directory depth an index reaches below the root.
    pub(crate) const fn directory_depth_max(self) -> usize {
        self.directory_depth_max
    }

    /// Returns maximum aggregate source bytes accepted per index.
    pub(crate) const fn workspace_bytes_max(self) -> usize {
        self.workspace_bytes_max
    }

    /// Parses every source under `syntax`; the per-file byte bound follows its source bound
    /// under the large-file strategy these bounds carry, as [`Self::with_large_files`]
    /// states.
    #[must_use]
    pub const fn with_syntax(self, syntax: SyntaxLimits) -> Self {
        Self { syntax, ..self }.with_large_files(self.large_files)
    }

    /// Parses every source under a `[providers.syntax]` table's bounds, as
    /// [`Self::with_syntax`] does.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the table states a zero bound.
    pub fn with_syntax_configuration(
        self,
        configuration: &SyntaxConfiguration,
    ) -> Result<Self, RiftError> {
        let syntax = SyntaxLimits::from_configuration(configuration)
            .map_err(|error| errors::index::workspace_zero_limit().cause(error).error())?;
        Ok(self.with_syntax(syntax))
    }

    /// Syntax bounds every source parses under.
    #[must_use]
    pub const fn syntax(self) -> SyntaxLimits {
        self.syntax
    }

    /// The per-file byte bound `[search.text] large_files` sets: under `split`, the default,
    /// a file is held as text up to the workspace byte bound whatever its size, and one past
    /// the syntax source bound is held unparsed; under `skip` a file past the syntax source
    /// bound is left out, as the provider cannot parse it. [`Self::with_syntax`] keeps the
    /// strategy and derives the bound again from the new source bound.
    #[must_use]
    pub const fn with_large_files(self, strategy: LargeFileStrategy) -> Self {
        let parsed = self.syntax.source_bytes_max();
        let file_bytes_max = match strategy {
            LargeFileStrategy::Split if self.workspace_bytes_max > parsed => {
                self.workspace_bytes_max
            }
            LargeFileStrategy::Split | LargeFileStrategy::Skip => parsed,
        };
        Self {
            file_bytes_max,
            large_files: strategy,
            ..self
        }
    }
}

impl WorkspaceIndexLimits {
    pub(super) fn validate_result_limit(limit: usize) -> Result<(), RiftError> {
        if limit == 0 {
            return errors::index::workspace_result_limit()
                .field("results")
                .observed(limit as u64)
                .maximum(usize::MAX as u64)
                .fail();
        }
        Ok(())
    }
}

impl Default for WorkspaceIndexLimits {
    /// The served defaults: `[source]` and `[providers.syntax]` at their defaults, and the
    /// per-file byte bound the default `[search.text] large_files`, `split`, sets.
    fn default() -> Self {
        Self {
            files_max: WORKSPACE_FILES_MAX_DEFAULT,
            file_bytes_max: registry::file_bytes_max_default(),
            workspace_bytes_max: WORKSPACE_BYTES_MAX_DEFAULT,
            directory_depth_max: usize::try_from(
                rift_protocol::source::SOURCE_DIRECTORY_DEPTH_DEFAULT,
            )
            .unwrap_or(usize::MAX),
            syntax: SyntaxLimits::default(),
            large_files: LargeFileStrategy::default(),
        }
        .with_large_files(LargeFileStrategy::default())
    }
}

/// What an index of a commit holds of the documentation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotDocumentation {
    /// The pages, the blocks declarations attach and the references they resolve.
    Collected,
    /// Nothing, for reads that ask for none, as those of symbols, edges and flows. No search
    /// reads such an index, and no build takes it as its base or its previous index.
    LeftOut,
}

impl SnapshotDocumentation {
    /// Whether an index that holds this answers a read that asks for `wanted`.
    #[must_use]
    pub fn serves(self, wanted: Self) -> bool {
        self == Self::Collected || self == wanted
    }
}

/// The documentation and notebooks of `previous` a build may reuse.
fn reusable_documentation(
    previous: Option<&WorkspaceIndex>,
) -> Option<(&DocumentationCollection, &NotebookFiles)> {
    previous.map(|index| (&*index.documentation, index.notebooks.own()))
}

/// Whether the source of `block` is a project file `shadowed` names.
fn block_is_shadowed(block: &DocumentationBlock, shadowed: &BTreeSet<ProjectPath>) -> bool {
    source_is_shadowed(&block.source, shadowed)
}

/// Whether `source` is a project file `shadowed` names.
fn source_is_shadowed(
    source: &DocumentationContentIdentity,
    shadowed: &BTreeSet<ProjectPath>,
) -> bool {
    matches!(&source.source,
        DocumentationSourceIdentity::Project { path } if shadowed.contains(path.0.as_str()))
}

/// The ranking identity a symbol owns its attached documentation blocks under.
fn documentation_owner(symbol: &SymbolAddress) -> Result<DocumentIdentity, RiftError> {
    DocumentIdentity::new(symbol.as_str()).map_err(|error| {
        errors::analysis::documentation_identity_invalid()
            .field("block.symbol")
            .source(error)
            .error()
    })
}

/// The documentation selection the `[documentation]` table `inclusion` carries compiles
/// to, under the same `[source]` glob semantics every other index pattern matches with.
fn documentation_selection(
    inclusion: &TextFileInclusion,
) -> Result<DocumentationSelection, RiftError> {
    DocumentationSelection::new(inclusion.documentation())
}

/// One immutable visible UTF-8 file in the baseline content catalog.
///
/// A file over `[search.text].max_chunk` lands here whole. Search unit
/// derivation splits its content while keeping one file identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextSourceFile {
    path: ProjectPath,
    identity: Option<FileIdentity>,
    content: Arc<String>,
    file_key: FileKey,
    executable: bool,
    read: Option<ReadRecord>,
    capture_identity: Option<FileIdentity>,
}

/// What one build read of a working-tree file observed: the file's identity, the stat
/// the read saw, and whether the build's boundary proved that stat older than the read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReadRecord {
    pub(crate) identity: FileIdentity,
    pub(crate) stat: FileStat,
    /// Whether the stat names the bytes read: a stat its Git index entry proves under
    /// Git's racy rule, or one the build's boundary proved older than the read.
    pub(crate) proven: bool,
}

impl ReadRecord {
    /// A read keyed by the stat `stat`, which names no bytes: the next capture reads the
    /// file again.
    pub(crate) const fn unproven(stat: FileStat) -> Self {
        Self {
            identity: FileIdentity::Stat(stat),
            stat,
            proven: false,
        }
    }
}

impl TextSourceFile {
    /// A fixture source with the key of a captured file of its own.
    #[cfg(test)]
    pub(crate) fn from_content(path: ProjectPath, content: String) -> Self {
        let key = crate::test_capture(&content);
        Self::keyed(path, content, key, false, None, None, None)
    }

    /// One catalog file keyed by `identity`, which names its content without a read:
    /// a committed blob, or the stat a build read under.
    ///
    pub(crate) fn from_identity(
        captured_path: &Path,
        path: ProjectPath,
        content: String,
        identity: FileIdentity,
        executable: bool,
        read: Option<ReadRecord>,
    ) -> Self {
        let file_key = FileKey::captured(captured_path, identity);
        Self::keyed(
            path,
            content,
            file_key,
            executable,
            Some(identity),
            read,
            read.is_none_or(|record| record.proven).then_some(identity),
        )
    }

    fn keyed(
        path: ProjectPath,
        content: String,
        file_key: FileKey,
        executable: bool,
        identity: Option<FileIdentity>,
        read: Option<ReadRecord>,
        capture_identity: Option<FileIdentity>,
    ) -> Self {
        Self {
            path,
            identity,
            capture_identity,
            content: Arc::new(content),
            file_key,
            executable,
            read,
        }
    }

    /// One catalog file holding the `content` another index holds for the same bytes
    /// under `file identity`, so every fact keyed by it is shared. `read` is what this read saw.
    pub(crate) fn holding(
        path: ProjectPath,
        content: Arc<String>,
        file_key: FileKey,
        executable: bool,
        read: ReadRecord,
    ) -> Self {
        Self {
            path,
            content,
            file_key,
            executable,
            identity: Some(read.identity),
            read: Some(read),
            capture_identity: read.proven.then_some(read.identity),
        }
    }

    /// The same file under a new read of the same bytes: the identity key stays, so every
    /// fact keyed by it is shared, and the stat and executable bit this read observed are
    /// recorded.
    pub(crate) fn reread(&self, read: Option<ReadRecord>, executable: bool) -> Self {
        Self {
            executable,
            capture_identity: match read {
                Some(record) => record.proven.then_some(record.identity),
                None => self.capture_identity,
            },
            read,
            ..self.clone()
        }
    }

    /// What the build read observed, `None` for a file read from Git objects.
    pub(crate) const fn read_record(&self) -> Option<ReadRecord> {
        self.read
    }

    fn cache_identity(&self) -> Option<FileKey> {
        self.capture_identity.map(|_| self.file_key.clone())
    }

    /// The record a capture compares this file against.
    pub(crate) fn held(&self) -> HeldRecord<'_> {
        HeldRecord {
            read: self.read.as_ref(),
            state: self.file_key.file_state(self.executable),
            bytes: self.content.as_bytes(),
        }
    }

    /// Returns project-relative path.
    #[must_use]
    pub const fn path(&self) -> &ProjectPath {
        &self.path
    }

    /// Returns complete UTF-8 content.
    #[must_use]
    pub fn content(&self) -> &str {
        &self.content
    }

    pub(crate) const fn shared_content(&self) -> &Arc<String> {
        &self.content
    }

    /// Returns the identity key of the bytes this file was indexed from.
    #[must_use]
    pub const fn file_key(&self) -> &FileKey {
        &self.file_key
    }

    /// Returns the file's source under its identity key.
    #[must_use]
    pub fn syntax_source(&self) -> SyntaxSource<'_> {
        SyntaxSource {
            path: &self.path,
            text: &self.content,
            identity: Some(&self.file_key),
        }
    }

    /// Whether this file was executable when the catalog captured it.
    #[must_use]
    pub const fn executable(&self) -> bool {
        self.executable
    }
}

/// Symbol plus source file matched by read index.
///
/// `Eq` is not derived: `symbol` and `file` carry types that are not `Eq`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SymbolMatch<'a> {
    /// Containing file.
    pub file: &'a IndexedFile,
    /// Matched declaration.
    pub symbol: &'a SyntaxSymbol,
    /// Stable semantic match priority.
    pub rank: IdentifierMatch,
}

/// Normalized symbol fields required by read results.
#[derive(Debug, Clone, PartialEq)]
pub struct ReadableSymbol {
    assembled: AssembledSymbol,
    facts: PortableSymbolFacts,
}

impl ReadableSymbol {
    fn new(assembled: AssembledSymbol) -> Option<Self> {
        let facts = assembled.facts()?.clone();
        Some(Self { assembled, facts })
    }

    /// The readable symbol `semantics` assembles for one syntax-provider identity.
    pub(crate) fn assembled_by(semantics: &WorkspaceSemantics, identity: &str) -> Option<Self> {
        semantics.assembled(identity).and_then(Self::new)
    }

    /// Returns complete normalized assembly.
    #[must_use]
    pub const fn assembled(&self) -> &AssembledSymbol {
        &self.assembled
    }

    /// Returns established normalized symbol FQDN when available.
    #[must_use]
    pub const fn identity(&self) -> Option<&SymbolAddress> {
        self.assembled.identity()
    }

    /// Returns selected and combined portable facts.
    #[must_use]
    pub const fn facts(&self) -> &PortableSymbolFacts {
        &self.facts
    }

    /// Returns the read symbol carried by the normalized presentation.
    #[must_use]
    pub fn to_protocol_symbol(&self) -> rift_protocol::read::Symbol {
        self.assembled.to_protocol_symbol(&self.facts)
    }
}

#[derive(Debug)]
struct ReadableSymbolMissing {
    identity: String,
}

impl std::fmt::Display for ReadableSymbolMissing {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "normalized Contribution graph has no readable symbol for {}",
            self.identity
        )
    }
}

impl std::error::Error for ReadableSymbolMissing {}

/// Compiled source visibility used by filesystem event inclusion.
#[derive(Debug)]
pub struct WorkspaceSourcePolicy {
    selected_source: Option<PathBuf>,
    /// The first folder on the way to the selected source that this process may not look into.
    pub(crate) closed_folder: Option<crate::source_bytes::ClosedFolder>,
    /// Keeps the accepted directory identity alive while its path policy is used.
    source_root_identity: RootIdentity,
    root: PathBuf,
    watched_root: PathBuf,
    limits: WorkspaceIndexLimits,
    matcher: Arc<PathMatcher>,
    gitignore: Option<Arc<GitignoreChain>>,
    /// The ignore files on the way to the recorded files that other names led to, for a policy
    /// of [`Self::for_sources`], whose `gitignore` holds those of the requested paths.
    recorded_ignore_files: Mutex<Option<GitignoreChain>>,
    language: Arc<WorkspaceLanguagePolicy>,
}

/// The next serial assigned to a semantic admission in this process.
static NEXT_SEMANTIC_REVISION: AtomicU64 = AtomicU64::new(1);

impl WorkspaceSourcePolicy {
    /// The accepted root used by source access and visibility checks.
    #[must_use]
    pub fn source_root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn source_root_identity(&self) -> &RootIdentity {
        &self.source_root_identity
    }

    /// The bounds accepted with this source policy.
    #[must_use]
    pub fn source_limits(&self) -> WorkspaceIndexLimits {
        self.limits
    }

    /// Compiles path policy from accepted configuration and `.gitignore` files.
    ///
    /// Work is bounded by [`WorkspaceIndexLimits`].
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for invalid roots, patterns, ignore files,
    /// or configured-bound failures.
    pub fn build(
        root: &Path,
        limits: WorkspaceIndexLimits,
        visibility: &SourceVisibility,
        text_inclusion: &TextFileInclusion,
    ) -> Result<Self, RiftError> {
        Self::build_with_languages(
            root,
            limits,
            visibility,
            text_inclusion,
            &LanguageFileSelections::default(),
        )
    }

    /// Compiles access for one source path without walking unrelated directories.
    ///
    /// Only this path is visible. Ignore precedence uses the same compiler and checks as
    /// workspace scans, reading repository exclusions and the addressed path's ancestors.
    /// Work is bounded by the selected directory depth and ignore-file byte bounds.
    ///
    /// # Errors
    /// Refuses invalid paths, depth overflow, invalid configuration and unreadable ignore files.
    pub fn for_source(
        root: &Path,
        limits: WorkspaceIndexLimits,
        visibility: &SourceVisibility,
        text_inclusion: &TextFileInclusion,
        path: &str,
    ) -> Result<Self, RiftError> {
        let mut policy = Self::for_sources(root, limits, visibility, text_inclusion)?;
        policy.select_source(path)?;
        Ok(policy)
    }

    /// Compiles access for source paths named one after another by [`Self::select_source`],
    /// without walking directories. No source is visible before the first is selected.
    ///
    /// # Errors
    /// Refuses an invalid root or configuration, and unreadable repository exclusions or an
    /// unreadable ignore file of the root.
    pub fn for_sources(
        root: &Path,
        limits: WorkspaceIndexLimits,
        visibility: &SourceVisibility,
        text_inclusion: &TextFileInclusion,
    ) -> Result<Self, RiftError> {
        let selection = SourceVisibility::new(
            visibility.include().to_vec(),
            visibility.exclude().to_vec(),
            false,
        )
        .with_force_include(visibility.force_include().to_vec());
        let mut policy = Self::build(root, limits, &selection, text_inclusion)?;
        policy.gitignore = visibility
            .respect_gitignore()
            .then(|| GitignoreChain::for_root(&policy.root, limits))
            .transpose()?
            .map(Arc::new);
        policy.selected_source = Some(policy.root.clone());
        Ok(policy)
    }

    /// Makes `path` the one visible path of a policy that [`Self::for_sources`] compiled. Of the
    /// ignore files of its ancestors, those no earlier path needed are read, up to the first
    /// folder this process may not look into: [`Self::check_folders`] refuses that one. After an
    /// error no path is visible.
    ///
    /// # Errors
    /// Refuses an invalid path, depth overflow and unreadable ignore files.
    pub fn select_source(&mut self, path: &str) -> Result<(), RiftError> {
        self.selected_source = Some(self.root.clone());
        self.closed_folder = None;
        let selected = self.root.join(path);
        if !self.accepts(path) {
            return errors::server::read_source_unavailable()
                .path(rift_core::excerpt(path))
                .fail();
        }
        if ignored_name(path).is_some() {
            return Err(self.hidden_refusal(path));
        }
        // The ignore files inside another checkout say nothing about this workspace.
        let checkout = linked_worktree_above(&self.root, &selected);
        // Looked for before its ignore file, so that a folder opened meanwhile is not read without.
        let closed = crate::source_bytes::closed_folder(&self.root, path);
        if let Some(gitignore) = &mut self.gitignore {
            Arc::make_mut(gitignore).read_ancestors(checkout.unwrap_or(&selected), self.limits)?;
        }
        if checkout.is_some() {
            return Err(self.hidden_refusal(path));
        }
        // The rules for files, asked of the source, do not tell whether a folder is shown.
        self.closed_folder =
            closed.filter(|folder| folder.path != path || self.may_include_descendant(&selected));
        self.selected_source = Some(selected);
        Ok(())
    }

    /// Whether the root-relative `path` is well formed and within the accepted folder depth.
    fn accepts(&self, path: &str) -> bool {
        rift_protocol::identity::source_unit_path_is_valid(path)
            && path.matches('/').count() <= self.limits.directory_depth_max()
    }

    /// Compiles path policy with configured language entries.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for invalid roots, patterns, ignore files,
    /// or configured-bound failures.
    pub fn build_with_languages(
        root: &Path,
        limits: WorkspaceIndexLimits,
        visibility: &SourceVisibility,
        text_inclusion: &TextFileInclusion,
        languages: &LanguageFileSelections,
    ) -> Result<Self, RiftError> {
        Self::build_with_languages_cancellable(
            root,
            limits,
            visibility,
            text_inclusion,
            languages,
            &|| false,
        )
    }

    /// Compiles path policy, checking `cancelled` between ignore files.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for invalid roots, patterns, ignore files,
    /// configured-bound failures, or cancellation.
    pub fn build_with_languages_cancellable(
        root: &Path,
        limits: WorkspaceIndexLimits,
        visibility: &SourceVisibility,
        text_inclusion: &TextFileInclusion,
        languages: &LanguageFileSelections,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Self, RiftError> {
        WorkspacePathRules::default().policy(
            root,
            limits,
            visibility,
            (text_inclusion, languages),
            cancelled,
        )
    }

    fn verify_ignores(&self, cancelled: &(dyn Fn() -> bool + Sync)) -> Result<(), RiftError> {
        if self.selected_source.is_none()
            && let Some(chain) = &self.gitignore
        {
            chain.verify(self.limits, &self.matcher, cancelled)?;
        }
        Ok(())
    }

    fn from_rules(
        root: PathBuf,
        watched_root: PathBuf,
        source_root_identity: RootIdentity,
        limits: WorkspaceIndexLimits,
        rules: &SelectionRules,
    ) -> Self {
        Self {
            selected_source: None,
            closed_folder: None,
            source_root_identity,
            root,
            watched_root,
            limits,
            matcher: Arc::clone(&rules.matcher),
            gitignore: rules.ignore_chain.clone(),
            recorded_ignore_files: Mutex::new(None),
            language: Arc::clone(&rules.language),
        }
    }

    /// Whether `path` is visible to the workspace: above the hard floor, kept by the
    /// `[source]` policy, not excluded by the workspace's `.gitignore` chain, and of a name
    /// that a project path can spell.
    /// Visibility is what the change tools reach. Which lane an indexed path joins is a
    /// separate question the effective language table answers - see
    /// [`Self::language_for_path`].
    #[must_use]
    pub fn visible(&self, path: &Path) -> bool {
        let Some(path) = self.normalized_path(path) else {
            return false;
        };
        self.visible_normalized(path.as_ref())
    }

    /// The refusal of a read of the root-relative `path`, which this policy hides: the rule that
    /// hides it, or `read_not_found` when no rule names it.
    #[must_use]
    pub fn hidden_refusal(&self, path: &str) -> RiftError {
        let shown = rift_core::excerpt(path);
        self.hiding_rule(path).map_or_else(
            || errors::server::read_not_found().path(&shown).error(),
            |rule| {
                errors::server::read_source_excluded()
                    .path(&shown)
                    .reason(rule)
                    .error()
            },
        )
    }

    /// The rule that hides the root-relative `path`, read from the names in it, the
    /// configuration, the ignore files and the worktrees Git lists. `None` when none of them
    /// names it.
    fn hiding_rule(&self, path: &str) -> Option<String> {
        if let Some(name) = ignored_name(path) {
            return Some(format!("Rift reads no file or folder named `{name}`"));
        }
        if rift_core::composed(path).is_some() {
            return Some(
                "it is not in composed Unicode (NFC), the form in which answers print a path"
                    .to_owned(),
            );
        }
        let absolute = self.root.join(path);
        if let Some(name) = linked_worktree_above(&self.root, &absolute)
            .and_then(|checkout| self.listed_worktree(checkout))
        {
            let name = rift_core::excerpt(&name);
            return Some(format!(
                "it is in the worktree {name}; name that worktree instead"
            ));
        }
        let rule = match self.matcher.verdict(&absolute) {
            PathVerdict::Excluded => "an `exclude` pattern of `[source]` in rift.toml matches it",
            PathVerdict::NotIncluded => {
                "no `include` pattern of `[source]` in rift.toml matches it"
            }
            PathVerdict::ForceIncluded => return None,
            PathVerdict::Included => {
                let ignore_files = self.gitignore.as_ref()?;
                if !ignore_files.excludes(&absolute, false) {
                    return None;
                }
                "Git ignores it, by a rule in `.gitignore` or `.git/info/exclude`"
            }
        };
        Some(rule.to_owned())
    }

    /// The name of the linked worktree at `checkout`, when it is one of the worktrees of this
    /// repository that a context can name.
    fn listed_worktree(&self, checkout: &Path) -> Option<String> {
        rift_history::Repository::open(&self.root)
            .ok()?
            .worktrees()
            .ok()?
            .iter()
            .find(|worktree| worktree.root() == checkout)?
            .name()
            .map(str::to_owned)
    }

    /// Whether a request for the file recorded as the root-relative `path` is one this policy
    /// serves, by the ignore files of the folders on that path. A policy of
    /// [`Self::for_sources`] reads each of them once.
    ///
    /// # Errors
    /// Refuses unreadable ignore files.
    pub(crate) fn serves(&self, path: &str) -> Result<bool, RiftError> {
        let absolute = self.root.join(path);
        if !self.accepts(path) || !hard_floor_includes_path(&self.root, &absolute) {
            return Ok(false);
        }
        if self.gitignore.is_none() || self.selected_source.is_none() {
            let ignore_files = self.gitignore.as_deref();
            return Ok(selection_includes(&self.matcher, ignore_files, &absolute));
        }
        let mut held = self
            .recorded_ignore_files
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut ignore_files = match held.take() {
            Some(read) => read,
            None => GitignoreChain::for_root(&self.root, self.limits)?,
        };
        ignore_files.read_ancestors(&absolute, self.limits)?;
        let served = selection_includes(&self.matcher, Some(&ignore_files), &absolute);
        *held = Some(ignore_files);
        Ok(served)
    }

    /// Effective language entry matching one path after visibility accepts it.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when two language entries match.
    pub fn language_for_path(
        &self,
        path: &Path,
    ) -> Result<Option<&crate::EffectiveLanguage>, RiftError> {
        let Some(path) = self.normalized_path(path) else {
            return Ok(None);
        };
        if !self.visible_normalized(path.as_ref()) {
            return Ok(None);
        }
        self.language.language_for_path(path.as_ref())
    }

    /// Effective language entries and text selection used by this policy.
    #[must_use]
    pub fn language_policy(&self) -> &WorkspaceLanguagePolicy {
        &self.language
    }

    /// Returns every visible regular-file path in project-path order.
    ///
    /// Work is bounded by the configured file-count and directory-depth limits.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for discovery or configured-bound failures.
    pub fn visible_paths(&self) -> Result<Vec<ProjectPath>, RiftError> {
        self.visible_paths_cancellable(&|| false)
    }

    /// Lists visible regular files, checking cancellation during discovery.
    ///
    /// # Errors
    /// Returns discovery, configured-bound, or cancellation refusals.
    pub fn visible_paths_cancellable(
        &self,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Vec<ProjectPath>, RiftError> {
        let (paths, _) = self.walk_visible(cancelled)?;
        self.verify_ignores(cancelled)?;
        Ok(paths)
    }

    /// The paths of [`Self::visible_paths`], and the folders that this process has no permission
    /// to list and that can hold a visible file.
    ///
    /// # Errors
    /// Returns discovery or configured-bound refusals.
    pub fn visible_paths_and_closed_folders(
        &self,
    ) -> Result<(Vec<ProjectPath>, Vec<ProjectPath>), RiftError> {
        let walked = self.walk_visible(&|| false)?;
        self.verify_ignores(&|| false)?;
        Ok(walked)
    }

    fn walk_visible(
        &self,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<(Vec<ProjectPath>, Vec<ProjectPath>), RiftError> {
        check_cancelled(cancelled)?;
        let mut denied = BTreeSet::new();
        let builder = source_walk_builder(
            &self.root,
            self.limits.directory_depth_max,
            None,
            Some(Arc::clone(&self.matcher)),
            None,
        );
        let selected = projected_walk(
            &self.root,
            &builder,
            (self.limits.files_max, 0),
            &mut denied,
            cancelled,
            |entry| {
                let depth_max = self.limits.directory_depth_max;
                let Some(path) = walked_file(&self.root, entry, depth_max)? else {
                    return Ok(None);
                };
                let selected = self.visible_selection(&path) && is_served(&self.root, &path);
                Ok(selected.then_some(()))
            },
            |path, ()| project_path_below(&self.root, path),
        )?;
        let mut paths: Vec<_> = selected.into_iter().map(|(_, path)| path).collect();
        paths.sort();
        let closed = denied
            .iter()
            .map(|folder| served_path(&self.root, folder))
            .filter(|folder| self.may_include_descendant(folder) && is_served(&self.root, folder))
            .map(|folder| project_path_below(&self.root, &folder))
            .collect::<Result<Vec<_>, _>>()?;
        Ok((paths, closed))
    }

    /// One visible path's identity key within the configured file bound: its stat key,
    /// read from its metadata alone.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for metadata or read failures or a file crossing the
    /// configured bound.
    pub fn visible_key(&self, path: &Path) -> Result<Option<FileKey>, RiftError> {
        self.capture_file_state(path)
            .map(|state| state.map(|state| state.key().clone()))
    }

    /// The stat key of a visible file no record holds.
    fn unheld_key(&self, path: &Path, observed: FileStat) -> Result<Option<FileState>, RiftError> {
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(_) if path_was_removed(path) => return Ok(None),
            Err(error) => return Err(crate::capture::capture_io_error(path, error)),
        };
        let stat = FileStat::of(&metadata);
        if !metadata.is_file() || stat != observed {
            return errors::index::workspace_changed_during_capture()
                .path(path)
                .fail();
        }
        check_observed_file_length(path, stat.length, self.limits)?;
        Ok(Some(stat_key(path, stat)))
    }

    /// One visible path's identity key with its executable bit, within the file bound, as
    /// [`Self::visible_key`] keys it.
    ///
    /// # Errors
    /// Returns the metadata or bound failures of [`Self::visible_key`].
    pub fn visible_file_state(&self, path: &Path) -> Result<Option<FileState>, RiftError> {
        self.capture_file_state(path)
    }

    fn capture_file_state(&self, path: &Path) -> Result<Option<FileState>, RiftError> {
        match self.visible_stat(path)? {
            Some(stat) => self.unheld_key(path, stat),
            None => Ok(None),
        }
    }

    /// The paths among `paths` below a folder that is a link, which a whole scan never
    /// reaches. Work is one metadata read per folder, however many paths share it.
    #[must_use]
    pub fn paths_below_links<'paths>(
        &self,
        paths: impl IntoIterator<Item = &'paths ProjectPath>,
    ) -> BTreeSet<&'paths ProjectPath> {
        let mut folders = WalkedFolders::below(&self.root);
        paths
            .into_iter()
            .filter(|path| folders.link_above(&self.root.join(path.as_str())))
            .collect()
    }

    /// Whether an index built under this policy reads a visible file at `path`: a language or
    /// the text selection takes it.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when two language entries match `path`.
    pub fn selects(&self, path: &ProjectPath) -> Result<bool, RiftError> {
        let class = self.language.classifies(&self.root.join(path.as_str()))?;
        Ok(class.is_some())
    }

    /// The stat of one visible regular file within the file bound, or nothing for a path
    /// the policy hides, one gone from the disk, or a link, which a whole scan leaves out.
    pub(crate) fn visible_stat(&self, path: &Path) -> Result<Option<FileStat>, RiftError> {
        if !self.visible(path) {
            return Ok(None);
        }
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_symlink() => return Ok(None),
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return errors::index::workspace_filesystem()
                    .path(path)
                    .source(error)
                    .fail();
            }
        };
        if !metadata.is_file() {
            return errors::index::workspace_filesystem()
                .path(path)
                .source(std::io::Error::other("not a regular file"))
                .fail();
        }
        check_observed_file_length(path, metadata.len(), self.limits)?;
        Ok(Some(FileStat::of(&metadata)))
    }

    /// Captures every visible regular file's content file identity. A file the index leaves out
    /// under the per-file byte bound is absent from the capture, as it is from the index.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for a read that fails or a walk past the file count
    /// bound.
    pub fn visible_keys(&self) -> Result<WorkspaceFileKeys, RiftError> {
        self.visible_keys_cancellable(&|| false)
    }

    /// Captures the visible files' states, checking cancellation between files.
    ///
    /// # Errors
    /// Returns the same refusals as [`Self::visible_keys`], plus cancellation.
    pub fn visible_keys_cancellable(
        &self,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<WorkspaceFileKeys, RiftError> {
        self.capture_visible_keys(cancelled, |state| state.key().clone())
    }

    /// Captures visible file bytes and executable state, checking cancellation between files.
    /// # Errors
    /// Returns the same refusals as [`Self::visible_keys_cancellable`].
    pub fn visible_file_states_cancellable(
        &self,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<WorkspaceFileKeys<FileState>, RiftError> {
        self.capture_visible_keys(cancelled, |state| state)
    }

    fn capture_visible_keys<K: Clone>(
        &self,
        cancelled: &(dyn Fn() -> bool + Sync),
        project: impl Fn(FileState) -> K,
    ) -> Result<WorkspaceFileKeys<K>, RiftError> {
        let mut file_keys = Vec::new();
        for path in self.walk_visible(cancelled)?.0 {
            check_cancelled(cancelled)?;
            let absolute = self.root.join(path.as_str());
            match self.capture_file_state(&absolute) {
                Ok(Some(state)) => file_keys.push((path, project(state))),
                Ok(None) => {}
                Err(error) => match left_out_file(error, path.clone()) {
                    Ok(Some(_)) => {}
                    Ok(None) => unreachable!("recognized file refusal always names a warning"),
                    Err(error) => return error.fail(),
                },
            }
        }
        self.verify_ignores(cancelled)?;
        Ok(WorkspaceFileKeys::new(file_keys))
    }

    /// Whether both policies compiled the same repository ignore files and bytes.
    ///
    /// The caller separately compares accepted source and language configuration.
    #[must_use]
    pub fn same_inclusion_rules(&self, other: &Self) -> bool {
        self.root == other.root
            && self.selected_source == other.selected_source
            && self
                .gitignore
                .as_ref()
                .map(|chain| (chain.ignore_case, &chain.inputs))
                == other
                    .gitignore
                    .as_ref()
                    .map(|chain| (chain.ignore_case, &chain.inputs))
    }

    /// Carries the checks [`Self::visible`] and [`Self::includes`] share, against a path
    /// [`Self::normalized_path`] already resolved: above the hard floor, then the `[source]`
    /// globs in their own precedence, with the workspace's `.gitignore` chain deciding only
    /// what `force_include` did not already keep. Neither caller normalizes twice.
    fn visible_normalized(&self, path: &Path) -> bool {
        if self
            .selected_source
            .as_ref()
            .is_some_and(|selected| selected != path)
        {
            return false;
        }
        let above_hard_floor = hard_floor_includes_path(&self.root, path);
        if !above_hard_floor {
            return false;
        }
        self.visible_selection(path) && is_representable(&self.root, path)
    }

    /// Applies source selection to a path whose traversal already checked the hard floor.
    fn visible_selection(&self, path: &Path) -> bool {
        selection_includes(&self.matcher, self.gitignore.as_deref(), path)
    }

    /// Returns whether one directory can contain visible Rust source.
    #[must_use]
    pub fn may_include_descendant(&self, path: &Path) -> bool {
        let Some(path) = self.normalized_path(path) else {
            return false;
        };
        let path = path.as_ref();
        let above_hard_floor = hard_floor_includes_path(&self.root, path);
        if !above_hard_floor || !is_representable(&self.root, path) {
            return false;
        }
        if !self.matcher.may_include_descendant(path) {
            return false;
        }
        if self.matcher.force_include_reaches(path) {
            return true;
        }
        self.gitignore
            .as_ref()
            .is_none_or(|gitignore| !gitignore.excludes(path, true))
    }

    /// Maps one event path onto the project-relative path the index keys files by, or
    /// nothing when the path lies outside this policy's root.
    ///
    /// A watcher reports absolute paths and a change tool reports project-relative ones;
    /// both reach the index through this one normalization, so an event and a rebuild
    /// cannot key the same file two ways.
    #[must_use]
    pub fn project_path(&self, path: &Path) -> Option<ProjectPath> {
        let normalized = self.normalized_path(path)?;
        let relative = normalized.strip_prefix(&self.root).ok()?;
        relative_path(relative).ok()
    }

    /// Whether writing this file changes what the workspace includes, so a rebuild after
    /// it covers every visible file rather than that file alone.
    ///
    /// The workspace's own `rift.toml` selects the `[source]` policy and every
    /// `.gitignore` below the root narrows it, so neither is a file the index can reparse
    /// on its own. A `.gitignore` under a directory this policy already excludes decides
    /// nothing, because no file below it is indexed either way.
    #[must_use]
    pub fn decides_inclusion(&self, path: &Path) -> bool {
        if self.is_workspace_configuration(path) {
            return true;
        }
        let Some(normalized) = self.normalized_path(path) else {
            return false;
        };
        let normalized = normalized.as_ref();
        normalized.file_name() == Some(OsStr::new(VCS_IGNORE_FILE))
            && normalized
                .parent()
                .is_some_and(|parent| self.may_include_descendant(parent))
    }

    /// Whether `path` names this workspace's own `rift.toml`.
    ///
    /// The watcher reports a path in whatever spelling the platform hands it, and a
    /// macOS temporary root reaches the watcher through a symlink, so the comparison
    /// runs on the normalized form rather than on the bytes the event carried.
    #[must_use]
    pub fn is_workspace_configuration(&self, path: &Path) -> bool {
        self.normalized_path(path).is_some_and(|normalized| {
            normalized.as_ref() == self.root.join(WORKSPACE_CONFIGURATION_FILE)
        })
    }

    /// Maps watched spelling onto canonical root, in the spelling a project path has,
    /// without touching event path.
    fn normalized_path<'a>(&self, path: &'a Path) -> Option<Cow<'a, Path>> {
        if path.strip_prefix(&self.root).is_ok() {
            return Some(composed_below(&self.root, path));
        }
        let relative = path.strip_prefix(&self.watched_root).ok().or_else(|| {
            (!path.is_absolute() && !self.watched_root.is_absolute()).then_some(path)
        })?;
        let path = self.root.join(relative);
        Some(Cow::Owned(composed_below(&self.root, &path).into_owned()))
    }
}

/// One file the build left out of the index.
#[derive(Debug, Clone)]
pub enum WorkspaceIndexWarning {
    /// Captured package or component evidence could not resolve framework syntax.
    FrameworkContextUnresolved {
        /// Workspace-relative source path.
        path: ProjectPath,
        /// Framework whose interpretation is unresolved.
        framework: rift_protocol::read::SyntaxFramework,
        /// Missing or dynamic source evidence.
        detail: String,
    },
    /// File bytes are not valid UTF-8.
    InvalidUtf8Source {
        /// Workspace-relative path.
        path: ProjectPath,
        /// Registered failure details.
        error: Arc<RiftError>,
    },
    /// File bytes contain a NUL byte.
    BinarySource(ProjectPath),
    /// The file changed while the server read it.
    Rewritten(ProjectPath),
    /// This process has no permission to read the file.
    UnreadableSource(ProjectPath),
    /// This process has no permission to list the folder, so no file below it is read.
    UnreadableFolder(ProjectPath),
    /// File exceeds the configured per-file byte bound.
    FileTooLarge {
        /// Workspace-relative path.
        path: ProjectPath,
        /// Registered failure details.
        error: Arc<RiftError>,
    },
    /// The syntax provider refused the file under one of its bounds. The file stays in the
    /// index as text without declarations; see [`Self::holds_text`].
    SyntaxTooLarge {
        /// The file held as text.
        path: ProjectPath,
        /// Which bound the provider's refusal names.
        error: Arc<RiftError>,
    },
    /// The Contribution contract refused one of the file's declarations.
    Contribution {
        /// The file left out.
        path: ProjectPath,
        /// The Contribution field the refusal names.
        error: Arc<RiftError>,
    },
}

impl PartialEq for WorkspaceIndexWarning {
    fn eq(&self, other: &Self) -> bool {
        let same_error = |left: &Arc<RiftError>, right: &Arc<RiftError>| {
            left.slug() == right.slug()
                && left.detail() == right.detail()
                && left.context().collect::<Vec<_>>() == right.context().collect::<Vec<_>>()
        };
        match (self, other) {
            (
                Self::FrameworkContextUnresolved {
                    path: left,
                    framework: left_framework,
                    detail: left_detail,
                },
                Self::FrameworkContextUnresolved {
                    path: right,
                    framework: right_framework,
                    detail: right_detail,
                },
            ) => left == right && left_framework == right_framework && left_detail == right_detail,
            (
                Self::InvalidUtf8Source {
                    path: left_path,
                    error: left_error,
                },
                Self::InvalidUtf8Source {
                    path: right_path,
                    error: right_error,
                },
            )
            | (
                Self::FileTooLarge {
                    path: left_path,
                    error: left_error,
                },
                Self::FileTooLarge {
                    path: right_path,
                    error: right_error,
                },
            )
            | (
                Self::SyntaxTooLarge {
                    path: left_path,
                    error: left_error,
                },
                Self::SyntaxTooLarge {
                    path: right_path,
                    error: right_error,
                },
            )
            | (
                Self::Contribution {
                    path: left_path,
                    error: left_error,
                },
                Self::Contribution {
                    path: right_path,
                    error: right_error,
                },
            ) => left_path == right_path && same_error(left_error, right_error),
            (Self::Rewritten(left), Self::Rewritten(right))
            | (Self::BinarySource(left), Self::BinarySource(right))
            | (Self::UnreadableSource(left), Self::UnreadableSource(right))
            | (Self::UnreadableFolder(left), Self::UnreadableFolder(right)) => left == right,
            _ => false,
        }
    }
}

impl Eq for WorkspaceIndexWarning {}

/// Outcome of reading one file into the index: parsed, or skipped with the warning
/// that names it - left out, or held as text the provider did not parse
/// ([`WorkspaceIndexWarning::holds_text`]).
enum IndexRead<File> {
    /// File content passed read and syntax checks.
    Included(File),
    /// Catalog or syntax bound left the file out of this read.
    Skipped(WorkspaceIndexWarning),
}

fn left_out_file(
    error: RiftError,
    path: ProjectPath,
) -> Result<Option<WorkspaceIndexWarning>, RiftError> {
    let slug = error.slug();
    match slug {
        errors::index::workspace_filesystem::SLUG if read_denied(&error) => {
            Ok(Some(WorkspaceIndexWarning::UnreadableSource(path)))
        }
        errors::index::workspace_file_too_large::SLUG => {
            Ok(Some(WorkspaceIndexWarning::FileTooLarge {
                path,
                error: Arc::new(error),
            }))
        }
        errors::index::workspace_invalid_source::SLUG => {
            Ok(Some(WorkspaceIndexWarning::InvalidUtf8Source {
                path,
                error: Arc::new(error),
            }))
        }
        errors::index::workspace_syntax::SLUG => {
            let source = source_rift_error(&error);
            if source.is_some_and(|source| is_syntax_bound(source.slug())) {
                Ok(Some(WorkspaceIndexWarning::SyntaxTooLarge {
                    path,
                    error: Arc::new(error),
                }))
            } else {
                error.fail()
            }
        }
        errors::index::workspace_provider::SLUG => {
            let source = source_rift_error(&error);
            let Some(source) = source else {
                return error.fail();
            };
            if source.context().any(|(key, _)| key == "field") {
                Ok(Some(WorkspaceIndexWarning::Contribution {
                    path,
                    error: Arc::new(error),
                }))
            } else {
                error.fail()
            }
        }
        _ => error.fail(),
    }
}

fn source_rift_error(error: &RiftError) -> Option<&RiftError> {
    let mut source = std::error::Error::source(error);
    while let Some(current) = source {
        if let Some(error) = current.downcast_ref::<RiftError>() {
            return Some(error);
        }
        source = std::error::Error::source(current);
    }
    None
}

/// Whether a syntax provider refuses a file under a bound: one on the source, on its syntax
/// tree, or on the facts read from it and the work of reading them.
fn is_syntax_bound(slug: ErrorSlug) -> bool {
    matches!(
        slug,
        errors::syntax::source_too_large::SLUG
            | errors::syntax::too_many_syntax_elements::SLUG
            | errors::syntax::too_deep::SLUG
            | errors::syntax::too_many_captures::SLUG
            | errors::syntax::too_many_markdown_inline_ranges::SLUG
            | errors::syntax::markdown_progress_exceeded::SLUG
            | errors::syntax::facts_count_exceeded::SLUG
            | errors::syntax::facts_depth_exceeded::SLUG
            | errors::syntax::facts_source_too_large::SLUG
            | errors::syntax::facts_text_exceeded::SLUG
    )
}

impl<File> IndexRead<File> {
    fn map<Output>(self, include: impl FnOnce(File) -> Output) -> IndexRead<Output> {
        match self {
            Self::Included(file) => IndexRead::Included(include(file)),
            Self::Skipped(warning) => IndexRead::Skipped(warning),
        }
    }

    /// Leaves one file out. The contents that hold the warning record it in the log.
    const fn left_out(warning: WorkspaceIndexWarning) -> Self {
        Self::Skipped(warning)
    }

    /// Holds one file as text its provider did not parse. The contents that hold the
    /// warning record it in the log.
    const fn held_unparsed(warning: WorkspaceIndexWarning) -> Self {
        Self::Skipped(warning)
    }
}

/// Writes the log record naming one file a build read and did not parse, with the reason,
/// its bound and measured value. Answers carry nothing for these files: a file a bound left
/// out is outside the indexed set, as a file the source policy excludes is.
fn record_omitted(warning: &WorkspaceIndexWarning) {
    // Only the publication can say that the file stayed out of the index.
    if matches!(warning, WorkspaceIndexWarning::Rewritten(_)) {
        return;
    }
    let path = warning.path().as_str();
    let reason = warning.reason();
    if warning.holds_text() {
        rift_tracing::info!(
            component = "index",
            operation = "index.build",
            path = path,
            reason = %reason,
            "file held unparsed in the index"
        );
    } else {
        rift_tracing::info!(
            component = "index",
            operation = "index.build",
            path = path,
            reason = %reason,
            "file left out of the index"
        );
    }
}

/// What the index keeps of a file it read and left out: the identity keys a capture of
/// the tree and a watcher observation compare against, and the bytes a capture compares
/// a moved stat with, but nothing it serves.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LeftOutFileState {
    /// Identity key of the bytes alone, what `WorkspaceIndex::file identity` answers.
    content: FileKey,
    /// The bytes the build read, counted against `workspace_bytes_max`.
    source: Arc<String>,
    executable: bool,
    read: Option<ReadRecord>,
}

impl LeftOutFileState {
    fn of(file: &TextSourceFile) -> Self {
        Self {
            content: file.file_key().clone(),
            source: Arc::clone(&file.content),
            executable: file.executable,
            read: file.read_record(),
        }
    }

    fn of_indexed(file: &IndexedFile) -> Self {
        Self {
            content: file.file_key().clone(),
            source: Arc::clone(file.source_content()),
            executable: file.executable(),
            read: None,
        }
    }

    /// Number of bytes counted against `workspace_bytes_max`.
    fn bytes(&self) -> usize {
        self.source.len()
    }

    /// The record a capture compares this file against.
    fn held(&self) -> HeldRecord<'_> {
        HeldRecord {
            read: self.read.as_ref(),
            state: self.content.file_state(self.executable),
            bytes: self.source.as_bytes(),
        }
    }
}

/// The files one build holds and the files it left out, gathered before the index is
/// assembled over them.
#[derive(Clone, Default)]
pub(crate) struct IndexContents {
    files: BTreeMap<ProjectPath, Arc<IndexedFile>>,
    text_files: BTreeMap<ProjectPath, Arc<TextSourceFile>>,
    framework_sources: BTreeMap<ProjectPath, Arc<TextSourceFile>>,
    build_path_requests: BTreeSet<rift_protocol::read::ProjectPath>,
    build_paths:
        BTreeMap<rift_protocol::read::ProjectPath, Option<rift_analysis::ArchiveMemberKind>>,
    raw_syntax: BTreeMap<ProjectPath, FrameworkFileFacts>,
    left_out: BTreeMap<ProjectPath, LeftOutFileState>,
    warnings: Vec<WorkspaceIndexWarning>,
    /// Whether these contents are a part of the sources a preparation is still reading, or
    /// files whose declarations alone are read. Their publication leaves the static pass out.
    partial: bool,
    /// The files of the tree that these contents hold none of.
    shared: SharedFiles,
}

/// Whether a scan resolves the static uses of the files it holds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum StaticUses {
    Resolved,
    LeftOut,
}

/// What a whole scan derives: the built contents, the framework context they were built
/// under, and the revision and read proof of the publication.
type ScannedContents = (
    BuiltContents,
    Arc<rift_analysis::FrameworkContext>,
    (WorkspaceRevision, ReadProof),
);

/// The files of a tree that one build holds none of, because its base holds them: the
/// files an overlay's own files are placed and resolved against.
#[derive(Clone, Default)]
pub(crate) struct SharedFiles {
    files: BTreeMap<ProjectPath, Arc<IndexedFile>>,
    texts: BTreeMap<ProjectPath, Arc<TextSourceFile>>,
    /// The framework context already resolved over the whole tree, so the build applies
    /// it instead of resolving it again over the files it holds.
    frameworks: Option<Arc<rift_analysis::FrameworkContext>>,
    /// The warnings the base recorded as it applied that context to these files.
    framework_warnings: Vec<WorkspaceIndexWarning>,
    /// The index that holds them.
    base: Option<Arc<WorkspaceIndex>>,
    /// Whether the tree differs from what that index holds: in a file, one it lost included,
    /// or in the state of a path a manifest names.
    differs: bool,
}

#[derive(Clone, Debug)]
struct FrameworkFileFacts {
    syntax: Arc<rift_syntax::SyntaxFacts>,
    warnings: Arc<[WorkspaceIndexWarning]>,
}

impl IndexContents {
    /// Reads and parses every source, text file, and lockfile `classified` names, sharing
    /// what `previous` parsed from the same bytes.
    fn held_scan(
        root: &Path,
        classified: &DiscoveredPaths,
        (limits, read): (WorkspaceIndexLimits, &BuildRead),
        (previous, content_cache): (Option<&WorkspaceIndex>, &WorkspaceContentCache),
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Self, RiftError> {
        let mut workspace_bytes = 0_usize;
        let mut contents = Self::default();
        contents.leave_out_denied(root, &classified.denied)?;
        contents.hold_parsed_sources(
            root,
            &classified.source,
            (limits, read),
            &mut workspace_bytes,
            previous,
            content_cache,
            cancelled,
        )?;
        contents.hold_read_texts(
            root,
            &classified.text,
            (limits, read),
            &mut workspace_bytes,
            (previous, content_cache),
            cancelled,
        )?;
        contents.hold_read_lockfiles(
            root,
            &classified.lockfiles,
            (limits, read),
            &mut workspace_bytes,
            (previous, content_cache),
            cancelled,
        )?;
        check_cancelled(cancelled)?;
        Ok(contents)
    }

    /// Observes the paths the build manifests request. The state of each path is read every
    /// time.
    fn capture_build_paths(
        &mut self,
        root: &Path,
        limits: WorkspaceIndexLimits,
        (content_cache, cancelled): (&WorkspaceContentCache, &(dyn Fn() -> bool + Sync)),
    ) -> Result<(), RiftError> {
        let paths =
            self.requested_build_paths(root, limits, (content_cache, cancelled), &|_| true)?;
        self.build_paths = observed_build_paths(root, &paths, cancelled)?;
        self.build_path_requests = paths;
        Ok(())
    }

    /// [`Self::capture_build_paths`] for the Python projects of a Git tree, which `states`
    /// answers for in place of the disk.
    ///
    /// What other manifests request stays unknown: the entry of an npm package can be a file
    /// that a build writes and Git ignores, which the tree cannot tell from an absent one.
    pub(crate) fn capture_committed_build_paths(
        &mut self,
        root: &Path,
        limits: WorkspaceIndexLimits,
        content_cache: &WorkspaceContentCache,
        states: &crate::revision::BuildPathStates<'_>,
    ) -> Result<(), RiftError> {
        let is_python =
            |manifest: &ProjectPath| manifest.as_str().rsplit('/').next() == Some("pyproject.toml");
        let paths =
            self.requested_build_paths(root, limits, (content_cache, &|| false), &is_python)?;
        self.build_paths = states(&paths);
        self.build_path_requests = paths;
        Ok(())
    }

    /// The paths requested by the build manifests that `asks` accepts. A manifest is parsed
    /// once, and `content_cache` keeps what it requests.
    fn requested_build_paths(
        &self,
        root: &Path,
        limits: WorkspaceIndexLimits,
        (content_cache, cancelled): (&WorkspaceContentCache, &(dyn Fn() -> bool + Sync)),
        asks: &dyn Fn(&ProjectPath) -> bool,
    ) -> Result<BTreeSet<rift_protocol::read::ProjectPath>, RiftError> {
        let files = self
            .files
            .values()
            .map(|file| {
                rift_analysis::PackageSource::new(file.path(), file.source())
                    .with_identity(file.file_key())
            })
            .collect::<Vec<_>>();
        let metadata = self
            .text_files
            .iter()
            .chain(&self.framework_sources)
            .filter(|(path, _)| !self.files.contains_key(*path))
            .collect::<BTreeMap<_, _>>();
        let mut bytes = 0_usize;
        for file in self.files.values() {
            count_workspace_bytes(&mut bytes, file.source().len(), root, limits)?;
        }
        for file in metadata.values() {
            count_workspace_bytes(&mut bytes, file.content().len(), root, limits)?;
        }
        let mut paths = BTreeSet::new();
        let sources = self.files.values();
        let manifests = sources
            .map(|file| (file.path(), file.source_content()))
            .chain(metadata.values().map(|file| (file.path(), &file.content)))
            .filter(|(path, _)| rift_analysis::BuildPathRequest::is_manifest(path) && asks(path));
        // The entry paths of a package manifest come last: they fit the remaining bounds or
        // stay unobserved, which leaves the entry unresolved and never refuses the build.
        let npm_manifest =
            |path: &ProjectPath| path.as_str().rsplit('/').next() == Some(PACKAGE_MANIFEST);
        let (mut entries, builds): (Vec<_>, Vec<_>) =
            manifests.partition(|(manifest, _)| npm_manifest(manifest));
        // A nested entry must never consume the observations of the package root.
        entries.sort_by_key(|(manifest, _)| manifest.as_str() != PACKAGE_MANIFEST);
        for (manifest, source) in builds.into_iter().chain(entries) {
            check_cancelled(cancelled)?;
            let request = content_cache.build_path_request(manifest, source, limits.syntax());
            let requested = request.as_ref().and_then(|request| request.paths(&files));
            #[cfg(test)]
            assert_eq!(
                requested.as_deref(),
                rift_analysis::build_paths(
                    rift_analysis::PackageSource::new(manifest, source),
                    &files,
                    limits.syntax()
                )
                .as_deref(),
                "a kept request is what the manifest states"
            );
            if let Some(requested) = requested {
                let count = files.len() + metadata.len() + paths.len() + requested.len();
                let length = requested.iter().map(|path| path.0.len()).sum::<usize>();
                if npm_manifest(manifest)
                    && (count > limits.files_max()
                        || bytes.saturating_add(length) > limits.workspace_bytes_max())
                {
                    continue;
                }
                for path in requested.iter() {
                    if !paths.insert(path.clone()) {
                        continue;
                    }
                    let count = files
                        .len()
                        .checked_add(metadata.len())
                        .and_then(|count| count.checked_add(paths.len()))
                        .ok_or_else(|| {
                            errors::analysis::package_input_too_many_files()
                                .field("package_files_max")
                                .bound(limits.files_max())
                                .observed(usize::MAX)
                                .error()
                        })?;
                    if count > limits.files_max() {
                        return errors::analysis::package_input_too_many_files()
                            .field("package_files_max")
                            .bound(limits.files_max())
                            .observed(count)
                            .fail();
                    }
                    count_workspace_bytes(&mut bytes, path.0.len(), root, limits)?;
                }
            }
        }
        Ok(paths)
    }

    fn build_with_frameworks(
        mut self,
        (root, owner): (&Path, &SymbolNamespace),
        language: &WorkspaceLanguagePolicy,
        limits: WorkspaceIndexLimits,
        previous: Option<&WorkspaceIndex>,
        content_cache: &WorkspaceContentCache,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<(BuiltContents, Arc<rift_analysis::FrameworkContext>), RiftError> {
        let context =
            self.apply_frameworks(root, language, limits.syntax(), previous, cancelled)?;
        self.capture_build_paths(root, limits, (content_cache, cancelled))?;
        built_contents_with_owner(
            (root, owner),
            self.sorted(),
            limits,
            previous.map(|index| index.semantics.as_ref()),
            (content_cache, cancelled),
        )
        .map(|built| (built, context))
    }

    fn resolve_frameworks(
        &mut self,
        language: &WorkspaceLanguagePolicy,
        limits: SyntaxLimits,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Arc<rift_analysis::FrameworkContext>, RiftError> {
        // An overlay brings its context resolved. One without warnings has no source to name.
        if let Some(resolved) = &self.shared.frameworks
            && resolved.warnings().is_empty()
        {
            return Ok(Arc::clone(resolved));
        }
        let sources = self
            .text_files
            .values()
            .chain(self.framework_sources.values())
            .chain(self.shared.texts.values())
            .map(|file| {
                rift_analysis::PackageSource::new(file.path(), file.content())
                    .with_identity(file.file_key())
            })
            .collect::<Vec<_>>();
        let context = match &self.shared.frameworks {
            Some(resolved) => Arc::clone(resolved),
            None => Arc::new(rift_analysis::FrameworkContext::resolve(
                &sources,
                language.frameworks(),
                limits,
                cancelled,
            )?),
        };
        for source in &sources {
            self.warnings
                .extend(framework_warnings(source.path(), context.warnings()));
        }
        Ok(context)
    }

    /// The files whose syntax a framework shapes now or shaped before.
    fn framework_paths(
        &self,
        context: &rift_analysis::FrameworkContext,
        previous: Option<&WorkspaceIndex>,
    ) -> Vec<ProjectPath> {
        self.files
            .keys()
            .filter(|path| {
                context.for_path(path).is_some()
                    || self.raw_syntax.contains_key(*path)
                    || previous.is_some_and(|previous| previous.frameworks.for_path(path).is_some())
            })
            .cloned()
            .collect()
    }

    fn apply_frameworks(
        &mut self,
        root: &Path,
        language: &WorkspaceLanguagePolicy,
        limits: SyntaxLimits,
        previous: Option<&WorkspaceIndex>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Arc<rift_analysis::FrameworkContext>, RiftError> {
        self.warnings.retain(|warning| {
            !matches!(
                warning,
                WorkspaceIndexWarning::FrameworkContextUnresolved { .. }
            )
        });
        let context = self.resolve_frameworks(language, limits, cancelled)?;
        self.warnings.append(&mut self.shared.framework_warnings);
        let paths = self.framework_paths(&context, previous);
        for path in paths {
            check_cancelled(cancelled)?;
            let file = Arc::clone(&self.files[&path]);
            if let Some(previous) = previous
                && let Some(current) = context.for_path(&path)
                && previous.frameworks.for_path(&path) == Some(current)
                && previous
                    .files
                    .get(&path)
                    .is_some_and(|held| Arc::ptr_eq(held, &file))
                && let Some(raw) = previous.raw_syntax.get(&path)
            {
                self.warnings.extend(raw.warnings.iter().cloned());
                self.raw_syntax.insert(path, raw.clone());
                continue;
            }
            let absolute = root.join(path.as_str());
            let Some(ClassifiedPath::Source(provider)) = language.classifies(&absolute)? else {
                continue;
            };
            // These contents can hold a file under its framework syntax while `previous` holds
            // it under none or is absent: a worktree is built over the index of main.
            let retained = self
                .raw_syntax
                .get(&path)
                .or_else(|| {
                    previous
                        .filter(|index| {
                            index.files.get(&path).is_some_and(|held| {
                                held.file_key() == file.file_key()
                                    && Arc::ptr_eq(held.source_content(), file.source_content())
                            })
                        })
                        .and_then(|index| index.raw_syntax.get(&path))
                })
                .map(|held| &held.syntax)
                .filter(|facts| {
                    facts.source_identity().is_some()
                        && facts.source_identity() == file.syntax().source_identity()
                        && facts.syntax_limits() == Some(limits)
                        && facts.language() == provider.language()
                });
            let raw = retained.map_or_else(|| Arc::clone(file.syntax_facts()), Arc::clone);
            let indexed = |path, syntax| {
                Arc::new(
                    IndexedFile::new_with_shared_syntax(
                        path,
                        Arc::clone(file.source_content()),
                        file.file_key().clone(),
                        file.executable(),
                        syntax,
                    )
                    .with_capture_identity(file.capture_identity()),
                )
            };
            if context.for_path(&path).is_none() {
                self.raw_syntax.remove(&path);
                self.files.insert(path.clone(), indexed(path, raw));
                continue;
            }

            match framework_syntax(&context, &file, &absolute, provider, limits) {
                Ok((document, warnings)) => {
                    let warnings = framework_warnings(&path, &warnings);
                    self.warnings.extend(warnings.iter().cloned());
                    self.raw_syntax.insert(
                        path.clone(),
                        FrameworkFileFacts {
                            syntax: raw,
                            warnings: Arc::from(warnings),
                        },
                    );
                    self.files
                        .insert(path.clone(), indexed(path, document.into_facts()));
                }
                Err(error) => {
                    let Some(warning) = left_out_file(error, path.clone())? else {
                        continue;
                    };
                    self.files.remove(&path);
                    if let Some(text_file) = self.text_files.remove(&path) {
                        self.hold_parsed_source((*text_file).clone(), IndexRead::Skipped(warning));
                    }
                }
            }
        }
        self.raw_syntax
            .retain(|path, _| self.files.contains_key(path) && context.for_path(path).is_some());
        Ok(context)
    }

    fn retained_frameworks(
        &mut self,
        previous: &WorkspaceIndex,
        changes: &PathChanges,
    ) -> Option<Arc<rift_analysis::FrameworkContext>> {
        let paths = changes.paths().collect::<BTreeSet<_>>();
        for path in &paths {
            let old = previous
                .framework_sources
                .get(*path)
                .or_else(|| previous.text_files.get(*path))?;
            let new = self
                .framework_sources
                .get(*path)
                .or_else(|| self.text_files.get(*path))?;
            if !previous
                .frameworks
                .retains_edited_source(path, old.content(), new.content())
            {
                return None;
            }
        }
        self.warnings.extend(
            previous
                .warnings
                .iter()
                .filter(|warning| {
                    !warning.leaves_declarations_out() && paths.contains(warning.path())
                })
                .cloned(),
        );
        Some(Arc::clone(&previous.frameworks))
    }
}

fn framework_syntax(
    context: &rift_analysis::FrameworkContext,
    file: &IndexedFile,
    absolute: &Path,
    provider: &dyn SyntaxProvider,
    limits: SyntaxLimits,
) -> Result<(SyntaxDocument, Vec<rift_protocol::read::ReadWarning>), RiftError> {
    let source = file.syntax_source();
    let document = analyze_source(source, absolute, provider, limits)?;
    context
        .apply_for_publication(source, limits, document)
        .map(|(document, warnings, _)| (document, warnings))
        .map_err(|error| {
            errors::index::workspace_syntax()
                .path(absolute)
                .cause(error)
                .error()
        })
}

fn framework_warnings(
    path: &ProjectPath,
    warnings: &[rift_protocol::read::ReadWarning],
) -> Vec<WorkspaceIndexWarning> {
    let unit =
        rift_protocol::read::SourceAddress::local_file(path.as_str()).unwrap_or_else(|error| {
            panic!("a nonempty validated project file path must form a source address: {error}")
        });
    warnings
        .iter()
        .filter_map(|warning| match warning {
            rift_protocol::read::ReadWarning::FrameworkContextUnresolved {
                unit: observed,
                framework,
                detail,
            } if observed == &unit => Some(WorkspaceIndexWarning::FrameworkContextUnresolved {
                path: path.clone(),
                framework: *framework,
                detail: detail.clone(),
            }),
            _ => None,
        })
        .collect()
}

/// One cancellable workspace preparation, retaining every completed file for later
/// immutable snapshots.
pub struct WorkspaceIndexPreparation {
    root: PathBuf,
    owner: SymbolNamespace,
    limits: WorkspaceIndexLimits,
    composition: ProviderComposition,
    language: Arc<WorkspaceLanguagePolicy>,
    text_inclusion: TextFileInclusion,
    discovered: Option<DiscoveredPaths>,
    contents: IndexContents,
    content_cache: WorkspaceContentCache,
    lineage: IndexLineage,
    read: BuildRead,
    workspace_bytes: usize,
    source_position: usize,
    text_position: usize,
    lockfile_position: usize,
    /// Live counts, read while the preparation runs.
    progress: Arc<PreparationProgress>,
    /// Files rewritten during capture. Leave them out until a later rebuild.
    pending: BTreeSet<PathBuf>,
    /// Whether the selection holds the documentation pages ahead of the other files of
    /// their kind, as [`Self::read_pages`] orders it.
    pages_ahead: bool,
    /// The publication of the main checkout this preparation lays its tree over, when
    /// [`Self::overlay_on`] accepted one.
    base: Option<WorkspaceBase>,
}

/// Counts of one running preparation, read without waiting for it.
///
/// `files` counts files found while discovery runs, then files prepared, per file.
/// `symbols` grows per parsed batch by the batch's syntax symbols. Each assembled snapshot
/// sets `files`, `symbols` and `edges` to its own true values; edges exist only once a
/// snapshot resolved them. `pages` is the documentation pages held, once every one is read.
#[derive(Debug)]
pub struct PreparationProgress {
    files: AtomicUsize,
    symbols: AtomicU64,
    edges: AtomicU64,
    pages: AtomicU64,
}

/// The `edges` value before any snapshot was assembled, and the `pages` value before every
/// page was read.
const UNCOUNTED: u64 = u64::MAX;

impl Default for PreparationProgress {
    fn default() -> Self {
        Self {
            files: AtomicUsize::new(0),
            symbols: AtomicU64::new(0),
            edges: AtomicU64::new(UNCOUNTED),
            pages: AtomicU64::new(UNCOUNTED),
        }
    }
}

impl PreparationProgress {
    /// Files found while discovery runs, then files prepared.
    #[must_use]
    pub fn files(&self) -> usize {
        self.files.load(Ordering::Relaxed)
    }

    /// Symbols counted so far; `None` before anything was counted.
    #[must_use]
    pub fn symbols(&self) -> Option<u64> {
        let symbols = self.symbols.load(Ordering::Relaxed);
        (symbols > 0 || self.edges().is_some()).then_some(symbols)
    }

    /// Edges of the last assembled snapshot; `None` before the first one.
    #[must_use]
    pub fn edges(&self) -> Option<u64> {
        let edges = self.edges.load(Ordering::Relaxed);
        (edges != UNCOUNTED).then_some(edges)
    }

    /// The documentation pages the preparation holds; `None` until every page is read.
    #[must_use]
    pub fn pages(&self) -> Option<u64> {
        let pages = self.pages.load(Ordering::Relaxed);
        (pages != UNCOUNTED).then_some(pages)
    }

    fn found_file(&self) {
        self.files.fetch_add(1, Ordering::Relaxed);
    }

    fn set_files(&self, files: usize) {
        self.files.store(files, Ordering::Relaxed);
    }

    fn set_pages(&self, pages: usize) {
        self.pages
            .store(u64::try_from(pages).unwrap_or(u64::MAX), Ordering::Relaxed);
    }

    fn add_symbols(&self, symbols: usize) {
        self.symbols.fetch_add(
            u64::try_from(symbols).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
    }

    /// Takes the true counts of an assembled snapshot.
    fn assembled(&self, index: &WorkspaceIndex) {
        let wide = |count: usize| u64::try_from(count).unwrap_or(u64::MAX);
        self.symbols
            .store(wide(index.symbol_count()), Ordering::Relaxed);
        self.edges
            .store(wide(index.static_use_count()), Ordering::Relaxed);
    }
}

impl fmt::Debug for WorkspaceIndexPreparation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WorkspaceIndexPreparation")
            .field("root", &self.root)
            .field("prepared", &self.prepared())
            .field("total", &self.total())
            .finish_non_exhaustive()
    }
}

type PreparedBatch = Result<usize, (usize, RiftError)>;

impl WorkspaceIndexPreparation {
    /// Creates empty immutable views before discovery starts.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for invalid root, configuration, or composition.
    pub fn new(
        root: &Path,
        limits: WorkspaceIndexLimits,
        text_inclusion: &TextFileInclusion,
        languages: &LanguageFileSelections,
    ) -> Result<Self, RiftError> {
        Self::new_with_owner(
            root,
            SymbolNamespace::Local,
            limits,
            text_inclusion,
            languages,
        )
    }

    /// Creates immutable views under one fixed local owner.
    ///
    /// # Errors
    /// Returns [`RiftError`] for an invalid local owner, root, configuration, or composition.
    pub fn new_with_owner(
        root: &Path,
        owner: SymbolNamespace,
        limits: WorkspaceIndexLimits,
        text_inclusion: &TextFileInclusion,
        languages: &LanguageFileSelections,
    ) -> Result<Self, RiftError> {
        validate_project_owner(&owner)?;
        let root = canonical_root(root)?;
        let composition = composition()?;
        let language = Arc::new(WorkspaceLanguagePolicy::build(
            &root,
            languages,
            text_inclusion,
        )?);
        let lineage = IndexLineage::open(&root);
        Ok(Self {
            root,
            owner,
            limits,
            composition,
            language,
            text_inclusion: text_inclusion.clone(),
            discovered: None,
            contents: IndexContents::default(),
            content_cache: WorkspaceContentCache::default(),
            read: BuildRead::default(),
            lineage,
            workspace_bytes: 0,
            source_position: 0,
            text_position: 0,
            lockfile_position: 0,
            progress: Arc::default(),
            pending: BTreeSet::new(),
            pages_ahead: false,
            base: None,
        })
    }

    /// Lays this preparation's tree over `base`, the publication of another checkout of
    /// the same repository, and answers whether the preparation accepted it.
    ///
    /// An accepted base changes what the preparation reads, derives and publishes. A
    /// selected file whose stat equals its Git index entry, and whose blob the base holds
    /// at the same path, is taken from the base: its bytes are not read and it is not
    /// parsed. Every other file is read and keyed as a build without a base keys it. One
    /// whose bytes are the blob its Git index entry stages, and which the base holds at
    /// the same path, shares the base's file and is not parsed either. The preparation
    /// publishes once, as an overlay index: it holds the files that differ from the base,
    /// resolves their edges against it, and reads every other fact from it.
    ///
    /// The preparation accepts a base built under the same owner, bounds, text selection,
    /// language selection, and provider composition, whose documentation holds its
    /// declarations. Any other base is left out and the preparation derives everything.
    ///
    /// A file the preparation read before it was laid over a base stays as it was read.
    pub fn overlay_on(&mut self, base: WorkspaceBase) -> bool {
        let accepted = self.accepts_base(base.index());
        self.base = accepted.then_some(base);
        self.read = std::mem::take(&mut self.read)
            .beside(self.base.as_ref().map(|base| Arc::clone(base.index())));
        accepted
    }

    /// Whether the preparation accepted a base.
    #[must_use]
    pub const fn is_overlay(&self) -> bool {
        self.base.is_some()
    }

    /// How many selected files this preparation took from its base without reading their
    /// bytes: Git proved each one holds the blob the base holds at the same path.
    #[must_use]
    pub fn files_taken_from_base(&self) -> usize {
        self.read.taken_from_base()
    }

    /// The live counts: files found while discovery runs, then files prepared, and the
    /// symbols and edges counted so far. They move between the publications that
    /// [`Self::prepared`] counts.
    #[must_use]
    pub fn progress(&self) -> Arc<PreparationProgress> {
        Arc::clone(&self.progress)
    }

    /// Uses shared content and syntax facts for matching source files.
    #[must_use]
    pub fn with_content_cache(mut self, cache: WorkspaceContentCache) -> Self {
        self.content_cache = cache;
        self
    }

    /// Builds an empty index under the accepted workspace configuration.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the empty index cannot be assembled.
    pub fn empty_snapshot(&self) -> Result<WorkspaceIndex, RiftError> {
        WorkspaceIndex::from_parts_with_owner(
            (self.root.clone(), self.owner.clone()),
            IndexContents::default(),
            self.composition.clone(),
            self.limits,
            Arc::clone(&self.language),
            self.text_inclusion.clone(),
            (
                self.content_cache.clone(),
                self.lineage.clone(),
                ReadProof::default(),
            ),
            None,
        )
    }

    /// Discovers the complete selected file set under the same visibility authority as a
    /// full build.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for discovery, configured bounds, or cancellation.
    ///
    /// # Panics
    ///
    /// Panics if discovery was already run. A preparation uses one visibility policy.
    pub fn discover(
        &mut self,
        visibility: &SourceVisibility,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<usize, RiftError> {
        assert!(
            self.discovered.is_none(),
            "discovery runs once per preparation"
        );
        self.read = self
            .lineage
            .read(&self.root)
            .beside(self.base.as_ref().map(|base| Arc::clone(base.index())));
        let discovered = discover_counted(
            &self.root,
            self.limits,
            visibility,
            &self.language,
            &self.content_cache.path_rules,
            &self.progress,
            cancelled,
        )?;
        self.contents
            .leave_out_denied(&self.root, &discovered.denied)?;
        self.discovered = Some(discovered);
        self.progress.set_files(self.prepared());
        Ok(self.total().expect("discovery has completed"))
    }

    /// Reads every discovered documentation page ahead of the other files, so the count
    /// [`PreparationProgress::pages`] answers is known while the sources are still read. The
    /// pages stay prepared: the preparation reads each of them once.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for a read, bound, or cancellation.
    ///
    /// # Panics
    ///
    /// Panics before discovery or after any file was prepared.
    pub fn read_pages(&mut self, cancelled: &(dyn Fn() -> bool + Sync)) -> Result<(), RiftError> {
        assert_eq!(self.prepared(), 0, "pages are read before any other file");
        let mut paths = self.discovered.take().unwrap_or_else(|| {
            unreachable!("documentation pages cannot be read before discovery completes")
        });
        let read = self
            .pages_first(&mut paths)
            .and_then(|(source_count, text_count)| {
                self.pages_ahead = true;
                while self.source_position < source_count {
                    check_cancelled(cancelled)?;
                    self.advance_sources(&paths, source_count, cancelled)?;
                }
                let pages = source_count.saturating_add(text_count);
                while self.text_position < text_count {
                    check_cancelled(cancelled)?;
                    self.advance_text(&paths, pages, cancelled)?;
                }
                Ok(())
            });
        self.discovered = Some(paths);
        self.progress.set_files(self.prepared());
        read?;
        self.progress.set_pages(self.contents.text_files.len());
        Ok(())
    }

    /// Moves the documentation pages of `paths` ahead of the other files of their kind and
    /// answers how many source and text pages it moved. The order within each group stays
    /// the discovery's.
    fn pages_first(&self, paths: &mut DiscoveredPaths) -> Result<(usize, usize), RiftError> {
        let selection = documentation_selection(&self.text_inclusion)?;
        let root = &self.root;
        let is_page = |path: &PathBuf| {
            path.strip_prefix(root)
                .ok()
                .and_then(|relative| relative_path(relative).ok())
                .is_some_and(|relative| selection.format(relative.as_str()).is_some())
        };
        // A page a syntax provider claims, such as Markdown, is discovered as a source.
        let (mut source_pages, sources): (Vec<_>, Vec<_>) = std::mem::take(&mut paths.source)
            .into_iter()
            .partition(|(path, _)| is_page(path));
        let source_count = source_pages.len();
        source_pages.extend(sources);
        paths.source = source_pages;
        let (mut text_pages, texts): (Vec<PathBuf>, Vec<PathBuf>) = std::mem::take(&mut paths.text)
            .into_iter()
            .partition(is_page);
        let text_count = text_pages.len();
        text_pages.extend(texts);
        paths.text = text_pages;
        Ok((source_count, text_count))
    }

    /// Number of selected visible files, once discovery has completed.
    #[must_use]
    pub fn total(&self) -> Option<usize> {
        self.discovered.as_ref().and_then(|paths| {
            paths
                .source
                .len()
                .checked_add(paths.text.len())?
                .checked_add(paths.lockfiles.len())
        })
    }

    /// Selected project-relative paths, once discovery has completed.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when a discovered path cannot be made project-relative.
    pub fn selected_paths(&self) -> Result<Option<Vec<ProjectPath>>, RiftError> {
        let Some(total) = self.total() else {
            return Ok(None);
        };
        self.paths_through(total).map(Some)
    }

    /// Number of selected files whose capture and analysis have finished.
    #[must_use]
    pub const fn prepared(&self) -> usize {
        self.source_position
            .saturating_add(self.text_position)
            .saturating_add(self.lockfile_position)
    }

    /// How many source, text, and lockfile paths are prepared, each counted from the start
    /// of its own list. [`Self::read_pages`] prepares text pages while most sources still
    /// wait, so the total alone does not say which paths are prepared.
    const fn prepared_of_each_kind(&self) -> (usize, usize, usize) {
        (
            self.source_position,
            self.text_position,
            self.lockfile_position,
        )
    }

    /// Project-relative paths whose capture and analysis have finished.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when a discovered path cannot be made project-relative.
    pub fn prepared_paths(&self) -> Result<Vec<ProjectPath>, RiftError> {
        let Some(paths) = &self.discovered else {
            return Ok(Vec::new());
        };
        self.relative_paths(paths, self.prepared_of_each_kind())
    }

    /// Replaces prepared file contents with the result of an incremental rebuild of this
    /// preparation's snapshot. Discovery and completed path cursors remain unchanged.
    ///
    /// # Panics
    ///
    /// Panics in debug builds if `index` has a different root or bounds.
    pub fn retain_rebuilt_snapshot(&mut self, index: &WorkspaceIndex) {
        debug_assert_eq!(self.root, index.root);
        debug_assert_eq!(self.limits, index.limits);
        self.contents = IndexContents::from_index(index);
        self.workspace_bytes = WorkspaceIndex::indexed_bytes(
            &self.contents.files,
            &self.contents.text_files,
            &self.contents.left_out,
        );
    }

    /// Files rewritten during capture, for the caller to omit before publication.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when a path cannot be made project-relative.
    pub fn pending_paths(&self) -> Result<Vec<ProjectPath>, RiftError> {
        self.pending
            .iter()
            .map(|path| project_path_below(&self.root, path))
            .collect()
    }

    /// Captures the paths this preparation has finished reading against `published`,
    /// reusing the previous capture only when the retained file stat and capture boundary
    /// still match.
    ///
    /// A file rewritten while the capture reads it is left out of the capture and named
    /// by [`Self::pending_paths`]; the capture answers for the other files.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when a prepared path cannot be read within limits, was
    /// removed, or no longer names a regular file.
    pub fn capture_prepared_paths(
        &mut self,
        published: &WorkspaceIndex,
        last: &LastCapture,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<(TreeCapture, LastCapture), RiftError> {
        let Some(paths) = &self.discovered else {
            return Ok((TreeCapture::default(), LastCapture::default()));
        };
        let (source_count, text_count, lockfile_count) = self.prepared_of_each_kind();
        let source = paths.source[..source_count]
            .iter()
            .map(|(path, _)| path)
            .filter(|path| !self.pending.contains(*path))
            .cloned()
            .collect::<Vec<_>>();
        let other = paths.text[..text_count]
            .iter()
            .chain(&paths.lockfiles[..lockfile_count])
            .filter(|path| !self.pending.contains(*path))
            .cloned()
            .collect::<Vec<_>>();
        let (mut captured, next) = capture_path_lists_with_boundary(
            &self.root,
            self.limits,
            &CapturePathLists {
                source: &source,
                other: &other,
                published,
                last,
                boundary: last.boundary_at(&self.root),
                root_identity: root_identity(&self.root),
                cancelled,
            },
        )?;
        self.pending.extend(
            captured
                .changes()
                .rewritten()
                .map(|path| self.root.join(path.as_str())),
        );
        for path in self.pending_paths()? {
            captured.forget(&path);
        }
        Ok((captured, next))
    }

    /// Verifies the complete preparation's selected paths and retains its discovery inputs.
    /// The first request still checks current root, policy inputs and every selected path.
    ///
    /// # Errors
    /// Returns the ordinary discovery or cancellation refusal.
    pub fn retain_complete_capture_selection(
        &self,
        visibility: &SourceVisibility,
        last: &mut LastCapture,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<bool, RiftError> {
        let Some(current) = self.matching_discovery(visibility, cancelled)? else {
            return Ok(false);
        };
        if self.total() == Some(self.prepared())
            && last.selection_for(self.limits).is_some()
            && let Some(boundary) = last.recorded_boundary()
            && let Some(inputs) = current.inputs
            && let Some(rules) = current.policy
            && let Some(selection) = &mut last.selection
            && selection.root == self.root
            && selection
                .source
                .iter()
                .eq(current.source.iter().map(|(path, _)| path))
            && selection
                .other
                .iter()
                .eq(current.text.iter().chain(&current.lockfiles))
        {
            let selection = Arc::make_mut(selection);
            selection.inputs = Some(inputs);
            selection.rules = Some(rules);
            selection.boundary = Some(boundary);
        }
        Ok(true)
    }

    /// The current discovery when its source, text, and lockfile paths match this
    /// preparation's discovery; `None` when they moved or before discovery has completed.
    ///
    /// Source providers are compared by language identity. Discovery uses the retained
    /// language policy and bounds, and the caller supplies the accepted source visibility.
    fn matching_discovery(
        &self,
        visibility: &SourceVisibility,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Option<DiscoveredPaths>, RiftError> {
        check_cancelled(cancelled)?;
        let Some(original) = &self.discovered else {
            return Ok(None);
        };
        let mut current = discover_counted(
            &self.root,
            self.limits,
            visibility,
            &self.language,
            &self.content_cache.path_rules,
            &PreparationProgress::default(),
            cancelled,
        )?;
        if self.pages_ahead {
            // The preparation holds its selection with the pages read ahead of the
            // sources, so the current one is compared in that order.
            self.pages_first(&mut current)?;
        }
        let matches = original
            .source
            .iter()
            .map(|(path, provider)| (path, provider.language()))
            .eq(current
                .source
                .iter()
                .map(|(path, provider)| (path, provider.language())))
            && original.text == current.text
            && original.lockfiles == current.lockfiles;
        Ok(matches.then_some(current))
    }

    /// Project-relative paths selected by this preparation's discovery.
    ///
    /// # Errors
    /// Returns [`RiftError`] when a discovered path cannot be made project-relative.
    pub fn discovered_paths(&self) -> Result<Vec<ProjectPath>, RiftError> {
        let Some(paths) = &self.discovered else {
            return Ok(Vec::new());
        };
        self.relative_paths(
            paths,
            (paths.source.len(), paths.text.len(), paths.lockfiles.len()),
        )
    }

    fn paths_through(&self, count: usize) -> Result<Vec<ProjectPath>, RiftError> {
        let Some(paths) = &self.discovered else {
            return Ok(Vec::new());
        };
        let mut remaining = count;
        let source_count = remaining.min(paths.source.len());
        remaining -= source_count;
        let text_count = remaining.min(paths.text.len());
        remaining -= text_count;
        let lockfile_count = remaining.min(paths.lockfiles.len());
        self.relative_paths(paths, (source_count, text_count, lockfile_count))
    }

    /// The project-relative paths of the first `source_count`, `text_count`, and
    /// `lockfile_count` discovered paths of each kind.
    fn relative_paths(
        &self,
        paths: &DiscoveredPaths,
        (source_count, text_count, lockfile_count): (usize, usize, usize),
    ) -> Result<Vec<ProjectPath>, RiftError> {
        paths.source[..source_count]
            .iter()
            .map(|(path, _)| path)
            .chain(paths.text[..text_count].iter())
            .chain(paths.lockfiles[..lockfile_count].iter())
            .map(|path| {
                let relative = path.strip_prefix(&self.root).map_err(|error| {
                    errors::index::workspace_invalid_path()
                        .path(path)
                        .source(error)
                        .error()
                })?;
                relative_path(relative)
            })
            .collect()
    }

    /// Reads through `target` selected files and returns a new index over all completed
    /// files. Prior files are shared through their `Arc` values and are not parsed again.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for an invalid target, read, syntax, bound, or
    /// cancellation.
    ///
    /// # Panics
    ///
    /// Panics before discovery or when `target` moves backward or exceeds selected files.
    pub fn advance_to(
        &mut self,
        target: usize,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<WorkspaceIndex, RiftError> {
        self.advance_to_with_previous(target, None, cancelled)
    }

    /// Reads through `target` selected files and reuses derived data from `previous` when
    /// both indexes use the same accepted inputs.
    ///
    /// A mismatch skips reuse and assembles the same result as `advance_to`.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for an invalid target, read, syntax, bound, or
    /// cancellation.
    ///
    /// # Panics
    ///
    /// Panics before discovery or when `target` moves backward or exceeds selected files.
    pub fn advance_to_with_previous(
        &mut self,
        target: usize,
        previous: Option<&WorkspaceIndex>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<WorkspaceIndex, RiftError> {
        let paths = self.discovered.as_ref().unwrap_or_else(|| {
            unreachable!("workspace files cannot be prepared before discovery completes")
        });
        let total = paths
            .source
            .len()
            .checked_add(paths.text.len())
            .and_then(|count| count.checked_add(paths.lockfiles.len()))
            .expect("discovered file count must fit usize");
        assert!(
            (self.prepared()..=total).contains(&target),
            "preparation target must not move backward or exceed selected files"
        );
        let paths = self.discovered.take().expect("discovery was checked above");
        let advanced = (|| {
            while self.prepared() < target {
                check_cancelled(cancelled)?;
                if self.source_position < paths.source.len() {
                    self.advance_sources(&paths, target, cancelled)?;
                } else if self.text_position < paths.text.len() {
                    self.advance_text(&paths, target, cancelled)?;
                } else {
                    self.advance_lockfiles(&paths, target, cancelled)?;
                }
            }
            let index = self.snapshot(previous, target == total)?;
            self.progress.assembled(&index);
            Ok(index)
        })();
        self.discovered = Some(paths);
        self.progress.set_files(self.prepared());
        advanced
    }

    fn advance_sources(
        &mut self,
        paths: &DiscoveredPaths,
        target: usize,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<(), RiftError> {
        let end = self.batch_end(self.source_position, paths.source.len(), target);
        let completed = self.contents.hold_parsed_sources_progress(
            &self.root,
            &paths.source[self.source_position..end],
            (self.limits, &self.read),
            &mut self.workspace_bytes,
            self.base.as_ref().map(|base| &**base.index()),
            &self.content_cache,
            (&*self.progress, cancelled),
        );
        self.source_position += batch_completed(&completed);
        completed.map(|_| ()).map_err(|(_, error)| error)
    }

    fn advance_text(
        &mut self,
        paths: &DiscoveredPaths,
        target: usize,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<(), RiftError> {
        let end = self.batch_end(self.text_position, paths.text.len(), target);
        let completed = self.contents.hold_read_texts_progress(
            &self.root,
            &paths.text[self.text_position..end],
            (self.limits, &self.read),
            &mut self.workspace_bytes,
            (None, &self.content_cache),
            (&*self.progress, cancelled),
        );
        self.text_position += batch_completed(&completed);
        completed.map(|_| ()).map_err(|(_, error)| error)
    }

    fn advance_lockfiles(
        &mut self,
        paths: &DiscoveredPaths,
        target: usize,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<(), RiftError> {
        let end = self.batch_end(self.lockfile_position, paths.lockfiles.len(), target);
        let completed = self.contents.hold_read_lockfiles_progress(
            &self.root,
            &paths.lockfiles[self.lockfile_position..end],
            (self.limits, &self.read),
            &mut self.workspace_bytes,
            (None, &self.content_cache),
            (&*self.progress, cancelled),
        );
        self.lockfile_position += batch_completed(&completed);
        completed.map(|_| ()).map_err(|(_, error)| error)
    }

    fn batch_end(&self, cursor: usize, length: usize, target: usize) -> usize {
        cursor
            .saturating_add(self.content_cache.batch_size(SOURCE_BATCH_FILES))
            .min(length)
            .min(cursor.saturating_add(target.saturating_sub(self.prepared())))
    }

    /// Publishes what is prepared. Before `complete`, the publication holds a part of
    /// the sources and leaves the static pass to the publication that holds them all.
    fn snapshot(
        &self,
        previous: Option<&WorkspaceIndex>,
        complete: bool,
    ) -> Result<WorkspaceIndex, RiftError> {
        let mut contents = self.contents.clone();
        contents.partial = !complete;
        contents.capture_build_paths(&self.root, self.limits, (&self.content_cache, &|| false))?;
        let parts = (
            self.composition.clone(),
            self.limits,
            Arc::clone(&self.language),
            self.text_inclusion.clone(),
            (
                self.content_cache.clone(),
                self.lineage.clone(),
                self.read.proof(),
            ),
        );
        match &self.base {
            Some(base) if complete => WorkspaceIndex::built_over(
                base,
                (self.root.clone(), self.owner.clone()),
                &contents,
                parts,
                (previous, None),
                &|| false,
            ),
            _ => WorkspaceIndex::from_parts_with_owner(
                (self.root.clone(), self.owner.clone()),
                contents,
                parts.0,
                parts.1,
                parts.2,
                parts.3,
                parts.4,
                previous.filter(|index| self.accepts_previous(index)),
            ),
        }
    }

    fn accepts_previous(&self, previous: &WorkspaceIndex) -> bool {
        self.root == previous.root
            && self.owner == previous.owner
            && self.limits == previous.limits
            && self.text_inclusion.same_text(&previous.text_inclusion)
            && Arc::ptr_eq(&self.language, &previous.language)
            && self.composition.id() == previous.composition.id()
            && self.composition.steps() == previous.composition.steps()
    }

    /// Whether `base`, an index of another root, was derived under the inputs this
    /// preparation derives under. Every derived fact is keyed by a project-relative path
    /// and the bytes at it, so the root itself is no input.
    fn accepts_base(&self, base: &WorkspaceIndex) -> bool {
        self.owner == base.owner
            && self.limits == base.limits
            && self.text_inclusion == base.text_inclusion
            && self.language.selects_as(&base.language)
            && self.composition.id() == base.composition.id()
            && self.composition.steps() == base.composition.steps()
            && base.under().is_none()
    }
}

fn batch_completed(result: &PreparedBatch) -> usize {
    result
        .as_ref()
        .map_or_else(|(count, _)| *count, |count| *count)
}

impl IndexContents {
    fn from_index(index: &WorkspaceIndex) -> Self {
        Self {
            files: index.files.flattened().into_owned(),
            text_files: index.text_files.flattened().into_owned(),
            framework_sources: index.framework_sources.flattened().into_owned(),
            build_path_requests: index.build_path_requests.clone(),
            build_paths: index.build_paths.clone(),
            raw_syntax: index.raw_syntax.flattened().into_owned(),
            left_out: index.left_out.flattened().into_owned(),
            warnings: index.warnings.clone(),
            partial: false,
            shared: SharedFiles::default(),
        }
        .with_own_reads(index.shared_reads())
    }

    /// The previous index's contents, less every path `changes` names: a rebuild reads
    /// those again, and a warning the previous index carried for one of them goes with it.
    fn carried_from(index: &WorkspaceIndex, changes: &PathChanges) -> Self {
        Self::without(index, &changes.paths().collect())
    }

    /// The contents of `index` less every path of `touched`, and less the warnings of these.
    fn without(index: &WorkspaceIndex, touched: &BTreeSet<&ProjectPath>) -> Self {
        let mut contents = Self {
            files: index.files.flattened().into_owned(),
            text_files: index.text_files.flattened().into_owned(),
            framework_sources: index.framework_sources.flattened().into_owned(),
            build_path_requests: index.build_path_requests.clone(),
            build_paths: index.build_paths.clone(),
            raw_syntax: index.raw_syntax.flattened().into_owned(),
            left_out: index.left_out.flattened().into_owned(),
            warnings: index
                .warnings
                .iter()
                .filter(|warning| !touched.contains(warning.path()))
                .cloned()
                .collect(),
            partial: false,
            shared: SharedFiles::default(),
        };
        for path in touched {
            contents.files.remove(*path);
            contents.text_files.remove(*path);
            contents.framework_sources.remove(*path);
            contents.raw_syntax.remove(*path);
            contents.left_out.remove(*path);
        }
        contents
    }

    /// Whether these contents hold, at every path `changes` names, the record and the
    /// warnings `previous` holds there: a rebuild that read only bytes it already held
    /// changes no file.
    fn holds_as(&self, previous: &WorkspaceIndex, changes: &PathChanges) -> bool {
        changes.paths().all(|path| {
            let state = self
                .files
                .get(path)
                .map(|file| file.file_state())
                .or_else(|| {
                    self.text_files
                        .get(path)
                        .or_else(|| self.framework_sources.get(path))
                        .map(|file| file.file_key.file_state(file.executable))
                })
                .or_else(|| {
                    self.left_out
                        .get(path)
                        .map(|state| state.content.file_state(state.executable))
                });
            let warnings = |warnings: &[WorkspaceIndexWarning]| {
                warnings
                    .iter()
                    .filter(|warning| warning.path() == path)
                    .cloned()
                    .collect::<Vec<_>>()
            };
            self.text_files.get(path).is_none_or(|file| {
                previous.text_files.get(path).is_some_and(|old| {
                    Arc::ptr_eq(&old.content, &file.content)
                        || (file.capture_identity.is_some()
                            && old.capture_identity == file.capture_identity)
                })
            }) && self.left_out.get(path).is_none_or(|file| {
                file.read.is_none_or(|read| read.proven)
                    || previous
                        .left_out
                        .get(path)
                        .is_some_and(|old| Arc::ptr_eq(&old.source, &file.source))
            }) && state == previous.file_state(path)
                && warnings(&self.warnings) == warnings(&previous.warnings)
        })
    }

    /// Whether these contents hold, at every path `changes` names, the text `previous`
    /// holds there, whatever stat the file has now. A path neither of them holds, such as a
    /// new binary file, counts as the same.
    fn indexes_as(&self, previous: &WorkspaceIndex, changes: &PathChanges) -> bool {
        changes.paths().all(|path| {
            let catalog = self.text_files.get(path).map(Arc::as_ref);
            let framework = self.framework_sources.get(path).map(Arc::as_ref);
            let left_out = self
                .left_out
                .get(path)
                .map(|state| (&state.source, state.executable));
            let text = |file: &TextSourceFile| (Arc::clone(&file.content), file.executable);
            catalog.map(text) == previous.text_files.get(path).map(|file| text(file))
                && framework.map(text)
                    == previous.framework_sources.get(path).map(|file| text(file))
                && left_out
                    == previous
                        .left_out
                        .get(path)
                        .map(|state| (&state.source, state.executable))
                && self.files.contains_key(path) == previous.files.get(path).is_some()
        })
    }

    /// Files this build holds so far, syntax-indexed or text alone; every held file
    /// sits in `text_files`.
    pub(crate) fn held_count(&self) -> usize {
        self.text_files.len()
    }

    pub(crate) fn set_partial(&mut self, partial: bool) {
        self.partial = partial;
    }

    pub(crate) fn module_source_paths(
        &self,
        owner: &SymbolNamespace,
        limits: WorkspaceIndexLimits,
        tree: (&dyn Fn(&str) -> bool, &rift_analysis::FolderNames<'_>),
        selected: &BTreeSet<ProjectPath>,
    ) -> Result<BTreeSet<ProjectPath>, RiftError> {
        let documents = self.files.values().map(Arc::as_ref).collect::<Vec<_>>();
        let Some(first) = documents.first() else {
            return Ok(BTreeSet::new());
        };
        let files = documents
            .iter()
            .map(|file| {
                rift_analysis::PackageSource::new(file.path(), file.source())
                    .with_identity(file.file_key())
            })
            .collect::<Vec<_>>();
        let metadata = self
            .text_files
            .iter()
            .chain(&self.framework_sources)
            .filter(|(path, _)| !self.files.contains_key(*path))
            .map(|(_, file)| {
                rift_analysis::PackageSource::new(file.path(), file.content())
                    .with_identity(file.file_key())
            })
            .collect::<Vec<_>>();
        rift_analysis::ModulePlacementInput::workspace(
            owner,
            first.syntax().language(),
            &files,
            &metadata,
            &[],
            (
                limits.files_max(),
                u64::try_from(limits.workspace_bytes_max()).unwrap_or(u64::MAX),
                limits.syntax(),
            ),
        )?
        .module_source_paths(
            &documents,
            tree,
            selected,
            rift_analysis::RequestedSources::ModulesAndTypes,
        )
    }

    /// Holds one cataloged file a provider claims: in both maps when its syntax facts fit
    /// the provider's bounds. A file the provider refuses under one of its bounds keeps
    /// only its file key, so a capture of the tree still agrees with the index, and
    /// `warnings` names it.
    #[cfg(test)]
    pub(crate) fn hold_source_file(
        &mut self,
        text_file: TextSourceFile,
        context_path: &Path,
        provider: &dyn SyntaxProvider,
        syntax: SyntaxLimits,
    ) -> Result<(), RiftError> {
        let parsed = ParsedSource::parse(
            text_file,
            context_path,
            provider,
            (syntax, WORKSPACE_FILES_MAX_DEFAULT),
            None,
            &WorkspaceContentCache::default(),
        );
        self.hold_parsed_source(parsed.text_file, parsed.parsed?);
        Ok(())
    }

    /// Parses `sources` and holds them in the order given, on [`source_parsers`] workers. Of
    /// several files that do not parse, the first one's failure is the answer.
    pub(crate) fn hold_unparsed_sources(
        &mut self,
        sources: Vec<UnparsedSource>,
        limits: WorkspaceIndexLimits,
        cache: &WorkspaceContentCache,
    ) -> Result<(), RiftError> {
        let context = (limits.syntax(), limits.files_max());
        let parse = |(at, (text_file, path, provider)): (usize, UnparsedSource)| {
            let parsed = ParsedSource::parse(text_file, &path, provider, context, None, cache);
            (at, parsed)
        };
        let parsers = source_parsers().min(sources.len());
        let sources = sources.into_iter().enumerate();
        let mut parsed: Vec<_> = if parsers > 1 {
            let waiting = Mutex::new(sources);
            let next = || {
                waiting
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .next()
            };
            let parsers = (0..parsers).into_par_iter();
            parsers
                .flat_map_iter(|_| std::iter::from_fn(&next).map(&parse))
                .collect()
        } else {
            sources.map(parse).collect()
        };
        parsed.sort_unstable_by_key(|(at, _)| *at);
        for (_, ParsedSource { text_file, parsed }) in parsed {
            self.hold_parsed_source(text_file, parsed?);
        }
        Ok(())
    }

    /// Holds one cataloged file with the syntax outcome already read for it. A file the
    /// provider refused under one of its bounds is held as text, since its text still
    /// answers search; any other refusal keeps only its file key.
    fn hold_parsed_source(
        &mut self,
        text_file: TextSourceFile,
        parsed: IndexRead<Arc<IndexedFile>>,
    ) {
        match parsed {
            IndexRead::Included(file) => {
                self.files.insert(file.path().clone(), file);
                self.hold_text_file(text_file);
            }
            IndexRead::Skipped(warning) if warning.holds_text() => {
                self.hold_text_file(text_file);
                record_omitted(&warning);
                self.warnings.push(warning);
            }
            IndexRead::Skipped(warning) => {
                self.left_out
                    .insert(text_file.path().clone(), LeftOutFileState::of(&text_file));
                record_omitted(&warning);
                self.warnings.push(warning);
            }
        }
    }

    /// Reads and parses every source path a provider claimed, in walk order.
    ///
    /// Each batch of [`SOURCE_BATCH_FILES`] paths is read and parsed across the rayon
    /// pool, then held in walk order: `workspace_bytes` counts each kept file before its
    /// parse outcome is held, so the `workspace_bytes_max` refusal and every other failure
    /// name the path a sequential read would name. The workers of a batch together read no
    /// more bytes than the bound leaves, and the fold reads each file they left in its turn.
    #[expect(
        clippy::too_many_arguments,
        reason = "Inputs carry one bounded source-read operation through the batch."
    )]
    fn hold_parsed_sources(
        &mut self,
        root: &Path,
        sources: &[(PathBuf, &'static dyn SyntaxProvider)],
        limits: (WorkspaceIndexLimits, &BuildRead),
        workspace_bytes: &mut usize,
        previous: Option<&WorkspaceIndex>,
        content_cache: &WorkspaceContentCache,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<(), RiftError> {
        for batch in sources.chunks(content_cache.batch_size(SOURCE_BATCH_FILES)) {
            self.hold_parsed_sources_progress(
                root,
                batch,
                limits,
                workspace_bytes,
                previous,
                content_cache,
                (&PreparationProgress::default(), cancelled),
            )
            .map_err(|(_, error)| error)?;
        }
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Inputs carry one bounded source-read operation through the batch."
    )]
    fn hold_parsed_sources_progress(
        &mut self,
        root: &Path,
        sources: &[(PathBuf, &'static dyn SyntaxProvider)],
        (limits, read): (WorkspaceIndexLimits, &BuildRead),
        workspace_bytes: &mut usize,
        previous: Option<&WorkspaceIndex>,
        content_cache: &WorkspaceContentCache,
        (progress, cancelled): (&PreparationProgress, &(dyn Fn() -> bool + Sync)),
    ) -> PreparedBatch {
        let parse = |path: &Path, provider: &dyn SyntaxProvider, read: &BuildRead| {
            ParsedSource::read(
                root,
                path,
                provider,
                (limits, read),
                previous,
                content_cache,
            )
        };
        let ahead = read.ahead(bytes_left(*workspace_bytes, limits));
        let parsed: Vec<Result<IndexRead<ParsedSource>, RiftError>> = sources
            .par_iter()
            .map(|(path, provider)| {
                check_cancelled(cancelled)?;
                let parsed = parse(path, *provider, &ahead);
                progress.found_file();
                parsed
            })
            .collect();
        let mut completed = 0;
        let mut symbols = 0_usize;
        for ((path, provider), parsed) in sources.iter().zip(parsed) {
            if let Err(error) = check_cancelled(cancelled) {
                return Err((completed, error));
            }
            let read = match read_in_turn(parsed, || parse(path, *provider, read)) {
                Ok(read) => read,
                Err(error) => return Err((completed, error)),
            };
            match read {
                IndexRead::Included(ParsedSource { text_file, parsed }) => {
                    let length = text_file.content().len();
                    let bytes_before_file = *workspace_bytes;
                    if let Err(error) = count_workspace_bytes(workspace_bytes, length, path, limits)
                    {
                        return Err((completed, error));
                    }
                    let parsed = match parsed {
                        Ok(parsed) => parsed,
                        Err(error) => {
                            *workspace_bytes = bytes_before_file;
                            return Err((completed, error));
                        }
                    };
                    if let IndexRead::Included(file) = &parsed {
                        symbols += file.syntax().symbols().len();
                    }
                    self.hold_parsed_source(text_file, parsed);
                }
                IndexRead::Skipped(warning) => self.leave_out(warning),
            }
            completed += 1;
        }
        progress.add_symbols(symbols);
        Ok(completed)
    }

    /// Reads every text path, in walk order, batched across the rayon pool the way
    /// [`Self::hold_parsed_sources`] batches sources.
    fn hold_read_texts(
        &mut self,
        root: &Path,
        texts: &[PathBuf],
        limits: (WorkspaceIndexLimits, &BuildRead),
        workspace_bytes: &mut usize,
        previous: (Option<&WorkspaceIndex>, &WorkspaceContentCache),
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<(), RiftError> {
        for batch in texts.chunks(previous.1.batch_size(SOURCE_BATCH_FILES)) {
            self.hold_read_texts_progress(
                root,
                batch,
                limits,
                workspace_bytes,
                previous,
                (&PreparationProgress::default(), cancelled),
            )
            .map_err(|(_, error)| error)?;
        }
        Ok(())
    }

    fn hold_read_texts_progress(
        &mut self,
        root: &Path,
        texts: &[PathBuf],
        (limits, read): (WorkspaceIndexLimits, &BuildRead),
        workspace_bytes: &mut usize,
        (previous, content_cache): (Option<&WorkspaceIndex>, &WorkspaceContentCache),
        (progress, cancelled): (&PreparationProgress, &(dyn Fn() -> bool + Sync)),
    ) -> PreparedBatch {
        let catalog = |path: &Path, read: &BuildRead| {
            catalog_file_beside(root, path, (limits, read), previous, content_cache)
                .map(|file| file.map(|file| read.share_with_base(file)))
        };
        let ahead = read.ahead(bytes_left(*workspace_bytes, limits));
        let files: Vec<Result<IndexRead<TextSourceFile>, RiftError>> = texts
            .par_iter()
            .map(|path| {
                check_cancelled(cancelled)?;
                let file = catalog(path, &ahead);
                progress.found_file();
                file
            })
            .collect();
        let mut completed = 0;
        for (path, file) in texts.iter().zip(files) {
            if let Err(error) = check_cancelled(cancelled) {
                return Err((completed, error));
            }
            let read = match read_in_turn(file, || catalog(path, read)) {
                Ok(read) => read,
                Err(error) => return Err((completed, error)),
            };
            match read {
                IndexRead::Included(text_file) => {
                    let length = text_file.content().len();
                    if let Err(error) = count_workspace_bytes(workspace_bytes, length, path, limits)
                    {
                        return Err((completed, error));
                    }
                    self.hold_text_file(text_file);
                }
                IndexRead::Skipped(warning) => self.leave_out(warning),
            }
            completed += 1;
        }
        Ok(completed)
    }

    /// Reads every lockfile search leaves out, in walk order, keeping each one's file key
    /// alone: the bytes count against `workspace_bytes_max` exactly as a text file's do,
    /// so a request-time capture of the tree agrees with the index.
    fn hold_read_lockfiles(
        &mut self,
        root: &Path,
        lockfiles: &[PathBuf],
        limits: (WorkspaceIndexLimits, &BuildRead),
        workspace_bytes: &mut usize,
        previous: (Option<&WorkspaceIndex>, &WorkspaceContentCache),
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<(), RiftError> {
        self.hold_read_lockfiles_progress(
            root,
            lockfiles,
            limits,
            workspace_bytes,
            previous,
            (&PreparationProgress::default(), cancelled),
        )
        .map(|_| ())
        .map_err(|(_, error)| error)
    }

    fn hold_read_lockfiles_progress(
        &mut self,
        root: &Path,
        lockfiles: &[PathBuf],
        (limits, read): (WorkspaceIndexLimits, &BuildRead),
        workspace_bytes: &mut usize,
        (previous, content_cache): (Option<&WorkspaceIndex>, &WorkspaceContentCache),
        (progress, cancelled): (&PreparationProgress, &(dyn Fn() -> bool + Sync)),
    ) -> PreparedBatch {
        let mut completed = 0;
        for path in lockfiles {
            progress.found_file();
            if let Err(error) = check_cancelled(cancelled) {
                return Err((completed, error));
            }
            match catalog_file_beside(root, path, (limits, read), previous, content_cache) {
                Ok(IndexRead::Included(text_file)) => {
                    let length = text_file.content().len();
                    if let Err(error) = count_workspace_bytes(workspace_bytes, length, path, limits)
                    {
                        return Err((completed, error));
                    }
                    self.hold_lockfile(&text_file);
                }
                Ok(IndexRead::Skipped(warning)) => self.leave_out(warning),
                Err(error) => return Err((completed, error)),
            }
            completed += 1;
        }
        Ok(completed)
    }

    /// Keeps one lockfile search leaves out by its file key alone: the index serves nothing
    /// from it, and the capture and the dependency context still see it move.
    pub(crate) fn hold_lockfile(&mut self, text_file: &TextSourceFile) {
        if text_file.path().as_str().rsplit('/').next() == Some("package-lock.json") {
            self.framework_sources
                .insert(text_file.path().clone(), Arc::new(text_file.clone()));
        }
        self.left_out
            .insert(text_file.path().clone(), LeftOutFileState::of(text_file));
    }

    /// Holds one cataloged file no provider claims.
    pub(crate) fn hold_text_file(&mut self, text_file: TextSourceFile) {
        self.text_files
            .insert(text_file.path().clone(), Arc::new(text_file));
    }

    /// Records one file the catalog read left out.
    pub(crate) fn leave_out(&mut self, warning: WorkspaceIndexWarning) {
        record_omitted(&warning);
        self.warnings.push(warning);
    }

    /// Names each folder a walk of `root` had no permission to list.
    fn leave_out_denied(
        &mut self,
        root: &Path,
        denied: &BTreeSet<PathBuf>,
    ) -> Result<(), RiftError> {
        for folder in denied {
            let folder = served_path(root, folder);
            if is_served(root, &folder) {
                let folder = project_path_below(root, &folder)?;
                self.leave_out(WorkspaceIndexWarning::UnreadableFolder(folder));
            }
        }
        Ok(())
    }

    /// Leaves one held source file out after its declarations were refused: the file
    /// leaves both maps and keeps only its file key, and `warnings` names it. Answers
    /// whether `path` named a held file.
    fn leave_out_held(&mut self, path: &ProjectPath, warning: WorkspaceIndexWarning) -> bool {
        let Some(file) = self.files.remove(path) else {
            return false;
        };
        let state = self.text_files.remove(path).map_or_else(
            || LeftOutFileState::of_indexed(&file),
            |text_file| LeftOutFileState::of(&text_file),
        );
        self.left_out.insert(path.clone(), state);
        record_omitted(&warning);
        self.warnings.push(warning);
        self.sort_warnings();
        true
    }

    /// The same contents with the warnings in project-path order.
    fn sorted(mut self) -> Self {
        self.sort_warnings();
        self
    }

    fn sort_warnings(&mut self) {
        self.warnings
            .sort_by(|left, right| left.path().cmp(right.path()));
    }
}

impl WorkspaceIndexWarning {
    /// Whether the file's declarations are missing from the index. Every warning but an
    /// unresolved framework context names a file left out whole or held as text alone; a
    /// file whose framework context is unresolved keeps its ordinary syntax and every
    /// declaration it holds, and loses only the framework-specific facts.
    #[must_use]
    pub const fn leaves_declarations_out(&self) -> bool {
        !matches!(self, Self::FrameworkContextUnresolved { .. })
    }

    /// Whether a bound left the file's declarations out: the file's byte size or a syntax
    /// provider bound. These declarations are outside the indexed set, as those of a file the
    /// source policy excludes are, so they make no inventory partial, and the build names the
    /// file in the log. The text of a file past a syntax provider bound stays in the index;
    /// see [`Self::holds_text`].
    #[must_use]
    pub const fn is_left_out_by_bound(&self) -> bool {
        matches!(
            self,
            Self::FileTooLarge { .. } | Self::SyntaxTooLarge { .. }
        )
    }

    /// Whether the file leaves the captured inventory short of the indexed set: its
    /// declarations are missing although no bound excluded it.
    #[must_use]
    pub const fn leaves_inventory_partial(&self) -> bool {
        self.leaves_declarations_out() && !self.is_left_out_by_bound()
    }

    /// Whether the file keeps its text in the index: the provider refused it under one of
    /// its bounds, so the file is held as text no declaration was extracted from.
    #[must_use]
    pub const fn holds_text(&self) -> bool {
        matches!(self, Self::SyntaxTooLarge { .. })
    }

    /// The `[providers.syntax]` key whose limit the file is past, or `None` when the bound
    /// that refused it is fixed or is not one of the syntax provider's.
    #[must_use]
    pub fn syntax_limit_key(&self) -> Option<&'static str> {
        let Self::SyntaxTooLarge { error, .. } = self else {
            return None;
        };
        match source_rift_error(error)?.slug() {
            errors::syntax::source_too_large::SLUG
            | errors::syntax::facts_source_too_large::SLUG
            | errors::syntax::facts_text_exceeded::SLUG => Some("max_file"),
            errors::syntax::too_many_syntax_elements::SLUG
            | errors::syntax::facts_count_exceeded::SLUG => Some("max_syntax_elements"),
            errors::syntax::too_deep::SLUG | errors::syntax::facts_depth_exceeded::SLUG => {
                Some("max_depth")
            }
            _ => None,
        }
    }

    /// The file this warning names.
    #[must_use]
    pub fn path(&self) -> &ProjectPath {
        match self {
            Self::FrameworkContextUnresolved { path, .. }
            | Self::InvalidUtf8Source { path, .. }
            | Self::BinarySource(path)
            | Self::Rewritten(path)
            | Self::UnreadableSource(path)
            | Self::UnreadableFolder(path)
            | Self::FileTooLarge { path, .. }
            | Self::SyntaxTooLarge { path, .. }
            | Self::Contribution { path, .. } => path,
        }
    }

    /// Why the file is absent from the index, as the clause that follows its
    /// path.
    #[must_use]
    pub fn reason(&self) -> String {
        match self {
            Self::FrameworkContextUnresolved { detail, .. } => detail.clone(),
            Self::InvalidUtf8Source { .. } => "holds bytes that are not valid UTF-8".to_owned(),
            Self::Rewritten(path) => format!(
                "The server left {} out of the index because it kept changing. To exclude it, add it to `source.exclude` in `rift.toml`.",
                path.as_str()
            ),
            Self::BinarySource(_) => "contains a NUL byte".to_owned(),
            Self::UnreadableSource(_) | Self::UnreadableFolder(_) => {
                "cannot be read: permission denied".to_owned()
            }
            Self::FileTooLarge { error, .. }
            | Self::SyntaxTooLarge { error, .. }
            | Self::Contribution { error, .. } => error.detail(),
        }
    }
}

/// Immutable current-workspace Rust read index.
///
/// Files are keyed by project path and held behind `Arc`, so the next publication can
/// replace the entries one change set names and share every other file with this one.
/// A reader still retains one complete, immutable index.
#[derive(Debug)]
pub struct WorkspaceIndex {
    root: PathBuf,
    owner: SymbolNamespace,
    /// Whether this index holds every file or reads the unchanged ones from a base.
    layer: IndexLayer,
    files: LayeredMap<Arc<IndexedFile>>,
    text_files: LayeredMap<Arc<TextSourceFile>>,
    framework_sources: LayeredMap<Arc<TextSourceFile>>,
    build_path_requests: BTreeSet<rift_protocol::read::ProjectPath>,
    build_paths:
        BTreeMap<rift_protocol::read::ProjectPath, Option<rift_analysis::ArchiveMemberKind>>,
    raw_syntax: LayeredMap<FrameworkFileFacts>,
    left_out: LayeredMap<LeftOutFileState>,
    composition: ProviderComposition,
    limits: WorkspaceIndexLimits,
    language: Arc<WorkspaceLanguagePolicy>,
    frameworks: Arc<rift_analysis::FrameworkContext>,
    lexical_projection_changes: Vec<ProjectPath>,
    content_cache: WorkspaceContentCache,
    text_inclusion: TextFileInclusion,
    /// The tree revision this publication answers for.
    revision: WorkspaceRevision,
    /// The earliest revision since which every rebuild left the indexed text as it was.
    text_revision: WorkspaceRevision,
    /// The store lineage the revision came from, and the Git index reads take identities
    /// from; every rebuild of this index shares it.
    lineage: IndexLineage,
    /// What lets a capture trust the stats this index's reads proved.
    read_proof: ReadProof,
    semantics: Arc<WorkspaceSemantics>,
    documentation: Arc<DocumentationCollection>,
    pub(crate) documentation_declarations: DeclarationFiles,
    /// The documentation layer over `documentation`, built by the first read that projects
    /// onto it; the next publication is a new index and builds its own.
    documentation_layer: OnceLock<Result<Arc<DocumentationLayer<'static>>, RiftError>>,
    symbol_declarations: OnceLock<Result<Arc<SymbolDeclarations>, RiftError>>,
    symbol_view: OnceLock<Result<Arc<WorkspaceSymbolView>, RiftError>>,
    left_out_reads: LeftOutReads,
    candidate_reads: Arc<symbol_view::CandidateReads>,
    canonical_examples: Vec<SymbolAddress>,
    /// The held text files holding a line longer than `[search.text] max_chunk`, found by
    /// the first pattern search that asks; the next publication is a new index and finds
    /// its own.
    split_line_files: OnceLock<BTreeSet<ProjectPath>>,
    /// The held notebooks: this index's own, over its base's unshadowed ones.
    notebooks: LayeredMap<HeldNotebook>,
    warnings: Vec<WorkspaceIndexWarning>,
    /// What this index hands on as it ends. The last field: the ones before it are dropped
    /// first.
    leftover: release::Leftover,
}

pub(crate) const CANONICAL_EXAMPLES_MAX: usize = 2;

/// What the first reads that ask find out about the files an index leaves out; the next
/// publication is a new index and finds its own.
#[derive(Clone, Debug, Default)]
struct LeftOutReads {
    /// Whether one of them leaves the inventory short.
    inventory_partial: OnceLock<bool>,
    /// The files and folders left out for want of permission, with their modules.
    denied_places: OnceLock<Vec<denied_place::DeniedPlace>>,
}

type Binding = (ProjectPath, usize);
type DeclarationRows<K> = Vec<(K, Binding)>;

#[derive(Debug, Default)]
struct SymbolDeclarations {
    /// The files holding a declaration without identity, by language segment and by the
    /// package of the file. A language stays complete for the packages it does not name;
    /// `None` is a file of unknown package and leaves the whole language incomplete.
    incomplete: BTreeMap<String, BTreeMap<Option<String>, BTreeSet<Option<ProjectPath>>>>,
    /// Sorted by key, then by definition rank. Most keys have a single binding.
    canonical: DeclarationRows<SymbolAddress>,
    provider: DeclarationRows<rift_core::ProviderSymbolId>,
    /// The record each symbol has in the graph of this directory's own files; `None` when
    /// independent records share it.
    objects: BTreeMap<SymbolAddress, Option<usize>>,
    /// The object of each of those records, assembled when it is first read. An overlay
    /// reads the ones of its base from the base's directory, so an edit assembles none of
    /// them again.
    records: Option<RecordObjects>,
    /// One slot per declaration, in the file's syntax order.
    addresses: BTreeMap<ProjectPath, Box<[Option<SymbolAddress>]>>,
    /// The base's directory an overlay reads for every path it does not shadow. The maps
    /// above then hold the overlay's own files alone.
    under: Option<DeclarationsUnder>,
}

impl SymbolDeclarations {
    /// Records a declaration without identity in `file`: against its package when the file
    /// has one, otherwise against its whole language.
    fn record_incomplete(
        &mut self,
        language: String,
        package: Option<&str>,
        file: Option<ProjectPath>,
    ) {
        self.incomplete
            .entry(language)
            .or_default()
            .entry(package.map(str::to_owned))
            .or_default()
            .insert(file);
    }

    /// Whether no declaration of `language` lacks identity, in any package.
    fn language_complete(&self, language: &Language) -> bool {
        !self.incomplete.contains_key(&language.identity_segment())
    }

    fn semantic_language_complete(&self, language: &Language) -> bool {
        !self
            .incomplete
            .keys()
            .any(|segment| match Language::from_identity_segment(segment) {
                Ok(incomplete) => incomplete.name == language.name,
                Err(_) => true,
            })
    }

    /// Whether exact absence of `identity` is decidable: its language has no file of
    /// unknown package lacking identity, and its own package, the first path component of
    /// a local identity, is not incomplete.
    fn exact_complete(&self, identity: &SymbolAddress) -> bool {
        let language = identity.language();
        let path = identity.path();
        self.incomplete
            .get(&language.identity_segment())
            .is_none_or(|packages| {
                !packages.contains_key(&None)
                    && path
                        .as_components()
                        .first()
                        .is_some_and(|package| !packages.contains_key(&Some(package.clone())))
            })
    }
}

/// The symbol of the record one declaration belongs to, as the directory build knows it.
enum DeclaredRecord<'a> {
    /// The record has this identity and assembles to its one object.
    Identified(&'a SymbolAddress),
    /// The record assembles with portable facts and has no identity.
    Unidentified,
    /// The records do not answer; the declaration is assembled on its own.
    Unknown,
}

impl SymbolDeclarations {
    /// The established symbol one declaration binds.
    pub(super) fn address(&self, path: &ProjectPath, position: usize) -> Option<&SymbolAddress> {
        self.addresses
            .get(path)
            .and_then(|rows| rows.get(position))
            .and_then(Option::as_ref)
            .or_else(|| self.address_below(path, position))
    }

    fn object_positions<'a>(
        identities: impl Iterator<Item = Option<&'a SymbolAddress>>,
    ) -> BTreeMap<SymbolAddress, Option<usize>> {
        let mut positions = BTreeMap::new();
        for (position, identity) in identities.enumerate() {
            let Some(identity) = identity else {
                continue;
            };
            positions
                .entry(identity.clone())
                .and_modify(|held| *held = None)
                .or_insert(Some(position));
        }
        positions
    }
}

/// The bounds and the work of the search rows a checkout writes.
type CheckoutProjections<'work> = (
    crate::repository_generation::RepositoryLexicalBounds,
    crate::repository_generation::PublicationWork<'work>,
);

/// Where a checkout reports the files it wrote, and what stops it.
type CheckoutProgress<'work> = (
    &'work Arc<crate::FileProgress>,
    &'work (dyn Fn() -> bool + 'work),
);

impl WorkspaceIndex {
    /// Scans visible regular files below workspace root.
    ///
    /// Hard floor, ignore rules, and source policy apply once. Every valid UTF-8
    /// file without a NUL byte enters baseline content catalog. Registered providers add
    /// syntax facts to same file identity.
    ///
    /// # Errors
    ///
    /// Returns `RiftError` for invalid root, I/O, syntax, invalid
    /// source pattern, or exceeded workspace bound.
    pub fn build(
        root: &Path,
        limits: WorkspaceIndexLimits,
        visibility: &SourceVisibility,
        text_inclusion: &TextFileInclusion,
    ) -> Result<Self, RiftError> {
        Self::build_with_languages(
            root,
            limits,
            visibility,
            text_inclusion,
            &LanguageFileSelections::default(),
        )
    }

    /// Scans visible regular files using configured language entries.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for invalid configuration, I/O, syntax,
    /// or exceeded workspace bounds.
    pub fn build_with_languages(
        root: &Path,
        limits: WorkspaceIndexLimits,
        visibility: &SourceVisibility,
        text_inclusion: &TextFileInclusion,
        languages: &LanguageFileSelections,
    ) -> Result<Self, RiftError> {
        Self::build_with_languages_cancellable(
            root,
            limits,
            visibility,
            text_inclusion,
            languages,
            &|| false,
        )
    }

    /// Scans visible regular files with configured language entries, checking `cancelled`
    /// between discovered and parsed files.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for invalid configuration, I/O, syntax,
    /// exceeded bounds, or cancellation.
    pub fn build_with_languages_cancellable(
        root: &Path,
        limits: WorkspaceIndexLimits,
        visibility: &SourceVisibility,
        text_inclusion: &TextFileInclusion,
        languages: &LanguageFileSelections,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Self, RiftError> {
        Self::build_with_languages_cancellable_and_cache(
            root,
            limits,
            visibility,
            text_inclusion,
            languages,
            &WorkspaceContentCache::default(),
            cancelled,
        )
    }

    /// Scans visible regular files with shared content and syntax facts from `cache`.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the root, bounds, file contents, or cancellation
    /// prevents the scan from completing.
    pub fn build_with_languages_cancellable_and_cache(
        root: &Path,
        limits: WorkspaceIndexLimits,
        visibility: &SourceVisibility,
        text_inclusion: &TextFileInclusion,
        languages: &LanguageFileSelections,
        cache: &WorkspaceContentCache,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Self, RiftError> {
        Self::build_with_owner(
            (root, SymbolNamespace::Local),
            limits,
            visibility,
            text_inclusion,
            languages,
            Some(cache),
            cancelled,
        )
    }

    /// Scans visible regular files for their declarations alone, with shared content and
    /// syntax facts from `cache`. Every declaration has the address and the facts it has in an
    /// index of the same files that resolves their uses; this one holds no use of any.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the root, bounds, file contents, or cancellation prevents
    /// the scan from completing.
    pub fn build_declarations(
        root: &Path,
        limits: WorkspaceIndexLimits,
        visibility: &SourceVisibility,
        text_inclusion: &TextFileInclusion,
        languages: &LanguageFileSelections,
        (cache, cancelled): (&WorkspaceContentCache, &(dyn Fn() -> bool + Sync)),
    ) -> Result<Self, RiftError> {
        Self::built(
            (root, SymbolNamespace::Local),
            (limits, StaticUses::LeftOut),
            visibility,
            text_inclusion,
            languages,
            Some(cache),
            cancelled,
        )
    }

    /// Scans captured sources under a fixed local owner.
    ///
    /// # Errors
    /// Returns [`RiftError`] for invalid owner, root, configuration, bounds, or cancellation.
    pub fn build_with_owner(
        (root, owner): (&Path, SymbolNamespace),
        limits: WorkspaceIndexLimits,
        visibility: &SourceVisibility,
        text_inclusion: &TextFileInclusion,
        languages: &LanguageFileSelections,
        cache: Option<&WorkspaceContentCache>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Self, RiftError> {
        Self::built(
            (root, owner),
            (limits, StaticUses::Resolved),
            visibility,
            text_inclusion,
            languages,
            cache,
            cancelled,
        )
    }

    fn built(
        (root, owner): (&Path, SymbolNamespace),
        (limits, uses): (WorkspaceIndexLimits, StaticUses),
        visibility: &SourceVisibility,
        text_inclusion: &TextFileInclusion,
        languages: &LanguageFileSelections,
        cache: Option<&WorkspaceContentCache>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Self, RiftError> {
        validate_project_owner(&owner)?;
        let root = canonical_root(root)?;
        let cache = cache.cloned().unwrap_or_default();
        let rules = cache.path_rules.load(
            &root,
            limits,
            visibility,
            (text_inclusion, languages),
            None,
            cancelled,
        )?;
        let language = Arc::clone(&rules.language);
        cache.on_workers(|| {
            Self::scanned(
                (root, owner),
                (limits, uses),
                visibility,
                (language, Some(&rules)),
                text_inclusion,
                (None, None),
                &cache,
                cancelled,
            )
        })
    }

    /// Builds the next index from a whole scan of the tree under `visibility`, sharing every
    /// source file whose bytes and executable bit this index already parsed.
    ///
    /// A folder created or removed, a directory renamed, or an ignore file rewritten names
    /// no set of files a rebuild could read alone, so the whole tree is walked and every
    /// visible file read again, under the visibility the ignore files decide
    /// now. Parsing is what the scan saves: a file this index parsed from the same bytes is
    /// shared, not parsed again. An overlay stays one of its base: a file whose bytes equal
    /// the base's is the base's, whatever its stat says. The caller keeps this index's language
    /// entries, bounds, and text selection, so it rescans only when index-owned configuration
    /// is unchanged; a configuration change takes a full build instead.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for I/O, syntax, or an exceeded bound, exactly as a
    /// full build does.
    pub fn rescanned(&self, visibility: &SourceVisibility) -> Result<Self, RiftError> {
        self.rescanned_cancellable(visibility, &|| false)
    }

    /// Rescans the workspace, checking `cancelled` between discovered and parsed files.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for I/O, syntax, exceeded bounds, or cancellation.
    pub fn rescanned_cancellable(
        &self,
        visibility: &SourceVisibility,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Self, RiftError> {
        let mut rescanned = self.content_cache.on_workers(|| {
            Self::scanned(
                (self.root.clone(), self.owner.clone()),
                (self.limits, StaticUses::Resolved),
                visibility,
                (Arc::clone(&self.language), None),
                &self.text_inclusion,
                (Some(self), None),
                &self.content_cache,
                cancelled,
            )
        })?;
        if rescanned.indexes_text_of(self) {
            rescanned.text_revision = self.text_revision;
        }
        Ok(rescanned)
    }

    /// The revision of the text in a rebuild of this index that moved to `revision`:
    /// `same_text` tells whether the rebuild left the indexed text as it was.
    const fn text_revision_at(
        &self,
        revision: WorkspaceRevision,
        same_text: bool,
    ) -> WorkspaceRevision {
        if same_text {
            self.text_revision
        } else {
            revision
        }
    }

    /// Whether this index holds the files `previous` holds with the same text, whatever stat
    /// they have now. Compares every file; contents that both share compare by pointer.
    fn indexes_text_of(&self, previous: &Self) -> bool {
        let same_text = |files: &LayeredMap<Arc<TextSourceFile>>,
                         before: &LayeredMap<Arc<TextSourceFile>>| {
            files
                .iter()
                .map(|(path, file)| (path, &file.content, file.executable))
                .eq(before
                    .iter()
                    .map(|(path, file)| (path, &file.content, file.executable)))
        };
        let left_out = |index: &Self| {
            index
                .left_out
                .iter()
                .map(|(path, state)| (path.clone(), Arc::clone(&state.source), state.executable))
                .collect::<Vec<_>>()
        };
        same_text(&self.text_files, &previous.text_files)
            && same_text(&self.framework_sources, &previous.framework_sources)
            && left_out(self) == left_out(previous)
            && self
                .files
                .iter()
                .map(|(path, _)| path)
                .eq(previous.files.iter().map(|(path, _)| path))
            && self.observed_builds() == previous.observed_builds()
    }

    /// Rescans the workspace as an overlay of `base`, checking `cancelled` between
    /// discovered and parsed files. `base` is the publication that replaces the base this
    /// index lies over, or the one an index that holds every file is laid over.
    ///
    /// The differing set is computed again against `base`: a file this index holds that
    /// `base` holds under the same bytes is taken from `base`, a file whose identity did not
    /// move is shared with this index and not parsed again, and the edges of the files that
    /// still differ are resolved against `base`. The result holds no reference to the base
    /// this index lay over, and holds every file itself when more than half of the tree
    /// would be resolved again. Answers `None` when `base` was derived under other inputs
    /// than this index: the caller then keeps this index.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for I/O, syntax, an exceeded bound, or cancellation, exactly as
    /// a rescan does.
    pub fn rebased_cancellable(
        &self,
        base: &WorkspaceBase,
        visibility: &SourceVisibility,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Option<Self>, RiftError> {
        if !self.accepts_base(base.index()) {
            return Ok(None);
        }
        self.content_cache
            .on_workers(|| {
                Self::scanned(
                    (self.root.clone(), self.owner.clone()),
                    (self.limits, StaticUses::Resolved),
                    visibility,
                    (Arc::clone(&self.language), None),
                    &self.text_inclusion,
                    (Some(self), Some(base)),
                    &self.content_cache,
                    cancelled,
                )
            })
            .map(Some)
    }

    /// Whether `base`, an index of another root, was derived under the inputs this index
    /// was, so this index's files and facts stay valid laid over it.
    fn accepts_base(&self, base: &Self) -> bool {
        self.owner == base.owner
            && self.limits == base.limits
            && self.text_inclusion == base.text_inclusion
            && self.language.selects_as(&base.language)
            && self.composition.id() == base.composition.id()
            && self.composition.steps() == base.composition.steps()
            && base.under().is_none()
    }

    /// Walks, reads, and parses every visible file under `root`, sharing what `previous`
    /// parsed from the same bytes.
    #[expect(
        clippy::too_many_arguments,
        reason = "Inputs define one workspace scan and its cancellation boundary."
    )]
    fn scanned(
        (root, owner): (PathBuf, SymbolNamespace),
        (limits, uses): (WorkspaceIndexLimits, StaticUses),
        visibility: &SourceVisibility,
        (language, initial): (Arc<WorkspaceLanguagePolicy>, Option<&Arc<SelectionRules>>),
        text_inclusion: &TextFileInclusion,
        (previous, rebase): (Option<&Self>, Option<&WorkspaceBase>),
        content_cache: &WorkspaceContentCache,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Self, RiftError> {
        check_cancelled(cancelled)?;
        let lineage = previous.map_or_else(|| IndexLineage::open(&root), Self::shared_lineage);
        let read = lineage.read(&root);
        let reusable = previous.map(Self::reuse_basis);
        let classified = scan_paths(
            (&root, limits),
            (visibility, &language, initial),
            (content_cache, cancelled),
        )?;
        if let Some(base) = rebase.or_else(|| previous.and_then(Self::under).map(|(base, _)| base))
        {
            // A rebase takes the files Git proves clean from the new base, as a build over
            // it does. A scan over the same base reads every file, so it finds a write that no
            // stat shows.
            let read = read.beside(rebase.map(|base| Arc::clone(base.index())));
            return Self::scanned_over(
                base,
                (root, owner),
                &classified,
                (limits, language, text_inclusion),
                (previous, &read),
                (content_cache, lineage, composition()?),
                cancelled,
            );
        }
        let (
            BuiltContents {
                files,
                text_files,
                framework_sources,
                build_path_requests,
                build_paths,
                raw_syntax,
                left_out,
                warnings,
                semantics,
            },
            frameworks,
            (revision, read_proof),
        ) = Self::scan_contents(
            (&root, &owner),
            &classified,
            (limits, uses),
            &language,
            (previous, reusable),
            (content_cache, &lineage, &read),
            cancelled,
        )?;
        let (declarations, canonical_examples) = accepted_declarations(
            &files,
            &semantics,
            &owner,
            AttachmentSelection::Scan,
            reusable.map(|index| &index.documentation_declarations),
        );
        let (documentation, notebooks) = crate::documentation::build(
            &files,
            &text_files,
            declarations.inputs(),
            &documentation_selection(text_inclusion)?,
            checked_chunk_bytes_max(text_inclusion.chunk_bytes_max()),
            reusable_documentation(reusable),
            cancelled,
        )?;
        let lexical_projection_changes = previous.map_or_else(Vec::new, |prior| {
            prior.projection_changes(&files, &raw_syntax, &frameworks)
        });
        Ok(Self {
            documentation_declarations: declarations.into_filed(),
            layer: IndexLayer::Whole,
            root,
            owner,
            files: files.into(),
            text_files: text_files.into(),
            framework_sources: framework_sources.into(),
            build_path_requests,
            build_paths,
            raw_syntax: raw_syntax.into(),
            left_out: left_out.into(),
            composition: composition()?,
            limits,
            language,
            frameworks,
            lexical_projection_changes,
            content_cache: content_cache.clone(),
            text_inclusion: text_inclusion.clone(),
            revision,
            text_revision: revision,
            lineage,
            read_proof,
            semantics: Arc::new(semantics),
            documentation: Arc::new(documentation),
            documentation_layer: OnceLock::new(),
            symbol_declarations: OnceLock::new(),
            symbol_view: OnceLock::new(),
            left_out_reads: LeftOutReads::default(),
            candidate_reads: Arc::default(),
            canonical_examples,
            split_line_files: OnceLock::new(),
            notebooks: notebooks.into(),
            warnings,
            leftover: release::Leftover::default(),
        })
    }

    fn scan_contents(
        (root, owner): (&Path, &SymbolNamespace),
        classified: &DiscoveredPaths,
        (limits, uses): (WorkspaceIndexLimits, StaticUses),
        language: &WorkspaceLanguagePolicy,
        (previous, reusable): (Option<&Self>, Option<&Self>),
        (content_cache, lineage, read): (&WorkspaceContentCache, &IndexLineage, &BuildRead),
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<ScannedContents, RiftError> {
        rift_tracing::traced!(component = "index", operation = "index.parse", {
            let mut contents = IndexContents::held_scan(
                root,
                classified,
                (limits, read),
                (previous, content_cache),
                cancelled,
            )?;
            contents.set_partial(uses == StaticUses::LeftOut);
            let revision = lineage.next()?;
            contents
                .build_with_frameworks(
                    (root, owner),
                    language,
                    limits,
                    reusable,
                    content_cache,
                    cancelled,
                )
                .map(|(built, frameworks)| (built, frameworks, (revision, read.proof())))
        })
    }

    /// Scans the tree as an overlay of `base`: the files that differ from it are derived and
    /// held, and every other fact is the base's. The overlay widens or builds whole exactly
    /// as a build over the same base does.
    ///
    /// A file is the base's when it shares the base's bytes. A `previous` index that holds
    /// every file, or lies over the whole index of another checkout than `base`, shares
    /// other bytes instead, so the tree is then read beside the base alone, and the files
    /// that differ from it are parsed again.
    fn scanned_over(
        base: &WorkspaceBase,
        (root, owner): (PathBuf, SymbolNamespace),
        classified: &DiscoveredPaths,
        (limits, language, text_inclusion): (
            WorkspaceIndexLimits,
            Arc<WorkspaceLanguagePolicy>,
            &TextFileInclusion,
        ),
        (previous, read): (Option<&Self>, &BuildRead),
        (content_cache, lineage, composition): (
            &WorkspaceContentCache,
            IndexLineage,
            ProviderComposition,
        ),
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Self, RiftError> {
        let shared = previous
            .filter(|previous| {
                previous
                    .under()
                    .is_some_and(|(held, _)| held.index().root() == base.index().root())
            })
            .unwrap_or(base.index());
        // The base can be the index of another checkout, whose stats tell nothing of the files
        // here: where Git proves nothing, the text tells that a file is the base's.
        let read = &read.sharing(base.index());
        let mut contents =
            rift_tracing::traced!(component = "index", operation = "index.parse", {
                IndexContents::held_scan(
                    &root,
                    classified,
                    (limits, read),
                    (Some(shared), content_cache),
                    cancelled,
                )
            })?;
        contents.capture_build_paths(&root, limits, (content_cache, cancelled))?;
        let mut scanned = Self::built_over(
            base,
            (root, owner),
            &contents,
            (
                composition,
                limits,
                language,
                text_inclusion.clone(),
                (content_cache.clone(), lineage, read.proof()),
            ),
            (previous, None),
            cancelled,
        )?;
        if let Some(prior) = previous {
            scanned.lexical_projection_changes = prior.projection_changes(
                &scanned.files.flattened(),
                &scanned.raw_syntax.flattened(),
                &scanned.frameworks,
            );
        }
        Ok(scanned)
    }

    /// The index whose derived facts, such as semantics and declarations, a scan of this
    /// tree reuses: this index, or the base an overlay reads them from. The files an
    /// overlay holds are shared through the overlay itself.
    fn reuse_basis(&self) -> &Self {
        self.under().map_or(self, |(base, _)| &**base.index())
    }

    /// The lineage a build after this index goes on with.
    fn shared_lineage(&self) -> IndexLineage {
        self.lineage.clone()
    }

    /// The content this index holds at `path` under the content key `file identity` and the same
    /// executable bit, when it holds one.
    fn held_content(
        &self,
        path: &ProjectPath,
        file_key: &FileKey,
        executable: bool,
    ) -> Option<Arc<String>> {
        if let Some(file) = self.files.get(path) {
            return (file.file_key() == file_key && file.executable() == executable)
                .then(|| Arc::clone(file.source_content()));
        }
        let Some(text) = self
            .text_files
            .get(path)
            .or_else(|| self.framework_sources.get(path))
        else {
            let state = self.left_out.get(path)?;
            return (&state.content == file_key && state.executable == executable)
                .then(|| Arc::clone(&state.source));
        };
        (text.file_key() == file_key && text.executable() == executable)
            .then(|| Arc::clone(&text.content))
    }

    /// The file this index parsed from the same bytes, with the same executable bit, at
    /// the same path, when there is one.
    fn parsed_as(&self, text_file: &TextSourceFile) -> Option<Arc<IndexedFile>> {
        let held = self.files.get(text_file.path())?;
        let same_capture = text_file.capture_identity.is_some()
            && held.capture_identity() == text_file.capture_identity;
        let same_content = Arc::ptr_eq(held.source_content(), &text_file.content);
        if !(same_capture || same_content) || held.executable() != text_file.executable() {
            return None;
        }
        (held.file_key() == text_file.file_key()).then(|| Arc::clone(held))
    }

    /// Builds the next index by reading only the paths `changes` names, sharing every
    /// other file with this one.
    ///
    /// The caller resolved `changes` against this index's own file keys under the same
    /// visibility policy this index was built with, so a path here is already one the
    /// workspace includes; a configuration change takes a full rebuild and the whole scan
    /// instead. Work is one read and one parse per named path plus one map clone,
    /// against a whole scan's read and parse of every visible file.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for I/O, syntax, or an exceeded bound, exactly as a
    /// whole scan does. A named path the filesystem no longer holds is dropped rather than
    /// refused: the observation that named it has already been superseded by the deletion.
    /// So is a named path that is a link or lies below one, which a whole scan leaves out.
    /// A named path whose bytes are not UTF-8 is dropped the same way a whole scan drops
    /// one, and a warning naming it replaces any warning the previous index carried for
    /// that path.
    pub fn rebuilt(&self, changes: &PathChanges) -> Result<Self, RiftError> {
        self.rebuilt_cancellable(changes, &|| false)
    }

    /// Builds the named-path index, checking `cancelled` between paths and at each phase
    /// boundary after them: during framework context, before the semantics graph,
    /// before declarations, documentation collection, and symbol documents.
    ///
    /// The phases after the named paths cover every held file, so they are where a
    /// one-path rebuild spends its time, and a caller that no longer wants the result
    /// stops it between two of them.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for I/O, syntax, exceeded bounds, or cancellation.
    pub fn rebuilt_cancellable(
        &self,
        changes: &PathChanges,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Self, RiftError> {
        let mut contents = IndexContents::carried_from(self, changes);
        let read = self.lineage.read(&self.root);
        self.read_changed_paths(changes, &mut contents, &read, cancelled)?;
        check_cancelled(cancelled)?;
        if let Some((base, _)) = self.under() {
            return self.rebuilt_over(base, contents, (changes, &read), cancelled);
        }
        let revision = if contents.holds_as(self, changes) {
            self.revision
        } else {
            self.lineage.next()?
        };
        let same_text = contents.indexes_as(self, changes);
        let read_proof = self.read_proof.extended(read.proof());
        let frameworks = self.incremental_frameworks(&mut contents, changes, cancelled)?;
        rift_tracing::traced!(
            component = "index",
            operation = "index.incremental_build_paths",
            {
                contents.capture_build_paths(
                    &self.root,
                    self.limits,
                    (&self.content_cache, cancelled),
                )
            }
        )?;
        let BuiltContents {
            files,
            text_files,
            framework_sources,
            build_path_requests,
            build_paths,
            raw_syntax,
            left_out,
            warnings,
            semantics,
        } = built_contents_with_owner(
            (&self.root, &self.owner),
            contents.sorted(),
            self.limits,
            Some(self.semantics.as_ref()),
            (&self.content_cache, cancelled),
        )?;
        check_cancelled(cancelled)?;
        let (declarations, canonical_examples) = accepted_declarations(
            &files,
            &semantics,
            &self.owner,
            AttachmentSelection::DuringAdmission,
            Some(&self.documentation_declarations),
        );
        check_cancelled(cancelled)?;
        let (documentation, notebooks) =
            self.rebuild_documentation(&files, &text_files, &declarations, cancelled)?;
        let documentation_declarations = declarations.into_filed();
        check_cancelled(cancelled)?;
        let lexical_projection_changes = self.projection_changes(&files, &raw_syntax, &frameworks);
        let candidate_reads = self
            .candidate_reads
            .after(self.semantics.graph(), semantics.graph());
        let text_revision =
            self.text_revision_at(revision, same_text && build_paths == self.build_paths);
        Ok(Self {
            layer: IndexLayer::Whole,
            root: self.root.clone(),
            owner: self.owner.clone(),
            files: files.into(),
            text_files: text_files.into(),
            framework_sources: framework_sources.into(),
            build_path_requests,
            build_paths,
            raw_syntax: raw_syntax.into(),
            left_out: left_out.into(),
            composition: composition()?,
            limits: self.limits,
            language: Arc::clone(&self.language),
            frameworks,
            lexical_projection_changes,
            content_cache: self.content_cache.clone(),
            text_inclusion: self.text_inclusion.clone(),
            revision,
            text_revision,
            lineage: self.lineage.clone(),
            read_proof,
            semantics: Arc::new(semantics),
            documentation,
            documentation_declarations,
            documentation_layer: OnceLock::new(),
            symbol_declarations: OnceLock::new(),
            symbol_view: OnceLock::new(),
            left_out_reads: LeftOutReads::default(),
            candidate_reads,
            canonical_examples,
            split_line_files: OnceLock::new(),
            notebooks: notebooks.into(),
            warnings,
            leftover: release::Leftover::default(),
        })
    }

    /// Collects documentation from held files under a new selection. An overlay needs
    /// the same selection on its base, including pages that have no entry in the overlay.
    ///
    /// # Errors
    /// Returns the selection, collection or cancellation failure.
    pub fn reselect_documentation(
        &self,
        selection: &rift_protocol::documentation::DocumentationConfiguration,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Self, RiftError> {
        check_cancelled(cancelled)?;
        let text_inclusion = self
            .text_inclusion
            .clone()
            .with_documentation(selection.clone());
        let files = self.files.own();
        let (declarations, _) = accepted_declarations(
            files,
            &self.semantics,
            &self.owner,
            AttachmentSelection::DuringAdmission,
            Some(&self.documentation_declarations),
        );
        let (documentation, notebooks) = crate::documentation::build(
            files,
            self.text_files.own(),
            declarations.inputs(),
            &documentation_selection(&text_inclusion)?,
            checked_chunk_bytes_max(text_inclusion.chunk_bytes_max()),
            reusable_documentation(Some(self)),
            cancelled,
        )?;
        let layer = self.layer.reselect_documentation(selection, cancelled)?;
        Ok(Self {
            files: self.files.with_layer(&layer),
            text_files: self.text_files.with_layer(&layer),
            framework_sources: self.framework_sources.with_layer(&layer),
            raw_syntax: self.raw_syntax.with_layer(&layer),
            left_out: self.left_out.with_layer(&layer),
            notebooks: self.notebooks.with_entries(&layer, notebooks),
            layer,
            root: self.root.clone(),
            owner: self.owner.clone(),
            build_path_requests: self.build_path_requests.clone(),
            build_paths: self.build_paths.clone(),
            composition: self.composition.clone(),
            limits: self.limits,
            language: Arc::clone(&self.language),
            frameworks: Arc::clone(&self.frameworks),
            lexical_projection_changes: self.lexical_projection_changes.clone(),
            content_cache: self.content_cache.clone(),
            text_inclusion,
            revision: self.revision,
            text_revision: self.text_revision,
            lineage: self.lineage.clone(),
            read_proof: self.read_proof.clone(),
            semantics: Arc::clone(&self.semantics),
            documentation: Arc::new(documentation),
            documentation_declarations: declarations.into_filed(),
            documentation_layer: OnceLock::new(),
            symbol_declarations: self.symbol_declarations.clone(),
            symbol_view: self.symbol_view.clone(),
            left_out_reads: self.left_out_reads.clone(),
            candidate_reads: Arc::clone(&self.candidate_reads),
            canonical_examples: self.canonical_examples.clone(),
            split_line_files: self.split_line_files.clone(),
            warnings: self.warnings.clone(),
            leftover: release::Leftover::default(),
        })
    }

    /// Builds the next index of this checkout as [`Self::rebuilt_cancellable`] does, and
    /// shares every fact of the files `changes` leaves alone with this one.
    ///
    /// An index that holds every file becomes the base of the next one, which derives and
    /// holds the changed files. The declaration directory, the symbol view, the
    /// documentation and the use directory this index built answer for the other files, so
    /// neither this build nor its first read derives them again. An overlay stays over the
    /// base it has.
    ///
    /// The caller passes a complete index: one that holds a part of the sources is no base.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] as [`Self::rebuilt_cancellable`] does.
    pub fn edited_cancellable(
        self: &Arc<Self>,
        changes: &PathChanges,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Self, RiftError> {
        if changes.is_empty() || self.under().is_some() {
            return self.rebuilt_cancellable(changes, cancelled);
        }
        let mut contents = IndexContents::carried_from(self, changes);
        let read = self.lineage.read(&self.root);
        self.read_changed_paths(changes, &mut contents, &read, cancelled)?;
        check_cancelled(cancelled)?;
        let base = WorkspaceBase::new(None, Arc::clone(self));
        self.rebuilt_over(&base, contents, (changes, &read), cancelled)
    }

    /// Builds the next index of this checkout over `base`: the whole index an earlier
    /// publication of this checkout was folded into, or a newer one of the main checkout.
    /// Every file this index holds as `base` does is read from there, and the files of
    /// `changes` are read again. Nothing else is read from the disk. Answers `None` when
    /// `base` was derived under other inputs.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] as [`Self::rebuilt_cancellable`] does.
    pub fn edited_over_cancellable(
        &self,
        base: &WorkspaceBase,
        changes: &PathChanges,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Option<Self>, RiftError> {
        if !self.accepts_base(base.index()) {
            return Ok(None);
        }
        let mut contents = IndexContents::carried_from(self, changes);
        let read = self.lineage.read(&self.root);
        self.read_changed_paths(changes, &mut contents, &read, cancelled)?;
        check_cancelled(cancelled)?;
        self.rebuilt_over(base, contents, (changes, &read), cancelled)
            .map(Some)
    }

    /// The tree this index holds, laid over `base`: it answers for the same revision, and
    /// reads from `base` every file both hold alike. No file is read from the disk. Answers
    /// `None` when `base` was derived under other inputs.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] as [`Self::rebuilt_cancellable`] does.
    pub fn relaid_over(
        &self,
        base: &WorkspaceBase,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Option<Self>, RiftError> {
        let laid = self.edited_over_cancellable(base, &PathChanges::default(), cancelled)?;
        Ok(laid.map(|mut laid| {
            laid.revision = self.revision;
            laid.text_revision = self.text_revision;
            laid
        }))
    }

    /// The overlay of `base` that holds the tree `contents` describes, the files this index
    /// held with the changed paths read again.
    fn rebuilt_over(
        &self,
        base: &WorkspaceBase,
        mut contents: IndexContents,
        (changes, read): (&PathChanges, &BuildRead),
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Self, RiftError> {
        // Asked before the files the base holds alike are taken from there.
        let same_tree = contents.holds_as(self, changes);
        let same_text = contents.indexes_as(self, changes);
        let touched = changes.paths().collect::<BTreeSet<_>>();
        // What this index holds over its own base tells nothing of another one: a file edited
        // back since a fold differs from the fold alone.
        let same_base = self.under().map_or(
            std::ptr::eq(self, &raw const **base.index()),
            |(held, _)| Arc::ptr_eq(held.index(), base.index()),
        );
        contents.take_equal_files(base.index(), same_base.then_some(&touched));
        let edit = overlay::EditedPaths {
            near: same_base.then(|| self.paths_near(&touched)),
            read_again: &touched,
            reads: self.shared_reads(),
            resolved: None,
        };
        rift_tracing::traced!(
            component = "index",
            operation = "index.incremental_build_paths",
            {
                contents.capture_build_paths(
                    &self.root,
                    self.limits,
                    (&self.content_cache, cancelled),
                )
            }
        )?;
        let mut rebuilt = Self::built_over(
            base,
            (self.root.clone(), self.owner.clone()),
            &contents,
            (
                composition()?,
                self.limits,
                Arc::clone(&self.language),
                self.text_inclusion.clone(),
                (
                    self.content_cache.clone(),
                    self.lineage.clone(),
                    self.read_proof.extended(read.proof()),
                ),
            ),
            (Some(self), Some(&edit)),
            cancelled,
        )?;
        // The overlay holds the changed files alone, so the paths its projections moved
        // are found over the tree both publications answer for.
        rebuilt.lexical_projection_changes = rift_tracing::traced!(
            component = "index",
            operation = "index.projection_changes",
            {
                self.projection_changes(
                    &rebuilt.files.flattened(),
                    &rebuilt.raw_syntax.flattened(),
                    &rebuilt.frameworks,
                )
            }
        );
        // A rebuild that names no file, or read again what this index holds, holds the tree
        // this index does. No row moves, so it answers for the revision the store already holds.
        if same_tree {
            rebuilt.revision = self.revision;
        }
        if same_text && rebuilt.observed_builds() == self.observed_builds() {
            rebuilt.text_revision = self.text_revision;
        }
        Ok(rebuilt)
    }

    /// The framework context of a rebuild: the held context while no changed path bears
    /// on it, and otherwise the context applied again over the changed contents.
    fn incremental_frameworks(
        &self,
        contents: &mut IndexContents,
        changes: &PathChanges,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Arc<rift_analysis::FrameworkContext>, RiftError> {
        rift_tracing::traced!(
            component = "index",
            operation = "index.incremental_frameworks",
            {
                // A retained framework phase still observes cancellation at its boundary.
                match contents.retained_frameworks(self, changes) {
                    Some(frameworks) => check_cancelled(cancelled).map(|()| frameworks),
                    None => contents.apply_frameworks(
                        &self.root,
                        &self.language,
                        self.limits.syntax(),
                        Some(self),
                        cancelled,
                    ),
                }
            }
        )
    }

    fn rebuild_documentation(
        &self,
        files: &BTreeMap<ProjectPath, Arc<IndexedFile>>,
        text: &BTreeMap<ProjectPath, Arc<TextSourceFile>>,
        declarations: &AcceptedDeclarations<'_>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<(Arc<DocumentationCollection>, NotebookFiles), RiftError> {
        use crate::documentation::WorkspaceDocumentationInputs;
        let selection = documentation_selection(&self.text_inclusion)?;
        let (held_files, held_text) = (self.files.flattened(), self.text_files.flattened());
        let previous = WorkspaceDocumentationInputs {
            files: &held_files,
            text: &held_text,
            declarations: &self.documentation_declarations,
        };
        let current = WorkspaceDocumentationInputs {
            files,
            text,
            declarations: declarations.filed(),
        };
        if rift_tracing::traced!(
            component = "documentation",
            operation = "documentation.reuse",
            {
                crate::documentation::can_reuse_collection(
                    &self.documentation,
                    &selection,
                    previous,
                    current,
                    declarations.accepted_count(),
                )
            }
        ) {
            return Ok((
                Arc::clone(&self.documentation),
                self.notebooks.own().clone(),
            ));
        }

        let (documentation, notebooks) = crate::documentation::build(
            files,
            text,
            declarations.inputs(),
            &selection,
            checked_chunk_bytes_max(self.text_inclusion.chunk_bytes_max()),
            Some((&self.documentation, self.notebooks.own())),
            cancelled,
        )?;
        Ok((Arc::new(documentation), notebooks))
    }

    /// Reads changed files in bounded parallel batches and admits them in path order.
    fn read_changed_paths(
        &self,
        changes: &PathChanges,
        contents: &mut IndexContents,
        read: &BuildRead,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<(), RiftError> {
        rift_tracing::traced!(
            component = "index",
            operation = "index.read_changed",
            files = changes.indexed().count(),
            { self.read_changed_batches(changes, contents, read, cancelled) }
        )
    }

    /// The body of [`Self::read_changed_paths`].
    fn read_changed_batches(
        &self,
        changes: &PathChanges,
        contents: &mut IndexContents,
        read: &BuildRead,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<(), RiftError> {
        let mut workspace_bytes =
            Self::indexed_bytes(&contents.files, &contents.text_files, &contents.left_out);
        for path in changes.rewritten() {
            contents.leave_out(WorkspaceIndexWarning::Rewritten(path.clone()));
        }
        let mut folders = WalkedFolders::below(&self.root);
        let paths: Vec<_> = changes
            .indexed()
            .filter(|path| !folders.link_above(&self.root.join(path.as_str())))
            .collect();
        for batch in paths.chunks(self.content_cache.batch_size(SOURCE_BATCH_FILES)) {
            let ahead = read.ahead(bytes_left(workspace_bytes, self.limits));
            let files = batch
                .par_iter()
                .map(|path| {
                    check_cancelled(cancelled)?;
                    self.read_changed_path(path, &ahead)
                })
                .collect::<Vec<_>>();
            for (path, file) in batch.iter().zip(files) {
                match read_in_turn(file, || self.read_changed_path(path, read))? {
                    None => {}
                    Some(IndexRead::Skipped(warning)) => contents.leave_out(warning),
                    Some(IndexRead::Included(file)) => {
                        let absolute = self.root.join(path.as_str());
                        count_workspace_bytes(
                            &mut workspace_bytes,
                            file.content_bytes(),
                            &absolute,
                            self.limits,
                        )?;
                        match file {
                            ChangedFile::Source(ParsedSource { text_file, parsed }) => {
                                contents.hold_parsed_source(text_file, parsed?);
                            }
                            ChangedFile::Text(file) => contents.hold_text_file(file),
                            ChangedFile::Lockfile(file) => contents.hold_lockfile(&file),
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// The large Rust sources whose first edit gains from a tree made ahead, the largest first.
    ///
    /// Rust files parse slowest per byte, and large sources of the other languages are mostly
    /// tests and generated text.
    #[must_use]
    pub fn large_sources(&self) -> Vec<ProjectPath> {
        let bounds = HELD_FILE_BYTES_MIN..=HELD_AHEAD_FILE_BYTES_MAX;
        let mut large = self
            .files
            .iter()
            .filter(|(_, file)| bounds.contains(&file.source().len()))
            .filter(|(_, file)| {
                ShippedLanguage::of(file.syntax().language()) == Some(ShippedLanguage::Rust)
            })
            .map(|(path, file)| (std::cmp::Reverse(file.source().len()), path))
            .collect::<Vec<_>>();
        large.sort_unstable();
        large.into_iter().map(|(_, path)| path.clone()).collect()
    }

    /// Parses the source at `path` and holds its tree for the first edit, unless one is held or
    /// the room for trees is taken. Answers whether it is held now.
    #[must_use]
    pub fn hold_ahead(&self, path: &ProjectPath) -> bool {
        let Some(file) = self.files.get(path) else {
            return false;
        };
        let Ok(Some(ClassifiedPath::Source(provider))) =
            self.language.classifies(&self.root.join(path.as_str()))
        else {
            return false;
        };
        rift_tracing::traced!(
            component = "index",
            operation = "index.hold_ahead",
            bytes = file.source().len(),
            {
                let source = file.syntax_source();
                self.content_cache
                    .hold_ahead(source, provider, self.limits.syntax())
            }
        )
    }

    /// Reads a changed path on the worker pool. The caller admits the results in path order.
    fn read_changed_path(
        &self,
        path: &ProjectPath,
        read: &BuildRead,
    ) -> Result<Option<IndexRead<ChangedFile>>, RiftError> {
        let absolute = self.root.join(path.as_str());
        let closed = match fs::symlink_metadata(&absolute) {
            Ok(metadata) if metadata.is_file() => false,
            Ok(_) if closed_folder(&absolute) => {
                return Ok(Some(IndexRead::left_out(
                    WorkspaceIndexWarning::UnreadableFolder(path.clone()),
                )));
            }
            Err(_) if in_closed_folder(&absolute) => true,
            _ => return Ok(None),
        };
        let Some(class) = self.language.classifies(&absolute)? else {
            return Ok(None);
        };
        if closed {
            after_catalog_read(&absolute);
            return Ok(Some(IndexRead::left_out(
                WorkspaceIndexWarning::UnreadableSource(path.clone()),
            )));
        }
        let file = match (self.language.excludes_lockfile(&absolute), class) {
            (true, _) => self
                .catalog_reread(&absolute, read)?
                .map(ChangedFile::Lockfile),
            (false, ClassifiedPath::Text) => {
                self.catalog_reread(&absolute, read)?.map(ChangedFile::Text)
            }
            (false, ClassifiedPath::Source(provider)) => {
                self.catalog_reread(&absolute, read)?.map(|file| {
                    ChangedFile::Source(ParsedSource::parse(
                        file,
                        &absolute,
                        provider,
                        (self.limits.syntax(), self.limits.files_max()),
                        Some(self),
                        &self.content_cache,
                    ))
                })
            }
        };
        Ok(Some(file))
    }

    /// Reads one changed path into the catalog, sharing content under an unchanged key.
    fn catalog_reread(
        &self,
        absolute: &Path,
        read: &BuildRead,
    ) -> Result<IndexRead<TextSourceFile>, RiftError> {
        catalog_file_beside(
            &self.root,
            absolute,
            (self.limits, read),
            Some(self),
            &self.content_cache,
        )
    }

    /// Shares the retained file under the same proven identity, or when a fresh read at
    /// the same stat matches its retained bytes. Records the new read and executable bit.
    fn reread(&self, file: TextSourceFile) -> TextSourceFile {
        match self.held_text(file.path()) {
            Some(held)
                if (held.capture_identity.is_some()
                    && held.capture_identity == file.capture_identity
                    && held.file_key() == file.file_key())
                    || (file.capture_identity.is_none()
                        && held.read_record().map(|read| read.stat)
                            == file.read_record().map(|read| read.stat)
                        && held.content == file.content) =>
            {
                held.reread(file.read_record(), file.executable())
            }
            _ => file,
        }
    }

    /// The catalog file this index holds at `path`, the files it left out after reading
    /// them included.
    fn held_text(&self, path: &ProjectPath) -> Option<TextSourceFile> {
        self.text_files
            .get(path)
            .or_else(|| self.framework_sources.get(path))
            .map(|file| (**file).clone())
            .or_else(|| {
                self.left_out.get(path).map(|state| TextSourceFile {
                    path: path.clone(),
                    content: Arc::clone(&state.source),
                    file_key: state.content.clone(),
                    executable: state.executable,
                    read: state.read,
                    identity: state.read.map(|read| read.identity),
                    capture_identity: state
                        .read
                        .filter(|read| read.proven)
                        .map(|read| read.identity),
                })
            })
    }

    /// Bytes the held contents already contribute to the workspace byte bound.
    fn indexed_bytes(
        files: &BTreeMap<ProjectPath, Arc<IndexedFile>>,
        text_files: &BTreeMap<ProjectPath, Arc<TextSourceFile>>,
        left_out: &BTreeMap<ProjectPath, LeftOutFileState>,
    ) -> usize {
        let catalog: usize = text_files.values().map(|file| file.content().len()).sum();
        let syntax_only: usize = files
            .iter()
            .filter(|(path, _)| !text_files.contains_key(*path))
            .map(|(_, file)| file.source().len())
            .sum();
        let left_out_bytes: usize = left_out
            .iter()
            .filter(|(path, _)| !files.contains_key(*path) && !text_files.contains_key(*path))
            .map(|(_, state)| state.bytes())
            .sum();
        catalog
            .saturating_add(syntax_only)
            .saturating_add(left_out_bytes)
    }

    /// Assembles an index from files another source already accepted - the
    /// revision build, whose bytes come from git objects instead of a
    /// directory walk.
    #[expect(
        clippy::too_many_arguments,
        reason = "Inputs define one index publication over already accepted files."
    )]
    pub(crate) fn from_parts_with_owner(
        (root, owner): (PathBuf, SymbolNamespace),
        contents: IndexContents,
        composition: ProviderComposition,
        limits: WorkspaceIndexLimits,
        language: Arc<WorkspaceLanguagePolicy>,
        text_inclusion: TextFileInclusion,
        reads: (WorkspaceContentCache, IndexLineage, ReadProof),
        previous: Option<&Self>,
    ) -> Result<Self, RiftError> {
        Self::from_parts_cancellable(
            (root, owner),
            contents,
            composition,
            limits,
            language,
            text_inclusion,
            reads,
            (previous, SnapshotDocumentation::Collected, &|| false),
        )
    }

    /// Builds as [`Self::from_parts_with_owner`] does, with the documentation `held` names,
    /// and asks `cancelled` between the phases of the build.
    #[expect(
        clippy::too_many_arguments,
        reason = "Inputs define one accepted workspace build and its cancellation boundary."
    )]
    pub(crate) fn from_parts_cancellable(
        (root, owner): (PathBuf, SymbolNamespace),
        mut contents: IndexContents,
        composition: ProviderComposition,
        limits: WorkspaceIndexLimits,
        language: Arc<WorkspaceLanguagePolicy>,
        text_inclusion: TextFileInclusion,
        (content_cache, lineage, proof): (WorkspaceContentCache, IndexLineage, ReadProof),
        (previous, held, cancelled): (
            Option<&Self>,
            SnapshotDocumentation,
            &(dyn Fn() -> bool + Sync),
        ),
    ) -> Result<Self, RiftError> {
        validate_project_owner(&owner)?;
        let revision = lineage.next()?;
        // The previous index may be one of another root: the base an overlay's whole
        // build falls back to. Its owner is the same, and every fact reused from it is
        // found by a project-relative path and the content key held there, so none of
        // them depends on the root. A previous index of the same preparation's root is
        // checked by `WorkspaceIndexPreparation::accepts_previous`, root included.
        let previous = previous.filter(|index| index.owner == owner);
        let frameworks =
            contents.apply_frameworks(&root, &language, limits.syntax(), previous, cancelled)?;
        let BuiltContents {
            files,
            text_files,
            framework_sources,
            build_path_requests,
            build_paths,
            raw_syntax,
            left_out,
            warnings,
            semantics,
        } = built_contents_with_owner(
            (&root, &owner),
            contents.sorted(),
            limits,
            previous.map(|index| index.semantics.as_ref()),
            (&content_cache, cancelled),
        )?;
        check_cancelled(cancelled)?;
        let (declarations, canonical_examples) = accepted_declarations(
            &files,
            &semantics,
            &owner,
            AttachmentSelection::DuringAdmission,
            previous.map(|index| &index.documentation_declarations),
        );
        check_cancelled(cancelled)?;
        let selection = documentation_selection(&text_inclusion)?;
        let chunk_bytes_max = checked_chunk_bytes_max(text_inclusion.chunk_bytes_max());
        let (documentation, notebooks) = match held {
            SnapshotDocumentation::Collected => crate::documentation::build(
                &files,
                &text_files,
                declarations.inputs(),
                &selection,
                chunk_bytes_max,
                reusable_documentation(previous),
                cancelled,
            )?,
            SnapshotDocumentation::LeftOut => crate::documentation::build(
                &BTreeMap::new(),
                &BTreeMap::new(),
                crate::documentation::DeclarationInputs::Scanned(&[]),
                &selection,
                chunk_bytes_max,
                None,
                cancelled,
            )?,
        };
        let documentation_declarations = declarations.into_filed();
        // The projection changes name what moved since this root's own last publication.
        // A base of another root is no such publication, so over one the list is the
        // empty list of a first publication.
        let lexical_projection_changes = previous
            .filter(|prior| prior.root == root)
            .map_or_else(Vec::new, |prior| {
                prior.projection_changes(&files, &raw_syntax, &frameworks)
            });
        Ok(Self {
            layer: IndexLayer::Whole,
            root,
            owner,
            files: files.into(),
            text_files: text_files.into(),
            framework_sources: framework_sources.into(),
            build_path_requests,
            build_paths,
            raw_syntax: raw_syntax.into(),
            left_out: left_out.into(),
            composition,
            limits,
            language,
            frameworks,
            lexical_projection_changes,
            content_cache,
            text_inclusion,
            revision,
            text_revision: revision,
            lineage,
            read_proof: proof,
            semantics: Arc::new(semantics),
            documentation: Arc::new(documentation),
            documentation_declarations,
            documentation_layer: OnceLock::new(),
            symbol_declarations: OnceLock::new(),
            symbol_view: OnceLock::new(),
            left_out_reads: LeftOutReads::default(),
            candidate_reads: Arc::default(),
            canonical_examples,
            split_line_files: OnceLock::new(),
            notebooks: notebooks.into(),
            warnings,
            leftover: release::Leftover::default(),
        })
    }

    /// Shares the captured source and syntax cache with bounded selected reads.
    #[must_use]
    pub const fn content_cache(&self) -> &WorkspaceContentCache {
        &self.content_cache
    }

    /// Returns canonical real workspace root.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    #[rift_tracing::timed("index.projection_changes", component = "index")]
    fn projection_changes(
        &self,
        files: &BTreeMap<ProjectPath, Arc<IndexedFile>>,
        applied: &BTreeMap<ProjectPath, FrameworkFileFacts>,
        frameworks: &rift_analysis::FrameworkContext,
    ) -> Vec<ProjectPath> {
        let mut paths = self
            .raw_syntax
            .keys()
            .chain(applied.keys())
            .filter(|path| self.frameworks.for_path(path) != frameworks.for_path(path))
            .cloned()
            .collect::<BTreeSet<_>>();
        if !self.files.keys().eq(files.keys()) {
            paths.extend(
                files
                    .keys()
                    .filter(|path| !self.files.contains_key(*path))
                    .cloned(),
            );
            paths.extend(
                self.files
                    .keys()
                    .filter(|path| !files.contains_key(*path))
                    .cloned(),
            );
        }
        paths.into_iter().collect()
    }

    /// Paths whose derived lexical documents changed with the workspace's syntax or context.
    #[must_use]
    pub fn lexical_projection_changes(&self) -> &[ProjectPath] {
        &self.lexical_projection_changes
    }

    /// Paths whose captured entry kinds decide the Python import roots.
    #[must_use]
    pub const fn build_path_requests(&self) -> &BTreeSet<rift_protocol::read::ProjectPath> {
        &self.build_path_requests
    }

    /// Entry kinds captured before this immutable index was built.
    /// A missing key is unknown; a present `None` records a missing path.
    #[must_use]
    pub const fn build_paths(
        &self,
    ) -> &BTreeMap<rift_protocol::read::ProjectPath, Option<rift_analysis::ArchiveMemberKind>> {
        &self.build_paths
    }

    /// Fixed local owner used before this index normalizes declarations.
    #[must_use]
    pub const fn namespace(&self) -> &SymbolNamespace {
        &self.owner
    }

    /// The bounds this index was built under.
    #[must_use]
    pub const fn limits(&self) -> WorkspaceIndexLimits {
        self.limits
    }

    /// Effective language path policy used by this publication.
    #[must_use]
    pub fn language_policy(&self) -> &WorkspaceLanguagePolicy {
        &self.language
    }

    /// Returns the indexed source files in project-path order.
    pub fn files(&self) -> impl ExactSizeIterator<Item = &IndexedFile> {
        self.files.values().map(AsRef::as_ref)
    }

    /// Returns baseline text files in project-path order.
    pub fn text_files(&self) -> impl ExactSizeIterator<Item = &TextSourceFile> {
        self.text_files.values().map(AsRef::as_ref)
    }

    /// Returns the validated documentation metadata for this workspace snapshot: the pages
    /// and declaration attachments of the files this index holds itself. An overlay holds
    /// those of its own files alone; [`Self::documentation_layer`] and
    /// [`Self::documentation_warnings`] answer for both layers.
    #[must_use]
    pub fn documentation(&self) -> &DocumentationCollection {
        &self.documentation
    }

    /// Builds what the first read of this index builds: the declaration inventory, the
    /// symbol view, and the documentation layer.
    ///
    /// Each is built once and kept, and a refusal one of them meets is kept for the read
    /// that asks for it. The publication that completes preparation calls this before it
    /// is published, so its first `search` or `symbols` finds them built. The symbol
    /// view and the documentation layer both read the declaration inventory, so it is
    /// built first and the two then build side by side on the calling pool.
    ///
    /// An index that holds every file can also cache the presentation of each
    /// symbol. Leave at least half the server budget for publication, edits and
    /// queries. A read assembles any object we leave out, once, on demand.
    pub fn prepare_reads(&self) {
        self.content_cache.on_workers(|| {
            let _ = self
                .symbol_declarations
                .get_or_init(|| self.build_symbol_declarations().map(Arc::new));
            rayon::join(
                || {
                    if let Ok(view) = self.symbol_view()
                        && self.base().is_none()
                    {
                        let mut objects = view.objects();
                        while self
                            .content_cache
                            .memory_limit
                            .is_none_or(|limit| rift_tracing::server_memory_bytes() < limit / 2)
                        {
                            const BATCH: usize = 256;
                            if objects.by_ref().take(BATCH).count() < BATCH {
                                break;
                            }
                        }
                    }
                },
                || {
                    let _ = self.documentation_layer();
                },
            );
        });
    }

    /// Builds the symbol view behind the publication of an edit, so the first query over it
    /// finds the view built or waits for the build that runs.
    ///
    /// The declaration inventory comes first. `is_replaced` is asked before each of the two:
    /// nothing more is built for an index that a later one replaces. Both are built on the
    /// calling thread.
    pub fn prepare_view(&self, is_replaced: &dyn Fn() -> bool) {
        if is_replaced() || self.declarations().is_err() || is_replaced() {
            return;
        }
        let _ = self.symbol_view();
    }

    /// Whether the symbol view of this index is built.
    #[must_use]
    pub fn view_prepared(&self) -> bool {
        self.symbol_view.get().is_some()
    }

    /// Whether the declaration inventory, the symbol view, and the documentation layer of
    /// this index are built.
    #[must_use]
    pub fn reads_prepared(&self) -> bool {
        self.symbol_declarations.get().is_some()
            && self.symbol_view.get().is_some()
            && self.documentation_layer.get().is_some()
    }

    /// Builds what the first edit laid over this index asks for, as
    /// [`WorkspaceSemantics::prepare_edits`] names it, and the addresses of its records, which
    /// the declarations of the edited files are looked up in. It runs behind the publication
    /// of an index that holds every file, and before a fold is handed on.
    pub fn prepare_edits(&self) {
        self.semantics.prepare_edits();
        self.candidate_reads.prepare(self.own_graph());
    }

    /// Whether what the first edit laid over this index asks for is built.
    #[must_use]
    pub fn edits_prepared(&self) -> bool {
        self.semantics.edits_prepared() && self.candidate_reads.is_prepared()
    }

    /// Whether the counts of the uses in this index, which holds every file, are made.
    #[must_use]
    pub fn counts_prepared(&self) -> bool {
        self.semantics.counts_prepared()
    }

    /// Builds what the first read of the edges of a symbol asks for, as
    /// [`WorkspaceSemantics::prepare_uses`] names it, in this index and in the one it lies
    /// over. Each layer holds its own, so every overlay of a base finds that of the base
    /// built.
    pub fn prepare_uses(&self) {
        self.content_cache
            .on_workers(|| self.stated_uses().prepare_uses());
        if let Some(base) = self.base() {
            base.index().prepare_uses();
        }
    }

    /// Whether everything [`Self::prepare_uses`] builds is held.
    #[must_use]
    pub fn uses_prepared(&self) -> bool {
        self.stated_uses().uses_prepared()
            && self.base().is_none_or(|base| base.index().uses_prepared())
    }

    /// The publication that states the uses this layer answers for.
    fn stated_uses(&self) -> &Arc<WorkspaceSemantics> {
        self.resolved_edges().unwrap_or(&self.semantics)
    }

    /// The documentation layer over this snapshot's collection.
    ///
    /// The first call builds the layer and every later call answers it, so the reads one
    /// publication serves share its mappings. An overlay's layer lies over its base's, which
    /// every overlay of that base shares, and is built from the overlay's own files.
    ///
    /// # Errors
    ///
    /// Returns the refusal the build met, kept for every later call: a layer bound
    /// crossed.
    pub fn documentation_layer(&self) -> Result<&DocumentationLayer<'static>, &RiftError> {
        self.held_documentation_layer().map(Arc::as_ref)
    }

    fn held_documentation_layer(&self) -> Result<&Arc<DocumentationLayer<'static>>, &RiftError> {
        self.documentation_layer
            .get_or_init(|| {
                rift_tracing::traced!(
                    component = "documentation",
                    operation = "documentation.layer",
                    corpus = "project",
                    {
                        let mut layer = match self.under() {
                            Some((base, shadowed)) => DocumentationLayer::shared_over(
                                [Arc::clone(&self.documentation)],
                                base.index()
                                    .held_documentation_layer()
                                    .map(Arc::clone)
                                    .map_err(Clone::clone)?,
                                Arc::clone(shadowed),
                            )?,
                            None => DocumentationLayer::shared([Arc::clone(&self.documentation)])?,
                        };
                        self.associate_documentation_owners(&mut layer)?;
                        Ok(Arc::new(layer))
                    }
                )
            })
            .as_ref()
    }

    /// The documentation blocks of both layers: this index's own, then its base's whose
    /// source is not a shadowed path.
    #[cfg(test)]
    pub(crate) fn visible_documentation_blocks(&self) -> impl Iterator<Item = &DocumentationBlock> {
        let below = self.under().into_iter().flat_map(|(base, shadowed)| {
            let blocks = &base.index().documentation.index().blocks;
            blocks
                .iter()
                .filter(move |block| !block_is_shadowed(block, shadowed))
        });
        self.documentation.index().blocks.iter().chain(below)
    }

    /// The warnings the documentation of this index carries, its base's for the sources
    /// it reads from the base included.
    pub fn documentation_warnings(&self) -> impl Iterator<Item = &DocumentationWarning> {
        let below = self.under().into_iter().flat_map(|(base, shadowed)| {
            let warnings = &base.index().documentation.index().warnings;
            warnings
                .iter()
                .filter(move |warning| !source_is_shadowed(&warning.source, shadowed))
        });
        self.documentation.index().warnings.iter().chain(below)
    }

    /// Associates the declarations of this index with the blocks attached to them, and ranks
    /// the blocks of one symbol by the order of its declarations.
    ///
    /// The layer below associated and ranked its own blocks. Their order among each other
    /// stays, so they are ranked again only for a symbol a block of this index is attached
    /// to as well.
    fn associate_documentation_owners(
        &self,
        layer: &mut DocumentationLayer<'static>,
    ) -> Result<(), RiftError> {
        let own = &self.documentation.index().blocks;
        let owners = own
            .iter()
            .filter_map(|block| block.symbol.as_ref())
            .collect::<BTreeSet<_>>();
        if owners.is_empty() {
            return Ok(());
        }
        let mut below = Vec::new();
        if let Some((base, shadowed)) = self.under() {
            let held = base
                .index()
                .held_documentation_layer()
                .map_err(Clone::clone)?;
            for owner in owners {
                below.extend(
                    held.owned_blocks(&documentation_owner(owner)?)
                        .filter(|block| {
                            block.symbol.as_ref() == Some(owner)
                                && !block_is_shadowed(block, shadowed)
                        }),
                );
            }
        }
        let declarations = self
            .symbol_declarations
            .get_or_init(|| self.build_symbol_declarations().map(Arc::new))
            .as_ref()
            .map_err(Clone::clone)?;
        let mut owners = Vec::new();
        let mut owner_order = Vec::new();
        let blocks = own.iter().map(|block| (block, true));
        for (block, is_own) in blocks.chain(below.into_iter().map(|block| (block, false))) {
            let Some(owner) = &block.symbol else {
                continue;
            };
            for (order, (path, index)) in declarations.bindings(owner).enumerate() {
                let Some(matched) = self.declaration_match(path, *index) else {
                    continue;
                };
                if !matches!(&block.source.source,
                    DocumentationSourceIdentity::Project { path: source_path }
                        if source_path.0 == path.as_str())
                    || !matched.symbol.documentation_ranges.iter().any(|range| {
                        range.start == block.range.start && range.end == block.range.end
                    })
                {
                    continue;
                }
                if is_own {
                    owners.push((declaration_identity(matched), &block.identity));
                }
                owner_order.push((documentation_owner(owner)?, &block.identity, order));
            }
        }
        layer.associate_documents(owners)?;
        for (identity, block, order) in owner_order {
            layer.rank_document_owner(&identity, block, order)?;
        }
        Ok(())
    }

    /// Keeps this snapshot's documentation collection alive for one publication.
    #[must_use]
    pub fn documentation_snapshot(&self) -> Arc<DocumentationCollection> {
        Arc::clone(&self.documentation)
    }

    /// Returns bytes addressed by one documentation content owner.
    #[must_use]
    pub fn documentation_content(&self, identity: &DocumentationContentIdentity) -> Option<&str> {
        let DocumentationSourceIdentity::Project { path } = &identity.source else {
            return None;
        };
        let path = rift_core::ProjectPath::new(path.0.as_str()).ok()?;
        if identity.cell.is_some() {
            return crate::documentation::cell_content(self.notebooks.get(&path)?, identity);
        }
        self.files
            .get(&path)
            .map(|file| file.source())
            .or_else(|| self.text_files.get(&path).map(|file| file.content()))
    }

    /// How many source files this index holds.
    #[must_use]
    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    /// How many source files share their text and parsed syntax with `other` at the same path.
    #[must_use]
    pub fn sources_shared_with(&self, other: &Self) -> usize {
        self.files
            .iter()
            .filter(|(path, file)| {
                other.files.get(*path).is_some_and(|held| {
                    Arc::ptr_eq(held.source_content(), file.source_content())
                        && Arc::ptr_eq(held.syntax_facts(), file.syntax_facts())
                })
            })
            .count()
    }

    /// How many baseline text files this index holds.
    #[must_use]
    pub fn text_file_count(&self) -> usize {
        self.text_files.len()
    }

    /// How many files this build left out: each past the per-file byte bound,
    /// not UTF-8, holding a NUL byte, refused by its syntax provider under
    /// one of its bounds, or holding a declaration the Contribution contract
    /// refuses. Bounded by the walk's own `files_max`, since every warning
    /// names one walked file.
    #[must_use]
    pub fn left_out_file_count(&self) -> usize {
        self.warnings.len()
    }

    /// Every file's file identity this build read, held or left out, in project-path order.
    ///
    /// A request that captured the tree itself compares its capture with this to name the
    /// files that moved, so a file the build left out keeps its file identity here: the capture
    /// reads it without parsing and would otherwise report it as new on every read.
    #[must_use]
    pub fn file_states(&self) -> WorkspaceFileKeys<FileState> {
        keyed_states(
            &self.files,
            &self.text_files,
            &self.framework_sources,
            &self.left_out,
        )
    }

    /// Every file's identity this build holds, the files it left out included, in project-path
    /// order.
    ///
    /// The identity includes the captured executable bit.
    #[must_use]
    pub fn file_keys(&self) -> WorkspaceFileKeys {
        WorkspaceFileKeys::new(
            self.left_out
                .iter()
                .map(|(path, state)| (path.clone(), state.content.clone()))
                .chain(
                    self.text_files
                        .iter()
                        .map(|(path, file)| (path.clone(), file.file_key().clone())),
                )
                .chain(
                    self.files
                        .iter()
                        .map(|(path, file)| (path.clone(), file.file_key().clone())),
                ),
        )
    }

    /// What the lexical rows of every file this build holds are derived from, the files it
    /// left out included, in project-path order.
    ///
    /// The lexical store records it beside a file's rows and keeps the rows of a file whose
    /// source is the same.
    #[must_use]
    pub fn lexical_sources(&self) -> WorkspaceFileKeys<LexicalSource> {
        WorkspaceFileKeys::new(self.file_keys().iter().map(|(path, file_key)| {
            let context = self.lexical_context(path);
            (path.clone(), LexicalSource::new(file_key, context))
        }))
    }

    /// What the lexical rows of `path` are derived from, or nothing when this build holds no
    /// file there.
    #[must_use]
    pub fn lexical_source(&self, path: &ProjectPath) -> Option<LexicalSource> {
        let file_key = self.file_key(path)?.clone();
        Some(LexicalSource::new(file_key, self.lexical_context(path)))
    }

    /// Publishes this complete source inventory in the Git repository's shared store.
    /// An existing checkout generation takes precedence over the default commit as the
    /// parent. Named changes skip the inventory scan when their starting revision is the
    /// stored head's, also after a commit or a switch moved `HEAD`: the stored rows and the
    /// named paths describe the whole tree under either commit. A default branch commit the store lacks is
    /// imported with the newest `commits_max` first-parent commits.
    ///
    /// # Errors
    /// Returns a storage error when the inventory cannot be read or published. An unversioned
    /// workspace returns `false` so the caller can update its standalone index.
    pub fn publish_repository_generation(
        &self,
        policy: &str,
        bounds: crate::repository_generation::RepositoryLexicalBounds,
        refresh: bool,
        changed: Option<(&WorkspaceRevision, &BTreeSet<ProjectPath>)>,
        (visibility, commits_max): (&SourceVisibility, usize),
        cancelled: &dyn Fn() -> bool,
    ) -> Result<bool, RiftError> {
        self.publish_repository_generation_on(
            policy,
            (
                bounds,
                crate::repository_generation::PublicationWork::default(),
            ),
            refresh,
            changed,
            (visibility, commits_max),
            (&Arc::default(), cancelled),
        )
    }

    /// Publishes on the caller's blocking thread and derives lexical projections with the
    /// supplied [`PublicationWork`](crate::repository_generation::PublicationWork).
    /// `files` grows by the files the publication writes rows for, and advances as each
    /// one's rows are written.
    ///
    /// # Errors
    /// Returns the same Git, index and storage errors as [`Self::publish_repository_generation`].
    pub fn publish_repository_generation_on(
        &self,
        policy: &str,
        projections: (
            crate::repository_generation::RepositoryLexicalBounds,
            crate::repository_generation::PublicationWork<'_>,
        ),
        refresh: bool,
        changed: Option<(&WorkspaceRevision, &BTreeSet<ProjectPath>)>,
        (visibility, commits_max): (&SourceVisibility, usize),
        (files, cancelled): (&Arc<crate::FileProgress>, &dyn Fn() -> bool),
    ) -> Result<bool, RiftError> {
        use crate::repository_generation::PublishResult;

        self.content_cache.attach_repository(&self.root)?;
        let Some(view) = self.content_cache.repository_view(&self.owner, policy)? else {
            return Ok(false);
        };
        let view = view.selecting(visibility);
        let view = match projections.1.capacity {
            Some(capacity) => view.with_capacity(Arc::clone(capacity)),
            None => view,
        };
        let repository = rift_history::Repository::open(&self.root)?;
        let commit = repository.resolve("HEAD").ok().map(|head| head.commit_id());
        let head = view.head()?;
        let revision = self.revision.to_string();
        if !refresh
            && head
                .as_ref()
                .is_some_and(|head| head.revision == revision && head.commit == commit)
        {
            written_already(files);
            return Ok(true);
        }
        let head_moved = refresh || head.as_ref().is_none_or(|head| head.commit != commit);
        let default = if head_moved {
            repository.default_branch_head()?
        } else {
            None
        };
        let default = if let Some(default) = default {
            match view.commit(&default.commit_id())? {
                Some(cached) => Some(cached),
                // The source policy moved since the commits were retained, and this
                // checkout has a head to write over. A whole window is no part of an edit:
                // the next sync, which also fills the history rows, retains it.
                None if head.is_some() && view.retains_other_selections_alone()? => None,
                None => {
                    self.seed_repository_generations(visibility, commits_max, &view, cancelled)?
                }
            }
        } else {
            None
        };
        let expected = head.as_ref().map(|head| head.id);
        let identity = (revision.as_str(), commit.as_deref());
        if !refresh
            && head.is_none()
            && self.inherit_repository_checkout(
                &view,
                policy,
                identity,
                default.as_ref().and_then(|head| head.commit.as_deref()),
                (projections, (files, cancelled)),
            )?
        {
            written_already(files);
            return Ok(true);
        }
        let parent = head.as_ref().or(default.as_ref()).map(|head| head.id);
        let mut old;
        let delta = if let Some((base, paths)) = changed
            && head
                .as_ref()
                .is_some_and(|head| head.revision == base.to_string())
        {
            paths
                .iter()
                .map(|path| crate::repository_generation::GenerationChange {
                    path,
                    file: self.repository_file(path).map(|(file, _)| file),
                })
                .collect()
        } else {
            old = parent
                .map(|parent| view.whole_inventory(parent))
                .transpose()?
                .unwrap_or_default();
            self.repository_delta(&mut old, refresh)
        };
        match self.write_repository_generation(
            &view,
            (expected, parent),
            identity,
            delta,
            projections,
            (files, cancelled),
        )? {
            PublishResult::Published(_) => Ok(true),
            PublishResult::Conflict => errors::index::database_failed()
                .database("index")
                .path(&self.root)
                .source(std::io::Error::other(
                    "the checkout generation advanced while it was being published",
                ))
                .fail(),
        }
    }

    fn inherit_repository_checkout(
        &self,
        view: &crate::repository_generation::RepositoryView,
        policy: &str,
        (revision, commit): (&str, Option<&str>),
        default_commit: Option<&str>,
        (projections, progress): (CheckoutProjections<'_>, CheckoutProgress<'_>),
    ) -> Result<bool, RiftError> {
        use crate::repository_generation::PublishResult;

        if let Some(peer) = view.matching_checkout(revision)?
            && matches!(
                view.publish_with(
                    None,
                    Some(peer.id),
                    revision,
                    commit,
                    &[],
                    crate::repository_lexical::mark_ready
                )?,
                PublishResult::Published(_)
            )
        {
            return Ok(true);
        }
        // An overlay's parent is the generation stored for the base it lays over, so the
        // stored delta names the files the in-memory overlay holds. Without a stored
        // generation of that base, the checkout's own selection stands.
        let parent = match self.base_generation(policy)? {
            Some(base) if view.has_generation(base)? => base,
            _ => match view.checkout_parent(commit, default_commit)? {
                Some(peer) => peer.id,
                None => return Ok(false),
            },
        };
        let mut known = match view.whole_inventory(parent) {
            Ok(known) => known,
            Err(error) if view.has_generation(parent)? => return Err(error),
            Err(_) => return Ok(false),
        };
        self.write_repository_generation(
            view,
            (None, Some(parent)),
            (revision, commit),
            self.repository_delta(&mut known, false),
            projections,
            progress,
        )
        .map(|result| matches!(result, PublishResult::Published(_)))
    }

    /// Derives the rows of `changes` and publishes them as this checkout's generation.
    ///
    /// Changes within the transaction bounds commit as one transaction. Larger ones are
    /// staged: each group is derived, written in bounded transactions and dropped before
    /// the next one, and the last transaction publishes the generation. Other writers of
    /// the shared database take their turns in between.
    fn write_repository_generation(
        &self,
        view: &crate::repository_generation::RepositoryView,
        (expected, parent): (Option<i64>, Option<i64>),
        (revision, commit): (&str, Option<&str>),
        changes: Vec<crate::repository_generation::GenerationChange<'_>>,
        (bounds, work): (
            crate::repository_generation::RepositoryLexicalBounds,
            crate::repository_generation::PublicationWork<'_>,
        ),
        (files, cancelled): (&Arc<crate::FileProgress>, &dyn Fn() -> bool),
    ) -> Result<crate::repository_generation::PublishResult, RiftError> {
        use crate::repository_generation::PublishResult;

        let written = changes
            .iter()
            .filter(|change| change.file.is_some())
            .count();
        files.grow(crate::WriteStep::Artifacts, written);
        let view = view.with_files(Arc::clone(files), crate::WriteStep::Rows);
        let mut transaction = work.transaction;
        let tight = self.content_cache.under_pressure();
        if tight {
            transaction.units_max = 1;
        }
        let groups = transaction.runs(changes, |change| (usize::from(tight), source_bytes(change)));
        let whole = groups.len() == 1;
        let wait = crate::repository_generation::BusyWait::new(cancelled);
        let mut staged = None;
        for group in groups {
            let derived = self.derived_rows(&group, bounds, work, files)?;
            // One path is one transaction, whatever it holds.
            let alone = group.len() == 1;
            let batches = work.transaction.runs(derived.attached_to(group), |change| {
                let units = change
                    .file
                    .as_ref()
                    .and_then(|file| file.lexical)
                    .filter(|_| !alone)
                    .map_or(0, crate::repository_lexical::unit_count);
                (units.max(1), source_bytes(change))
            });
            if whole && let [changes] = batches.as_slice() {
                return committed(changes.len(), || {
                    view.publish_with(
                        expected,
                        parent,
                        revision,
                        commit,
                        changes,
                        crate::repository_lexical::mark_ready,
                    )
                });
            }
            let stage = if let Some(stage) = &mut staged {
                stage
            } else {
                let stage = view.stage((expected, parent), (revision, commit), written, &wait)?;
                match stage {
                    Some(stage) => staged.insert(stage),
                    None => return Ok(PublishResult::Conflict),
                }
            };
            for batch in batches {
                // A stopped write leaves a generation no checkout names; the next one
                // deletes it.
                if cancelled() {
                    return errors::index::workspace_cancelled().fail();
                }
                if !committed(batch.len(), || stage.write(&batch, &wait))? {
                    return Ok(PublishResult::Conflict);
                }
            }
        }
        match staged {
            Some(stage) => committed(0, || {
                stage.publish(&wait, crate::repository_lexical::mark_ready)
            }),
            None => Ok(PublishResult::Conflict),
        }
    }

    /// Derives the lexical projections and collects the replay artifacts of one group of
    /// changes, under the worker capacity.
    fn derived_rows(
        &self,
        changes: &[crate::repository_generation::GenerationChange<'_>],
        bounds: crate::repository_generation::RepositoryLexicalBounds,
        work: crate::repository_generation::PublicationWork<'_>,
        files: &crate::FileProgress,
    ) -> Result<DerivedRows, RiftError> {
        let paths = || {
            changes
                .iter()
                .filter(|change| change.file.is_some())
                .map(|change| change.path)
        };
        // Seeding or an earlier group's write gave the capacity back; no lock is held here
        // while it is taken.
        if let Some(capacity) = work.capacity
            && paths().next().is_some()
        {
            capacity.take()?;
        }
        let derive_group = || {
            let (projections, records) = rift_tracing::traced!(
                component = "index",
                operation = "index.repository_projections",
                paths = changes.len(),
                {
                    let (large, small) = changes
                        .iter()
                        .filter(|change| change.file.is_some())
                        .partition::<Vec<_>, _>(|change| {
                            source_bytes(change) >= crate::repository_lexical::KEPT_SOURCE_BYTES_MIN
                        });
                    let encoded = self.repository_lexical_rows(
                        small.into_iter().map(|change| change.path),
                        bounds.unit_bytes_max,
                    )?;
                    let records = large
                        .par_iter()
                        .map(|change| {
                            let records =
                                self.large_file_records(change.path, bounds.unit_bytes_max)?;
                            Ok((change.path.clone(), records))
                        })
                        .collect::<Result<BTreeMap<_, _>, RiftError>>()?;
                    Ok::<_, RiftError>((encoded, records))
                }
            )?;
            let artifacts = rift_tracing::traced!(
                component = "index",
                operation = "index.repository_replay_artifacts",
                paths = changes.len(),
                {
                    // The passes of an overlay's files are those of its tree's resolution.
                    let resolved = self.resolved_edges().unwrap_or(&self.semantics);
                    paths()
                        .filter_map(|path| {
                            let artifact = resolved.static_replay_artifact(path);
                            files.advance(crate::WriteStep::Artifacts, 1);
                            Some((path.clone(), artifact?))
                        })
                        .collect::<BTreeMap<_, _>>()
                }
            );
            Ok(DerivedRows {
                projections,
                records,
                artifacts,
            })
        };
        match work.pool {
            Some(pool) => {
                let parent = rift_tracing::Span::current();
                pool.install(|| parent.in_scope(derive_group))
            }
            None => derive_group(),
        }
    }

    /// Every path the shared repository index holds a file row for: source, text, and
    /// framework source files, each once.
    fn repository_paths(&self) -> impl Iterator<Item = &ProjectPath> {
        self.files
            .keys()
            .chain(
                self.text_files
                    .keys()
                    .filter(|path| !self.files.contains_key(*path)),
            )
            .chain(self.framework_sources.keys().filter(|path| {
                !self.files.contains_key(*path) && !self.text_files.contains_key(*path)
            }))
    }

    /// The file rows a checkout generation of this index holds.
    #[must_use]
    pub fn repository_file_count(&self) -> usize {
        self.repository_paths().count()
    }

    fn repository_delta<'a>(
        &'a self,
        old: &'a mut BTreeMap<ProjectPath, crate::repository_generation::GenerationEntry>,
        refresh: bool,
    ) -> Vec<crate::repository_generation::GenerationChange<'a>> {
        use crate::repository_generation::GenerationChange;
        let mut changes = Vec::new();
        for path in self.repository_paths() {
            let Some((file, file_key)) = self.repository_file(path) else {
                continue;
            };
            let prior = old.remove(path);
            // A stored projection is derived from the file's content and its lexical
            // context alone, so a path the parent holds under the same two keeps its rows.
            // The paths this build projected again say nothing here: they are relative
            // to the index the build started from, which a first build after a start
            // does not have.
            if !refresh
                && prior.is_some_and(|old| {
                    old.file_key == file_key
                        && old.executable == file.executable
                        && old.lexical
                        && old.lexical_context == file.lexical_context
                })
            {
                continue;
            }
            changes.push(GenerationChange {
                path,
                file: Some(file),
            });
        }
        changes.extend(old.keys().map(|path| GenerationChange { path, file: None }));
        changes.sort_unstable_by_key(|change| change.path);
        changes
    }

    fn repository_file(
        &self,
        path: &ProjectPath,
    ) -> Option<(crate::repository_generation::GenerationFile<'_>, FileKey)> {
        let (source, executable, file_key) = if let Some(file) = self.files.get(path) {
            (file.source(), file.executable(), file.file_key())
        } else {
            let file = self
                .text_files
                .get(path)
                .or_else(|| self.framework_sources.get(path))?;
            (file.content(), file.executable(), file.file_key())
        };
        Some((
            crate::repository_generation::GenerationFile {
                source,
                source_key: file_key.clone(),
                executable,
                lexical: None,
                lexical_context: Some(self.lexical_context(path)),
                semantic: None,
            },
            file_key.clone(),
        ))
    }

    /// How this index reads `path`: as source, as text, as a notebook, and under which
    /// framework.
    ///
    /// A page is a template or not, however many components name it. The ranges are those of
    /// the templates `path` itself holds, so the file's own text bounds the answer.
    fn lexical_context(&self, path: &ProjectPath) -> String {
        let framework = self
            .frameworks
            .for_path(path)
            .map(|context| (context.angular, context.templates.as_slice()));
        serde_json::to_string(&(
            self.files.contains_key(path),
            self.text_files.contains_key(path),
            self.notebooks.contains_key(path),
            framework,
        ))
        .expect("lexical classification and source ranges serialize")
    }

    /// The records of one large file, as the store writes them.
    fn large_file_records(
        &self,
        path: &ProjectPath,
        unit_bytes_max: usize,
    ) -> Result<Vec<crate::lexical::LexicalDocumentRecord>, RiftError> {
        let mut documents = self.index_documents_for([path]);
        leave_out_wide_units(&mut documents, unit_bytes_max);
        crate::lexical::lexical_records(&documents)
    }

    fn repository_lexical_rows<'a>(
        &self,
        paths: impl Iterator<Item = &'a ProjectPath>,
        unit_bytes_max: usize,
    ) -> Result<BTreeMap<ProjectPath, Vec<u8>>, RiftError> {
        // Temporary document fields can be wider than their encoded projections.
        // Release them after each bounded group, before assembling the commit.
        const PATHS_PER_BATCH: usize = 16;
        let paths = paths.collect::<Vec<_>>();
        if paths.len() <= PATHS_PER_BATCH {
            return self.project_repository_paths(paths.into_iter(), unit_bytes_max);
        }
        let batches = paths
            .par_chunks(PATHS_PER_BATCH)
            .map(|paths| self.project_repository_paths(paths.iter().copied(), unit_bytes_max))
            .collect::<Vec<_>>();
        let mut projections = BTreeMap::new();
        for batch in batches {
            projections.extend(batch?);
        }
        Ok(projections)
    }

    fn project_repository_paths<'a>(
        &self,
        paths: impl Iterator<Item = &'a ProjectPath>,
        unit_bytes_max: usize,
    ) -> Result<BTreeMap<ProjectPath, Vec<u8>>, RiftError> {
        // Rows of a served tree resolve through the index, so they carry no declaration
        // facts. Only rows of retained commits do.
        bounded_lexical_projections(
            self.index_documents_for(paths),
            &HashMap::new(),
            unit_bytes_max,
        )
    }

    /// Lexical rows for files of one retained commit, from committed source. Each file is
    /// parsed by the provider that claims its path into the same static facts a checkout
    /// holds, then documented by the builder the served tree uses. Framework templates and
    /// notebook cells are not derived for committed source.
    ///
    /// # Errors
    /// Returns an encoding error.
    pub(crate) fn committed_lexical_rows(
        &self,
        files: &[CommittedFile<'_>],
        unit_bytes_max: usize,
    ) -> Result<BTreeMap<ProjectPath, Vec<u8>>, RiftError> {
        const PATHS_PER_BATCH: usize = 16;
        let batches = files
            .par_chunks(PATHS_PER_BATCH)
            .map(|files| {
                let mut units = Vec::new();
                let mut declarations = HashMap::new();
                let mut left_out = LeftOut::default();
                for file in files {
                    let (text, facts) = self.committed_static_facts(file);
                    if let Some(facts) = &facts {
                        repository_declarations(facts, file.source, &mut declarations);
                    }
                    self.push_file_documents(
                        facts.as_ref(),
                        text.as_ref(),
                        &mut units,
                        &mut left_out,
                    );
                }
                bounded_lexical_projections(units, &declarations, unit_bytes_max)
            })
            .collect::<Vec<_>>();
        let mut projections = BTreeMap::new();
        for batch in batches {
            projections.extend(batch?);
        }
        Ok(projections)
    }

    /// The static facts of one committed file, parsed the way a checkout read parses it.
    /// Returns the text a search reads, when the file holds text, and the parsed file,
    /// when a provider claims it and its syntax bounds admit it. A file whose
    /// classification or parse fails is left out with a warning; the commit goes on.
    pub(crate) fn committed_static_facts(
        &self,
        file: &CommittedFile<'_>,
    ) -> (Option<TextSourceFile>, Option<IndexedFile>) {
        let absolute = self.root.join(file.path.as_str());
        let text = TextSourceFile::keyed(
            file.path.clone(),
            file.source.to_owned(),
            file.file_key.clone(),
            file.executable,
            None,
            None,
            None,
        );
        let read = self
            .language
            .classifies(&absolute)
            .and_then(|class| match class {
                Some(ClassifiedPath::Source(provider)) => {
                    syntax_read(&text, &absolute, provider, self.limits.syntax()).map(Some)
                }
                Some(ClassifiedPath::Text) | None => Ok(None),
            });
        match read {
            Ok(None) => (Some(text), None),
            Ok(Some(IndexRead::Included(parsed))) => (Some(text), Some(parsed)),
            Ok(Some(IndexRead::Skipped(warning))) if warning.holds_text() => (Some(text), None),
            Ok(Some(IndexRead::Skipped(_))) => (None, None),
            Err(error) => {
                rift_tracing::warn!(
                    component = "index",
                    operation = "index.history_fill",
                    path = file.path.as_str(),
                    error = error.slug().as_str(),
                    "committed file left out of history rows: it could not be read"
                );
                (None, None)
            }
        }
    }
}

/// One file of a retained commit: its path, committed text, the key the commit recorded
/// for it, and its executable bit.
#[derive(Debug, Clone)]
pub(crate) struct CommittedFile<'a> {
    pub(crate) path: &'a ProjectPath,
    pub(crate) source: &'a str,
    pub(crate) file_key: FileKey,
    pub(crate) executable: bool,
}

/// Leaves out each document wider than `unit_bytes_max`, then encodes the rest per path.
fn bounded_lexical_projections(
    mut documents: Vec<IndexDocument>,
    declarations: &HashMap<String, crate::lexical::RepositoryDeclaration>,
    unit_bytes_max: usize,
) -> Result<BTreeMap<ProjectPath, Vec<u8>>, RiftError> {
    leave_out_wide_units(&mut documents, unit_bytes_max);
    crate::lexical::repository_lexical_projections(&documents, declarations)
}

/// Leaves out each document wider than `unit_bytes_max`, each with a warning.
fn leave_out_wide_units(documents: &mut Vec<IndexDocument>, unit_bytes_max: usize) {
    documents.retain(|document| {
        let observed = document.content().len();
        if observed <= unit_bytes_max {
            return true;
        }
        rift_tracing::warn!(
            component = "index",
            operation = "index.build",
            path = document.project_path().map_or("", ProjectPath::as_str),
            observed,
            maximum = unit_bytes_max,
            "lexical unit left out of the search index: its content exceeds the unit byte bound"
        );
        false
    });
}

/// Adds the declaration facts of every symbol `file` declares in `source`, keyed by the
/// identity its symbol row carries.
fn repository_declarations(
    file: &IndexedFile,
    source: &str,
    declarations: &mut HashMap<String, crate::lexical::RepositoryDeclaration>,
) {
    let language = file.syntax().language();
    let segment = language.identity_segment();
    let lines = rift_core::line::line_starts(source);
    for symbol in file.syntax().symbols() {
        declarations.insert(
            symbol.provider_address(&segment, file.path().as_str()),
            crate::lexical::RepositoryDeclaration {
                language: language.clone(),
                exact_kind: rift_core::ExactKind(symbol.kind.to_owned()),
                start: symbol.range.start,
                end: symbol.range.end,
                line: rift_core::line::line_of(&lines, symbol.range.start),
            },
        );
    }
}

impl WorkspaceIndex {
    /// Selects the stored generation whose full source inventory matches this capture.
    /// The comparison also covers text-only paths and executable metadata.
    ///
    /// # Errors
    /// Returns a storage error if the current generation cannot be read.
    pub fn repository_generation(
        &self,
        policy: &str,
    ) -> Result<Option<crate::repository_generation::RepositoryRead>, RiftError> {
        let Some(view) = self.content_cache.repository_view(&self.owner, policy)? else {
            return Ok(None);
        };
        let revision = self.revision.to_string();
        view.pin_revision(&revision)
    }

    /// The repository generation that stores the publication of this overlay's base: the
    /// one the base pinned, else the one its own checkout has committed for the revision
    /// it holds. `None` for an index that holds every file, and for a base whose
    /// publication is not stored, which the lexical write commits after the base is
    /// published.
    ///
    /// # Errors
    /// Returns a storage error if the base's current generation cannot be read.
    pub fn base_generation(&self, policy: &str) -> Result<Option<i64>, RiftError> {
        let Some((base, _)) = self.under() else {
            return Ok(None);
        };
        if let Some(generation) = base.generation() {
            return Ok(Some(generation));
        }
        Ok(base
            .index()
            .repository_generation(policy)?
            .map(|read| read.generation()))
    }

    /// The tree revision this publication answers for, `<origin>.<serial>`.
    #[must_use]
    pub fn tree_revision(&self) -> String {
        self.revision.to_string()
    }

    /// Returns the file identity of the bytes read at `path`, whichever class holds it, the
    /// files left out included.
    ///
    /// This is what resolves an observation into a change set: the caller hashes the
    /// path's current bytes and compares them with what this publication indexed.
    #[must_use]
    pub fn file_key(&self, path: &ProjectPath) -> Option<&FileKey> {
        self.files
            .get(path)
            .map(|file| file.file_key())
            .or_else(|| self.text_files.get(path).map(|file| file.file_key()))
            .or_else(|| self.left_out.get(path).map(|state| &state.content))
    }

    /// Returns the captured stat or Git identity without reading source bytes.
    #[must_use]
    pub fn captured_file_identity(&self, path: &ProjectPath) -> Option<FileIdentity> {
        self.text_files.get(path).and_then(|file| file.identity)
    }

    /// Whether this publication holds the selected Git blob or the freshly read saved bytes.
    /// Unproven stat records require comparison with the bytes already retained here.
    #[must_use]
    pub fn holds_source(&self, path: &ProjectPath, identity: &FileIdentity, bytes: &[u8]) -> bool {
        let Some(file) = self.text_files.get(path) else {
            return false;
        };
        // A file an overlay takes from its base is held under the base checkout's read:
        // this tree's own read of it answers.
        let read = self
            .reads_taking(path)
            .map_or_else(|| file.read_record(), |reads| reads.get(path).copied());
        match identity {
            FileIdentity::Blob { .. } => read.map_or_else(
                || file.identity == Some(*identity),
                |read| read.identity == *identity,
            ),
            FileIdentity::Stat(stat) => read.is_some_and(|read| {
                read.stat == *stat && (read.proven || file.content.as_bytes() == bytes)
            }),
        }
    }

    /// The source this publication holds for `path` once `bytes`, a tree's own fresh read of
    /// the file, prove to be it, shared through the process-wide content cache: equal blobs
    /// read under any checkout answer with one allocation, and no copy of the file is kept.
    /// `None` when the file moved since this publication read it.
    #[must_use]
    pub fn shared_source(
        &self,
        path: &ProjectPath,
        identity: &FileIdentity,
        bytes: &[u8],
    ) -> Option<Arc<String>> {
        if !self.holds_source(path, identity, bytes) {
            return None;
        }
        let file = self.files.get(path)?;
        let Some(key) = self
            .text_files
            .get(path)
            .and_then(|text| text.cache_identity())
        else {
            return Some(Arc::clone(file.source_content()));
        };
        let Some(provider) = registry::provider_for_language(file.syntax().language()) else {
            return Some(Arc::clone(file.source_content()));
        };
        let context = (
            self.limits.syntax(),
            rift_syntax::syntax_cache_path_mode(file.syntax().language(), path),
        );
        let (source, _) = self.content_cache.insert(
            &key,
            context,
            provider,
            file.source_content(),
            file.syntax_facts(),
            self.limits.files_max(),
        );
        Some(source)
    }

    /// Returns the captured bytes and executable state identity of a path.
    #[must_use]
    pub fn file_state(&self, path: &ProjectPath) -> Option<FileState> {
        self.files
            .get(path)
            .map(|file| file.file_state())
            .or_else(|| {
                self.text_files
                    .get(path)
                    .or_else(|| self.framework_sources.get(path))
                    .map(|file| file.file_key.file_state(file.executable))
            })
            .or_else(|| {
                self.left_out
                    .get(path)
                    .map(|state| state.content.file_state(state.executable))
            })
    }

    /// The files this index leaves out of search as lockfiles `[search.text]
    /// excluded_lockfiles` names, in project-path order. Each one's file key stays recorded,
    /// but no search answers from it.
    pub fn excluded_lockfiles(&self) -> impl Iterator<Item = &ProjectPath> {
        self.left_out
            .keys()
            .filter(|path| self.language.excludes_lockfile(Path::new(path.as_str())))
    }

    /// What this index records at `path`: the file identity of the bytes it read there, the
    /// files it left out after reading them included, or the warning naming a file it left
    /// out before reading a file identity.
    ///
    /// Warnings sit in project-path order, so the lookup is one binary search after the
    /// map probes [`Self::file identity`] makes.
    #[must_use]
    pub fn record(&self, path: &ProjectPath) -> Option<FileRecord> {
        self.file_state(path).map(FileRecord::Identity).or_else(|| {
            self.warnings
                .binary_search_by(|warning| warning.path().cmp(path))
                .ok()
                .map(|position| FileRecord::LeftOut(self.warnings[position].clone()))
        })
    }

    fn omitted_while_changing(&self, path: &ProjectPath) -> bool {
        matches!(
            self.record(path),
            Some(FileRecord::LeftOut(WorkspaceIndexWarning::Rewritten(_)))
        )
    }

    /// Whether this index holds at least one file below `directory`, the files it left
    /// out included.
    ///
    /// A filesystem event on a directory the index holds files under can move every one
    /// of them at once, and this is what tells such a directory apart from an
    /// extensionless file. Every held file sits in `text_files` and every other tree
    /// entry in `left_out`, so two ordered-map probes answer in logarithmic time.
    #[must_use]
    pub fn holds_files_below(&self, directory: &ProjectPath) -> bool {
        let prefix = format!("{}/", directory.as_str());
        self.text_files.holds_below(&prefix) || self.left_out.holds_below(&prefix)
    }

    /// The files and folders this index left out because the process had no permission to
    /// read them.
    pub fn denied_paths(&self) -> impl Iterator<Item = &ProjectPath> {
        self.warnings.iter().filter_map(|warning| match warning {
            WorkspaceIndexWarning::UnreadableSource(path)
            | WorkspaceIndexWarning::UnreadableFolder(path) => Some(path),
            _ => None,
        })
    }

    /// Whether this index left out `path` itself, or anything below it, because the process
    /// had no permission to read it.
    ///
    /// The files of a folder that opens again report no event of their own, so an event on
    /// the folder is all that tells they can be read now.
    #[must_use]
    pub fn denied_at_or_below(&self, path: &ProjectPath) -> bool {
        self.any_denied_from(path, |_| true)
    }

    /// Whether this index left out `path` itself, or anything below it, for want of
    /// permission, and the process has that permission now or the entry is gone.
    ///
    /// Work is one probe of the disk per entry left out there, up to the first that opened.
    #[must_use]
    pub fn opened_at_or_below(&self, path: &ProjectPath) -> bool {
        self.any_denied_from(path, |denied| {
            !closed_on_disk(&self.root.join(denied.as_str()))
        })
    }

    /// Whether `accepts` holds for an entry at or below `path` left out for want of
    /// permission.
    fn any_denied_from(&self, path: &ProjectPath, accepts: impl Fn(&ProjectPath) -> bool) -> bool {
        let denied = |warning: &WorkspaceIndexWarning| match warning {
            WorkspaceIndexWarning::UnreadableSource(path)
            | WorkspaceIndexWarning::UnreadableFolder(path) => accepts(path),
            _ => false,
        };
        let at = self
            .warnings
            .partition_point(|warning| warning.path() < path);
        let prefix = format!("{}/", path.as_str());
        let below = self
            .warnings
            .partition_point(|warning| warning.path().as_str() < prefix.as_str());
        self.warnings[at..]
            .iter()
            .take_while(|warning| warning.path() == path)
            .chain(
                self.warnings[below..]
                    .iter()
                    .take_while(|warning| warning.path().as_str().starts_with(&prefix)),
            )
            .any(denied)
    }

    /// Derives index documents from this index: one document per indexed symbol, carrying
    /// its name, qualified name, derived identifier terms, signature, and attached
    /// documentation, and one or more documents per file text search reads, parsed or text
    /// alone, carrying the file's text, the one copy the store keeps: one whole document
    /// when the file is within `[search.text].max_chunk`, one per chunk otherwise. A chunked
    /// file's documents share its real path and share an identity built from that path plus
    /// the chunk index, so a hit still maps back to the file it came from.
    ///
    /// A fact no provider published stays absent. Nothing substitutes a declaration's own
    /// text into the signature or documentation field, because a reader weighs those
    /// fields apart and would then be weighing the same bytes twice.
    ///
    /// `force_include` files stay outside this derivation: that on-demand walk's contract
    /// covers source units read for one request, not the persistent lexical index.
    #[must_use]
    pub fn index_documents(&self) -> Vec<IndexDocument> {
        rift_tracing::traced!(
            component = "index",
            operation = "index.lexical_units",
            files = self.files.len(),
            {
                let mut documents = Vec::with_capacity(self.files.len() + self.text_files.len());
                let mut left_out = LeftOut::default();
                for file in self.files() {
                    push_symbol_documents(&mut documents, file, &mut left_out);
                }
                for file in self.searched_text_files() {
                    if is_notebook_path(file.path()) {
                        continue;
                    }
                    push_text_documents(
                        &mut documents,
                        file,
                        self.text_chunk_bytes_max(),
                        &mut left_out,
                    );
                }
                documents.extend(crate::documentation::cell_documents(
                    &self.notebooks.flattened(),
                    self.text_chunk_bytes_max_usize(),
                    &mut left_out,
                ));
                left_out.report();
                documents
            }
        )
    }

    /// Records this index's declarations against every identifier `query` carried.
    ///
    /// Each extracted candidate is matched separately and an identity keeps its best class,
    /// so a question naming two identifiers ranks a declaration by the stronger of the two
    /// rather than by whichever was written first. `included` is the caller's own path
    /// selector; a declaration it excludes contributes nothing.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when a matched declaration cannot be read.
    pub fn observe_identifiers(
        &self,
        query: &ParsedQuery,
        included: impl Fn(&IndexedFile) -> bool,
        ranking: &mut IdentifierRanking,
    ) -> Result<(), RiftError> {
        for candidate in query.candidates() {
            for matched in self.symbols(candidate.text())? {
                if !included(matched.file) {
                    continue;
                }
                ranking.observe_match(
                    declaration_identity(matched),
                    candidate.position(),
                    matched.rank,
                );
            }
        }
        Ok(())
    }

    /// This index's declarations as one identifier ranking input, best first.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when a matched declaration cannot be read.
    pub fn identifier_input(&self, query: &ParsedQuery) -> Result<RankingInput, RiftError> {
        let mut ranking = IdentifierRanking::new();
        self.observe_identifiers(query, |_| true, &mut ranking)?;
        Ok(ranking.into_input())
    }

    /// Appends one file's documents: one per declaration of its static facts, then its
    /// text documents. The served tree and committed source share this builder.
    fn push_file_documents(
        &self,
        file: Option<&IndexedFile>,
        text: Option<&TextSourceFile>,
        units: &mut Vec<IndexDocument>,
        left_out: &mut LeftOut,
    ) {
        if let Some(file) = file {
            push_symbol_documents(units, file, left_out);
        }
        if let Some(file) = text
            && !is_notebook_path(file.path())
            && !self.text_inclusion.skips(file.content().len())
        {
            push_text_documents(units, file, self.text_chunk_bytes_max(), left_out);
        }
    }

    /// Derives index documents for the named paths alone, in the same shapes
    /// [`Self::index_documents`] derives for the whole index.
    ///
    /// A path this index no longer holds contributes nothing, which is what a removed file
    /// owes: its stored documents are deleted by path rather than replaced.
    #[must_use]
    pub fn index_documents_for<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a ProjectPath>,
    ) -> Vec<IndexDocument> {
        let paths = paths.into_iter().cloned().collect::<BTreeSet<_>>();
        let mut units = Vec::new();
        let mut left_out = LeftOut::default();
        for path in &paths {
            self.push_file_documents(
                self.files.get(path).map(AsRef::as_ref),
                self.text_files.get(path).map(AsRef::as_ref),
                &mut units,
                &mut left_out,
            );
        }
        units.extend(crate::documentation::cell_documents_for(
            &self.notebooks.flattened(),
            self.text_chunk_bytes_max_usize(),
            &paths,
            &mut left_out,
        ));
        units
    }

    /// Returns each text file split into more than one lexical chunk, paired with its chunk
    /// count, so a caller can report the split instead of the index silently absorbing it.
    #[must_use]
    pub fn chunked_text_files(&self) -> Vec<(ProjectPath, usize)> {
        self.searched_text_files()
            .filter(|file| exceeds_chunk_bound(file.content().len(), self.text_chunk_bytes_max()))
            .map(|file| {
                let chunks = text_chunks(
                    file.content(),
                    checked_chunk_bytes_max(self.text_chunk_bytes_max()),
                );
                (file.path().clone(), chunks.len())
            })
            .collect()
    }

    /// Returns typed provider recipe used for this index.
    #[must_use]
    pub const fn composition(&self) -> &ProviderComposition {
        &self.composition
    }

    /// Returns exact visible source identity captured by this index.
    #[must_use]
    pub const fn revision(&self) -> &WorkspaceRevision {
        &self.revision
    }

    /// The revision that names the indexed text: it stays while a rebuild finds other stats
    /// or files the index leaves out, and moves with the text of an indexed file.
    #[must_use]
    pub const fn text_revision(&self) -> &WorkspaceRevision {
        &self.text_revision
    }

    /// Whether this workspace was discovered inside a Git repository.
    #[must_use]
    pub fn has_git_repository(&self) -> bool {
        self.content_cache.has_repository_location()
    }

    /// The normalized Contribution graph of the files this index holds itself: for an overlay
    /// the changed ones alone. [`Self::graph_layers`] reads the records of the whole tree.
    #[must_use]
    pub fn own_graph(&self) -> &NormalizedGraph {
        self.semantics.graph()
    }

    /// Original use evidence of every kind from the captured static pass, before graph
    /// projection.
    pub fn static_uses(&self) -> impl Iterator<Item = rift_analysis::StaticUse<'_>> {
        self.static_uses_of(None)
    }

    /// The uses of [`Self::static_uses`] whose kind is one of `kinds`, in its order, and all
    /// of them without `kinds`.
    pub(crate) fn static_uses_of<'a>(
        &'a self,
        kinds: Option<&'a [rift_protocol::read::EdgeKind]>,
    ) -> Box<dyn Iterator<Item = rift_analysis::StaticUse<'a>> + 'a> {
        let own = self.resolved_edges().unwrap_or(&self.semantics);
        let resolved = self.resolved_edges().is_some();
        let own = own.static_uses_of(kinds).filter(move |row| {
            !resolved
                || self
                    .invalidated()
                    .is_some_and(|paths| paths.contains(row.source.unit().key().as_str()))
        });
        let base = self.base().into_iter().flat_map(move |base| {
            base.index().static_uses_of(kinds).filter(move |row| {
                !self
                    .invalidated()
                    .is_some_and(|paths| paths.contains(row.source.unit().key().as_str()))
            })
        });
        Box::new(own.chain(base))
    }

    /// The uses of [`Self::static_uses`] that the file `unit` states, in its order.
    pub(crate) fn unit_static_uses<'a>(
        &'a self,
        unit: &'a rift_core::SourceUnitId,
    ) -> impl Iterator<Item = rift_analysis::StaticUse<'a>> + 'a {
        self.stating_uses(unit)
            .into_iter()
            .flat_map(move |semantics| semantics.file_static_uses(unit))
    }

    /// Every use the file `unit` states, the repeated rows [`Self::unit_static_uses`] drops
    /// included.
    pub(crate) fn unit_stated_uses<'a>(
        &'a self,
        unit: &'a rift_core::SourceUnitId,
    ) -> impl Iterator<Item = rift_analysis::StaticUse<'a>> + 'a {
        self.stating_uses(unit)
            .into_iter()
            .flat_map(move |semantics| semantics.file_stated_uses(unit))
    }

    /// The uses of [`Self::unit_static_uses`] whose expression has one of `ranges`, in its
    /// order.
    pub(crate) fn unit_static_uses_at<'a>(
        &'a self,
        unit: &'a rift_core::SourceUnitId,
        ranges: BTreeSet<(u64, u64)>,
    ) -> impl Iterator<Item = rift_analysis::StaticUse<'a>> + 'a {
        self.stating_uses(unit)
            .into_iter()
            .flat_map(move |semantics| semantics.file_static_uses_at(unit, ranges.clone()))
    }

    /// The publications that state the uses of the file `unit`, this layer's before its
    /// base's.
    fn stating_uses(&self, unit: &rift_core::SourceUnitId) -> Vec<&Arc<WorkspaceSemantics>> {
        let hidden = self.hides_base_uses(unit);
        let own = match self.resolved_edges() {
            Some(edges) => hidden.then_some(edges),
            None => Some(&self.semantics),
        };
        let base = self.base().filter(|_| !hidden);
        own.into_iter()
            .chain(
                base.into_iter()
                    .flat_map(|base| base.index().stating_uses(unit)),
            )
            .collect()
    }

    /// The located contribution edges the file `unit` states, from the layer that answers
    /// for its uses.
    pub(crate) fn unit_edges<'a>(
        &'a self,
        unit: &'a rift_core::SourceUnitId,
    ) -> Box<dyn Iterator<Item = &'a rift_provider::NormalizedEdge> + 'a> {
        let hidden = self.hides_base_uses(unit);
        let own = match self.resolved_edges() {
            Some(edges) => hidden.then_some(edges),
            None => Some(&self.semantics),
        };
        let own = own
            .into_iter()
            .flat_map(move |semantics| semantics.graph().file_edges(unit))
            .filter(|edge| edge.occurrence().is_some());
        let base = self.base().filter(|_| !hidden);
        Box::new(
            own.chain(
                base.into_iter()
                    .flat_map(move |base| base.index().unit_edges(unit)),
            ),
        )
    }

    /// The files `select` takes from the use directory of each layer, without those another
    /// layer answers for.
    pub(crate) fn units_of_uses(
        &self,
        select: &dyn Fn(&rift_analysis::UseUnits, &mut BTreeSet<rift_core::SourceUnitId>),
    ) -> BTreeSet<rift_core::SourceUnitId> {
        let mut units = BTreeSet::new();
        select(self.stated_uses().use_units(), &mut units);
        if self.resolved_edges().is_some() {
            units.retain(|unit| self.hides_base_uses(unit));
        }
        if let Some(base) = self.base() {
            units.extend(
                base.index()
                    .units_of_uses(select)
                    .into_iter()
                    .filter(|unit| !self.hides_base_uses(unit)),
            );
        }
        units
    }

    /// The package or runtime that owns `target`, which a use names outside the project.
    #[must_use]
    pub fn external_target_owner(
        &self,
        target: &rift_protocol::identity::SymbolAddress,
    ) -> Option<&rift_protocol::identity::SymbolNamespace> {
        self.external_target_owner_within(target, &|_| true)
    }

    /// The owner of every target a use names outside the project, as
    /// [`Self::external_target_owner`] gives it, read in one pass over the uses.
    #[must_use]
    pub fn external_target_owners(
        &self,
    ) -> std::collections::BTreeMap<
        rift_protocol::identity::SymbolAddress,
        &rift_protocol::identity::SymbolNamespace,
    > {
        use rift_protocol::identity::SymbolNamespace;
        let mut owners = std::collections::BTreeMap::new();
        for row in self.static_uses() {
            if let (rift_provider::NormalizedTarget::Symbol(target), Some(owner)) =
                (row.target, row.target_owner)
                && matches!(
                    owner,
                    SymbolNamespace::Runtime { .. } | SymbolNamespace::Package { .. }
                )
            {
                let held = owners.entry(target).or_insert(owner);
                *held = std::cmp::max(*held, owner);
            }
        }
        owners
    }

    fn external_target_owner_within(
        &self,
        target: &rift_protocol::identity::SymbolAddress,
        within: &dyn Fn(&rift_core::SourceUnitId) -> bool,
    ) -> Option<&rift_protocol::identity::SymbolNamespace> {
        let base = self.base().and_then(|base| {
            base.index().external_target_owner_within(target, &|unit| {
                within(unit) && !self.hides_base_uses(unit)
            })
        });
        // No owner is greater than a runtime, so the overlay's uses can't change it.
        if base.is_some_and(|owner| {
            matches!(
                owner,
                rift_protocol::identity::SymbolNamespace::Runtime { .. }
            )
        }) {
            return base;
        }
        let resolved = self.resolved_edges();
        let own = resolved
            .unwrap_or(&self.semantics)
            .external_target_owner(target, &|unit| {
                within(unit) && (resolved.is_none() || self.hides_base_uses(unit))
            });
        // The greatest owner counts, in whichever layer a use names it.
        base.max(own)
    }

    /// How many uses [`Self::static_uses`] yields. An overlay reads its base's held count
    /// and corrects it for the files the overlay answers for, so the count never walks
    /// the base's rows.
    #[must_use]
    pub fn static_use_count(&self) -> usize {
        let Some(base) = self.base() else {
            return self.semantics.static_use_count();
        };
        let hidden = |unit: &rift_core::SourceUnitId| self.hides_base_uses(unit);
        let own = self.resolved_edges().map_or_else(
            || self.semantics.static_use_count(),
            |edges| edges.static_use_count_in(&hidden),
        );
        let base = base.index();
        own + base.static_use_count() - base.static_use_count_in(&hidden)
    }

    /// How many of the uses [`Self::static_uses`] yields the files `within` accepts state.
    fn static_use_count_in(&self, within: &dyn Fn(&rift_core::SourceUnitId) -> bool) -> usize {
        let hidden = |unit: &rift_core::SourceUnitId| self.hides_base_uses(unit);
        let own = self.resolved_edges().map_or_else(
            || self.semantics.static_use_count_in(within),
            |edges| edges.static_use_count_in(&|unit| within(unit) && hidden(unit)),
        );
        own + self.base().map_or(0, |base| {
            base.index()
                .static_use_count_in(&|unit| within(unit) && !hidden(unit))
        })
    }

    /// Whether this overlay answers for the uses `unit` states in place of its base.
    fn hides_base_uses(&self, unit: &rift_core::SourceUnitId) -> bool {
        self.invalidated()
            .is_some_and(|paths| paths.contains(unit.key().as_str()))
    }

    /// Assembles readable symbol through its normalized record, read from the layer that
    /// holds the matched file. A symbol whose declarations no one layer answers for whole
    /// reads as the object this index assembled from both.
    ///
    /// # Errors
    ///
    /// Returns `RiftError` when normalized Contributions do not
    /// supply required portable facts.
    pub fn assembled_symbol(&self, matched: SymbolMatch<'_>) -> Result<ReadableSymbol, RiftError> {
        let identity = matched.symbol.provider_address(
            &matched.file.syntax().language().identity_segment(),
            matched.file.path().as_str(),
        );
        let layer = self
            .graph_layers()
            .find(|layer| layer.holds(matched.file.path()));
        let semantics = &layer.map_or(self, GraphLayer::index).semantics;
        if self.base().is_some()
            && let Some(position) = semantics.record_position(&identity)
            && let Some((_, Some(owner))) = semantics.graph().record_state(position)
            && let Some(object) = self.declarations()?.recovered(owner)
        {
            return object.clone();
        }
        Self::layer_symbol(semantics, identity)
    }

    /// The readable symbol the one record of a layer's own graph assembles to.
    fn layer_symbol(
        semantics: &WorkspaceSemantics,
        identity: String,
    ) -> Result<ReadableSymbol, RiftError> {
        ReadableSymbol::assembled_by(semantics, &identity).ok_or_else(|| {
            errors::index::workspace_provider()
                .source(ReadableSymbolMissing { identity })
                .error()
        })
    }

    /// The identity [`Self::assembled_symbol`] answers with for the declaration `provider`
    /// names, read from its record without assembling it.
    ///
    /// Any case the records do not decide answers [`DeclaredRecord::Unknown`], and the caller
    /// assembles the declaration.
    fn declared_record(
        &self,
        objects: &BTreeMap<SymbolAddress, Option<usize>>,
        records: &RecordObjects,
        provider: &str,
    ) -> DeclaredRecord<'_> {
        let graph = self.semantics.graph();
        let Some(position) = self
            .semantics
            .record_position(provider)
            .filter(|position| records.readable(*position))
        else {
            return DeclaredRecord::Unknown;
        };
        match graph.record_state(position) {
            Some((_, None)) => DeclaredRecord::Unidentified,
            Some((_, Some(identity)))
                if objects.get(identity).copied().flatten() == Some(position) =>
            {
                DeclaredRecord::Identified(identity)
            }
            _ => DeclaredRecord::Unknown,
        }
    }

    /// The symbol one declaration binds while the directory is built: the one
    /// [`Self::declared_record`] answers with, and the one its assembled record has otherwise.
    fn declaration_identity(
        &self,
        provider: &str,
        objects: &BTreeMap<SymbolAddress, Option<usize>>,
        records: &RecordObjects,
    ) -> Result<Option<SymbolAddress>, RiftError> {
        Ok(match self.declared_record(objects, records, provider) {
            DeclaredRecord::Identified(identity) => Some(identity.clone()),
            DeclaredRecord::Unidentified => None,
            DeclaredRecord::Unknown => Self::layer_symbol(&self.semantics, provider.to_owned())?
                .identity()
                .cloned(),
        })
    }

    /// Files the build left out of the index, whole or in part, in project-path order.
    ///
    /// Build and rebuild continue after invalid UTF-8, NUL bytes, a file beyond
    /// the configured per-file byte bound, or a syntax tree the provider refuses
    /// under one of its bounds. A file refused under one of those keeps its text
    /// ([`WorkspaceIndexWarning::holds_text`]).
    #[must_use]
    pub fn warnings(&self) -> &[WorkspaceIndexWarning] {
        &self.warnings
    }

    /// Finds declarations by exact, prefix, or substring name.
    ///
    /// # Errors
    ///
    /// Returns every matching declaration in rank order.
    pub fn symbols(&self, query: &str) -> Result<Vec<SymbolMatch<'_>>, RiftError> {
        Ok(symbol_matches(self.files(), query))
    }

    /// Matches retained declarations omitted from the portable Contribution collection.
    ///
    /// These matches carry physical facts, without an established canonical identity.
    ///
    /// # Errors
    /// Returns every omitted matching declaration in rank order.
    pub fn left_out_symbols(&self, query: &str) -> Result<Vec<SymbolMatch<'_>>, RiftError> {
        Ok(matching_symbols(self.files(), query, true))
    }

    /// Samples established identities retained during this index's capture.
    ///
    /// The sample holds at most two unique identities owned by this index. It performs
    /// no assembly, source reads, or canonical directory initialization.
    ///
    /// # Errors
    /// Returns [`RiftError`] for an invalid result limit.
    pub fn canonical_examples(&self, limit: usize) -> Result<Vec<SymbolAddress>, RiftError> {
        WorkspaceIndexLimits::validate_result_limit(limit)?;
        let mut examples = match self.base() {
            Some(_) => self.layered_examples(),
            None => self.canonical_examples.clone(),
        };
        examples.truncate(limit);
        Ok(examples)
    }

    /// Finds physical declarations carrying one established canonical identity.
    ///
    /// The directory belongs to this immutable index and is built once from its
    /// captured declarations. Objects without a physical declaration answer no match.
    ///
    /// # Errors
    /// Returns [`RiftError`] for an invalid result limit or failed symbol assembly.
    pub fn symbols_by_identity(
        &self,
        identity: &SymbolAddress,
        limit: usize,
    ) -> Result<Vec<SymbolMatch<'_>>, RiftError> {
        Ok(self.symbols_by_identity_page(identity, 0, limit)?.0)
    }

    /// Finds declarations by the provider-local key held in an index document.
    ///
    /// This lookup does not establish a canonical symbol FQDN. Its directory
    /// belongs to the same immutable physical declaration inventory.
    ///
    /// # Errors
    /// Returns [`RiftError`] for an invalid result limit or failed symbol assembly.
    pub fn symbols_by_provider_identity(
        &self,
        identity: &str,
        limit: usize,
    ) -> Result<Vec<SymbolMatch<'_>>, RiftError> {
        WorkspaceIndexLimits::validate_result_limit(limit)?;
        let declarations = self
            .symbol_declarations
            .get_or_init(|| self.build_symbol_declarations().map(Arc::new))
            .as_ref()
            .map_err(Clone::clone)?;
        Ok(declarations
            .provider_bindings(identity)
            .take(limit)
            .filter_map(|(path, index)| self.declaration_match(path, *index))
            .collect())
    }

    fn declaration_match(&self, path: &ProjectPath, index: usize) -> Option<SymbolMatch<'_>> {
        let file = self.file(path)?;
        let symbol = file.syntax().symbols().get(index)?;
        let rank = symbol_rank(symbol, &IdentifierMatcher::new(&symbol.qualified_name))?;
        Some(SymbolMatch { file, symbol, rank })
    }

    /// Module sources requested by placement of the selected captured declarations. `tree`
    /// states which files the tree holds and names what lies in one of its folders.
    ///
    /// # Errors
    /// Returns an error when the resolver input or requested paths exceed analysis bounds, or
    /// when a folder cannot be listed.
    pub fn selected_module_sources(
        &self,
        selected: &BTreeSet<ProjectPath>,
        tree: (&dyn Fn(&str) -> bool, &rift_analysis::FolderNames<'_>),
    ) -> Result<BTreeSet<ProjectPath>, RiftError> {
        let contents = IndexContents {
            files: self.files.flattened().into_owned(),
            text_files: self.text_files.flattened().into_owned(),
            ..IndexContents::default()
        };
        contents.module_source_paths(&self.owner, self.limits, tree, selected)
    }

    /// Physical sources reached through stored module-placement dependencies.
    ///
    /// An overlay places its whole tree when it resolves its edges, so that resolution
    /// names the dependents of both layers.
    pub fn binding_dependents(&self, path: &str) -> impl Iterator<Item = &str> {
        self.resolved_edges()
            .unwrap_or(&self.semantics)
            .binding_dependents(path)
    }

    /// Every source that holds an Angular component with each template file it names, whether
    /// this index holds that file or not. The component decides how its template is read.
    pub fn component_templates(&self) -> impl Iterator<Item = (&ProjectPath, ProjectPath)> {
        self.frameworks.component_templates()
    }

    /// Resolves one established object from this immutable normalized graph.
    ///
    /// Objects without source bindings remain readable. This lookup retains full facts;
    /// public projections apply their existing name bound before serving them.
    ///
    /// # Errors
    /// Returns [`RiftError`] when an established record cannot supply readable facts.
    pub fn object_by_identity(
        &self,
        identity: &SymbolAddress,
    ) -> Result<Option<ReadableSymbol>, RiftError> {
        let declarations = self
            .symbol_declarations
            .get_or_init(|| self.build_symbol_declarations().map(Arc::new))
            .as_ref()
            .map_err(Clone::clone)?;
        if declarations.ambiguous(identity) {
            return errors::server::read_unavailable()
                .operation("symbols")
                .detail("independent candidates require source and complete binding selection")
                .fail();
        }
        declarations
            .object(identity)
            .map(|(identity, object)| object.read(identity).clone())
            .transpose()
    }

    /// The established identity of the declaration at `position` in `path`.
    ///
    /// # Errors
    /// Returns [`RiftError`] when the canonical declaration directory cannot be built.
    pub fn symbol_fqdn_at(
        &self,
        path: &ProjectPath,
        position: usize,
    ) -> Result<Option<SymbolAddress>, RiftError> {
        let declarations = self
            .symbol_declarations
            .get_or_init(|| self.build_symbol_declarations().map(Arc::new))
            .as_ref()
            .map_err(Clone::clone)?;
        Ok(declarations.address(path, position).cloned())
    }

    /// Returns a bounded page of physical declarations and the complete binding count.
    ///
    /// # Errors
    /// Returns [`RiftError`] for an invalid result limit or failed symbol assembly.
    pub fn symbols_by_identity_page(
        &self,
        identity: &SymbolAddress,
        offset: usize,
        limit: usize,
    ) -> Result<(Vec<SymbolMatch<'_>>, usize), RiftError> {
        WorkspaceIndexLimits::validate_result_limit(limit)?;
        let declarations = self
            .symbol_declarations
            .get_or_init(|| self.build_symbol_declarations().map(Arc::new))
            .as_ref()
            .map_err(Clone::clone)?;
        let (bindings, total) = declarations.page(identity, offset, limit);
        let page = bindings
            .filter_map(|(path, index)| self.declaration_match(path, *index))
            .collect();
        Ok((page, total))
    }

    /// Ranks the declarations that define a symbol before its implementations.
    fn order_declarations<K: Ord>(&self, rows: &mut [(K, Binding)]) {
        rows.sort_by(|left, right| left.0.cmp(&right.0));
        for group in rows.chunk_by_mut(|left, right| left.0 == right.0) {
            if group.len() == 1 {
                continue;
            }
            let bindings = group
                .iter()
                .map(|(_, binding)| binding.clone())
                .collect::<Vec<_>>();
            let keys = self.order_keys(&bindings, |held| {
                self.semantics.graph().definition_ranks(held)
            });
            let mut ordered = keys.into_iter().zip(bindings).collect::<Vec<_>>();
            ordered.sort_by_key(|(key, _)| *key);
            for (row, (_, binding)) in group.iter_mut().zip(ordered) {
                row.1 = binding;
            }
        }
    }

    /// The rank of each of `bindings` among the declarations of its symbol: a declaration
    /// that defines the symbol ranks before its implementations, as `definition_ranks` ranks
    /// them.
    fn order_keys<'index>(
        &'index self,
        bindings: &[(ProjectPath, usize)],
        definition_ranks: impl FnOnce(&[&rift_core::Contribution]) -> Vec<u8>,
    ) -> Vec<Option<(IdentifierMatch, u8, &'index str)>> {
        let declared = bindings
            .iter()
            .map(|(path, index)| self.declaration_match(path, *index))
            .collect::<Vec<_>>();
        let contributions = declared
            .iter()
            .map(|matched| {
                let matched = matched.as_ref()?;
                self.semantics
                    .syntax_contribution(&matched.symbol.provider_address(
                        &matched.file.syntax().language().identity_segment(),
                        matched.file.path().as_str(),
                    ))
            })
            .collect::<Vec<_>>();
        let held = contributions.iter().copied().flatten().collect::<Vec<_>>();
        let mut ranks = definition_ranks(&held).into_iter();
        declared
            .iter()
            .zip(&contributions)
            .map(|(matched, contribution)| {
                let rank = contribution.and_then(|_| ranks.next()).unwrap_or_default();
                matched
                    .as_ref()
                    .map(|matched| (matched.rank, rank, matched.symbol.qualified_name.as_str()))
            })
            .collect()
    }

    /// Whether a left-out file leaves the captured object inventory short. Only a file a
    /// syntax provider claims holds declarations: a text file left out, binary or not, takes
    /// none with it.
    ///
    /// The warnings of an overlay name every file its own tree leaves out, the ones its base
    /// leaves out as well, so a file the base alone could not read counts for nothing here.
    ///
    /// Every candidate read asks, and a query over all symbols makes one per symbol, so
    /// the left-out files are matched against the language patterns once per index.
    fn inventory_partial(&self) -> bool {
        *self.left_out_reads.inventory_partial.get_or_init(|| {
            #[cfg(test)]
            symbol_view::candidates::COVERAGE_READS.with(|reads| reads.set(reads.get() + 1));
            self.warnings.iter().any(|warning| {
                warning.leaves_inventory_partial()
                    && !matches!(
                        self.language
                            .classifies(&self.root.join(warning.path().as_str())),
                        Ok(Some(ClassifiedPath::Text))
                    )
            })
        })
    }

    /// Whether retained declarations establish exact identity coverage for this language.
    ///
    /// # Errors
    /// Returns the captured provider failure if the immutable directory cannot be built.
    pub fn identity_coverage_complete(&self, language: &Language) -> Result<bool, RiftError> {
        let declarations = self
            .symbol_declarations
            .get_or_init(|| self.build_symbol_declarations().map(Arc::new))
            .as_ref()
            .map_err(Clone::clone)?;
        Ok(!self.inventory_partial() && declarations.language_complete(language))
    }

    /// Whether retained declarations establish exact absence for this one identity: its
    /// language is whole, or only packages other than the identity's own are incomplete.
    ///
    /// # Errors
    /// Returns the captured provider failure if the immutable directory cannot be built.
    pub fn exact_coverage_complete(&self, identity: &SymbolAddress) -> Result<bool, RiftError> {
        let declarations = self
            .symbol_declarations
            .get_or_init(|| self.build_symbol_declarations().map(Arc::new))
            .as_ref()
            .map_err(Clone::clone)?;
        Ok(!self.inventory_partial() && declarations.exact_complete(identity))
    }

    /// Records every declaration without identity against its package or language.
    fn record_unidentified(&self, declarations: &mut SymbolDeclarations) {
        let graph = self.semantics.graph();
        for position in 0..graph.record_count() {
            if graph
                .record_state(position)
                .is_some_and(|(_, identity)| identity.is_none())
            {
                for (binding, facts) in graph.record_member_facts(position) {
                    // An error-free file no Rust namespace reaches has no identity to
                    // establish, so it leaves exact absence decidable.
                    if binding.is_some_and(|source| self.exempts_missing_identity(source.unit())) {
                        continue;
                    }
                    if let Some(facts) = facts {
                        declarations.record_incomplete(
                            facts.language().identity_segment(),
                            binding.and_then(|source| self.semantics.crate_of(source.unit())),
                            binding
                                .and_then(|source| self.files.get(source.unit().key().as_str()))
                                .map(|file| file.path().clone()),
                        );
                    }
                }
            }
        }
    }

    fn symbol_coverage(&self) -> SymbolDeclarations {
        let mut declarations = SymbolDeclarations::default();
        self.record_unidentified(&mut declarations);
        for file in self.files.own().values() {
            if !file.syntax().left_out_symbols().is_empty() {
                let unit = rift_core::SourceUnitId::for_project(file.path()).ok();
                declarations.record_incomplete(
                    file.syntax().language().identity_segment(),
                    unit.as_ref().and_then(|unit| self.semantics.crate_of(unit)),
                    Some(file.path().clone()),
                );
            }
        }
        declarations
    }

    /// Builds the directory over the files this index holds itself; an overlay then reads
    /// every other path from its base's directory.
    ///
    /// It assembles none of the objects: a file of 80,000 declarations has as many, and the
    /// reads after an edit of it ask for a few.
    #[rift_tracing::timed("index.symbol_declarations", component = "index")]
    fn build_symbol_declarations(&self) -> Result<SymbolDeclarations, RiftError> {
        let graph = self.semantics.graph();
        let mut declarations = self.symbol_coverage();
        declarations.objects =
            SymbolDeclarations::object_positions((0..graph.record_count()).map(|position| {
                graph
                    .record_state(position)
                    .and_then(|(_, identity)| identity)
            }));
        let records = RecordObjects::of(&self.semantics);
        let count = self
            .files
            .own()
            .values()
            .map(|file| file.syntax().symbols().len())
            .sum();
        declarations.provider.reserve_exact(count);
        declarations.canonical.reserve_exact(count);
        for file in self.files.own().values() {
            let mut addresses = Vec::with_capacity(file.syntax().symbols().len());
            let segment = file.syntax().language().identity_segment();
            for (index, symbol) in file.syntax().symbols().iter().enumerate() {
                let provider = symbol.provider_address(&segment, file.path().as_str());
                let identity =
                    self.declaration_identity(&provider, &declarations.objects, &records)?;
                let key = self.semantics.declaration_key(&provider)?;
                declarations
                    .provider
                    .push((key, (file.path().clone(), index)));
                addresses.push(identity.clone());
                if let Some(identity) = identity {
                    declarations
                        .canonical
                        .push((identity, (file.path().clone(), index)));
                }
            }
            if !addresses.is_empty() {
                declarations
                    .addresses
                    .insert(file.path().clone(), addresses.into_boxed_slice());
            }
        }
        declarations.canonical.shrink_to_fit();
        self.order_declarations(&mut declarations.canonical);
        self.order_declarations(&mut declarations.provider);
        declarations.records = Some(records);
        self.lay_declarations_over_base(&mut declarations)?;
        Ok(declarations)
    }

    fn exempts_missing_identity(&self, unit: &rift_core::SourceUnitId) -> bool {
        self.semantics.outside_modules(unit)
            && self
                .files
                .get(unit.key().as_str())
                .is_some_and(|file| !file.syntax().has_errors())
    }

    /// Finds lexical source lines containing query.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the page size is zero.
    pub fn source_matches(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<(&IndexedFile, usize, String)>, RiftError> {
        WorkspaceIndexLimits::validate_result_limit(limit)?;
        Ok(source_line_matches(self.files(), query, limit))
    }

    /// Finds lexical content lines containing `query` across included `[search.text]` files -
    /// the same content-line search [`Self::source_matches`] runs over syntax-indexed files.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the page size is zero.
    pub fn text_matches(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<(&TextSourceFile, usize, String)>, RiftError> {
        WorkspaceIndexLimits::validate_result_limit(limit)?;
        Ok(text_line_matches(self.text_files(), query, limit))
    }

    /// Returns file by canonical project path.
    #[must_use]
    pub fn file(&self, path: &ProjectPath) -> Option<&IndexedFile> {
        self.files.get(path).map(AsRef::as_ref)
    }

    /// Every indexed file by canonical project path, each shared with the index.
    pub fn shared_files(&self) -> impl ExactSizeIterator<Item = (&ProjectPath, &Arc<IndexedFile>)> {
        self.files.iter()
    }

    /// Returns one baseline text file by canonical project path.
    #[must_use]
    pub fn text_file(&self, path: &ProjectPath) -> Option<&TextSourceFile> {
        self.text_files.get(path).map(AsRef::as_ref)
    }

    /// Every held file whose text search reads, parsed or text alone, in project-path
    /// order: under `[search.text] large_files = "skip"`, a file past `max_chunk` is left
    /// out.
    pub fn searched_text_files(&self) -> impl Iterator<Item = &TextSourceFile> {
        self.text_files()
            .filter(|file| !self.text_inclusion.skips(file.content().len()))
    }

    /// The held files text search leaves out under `[search.text] large_files = "skip"`,
    /// in project-path order.
    pub fn skipped_text_files(&self) -> impl Iterator<Item = &TextSourceFile> {
        self.text_files()
            .filter(|file| self.text_inclusion.skips(file.content().len()))
    }

    /// Every file `[search.text] large_files = "skip"` keeps out of text search: the held
    /// files past `max_chunk`, then the files past the per-file byte bound the build left
    /// out, which under `skip` is `[providers.syntax] max_file`. Under `split` there are
    /// none.
    pub fn skipped_paths(&self) -> impl Iterator<Item = &ProjectPath> {
        let skip = self.text_inclusion.large_files() == LargeFileStrategy::Skip;
        let past_file_bound = self
            .warnings
            .iter()
            .filter(move |warning| {
                skip && matches!(warning, WorkspaceIndexWarning::FileTooLarge { .. })
            })
            .map(WorkspaceIndexWarning::path);
        self.skipped_text_files()
            .map(TextSourceFile::path)
            .chain(past_file_bound)
    }

    /// The searched files a `pattern` search verifies whole whatever the trigram index
    /// selects, in project-path order: a notebook, whose rows hold its cells rather than
    /// its bytes, and a file holding a line longer than `[search.text] max_chunk`, which
    /// chunking cut mid-line so that no one row holds the whole line.
    ///
    /// The long lines are found once per index: only a file past the chunk bound can hold
    /// one, and each such file is read once, by the first search that asks.
    pub fn whole_file_candidates(&self) -> impl Iterator<Item = &TextSourceFile> {
        let split = self.split_line_files.get_or_init(|| {
            let chunk_bytes_max = self.text_chunk_bytes_max_usize();
            self.searched_text_files()
                .filter(|file| holds_line_past(file.content(), chunk_bytes_max))
                .map(|file| file.path().clone())
                .collect()
        });
        self.searched_text_files()
            .filter(move |file| is_notebook_path(file.path()) || split.contains(file.path()))
    }

    /// Chunk bound applied to baseline text when lexical units are derived.
    fn text_chunk_bytes_max(&self) -> u64 {
        self.text_inclusion.chunk_bytes_max()
    }

    fn text_chunk_bytes_max_usize(&self) -> usize {
        checked_chunk_bytes_max(self.text_chunk_bytes_max())
    }

    /// Parses one held source file again and returns its document with the complete syntax element
    /// table, which the index itself does not keep.
    ///
    /// The selected provider, framework context, and syntax bounds belong to this index.
    /// `None` means the index holds no parsed file at `path`.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the provider refuses captured source or path
    /// policy no longer identifies the held file.
    pub fn syntax(&self, path: &ProjectPath) -> Result<Option<SyntaxDocument>, RiftError> {
        let Some(file) = self.file(path) else {
            return Ok(None);
        };
        let absolute = self.root.join(path.as_str());
        let Some(ClassifiedPath::Source(provider)) = self.language.classifies(&absolute)? else {
            return errors::index::workspace_syntax().path(&absolute).fail();
        };
        let source = SyntaxSource {
            path,
            text: file.source(),
            identity: Some(file.file_key()),
        };
        let syntax = analyze_source(source, &absolute, provider, self.limits.syntax())?;
        let (syntax, _, _) = self
            .frameworks
            .apply(source, self.limits.syntax(), syntax)
            .map_err(|error| {
                errors::index::workspace_syntax()
                    .path(&absolute)
                    .cause(error)
                    .error()
            })?;
        Ok(Some(syntax))
    }

    /// Resolves the syntax element at one location: the innermost syntax element spanning `range` exactly, or
    /// under [`SyntaxMatch::Enclosing`] the innermost one containing it, addressed by its place
    /// inside its symbol or unit.
    ///
    /// A held file without a syntax provider answers its file syntax element, which spans the whole
    /// file, alone. `None` when the index holds no file at `path` or no syntax element matches.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the held file no longer parses under this index's provider
    /// and bounds, or the canonical declaration directory cannot be built.
    pub fn syntax_element_at(
        &self,
        path: &ProjectPath,
        range: ByteRange,
        matching: SyntaxMatch,
    ) -> Result<Option<LocatedSyntax>, RiftError> {
        if let Some(document) = self.syntax(path)? {
            let source = self.file(path).map_or("", IndexedFile::source);
            let declarations = (0..document.symbols().len())
                .map(|position| self.symbol_fqdn_at(path, position))
                .collect::<Result<Vec<_>, _>>()?;
            return Ok(LocatedSyntax::in_document(
                &document,
                source,
                &declarations,
                range,
                matching,
            ));
        }
        Ok(self
            .text_file(path)
            .and_then(|file| LocatedSyntax::file(file.content(), range, matching)))
    }

    /// Walks the workspace on demand for `.rs` files matching `force_include`'s globs that are
    /// not already indexed, ignoring `[source]` policy and `.gitignore` - only the hard floor
    /// (`.git`, `.rift`, `target`, symlinks) stays unreachable. Each match is parsed with the
    /// same syntax provider and per-file byte bound as the index, and the walk stops as soon
    /// as it would exceed `files_max`.
    ///
    /// Work is bounded by the same directory-depth limit as the index and by `files_max`
    /// matches; a `files_max`-plus-one-th match refuses rather than truncating silently.
    ///
    /// This walk covers provider source only. Baseline text uses its own bounded force-include
    /// walk so provider parsing remains separate from file content.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for an invalid glob, an unreadable path, invalid UTF-8
    /// source, a syntax failure, or a file exceeding this index's per-file or aggregate byte
    /// bound, or `files_max` matches.
    pub fn force_include_files(
        &self,
        force_include: &[String],
        files_max: usize,
    ) -> Result<Vec<IndexedFile>, RiftError> {
        if force_include.is_empty() {
            return Ok(Vec::new());
        }
        let matcher = PathMatcher::build(&self.root, force_include, &[])?;
        let mut extra_bytes = 0_usize;
        let mut files = Vec::new();
        let walker = source_walk(&self.root, self.limits.directory_depth_max, None);
        for entry in walker {
            let Some(entry) = walked_entry(&self.root, entry)? else {
                continue;
            };
            let file_type = entry.file_type();
            if file_type.is_some_and(|file_type| file_type.is_dir()) {
                if entry.depth() > self.limits.directory_depth_max {
                    return errors::index::workspace_too_deep()
                        .path(entry.path())
                        .field("source.directory_depth")
                        .observed(entry.depth() as u64)
                        .maximum(self.limits.directory_depth_max as u64)
                        .fail();
                }
                continue;
            }
            if !file_type.is_some_and(|file_type| file_type.is_file()) {
                continue;
            }
            let path = served_path(&self.root, entry.path());
            let path = path.as_ref();
            if !matcher.includes(path) {
                continue;
            }
            let Some(ClassifiedPath::Source(provider)) = self.language.classifies(path)? else {
                continue;
            };
            if !is_served(&self.root, path) {
                continue;
            }
            let project_path = project_path_below(&self.root, path)?;
            if self.file(&project_path).is_some() {
                continue;
            }
            if files.len() >= files_max {
                return errors::index::workspace_too_many_files()
                    .path(path)
                    .field(SOURCE_FILES_FIELD)
                    .observed(files.len().saturating_add(1) as u64)
                    .maximum(files_max as u64)
                    .fail();
            }
            files.push(read_file(
                &self.root,
                path,
                provider,
                self.limits,
                &mut extra_bytes,
            )?);
        }
        Ok(files)
    }

    /// Walks request-selected visible files into baseline content catalog. Past `files_max`
    /// the walk reads nothing more and counts the selector's remaining matches, so the
    /// refusal carries the whole match count and names the first path past the bound; that
    /// counting walk is bounded by the tree and `directory_depth_max`, the same bounds the
    /// reading walk runs under.
    fn force_include_text_files(
        &self,
        force_include: &[String],
        files_max: usize,
    ) -> Result<IndexContents, RiftError> {
        if force_include.is_empty() {
            return Ok(IndexContents::default());
        }
        let matcher = PathMatcher::build(&self.root, force_include, &[])?;
        let mut extra_bytes = 0_usize;
        let mut contents = IndexContents::default();
        let mut match_count = 0_usize;
        let mut first_excess: Option<PathBuf> = None;
        let walker = source_walk(&self.root, self.limits.directory_depth_max, None);
        for entry in walker {
            let Some(entry) = walked_entry(&self.root, entry)? else {
                continue;
            };
            let file_type = entry.file_type();
            if file_type.is_some_and(|file_type| file_type.is_dir()) {
                if entry.depth() > self.limits.directory_depth_max {
                    return errors::index::workspace_too_deep()
                        .path(entry.path())
                        .field("source.directory_depth")
                        .observed(entry.depth() as u64)
                        .maximum(self.limits.directory_depth_max as u64)
                        .fail();
                }
                continue;
            }
            if !file_type.is_some_and(|file_type| file_type.is_file()) {
                continue;
            }
            let path = served_path(&self.root, entry.path());
            let path = path.as_ref();
            if !matcher.includes(path) || !is_served(&self.root, path) {
                continue;
            }
            let project_path = project_path_below(&self.root, path)?;
            if self.text_file(&project_path).is_some() {
                continue;
            }
            match_count += 1;
            if match_count > files_max {
                first_excess.get_or_insert_with(|| path.to_path_buf());
                continue;
            }
            match read_catalog_file(&self.root, path, self.limits, &mut extra_bytes)? {
                IndexRead::Included(file) => contents.hold_text_file(file),
                IndexRead::Skipped(warning) => contents.leave_out(warning),
            }
        }
        match first_excess {
            Some(path) => errors::index::workspace_too_many_files()
                .path(&path)
                .field(FORCE_INCLUDE_FIELD)
                .observed(match_count)
                .maximum(files_max)
                .fail(),
            None => Ok(contents),
        }
    }

    /// Builds one request index over files selected by force include.
    ///
    /// Each selected path is read once into baseline content catalog. Paths with a syntax
    /// provider also receive syntax facts from those same bytes.
    ///
    /// # Errors
    ///
    /// Returns `RiftError` when selection, parsing, or bounds fail.
    pub fn force_include_index(
        &self,
        force_include: &[String],
        files_max: usize,
    ) -> Result<Self, RiftError> {
        let mut contents = self.force_include_text_files(force_include, files_max)?;
        for (path, file) in std::mem::take(&mut contents.text_files) {
            let context_path = self.root.join(file.path().as_str());
            if let Some(ClassifiedPath::Source(provider)) =
                self.language.classifies(&context_path)?
            {
                let parsed =
                    match syntax_read(&file, &context_path, provider, self.limits.syntax())? {
                        IndexRead::Included(indexed) => IndexRead::Included(Arc::new(indexed)),
                        IndexRead::Skipped(warning) => IndexRead::Skipped(warning),
                    };
                contents.hold_parsed_source((*file).clone(), parsed);
            } else {
                contents.text_files.insert(path, file);
            }
        }
        Self::from_parts_with_owner(
            (self.root.clone(), self.owner.clone()),
            contents,
            self.composition.clone(),
            self.limits,
            Arc::clone(&self.language),
            self.text_inclusion.clone(),
            (
                WorkspaceContentCache::default(),
                IndexLineage::detached(),
                ReadProof::default(),
            ),
            None,
        )
    }
}

/// Declaration matches for `query` across `files`, ranked original name or qualified-name
/// spelling first. Case-insensitive fallback ranks qualified-exact, name-exact, name-prefix,
/// then qualified-name substring. An on-demand file set (search's `force_include`) scores
/// identically to the index.
pub fn symbol_matches<'a>(
    files: impl IntoIterator<Item = &'a IndexedFile>,
    query: &str,
) -> Vec<SymbolMatch<'a>> {
    matching_symbols(files, query, false)
}

fn matching_symbols<'a>(
    files: impl IntoIterator<Item = &'a IndexedFile>,
    query: &str,
    left_out: bool,
) -> Vec<SymbolMatch<'a>> {
    let identifier = IdentifierMatcher::new(query);
    let mut matches = files
        .into_iter()
        .flat_map(|file| {
            let symbols = if left_out {
                file.syntax().left_out_symbols()
            } else {
                file.syntax().symbols()
            };
            symbols.iter().map(move |symbol| (file, symbol))
        })
        .filter_map(|(file, symbol)| {
            Some(SymbolMatch {
                file,
                symbol,
                rank: symbol_rank(symbol, &identifier)?,
            })
        })
        .collect::<Vec<_>>();
    matches.sort_by_key(|matched| (matched.rank, matched.symbol.qualified_name.as_str()));
    matches
}

/// Lexical source-line matches for `query` across `files`. Shared the same way as
/// [`symbol_matches`].
pub fn source_line_matches<'a>(
    files: impl IntoIterator<Item = &'a IndexedFile>,
    query: &str,
    limit: usize,
) -> Vec<(&'a IndexedFile, usize, String)> {
    line_matches(files, IndexedFile::source, query, limit)
}

/// Lexical content-line matches for `query` across included `[search.text]` files. Shared the
/// same kernel as [`source_line_matches`]: the two file classes carry their whole text under
/// different accessors, and the line scan itself does not care which.
pub fn text_line_matches<'a>(
    files: impl IntoIterator<Item = &'a TextSourceFile>,
    query: &str,
    limit: usize,
) -> Vec<(&'a TextSourceFile, usize, String)> {
    line_matches(files, TextSourceFile::content, query, limit)
}

/// Case-insensitive line scan behind [`source_line_matches`] and [`text_line_matches`]:
/// `content` reads whichever field a file class holds its whole text in, and the scan itself
/// is one representation shared by both classes and by an on-demand file set
/// (`force_include`).
fn line_matches<'a, File>(
    files: impl IntoIterator<Item = &'a File>,
    content: impl Fn(&'a File) -> &'a str,
    query: &str,
    limit: usize,
) -> Vec<(&'a File, usize, String)> {
    let query = query.to_lowercase();
    let mut matches = Vec::new();
    for file in files {
        for (line_index, line) in content(file).lines().enumerate() {
            if line.to_lowercase().contains(&query) {
                matches.push((file, line_index + 1, line.into()));
                if matches.len() == limit {
                    return matches;
                }
            }
        }
    }
    matches
}

fn positive_bound(bound: usize) -> Result<(), RiftError> {
    if bound == 0 {
        return errors::index::workspace_zero_limit().fail();
    }
    Ok(())
}

/// Counts a checkout write that found its generation already published: its artifact and
/// row steps hold no file to write.
fn written_already(files: &crate::FileProgress) {
    files.skip(crate::WriteStep::Artifacts);
    files.skip(crate::WriteStep::Rows);
}

/// Runs one write transaction of a checkout generation that holds `paths` changed paths.
fn committed<Output>(
    paths: usize,
    write: impl FnOnce() -> Result<Output, RiftError>,
) -> Result<Output, RiftError> {
    rift_tracing::traced!(
        component = "index",
        operation = "index.repository_commit",
        paths = paths,
        { write() }
    )
}

/// The source bytes a change writes.
fn source_bytes(change: &crate::repository_generation::GenerationChange<'_>) -> usize {
    change.file.as_ref().map_or(0, |file| file.source.len())
}

/// The derived rows of one group of changed files.
struct DerivedRows {
    /// The encoded rows of the files that are not large.
    projections: BTreeMap<ProjectPath, Vec<u8>>,
    /// The records of the large files.
    records: BTreeMap<ProjectPath, Vec<crate::lexical::LexicalDocumentRecord>>,
    artifacts: BTreeMap<ProjectPath, rift_analysis::StaticReplayArtifact>,
}

impl DerivedRows {
    /// `changes` with the rows derived for each written file.
    fn attached_to<'a>(
        &'a self,
        changes: Vec<crate::repository_generation::GenerationChange<'a>>,
    ) -> Vec<crate::repository_generation::GenerationChange<'a>> {
        use crate::repository_generation::{
            DerivedRecords, GenerationChange, GenerationFile, LexicalRows,
        };

        let rows = |path: &ProjectPath| match self.records.get(path) {
            Some(records) => LexicalRows::Derived(DerivedRecords(records)),
            None => LexicalRows::Encoded(self.projections.get(path).map_or(b"[]", Vec::as_slice)),
        };
        changes
            .into_iter()
            .map(|change| GenerationChange {
                path: change.path,
                file: change.file.map(|file| GenerationFile {
                    lexical: Some(rows(change.path)),
                    semantic: self
                        .artifacts
                        .get(change.path)
                        .map(|artifact| (artifact.context.as_ref(), artifact.bytes.as_ref())),
                    ..file
                }),
            })
            .collect()
    }
}

fn canonical_root(root: &Path) -> Result<PathBuf, RiftError> {
    let canonical = fs::canonicalize(root).map_err(|error| {
        errors::index::workspace_invalid_root()
            .path(root)
            .source(error)
            .error()
    })?;
    if !canonical.is_dir() {
        return errors::index::workspace_invalid_root()
            .path(&canonical)
            .fail();
    }
    Ok(canonical)
}

fn composition() -> Result<ProviderComposition, RiftError> {
    let source = component::<(), WorkspaceFiles>("workspace-source")?;
    let syntax = component::<WorkspaceFiles, RustFacts>("rust-tree-sitter")?;
    let index = component::<RustFacts, ReadIndex>("memory-index")?;
    let mut builder = CompositionBuilder::new(
        CompositionId::new("rust-read")
            .map_err(|source| errors::index::workspace_composition().cause(source).error())?,
    );
    let files = builder.source("project", &source);
    let facts = builder.then(files, "syntax", &syntax);
    let reads = builder.then(facts, "index", &index);
    builder
        .output(reads)
        .build()
        .map_err(|source| errors::index::workspace_composition().cause(source).error())
}

pub(crate) fn component<Input: 'static, Output: 'static>(
    id: &str,
) -> Result<Component<Input, Output>, RiftError> {
    Ok(Component::new(ProviderId::new(id).map_err(|source| {
        errors::index::workspace_composition().cause(source).error()
    })?))
}

/// The contents one build assembles its index from, with the semantics graph built
/// over them.
struct BuiltContents {
    files: BTreeMap<ProjectPath, Arc<IndexedFile>>,
    text_files: BTreeMap<ProjectPath, Arc<TextSourceFile>>,
    framework_sources: BTreeMap<ProjectPath, Arc<TextSourceFile>>,
    build_path_requests: BTreeSet<rift_protocol::read::ProjectPath>,
    build_paths:
        BTreeMap<rift_protocol::read::ProjectPath, Option<rift_analysis::ArchiveMemberKind>>,
    raw_syntax: BTreeMap<ProjectPath, FrameworkFileFacts>,
    left_out: BTreeMap<ProjectPath, LeftOutFileState>,
    warnings: Vec<WorkspaceIndexWarning>,
    semantics: WorkspaceSemantics,
}

enum ProjectSemanticsAdmission {
    Built(Box<BuiltSemantics>),
    Omitted {
        refused_contributions: Vec<(ProjectPath, RiftError)>,
    },
}

/// The kind of each of `paths` under `root`: `None` for one that is absent. A path that cannot
/// be observed is left out.
fn observed_build_paths(
    root: &Path,
    paths: &BTreeSet<rift_protocol::read::ProjectPath>,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<
    BTreeMap<rift_protocol::read::ProjectPath, Option<rift_analysis::ArchiveMemberKind>>,
    RiftError,
> {
    let mut observed = BTreeMap::new();
    for path in paths {
        check_cancelled(cancelled)?;
        let kind = match fs::symlink_metadata(root.join(path.0.as_str())) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                Some(rift_analysis::ArchiveMemberKind::Link)
            }
            Ok(metadata) if metadata.is_dir() => Some(rift_analysis::ArchiveMemberKind::Directory),
            Ok(metadata) if metadata.is_file() => Some(rift_analysis::ArchiveMemberKind::File),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Ok(_) | Err(_) => continue,
        };
        observed.insert(path.clone(), kind);
    }
    Ok(observed)
}

/// Builds the prepared semantics. A build without a held replay reads the facts of each file
/// from `content_cache` where it keeps them.
fn build_captured(
    prepared: rift_analysis::PreparedProjectSemantics<'_>,
    contents: &IndexContents,
    previous: Option<&WorkspaceSemantics>,
    content_cache: &WorkspaceContentCache,
) -> Result<BuiltSemantics, RiftError> {
    let graph = previous.map(WorkspaceSemantics::graph);
    if contents.partial {
        return prepared.build_deferring_static(graph);
    }
    // The files that differ from a base. The resolution of the tree they are laid over
    // answers for their uses.
    if contents.shared.base.is_some() {
        return prepared.build_declarations(graph);
    }
    if previous.is_some_and(WorkspaceSemantics::holds_static_replay) {
        return prepared.build(graph);
    }
    prepared.build_with_replay(graph, &|path, context| {
        content_cache.semantic_candidate(path, contents.files.get(path)?.file_key(), context)
    })
}

fn captured_project_semantics(
    owner: &SymbolNamespace,
    contents: &IndexContents,
    limits: WorkspaceIndexLimits,
    previous: Option<&WorkspaceSemantics>,
    (content_cache, cancelled): (&WorkspaceContentCache, &(dyn Fn() -> bool + Sync)),
    resolution: Resolution<'_>,
) -> Result<ProjectSemanticsAdmission, RiftError> {
    let revision = next_semantic_revision()?;
    let documents = contents.files.values().map(Arc::as_ref).collect::<Vec<_>>();
    // The files the documents are placed against: the tree's sources, whichever build holds
    // them.
    let placing = contents
        .files
        .iter()
        .chain(&contents.shared.files)
        .collect::<BTreeMap<_, _>>();
    // A tree can differ from its base by the files it lost alone. Then no document is built,
    // and the files it shares are still placed: one of them can publish a lost name.
    let shared = contents
        .shared
        .differs
        .then(|| placing.values().next().map(|file| &***file))
        .flatten();
    let Some(first) = documents.first().copied().or(shared) else {
        return rift_tracing::traced!(
            component = "index",
            operation = "WorkspaceSemantics::build_project_facts",
            phase = "WorkspaceSemantics::build_project_facts",
            files = 0,
            {
                WorkspaceSemantics::build_project_facts(
                    std::iter::empty(),
                    revision,
                    previous.map(WorkspaceSemantics::graph),
                )
            }
        )
        .map(|built| ProjectSemanticsAdmission::Built(Box::new(built)));
    };
    let files = placing
        .values()
        .map(|file| {
            rift_analysis::PackageSource::new(file.path(), file.source())
                .with_identity(file.file_key())
        })
        .collect::<Vec<_>>();
    let metadata = contents
        .text_files
        .iter()
        .chain(&contents.framework_sources)
        .chain(&contents.shared.texts)
        .filter(|(path, _)| !placing.contains_key(*path))
        .collect::<BTreeMap<_, _>>();
    let metadata = metadata
        .values()
        .map(|file| {
            rift_analysis::PackageSource::new(file.path(), file.content())
                .with_identity(file.file_key())
        })
        .collect::<Vec<_>>();
    let placing = placing.values().map(|file| &***file).collect::<Vec<_>>();
    let tree = contents
        .shared
        .base
        .as_ref()
        .map(|base| rift_analysis::ModuleTree {
            documents: &placing,
            base: &base.semantics,
        });
    let input = rift_analysis::ModulePlacementInput::workspace(
        owner,
        first.syntax().language(),
        &files,
        &metadata,
        &[],
        (
            limits.files_max(),
            u64::try_from(limits.workspace_bytes_max()).unwrap_or(u64::MAX),
            limits.syntax(),
        ),
    )?
    .with_build_paths(&contents.build_paths)?
    .with_resolution_paths(resolution.paths)
    .with_overlaid(resolution.overlaid)
    .with_module_preparation_of(resolution.preparation)
    .with_tree(tree);
    let mut prepared = rift_tracing::traced!(
        component = "index",
        operation = "index.prepare_semantics",
        {
            WorkspaceSemantics::prepare_captured_project_facts_after(
                input, &documents, revision, previous,
            )
        }
    )?;
    check_cancelled(cancelled)?;
    if !prepared.admitted_all() {
        return Ok(ProjectSemanticsAdmission::Omitted {
            refused_contributions: prepared.take_refused_contributions(),
        });
    }
    rift_tracing::traced!(
        component = "index",
        operation = "WorkspaceSemantics::build_project_facts",
        phase = "WorkspaceSemantics::build_project_facts",
        files = documents.len(),
        { build_captured(prepared, contents, previous, content_cache) }
    )
    .map(|built| ProjectSemanticsAdmission::Built(Box::new(built)))
}

fn validate_captured_source_identities(contents: &IndexContents) -> Result<(), RiftError> {
    for (path, file) in contents
        .text_files
        .iter()
        .chain(&contents.framework_sources)
    {
        if path != file.path()
            || contents.files.get(path).is_some_and(|source| {
                source.executable() != file.executable() || source.file_key() != file.file_key()
            })
            || contents.text_files.get(path).is_some_and(|source| {
                source.executable() != file.executable() || source.file_key() != file.file_key()
            })
        {
            return errors::analysis::package_input_identity_invalid().fail();
        }
    }
    Ok(())
}

/// Validates the fixed local owner before a workspace capture or repository read.
///
/// # Errors
/// Returns [`RiftError`] for a released owner or invalid named registration.
pub fn validate_project_owner(owner: &SymbolNamespace) -> Result<(), RiftError> {
    let scope = match owner {
        SymbolNamespace::Local => "local".to_owned(),
        SymbolNamespace::NamedLocal { name } => {
            owner
                .validate()
                .map_err(|_| errors::analysis::package_input_identity_invalid().error())?;
            format!("local@{name}")
        }
        SymbolNamespace::ProfileLocal { .. } | SymbolNamespace::NamedProfileLocal { .. } => owner
            .local_scope()
            .map_err(|_| errors::analysis::package_input_identity_invalid().error())?,
        _ => return errors::analysis::package_input_identity_invalid().fail(),
    };
    if rift_protocol::identity::parse_local_scope(&scope)
        .map_err(|_| errors::analysis::package_input_identity_invalid().error())?
        != *owner
    {
        return errors::analysis::package_input_identity_invalid().fail();
    }
    Ok(())
}

/// Advances the process-wide serial for a semantic admission.
fn next_semantic_revision() -> Result<u64, RiftError> {
    NEXT_SEMANTIC_REVISION
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |serial| {
            serial.checked_add(1)
        })
        .map_err(|_| errors::index::workspace_revision_exhausted().error())
}

/// Builds the semantics graph over captured sources and metadata.
///
/// Refused contributions and declarations past the bound retain their file identities
/// while the build omits their documents. Each retry uses the same captured bytes.
#[cfg(test)]
fn built_contents(
    root: &Path,
    contents: IndexContents,
    limits: WorkspaceIndexLimits,
    previous: Option<&WorkspaceSemantics>,
) -> Result<BuiltContents, RiftError> {
    built_contents_with_owner(
        (root, &SymbolNamespace::Local),
        contents,
        limits,
        previous,
        (&WorkspaceContentCache::default(), &|| false),
    )
}

fn built_contents_with_owner(
    (root, owner): (&Path, &SymbolNamespace),
    contents: IndexContents,
    limits: WorkspaceIndexLimits,
    previous: Option<&WorkspaceSemantics>,
    capture: (&WorkspaceContentCache, &(dyn Fn() -> bool + Sync)),
) -> Result<BuiltContents, RiftError> {
    built_contents_resolving(
        (root, owner),
        contents,
        limits,
        previous,
        capture,
        Resolution::default(),
    )
}

/// What narrows one build of an overlay's tree.
#[derive(Clone, Copy, Default)]
struct Resolution<'build> {
    /// The files whose static uses are resolved; every other file reads its rows from the
    /// base. `None` resolves every file.
    paths: Option<&'build BTreeSet<ProjectPath>>,
    /// The publication whose prepared modules the build takes before the base's, when
    /// every input they read is as it was.
    preparation: Option<&'build WorkspaceSemantics>,
    /// The base the resolution lies over, and the overlay's last resolution.
    overlaid: Option<rift_analysis::OverlaidResolution<'build>>,
}

fn built_contents_resolving(
    (root, owner): (&Path, &SymbolNamespace),
    mut contents: IndexContents,
    limits: WorkspaceIndexLimits,
    previous: Option<&WorkspaceSemantics>,
    capture: (&WorkspaceContentCache, &(dyn Fn() -> bool + Sync)),
    resolution: Resolution<'_>,
) -> Result<BuiltContents, RiftError> {
    validate_project_owner(owner)?;
    validate_captured_source_identities(&contents)?;
    let passes_max = contents.files.len().saturating_add(1);
    let mut passes = 0_usize;
    rift_tracing::traced!(
        component = "index",
        operation = "index.semantics",
        files = contents.files.len(),
        {
            loop {
                check_cancelled(capture.1)?;
                let built = captured_project_semantics(
                    owner, &contents, limits, previous, capture, resolution,
                );
                match built {
                    Ok(ProjectSemanticsAdmission::Omitted {
                        refused_contributions,
                    }) => {
                        passes = passes.saturating_add(1);
                        leave_out_refused_contributions(
                            &mut contents,
                            refused_contributions,
                            passes < passes_max,
                        )?;
                    }
                    Ok(ProjectSemanticsAdmission::Built(built)) => {
                        let BuiltSemantics { semantics, .. } = *built;
                        let IndexContents {
                            files,
                            text_files,
                            framework_sources,
                            build_path_requests,
                            build_paths,
                            raw_syntax,
                            left_out,
                            warnings,
                            partial: _,
                            shared: _,
                        } = contents;
                        return Ok(BuiltContents {
                            files,
                            text_files,
                            framework_sources,
                            build_path_requests,
                            build_paths,
                            raw_syntax,
                            left_out,
                            warnings,
                            semantics,
                        });
                    }
                    Err(error) => {
                        return error
                            .with(ctx::operation("index.build"))
                            .with(ctx::workspace(root))
                            .fail();
                    }
                }
            }
        }
    )
}

/// Collects the declarations the semantics graph accepted, as one stage of an index build.
fn accepted_declarations<'source>(
    files: &'source BTreeMap<ProjectPath, Arc<IndexedFile>>,
    semantics: &WorkspaceSemantics,
    owner: &SymbolNamespace,
    attachments: AttachmentSelection,
    previous: Option<&DeclarationFiles>,
) -> (AcceptedDeclarations<'source>, Vec<SymbolAddress>) {
    rift_tracing::traced!(
        component = "documentation",
        operation = "documentation.declarations",
        files = files.len(),
        { crate::documentation::declarations(files, semantics, owner, attachments, previous) }
    )
}

/// Leaves every document whose Contribution the syntax publication refused out in one pass.
fn leave_out_refused_contributions(
    contents: &mut IndexContents,
    refused: Vec<(ProjectPath, RiftError)>,
    within_passes: bool,
) -> Result<(), RiftError> {
    for (path, error) in refused {
        let warning = WorkspaceIndexWarning::Contribution {
            path: path.clone(),
            error: Arc::new(error.with(ctx::operation("index.build"))),
        };
        if !within_passes || !contents.leave_out_held(&path, warning) {
            return errors::index::workspace_provider()
                .path(Path::new(path.as_str()))
                .fail();
        }
    }
    Ok(())
}

/// Source, text, and lockfile paths [`discover_matching`] found below one root, each list sorted
/// by path.
#[derive(Debug, Default)]
struct DiscoveredPaths {
    inputs: Option<Arc<SelectionInputs>>,
    /// The `[source]` globs and the ignore files that selected the paths.
    policy: Option<Arc<SelectionRules>>,
    /// Each source path with the provider that claimed it, so the caller
    /// never asks the language table the same question twice.
    source: Vec<(PathBuf, &'static dyn SyntaxProvider)>,
    text: Vec<PathBuf>,
    /// The lockfiles `[search.text].excluded_lockfiles` leaves out of search: read for
    /// their file keys alone, so the workspace still moves when one is edited.
    lockfiles: Vec<PathBuf>,
    /// The folders this process has no permission to list. The files below them are in no
    /// list here.
    denied: BTreeSet<PathBuf>,
}

impl DiscoveredPaths {
    /// Records one classified path against the shared `files_max` budget.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the budget is already spent, naming the
    /// `[source]` key that owns it and the path that crossed it.
    fn admit(
        &mut self,
        files_max: usize,
        path: &Path,
        class: ClassifiedPath,
    ) -> Result<(), RiftError> {
        self.within_files_max(files_max, path)?;
        match class {
            ClassifiedPath::Source(provider) => self.source.push((path.to_path_buf(), provider)),
            ClassifiedPath::Text => self.text.push(path.to_path_buf()),
        }
        Ok(())
    }

    /// Records one lockfile search leaves out, against the same `files_max` budget.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the budget is already spent.
    fn admit_lockfile(&mut self, files_max: usize, path: &Path) -> Result<(), RiftError> {
        self.within_files_max(files_max, path)?;
        self.lockfiles.push(path.to_path_buf());
        Ok(())
    }

    /// Refuses one more path once `files_max` paths are recorded, naming the `[source]` key
    /// that owns the bound and the path that crossed it.
    fn within_files_max(&self, files_max: usize, path: &Path) -> Result<(), RiftError> {
        let total = self.source.len() + self.text.len() + self.lockfiles.len();
        if total >= files_max {
            return errors::index::workspace_too_many_files()
                .path(path)
                .field(SOURCE_FILES_FIELD)
                .observed(total.saturating_add(1))
                .maximum(files_max)
                .fail();
        }
        Ok(())
    }

    /// Records one classified path, a lockfile search leaves out among them.
    fn admit_classified(
        &mut self,
        files_max: usize,
        path: &Path,
        class: ClassifiedPath,
        language: &WorkspaceLanguagePolicy,
    ) -> Result<(), RiftError> {
        if language.excludes_lockfile(path) {
            self.admit_lockfile(files_max, path)
        } else {
            self.admit(files_max, path, class)
        }
    }
}

/// Source and baseline text paths visible below `root`: the hard floor (`.git`, `.rift`,
/// `target`, symlinks) is always applied, `visibility.respect_gitignore()` then layers the
/// workspace's own `.gitignore` chain, and the `[source]` globs decide in their own order -
/// `exclude` drops, `force_include` keeps what `.gitignore` hid, `include` narrows the rest.
/// A provider extension adds syntax facts; every other accepted file joins baseline text.
/// Both classes use the same `.gitignore` and `[source]` policy.
///
/// Selected paths sort at the join; refusals replay file-name order for a deterministic
/// error. Both returned lists are sorted by path. Source and text paths share one
/// `files_max` budget, counted as they are discovered, and [`discover_forced`] spends the same
/// budget on what the `.gitignore`-respecting walk could not reach.
fn discover_counted(
    root: &Path,
    limits: WorkspaceIndexLimits,
    visibility: &SourceVisibility,
    language: &Arc<WorkspaceLanguagePolicy>,
    rules: &WorkspacePathRules,
    found: &PreparationProgress,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<DiscoveredPaths, RiftError> {
    let rules = rules.load(
        root,
        limits,
        visibility,
        language.selections(),
        Some(language),
        cancelled,
    )?;
    discover_matching(root, limits, &rules, found, cancelled)
}

fn source_matcher(
    root: &Path,
    visibility: &SourceVisibility,
) -> Result<Arc<PathMatcher>, RiftError> {
    PathMatcher::build_with_force_include(
        visibility.pattern_root(root),
        visibility.include(),
        visibility.exclude(),
        visibility.force_include(),
    )
    .map(Arc::new)
}

fn ignore_chain(
    root: &Path,
    limits: WorkspaceIndexLimits,
    visibility: &SourceVisibility,
    matcher: &Arc<PathMatcher>,
    previous: Option<&GitignoreChain>,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Option<Arc<GitignoreChain>>, RiftError> {
    visibility
        .respect_gitignore()
        .then(|| {
            GitignoreChain::build_cancellable(
                root,
                limits,
                Arc::clone(matcher),
                previous,
                cancelled,
            )
        })
        .transpose()
        .map(|chain| chain.map(Arc::new))
}

/// Lists the paths one scan reads, with the rules the caller prepared or, without them,
/// the rules of the current ignore files.
fn scan_paths(
    (root, limits): (&Path, WorkspaceIndexLimits),
    (visibility, language, initial): (
        &SourceVisibility,
        &Arc<WorkspaceLanguagePolicy>,
        Option<&Arc<SelectionRules>>,
    ),
    (content_cache, cancelled): (&WorkspaceContentCache, &(dyn Fn() -> bool + Sync)),
) -> Result<DiscoveredPaths, RiftError> {
    rift_tracing::traced!(component = "index", operation = "index.discover", {
        let refreshed;
        let rules = if let Some(rules) = initial {
            rules
        } else {
            refreshed = content_cache.path_rules.load(
                root,
                limits,
                visibility,
                language.selections(),
                Some(language),
                cancelled,
            )?;
            &refreshed
        };
        discover_matching(
            root,
            limits,
            rules,
            &PreparationProgress::default(),
            cancelled,
        )
    })
}

fn discover_matching(
    root: &Path,
    limits: WorkspaceIndexLimits,
    rules: &Arc<SelectionRules>,
    found: &PreparationProgress,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<DiscoveredPaths, RiftError> {
    let matcher = &rules.matcher;
    let ignore_chain = &rules.ignore_chain;
    let language = &rules.language;
    let directory_inputs = Arc::new(DiscoveryInputs::new(
        limits.files_max.saturating_add(limits.directory_depth_max),
    ));
    let mut discovered = DiscoveredPaths::default();
    let builder = source_walk_builder(
        root,
        limits.directory_depth_max,
        ignore_chain.clone(),
        Some(Arc::clone(matcher)),
        ignore_chain
            .is_none()
            .then(|| Arc::clone(&directory_inputs)),
    );
    let select = |entry: &DirEntry| {
        if ignore_chain.is_none() && entry.file_type().is_some_and(|kind| kind.is_dir()) {
            directory_inputs.directory(&served_path(root, entry.path()));
        }
        let Some(path) = walked_file(root, entry, limits.directory_depth_max)? else {
            return Ok(None);
        };
        if !selection_includes(matcher, ignore_chain.as_deref(), &path) {
            return Ok(None);
        }
        let class = served_class(root, &path, language)?;
        if class.is_some() {
            found.found_file();
        }
        Ok(class)
    };
    let selected = selected_walk(
        root,
        &builder,
        limits.files_max,
        0,
        &mut discovered.denied,
        cancelled,
        select,
    )?;
    for (path, class) in selected {
        discovered.admit_classified(limits.files_max, &path, class, language)?;
    }
    discover_forced(root, limits, matcher, language, &mut discovered, cancelled)?;
    // A closed folder that can hold no selected file costs none.
    discovered
        .denied
        .retain(|folder| matcher.may_include_descendant(folder));
    discovered.inputs = match ignore_chain {
        Some(chain) => chain.observations.as_ref().map(Arc::clone),
        None => directory_inputs.finish(),
    };
    if let Some(chain) = ignore_chain {
        chain.verify(limits, matcher, cancelled)?;
    }
    discovered.policy = Some(Arc::clone(rules));
    discovered
        .source
        .sort_by(|left, right| left.0.cmp(&right.0));
    discovered.text.sort();
    discovered.lockfiles.sort();
    Ok(discovered)
}

/// The paths `force_include` reaches that the `.gitignore`-respecting walk could not yield.
///
/// A workspace naming no `force_include` pattern runs nothing here. Otherwise the walk skips
/// the `.gitignore` chain, descends only the subtrees the patterns can reach, and admits a
/// path whose verdict is [`PathVerdict::ForceIncluded`]. It shares `files_max` with the first
/// walk, and a path the first walk already recorded is skipped rather than recorded twice.
fn discover_forced(
    root: &Path,
    limits: WorkspaceIndexLimits,
    matcher: &Arc<PathMatcher>,
    language: &WorkspaceLanguagePolicy,
    discovered: &mut DiscoveredPaths,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<(), RiftError> {
    let reach = matcher.force_include_reach();
    if reach.is_empty() {
        return Ok(());
    }
    let recorded: HashSet<PathBuf> = discovered
        .source
        .iter()
        .map(|(path, _)| path.clone())
        .chain(discovered.text.iter().cloned())
        .chain(discovered.lockfiles.iter().cloned())
        .collect();
    let held = discovered.source.len() + discovered.text.len() + discovered.lockfiles.len();
    let selected = selected_walk(
        root,
        &forced_walk(root, limits.directory_depth_max, reach, Arc::clone(matcher)),
        limits.files_max,
        held,
        &mut discovered.denied,
        cancelled,
        |entry| {
            let Some(path) = walked_file(root, entry, limits.directory_depth_max)? else {
                return Ok(None);
            };
            let path = path.as_ref();
            if matcher.verdict(path) != PathVerdict::ForceIncluded || recorded.contains(path) {
                return Ok(None);
            }
            served_class(root, path, language)
        },
    )?;
    for (path, class) in selected {
        discovered.admit_classified(limits.files_max, &path, class, language)?;
    }
    Ok(())
}

/// The class `language` gives the selected file at `path`; `None` also for one whose name no
/// project path can spell.
fn served_class(
    root: &Path,
    path: &Path,
    language: &WorkspaceLanguagePolicy,
) -> Result<Option<ClassifiedPath>, RiftError> {
    let class = language.classifies(path)?;
    Ok(class.filter(|_| is_served(root, path)))
}

pub(crate) fn check_cancelled(cancelled: &(dyn Fn() -> bool + Sync)) -> Result<(), RiftError> {
    if cancelled() {
        errors::index::workspace_cancelled().fail()
    } else {
        Ok(())
    }
}

/// The file one walked entry names: `None` for a directory within `directory_depth_max` and
/// for an entry that is neither file nor directory, and a [`errors::index::workspace_too_deep::SLUG`]
/// refusal for a directory past that bound. Both walks report the bound the same way. The
/// file is named by its [`served_path`] below `root`.
fn walked_file<'entry>(
    root: &Path,
    entry: &'entry DirEntry,
    directory_depth_max: usize,
) -> Result<Option<Cow<'entry, Path>>, RiftError> {
    let file_type = entry.file_type();
    if file_type.is_some_and(|file_type| file_type.is_dir()) {
        if entry.depth() > directory_depth_max {
            return errors::index::workspace_too_deep()
                .path(entry.path())
                .field("source.directory_depth")
                .observed(entry.depth() as u64)
                .maximum(directory_depth_max as u64)
                .fail();
        }
        return Ok(None);
    }
    if !file_type.is_some_and(|file_type| file_type.is_file()) {
        return Ok(None);
    }
    Ok(Some(served_path(root, entry.path())))
}

type IgnoreLayers = BTreeMap<PathBuf, Vec<(PathBuf, Arc<Gitignore>)>>;

/// Compiles bounded workspace `.gitignore` chain for direct event matching.
/// The workspace's `.gitignore` files, each compiled against the directory that declares
/// it, indexed by that directory.
///
/// Git reads every ignore file relative to its own directory, and a deeper file decides
/// over a shallower one. Compiling them all against the workspace root moves every pattern
/// up: a `.ruff_cache/.gitignore` holding `*` - which `ruff` writes into any workspace it
/// runs in - would then exclude every file in the workspace, and the watcher that consults
/// this policy would see no source event at all.
#[derive(Clone, Debug)]
pub(crate) struct GitignoreChain {
    observations: Option<Arc<SelectionInputs>>,
    layers: IgnoreLayers,
    inputs: BTreeMap<PathBuf, Arc<[u8]>>,
    root: PathBuf,
    ignore_case: bool,
    directory_depth_max: usize,
}

impl GitignoreChain {
    /// Include newly added or deleted ignore files, even without reliable change times.
    fn verify(
        &self,
        limits: WorkspaceIndexLimits,
        matcher: &Arc<PathMatcher>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<(), RiftError> {
        let current = Self::build_cancellable(
            &self.root,
            limits,
            Arc::clone(matcher),
            Some(self),
            cancelled,
        )?;
        if self.inputs != current.inputs || self.ignore_case != current.ignore_case {
            return errors::index::workspace_changed_during_capture()
                .path(&self.root)
                .fail();
        }
        Ok(())
    }

    /// The repository exclusions and the ignore file of `root`, without those below it.
    fn for_root(root: &Path, limits: WorkspaceIndexLimits) -> Result<Self, RiftError> {
        let mut chain = Self {
            observations: None,
            layers: BTreeMap::new(),
            inputs: BTreeMap::new(),
            root: root.to_path_buf(),
            ignore_case: false,
            directory_depth_max: limits.directory_depth_max(),
        };
        if let Ok(repository) = rift_history::Repository::open(root) {
            chain.ignore_case = repository.ignores_case();
            let exclude = repository.exclude_path();
            if exclude.is_file() {
                chain.insert_source_layer(&exclude, repository.worktree_root(), limits)?;
            }
        }
        chain.source_layers(root, limits)?;
        Ok(chain)
    }

    /// Reads the ignore files between the root and `path` that this chain does not hold yet. None
    /// is found below a folder that this process may not look into.
    fn read_ancestors(
        &mut self,
        path: &Path,
        limits: WorkspaceIndexLimits,
    ) -> Result<(), RiftError> {
        let relative = path
            .strip_prefix(&self.root)
            .map_err(|error| capture_io_error(path, std::io::Error::other(error)))?;
        let mut directory = self.root.clone();
        for component in relative.parent().into_iter().flat_map(Path::components) {
            directory.push(component);
            match fs::symlink_metadata(&directory) {
                Ok(metadata) if metadata.is_dir() => {
                    self.source_layers(&directory, limits)?;
                }
                Ok(_) => break,
                // A name the file system refuses names no folder there either.
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound
                            | std::io::ErrorKind::PermissionDenied
                            | std::io::ErrorKind::InvalidFilename
                    ) =>
                {
                    break;
                }
                Err(error) => return Err(capture_io_error(&directory, error)),
            }
        }
        Ok(())
    }

    /// Reads the ignore files of `folder` that this chain does not hold yet.
    fn source_layers(
        &mut self,
        folder: &Path,
        limits: WorkspaceIndexLimits,
    ) -> Result<(), RiftError> {
        for path in ignore_files(folder) {
            if !self.inputs.contains_key(&path) {
                self.insert_source_layer(&path, folder, limits)?;
            }
        }
        Ok(())
    }

    fn insert_source_layer(
        &mut self,
        path: &Path,
        directory: &Path,
        limits: WorkspaceIndexLimits,
    ) -> Result<(), RiftError> {
        let (layer, bytes) = project_rules(
            &self.root,
            (path, directory),
            limits,
            self.ignore_case,
            None,
        )?
        .finish(path, directory);
        self.inputs.insert(path.to_path_buf(), bytes);
        self.layers
            .entry(directory.to_path_buf())
            .or_default()
            .push((path.to_path_buf(), layer));
        Ok(())
    }

    /// Compiles every ignore file below `root`, each against its own directory: `.gitignore`
    /// files, and the exclusions of the repositories that begin there.
    ///
    /// Work is bounded by [`WorkspaceIndexLimits::files_max`], counted over folders that hold
    /// ignore files.
    fn build_cancellable(
        root: &Path,
        limits: WorkspaceIndexLimits,
        matcher: Arc<PathMatcher>,
        previous: Option<&Self>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Self, RiftError> {
        let observations = Arc::new(DiscoveryInputs::new(
            limits.files_max.saturating_add(limits.directory_depth_max),
        ));
        let mut layers = IgnoreLayers::new();
        let mut inputs = BTreeMap::new();
        let mut ignore_case = false;
        if let Ok(repository) = rift_history::Repository::open(root) {
            ignore_case = repository.ignores_case();
            let exclude = repository.exclude_path();
            observations.policy(&exclude);
            if exclude.is_file() {
                let repository_root = repository.worktree_root();
                let (layer, file_key) =
                    compiled_gitignore(&exclude, repository_root, limits, ignore_case, previous)?;
                observations.policy(&exclude);
                inputs.insert(exclude.clone(), file_key);
                layers
                    .entry(repository_root.to_path_buf())
                    .or_default()
                    .push((exclude, layer));
            }
        }
        let builder = source_walk_builder(
            root,
            limits.directory_depth_max,
            None,
            Some(matcher),
            Some(Arc::clone(&observations)),
        );
        let folders = projected_walk(
            root,
            &builder,
            (limits.files_max, inputs.len()),
            &mut BTreeSet::new(),
            cancelled,
            |entry| {
                if !entry.file_type().is_some_and(|kind| kind.is_dir()) {
                    return Ok(None);
                }
                let folder = served_path(root, entry.path());
                observations.ignore_directory(&folder);
                // The repository exclusion file was read and counted above.
                let files: Vec<_> = ignore_files(&folder)
                    .filter(|path| !inputs.contains_key(path))
                    .collect();
                Ok((!files.is_empty()).then_some(files))
            },
            |folder, files| {
                let compiled = files.into_iter().map(|path| {
                    observations.policy(&path);
                    let compiled =
                        project_rules(root, (&path, folder), limits, ignore_case, previous);
                    observations.policy(&path);
                    compiled.map(|compiled| (path, compiled))
                });
                compiled.collect::<Result<Vec<_>, _>>()
            },
        )?;
        for (folder, compiled) in folders {
            check_cancelled(cancelled)?;
            for (path, rules) in compiled {
                let (layer, file_key) = rules.finish(&path, &folder);
                if inputs.insert(path.clone(), file_key).is_none() {
                    layers
                        .entry(folder.clone())
                        .or_default()
                        .push((path, layer));
                }
            }
        }
        Ok(Self {
            observations: observations.finish(),
            layers,
            inputs,
            root: root.to_path_buf(),
            ignore_case,
            directory_depth_max: limits.directory_depth_max,
        })
    }

    /// Whether workspace ignore files exclude `path` or an ancestor directory.
    ///
    /// Each entry composes the applicable layers in precedence order. A descendant
    /// whitelist cannot restore a path beneath an excluded directory. Each entry looks
    /// up only its parent directories in the bounded compiled ignore-file map.
    fn excludes(&self, path: &Path, is_directory: bool) -> bool {
        let Ok(relative) = path.strip_prefix(&self.root) else {
            return true;
        };
        let components_max = self
            .directory_depth_max
            .saturating_add(usize::from(!is_directory));
        if relative
            .components()
            .take(components_max.saturating_add(1))
            .count()
            > components_max
        {
            return true;
        }
        let excluded_parent = path
            .ancestors()
            .skip(1)
            .take(self.directory_depth_max.saturating_add(1))
            .take_while(|parent| parent.starts_with(&self.root))
            .any(|parent| self.excludes_entry(parent, true));
        excluded_parent || self.excludes_entry(path, is_directory)
    }

    /// Composes compiled layers for one entry after its parent directories were accepted.
    fn excludes_entry(&self, path: &Path, is_directory: bool) -> bool {
        let ancestors_max = self
            .root
            .components()
            .count()
            .saturating_add(self.directory_depth_max);
        for directory in path.ancestors().skip(1).take(ancestors_max) {
            let Some(layers) = self.layers.get(directory) else {
                continue;
            };
            for (_, layer) in layers.iter().rev() {
                match layer.matched(path, is_directory) {
                    Match::Ignore(_) => return true,
                    Match::Whitelist(_) => return false,
                    Match::None => {}
                }
            }
        }
        false
    }
}

/// What one request-time capture found ahead of the publication it compared against: the
/// paths that moved, each with the stat the capture observed there.
///
/// An empty capture means the tree still holds what the publication answers for. Two
/// captures are equal when they compared against the same publication and found the same
/// paths moved under the same stats, which is how a read tells a tree that kept moving
/// from one that waits for the rebuild it already asked for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TreeCapture {
    revision: Option<WorkspaceRevision>,
    changes: PathChanges,
    moved: BTreeMap<ProjectPath, Option<FileStat>>,
    left_out: BTreeSet<ProjectPath>,
}

impl TreeCapture {
    /// The paths the capture found added, modified, or removed.
    #[must_use]
    pub const fn changes(&self) -> &PathChanges {
        &self.changes
    }

    /// A publication that already omits a moving file answers for the other paths.
    pub fn accept_omissions(&mut self, published: &WorkspaceIndex) {
        self.changes.retain(|path, change| {
            let omitted = change == PathChange::Rewritten && published.omitted_while_changing(path);
            if omitted {
                self.moved.remove(path);
            }
            !omitted
        });
    }

    /// The visible files the capture could not key and the publication holds no record of,
    /// such as one past the file bound. Only a capture of the visible files names them. They
    /// are no changes: the publication may have left the same files out.
    pub fn left_out(&self) -> impl Iterator<Item = &ProjectPath> {
        self.left_out.iter()
    }

    /// Whether the tree still holds what the publication answers for.
    #[must_use]
    pub fn is_current(&self) -> bool {
        self.changes.is_empty()
    }

    /// The changes alone, for a rebuild that names them.
    #[must_use]
    pub fn into_changes(self) -> PathChanges {
        self.changes
    }

    /// How the capture classified `path`, `None` when it found the path unchanged.
    #[must_use]
    pub fn get(&self, path: &ProjectPath) -> Option<PathChange> {
        self.changes.get(path)
    }

    /// Drops what the capture found at `path`, for a path it does not answer for.
    fn forget(&mut self, path: &ProjectPath) {
        self.moved.remove(path);
        self.changes.retain(|changed, _| changed != path);
    }

    fn record(&mut self, path: ProjectPath, change: PathChange, stat: Option<FileStat>) {
        self.moved.insert(path.clone(), stat);
        self.changes.record(path, change);
    }
}

/// The captured stat key and executable state of one file.
fn stat_key(path: &Path, stat: FileStat) -> FileState {
    FileKey::captured(path, FileIdentity::Stat(stat)).file_state(stat.executable())
}

fn check_observed_file_length(
    path: &Path,
    length: u64,
    limits: WorkspaceIndexLimits,
) -> Result<(), RiftError> {
    let maximum = limits.file_bytes_max() as u64;
    if length <= maximum {
        return Ok(());
    }
    errors::index::workspace_file_too_large()
        .path(path)
        .field("source.file_bytes")
        .observed(length)
        .maximum(maximum)
        .fail()
}

impl WorkspaceIndex {
    /// The record a capture compares the file at `path` against: a held file or one the
    /// build read and left out.
    pub(crate) fn held_record(&self, path: &ProjectPath) -> Option<HeldRecord<'_>> {
        let held = self
            .text_files
            .get(path)
            .map(|file| file.held())
            .or_else(|| self.left_out.get(path).map(LeftOutFileState::held))?;
        // A file an overlay takes from its base is compared by this tree's own read of it.
        Some(match self.reads_taking(path) {
            Some(reads) => HeldRecord {
                read: reads.get(path),
                ..held
            },
            None => held,
        })
    }

    /// Every held and read-then-left-out file's bytes and executable bit, keyed by path:
    /// what two publications of one tree share, whatever revision and identity keys each
    /// carries.
    #[must_use]
    pub fn held_bytes(&self) -> BTreeMap<ProjectPath, (String, bool)> {
        self.text_files
            .iter()
            .map(|(path, file)| (path.clone(), (file.content().to_owned(), file.executable())))
            .chain(self.left_out.iter().map(|(path, state)| {
                (
                    path.clone(),
                    (state.source.as_str().to_owned(), state.executable),
                )
            }))
            .collect()
    }

    /// How many paths hold a record a capture compares against.
    #[must_use]
    pub fn record_count(&self) -> usize {
        self.text_files.len().saturating_add(self.left_out.len())
    }

    /// Every path that holds a record a capture compares against, in project-path order.
    fn held_record_paths(&self) -> impl Iterator<Item = &ProjectPath> {
        let mut text = self.text_files.keys().peekable();
        let mut left_out = self.left_out.keys().peekable();
        std::iter::from_fn(move || match (text.peek(), left_out.peek()) {
            (Some(text_path), Some(left_out_path)) if left_out_path < text_path => left_out.next(),
            (Some(_), _) => text.next(),
            (None, _) => left_out.next(),
        })
    }

    /// The warning naming the entry at `path`, which this process has no permission to read.
    ///
    /// Below a closed folder nothing tells a folder from a file, so an entry this index
    /// holds as a folder stays one there.
    fn denied_warning(&self, path: &ProjectPath) -> WorkspaceIndexWarning {
        let absolute = self.root.join(path.as_str());
        let held_as_folder = || {
            matches!(
                self.record(path),
                Some(FileRecord::LeftOut(
                    WorkspaceIndexWarning::UnreadableFolder(_)
                ))
            )
        };
        if closed_folder(&absolute) || (in_closed_folder(&absolute) && held_as_folder()) {
            WorkspaceIndexWarning::UnreadableFolder(path.clone())
        } else {
            WorkspaceIndexWarning::UnreadableSource(path.clone())
        }
    }

    /// The record one observation of `path` compares against this publication, read
    /// under `policy`.
    ///
    /// A path keeps its identity key while its captured stat matches. A moved stat
    /// changes the key even when the file's bytes agree. A stat that proves no bytes, as of
    /// a file written within the clock resolution of its last read, has the file read and
    /// its bytes compared: other bytes answer the next key of that stat. A file past the
    /// per-file bound reads as that warning, and so does a file this process has no
    /// permission to look at or a folder it has none to list. A hidden or removed path reads
    /// as nothing.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for a metadata or read failure.
    pub fn observed_record(
        &self,
        policy: &WorkspaceSourcePolicy,
        path: &ProjectPath,
    ) -> Result<Option<FileRecord>, RiftError> {
        let absolute = self.root.join(path.as_str());
        let denied = || FileRecord::LeftOut(self.denied_warning(path));
        // The rules read a folder otherwise than a file of its name: `src/**/*.rs` includes no
        // file `src/gen`, and `gen/` hides none.
        let denied_folder = || closed_folder(&absolute) && policy.may_include_descendant(&absolute);
        let stat = match policy.visible_stat(&absolute) {
            Ok(Some(stat)) => stat,
            Ok(None) => return Ok(denied_folder().then(denied)),
            Err(error) if error.slug() == errors::index::workspace_file_too_large::SLUG => {
                return Ok(Some(FileRecord::LeftOut(
                    WorkspaceIndexWarning::FileTooLarge {
                        path: path.clone(),
                        error: Arc::new(error),
                    },
                )));
            }
            Err(error) if read_denied(&error) || denied_folder() => {
                return Ok(Some(denied()));
            }
            Err(error) => return Err(error),
        };
        let Some(held) = self.held_record(path) else {
            return Ok(policy
                .unheld_key(&absolute, stat)?
                .map(FileRecord::Identity));
        };
        if !held.holds(stat) {
            return Ok(Some(FileRecord::Identity(stat_key(&absolute, stat))));
        }
        if held.read.is_some_and(|read| read.proven) {
            return Ok(Some(FileRecord::Identity(held.state)));
        }
        let bytes = match crate::capture::open_capture_file(&absolute) {
            Ok(file) => read_file_bytes(file, &absolute, self.limits)?,
            Err(_) if crate::capture::path_was_removed(&absolute) => return Ok(None),
            Err(error) if read_denied(&error) => return Ok(Some(denied())),
            Err(error) => return Err(error),
        };
        Ok(Some(FileRecord::Identity(if bytes == held.bytes {
            held.state
        } else {
            held.rewritten_key(&absolute, stat)
                .file_state(stat.executable())
        })))
    }

    /// Every visible path's record under `policy`, as [`Self::observed_record`] reads it,
    /// in project-path order: what an unchanged tree compares equal to.
    ///
    /// # Errors
    /// Returns discovery, metadata, read, or cancellation refusals.
    pub fn observed_records(
        &self,
        policy: &WorkspaceSourcePolicy,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<
        (
            WorkspaceFileKeys<FileState>,
            BTreeMap<ProjectPath, WorkspaceIndexWarning>,
        ),
        RiftError,
    > {
        let (paths, _) = policy.walk_visible(cancelled)?;
        let mut file_keys = Vec::with_capacity(paths.len());
        let mut refused = BTreeMap::new();
        for batch in paths.chunks(self.content_cache.batch_size(SOURCE_BATCH_FILES)) {
            check_cancelled(cancelled)?;
            let records = batch
                .par_iter()
                .map(|path| self.observed_record(policy, path))
                .collect::<Vec<_>>();
            for (path, record) in batch.iter().zip(records) {
                match record? {
                    Some(FileRecord::Identity(file_key)) => {
                        file_keys.push((path.clone(), file_key));
                    }
                    Some(FileRecord::LeftOut(warning)) => {
                        refused.insert(path.clone(), warning);
                    }
                    None => {}
                }
            }
        }
        policy.verify_ignores(cancelled)?;
        Ok((WorkspaceFileKeys::new(file_keys), refused))
    }

    /// Whether a capture under `boundary` of the root `root_identity` names may trust the
    /// stats this index's reads proved.
    fn trusts_reads(
        &self,
        boundary: Option<CaptureBoundary>,
        root_identity: Option<&RootIdentity>,
    ) -> bool {
        self.read_proof.trusted_by(boundary, root_identity)
    }
}

/// An index that holds no file: a capture against it reports every file the index would
/// read as added, under the stat it observed, so two captures of one tree compare equal.
#[cfg(test)]
pub(crate) fn empty_publication() -> &'static WorkspaceIndex {
    static EMPTY: OnceLock<WorkspaceIndex> = OnceLock::new();
    EMPTY.get_or_init(|| {
        let directory = tempfile::tempdir().expect("empty workspace");
        WorkspaceIndexPreparation::new(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &TextFileInclusion::default(),
            &LanguageFileSelections::default(),
        )
        .expect("empty preparation")
        .empty_snapshot()
        .expect("empty index")
    })
}

/// Captures every file below `root` against [`empty_publication`].
#[cfg(test)]
fn captured_files(
    root: &Path,
    limits: WorkspaceIndexLimits,
    visibility: &SourceVisibility,
) -> Result<TreeCapture, RiftError> {
    capture_changes(root, limits, visibility, empty_publication())
}

/// Captures one language and text selection below `root` against [`empty_publication`],
/// reusing what `last` recorded.
#[cfg(test)]
fn captured_files_with_languages(
    root: &Path,
    limits: WorkspaceIndexLimits,
    visibility: &SourceVisibility,
    text_inclusion: &TextFileInclusion,
    languages: &LanguageFileSelections,
    last: &LastCapture,
) -> Result<(TreeCapture, LastCapture), RiftError> {
    capture_changes_with_languages(
        root,
        limits,
        visibility,
        (text_inclusion, languages),
        empty_publication(),
        last,
    )
}

/// Captures one already-discovered source and text path set against
/// [`empty_publication`], for a test that holds the discovery.
#[cfg(test)]
fn capture_paths(
    root: &Path,
    paths: &DiscoveredPaths,
    limits: WorkspaceIndexLimits,
    last: &LastCapture,
) -> Result<(TreeCapture, LastCapture), RiftError> {
    recorded_capture_paths_with_boundary(
        root,
        paths,
        limits,
        (empty_publication(), last),
        (last.boundary_at(root), root_identity(root)),
        &|| false,
    )?
    .completed()
}

fn recorded_capture_paths_with_boundary(
    root: &Path,
    paths: &DiscoveredPaths,
    limits: WorkspaceIndexLimits,
    (published, last): (&WorkspaceIndex, &LastCapture),
    (boundary, root_identity): (Option<CaptureBoundary>, Option<RootIdentity>),
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<RecordedCapture, RiftError> {
    let source: Vec<PathBuf> = paths.source.iter().map(|(path, _)| path.clone()).collect();
    let other: Vec<PathBuf> = paths.text.iter().chain(&paths.lockfiles).cloned().collect();
    let mut recorded = recorded_capture_path_lists(
        root,
        limits,
        &CapturePathLists {
            source: &source,
            other: &other,
            published,
            last,
            boundary,
            root_identity,
            cancelled,
        },
    )?;
    if let Some(selection) = &mut recorded.last.selection {
        let selection = Arc::make_mut(selection);
        selection.inputs = paths.inputs.as_ref().map(Arc::clone);
        selection.boundary = boundary;
    }
    Ok(recorded)
}

struct CapturePathLists<'a> {
    source: &'a [PathBuf],
    other: &'a [PathBuf],
    published: &'a WorkspaceIndex,
    last: &'a LastCapture,
    boundary: Option<CaptureBoundary>,
    root_identity: Option<RootIdentity>,
    cancelled: &'a (dyn Fn() -> bool + Sync),
}

/// One capture's answer and reusable file observations, including a refused capture.
struct RecordedCapture<Answer = TreeCapture> {
    answer: Result<Answer, RiftError>,
    last: LastCapture,
}

impl<Answer> RecordedCapture<Answer> {
    fn completed(self) -> Result<(Answer, LastCapture), RiftError> {
        self.answer.map(|answer| (answer, self.last))
    }
}

fn capture_path_lists_with_boundary(
    root: &Path,
    limits: WorkspaceIndexLimits,
    paths: &CapturePathLists<'_>,
) -> Result<(TreeCapture, LastCapture), RiftError> {
    recorded_capture_path_lists(root, limits, paths)?.completed()
}

fn recorded_capture_path_lists(
    root: &Path,
    limits: WorkspaceIndexLimits,
    paths: &CapturePathLists<'_>,
) -> Result<RecordedCapture, RiftError> {
    let CapturePathLists {
        source,
        other,
        published,
        last,
        boundary,
        ref root_identity,
        cancelled,
    } = *paths;
    let mut workspace_bytes = 0_usize;
    let held = source
        .len()
        .checked_add(other.len())
        .ok_or_else(|| errors::index::workspace_too_many_files().path(root).error())?;
    let mut next = LastCapture::under(limits, held, boundary, root_identity.clone(), last);
    let retained_selection = last.selection.as_ref().filter(|selection| {
        let same_root = selection.root == root;
        let same_source = std::ptr::eq(selection.source.as_slice(), source);
        let same_other = std::ptr::eq(selection.other.as_slice(), other);
        same_root && same_source && same_other
    });
    next.selection = Some(retained_selection.map_or_else(
        || {
            Arc::new(CaptureSelection {
                root: root.to_path_buf(),
                source: source.to_vec(),
                other: other.to_vec(),
                inputs: None,
                rules: None,
                boundary: None,
            })
        },
        Arc::clone,
    ));
    let answer = (|| {
        let mut capture = PathCapture {
            workspace_bytes: &mut workspace_bytes,
            root,
            limits,
            published,
            last,
            next: &mut next,
            proof: (
                boundary,
                root_identity.clone(),
                published.trusts_reads(boundary, root_identity.as_ref()),
            ),
            cancelled,
        };
        let mut tree = TreeCapture {
            revision: Some(published.revision),
            ..TreeCapture::default()
        };
        let mut held_seen = 0_usize;
        let mut source_count = 0_usize;
        let mut text_count = 0_usize;
        for (class, count) in [(source, &mut source_count), (other, &mut text_count)] {
            for (project, captured) in capture.path_class(class)? {
                *count += 1;
                let record = published.held_record(&project);
                held_seen += usize::from(record.is_some());
                let change = match (captured.verdict(), record) {
                    (Verdict::Held, Some(record))
                        if captured.compared() == Some(record.state.clone()) =>
                    {
                        None
                    }
                    (Verdict::Rewritten, _) => Some(PathChange::Rewritten),
                    (Verdict::LeftOut, None) if !published.omitted_while_changing(&project) => None,
                    (_, Some(_)) => Some(PathChange::Modified),
                    (_, None) => Some(PathChange::Added),
                };
                if let Some(change) = change {
                    tree.record(project, change, Some(captured.stat()));
                }
            }
        }
        rift_tracing::debug!(
            component = "index",
            operation = "capture.bytes",
            bytes = workspace_bytes,
            source = source_count,
            text = text_count,
        );
        next.record_removals(root, published, held_seen, &mut tree);
        Ok(tree)
    })();
    Ok(RecordedCapture { answer, last: next })
}

impl LastCapture {
    /// A file omitted while moving has no held record. Drop its warning too
    /// when the next capture no longer selects it.
    fn record_removals(
        &self,
        root: &Path,
        published: &WorkspaceIndex,
        held_seen: usize,
        tree: &mut TreeCapture,
    ) {
        for warning in published.warnings() {
            if let WorkspaceIndexWarning::Rewritten(path) = warning
                && self.project_path(root, &root.join(path.as_str())).is_none()
            {
                tree.record(path.clone(), PathChange::Removed, None);
            }
        }
        if held_seen != published.record_count() {
            let selected = self.selected_projects(root);
            for path in published
                .held_record_paths()
                .filter(|path| !selected.contains(*path))
            {
                tree.record(path.clone(), PathChange::Removed, None);
            }
        }
    }

    /// The project paths this capture recorded under `root`.
    fn selected_projects(&self, root: &Path) -> HashSet<ProjectPath> {
        self.selection
            .as_ref()
            .filter(|selection| selection.root == root)
            .map(|selection| {
                selection
                    .source
                    .iter()
                    .chain(&selection.other)
                    .filter_map(|path| {
                        self.project_path(root, path)
                            .map(|project| project.as_ref().clone())
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Captures every selected file below `root` against `published`, without parsing syntax.
///
/// Work is bounded by [`WorkspaceIndexLimits`], the same bounds the index applies.
///
/// # Errors
///
/// Returns [`RiftError`] for discovery, read, or configured-bound failures.
pub fn capture_changes(
    root: &Path,
    limits: WorkspaceIndexLimits,
    visibility: &SourceVisibility,
    published: &WorkspaceIndex,
) -> Result<TreeCapture, RiftError> {
    capture_changes_with_languages(
        root,
        limits,
        visibility,
        (
            &TextFileInclusion::default(),
            &LanguageFileSelections::default(),
        ),
        published,
        &LastCapture::default(),
    )
    .map(|(capture, _)| capture)
}

/// Captures one effective language and text selection against `published`, reusing the
/// verdicts `last` recorded for every path whose stat did not move. The returned
/// [`LastCapture`] records this capture's paths for the next one.
///
/// # Errors
///
/// Returns [`RiftError`] for configuration, discovery, read, or
/// configured-bound failures.
pub fn capture_changes_with_languages(
    root: &Path,
    limits: WorkspaceIndexLimits,
    visibility: &SourceVisibility,
    (text_inclusion, languages): (&TextFileInclusion, &LanguageFileSelections),
    published: &WorkspaceIndex,
    last: &LastCapture,
) -> Result<(TreeCapture, LastCapture), RiftError> {
    capture_changes_with_languages_cancellable(
        root,
        limits,
        visibility,
        (text_inclusion, languages),
        (published, last),
        &|| false,
    )
}

/// Captures one effective language and text selection, checking `cancelled` between files.
///
/// # Errors
///
/// Returns [`RiftError`] for configuration, discovery, read, configured-bound,
/// or cancellation failures.
///
/// # Panics
///
/// Panics if all three attempts finish without a `ChangedDuringCapture` error. Each attempt
/// that continues the retry loop records that error.
pub fn capture_changes_with_languages_cancellable(
    root: &Path,
    limits: WorkspaceIndexLimits,
    visibility: &SourceVisibility,
    (text_inclusion, languages): (&TextFileInclusion, &LanguageFileSelections),
    (published, last): (&WorkspaceIndex, &LastCapture),
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<(TreeCapture, LastCapture), RiftError> {
    check_cancelled(cancelled)?;
    let mut changed = None;
    for _ in 0..3 {
        match recorded_capture_attempt(
            root,
            limits,
            visibility,
            (text_inclusion, languages),
            (published, last),
            cancelled,
        )
        .and_then(RecordedCapture::completed)
        {
            Err(error) if error.slug() == errors::index::workspace_changed_during_capture::SLUG => {
                changed = Some(error);
            }
            result => return result,
        }
    }
    changed
        .expect("three changed captures leave one change error")
        .fail()
}

/// Captures indexed files against `published` and keys visible files it holds no record
/// for as [`WorkspaceSourcePolicy::visible_file_state`] keys them.
///
/// # Errors
///
/// Returns [`RiftError`] for configuration, discovery, read, configured-bound,
/// or cancellation failures.
///
/// # Panics
///
/// Panics if all three attempts finish without a `ChangedDuringCapture` error. Each attempt
/// that continues the retry loop records that error.
pub fn capture_visible_keys_with_languages_cancellable(
    root: &Path,
    limits: WorkspaceIndexLimits,
    visibility: &SourceVisibility,
    (text_inclusion, languages): (&TextFileInclusion, &LanguageFileSelections),
    (published, last): (&WorkspaceIndex, &LastCapture),
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<(TreeCapture, WorkspaceFileKeys<FileState>, LastCapture), RiftError> {
    let mut changed = None;
    for _ in 0..3 {
        let result = recorded_capture_visible_attempt(
            root,
            limits,
            visibility,
            (text_inclusion, languages),
            (published, last),
            cancelled,
        )
        .and_then(|recorded| {
            let ((indexed, visible), next) = recorded.completed()?;
            Ok((indexed, visible, next))
        });
        match result {
            Err(error) if error.slug() == errors::index::workspace_changed_during_capture::SLUG => {
                changed = Some(error);
            }
            result => return result,
        }
    }
    changed
        .expect("three changed captures leave one change error")
        .fail()
}

/// Captures indexed files against `published` and keys visible files it holds no record
/// for, retaining bounded observations across refusals.
///
/// Only a successful complete capture returns its answer. The retained record keeps the
/// filesystem, root, limit and racy-stat checks for every reused file.
///
/// # Errors
/// Returns configuration, discovery, read, configured-bound, or cancellation refusals.
///
/// # Panics
/// Panics if the retry loop finishes without recording its changed-capture refusal.
pub fn capture_visible_file_states_retaining_with_languages_cancellable(
    root: &Path,
    limits: WorkspaceIndexLimits,
    visibility: &SourceVisibility,
    (text_inclusion, languages): (&TextFileInclusion, &LanguageFileSelections),
    (published, last): (&WorkspaceIndex, &mut LastCapture),
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<(TreeCapture, WorkspaceFileKeys<FileState>), RiftError> {
    check_cancelled(cancelled)?;
    let mut changed = None;
    for _ in 0..3 {
        let recorded = recorded_capture_visible_attempt(
            root,
            limits,
            visibility,
            (text_inclusion, languages),
            (published, last),
            cancelled,
        )?;
        *last = recorded.last;
        match recorded.answer {
            Err(error) if error.slug() == errors::index::workspace_changed_during_capture::SLUG => {
                changed = Some(error);
            }
            result => return result,
        }
    }
    changed
        .expect("three changed captures leave one change error")
        .fail()
}

impl LastCapture {
    /// The exact path rules of the completed discovery, if this capture walked the workspace.
    ///
    /// # Errors
    /// Refuses a workspace root that moved during the capture.
    pub fn discovered_policy(
        &self,
        watched_root: &Path,
        limits: WorkspaceIndexLimits,
    ) -> Result<Option<WorkspaceSourcePolicy>, RiftError> {
        let Some(selection) = self.selection_for(limits) else {
            return Ok(None);
        };
        let Some(rules) = selection.rules.as_deref() else {
            return Ok(None);
        };
        let root = &selection.root;
        let identity = crate::source_bytes::root_identity(root)?;
        if (watched_root != root && canonical_root(watched_root)? != *root)
            || self.root_identity().is_some_and(|held| held != identity)
        {
            return errors::index::workspace_changed_during_capture()
                .path(root)
                .fail();
        }
        Ok(Some(WorkspaceSourcePolicy::from_rules(
            root.clone(),
            watched_root.to_path_buf(),
            identity,
            limits,
            rules,
        )))
    }
}

fn recorded_capture_visible_attempt(
    root: &Path,
    limits: WorkspaceIndexLimits,
    visibility: &SourceVisibility,
    (text_inclusion, languages): (&TextFileInclusion, &LanguageFileSelections),
    (published, last): (&WorkspaceIndex, &LastCapture),
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<RecordedCapture<(TreeCapture, WorkspaceFileKeys<FileState>)>, RiftError> {
    check_cancelled(cancelled)?;
    let watched_root = root;
    let root = canonical_root(watched_root)?;
    let recorded = recorded_capture_attempt(
        &root,
        limits,
        visibility,
        (text_inclusion, languages),
        (published, last),
        cancelled,
    )?;
    let next = recorded.last;
    let answer = (|| {
        let mut indexed = recorded.answer?;
        let policy =
            rift_tracing::traced!(component = "index", operation = "capture.source_policy", {
                next.discovered_policy(watched_root, limits)?
                    .expect("a completed discovery retains its selection rules")
            });
        let paths =
            rift_tracing::traced!(component = "index", operation = "capture.visible_paths", {
                policy.walk_visible(cancelled)
            })?
            .0;
        let mut visible = Vec::with_capacity(paths.len());
        rift_tracing::traced!(
            component = "index",
            operation = "capture.visible_read",
            paths = paths.len(),
            {
                for batch in paths.chunks(published.content_cache.batch_size(SOURCE_BATCH_FILES)) {
                    check_cancelled(cancelled)?;
                    let keyed: Vec<Result<Option<FileState>, RiftError>> = batch
                        .par_iter()
                        .map(|path| {
                            check_cancelled(cancelled)?;
                            if published.held_record(path).is_some()
                                || indexed.get(path) == Some(PathChange::Rewritten)
                            {
                                return Ok(None);
                            }
                            let absolute = root.join(path.as_str());
                            if let Some(captured) = next.captured(&absolute) {
                                let stat = captured.stat();
                                if stat.length > limits.file_bytes_max() as u64 {
                                    return Ok(None);
                                }
                                return Ok(Some(stat_key(&absolute, stat)));
                            }
                            match policy.visible_stat(&absolute).and_then(|stat| match stat {
                                Some(stat) => policy.unheld_key(&absolute, stat),
                                None => Ok(None),
                            }) {
                                Ok(key) => Ok(key),
                                Err(error)
                                    if error.slug()
                                        == errors::index::workspace_file_too_large::SLUG
                                        || read_denied(&error) =>
                                {
                                    Ok(None)
                                }
                                Err(error) => Err(error),
                            }
                        })
                        .collect();
                    for (path, key) in batch.iter().zip(keyed) {
                        if let Some(key) = key? {
                            visible.push((path.clone(), key));
                        } else if published.held_record(path).is_none() {
                            indexed.left_out.insert(path.clone());
                        }
                    }
                }
                Ok::<(), RiftError>(())
            }
        )?;
        policy.verify_ignores(cancelled)?;
        Ok((indexed, WorkspaceFileKeys::new(visible)))
    })();
    Ok(RecordedCapture { answer, last: next })
}

/// The latest compiled path filters of an accepted workspace configuration.
/// Clones of the configuration and its index share this slot even when they
/// start a fresh capture. Never hold the slot lock across filesystem work.
#[derive(Debug, Default)]
pub struct WorkspacePathRules {
    held: Mutex<Option<HeldRules>>,
}

#[derive(Debug)]
struct HeldRules {
    root: RootIdentity,
    limits: WorkspaceIndexLimits,
    rules: Arc<SelectionRules>,
}

impl WorkspacePathRules {
    fn load(
        &self,
        root: &Path,
        limits: WorkspaceIndexLimits,
        visibility: &SourceVisibility,
        (text, languages): (&TextFileInclusion, &LanguageFileSelections),
        prepared: Option<&Arc<WorkspaceLanguagePolicy>>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Arc<SelectionRules>, RiftError> {
        check_cancelled(cancelled)?;
        let identity = crate::source_bytes::root_identity(root)?;
        let previous = self
            .held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .filter(|held| {
                held.root == identity
                    && held.limits == limits
                    && held.rules.visibility == *visibility
                    && held.rules.language.compiled_for(root, languages, text)
            })
            .map(|held| Arc::clone(&held.rules));
        let language = match previous.as_ref().map(|rules| &rules.language).or(prepared) {
            Some(language) => Arc::clone(language),
            None => Arc::new(WorkspaceLanguagePolicy::build(root, languages, text)?),
        };
        let rules = Arc::new(SelectionRules::build(
            root,
            limits,
            visibility,
            language,
            previous.as_deref(),
            cancelled,
        )?);
        *self.held.lock().unwrap_or_else(PoisonError::into_inner) = Some(HeldRules {
            root: identity,
            limits,
            rules: Arc::clone(&rules),
        });
        Ok(rules)
    }

    /// Compiles the policy once and refreshes the ignore inputs at each use.
    ///
    /// # Errors
    /// Returns invalid configuration, filesystem, configured bound and cancellation errors.
    pub fn policy(
        &self,
        root: &Path,
        limits: WorkspaceIndexLimits,
        visibility: &SourceVisibility,
        selection: (&TextFileInclusion, &LanguageFileSelections),
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<WorkspaceSourcePolicy, RiftError> {
        let watched = root.to_path_buf();
        let root = canonical_root(root)?;
        let identity = crate::source_bytes::root_identity(&root)?;
        let rules = self.load(&root, limits, visibility, selection, None, cancelled)?;
        Ok(WorkspaceSourcePolicy::from_rules(
            root, watched, identity, limits, &rules,
        ))
    }
}

/// What one discovery selected its paths by. It holds for a retained selection while no
/// policy file moved.
#[derive(Debug)]
pub(crate) struct SelectionRules {
    visibility: SourceVisibility,
    matcher: Arc<PathMatcher>,
    ignore_chain: Option<Arc<GitignoreChain>>,
    language: Arc<WorkspaceLanguagePolicy>,
}

impl SelectionRules {
    fn build(
        root: &Path,
        limits: WorkspaceIndexLimits,
        visibility: &SourceVisibility,
        language: Arc<WorkspaceLanguagePolicy>,
        previous: Option<&Self>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Self, RiftError> {
        let mut matcher = match previous {
            Some(held) => Arc::clone(&held.matcher),
            None => source_matcher(root, visibility)?,
        };
        let held = previous.and_then(|rules| rules.ignore_chain.as_deref());
        let ignore_chain = ignore_chain(root, limits, visibility, &matcher, held, cancelled)?;
        let mut language = language;
        if let (Some(held), Some(current)) = (held, &ignore_chain)
            && (held.ignore_case != current.ignore_case || held.inputs != current.inputs)
        {
            matcher = source_matcher(root, visibility)?;
            language = Arc::new(language.rebuild()?);
        }
        Ok(Self {
            matcher,
            ignore_chain,
            language,
            visibility: visibility.clone(),
        })
    }

    /// Whether a discovery now finds in `folder` what the retained one found: `known` of its
    /// entries, each a path of `selected` or a folder `inputs` walked. An entry that no
    /// discovery takes, such as the file an editor stages a save in, changes nothing.
    fn lists_the_same(
        &self,
        (root, folder): (&Path, &Path),
        inputs: &SelectionInputs,
        (selected, known): (&HashSet<&Path>, usize),
    ) -> bool {
        let Ok(entries) = fs::read_dir(folder) else {
            return false;
        };
        let mut met = 0;
        for entry in entries {
            let Ok(entry) = entry else {
                return false;
            };
            let Ok(kind) = entry.file_type() else {
                return false;
            };
            let (name, listed) = (entry.file_name(), entry.path());
            let path = served_path(root, &listed);
            let path = path.as_ref();
            let policy = name == VCS_IGNORE_FILE || name == ".git";
            if policy && self.ignore_chain.is_some() && !inputs.observes(path) {
                return false;
            }
            let retained = if kind.is_dir() {
                inputs.walked(path)
            } else {
                kind.is_file() && selected.contains(path)
            };
            if retained {
                met += 1;
            } else if self.admits((root, path), &name, kind, inputs) {
                return false;
            }
        }
        met == known
    }

    /// Whether a discovery takes the entry at `path`, or leaves it by a file that `inputs`
    /// does not observe. A path two languages claim counts as taken: the discovery reports it.
    fn admits(
        &self,
        (root, path): (&Path, &Path),
        name: &OsStr,
        kind: fs::FileType,
        inputs: &SelectionInputs,
    ) -> bool {
        match EntryReach::of(path, name, Some(kind), Some(&self.matcher)) {
            EntryReach::LeftOut => false,
            EntryReach::LinkedWorktree => !inputs.observes(&path.join(".git")),
            EntryReach::Taken if kind.is_dir() => true,
            EntryReach::Taken => {
                kind.is_file()
                    && selection_includes(&self.matcher, self.ignore_chain.as_deref(), path)
                    && !matches!(served_class(root, path, &self.language), Ok(None))
            }
        }
    }
}

/// Whether the `[source]` globs and the ignore files keep the file at `path`.
fn selection_includes(
    matcher: &PathMatcher,
    ignore_chain: Option<&GitignoreChain>,
    path: &Path,
) -> bool {
    match matcher.verdict(path) {
        PathVerdict::Excluded | PathVerdict::NotIncluded => false,
        PathVerdict::ForceIncluded => true,
        PathVerdict::Included => ignore_chain.is_none_or(|chain| !chain.excludes(path, false)),
    }
}

/// Most folders one capture lists again before it walks the workspace instead.
const RELISTED_FOLDERS_MAX: usize = 256;

/// The inputs of `selection` with the `moved` folders as they are now, when each still names
/// the selected files and the folders the discovery found there. `boundary` precedes the
/// observation of `moved`.
fn relisted_inputs(
    selection: &CaptureSelection,
    moved: &[MovedFolder],
    boundary: Option<CaptureBoundary>,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Option<Arc<SelectionInputs>> {
    let (inputs, rules) = (selection.inputs.as_ref()?, selection.rules.as_ref()?);
    if moved.len() > RELISTED_FOLDERS_MAX || !boundary?.is_not_before(selection.boundary?) {
        return None;
    }
    let mut known: HashMap<&Path, usize> = moved.iter().map(|folder| (folder.path(), 0)).collect();
    let mut selected = HashSet::new();
    for path in selection.source.iter().chain(&selection.other) {
        if let Some(folder) = path.parent()
            && let Some(entries) = known.get_mut(folder)
        {
            *entries += 1;
            selected.insert(path.as_path());
        }
    }
    for path in inputs.folders() {
        if let Some(folder) = path.parent()
            && let Some(entries) = known.get_mut(folder)
        {
            *entries += 1;
        }
    }
    known
        .iter()
        .all(|(folder, entries)| {
            // No discovery enters a folder that became the checkout of another worktree.
            let entered = *folder == selection.root.as_path()
                || !rift_history::Repository::is_linked_worktree(folder);
            let place = (selection.root.as_path(), *folder);
            !cancelled() && entered && rules.lists_the_same(place, inputs, (&selected, *entries))
        })
        .then(|| Arc::new(inputs.with_folders(moved)))
}

impl LastCapture {
    /// Rechecks selected file metadata without walking while the caller retains its visibility policy.
    ///
    /// The caller must retain a healthy watch and the accepted source policy. Events for
    /// policy files, directories, or rescans invalidate this selection, and so do events for
    /// files in folders the discovery did not enter. Directory and ignore-file metadata show
    /// every other path that appeared or left, before and without its event: a folder whose
    /// metadata moved, as a save by renaming moves it, is listed again. Changed ignore
    /// files, another selected file or folder, missing paths, or changed entry kinds ask for
    /// discovery via `None`.
    /// Work is linear in selected files and bounded discovery inputs, with metadata calls
    /// across the worker pool; unchanged inputs require neither a walk nor content reads.
    ///
    /// # Errors
    /// Returns root, read, configured-bound, or cancellation refusals.
    pub fn recapture_selected_cancellable(
        &self,
        root: &Path,
        limits: WorkspaceIndexLimits,
        published: &WorkspaceIndex,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Option<(TreeCapture, Self)>, RiftError> {
        check_cancelled(cancelled)?;
        let Some(selection) = self.selection_for(limits) else {
            return Ok(None);
        };
        let root = canonical_root(root)?;
        if root != selection.root {
            return Ok(None);
        }
        let identity = root_identity(&root);
        if identity.is_none() || identity != self.root_identity() {
            return Ok(None);
        }
        let boundary = self.boundary_at(&root);
        let moved = selection
            .inputs
            .as_ref()
            .and_then(|inputs| inputs.moved_folders(selection.boundary, cancelled));
        check_cancelled(cancelled)?;
        let Some(moved) = moved else {
            return Ok(None);
        };
        let relisted = if moved.is_empty() {
            None
        } else {
            let Some(inputs) = relisted_inputs(selection, &moved, boundary, cancelled) else {
                return Ok(None);
            };
            Some(inputs)
        };
        let paths = CapturePathLists {
            source: &selection.source,
            other: &selection.other,
            published,
            last: self,
            boundary,
            root_identity: identity,
            cancelled,
        };
        match capture_path_lists_with_boundary(&root, limits, &paths) {
            Ok((tree, mut next)) => {
                if let Some(inputs) = relisted
                    && let Some(selection) = &mut next.selection
                {
                    let selection = Arc::make_mut(selection);
                    selection.inputs = Some(inputs);
                    selection.boundary = boundary;
                }
                Ok(Some((tree, next)))
            }
            Err(error) if error.slug() == errors::index::workspace_changed_during_capture::SLUG => {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }
}

/// Captures one publication's selected source and other paths against it, without walking
/// the workspace.
///
/// # Errors
///
/// Returns [`RiftError`] for an invalid root, duplicate or over-bound paths, read,
/// configured-bound, or cancellation failures.
pub fn capture_selected_paths_cancellable(
    root: &Path,
    limits: WorkspaceIndexLimits,
    (source, other): (&[ProjectPath], &[ProjectPath]),
    (published, last): (&WorkspaceIndex, &LastCapture),
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<(TreeCapture, LastCapture), RiftError> {
    let root = canonical_root(root)?;
    let total = source.len().checked_add(other.len()).ok_or_else(|| {
        errors::index::workspace_too_many_files()
            .path(&root)
            .error()
    })?;
    if total > limits.files_max() {
        return errors::index::workspace_too_many_files()
            .path(&root)
            .field(SOURCE_FILES_FIELD)
            .observed(total)
            .maximum(limits.files_max())
            .fail();
    }
    let unique = source.iter().chain(other).collect::<BTreeSet<_>>().len();
    if unique != total {
        return errors::index::workspace_invalid_path().fail();
    }
    let source = source
        .iter()
        .map(|path| root.join(path.as_str()))
        .collect::<Vec<_>>();
    let other = other
        .iter()
        .map(|path| root.join(path.as_str()))
        .collect::<Vec<_>>();
    let boundary = last.boundary_at(&root);
    let root_identity = root_identity(&root);
    capture_path_lists_with_boundary(
        &root,
        limits,
        &CapturePathLists {
            source: &source,
            other: &other,
            published,
            last,
            boundary,
            root_identity,
            cancelled,
        },
    )
}

fn recorded_capture_attempt(
    root: &Path,
    limits: WorkspaceIndexLimits,
    visibility: &SourceVisibility,
    (text_inclusion, languages): (&TextFileInclusion, &LanguageFileSelections),
    (published, last): (&WorkspaceIndex, &LastCapture),
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<RecordedCapture, RiftError> {
    let root = canonical_root(root)?;
    let boundary = last.boundary_at(&root);
    let root_identity = root_identity(&root);
    let rules = published.content_cache.path_rules.load(
        &root,
        limits,
        visibility,
        (text_inclusion, languages),
        None,
        cancelled,
    )?;
    let classified = rift_tracing::traced!(component = "index", operation = "capture.discover", {
        discover_matching(
            &root,
            limits,
            &rules,
            &PreparationProgress::default(),
            cancelled,
        )
    })?;
    let source = classified.source.len();
    let text = classified.text.len() + classified.lockfiles.len();
    let mut next;
    let answer = rift_tracing::traced!(
        component = "index",
        operation = "capture.read",
        source = source,
        text = text,
        {
            let recorded = recorded_capture_paths_with_boundary(
                &root,
                &classified,
                limits,
                (published, last),
                (boundary, root_identity),
                cancelled,
            )?;
            next = recorded.last;
            recorded.answer
        }
    );
    if let Some(selection) = &mut next.selection {
        Arc::make_mut(selection).rules = Some(rules);
    }
    Ok(RecordedCapture { answer, last: next })
}

/// One request-time capture's running state: the bytes kept so far, and the record the
/// next capture reuses.
struct PathCapture<'capture> {
    workspace_bytes: &'capture mut usize,
    root: &'capture Path,
    limits: WorkspaceIndexLimits,
    published: &'capture WorkspaceIndex,
    last: &'capture LastCapture,
    next: &'capture mut LastCapture,
    proof: (Option<CaptureBoundary>, Option<RootIdentity>, bool),
    cancelled: &'capture (dyn Fn() -> bool + Sync),
}

impl PathCapture<'_> {
    /// Captures one path class against the publication: each path's project path and what
    /// capturing it found, in walk order. Each path is recorded in `next`, with its stat
    /// and verdict.
    ///
    /// A path whose proven record or recorded verdict still matches its stat is not read.
    /// Every other file is read across the rayon pool under its current stat, and no
    /// file's bytes outlive that validation, so the
    /// capture holds one file per worker. The kept lengths are then summed in walk order:
    /// the `workspace_bytes_max` refusal names the path a sequential read would name, and
    /// an earlier path's failure wins over a later one's.
    fn path_class(
        &mut self,
        paths: &[PathBuf],
    ) -> Result<Vec<(ProjectPath, CapturedPath)>, RiftError> {
        check_cancelled(self.cancelled)?;
        let (limits, last, published, cancelled) =
            (self.limits, self.last, self.published, self.cancelled);
        let proof = CaptureProof {
            boundary: self.proof.0,
            root_identity: self.proof.1.as_ref(),
            trusts_records: self.proof.2,
        };
        let root = self.root;
        let read: Vec<_> = paths
            .par_iter()
            .map(|path| {
                check_cancelled(cancelled)?;
                let project = match last.project_path(root, path) {
                    Some(project) => Arc::clone(project),
                    None => Arc::new(project_path_below(root, path)?),
                };
                let held = published.held_record(&project);
                let (capture, was_read) = capture_path(path, limits, held, last, proof)?;
                Ok::<_, RiftError>((capture, was_read, project))
            })
            .collect();
        let mut captured = Vec::with_capacity(paths.len());
        for (path, capture) in paths.iter().zip(&read) {
            if let Ok((capture, was_read, project)) = capture {
                self.next.record_projected(
                    path,
                    capture.clone(),
                    *was_read,
                    Some(Arc::clone(project)),
                );
            }
        }
        for (path, capture) in paths.iter().zip(read) {
            check_cancelled(cancelled)?;
            #[cfg(windows)]
            let capture = capture.map_err(|error| recheck_denied_capture(path, error));
            let (capture, _, project) = match capture {
                // A file whose folder is closed is captured as the files of a folder that
                // can't be listed are: not at all.
                Err(error) if read_denied(&error) => continue,
                capture => capture?,
            };
            if let Some(length) = capture.indexed_length() {
                count_workspace_bytes(self.workspace_bytes, length, path, limits)?;
            }
            captured.push((project.as_ref().clone(), capture));
        }
        Ok(captured)
    }
}

/// One file-state set over both file classes and the files left out, keyed by project path.
fn keyed_states(
    files: &LayeredMap<Arc<IndexedFile>>,
    text_files: &LayeredMap<Arc<TextSourceFile>>,
    framework_sources: &LayeredMap<Arc<TextSourceFile>>,
    left_out: &LayeredMap<LeftOutFileState>,
) -> WorkspaceFileKeys<FileState> {
    WorkspaceFileKeys::new(
        files
            .iter()
            .map(|(path, file)| (path.clone(), file.file_state()))
            .chain(
                text_files
                    .iter()
                    .chain(framework_sources)
                    .map(|(path, file)| (path.clone(), file.file_key.file_state(file.executable))),
            )
            .chain(
                left_out.iter().map(|(path, state)| {
                    (path.clone(), state.content.file_state(state.executable))
                }),
            ),
    )
}

/// One depth-bounded, hard-floor-filtered walk rooted at `root`, shared by the `[source]`-scoped
/// scan and `force_include`'s on-demand walk. It enters folders the ignore files exclude.
/// `matcher` prunes directories whose descendants the source policy excludes.
fn source_walk(root: &Path, directory_depth_max: usize, matcher: Option<Arc<PathMatcher>>) -> Walk {
    source_walk_builder(root, directory_depth_max, None, matcher, None).build()
}

/// The builder of [`source_walk`]. `ignore_chain` keeps the walk out of the folders it
/// excludes, and decides about files only where the caller asks it. `inputs` observes what
/// keeps the walk out of a folder.
fn source_walk_builder(
    root: &Path,
    directory_depth_max: usize,
    ignore_chain: Option<Arc<GitignoreChain>>,
    matcher: Option<Arc<PathMatcher>>,
    inputs: Option<Arc<DiscoveryInputs>>,
) -> WalkBuilder {
    let mut builder = WalkBuilder::new(root);
    let root = root.to_path_buf();
    builder
        .standard_filters(false)
        .require_git(false)
        .follow_links(false)
        .max_depth(Some(directory_depth_max.saturating_add(1)))
        .sort_by_file_name(OsStr::cmp)
        .filter_entry(move |entry| {
            source_walk_includes(&root, entry, matcher.as_deref(), inputs.as_deref())
                && !ignored_folder(&root, entry, ignore_chain.as_deref())
        });
    builder
}

/// Whether `entry` is a folder `ignore_chain` excludes. The walk enters no folder below an
/// excluded one, so the entry alone decides.
fn ignored_folder(root: &Path, entry: &DirEntry, ignore_chain: Option<&GitignoreChain>) -> bool {
    let is_folder = entry.file_type().is_some_and(|kind| kind.is_dir());
    ignore_chain.is_some_and(|chain| {
        entry.depth() > 0
            && is_folder
            && chain.excludes_entry(&served_path(root, entry.path()), true)
    })
}

/// Applies the hard floor and prunes only directories the source policy proves excluded.
/// The `.git` file of a linked worktree it leaves out becomes one of `inputs`.
fn source_walk_includes(
    root: &Path,
    entry: &DirEntry,
    matcher: Option<&PathMatcher>,
    inputs: Option<&DiscoveryInputs>,
) -> bool {
    if entry.depth() == 0 {
        return true;
    }
    let path = served_path(root, entry.path());
    let reach = EntryReach::of(&path, entry.file_name(), entry.file_type(), matcher);
    if reach == EntryReach::LinkedWorktree
        && let Some(inputs) = inputs
    {
        inputs.linked_worktree(&path);
    }
    reach == EntryReach::Taken
}

/// One walk over the subtrees `force_include` reaches, with `.gitignore` not consulted. The
/// hard floor, depth bound, and file-name order are [`source_walk`]'s; `reach` prunes every
/// directory the patterns cannot lead to, so a workspace's ignored build output is never
/// descended for a pattern that names one other directory.
fn forced_walk(
    root: &Path,
    directory_depth_max: usize,
    reach: ForceIncludeReach,
    matcher: Arc<PathMatcher>,
) -> WalkBuilder {
    let mut builder = WalkBuilder::new(root);
    let root = root.to_path_buf();
    builder
        .standard_filters(false)
        .require_git(false)
        .follow_links(false)
        .max_depth(Some(directory_depth_max.saturating_add(1)))
        .sort_by_file_name(OsStr::cmp)
        .filter_entry(move |entry| {
            source_walk_includes(&root, entry, Some(matcher.as_ref()), None)
                && reach.reaches(&served_path(&root, entry.path()))
        })
        .git_ignore(false);
    builder
}

/// What a walk does with one entry below its root, before the ignore files decide.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EntryReach {
    /// The walk enters the folder, or looks at the file.
    Taken,
    /// The folder is the checkout of another worktree, as its `.git` file says.
    LinkedWorktree,
    /// Its name, its kind, or a `[source]` pattern keeps the walk out.
    LeftOut,
}

impl EntryReach {
    /// Applies the hard floor, which holds before `.gitignore` or `[source]` are consulted,
    /// and prunes the folders `matcher` proves excluded.
    ///
    /// `.git`, `.rift`, and `target` are never descended into or indexed - whether the name
    /// resolves to a directory (the ordinary case, pruning the whole subtree) or, unusually,
    /// a file (a `.git` file in a worktree checkout, a stray `.rift` marker) - and a symlink
    /// is never followed or indexed. Excluding a file by this same name matters once an
    /// extensionless candidate can join the text lane on its own: `ProjectPath` refuses any
    /// path starting with `.rift`, so a `.rift` file left unfiltered here would abort the
    /// whole build instead of simply staying invisible.
    fn of(
        path: &Path,
        name: &OsStr,
        kind: Option<fs::FileType>,
        matcher: Option<&PathMatcher>,
    ) -> Self {
        let linked = kind.is_some_and(|kind| kind.is_symlink());
        if linked || rift_core::is_ignored_workspace_name(name) {
            return Self::LeftOut;
        }
        if !kind.is_some_and(|kind| kind.is_dir()) {
            return Self::Taken;
        }
        if matcher.is_some_and(|matcher| matcher.excludes_descendants(path)) {
            return Self::LeftOut;
        }
        if rift_history::Repository::is_linked_worktree(path) {
            return Self::LinkedWorktree;
        }
        Self::Taken
    }
}

/// Applies the hard floor to one absolute event path.
fn hard_floor_includes_path(root: &Path, path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(root) else {
        return false;
    };
    let allowed_names = !relative
        .components()
        .any(|component| rift_core::is_ignored_workspace_name(component.as_os_str()));
    allowed_names && linked_worktree_above(root, path).is_none()
}

/// The first name in the root-relative `path` that the hard floor keeps out.
fn ignored_name(path: &str) -> Option<&str> {
    path.split('/')
        .find(|name| rift_core::is_ignored_workspace_name(OsStr::new(name)))
}

/// The outermost folder below `root` on the way to `path`, `path` included, that is the
/// checkout of another worktree.
fn linked_worktree_above<'a>(root: &Path, path: &'a Path) -> Option<&'a Path> {
    path.ancestors()
        .take_while(|ancestor| *ancestor != root)
        .filter(|ancestor| rift_history::Repository::is_linked_worktree(ancestor))
        .last()
}

/// The path one `ignore` walk failure names, when its cause names one.
fn walk_source_path(error: &ignore::Error) -> Option<PathBuf> {
    match error {
        ignore::Error::WithPath { path, .. } => Some(path.clone()),
        ignore::Error::WithLineNumber { err, .. } | ignore::Error::WithDepth { err, .. } => {
            walk_source_path(err)
        }
        ignore::Error::Loop { child, .. } => Some(child.clone()),
        _ => None,
    }
}

/// One walk step's entry, or `None` for an entry a concurrent removal took below `root`.
///
/// A directory its parent listed and that is gone before the walk opens it is absent from
/// the tree, as a walk started after the removal finds it, so the walk goes on without it.
/// A folder this process has no permission to list is passed over too: a walk that names
/// such folders asks [`denied_below`] first. A missing or closed root, and every other walk
/// failure, still refuses.
fn walked_entry(
    root: &Path,
    entry: Result<DirEntry, ignore::Error>,
) -> Result<Option<DirEntry>, RiftError> {
    match entry {
        Ok(entry) => Ok(Some(entry)),
        Err(error) if removed_below(root, &error) || denied_below(root, &error).is_some() => {
            Ok(None)
        }
        Err(error) => Err(walk_error(root, error)),
    }
}

/// Whether `error` reports a path strictly below `root` that no longer exists.
fn removed_below(root: &Path, error: &ignore::Error) -> bool {
    error.io_error().is_some()
        && walk_source_path(error)
            .is_some_and(|path| path != root && path.starts_with(root) && path_was_removed(&path))
}

/// The path strictly below `root` that is there and that `error` reports as closed to this
/// process.
fn denied_below(root: &Path, error: &ignore::Error) -> Option<PathBuf> {
    let denied = error
        .io_error()
        .is_some_and(|source| source.kind() == std::io::ErrorKind::PermissionDenied);
    walk_source_path(error).filter(|path| {
        denied && path.as_path() != root && path.starts_with(root) && !path_was_removed(path)
    })
}

fn walk_error(root: &Path, error: ignore::Error) -> RiftError {
    let path = walk_source_path(&error).unwrap_or_else(|| root.to_path_buf());
    errors::index::workspace_filesystem()
        .path(&path)
        .source(error)
        .error()
}

fn read_file(
    root: &Path,
    path: &Path,
    provider: &dyn SyntaxProvider,
    limits: WorkspaceIndexLimits,
    workspace_bytes: &mut usize,
) -> Result<IndexedFile, RiftError> {
    let handle = fs::File::open(path).map_err(|error| {
        errors::index::workspace_filesystem()
            .path(path)
            .source(error)
            .error()
    })?;
    let metadata = handle.metadata().map_err(|error| {
        errors::index::workspace_filesystem()
            .path(path)
            .source(error)
            .error()
    })?;
    let bytes = read_file_bytes(handle, path, limits)?;
    let project_path = project_path_below(root, path)?;
    included_file(
        project_path,
        bytes,
        path,
        provider,
        limits,
        workspace_bytes,
        (
            FileIdentity::Stat(FileStat::of(&metadata)),
            metadata_is_executable(&metadata),
        ),
    )
}

/// Reads one cataloged file's syntax facts. A file the provider refuses under one of its
/// bounds is held as text without them.
fn syntax_read(
    file: &TextSourceFile,
    context_path: &Path,
    provider: &dyn SyntaxProvider,
    limits: SyntaxLimits,
) -> Result<IndexRead<IndexedFile>, RiftError> {
    syntax_outcome(
        file,
        indexed_file_from_catalog(file, context_path, provider, limits),
    )
}

/// Reads an edited file as [`syntax_read`] does, through the tree `cache` holds for it.
fn edited_syntax_read(
    file: &TextSourceFile,
    context_path: &Path,
    provider: &dyn SyntaxProvider,
    limits: SyntaxLimits,
    cache: &WorkspaceContentCache,
) -> Result<IndexRead<IndexedFile>, RiftError> {
    let syntax = analyzed(
        cache.analyze_edited(file.syntax_source(), provider, limits),
        context_path,
    );
    syntax_outcome(file, syntax.map(|syntax| indexed_file(file, syntax)))
}

/// A provider's answer, or the warning for a file it refused under one of its bounds.
fn syntax_outcome(
    file: &TextSourceFile,
    indexed: Result<IndexedFile, RiftError>,
) -> Result<IndexRead<IndexedFile>, RiftError> {
    match indexed {
        Ok(indexed) => Ok(IndexRead::Included(indexed)),
        Err(error) => match left_out_file(error, file.path().clone()) {
            Ok(Some(warning)) if warning.holds_text() => Ok(IndexRead::held_unparsed(warning)),
            Ok(Some(warning)) => Ok(IndexRead::left_out(warning)),
            Ok(None) => unreachable!("recognized file refusal always names a warning"),
            Err(error) => error.fail(),
        },
    }
}

pub(crate) fn indexed_file_from_catalog(
    file: &TextSourceFile,
    context_path: &Path,
    provider: &dyn SyntaxProvider,
    limits: SyntaxLimits,
) -> Result<IndexedFile, RiftError> {
    analyze_source(file.syntax_source(), context_path, provider, limits)
        .map(|syntax| indexed_file(file, syntax))
}

fn indexed_file(file: &TextSourceFile, syntax: SyntaxDocument) -> IndexedFile {
    IndexedFile::new(
        file.path().clone(),
        Arc::clone(&file.content),
        file.file_key().clone(),
        file.executable(),
        syntax,
    )
    .with_capture_identity(file.capture_identity)
}

fn analyze_source(
    source: SyntaxSource<'_>,
    context_path: &Path,
    provider: &dyn SyntaxProvider,
    limits: SyntaxLimits,
) -> Result<rift_syntax::SyntaxDocument, RiftError> {
    analyzed(provider.analyze(source, limits), context_path)
}

/// A provider's facts as the index keeps them, or its refusal naming `context_path`.
fn analyzed(
    document: Result<SyntaxDocument, RiftError>,
    context_path: &Path,
) -> Result<SyntaxDocument, RiftError> {
    document
        .map(SyntaxDocument::without_package_bindings)
        .map_err(|error| {
            errors::index::workspace_syntax()
                .path(context_path)
                .cause(error)
                .error()
        })
}

/// Includes one provider-backed file under the workspace bounds.
///
/// The file is keyed by `identity`, the stat its handle reported before the read, so a
/// later change to the file changes its key.
pub(crate) fn included_file(
    project_path: ProjectPath,
    bytes: Vec<u8>,
    context_path: &Path,
    provider: &dyn SyntaxProvider,
    limits: WorkspaceIndexLimits,
    workspace_bytes: &mut usize,
    (identity, executable): (FileIdentity, bool),
) -> Result<IndexedFile, RiftError> {
    if bytes.len() > limits.file_bytes_max {
        return errors::index::workspace_file_too_large()
            .path(context_path)
            .field("source.file_bytes")
            .observed(bytes.len() as u64)
            .maximum(limits.file_bytes_max as u64)
            .fail();
    }
    *workspace_bytes = workspace_bytes.checked_add(bytes.len()).ok_or_else(|| {
        errors::index::workspace_workspace_too_large()
            .path(context_path)
            .field(SOURCE_WORKSPACE_SIZE_FIELD)
            .observed(u64::MAX)
            .maximum(limits.workspace_bytes_max as u64)
            .error()
    })?;
    if *workspace_bytes > limits.workspace_bytes_max {
        return errors::index::workspace_workspace_too_large()
            .path(context_path)
            .field(SOURCE_WORKSPACE_SIZE_FIELD)
            .observed(*workspace_bytes)
            .maximum(limits.workspace_bytes_max)
            .fail();
    }
    let source = source_utf8(bytes, context_path)?;
    let file_key = FileKey::captured(context_path, identity);
    let syntax = analyze_source(
        SyntaxSource {
            path: &project_path,
            text: &source,
            identity: Some(&file_key),
        },
        context_path,
        provider,
        limits.syntax(),
    )?;
    Ok(IndexedFile::new(
        project_path,
        Arc::new(source),
        file_key,
        executable,
        syntax,
    ))
}

#[cfg(test)]
fn read_text_file(
    root: &Path,
    path: &Path,
    limits: WorkspaceIndexLimits,
    workspace_bytes: &mut usize,
) -> Result<TextSourceFile, RiftError> {
    let bytes = fs::read(path).map_err(|error| {
        errors::index::workspace_filesystem()
            .path(path)
            .source(error)
            .error()
    })?;
    let metadata = fs::metadata(path).map_err(|error| {
        errors::index::workspace_filesystem()
            .path(path)
            .source(error)
            .error()
    })?;
    let project_path = project_path_below(root, path)?;
    included_text_file(
        project_path,
        bytes,
        path,
        limits,
        workspace_bytes,
        (
            FileIdentity::Stat(FileStat::of(&metadata)),
            metadata_is_executable(&metadata),
        ),
    )
}

/// Source or text paths one parallel batch of the index build reads.
///
/// A batch is the unit the build reads ahead of its in-order fold. [`bytes_left`] bounds the
/// bytes its workers read before that fold.
const SOURCE_BATCH_FILES: usize = 512;

/// The manifest whose entry paths a workspace observes.
const PACKAGE_MANIFEST: &str = "package.json";

/// The bytes `workspace_bytes_max` leaves beside the `workspace_bytes` already counted.
const fn bytes_left(workspace_bytes: usize, limits: WorkspaceIndexLimits) -> usize {
    limits.workspace_bytes_max().saturating_sub(workspace_bytes)
}

/// Counts one kept file's bytes against `workspace_bytes_max`.
fn count_workspace_bytes(
    workspace_bytes: &mut usize,
    length: usize,
    context_path: &Path,
    limits: WorkspaceIndexLimits,
) -> Result<(), RiftError> {
    let total = workspace_bytes.checked_add(length).ok_or_else(|| {
        errors::index::workspace_workspace_too_large()
            .path(context_path)
            .field(SOURCE_WORKSPACE_SIZE_FIELD)
            .observed(u64::MAX)
            .maximum(limits.workspace_bytes_max() as u64)
            .error()
    })?;
    if total > limits.workspace_bytes_max() {
        return errors::index::workspace_workspace_too_large()
            .path(context_path)
            .field(SOURCE_WORKSPACE_SIZE_FIELD)
            .observed(total)
            .maximum(limits.workspace_bytes_max())
            .fail();
    }
    *workspace_bytes = total;
    Ok(())
}

/// How many source files a build of a commit parses at once: on a pool, half of its workers,
/// so that another read finds a free one. Elsewhere, as in the background, one.
pub(crate) fn source_parsers() -> usize {
    rayon::current_thread_index().map_or(1, |_| (rayon::current_num_threads() / 2).max(1))
}

/// One cataloged source file the build has not parsed yet, with its path and its parser.
pub(crate) type UnparsedSource = (TextSourceFile, PathBuf, &'static dyn SyntaxProvider);

/// One source file read on a pool worker, with its parse outcome kept for the in-order
/// fold: a parse failure is reported only after the file's bytes were counted.
struct ParsedSource {
    text_file: TextSourceFile,
    parsed: Result<IndexRead<Arc<IndexedFile>>, RiftError>,
}

enum ChangedFile {
    Source(ParsedSource),
    Text(TextSourceFile),
    Lockfile(TextSourceFile),
}

impl ChangedFile {
    fn content_bytes(&self) -> usize {
        match self {
            Self::Source(ParsedSource { text_file, .. })
            | Self::Text(text_file)
            | Self::Lockfile(text_file) => text_file.content().len(),
        }
    }
}

impl ParsedSource {
    /// Reads one source file and parses it with the provider that claimed it, or takes the
    /// file `previous` parsed from the same bytes at the same path.
    ///
    /// A read under the identity key `previous` holds the path under shares that file. A
    /// tracked file keeps its blob key while its bytes hold the blob, whichever checkout
    /// or stat it was read under, so a whole scan parses neither a file taken from a base
    /// nor a touched file again.
    fn read(
        root: &Path,
        path: &Path,
        provider: &dyn SyntaxProvider,
        (limits, read): (WorkspaceIndexLimits, &BuildRead),
        previous: Option<&WorkspaceIndex>,
        content_cache: &WorkspaceContentCache,
    ) -> Result<IndexRead<Self>, RiftError> {
        Ok(
            catalog_file_beside(root, path, (limits, read), previous, content_cache)?.map(|file| {
                Self::parse(
                    read.share_with_base(file),
                    path,
                    provider,
                    (limits.syntax(), limits.files_max()),
                    previous,
                    content_cache,
                )
            }),
        )
    }

    fn parse(
        mut text_file: TextSourceFile,
        path: &Path,
        provider: &dyn SyntaxProvider,
        (limits, entries_max): (SyntaxLimits, usize),
        previous: Option<&WorkspaceIndex>,
        cache: &WorkspaceContentCache,
    ) -> Self {
        let file_key = text_file.file_key().clone();
        let identity = text_file.cache_identity();
        let context = (
            limits,
            rift_syntax::syntax_cache_path_mode(provider.language(), text_file.path()),
        );
        let (cached_source, cached_syntax) = identity.as_ref().map_or((None, None), |identity| {
            cache.get(identity, context, provider)
        });
        let from_memory = cached_syntax.is_some() && previous.is_none();
        if let Some(source) = cached_source {
            text_file.content = source;
        }
        let mut parsed_new = false;
        let parsed = if let Some(file) = previous.and_then(|index| index.parsed_as(&text_file)) {
            Ok(IndexRead::Included(file))
        } else if let Some(syntax) = cached_syntax.or_else(|| {
            identity.as_ref().and_then(|identity| {
                cache.restore(
                    identity,
                    (text_file.content(), file_key.clone()),
                    context,
                    provider,
                )
            })
        }) {
            Ok(IndexRead::Included(Arc::new(
                IndexedFile::new_with_shared_syntax(
                    text_file.path().clone(),
                    Arc::clone(&text_file.content),
                    file_key.clone(),
                    text_file.executable(),
                    syntax,
                )
                .with_capture_identity(text_file.capture_identity),
            )))
        } else {
            parsed_new = true;
            // Only a build beside another index follows an edit.
            if previous.is_some() {
                edited_syntax_read(&text_file, path, provider, limits, cache)
            } else {
                syntax_read(&text_file, path, provider, limits)
            }
            .map(|read| read.map(Arc::new))
        };
        let parsed = parsed.map(|read| {
            read.map(|file| {
                let file = cache_indexed_file(
                    file,
                    &mut text_file,
                    identity.as_ref(),
                    provider,
                    context,
                    cache,
                    entries_max,
                );
                if (parsed_new || from_memory)
                    && let Some(identity) = &identity
                {
                    cache.remember(
                        identity,
                        context,
                        provider,
                        file.syntax_facts(),
                        entries_max,
                        from_memory,
                    );
                }
                file
            })
        });
        Self { text_file, parsed }
    }
}

fn cache_indexed_file(
    file: Arc<IndexedFile>,
    text_file: &mut TextSourceFile,
    identity: Option<&FileKey>,
    provider: &dyn SyntaxProvider,
    context: (SyntaxLimits, u8),
    cache: &WorkspaceContentCache,
    entries_max: usize,
) -> Arc<IndexedFile> {
    let Some(identity) = identity else {
        return file;
    };
    let (source, syntax) = cache.insert(
        identity,
        context,
        provider,
        file.source_content(),
        file.syntax_facts(),
        entries_max,
    );
    text_file.content = Arc::clone(&source);
    if Arc::ptr_eq(file.source_content(), &source)
        && Arc::ptr_eq(file.syntax_facts(), &syntax)
        && file.capture_identity() == text_file.capture_identity
    {
        file
    } else {
        Arc::new(
            IndexedFile::new_with_shared_syntax(
                text_file.path().clone(),
                source,
                file.file_key().clone(),
                text_file.executable(),
                syntax,
            )
            .with_capture_identity(text_file.capture_identity),
        )
    }
}

/// Reads one baseline catalog candidate with bounded binary detection, counting it
/// against `workspace_bytes_max`.
fn read_catalog_file(
    root: &Path,
    path: &Path,
    limits: WorkspaceIndexLimits,
    workspace_bytes: &mut usize,
) -> Result<IndexRead<TextSourceFile>, RiftError> {
    let read = catalog_file(root, path, limits, &BuildRead::default(), None)?;
    if let IndexRead::Included(file) = &read {
        count_workspace_bytes(workspace_bytes, file.content().len(), path, limits)?;
    }
    Ok(read)
}

/// Reads one catalog candidate as [`catalog_file`] does. A read under the identity key
/// `previous` holds the path under shares the file `previous` holds. A key that names other
/// bytes in the store of `cache` is replaced by the next one of its stat, so nothing the
/// store derived from those bytes answers for this file.
fn catalog_file_beside(
    root: &Path,
    path: &Path,
    (limits, read): (WorkspaceIndexLimits, &BuildRead),
    previous: Option<&WorkspaceIndex>,
    cache: &WorkspaceContentCache,
) -> Result<IndexRead<TextSourceFile>, RiftError> {
    let file = catalog_file(root, path, limits, read, previous)?;
    Ok(file.map(|file| {
        let mut file = match previous {
            Some(index) => index.reread(file),
            None => file,
        };
        let held = previous.and_then(|index| index.file_key(file.path()));
        if held != Some(file.file_key()) {
            file.file_key = cache.unshared_key(file.file_key.clone(), file.content.as_bytes());
        }
        file
    }))
}

/// Reads one baseline catalog candidate with bounded binary detection, counting no bytes.
///
/// The file is keyed by its identity: the blob the Git index names when the read proves
/// the file clean by its stat, otherwise the stat the read observed.
fn catalog_file(
    root: &Path,
    path: &Path,
    limits: WorkspaceIndexLimits,
    read: &BuildRead,
    previous: Option<&WorkspaceIndex>,
) -> Result<IndexRead<TextSourceFile>, RiftError> {
    let mut handle = match open_capture_file(path) {
        Err(error) if read_denied(&error) => {
            after_catalog_read(path);
            return Ok(IndexRead::left_out(
                WorkspaceIndexWarning::UnreadableSource(project_path_below(root, path)?),
            ));
        }
        handle => handle?,
    };
    let metadata = handle
        .metadata()
        .map_err(|error| capture_io_error(path, error))?;
    if !metadata.is_file() {
        return errors::index::workspace_filesystem()
            .path(path)
            .source(std::io::Error::other("not a regular file"))
            .fail();
    }
    let project_path = project_path_below(root, path)?;
    let previous = previous.filter(|index| index.root() == root);
    let held_record = previous.and_then(|index| index.held_record(&project_path));
    let held = held_record
        .as_ref()
        .and_then(|record| record.read)
        .filter(|record| record.proven)
        .map(|record| record.stat);
    // A watcher names a path, but only a stable read can restore its bytes.
    let restoring = held_record.is_none()
        && previous.is_some_and(|index| index.omitted_while_changing(&project_path));
    if !restoring && let Some(file) = read.take_from_base(&project_path, &handle, &metadata, held) {
        return Ok(IndexRead::Included(file));
    }
    let taken = read.take_bytes(path, metadata.len())?;
    let bytes = read_file_bytes(&mut handle, path, limits)?;
    after_catalog_read(path);
    let before = FileStat::of(&metadata);
    if restoring && crate::capture::rewritten_during_read(path, &handle, before)?.is_some() {
        return Ok(IndexRead::left_out(WorkspaceIndexWarning::Rewritten(
            project_path,
        )));
    }
    let after = handle
        .metadata()
        .map_err(|error| capture_io_error(path, error))?;
    if bytes.len() > limits.file_bytes_max() {
        let error = errors::index::workspace_file_too_large()
            .path(&project_path)
            .field("source.file_bytes")
            .observed(bytes.len())
            .maximum(limits.file_bytes_max())
            .error();
        return Ok(IndexRead::left_out(WorkspaceIndexWarning::FileTooLarge {
            path: project_path,
            error: Arc::new(error),
        }));
    }
    if bytes.contains(&0) {
        return Ok(IndexRead::left_out(WorkspaceIndexWarning::BinarySource(
            project_path,
        )));
    }
    if std::str::from_utf8(&bytes).is_err() {
        let source = std::str::from_utf8(&bytes).expect_err("invalid UTF-8 was detected");
        let error = errors::index::workspace_invalid_source()
            .path(&project_path)
            .source(source)
            .error();
        return Ok(IndexRead::left_out(
            WorkspaceIndexWarning::InvalidUtf8Source {
                path: project_path,
                error: Arc::new(error),
            },
        ));
    }
    // Bytes other than those the publication read under this same stat: neither the
    // stat nor a Git entry it matches names them, as where no status change time shows a
    // same-length rewrite that restored the modification time.
    let rewritten = held_record
        .filter(|record| record.holds(before) && record.bytes != bytes)
        .map(|record| record.rewritten_key(path, before));
    let content = source_utf8(bytes, path)?;
    let record = if rewritten.is_some() {
        ReadRecord::unproven(before)
    } else {
        read.record(&project_path, &handle, before, FileStat::of(&after), held)
    };
    let mut file = TextSourceFile::from_identity(
        path,
        project_path,
        content,
        record.identity,
        metadata_is_executable(&metadata),
        Some(record),
    );
    if let Some(key) = rewritten {
        file.file_key = key;
    }
    taken.keep();
    Ok(IndexRead::Included(file))
}

#[cfg(unix)]
pub(crate) fn metadata_is_executable(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;

    metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
pub(crate) fn metadata_is_executable(_metadata: &fs::Metadata) -> bool {
    false
}

/// Reads at most one byte beyond the file bound, so callers can classify an oversized
/// file without reading its remaining bytes. Capture, catalog, and syntax reads share it.
pub(crate) fn read_file_bytes(
    reader: impl std::io::Read,
    path: &Path,
    limits: WorkspaceIndexLimits,
) -> Result<Vec<u8>, RiftError> {
    read_bytes(reader, path, limits.file_bytes_max())
}

/// Reads at most one byte beyond `maximum`.
fn read_bytes(
    reader: impl std::io::Read,
    path: &Path,
    maximum: usize,
) -> Result<Vec<u8>, RiftError> {
    let mut bytes = Vec::new();
    reader
        .take(maximum.saturating_add(1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| capture_io_error(path, error))?;
    Ok(bytes)
}

/// Includes one UTF-8 file in the baseline content catalog.
///
/// `identity` names the bytes without a read, such as the blob a Git tree entry records.
pub(crate) fn included_text_file(
    project_path: ProjectPath,
    bytes: Vec<u8>,
    context_path: &Path,
    limits: WorkspaceIndexLimits,
    workspace_bytes: &mut usize,
    (identity, executable): (FileIdentity, bool),
) -> Result<TextSourceFile, RiftError> {
    count_workspace_bytes(workspace_bytes, bytes.len(), context_path, limits)?;
    let content = source_utf8(bytes, context_path)?;
    Ok(TextSourceFile::from_identity(
        context_path,
        project_path,
        content,
        identity,
        executable,
        None,
    ))
}

/// Decides whether bytes read for one claimed file are valid UTF-8 source: the single
/// classification source discovery's request-time capture, index construction, and every
/// direct file read share. Invalid bytes refuse; the caller decides whether that refusal
/// fails its own operation outright (a single-file read) or is instead treated as an
/// omission (a whole-workspace build or capture).
fn source_utf8(bytes: Vec<u8>, context_path: &Path) -> Result<String, RiftError> {
    // A read grows its buffer geometrically. Keep only the bytes the file used.
    let bytes = if bytes.capacity() == bytes.len() {
        bytes
    } else {
        bytes.as_slice().to_vec()
    };
    String::from_utf8(bytes).map_err(|error| {
        errors::index::workspace_invalid_source()
            .path(context_path)
            .source(error)
            .error()
    })
}

/// The project-relative address of `absolute`, which the caller has already proven lies
/// below `root`. Every direct filesystem read into the index shares this conversion, so a
/// discovered path and a path recovered after a skipped read resolve to the same
/// [`ProjectPath`].
fn project_path_below(root: &Path, absolute: &Path) -> Result<ProjectPath, RiftError> {
    let relative = absolute.strip_prefix(root).map_err(|error| {
        errors::index::workspace_invalid_path()
            .path(absolute)
            .source(error)
            .error()
    })?;
    relative_path(relative)
}

/// The [`ProjectPath`] one path relative to the workspace root spells, its components joined
/// with `/` on every platform.
///
/// # Errors
///
/// Returns [`RiftError`] when a component is not UTF-8 or the joined spelling is not
/// a valid project path.
pub fn relative_path(path: &Path) -> Result<ProjectPath, RiftError> {
    let value = path
        .components()
        .map(|component| component.as_os_str().to_str())
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| errors::index::workspace_invalid_path().path(path).error())?
        .join("/");
    ProjectPath::new(value).map_err(|error| {
        errors::index::workspace_invalid_path()
            .path(path)
            .cause(error)
            .error()
    })
}

/// The match one declaration's original names reach against the query.
///
/// The classing itself lives in `rift-ranking`, so the global API client checks a
/// package hit's class under the same rule this index orders by.
fn symbol_rank(symbol: &SyntaxSymbol, matcher: &IdentifierMatcher<'_>) -> Option<IdentifierMatch> {
    matcher.matches(&symbol.name, &symbol.qualified_name)
}

/// One declaration's ranking identity: the same `SymbolAddress` a read answers with, so a
/// ranked identity and a read address are one value.
#[must_use]
pub fn declaration_identity(matched: SymbolMatch<'_>) -> DocumentIdentity {
    let identity = matched.symbol.provider_address(
        &matched.file.syntax().language().identity_segment(),
        matched.file.path().as_str(),
    );
    DocumentIdentity::new(identity).unwrap_or_else(|error| {
        unreachable!("a declaration's rift identity must be non-empty: error={error}")
    })
}

/// Declarations one task derives documents for. Most files hold fewer and stay one task.
const SYMBOLS_PER_TASK: usize = 1024;

/// Appends the document of every declaration of `file`, in the order the file states them.
/// A file with many declarations is derived in parts across the Rayon pool of the caller.
fn push_symbol_documents(
    documents: &mut Vec<IndexDocument>,
    file: &IndexedFile,
    left_out: &mut LeftOut,
) {
    let segment = file.syntax().language().identity_segment();
    let symbols = file.syntax().symbols();
    if symbols.len() <= SYMBOLS_PER_TASK {
        documents.extend(
            symbols
                .iter()
                .filter_map(|symbol| symbol_document(file, &segment, symbol, left_out)),
        );
        return;
    }
    let parts = symbols
        .par_chunks(SYMBOLS_PER_TASK)
        .map(|symbols| {
            let mut left_out = LeftOut::default();
            let documents = symbols
                .iter()
                .filter_map(|symbol| symbol_document(file, &segment, symbol, &mut left_out))
                .collect::<Vec<_>>();
            (documents, left_out)
        })
        .collect::<Vec<_>>();
    for (part, refused) in parts {
        documents.extend(part);
        left_out.join(refused);
    }
}

/// One index document for a physical declaration. The provider key resolves a lexical
/// hit to the declaration before the read service looks up its symbol FQDN.
///
/// Every field a provider published lands in its own column. A provider that publishes
/// no signature leaves that field absent. The declaration's source stays out: it is a
/// range of its file's text, which the file's own document stores and indexes once, and
/// a query word only its body holds reaches it through that file row.
fn symbol_document(
    file: &IndexedFile,
    language_segment: &str,
    symbol: &SyntaxSymbol,
    left_out: &mut LeftOut,
) -> Option<IndexDocument> {
    let identity = symbol.provider_address(language_segment, file.path().as_str());
    document(
        identity,
        file.path(),
        DocumentKind::Symbol,
        declaration_fields(symbol),
        left_out,
    )
}

/// The searchable fields one declaration fills: equal bytes produce equal fields and one
/// file identity.
#[must_use]
pub(crate) fn declaration_fields(symbol: &SyntaxSymbol) -> DocumentFields {
    let containers = symbol.container.iter().map(String::as_str);
    let terms = identifier_terms(
        [symbol.name.as_str(), symbol.qualified_name.as_str()]
            .into_iter()
            .chain(containers),
    );
    DocumentFields::empty()
        .with(SearchableField::Name, symbol.name.clone())
        .with(
            SearchableField::QualifiedName,
            symbol.qualified_name.clone(),
        )
        .with(SearchableField::IdentifierTerms, terms)
        .with(SearchableField::Signature, rendered_signatures(symbol))
        .with(
            SearchableField::Documentation,
            attached_documentation(symbol),
        )
}

/// The declaration's rendered signatures, one per line.
///
/// A declaration the grammar marks callable in several forms renders each of them, so a
/// caller searching for a parameter name reaches the form that declares it.
fn rendered_signatures(symbol: &SyntaxSymbol) -> String {
    symbol
        .signatures
        .iter()
        .map(|signature| signature.display.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The doc comments the grammar attached, one per line, comment syntax already stripped.
fn attached_documentation(symbol: &SyntaxSymbol) -> String {
    symbol
        .documentation
        .iter()
        .map(|documentation| documentation.text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Assembles one project document, or leaves it out when its address runs past what the
/// document shape accepts.
///
/// Percent-encoding can widen a path or a qualified name past the wire's own address
/// ceiling, so this is reachable from a legal workspace rather than a programmer error.
/// The file keeps answering `symbols` and identifier search; only its place in the
/// searchable corpus is absent, and the log says which path lost it.
pub(crate) fn document(
    identity: String,
    path: &ProjectPath,
    kind: DocumentKind,
    fields: DocumentFields,
    left_out: &mut LeftOut,
) -> Option<IndexDocument> {
    let built = DocumentIdentity::new(identity).map(|identity| {
        IndexDocument::new(
            identity,
            DocumentLocation::Project(path.clone()),
            kind,
            fields,
        )
    });
    match built {
        Ok(document) => Some(document),
        Err(error) => {
            left_out.record(path, &error);
            None
        }
    }
}

/// What one publication pass left out of the searchable corpus.
///
/// The pass counts rather than records each refusal: a workspace whose paths all
/// breach the ceiling would otherwise write one record per declaration and evict
/// everything else the pass recorded from the bounded log store.
#[derive(Debug, Default)]
pub(crate) struct LeftOut {
    count: usize,
    first: Option<(String, String)>,
}

impl LeftOut {
    /// Counts one refusal, keeping the first path and violation for the record.
    pub(crate) fn record(&mut self, path: &ProjectPath, error: &RiftError) {
        self.count += 1;
        if self.first.is_none() {
            self.first = Some((path.as_str().to_owned(), error.to_string()));
        }
    }

    /// Takes in the refusals of the part of the pass that follows this one.
    fn join(&mut self, next: Self) {
        self.count += next.count;
        if self.first.is_none() {
            self.first = next.first;
        }
    }

    /// Raises one record for the whole pass, or none when the pass left nothing
    /// out.
    fn report(&self) {
        let Some((path, error)) = self.first.as_ref() else {
            return;
        };
        rift_tracing::warn!(
            component = "index",
            operation = "index.build",
            left_out = self.count,
            path = path.as_str(),
            error = error.as_str(),
            "declarations left out of the search index: an address or a field runs past \
             the document shape; the count is this pass's total and the path is the first \
             of them, and every file still answers symbols and identifier search"
        );
    }
}

/// The final segment of `path`, including its extension, when it has one.
///
/// A file document's `name` is the file name a caller would type, extension and all, so
/// `vision.mdx` reaches its file. The host-absolute root never enters it: two clones of
/// one tree publish the same name.
pub(crate) fn file_name(path: &ProjectPath) -> Option<String> {
    Path::new(path.as_str())
        .file_name()
        .and_then(OsStr::to_str)
        .map(str::to_owned)
}

fn is_notebook_path(path: &ProjectPath) -> bool {
    Path::new(path.as_str()).extension().and_then(OsStr::to_str) == Some("ipynb")
}

/// Whether `content_bytes` bytes of text-file content exceed `chunk_bytes_max`, the bound
/// past which [`WorkspaceIndex::lexical_units`] chunks the file instead of publishing it
/// whole.
fn exceeds_chunk_bound(content_bytes: usize, chunk_bytes_max: u64) -> bool {
    u64::try_from(content_bytes).unwrap_or(u64::MAX) > chunk_bytes_max
}

/// Whether `content` holds a line, its ending included, longer than `chunk_bytes_max`: the
/// line the chunking kernel cuts at a character boundary rather than keeping whole. A
/// shorter text holds no such line, so only a text past the bound is read.
fn holds_line_past(content: &str, chunk_bytes_max: usize) -> bool {
    content.len() > chunk_bytes_max
        && rift_core::line::lines_inclusive(content).any(|line| line.len() > chunk_bytes_max)
}

/// Widens an already-accepted `[search.text].max_chunk` bound (1kb to 16mb) into the `usize`
/// domain the chunking kernel indexes with.
fn checked_chunk_bytes_max(chunk_bytes_max: u64) -> usize {
    usize::try_from(chunk_bytes_max).unwrap_or_else(|_| {
        unreachable!(
            "an accepted max_chunk bound must fit usize on supported platforms: \
             chunk_bytes_max={chunk_bytes_max}"
        )
    })
}

/// Appends one text file's documents to `documents`: one whole document within
/// `chunk_bytes_max`, one per chunk otherwise, every chunk sharing the file's real path
/// and its file name so a hit still maps back to the file it came from. Each document
/// records where its text starts in the file, so a position inside a chunk maps back to
/// the file without chunking it again.
fn push_text_documents(
    documents: &mut Vec<IndexDocument>,
    file: &TextSourceFile,
    chunk_bytes_max: u64,
    left_out: &mut LeftOut,
) {
    let name = file_name(file.path());
    if !exceeds_chunk_bound(file.content().len(), chunk_bytes_max) {
        documents.extend(
            text_document(
                file.path().as_str().to_owned(),
                file,
                name.as_deref(),
                file.content(),
                left_out,
            )
            .map(|document| document.at_byte_offset(0)),
        );
        return;
    }
    let chunks = text_chunks(file.content(), checked_chunk_bytes_max(chunk_bytes_max));
    let mut previous_offset: Option<u64> = None;
    for (index, chunk) in chunks.iter().enumerate() {
        if let Some(previous) = previous_offset {
            let current = chunk.byte_offset();
            let path = file.path().as_str();
            assert!(
                current > previous,
                "chunk offsets must increase: previous={previous}, current={current}, path={path}"
            );
        }
        previous_offset = Some(chunk.byte_offset());
        let identity = DocumentIdentity::for_file_part(file.path(), index).into_inner();
        documents.extend(
            text_document(identity, file, name.as_deref(), chunk.content(), left_out)
                .map(|document| document.at_byte_offset(chunk.byte_offset())),
        );
    }
}

/// Constructs one text-file document: its file name in `name`, its derived terms beside
/// it, and its text in `file_content`. A text file declares nothing, so the declaration
/// fields stay absent.
fn text_document(
    identity: String,
    file: &TextSourceFile,
    name: Option<&str>,
    content: &str,
    left_out: &mut LeftOut,
) -> Option<IndexDocument> {
    let terms = name.map_or_else(String::new, |name| identifier_terms([name]));
    let fields = DocumentFields::empty()
        .with_optional(SearchableField::Name, name)
        .with(SearchableField::IdentifierTerms, terms)
        .with(SearchableField::FileContent, content);
    document(
        identity,
        file.path(),
        DocumentKind::TextFile,
        fields,
        left_out,
    )
}

#[cfg(test)]
mod tests {
    use rift_core::constants::WORKSPACE_DIRECTORY_DEPTH_MAX_DEFAULT;
    use std::fmt::Write as _;

    use super::*;
    use rift_core::declaration_address;
    use rift_protocol::identity::SymbolPath;
    use rift_ranking::IdentifierMatchClass;
    use rift_syntax::SyntaxDocument;
    use rift_syntax::{RustSyntaxProvider, SyntaxLimits};

    fn error_path(error: &RiftError) -> Option<PathBuf> {
        error
            .context()
            .find_map(|(key, value)| (key == "path").then(|| PathBuf::from(value)))
    }

    fn warning_matches(
        warning: &WorkspaceIndexWarning,
        path: &ProjectPath,
        slug: ErrorSlug,
    ) -> bool {
        let (warning_path, error) = match warning {
            WorkspaceIndexWarning::InvalidUtf8Source { path, error }
            | WorkspaceIndexWarning::FileTooLarge { path, error }
            | WorkspaceIndexWarning::SyntaxTooLarge { path, error }
            | WorkspaceIndexWarning::Contribution { path, error } => (path, error),
            WorkspaceIndexWarning::Rewritten(_)
            | WorkspaceIndexWarning::BinarySource(_)
            | WorkspaceIndexWarning::UnreadableSource(_)
            | WorkspaceIndexWarning::UnreadableFolder(_)
            | WorkspaceIndexWarning::FrameworkContextUnresolved { .. } => return false,
        };
        warning_path == path
            && (error.slug() == slug
                || source_rift_error(error).is_some_and(|source| source.slug() == slug))
    }

    fn limit_evidence(error: &RiftError) -> Option<(String, u64, u64)> {
        let mut field = None;
        let mut observed = None;
        let mut maximum = None;
        for (key, value) in error.context() {
            match key {
                "field" => field = Some(value),
                "observed" => observed = value.parse().ok(),
                "maximum" => maximum = value.parse().ok(),
                _ => {}
            }
        }
        Some((field?, observed?, maximum?))
    }

    #[test]
    fn rust_candidate_sources_keep_exact_ranges_and_independent_declarations() {
        let fixture = tempfile::tempdir().expect("workspace");
        let root = fixture.path();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname='beacon'\nversion='1.0.0'\n",
        )
        .expect("manifest");
        fs::create_dir(root.join("src")).expect("source directory");
        fs::write(root.join("src/lib.rs"), "pub mod sibling; pub fn caller() -> u8 { sibling::callee() } pub fn ambiguous() {} pub fn ambiguous() {}").expect("library source");
        fs::write(root.join("src/sibling.rs"), "pub fn callee() -> u8 { 1 }")
            .expect("sibling source");
        let index = indexed(root, &TextFileInclusion::default());
        let caller =
            rift_protocol::identity::SymbolAddress::parse("rift://symbol/rust/beacon#caller")
                .expect("caller identity");
        let sources = |name: &str| {
            let request: rift_protocol::symbol_read::SymbolCandidatesParams =
                serde_json::from_value(serde_json::json!({
                    "fqdn": format!("rift://symbol/rust/beacon#{name}")
                }))
                .expect("candidate request");
            let rift_protocol::symbol_read::SymbolCandidatesResult { candidates, .. } = index
                .symbol_candidates(&request)
                .expect("candidate catalog")
                .read(&request)
                .expect("candidate page");
            candidates
                .into_iter()
                .flat_map(|candidate| candidate.sources)
                .collect::<Vec<_>>()
        };
        let selected = sources("caller");
        assert_eq!(selected.len(), 1);
        assert_eq!(
            selected[0].uri.target(),
            &rift_protocol::identity::SourceTarget::Path("src/lib.rs".into())
        );
        let range = selected[0].uri.range().expect("candidate source range");
        let text = fs::read_to_string(root.join("src/lib.rs")).expect("source bytes");
        assert_eq!(
            &text[usize::try_from(range.start).expect("source start")
                ..usize::try_from(range.end).expect("source end")],
            "pub fn caller() -> u8 { sibling::callee() }"
        );
        assert_eq!(sources("ambiguous").len(), 2);
        assert!(
            crate::test_occurrences::owned_occurrences(&index)
                .iter()
                .any(|row| { crate::test_occurrences::owner(row) == &caller })
        );
    }

    #[test]
    fn canonical_binding_pages_keep_original_order_and_total() {
        let root = tempfile::tempdir().expect("workspace");
        fs::write(
            root.path().join("package.json"),
            r#"{"name":"beacon","version":"1.0.0","main":"index.js","types":"index.d.ts"}"#,
        )
        .expect("captured package metadata");
        fs::write(
            root.path().join("index.js"),
            "/** Implementation. */\nexport function open(path) {}\n",
        )
        .expect("implementation");
        fs::write(root.path().join("index.d.ts"),
            "/** First overload. */\nexport declare function open(path: string): void;\n/** Second overload. */\nexport declare function open(path: number): void;\n")
            .expect("original overload declarations");
        let index = WorkspaceIndex::build(
            root.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("captured index");
        let matched = index.symbols("open").expect("physical declarations");
        let object = index
            .assembled_symbol(matched[0])
            .expect("canonical object");
        let identity = object.identity().expect("established identity");
        let all = index
            .symbols_by_identity(identity, 10)
            .expect("all bindings");
        assert_eq!(all.len(), 3);
        assert_eq!(object.facts().signatures_slice().len(), 3);
        assert_eq!(object.facts().documentation_blocks().len(), 3);
        for (offset, expected) in all.iter().enumerate() {
            let (page, total) = index
                .symbols_by_identity_page(identity, offset, 1)
                .expect("one immutable binding");
            assert_eq!(total, 3);
            assert_eq!(page.len(), 1);
            assert_eq!(page[0].file.path(), expected.file.path());
            assert_eq!(page[0].symbol.item_range, expected.symbol.item_range);
            assert_eq!(page[0].symbol.signatures, expected.symbol.signatures);
            assert_eq!(
                index
                    .assembled_symbol(page[0])
                    .expect("same logical object")
                    .identity(),
                Some(identity)
            );
        }
        for offset in [3, usize::MAX] {
            let (page, total) = index
                .symbols_by_identity_page(identity, offset, 1)
                .expect("past final binding");
            assert_eq!(total, 3);
            assert!(page.is_empty());
        }
        assert!(index.symbols_by_identity_page(identity, 0, 0).is_err());
    }

    /// Commits every one of `files` below `root` with modification times a minute back, so
    /// the Git index written after them is never racy and each clean file names its blob.
    pub(super) fn commit_settled(root: &Path, files: &[PathBuf]) {
        rift_history::fixture::init(root);
        rift_history::fixture::commit_settled(root, "settled", files);
    }

    /// Clean workspaces sharing `source` as a committed blob, and one holding another source.
    fn shared_cache_roots(source: &str) -> [tempfile::TempDir; 4] {
        let roots = [(); 4].map(|()| tempfile::tempdir().expect("workspace"));
        for (root, file, text) in [
            (&roots[0], "src/first.rs", source),
            (&roots[1], "lib/second.rs", source),
            (&roots[2], "other/changed.rs", source),
            (&roots[3], "next/final.rs", "pub fn lantern() {}\n"),
        ] {
            let path = root.path().join(file);
            fs::create_dir_all(path.parent().expect("source directory")).expect("directory");
            fs::write(&path, text).expect("fixture source");
        }
        commit_settled(roots[0].path(), &[roots[0].path().join("src/first.rs")]);
        commit_settled(roots[1].path(), &[roots[1].path().join("lib/second.rs")]);
        commit_settled(roots[2].path(), &[roots[2].path().join("other/changed.rs")]);
        commit_settled(roots[3].path(), &[roots[3].path().join("next/final.rs")]);
        roots
    }

    /// Clean tracked files share content and syntax facts through their blob id, whichever
    /// worktree holds them.
    #[test]
    fn shared_content_cache_reuses_facts_and_releases_them_after_workspace_drop() {
        let source = "pub fn beacon() {}\n";
        let [first_root, second_root, changed_root, final_root] = shared_cache_roots(source);

        let cache = WorkspaceContentCache::default();
        let visibility = SourceVisibility::default();
        let text = TextFileInclusion::default();
        let languages = LanguageFileSelections::default();
        let limits = WorkspaceIndexLimits::default();
        let build = |root: &Path, limits, cache: &WorkspaceContentCache| {
            WorkspaceIndex::build_with_languages_cancellable_and_cache(
                root,
                limits,
                &visibility,
                &text,
                &languages,
                cache,
                &|| false,
            )
            .expect("workspace builds")
        };

        let first = build(first_root.path(), limits, &cache);
        let first_path = ProjectPath::new("src/first.rs").expect("first project path");
        let first_file = first.file(&first_path).expect("first indexed file");
        let source_weak = Arc::downgrade(first_file.source_content());
        let syntax_weak = Arc::downgrade(first_file.syntax_facts());

        let second = build(second_root.path(), limits, &cache);
        let second_path = ProjectPath::new("lib/second.rs").expect("second project path");
        let second_file = second.file(&second_path).expect("second indexed file");
        assert!(Arc::ptr_eq(
            first_file.source_content(),
            second_file.source_content()
        ));
        assert!(Arc::ptr_eq(
            first_file.syntax_facts(),
            second_file.syntax_facts()
        ));
        assert_eq!(first_file.path().as_str(), "src/first.rs");
        assert_eq!(second_file.path().as_str(), "lib/second.rs");
        assert_eq!(first_file.syntax().symbols()[0].name, "beacon");
        assert_eq!(first_file.source(), source);

        let syntax = limits.syntax();
        let changed_syntax = SyntaxLimits::new(
            syntax.source_bytes_max() - 1,
            syntax.syntax_elements_max(),
            syntax.syntax_depth_max(),
        )
        .expect("changed syntax bound");
        let changed_limits = limits.with_syntax(changed_syntax);
        let changed = build(changed_root.path(), changed_limits, &cache);
        let changed_path = ProjectPath::new("other/changed.rs").expect("changed project path");
        let changed_file = changed.file(&changed_path).expect("changed indexed file");
        assert!(!Arc::ptr_eq(
            first_file.source_content(),
            changed_file.source_content()
        ));
        assert!(!Arc::ptr_eq(
            first_file.syntax_facts(),
            changed_file.syntax_facts()
        ));
        assert_eq!(first_file.syntax().symbols()[0].name, "beacon");

        drop(first);
        drop(second);
        drop(changed);
        assert!(source_weak.upgrade().is_none());
        assert!(syntax_weak.upgrade().is_none());
        assert_eq!(cache.entry_count(), 2);

        let final_limits = WorkspaceIndexLimits::new(
            1,
            limits.file_bytes_max(),
            limits.workspace_bytes_max(),
            limits.directory_depth_max(),
        )
        .expect("one-file bound");
        let final_index = build(final_root.path(), final_limits, &cache);
        assert_eq!(cache.entry_count(), 1);
        assert_eq!(
            final_index
                .files()
                .next()
                .expect("final indexed file")
                .syntax()
                .symbols()[0]
                .name,
            "lantern"
        );
    }

    #[test]
    fn a_pass_counts_invalid_document_identities_and_keeps_the_first_refusal() {
        let mut left_out = LeftOut::default();
        for name in ["first", "second", "third"] {
            let path = ProjectPath::new(format!("src/{name}.rs")).expect("legal path");
            assert!(
                document(
                    String::new(),
                    &path,
                    DocumentKind::Symbol,
                    DocumentFields::empty().with(SearchableField::Name, name),
                    &mut left_out
                )
                .is_none()
            );
        }
        assert_eq!(left_out.count, 3);
        let (path, _) = left_out.first.as_ref().expect("first refusal");
        assert_eq!(path, "src/first.rs");
        left_out.report();
    }

    /// The project path one derived document is addressed by. Every document this
    /// index derives is a project document, so the package arm is unreachable here.
    fn document_path(document: &IndexDocument) -> &ProjectPath {
        match document.location() {
            DocumentLocation::Project(path) => path,
            DocumentLocation::Unit(unit) => {
                unreachable!("this index derives project documents alone: unit={unit}")
            }
        }
    }
    #[cfg(unix)]
    use std::os::unix::fs as unix_fs;

    fn fixture() -> tempfile::TempDir {
        let directory = tempfile::tempdir().expect("temporary workspace");
        fs::create_dir_all(directory.path().join("src")).expect("fixture directory");
        fs::write(
            directory.path().join("src/lib.rs"),
            "pub struct Rift;\nimpl Rift { pub fn update() {} }\n",
        )
        .expect("fixture source");
        fs::write(directory.path().join("README.txt"), "ignored").expect("fixture prose");
        directory
    }

    fn prepared_fixture() -> (tempfile::TempDir, WorkspaceIndexPreparation, usize) {
        let directory = tempfile::tempdir().expect("temporary workspace");
        for file in 0..SOURCE_BATCH_FILES {
            fs::write(
                directory.path().join(format!("file-{file:04}.txt")),
                format!("file {file}\n"),
            )
            .expect("fixture file");
        }
        fs::create_dir_all(directory.path().join("src")).expect("source directory");
        fs::write(
            directory.path().join("src/lib.rs"),
            "pub fn prepared_source() {}\n",
        )
        .expect("source fixture");
        fs::write(directory.path().join("Cargo.lock"), "version = 4\n").expect("lockfile fixture");
        let limits = WorkspaceIndexLimits::default();
        let visibility = SourceVisibility::default();
        let text_inclusion = TextFileInclusion::default();
        let languages = LanguageFileSelections::default();
        let mut preparation =
            WorkspaceIndexPreparation::new(directory.path(), limits, &text_inclusion, &languages)
                .expect("preparation configuration");
        let total = preparation
            .discover(&visibility, &|| false)
            .expect("selected paths");
        (directory, preparation, total)
    }

    #[test]
    fn captured_source_keeps_just_its_utf8_bytes() {
        let bytes = b"a short line";
        let mut buffer = Vec::with_capacity(4096);
        buffer.extend_from_slice(bytes);
        let source = super::source_utf8(buffer, std::path::Path::new("lib.rs")).expect("text");
        assert_eq!(source.as_bytes(), bytes);
        assert_eq!(source.capacity(), source.len());
    }

    #[test]
    fn live_progress_counts_found_files_then_each_prepared_file() {
        let (directory, mut preparation, total) = prepared_fixture();
        let root = canonical_root(directory.path()).expect("root");
        let language = WorkspaceLanguagePolicy::build(
            &root,
            &LanguageFileSelections::default(),
            &TextFileInclusion::default(),
        )
        .expect("language policy");
        let found = PreparationProgress::default();
        discover_counted(
            &root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &Arc::new(language),
            &WorkspacePathRules::default(),
            &found,
            &|| false,
        )
        .expect("selected paths");
        assert_eq!(found.files(), total);
        let progress = preparation.progress();
        assert_eq!(progress.files(), 0, "preparation counts anew");
        assert_eq!((progress.symbols(), progress.edges()), (None, None));
        for target in [100, 300, SOURCE_BATCH_FILES + 1, total] {
            let index = preparation.advance_to(target, &|| false).expect("prepared");
            assert_eq!(progress.files(), target);
            let symbols = u64::try_from(index.own_graph().record_count()).expect("count");
            let edges = u64::try_from(index.static_uses().count()).expect("count");
            assert!(symbols > 0);
            assert_eq!(progress.symbols(), Some(symbols), "true counts at {target}");
            assert_eq!(progress.edges(), Some(edges), "true counts at {target}");
            assert!(
                index.counts_prepared(),
                "reuse the file counts after reporting progress"
            );
        }
    }

    #[test]
    fn a_parsed_batch_adds_its_symbols_before_assembly() {
        let (_directory, preparation, _) = prepared_fixture();
        let source = preparation
            .discovered
            .as_ref()
            .expect("discovered")
            .source
            .first()
            .cloned()
            .expect("the fixture source");
        let progress = PreparationProgress::default();
        let mut contents = IndexContents::default();
        let mut bytes = 0;
        contents
            .hold_parsed_sources_progress(
                &preparation.root,
                std::slice::from_ref(&source),
                (preparation.limits, &BuildRead::default()),
                &mut bytes,
                None,
                &WorkspaceContentCache::default(),
                (&progress, &|| false),
            )
            .expect("parsed batch");
        assert_eq!(progress.files(), 1);
        assert_eq!(progress.symbols(), Some(1), "the batch's syntax symbols");
        assert_eq!(progress.edges(), None, "edges wait for assembly");
    }

    /// Two sources discovered by a preparation; `moving.rs` is the one the tests rewrite.
    fn moving_file_fixture() -> (tempfile::TempDir, WorkspaceIndexPreparation, usize) {
        let directory = tempfile::tempdir().expect("temporary workspace");
        fs::write(directory.path().join("lib.rs"), "pub struct Beacon;\n").expect("held source");
        fs::write(directory.path().join("moving.rs"), "pub fn moving() {}\n")
            .expect("moving source");
        let mut preparation = WorkspaceIndexPreparation::new(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &TextFileInclusion::default(),
            &LanguageFileSelections::default(),
        )
        .expect("preparation configuration");
        let total = preparation
            .discover(&SourceVisibility::default(), &|| false)
            .expect("selected paths");
        (directory, preparation, total)
    }

    /// Rewrites `path` once under its next index read.
    fn rewrite_under_the_next_index_read(path: &Path) {
        let rewritten = path.to_path_buf();
        crate::capture::on_catalog_read(
            path,
            Box::new(move || {
                fs::write(&rewritten, "pub fn rewritten_under_the_read() {}\n")
                    .expect("rewrite under the read");
            }),
        );
    }

    #[test]
    fn steady_writer_watcher_and_rescan_restore_only_a_stable_read() {
        check_restoration(false);
    }

    #[test]
    fn steady_writer_watcher_and_rescan_reject_regular_replacements() {
        check_restoration(true);
    }

    fn check_restoration(replace: bool) {
        for whole in [false, true] {
            let (directory, mut preparation, total) = moving_file_fixture();
            let index = preparation.advance_to(total, &|| false).expect("prepared");
            let path = ProjectPath::new("moving.rs").expect("path");
            let mut omitted = crate::PathChanges::default();
            omitted.omit_rewritten(path.clone());
            let index = index
                .rebuilt_cancellable(&omitted, &|| false)
                .expect("omitted");
            let mut changed = crate::PathChanges::default();
            changed.record(path.clone(), crate::PathChange::Added);
            let read = |index: &super::WorkspaceIndex| {
                if whole {
                    index.rescanned(&SourceVisibility::default())
                } else {
                    index.rebuilt_cancellable(&changed, &|| false)
                }
                .expect("watcher rebuild")
            };
            let moving = directory.path().join("moving.rs");
            let mut current = index;
            for round in 0..2 {
                let target = moving.clone();
                crate::on_catalog_read(
                    &moving,
                    Box::new(move || {
                        let bytes = format!("pub fn saved_{round}() {{}}\n");
                        if replace {
                            let next = target.with_extension("tmp");
                            fs::write(&next, bytes).expect("replacement");
                            fs::rename(&target, target.with_extension(format!("old{round}")))
                                .expect("move regular file");
                            fs::rename(next, target).expect("replace regular file");
                        } else {
                            fs::write(target, bytes).expect("edit");
                        }
                    }),
                );
                current = read(&current);
                assert!(
                    matches!(
                        current.record(&path),
                        Some(crate::FileRecord::LeftOut(
                            super::WorkspaceIndexWarning::Rewritten(_)
                        ))
                    ),
                    "whole={whole}, replace={replace}, round={round}"
                );
            }
            let recovered = read(&current);
            assert_eq!(
                recovered.file(&path).expect("stable source").source(),
                "pub fn saved_1() {}\n"
            );
        }
    }

    #[test]
    fn preparation_startup_read_accepts_a_file_rewritten_under_it() {
        let (directory, mut preparation, total) = moving_file_fixture();
        let moving = directory.path().join("moving.rs");
        rewrite_under_the_next_index_read(&moving);

        let index = preparation
            .advance_to(total, &|| false)
            .expect("a rewritten file does not refuse the startup read");

        assert_eq!(
            fs::read_to_string(&moving).expect("moving source"),
            "pub fn rewritten_under_the_read() {}\n",
            "the read ran the hook"
        );
        assert!(
            index
                .file(&ProjectPath::new("moving.rs").expect("path"))
                .is_some()
        );
        assert_eq!(preparation.prepared(), total);
        assert!(preparation.pending_paths().expect("paths").is_empty());
    }

    #[test]
    fn preparation_rebuild_accepts_a_file_rewritten_under_it() {
        let (directory, mut preparation, total) = moving_file_fixture();
        let moving = directory.path().join("moving.rs");
        let index = preparation
            .advance_to(total, &|| false)
            .expect("complete index");
        fs::write(&moving, "pub fn moved() {}\npub fn again() {}\n").expect("stable rewrite");
        let (captured, _) = preparation
            .capture_prepared_paths(&index, &unverified_status_change_time(), &|| false)
            .expect("capture of a stable tree");
        let changes = captured.into_changes();
        assert_eq!(changes.len(), 1);
        rewrite_under_the_next_index_read(&moving);

        let rebuilt = index
            .rebuilt_cancellable(&changes, &|| false)
            .expect("a rewritten file does not refuse the rebuild");

        assert_eq!(
            fs::read_to_string(&moving).expect("moving source"),
            "pub fn rewritten_under_the_read() {}\n",
            "the read ran the hook"
        );
        assert!(
            rebuilt
                .file(&ProjectPath::new("moving.rs").expect("path"))
                .is_some()
        );
        assert!(preparation.pending_paths().expect("paths").is_empty());
    }

    #[test]
    fn preparation_capture_leaves_a_rewritten_file_pending() {
        let (directory, mut preparation, total) = moving_file_fixture();
        let moving = directory.path().join("moving.rs");
        let lib = ProjectPath::new("lib.rs").expect("path");
        let index = preparation
            .advance_to(total, &|| false)
            .expect("complete index");
        // A changed stat makes the capture read the file, and the hook rewrites it under
        // that read.
        fs::write(&moving, "pub fn moved() {}\npub fn again() {}\n").expect("stable rewrite");
        let rewritten = moving.clone();
        crate::capture::on_capture_read(
            &moving,
            Box::new(move || {
                fs::write(&rewritten, "pub fn rewritten_under_the_read() {}\n")
                    .expect("rewrite under the read");
            }),
        );

        let (captured, _) = preparation
            .capture_prepared_paths(&index, &LastCapture::default(), &|| false)
            .expect("a rewritten file does not refuse the capture");

        assert!(captured.is_current(), "the capture answers for the rest");
        assert!(captured.get(&lib).is_none());
        assert_eq!(
            preparation.pending_paths().expect("paths"),
            [ProjectPath::new("moving.rs").expect("path")]
        );
        assert_eq!(preparation.prepared(), total);
        // The pending file differs from the held bytes and is read no more.
        let (later, _) = preparation
            .capture_prepared_paths(&index, &LastCapture::default(), &|| false)
            .expect("the pending file is left out");
        assert!(later.is_current());
    }

    #[test]
    fn preparation_capture_refuses_a_removed_file() {
        let (directory, mut preparation, total) = moving_file_fixture();
        let index = preparation
            .advance_to(total, &|| false)
            .expect("complete index");
        fs::remove_file(directory.path().join("moving.rs")).expect("remove prepared file");
        let error = preparation
            .capture_prepared_paths(&index, &LastCapture::default(), &|| false)
            .expect_err("a removed file refuses the capture");
        assert_eq!(
            error.slug(),
            errors::index::workspace_changed_during_capture::SLUG
        );
        assert!(preparation.pending_paths().expect("paths").is_empty());
    }

    fn assert_empty_and_selected(preparation: &WorkspaceIndexPreparation, total: usize) {
        let empty = preparation.empty_snapshot().expect("empty index");
        assert_eq!(empty.text_file_count(), 0);
        assert_eq!(preparation.prepared(), 0);
        assert_eq!(preparation.total(), Some(total));
        assert_eq!(total, SOURCE_BATCH_FILES + 2);
        let selected = preparation
            .selected_paths()
            .expect("selected path identities")
            .expect("discovery completed");
        assert_eq!(selected.len(), total);
        assert_eq!(selected.iter().collect::<BTreeSet<_>>().len(), total);
    }

    fn assert_partial_preparation(preparation: &mut WorkspaceIndexPreparation) -> WorkspaceIndex {
        let partial = preparation
            .advance_to(SOURCE_BATCH_FILES, &|| false)
            .expect("first publication");
        assert_eq!(preparation.prepared(), SOURCE_BATCH_FILES);
        assert_eq!(partial.text_file_count(), SOURCE_BATCH_FILES);
        assert_eq!(partial.file_count(), 1);
        assert_eq!(
            preparation.prepared_paths().expect("prepared paths").len(),
            SOURCE_BATCH_FILES
        );
        partial
    }

    fn assert_complete_preparation(
        directory: &Path,
        preparation: &mut WorkspaceIndexPreparation,
        total: usize,
        partial: &WorkspaceIndex,
    ) {
        let limits = WorkspaceIndexLimits::default();
        let visibility = SourceVisibility::default();
        let text_inclusion = TextFileInclusion::default();
        let languages = LanguageFileSelections::default();
        let complete = preparation
            .advance_to(total, &|| false)
            .expect("complete publication");
        let fresh = WorkspaceIndex::build_with_languages(
            directory,
            limits,
            &visibility,
            &text_inclusion,
            &languages,
        )
        .expect("fresh index");
        assert_eq!(complete.text_file_count(), SOURCE_BATCH_FILES + 1);
        assert_eq!(preparation.prepared(), total);
        assert_eq!(complete.held_bytes(), fresh.held_bytes());
        assert_eq!(complete.index_documents(), fresh.index_documents());
        let source = ProjectPath::new("src/lib.rs").expect("source path");
        assert!(Arc::ptr_eq(
            partial.files.get(&source).expect("partial source"),
            complete.files.get(&source).expect("complete source"),
        ));
    }

    fn two_text_preparation() -> (tempfile::TempDir, WorkspaceIndexPreparation) {
        let directory = tempfile::tempdir().expect("temporary workspace");
        for name in ["first.txt", "second.txt"] {
            fs::write(directory.path().join(name), format!("{name}\n")).expect("fixture text");
        }
        let mut preparation = WorkspaceIndexPreparation::new(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &TextFileInclusion::default(),
            &LanguageFileSelections::default(),
        )
        .expect("preparation configuration");
        assert_eq!(
            preparation
                .discover(&SourceVisibility::default(), &|| false)
                .expect("selected paths"),
            2
        );
        (directory, preparation)
    }

    #[test]
    fn preparation_discovery_detects_changed_source_text_and_lockfile_paths() {
        let visibility = SourceVisibility::default();
        for (name, contents) in [
            ("arrived.rs", "pub fn arrived() {}\n"),
            ("arrived.txt", "arrived text\n"),
            ("Cargo.lock", "version = 3\n"),
        ] {
            let (directory, preparation) = two_text_preparation();
            assert!(
                preparation
                    .matching_discovery(&visibility, &|| false)
                    .expect("unchanged discovery")
                    .is_some()
            );
            let added = directory.path().join(name);
            fs::write(&added, contents).expect("add selected path");
            assert!(
                preparation
                    .matching_discovery(&visibility, &|| false)
                    .expect("changed discovery")
                    .is_none(),
                "new selected path {name} invalidates completed discovery",
            );
            fs::remove_file(added).expect("remove added selected path");
            assert!(
                preparation
                    .matching_discovery(&visibility, &|| false)
                    .expect("restored discovery")
                    .is_some()
            );
            let cancelled = preparation
                .matching_discovery(&visibility, &|| true)
                .expect_err("cancelled discovery");
            assert_eq!(cancelled.slug(), errors::index::workspace_cancelled::SLUG);
        }

        let directory = tempfile::tempdir().expect("workspace");
        let preparation = WorkspaceIndexPreparation::new(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &TextFileInclusion::default(),
            &LanguageFileSelections::default(),
        )
        .expect("preparation configuration");
        assert!(
            preparation
                .matching_discovery(&visibility, &|| false)
                .expect("discovery has not run")
                .is_none()
        );
    }

    #[test]
    fn prepared_reads_are_the_ones_the_first_read_gets() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        let root = directory.path();
        fs::write(
            root.join("a.ts"),
            "/** Leaf. */\nexport function leaf() {}\n",
        )
        .expect("leaf");
        fs::write(
            root.join("b.ts"),
            "import { leaf } from './a.js';\nexport function root() { leaf(); }\n",
        )
        .expect("root");
        let build = || {
            WorkspaceIndex::build_with_languages(
                root,
                WorkspaceIndexLimits::default(),
                &SourceVisibility::default(),
                &TextFileInclusion::default(),
                &LanguageFileSelections::default(),
            )
            .expect("index")
        };
        let lazy = build();
        assert!(!lazy.reads_prepared());
        lazy.symbol_view().expect("symbol view");
        assert!(!lazy.reads_prepared(), "one read builds what it asks for");

        let prepared = build();
        prepared.prepare_reads();
        assert!(prepared.reads_prepared());
        let view = prepared.symbol_view().expect("prepared symbol view");
        assert!(Arc::ptr_eq(
            &view,
            &prepared.symbol_view().expect("the same view")
        ));
        assert!(prepared.documentation_layer().is_ok());
        let leaf = "rift://symbol/typescript/a#leaf";
        assert_eq!(
            prepared
                .symbols_by_provider_identity(leaf, 2)
                .expect("prepared declarations")
                .len(),
            lazy.symbols_by_provider_identity(leaf, 2)
                .expect("lazy declarations")
                .len()
        );
        // Preparing again builds nothing more.
        prepared.prepare_reads();
        assert!(Arc::ptr_eq(
            &view,
            &prepared.symbol_view().expect("the same view")
        ));
    }

    #[test]
    fn a_partial_publication_reports_static_coverage_unavailable_until_preparation_completes() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        let root = directory.path();
        fs::write(root.join("a.ts"), "export function leaf() {}\n").expect("leaf");
        fs::write(
            root.join("b.ts"),
            "import { leaf } from './a.js';\nexport function root() { leaf(); }\n",
        )
        .expect("root");
        let limits = WorkspaceIndexLimits::default();
        let visibility = SourceVisibility::default();
        let text_inclusion = TextFileInclusion::default();
        let languages = LanguageFileSelections::default();
        let mut preparation =
            WorkspaceIndexPreparation::new(root, limits, &text_inclusion, &languages)
                .expect("preparation configuration");
        assert_eq!(
            preparation
                .discover(&visibility, &|| false)
                .expect("selected paths"),
            2
        );
        let leaf = ProjectPath::new("a.ts").expect("leaf path");
        let caller = ProjectPath::new("b.ts").expect("caller path");
        let target =
            SymbolAddress::parse("rift://symbol/typescript/a#leaf").expect("leaf identity");

        // The file a partial publication holds has no call at all. A static pass over it
        // alone would answer complete coverage; the publication answers unavailable.
        let partial = preparation
            .advance_to(1, &|| false)
            .expect("partial publication");
        assert!(partial.file(&leaf).is_some());
        assert!(!partial.static_edge_calls_complete(&leaf, None));
        assert_eq!(partial.static_usages(&target).count(), 0);

        let complete = preparation
            .advance_to_with_previous(2, Some(&partial), &|| false)
            .expect("complete publication");
        let cold = WorkspaceIndex::build_with_languages(
            root,
            limits,
            &visibility,
            &text_inclusion,
            &languages,
        )
        .expect("cold index");
        for path in [&leaf, &caller] {
            assert!(cold.static_edge_calls_complete(path, None));
            assert!(complete.static_edge_calls_complete(path, None));
        }
        let usages = |index: &WorkspaceIndex| {
            index
                .static_usages(&target)
                .map(|(binding, range, identity, role)| (binding.clone(), range, identity, role))
                .collect::<Vec<_>>()
        };
        assert!(!usages(&cold).is_empty());
        assert_eq!(usages(&complete), usages(&cold));
    }

    #[test]
    fn preparation_reuses_previous_documentation_when_target_arrives() {
        use rift_protocol::documentation::DocumentationLinkResolution;

        let directory = tempfile::tempdir().expect("temporary workspace");
        let root = directory.path();
        fs::create_dir(root.join("docs")).expect("documentation directory");
        fs::write(
            root.join("docs/README.md"),
            "# Guide\n\n[Notes](notes.md)\n",
        )
        .expect("guide");
        fs::write(root.join("docs/notes.md"), "# Notes\n\nText.\n").expect("notes");
        let limits = WorkspaceIndexLimits::default();
        let visibility = SourceVisibility::default();
        let text_inclusion = TextFileInclusion::new(vec!["docs/*.md".to_owned()], 1_024);
        let languages = LanguageFileSelections::default();
        let mut preparation =
            WorkspaceIndexPreparation::new(root, limits, &text_inclusion, &languages)
                .expect("preparation configuration");
        assert_eq!(
            preparation
                .discover(&visibility, &|| false)
                .expect("selected paths"),
            2
        );

        let first = preparation
            .advance_to(1, &|| false)
            .expect("first publication");
        assert!(
            preparation.accepts_previous(&first),
            "same accepted inputs permit reuse"
        );
        let unresolved = |index: &WorkspaceIndex| {
            index.documentation().index().links.iter().any(|link| {
                link.authored == "notes.md"
                    && matches!(
                        link.resolution,
                        DocumentationLinkResolution::Unresolved { .. }
                    )
            })
        };
        assert!(
            unresolved(&first),
            "target has not arrived yet; prepared={:?}; sources={:?}; links={:?}",
            preparation.prepared_paths().expect("prepared paths"),
            first.documentation().index().sources,
            first.documentation().index().links
        );

        let complete = preparation
            .advance_to_with_previous(2, Some(&first), &|| false)
            .expect("complete publication");
        let cold = WorkspaceIndex::build_with_languages(
            root,
            limits,
            &visibility,
            &text_inclusion,
            &languages,
        )
        .expect("cold index");
        assert_eq!(
            complete.documentation().index(),
            cold.documentation().index()
        );
        assert_eq!(complete.index_documents(), cold.index_documents());
        assert!(complete.documentation().index().links.iter().any(|link| {
            link.authored == "notes.md"
                && matches!(
                    link.resolution,
                    DocumentationLinkResolution::Resolved { .. }
                )
        }));
        assert!(unresolved(&first), "earlier publication stays unchanged");
    }

    #[test]
    fn preparation_reuses_previous_semantics_when_source_arrives() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        let root = directory.path();
        fs::create_dir(root.join("src")).expect("source directory");
        fs::write(root.join("src/a.rs"), "pub fn first() {}\n").expect("first source");
        fs::write(root.join("src/b.rs"), "pub fn second() {}\n").expect("second source");
        let limits = WorkspaceIndexLimits::default();
        let visibility = SourceVisibility::default();
        let text_inclusion = TextFileInclusion::default();
        let languages = LanguageFileSelections::default();
        let mut preparation =
            WorkspaceIndexPreparation::new(root, limits, &text_inclusion, &languages)
                .expect("preparation configuration");
        assert_eq!(
            preparation
                .discover(&visibility, &|| false)
                .expect("selected paths"),
            2
        );
        let first = preparation
            .advance_to(1, &|| false)
            .expect("first source publication");
        assert_eq!(first.symbols("first").expect("first symbol").len(), 1);
        let complete = preparation
            .advance_to_with_previous(2, Some(&first), &|| false)
            .expect("complete source publication");
        let cold = WorkspaceIndex::build_with_languages(
            root,
            limits,
            &visibility,
            &text_inclusion,
            &languages,
        )
        .expect("cold index");
        for query in ["first", "second"] {
            let symbol_facts = |index: &WorkspaceIndex| {
                index
                    .symbols(query)
                    .expect("symbol query")
                    .into_iter()
                    .map(|matched| {
                        (
                            matched.file.path().as_str().to_owned(),
                            matched.symbol.qualified_name.clone(),
                        )
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(symbol_facts(&complete), symbol_facts(&cold));
        }
        assert_eq!(complete.index_documents(), cold.index_documents());
    }

    #[test]
    fn preparation_skips_reuse_when_text_selection_changes() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        let root = directory.path();
        fs::write(root.join("README.md"), "# Guide\n").expect("guide");
        fs::write(root.join("notes.txt"), "Notes\n").expect("notes");
        let limits = WorkspaceIndexLimits::default();
        let visibility = SourceVisibility::default();
        let languages = LanguageFileSelections::default();
        let prior_inclusion = TextFileInclusion::new(Vec::new(), 1_024);
        let prior = WorkspaceIndex::build_with_languages(
            root,
            limits,
            &visibility,
            &prior_inclusion,
            &languages,
        )
        .expect("prior index");
        let changed_inclusion = TextFileInclusion::new(vec!["**/*.txt".to_owned()], 1_024);
        let mut preparation =
            WorkspaceIndexPreparation::new(root, limits, &changed_inclusion, &languages)
                .expect("changed preparation configuration");
        let total = preparation
            .discover(&visibility, &|| false)
            .expect("selected paths");
        assert!(
            !preparation.accepts_previous(&prior),
            "changed text selection cannot reuse prior derived data"
        );
        let actual = preparation
            .advance_to_with_previous(total, Some(&prior), &|| false)
            .expect("changed-policy index");
        let cold = WorkspaceIndex::build_with_languages(
            root,
            limits,
            &visibility,
            &changed_inclusion,
            &languages,
        )
        .expect("cold changed-policy index");
        assert_eq!(actual.documentation().index(), cold.documentation().index());
        assert_eq!(actual.index_documents(), cold.index_documents());
    }

    #[test]
    fn preparation_rejects_previous_with_changed_root_limits_text_or_language() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        let root = directory.path();
        let limits = WorkspaceIndexLimits::default();
        let text_inclusion = TextFileInclusion::default();
        let languages = LanguageFileSelections::default();
        let mut preparation =
            WorkspaceIndexPreparation::new(root, limits, &text_inclusion, &languages)
                .expect("preparation configuration");
        let previous = preparation.empty_snapshot().expect("empty index");
        assert!(preparation.accepts_previous(&previous));

        preparation.root.push("other");
        assert!(!preparation.accepts_previous(&previous), "root must match");
        preparation.root = previous.root.clone();

        preparation.limits = limits
            .with_workspace_bounds(limits.files_max() - 1, limits.workspace_bytes_max())
            .expect("changed bounds");
        assert!(
            !preparation.accepts_previous(&previous),
            "bounds must match"
        );
        preparation.limits = limits;

        preparation.text_inclusion = TextFileInclusion::new(vec!["**/*.txt".to_owned()], 1_024);
        assert!(
            !preparation.accepts_previous(&previous),
            "text selection must match"
        );
        preparation.text_inclusion = text_inclusion;
        preparation.language = Arc::new(
            WorkspaceLanguagePolicy::build(
                &preparation.root,
                &languages,
                &preparation.text_inclusion,
            )
            .expect("compiled language policy"),
        );
        assert!(
            !preparation.accepts_previous(&previous),
            "compiled language policy must match"
        );
    }

    #[test]
    fn preparation_resumes_after_cancellation_with_completed_prefix() {
        let (directory, mut preparation) = two_text_preparation();
        let checks = std::sync::atomic::AtomicUsize::new(0);
        let cancelled = || checks.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= 4;
        let error = preparation
            .advance_to(2, &cancelled)
            .expect_err("cancellation stops before next text file");
        assert_eq!(error.slug(), errors::index::workspace_cancelled::SLUG);
        assert_eq!(preparation.prepared(), 1);
        let partial = preparation
            .advance_to(1, &|| false)
            .expect("completed prefix remains publishable");
        assert_eq!(partial.text_file_count(), 1);
        let complete = preparation
            .advance_to(2, &|| false)
            .expect("retry resumes at next file");
        let fresh = WorkspaceIndex::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("fresh index");
        assert_eq!(complete.held_bytes(), fresh.held_bytes());
    }

    #[test]
    fn preparation_resumes_after_a_discovered_file_returns() {
        let (directory, mut preparation) = two_text_preparation();
        let removed = directory.path().join("second.txt");
        fs::remove_file(&removed).expect("remove selected path");
        let error = preparation
            .advance_to(2, &|| false)
            .expect_err("a path removed after discovery names capture movement");
        assert_eq!(
            error.slug(),
            errors::index::workspace_changed_during_capture::SLUG
        );
        assert_eq!(preparation.prepared(), 1);
        let source = std::error::Error::source(&error).expect("original read cause");
        assert_eq!(
            source
                .downcast_ref::<std::io::Error>()
                .expect("filesystem cause")
                .kind(),
            std::io::ErrorKind::NotFound,
            "the returned capture movement retains its NotFound cause"
        );
        fs::write(&removed, "second.txt\n").expect("restore selected path");
        let complete = preparation
            .advance_to(2, &|| false)
            .expect("retry resumes at the changed path");
        let fresh = WorkspaceIndex::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("fresh index");
        assert_eq!(complete.held_bytes(), fresh.held_bytes());
    }

    #[test]
    fn workspace_byte_bound_refusal_keeps_previous_count() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        let limits = WorkspaceIndexLimits::default()
            .with_workspace_bounds(WorkspaceIndexLimits::default().files_max(), 4)
            .expect("positive bounds");
        let path = directory.path().join("file.txt");
        let mut workspace_bytes = 3;
        let error = count_workspace_bytes(&mut workspace_bytes, 2, &path, limits)
            .expect_err("aggregate limit crossed");
        assert_eq!(
            error.slug(),
            errors::index::workspace_workspace_too_large::SLUG
        );
        assert_eq!(workspace_bytes, 3, "failed file does not advance count");
    }

    /// Forty files of 100 bytes in a workspace of at most 250: the refusal names the third
    /// file in path order, and the reads end near the bound instead of taking every file.
    #[test]
    fn a_batch_reads_no_further_than_the_workspace_byte_bound() {
        const FILES: usize = 40;
        let limits = WorkspaceIndexLimits::new(FILES, 100, 250, 4).expect("limits");
        let build = |root: &Path| {
            WorkspaceIndex::build(
                root,
                limits,
                &SourceVisibility::default(),
                &TextFileInclusion::default(),
            )
        };
        for (extension, changed) in [("rs", false), ("txt", false), ("txt", true)] {
            let directory = tempfile::tempdir().expect("workspace");
            let root = directory.path();
            let empty = build(root).expect("an empty workspace builds");
            let names = (0..FILES)
                .map(|file| format!("file-{file:02}.{extension}"))
                .collect::<Vec<_>>();
            for name in &names {
                fs::write(root.join(name), format!("{:<99}\n", "// text")).expect("fixture file");
            }
            let paths = names.iter().map(String::as_str).collect::<Vec<_>>();
            let changes = changed.then(|| resolved(&empty, root, &paths));
            let reads = Arc::new(AtomicUsize::new(0));
            for name in &names {
                let path = root.join(name);
                let reads = Arc::clone(&reads);
                crate::capture::on_catalog_read(
                    &path,
                    Box::new(move || {
                        reads.fetch_add(1, Ordering::Relaxed);
                    }),
                );
            }
            let refused = match &changes {
                Some(changes) => empty.rebuilt(changes),
                None => build(root),
            }
            .expect_err("the third file crosses the bound");
            assert_eq!(
                refused.slug(),
                errors::index::workspace_workspace_too_large::SLUG
            );
            assert!(
                refused
                    .context()
                    .any(|(key, value)| key == "path" && value.ends_with(&names[2])),
                "{refused:?}"
            );
            // The workers have room for two files, and the fold reads at most the first three.
            let reads = reads.load(Ordering::Relaxed);
            assert!((3..=5).contains(&reads), "{extension}, {changed}: {reads}");
        }
    }

    /// Files the index leaves out can fill what a batch may read ahead: the files it keeps are
    /// still held, up to the last byte of the bound.
    #[test]
    fn files_left_out_of_a_batch_spend_none_of_the_workspace_bytes() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        for file in 0..20 {
            fs::write(root.join(format!("binary-{file:02}.bin")), [0_u8; 100]).expect("binary");
        }
        for name in ["first.txt", "second.txt"] {
            fs::write(root.join(name), format!("{name:<99}\n")).expect("text");
        }
        let limits = WorkspaceIndexLimits::new(40, 100, 200, 4).expect("limits");
        let index = WorkspaceIndex::build(
            root,
            limits,
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("the kept files fit the bound exactly");
        assert_eq!(index.text_file_count(), 2);
    }

    #[test]
    fn preparation_publishes_empty_partial_and_complete_indexes() {
        let (directory, mut preparation, total) = prepared_fixture();
        assert_empty_and_selected(&preparation, total);
        let partial = assert_partial_preparation(&mut preparation);
        let (partial_capture, last) = preparation
            .capture_prepared_paths(&partial, &LastCapture::default(), &|| false)
            .expect("capture prepared paths");
        assert!(partial_capture.is_current());
        assert_complete_preparation(directory.path(), &mut preparation, total, &partial);
        let complete = preparation
            .advance_to(total, &|| false)
            .expect("complete index");
        let (complete_capture, _) = preparation
            .capture_prepared_paths(&complete, &last, &|| false)
            .expect("capture complete paths");
        assert!(complete_capture.is_current());
    }

    /// Text pages are read ahead of the sources: the capture of a part of an untouched tree
    /// compares the files that were read, and finds each as it was read.
    #[test]
    fn a_partial_capture_after_pages_read_ahead_finds_an_untouched_tree_current() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        for name in ["a.rs", "b.rs", "c.rs"] {
            fs::write(directory.path().join(name), "pub fn beacon() {}\n").expect("source");
        }
        for name in ["first.txt", "second.txt"] {
            fs::write(directory.path().join(name), "Beacon notes.\n").expect("text page");
        }
        let cancelled = || false;
        let mut preparation = WorkspaceIndexPreparation::new(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &TextFileInclusion::default(),
            &LanguageFileSelections::default(),
        )
        .expect("preparation configuration");
        let total = preparation
            .discover(&SourceVisibility::default(), &cancelled)
            .expect("selected paths");
        assert_eq!(total, 5);
        let progress = preparation.progress();
        assert_eq!(progress.pages(), None, "no page is read yet");
        preparation.read_pages(&cancelled).expect("pages");
        assert_eq!(preparation.prepared(), 2, "both text pages are read ahead");
        assert_eq!(progress.pages(), Some(2));

        let partial = preparation.advance_to(3, &cancelled).expect("one source");
        let (captured, last) = preparation
            .capture_prepared_paths(&partial, &LastCapture::default(), &cancelled)
            .expect("partial capture");
        assert!(captured.is_current(), "{captured:?}");
        let prepared: Vec<_> = preparation
            .prepared_paths()
            .expect("prepared paths")
            .iter()
            .map(|path| path.as_str().to_owned())
            .collect();
        assert_eq!(prepared, ["a.rs", "first.txt", "second.txt"]);

        let complete = preparation.advance_to(total, &cancelled).expect("complete");
        let (captured, _) = preparation
            .capture_prepared_paths(&complete, &last, &cancelled)
            .expect("complete capture");
        assert!(captured.is_current(), "{captured:?}");
        assert_eq!(complete.text_file_count(), total);
    }

    #[test]
    fn preparation_retains_incremental_rebuild_of_a_changed_prepared_file() {
        let (directory, mut preparation) = two_text_preparation();
        let partial = preparation
            .advance_to(1, &|| false)
            .expect("first selected file");
        let (_, last) = preparation
            .capture_prepared_paths(&partial, &LastCapture::default(), &|| false)
            .expect("first selected capture");
        fs::write(directory.path().join("first.txt"), "updated text\n")
            .expect("rewrite prepared file");
        let (captured, _) = preparation
            .capture_prepared_paths(&partial, &last, &|| false)
            .expect("capture changed prepared file");
        let changes = captured.into_changes();
        assert_eq!(changes.len(), 1, "only rewritten file changed");
        let repaired = partial
            .rebuilt_cancellable(&changes, &|| false)
            .expect("incremental repair");
        preparation.retain_rebuilt_snapshot(&repaired);
        let complete = preparation
            .advance_to(2, &|| false)
            .expect("continue after repair");
        let fresh = WorkspaceIndex::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("fresh index");
        assert_eq!(complete.held_bytes(), fresh.held_bytes());
        assert_eq!(complete.text_file_count(), 2);
    }

    #[test]
    fn rebuilt_counts_a_retained_lockfile_with_a_growing_refused_source()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::rebuilt_counts_a_retained_lockfile_with_a_growing_refused_source"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let first = b"pub fn alpha() {}\npub fn bravo() {}\n";
        let later = b"version = 3\n";
        let replacement = b"pub fn delta() {}\npub fn gamma() {}\n// grow\n";
        fs::write(root.join("a.rs"), first)?;
        fs::write(root.join("Cargo.lock"), later)?;
        let limits = WorkspaceIndexLimits::default().with_workspace_bounds(
            WorkspaceIndexLimits::default().files_max(),
            first.len() + later.len(),
        )?;
        let previous = WorkspaceIndex::build(
            root,
            limits,
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )?;
        assert_eq!(counted_bytes(&previous), first.len() + later.len());

        let source_path = ProjectPath::new("a.rs")?;
        fs::write(root.join("a.rs"), replacement)?;
        let changes = PathChanges::resolve(
            [(
                source_path.clone(),
                Some(FileRecord::Identity(
                    (fixture_file_key_1.clone()).file_state(false),
                )),
            )],
            |path| previous.record(path),
        );
        let cold_error = WorkspaceIndex::build(
            root,
            limits,
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect_err("cold indexing counts retained lockfile bytes");
        let rebuilt_error = previous
            .rebuilt_cancellable(&changes, &|| false)
            .expect_err("incremental rebuild counts retained lockfile bytes");
        assert_eq!(
            cold_error.slug(),
            errors::index::workspace_workspace_too_large::SLUG
        );
        assert_eq!(
            rebuilt_error.slug(),
            errors::index::workspace_workspace_too_large::SLUG
        );
        Ok(())
    }

    /// Builds one index over `directory` under the default policies.
    fn indexed(directory: &Path, text_inclusion: &TextFileInclusion) -> WorkspaceIndex {
        WorkspaceIndex::build(
            directory,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            text_inclusion,
        )
        .expect("the fixture workspace must index")
    }

    /// Every byte baseline catalog counts against aggregate bound.
    fn counted_bytes(index: &WorkspaceIndex) -> usize {
        WorkspaceIndex::indexed_bytes(
            index.files.own(),
            index.text_files.own(),
            index.left_out.own(),
        )
    }

    /// Resolves the paths named against `index`, reading each one's current bytes.
    fn resolved(index: &WorkspaceIndex, root: &Path, names: &[&str]) -> PathChanges {
        let policy = WorkspaceSourcePolicy::build(
            root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("source policy");
        let observed = names.iter().map(|name| {
            let path = ProjectPath::new(*name).expect("fixture path must be valid");
            let record = index
                .observed_record(&policy, &path)
                .expect("the observation reads the path");
            (path, record)
        });
        PathChanges::resolve(observed, |path| index.record(path))
    }

    #[test]
    fn test_policy_and_index_agree_on_a_tree_with_a_nested_ignore_file() {
        // `ruff` writes `.ruff_cache/.gitignore` holding `*` into any workspace it runs in.
        // Read against the workspace root that pattern excludes every file; read against
        // its own directory it excludes only the cache. The policy the watcher consults and
        // the walk the index runs have to reach the same verdict, or the watcher goes deaf
        // while the index stays full.
        let directory = tempfile::tempdir().expect("temporary workspace");
        let root = directory.path();
        fs::create_dir_all(root.join("src")).expect("fixture directory");
        fs::create_dir_all(root.join(".ruff_cache")).expect("fixture directory");
        fs::write(root.join(".ruff_cache/.gitignore"), "*\n").expect("fixture ignore file");
        fs::write(root.join(".ruff_cache/cached.rs"), "pub fn cached() {}\n").expect("cache");
        fs::write(root.join("src/lib.rs"), "pub fn kept() {}\n").expect("fixture source");

        let index = indexed(root, &TextFileInclusion::default());
        let policy = WorkspaceSourcePolicy::build(
            root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("the fixture policy must compile");

        let canonical = root.canonicalize().expect("canonical fixture root");
        assert!(
            index
                .file(&ProjectPath::new("src/lib.rs").expect("fixture path"))
                .is_some(),
            "the walk keeps a source file the nested ignore file does not name"
        );
        assert!(
            policy.visible(&canonical.join("src/lib.rs")),
            "the policy keeps the same file the walk kept"
        );
        assert!(
            index
                .file(&ProjectPath::new(".ruff_cache/cached.rs").expect("fixture path"))
                .is_none(),
            "the walk drops what the nested ignore file names"
        );
        assert!(
            !policy.visible(&canonical.join(".ruff_cache/cached.rs")),
            "the policy drops the same file the walk dropped"
        );
    }

    #[test]
    fn test_capture_and_index_key_one_tree_the_same_way() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        let root = directory.path();
        fs::create_dir_all(root.join("docs")).expect("fixture directory");
        fs::create_dir_all(root.join("docs-x")).expect("fixture directory");
        fs::write(root.join("docs/a.rs"), "pub fn a() {}\n").expect("fixture source");
        fs::write(root.join("docs-x/a.rs"), "pub fn b() {}\n").expect("fixture source");
        fs::write(root.join("docs/notes.txt"), "notes\n").expect("fixture prose");
        fs::write(root.join("zeta.rs"), "pub fn zeta() {}\n").expect("fixture source");
        let inclusion = TextFileInclusion::new(vec!["**".to_owned()], 1_024);

        let index = indexed(root, &inclusion);
        assert_eq!(
            index.text_file_count(),
            4,
            "catalog holds every visible file"
        );
        let (captured, _) = capture_changes_with_languages(
            root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            (&inclusion, &LanguageFileSelections::default()),
            &index,
            &LastCapture::default(),
        )
        .expect("fixture workspace must capture");
        assert!(captured.is_current(), "{captured:?}");
    }

    /// The documentation sources one index collected, by project path.
    fn documentation_paths(index: &WorkspaceIndex) -> Vec<String> {
        index
            .documentation()
            .index()
            .sources
            .iter()
            .filter_map(|source| match &source.identity.source {
                DocumentationSourceIdentity::Project { path } => Some(path.0.clone()),
                DocumentationSourceIdentity::Package { .. } => None,
            })
            .collect()
    }

    /// The index collects a workspace's documentation through the one documentation
    /// selection package analysis uses, and the `[documentation]` table the text
    /// inclusion carries overrides its defaults on every build path.
    #[test]
    fn test_documentation_follows_the_selection_the_text_inclusion_carries() {
        use rift_protocol::documentation::DocumentationConfiguration;
        use rift_protocol::read::PathPattern;

        let directory = tempfile::tempdir().expect("temporary directory");
        let root = directory.path();
        fs::create_dir_all(root.join("docs/archive")).expect("fixture directory");
        fs::write(root.join("README.md"), "# Beacon\n").expect("fixture readme");
        fs::write(root.join("CHANGELOG.md"), "# Changes\n").expect("fixture change log");
        fs::write(root.join("docs/guide.md"), "# Guide\n").expect("fixture guide");
        fs::write(root.join("docs/archive/v1.md"), "# Version one\n").expect("fixture page");

        let index = indexed(root, &TextFileInclusion::default());
        assert_eq!(documentation_paths(&index), ["README.md", "docs/guide.md"]);

        let overridden =
            TextFileInclusion::default().with_documentation(DocumentationConfiguration {
                enabled: true,
                exclude: vec![PathPattern("README.md".to_owned())],
                force_include: vec![PathPattern("CHANGELOG.md".to_owned())],
            });
        let index = indexed(root, &overridden);
        assert_eq!(
            documentation_paths(&index),
            ["CHANGELOG.md", "docs/guide.md"]
        );

        fs::write(root.join("docs/guide.md"), "# Guide\n\nEdited.\n").expect("edited guide");
        let changes = resolved(&index, root, &["docs/guide.md"]);
        let next = index.rebuilt(&changes).expect("the rebuild must land");
        assert_eq!(
            documentation_paths(&next),
            ["CHANGELOG.md", "docs/guide.md"],
            "a rebuild keeps the table the index was built under"
        );
    }

    #[test]
    fn test_a_documentation_pattern_that_is_no_glob_refuses_the_build() {
        use rift_protocol::documentation::DocumentationConfiguration;
        use rift_protocol::read::PathPattern;

        let directory = tempfile::tempdir().expect("temporary directory");
        fs::write(directory.path().join("README.md"), "# Beacon\n").expect("fixture readme");
        let inclusion =
            TextFileInclusion::default().with_documentation(DocumentationConfiguration {
                exclude: vec![PathPattern("docs/[guide".to_owned())],
                ..DocumentationConfiguration::default()
            });
        let error = WorkspaceIndex::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &inclusion,
        )
        .expect_err("an unclosed character class refuses the build");
        assert_eq!(error.slug(), errors::analysis::source_pattern_invalid::SLUG);
    }

    #[test]
    fn test_rebuilt_after_one_edit_matches_a_cold_build_under_identity_keys() {
        let directory = fixture();
        let root = directory.path();
        fs::write(root.join("src/other.rs"), "pub fn other() {}\n").expect("second source");
        let index = indexed(root, &TextFileInclusion::default());
        fs::write(root.join("src/lib.rs"), "pub struct Rift;\n").expect("edited source");
        let changes = resolved(&index, root, &["src/lib.rs", "src/other.rs"]);
        let incremental = index.rebuilt(&changes).expect("the rebuild must land");
        let cold = indexed(root, &TextFileInclusion::default());
        let facts = |index: &WorkspaceIndex| {
            index
                .files()
                .map(|file| {
                    assert_eq!(
                        file.syntax().source_identity(),
                        Some(file.file_key()),
                        "facts stand under the file's identity key"
                    );
                    (
                        file.path().clone(),
                        file.syntax().language().clone(),
                        file.syntax().symbols().to_vec(),
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(facts(&incremental), facts(&cold));
    }

    #[test]
    fn an_equal_unproven_stat_rebuild_keeps_fresh_facts() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        let path = project("lib.rs");
        let absolute = root.join(path.as_str());
        fs::write(&absolute, "pub fn alpha() {}\n").expect("source");
        let mut previous = indexed(root, &TextFileInclusion::default());
        fs::write(&absolute, "pub fn bravo() {}\n").expect("rewrite");
        let absolute = absolute.canonicalize().expect("physical file");
        let stat = FileStat::of(&fs::metadata(&absolute).expect("rewritten stat"));
        // Repeat every available stat field while the publication retains older bytes.
        previous.text_files.own_mut().insert(
            path.clone(),
            Arc::new(TextSourceFile::from_identity(
                &absolute,
                path.clone(),
                "pub fn alpha() {}\n".to_owned(),
                FileIdentity::Stat(stat),
                false,
                Some(ReadRecord {
                    identity: FileIdentity::Stat(stat),
                    stat,
                    proven: false,
                }),
            )),
        );
        assert!(previous.holds_source(&path, &FileIdentity::Stat(stat), b"pub fn alpha() {}\n"));
        assert!(!previous.holds_source(&path, &FileIdentity::Stat(stat), b"pub fn bravo() {}\n"));
        let (captured, next) = captured_against(root, &previous, &unverified_status_change_time());
        assert_eq!(next.read_paths(), 1);
        assert_eq!(captured.get(&path), Some(PathChange::Modified));
        // The path named alone is compared as the whole capture compares it.
        let named = resolved(&previous, root, &["lib.rs"]);
        assert_eq!(named.get(&path), Some(PathChange::Modified));
        let rebuilt = previous.rebuilt(&named).expect("fresh publication");
        assert_ne!(rebuilt.file_key(&path), previous.file_key(&path));
        let cold = indexed(root, &TextFileInclusion::default());
        assert_eq!(rebuilt.file_states(), states_after(&previous, &cold));
        assert!(resolved(&rebuilt, root, &["lib.rs"]).is_empty());
        assert_eq!(
            rebuilt.text_file(&path).expect("source").content(),
            "pub fn bravo() {}\n"
        );
        assert_eq!(
            rebuilt.file(&path).expect("facts").syntax().symbols()[0].name,
            "bravo"
        );
        assert_ne!(rebuilt.revision, previous.revision);
    }

    #[test]
    fn test_touched_untracked_file_reparses_under_its_new_identity_and_matches_cold() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        if !crate::capture::supports_stat_reuse(root) {
            eprintln!("skipped: filesystem does not verify stat identities");
            return;
        }
        let path = project("lib.rs");
        let absolute = root.join(path.as_str());
        fs::write(&absolute, "/// A beacon.\npub fn beacon() {}\n").expect("source");
        advance_capture_clock(root, std::slice::from_ref(&absolute));
        let previous = indexed(root, &TextFileInclusion::default());
        let before = previous.file(&path).expect("indexed source");
        let modified = fs::metadata(&absolute)
            .expect("stat")
            .modified()
            .expect("mtime");
        fs::File::options()
            .write(true)
            .open(&absolute)
            .expect("source handle")
            .set_modified(modified - std::time::Duration::from_secs(60))
            .expect("touch");
        advance_capture_clock(root, std::slice::from_ref(&absolute));

        let changes = resolved(&previous, root, &[path.as_str()]);
        assert_eq!(
            changes.len(),
            1,
            "the observation reports the moved stat key"
        );
        let (captured, _) = captured_against(root, &previous, &LastCapture::default());
        assert_eq!(captured.changes(), &changes);
        let next = previous.rebuilt(&changes).expect("publication");
        let after = next.file(&path).expect("rekeyed source");
        assert_ne!(before.file_key(), after.file_key());
        assert_eq!(after.syntax().source_identity(), Some(after.file_key()));
        let before_symbol = &before.syntax().symbols()[0];
        let after_symbol = &after.syntax().symbols()[0];
        assert!(!before_symbol.signatures.is_empty());
        assert!(!Arc::ptr_eq(before.syntax_facts(), after.syntax_facts()));
        assert_eq!(before_symbol.signatures, after_symbol.signatures);
        let cold = indexed(root, &TextFileInclusion::default());
        assert_eq!(next.file_states(), cold.file_states());
        assert_publishes_as_cold(&next, root, "untracked touch");
        assert_eq!(
            before.syntax().source_identity(),
            Some(before.file_key()),
            "the old publication retains its syntax identity"
        );
    }

    #[test]
    fn test_a_rewrite_git_cannot_see_is_keyed_by_the_stat_the_publication_proved() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        if !crate::capture::supports_stat_reuse(root) {
            eprintln!("skipped: filesystem does not verify stat identities");
            return;
        }
        let absolute = root.join("lib.rs");
        fs::write(&absolute, "pub fn alpha() {}\n").expect("source");
        commit_settled(root, std::slice::from_ref(&absolute));
        // Git compares length and modification time alone, so a same-length rewrite that
        // restores the modification time leaves its entry matching.
        rift_history::fixture::git(root, &["config", "core.trustctime", "false"]);
        let path = project("lib.rs");
        let published = indexed(root, &TextFileInclusion::default());
        assert!(matches!(
            published
                .text_file(&path)
                .and_then(TextSourceFile::read_record),
            Some(ReadRecord {
                identity: FileIdentity::Blob { .. },
                proven: true,
                ..
            })
        ));
        let modified = fs::metadata(&absolute)
            .and_then(|metadata| metadata.modified())
            .expect("modification time");
        rewrite(&absolute, b"pub fn gamma() {}\n", modified);

        let (captured, _) = captured_against(root, &published, &LastCapture::default());
        let next = published.rebuilt(captured.changes()).expect("publication");
        let file = next.text_file(&path).expect("rewritten source");
        assert_eq!(file.content(), "pub fn gamma() {}\n");
        assert!(matches!(
            file.read_record(),
            Some(ReadRecord {
                identity: FileIdentity::Stat(_),
                ..
            })
        ));
    }

    /// A new time, a save of the same bytes and a new binary file move the tree revision and
    /// leave the revision of the text; an edit, a new file and a removed one move both.
    #[test]
    fn test_rebuilt_moves_the_text_revision_with_the_indexed_text_alone() {
        const SOURCE: &str = "pub struct Rift;\n";
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        let source = root.join("lib.rs");
        fs::write(&source, SOURCE).expect("source");
        let touch = |seconds| {
            fs::File::options()
                .write(true)
                .open(&source)
                .and_then(|file| {
                    file.set_modified(
                        std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds),
                    )
                })
                .expect("modification time");
        };
        touch(1_750_000_000);
        // The first rebuild of `edited_cancellable` lies over a base, and `rebuilt` over none.
        for over_base in [false, true] {
            fs::write(&source, SOURCE).expect("source");
            let mut index = Arc::new(indexed(root, &TextFileInclusion::default()));
            assert_eq!(index.revision(), index.text_revision());
            let mut step = |name: &str, same_text: bool| {
                let changes = resolved(&index, root, &[name]);
                assert_eq!(changes.len(), 1, "{name}");
                let next = if over_base {
                    index.edited_cancellable(&changes, &|| false)
                } else {
                    index.rebuilt(&changes)
                }
                .expect("rebuild");
                assert_ne!(next.revision(), index.revision(), "{name}");
                assert_eq!(
                    next.text_revision() == index.text_revision(),
                    same_text,
                    "{name}, over a base: {over_base}"
                );
                if !same_text {
                    assert_eq!(next.text_revision(), next.revision(), "{name}");
                }
                index = Arc::new(next);
            };
            touch(1_750_000_100);
            step("lib.rs", true);
            fs::write(&source, SOURCE).expect("the same bytes");
            touch(1_750_000_200);
            step("lib.rs", true);
            fs::write(root.join("image.rs"), b"a\0b").expect("binary file");
            step("image.rs", true);
            fs::write(&source, "pub struct Rift2;\n").expect("edit");
            step("lib.rs", false);
            fs::write(root.join("more.rs"), "pub struct More;\n").expect("new source");
            step("more.rs", false);
            fs::remove_file(root.join("more.rs")).expect("removal");
            step("more.rs", false);
            fs::remove_file(root.join("image.rs")).expect("removal");
        }
    }

    /// A rescan names no changed file, so it compares the text of all of them.
    #[test]
    fn test_rescanned_moves_the_text_revision_with_the_indexed_text_alone() {
        let directory = fixture();
        let root = directory.path();
        let index = indexed(root, &TextFileInclusion::default());
        let source = root.join("src/lib.rs");
        fs::File::options()
            .write(true)
            .open(&source)
            .and_then(|file| file.set_modified(std::time::UNIX_EPOCH))
            .expect("modification time");
        fs::write(root.join("src/image.rs"), b"a\0b").expect("binary file");
        let touched = index
            .rescanned(&SourceVisibility::default())
            .expect("rescan");
        assert_ne!(touched.revision(), index.revision());
        assert_eq!(touched.text_revision(), index.text_revision());
        fs::write(&source, "pub struct Rift2;\n").expect("edit");
        let edited = touched
            .rescanned(&SourceVisibility::default())
            .expect("rescan");
        assert_eq!(edited.text_revision(), edited.revision());
    }

    #[test]
    fn test_rebuilt_shares_every_file_the_change_set_does_not_name() {
        let directory = fixture();
        let root = directory.path();
        fs::write(root.join("src/other.rs"), "pub fn other() {}\n").expect("second source");
        let index = indexed(root, &TextFileInclusion::default());
        fs::write(root.join("src/lib.rs"), "pub struct Rift;\n").expect("edited source");

        let changes = resolved(&index, root, &["src/lib.rs", "src/other.rs"]);
        assert_eq!(changes.len(), 1, "only the edited file is named");
        let next = index.rebuilt(&changes).expect("the rebuild must land");

        let before = index
            .file(&ProjectPath::new("src/other.rs").expect("fixture path"))
            .expect("the untouched file is indexed");
        let after = next
            .file(&ProjectPath::new("src/other.rs").expect("fixture path"))
            .expect("the untouched file stays indexed");
        assert!(
            std::ptr::eq(before, after),
            "an untouched file is shared with the previous index rather than reparsed"
        );
        assert_eq!(
            next.file(&ProjectPath::new("src/lib.rs").expect("fixture path"))
                .expect("the edited file is indexed")
                .source(),
            "pub struct Rift;\n"
        );
        assert_ne!(
            index.revision(),
            next.revision(),
            "replacing one file's bytes moves the tree revision"
        );
    }

    #[test]
    fn test_rescanned_shares_every_file_whose_bytes_it_already_parsed() {
        let directory = fixture();
        let root = directory.path();
        fs::write(root.join("src/other.rs"), "pub fn other() {}\n").expect("second source");
        fs::File::options()
            .write(true)
            .open(root.join("src/other.rs"))
            .expect("source handle")
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(60))
            .expect("unproven modification time");
        let index = indexed(root, &TextFileInclusion::default());
        assert!(
            index.text_files.own()[&project("src/other.rs")]
                .capture_identity
                .is_none()
        );
        fs::write(root.join("src/lib.rs"), "pub struct Rift;\n").expect("edited source");
        fs::create_dir_all(root.join("src/fresh")).expect("new directory");
        fs::write(root.join("src/fresh/mod.rs"), "pub fn fresh() {}\n").expect("new source");

        let next = index
            .rescanned(&SourceVisibility::default())
            .expect("the rescan must land");

        let path = |value: &str| ProjectPath::new(value).expect("fixture path");
        assert_eq!(
            relative_path(&Path::new("src").join("other.rs")).expect("canonical path"),
            path("src/other.rs")
        );
        assert!(ProjectPath::new(r"src\other.rs").is_err());
        let before = index.file(&path("src/other.rs")).expect("indexed before");
        let after = next.file(&path("src/other.rs")).expect("indexed after");
        assert!(
            std::ptr::eq(before, after),
            "a file whose bytes did not move is shared rather than parsed again"
        );
        assert_eq!(
            next.file(&path("src/lib.rs"))
                .expect("edited file")
                .source(),
            "pub struct Rift;\n"
        );
        assert!(
            next.file(&path("src/fresh/mod.rs")).is_some(),
            "a new directory's file is read"
        );
        let fresh = indexed(root, &TextFileInclusion::default());
        assert_eq!(
            next.held_bytes(),
            fresh.held_bytes(),
            "a rescan and a full build of one tree agree"
        );
    }

    #[test]
    fn test_rescanned_reads_visibility_from_a_rewritten_ignore_file() {
        let directory = fixture();
        let root = directory.path();
        fs::write(root.join("src/other.rs"), "pub fn other() {}\n").expect("second source");
        // Newer than both reads of it, the kept file is proven by neither.
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(3_600);
        set_modified(&root.join("src/lib.rs"), later);
        let index = indexed(root, &TextFileInclusion::default());
        fs::write(root.join(".gitignore"), "src/other.rs\n").expect("ignore file");

        let next = index
            .rescanned(&SourceVisibility::default())
            .expect("the rescan must land");

        let path = |value: &str| ProjectPath::new(value).expect("fixture path");
        assert!(
            next.file(&path("src/other.rs")).is_none(),
            "the ignored file leaves"
        );
        assert!(std::ptr::eq(
            index.file(&path("src/lib.rs")).expect("indexed before"),
            next.file(&path("src/lib.rs")).expect("indexed after"),
        ));
    }

    #[cfg(unix)]
    #[test]
    fn test_rescanned_parses_a_file_whose_mode_changed_again() {
        use std::os::unix::fs::PermissionsExt as _;
        let directory = fixture();
        let root = directory.path();
        let index = indexed(root, &TextFileInclusion::default());
        let lib = root.join("src/lib.rs");
        fs::set_permissions(&lib, fs::Permissions::from_mode(0o755)).expect("executable bit");

        let next = index
            .rescanned(&SourceVisibility::default())
            .expect("the rescan must land");

        let path = ProjectPath::new("src/lib.rs").expect("fixture path");
        let after = next.file(&path).expect("indexed after");
        assert!(!std::ptr::eq(
            index.file(&path).expect("indexed before"),
            after
        ));
        assert!(after.executable());
    }

    #[test]
    fn test_rebuilt_reindexes_an_edited_text_file() {
        let directory = fixture();
        let root = directory.path();
        let text_inclusion = TextFileInclusion::new(vec!["**".to_owned()], 1_024);
        let index = indexed(root, &text_inclusion);
        assert_eq!(index.text_file_count(), 2);
        fs::write(root.join("README.txt"), "edited prose").expect("edited text file");

        let changes = resolved(&index, root, &["README.txt"]);
        let next = index.rebuilt(&changes).expect("rebuild must land");

        let text_path = ProjectPath::new("README.txt").expect("fixture path");
        assert_eq!(
            next.text_file(&text_path)
                .expect("edited text file stays indexed")
                .content(),
            "edited prose"
        );
        assert_ne!(index.revision(), next.revision());
    }

    #[test]
    fn test_rebuilt_adds_removes_and_reclassifies_named_paths() {
        let directory = fixture();
        let root = directory.path();
        let text_inclusion = TextFileInclusion::new(vec!["**".to_owned()], 1_024);
        let index = indexed(root, &text_inclusion);
        assert_eq!(index.text_file_count(), 2);

        fs::write(root.join("src/added.rs"), "pub fn added() {}\n").expect("added source");
        fs::remove_file(root.join("README.txt")).expect("removed text file");
        let changes = resolved(&index, root, &["src/added.rs", "README.txt"]);
        let next = index.rebuilt(&changes).expect("rebuild must land");

        assert!(
            next.file(&ProjectPath::new("src/added.rs").expect("fixture path"))
                .is_some()
        );
        assert_eq!(next.text_file_count(), 2);
        assert_eq!(next.file_count(), index.file_count() + 1);
    }

    #[test]
    fn test_rebuilt_applied_twice_leaves_what_applying_it_once_left() {
        let directory = fixture();
        let root = directory.path();
        let index = indexed(root, &TextFileInclusion::default());
        fs::write(root.join("src/added.rs"), "pub fn added() {}\n").expect("added source");

        // Two rebuilds can be captured from one publication, so the second still calls the
        // path added after the first has written it. Both write what they read, and the
        // second replaces rather than adds to what the first left.
        let changes = resolved(&index, root, &["src/added.rs"]);
        let once = index
            .rebuilt(&changes)
            .expect("the first rebuild must land");
        let twice = once
            .rebuilt(&changes)
            .expect("the same change set must apply again");

        assert_eq!(once.file_count(), twice.file_count());
        assert_eq!(
            once.held_bytes(),
            twice.held_bytes(),
            "one change set applied twice leaves the tree it left once"
        );
    }

    #[test]
    fn test_rebuilt_counts_shared_files_against_the_aggregate_byte_bound() {
        let directory = fixture();
        let root = directory.path();
        let index = indexed(root, &TextFileInclusion::default());
        let indexed_bytes = counted_bytes(&index);
        let tight = WorkspaceIndexLimits::new(
            WORKSPACE_FILES_MAX_DEFAULT,
            1_048_576,
            indexed_bytes + 4,
            16,
        )
        .expect("a bound just above the indexed bytes is positive");
        let bounded = WorkspaceIndex::build(
            root,
            tight,
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("the fixture fits the tight bound");

        fs::write(root.join("src/added.rs"), "pub fn added() {}\n").expect("added source");
        let changes = resolved(&bounded, root, &["src/added.rs"]);
        let error = bounded
            .rebuilt(&changes)
            .expect_err("the shared files already fill the aggregate bound");
        assert_eq!(
            error.slug(),
            errors::index::workspace_workspace_too_large::SLUG
        );
    }

    #[test]
    fn test_rebuilt_skips_a_named_path_the_filesystem_no_longer_holds() {
        let directory = fixture();
        let root = directory.path();
        let index = indexed(root, &TextFileInclusion::default());
        fs::write(root.join("src/transient.rs"), "pub fn transient() {}\n").expect("source");
        let changes = resolved(&index, root, &["src/transient.rs"]);
        fs::remove_file(root.join("src/transient.rs")).expect("the file leaves before the read");

        let next = index
            .rebuilt(&changes)
            .expect("a vanished path is not a refusal");
        assert_eq!(next.file_count(), index.file_count());
    }

    /// Builds the oversized case under a one-mebibyte per-file bound: the default `split`
    /// strategy holds a file up to the workspace byte bound, and writing a file past that
    /// bound would spend the test on half a gibibyte of disk writes.
    #[test]
    fn test_rebuilt_omits_a_newly_invalid_file_and_recovers_a_fixed_one() {
        let directory = fixture();
        let root = directory.path();
        let limits = WorkspaceIndexLimits::new(
            WORKSPACE_FILES_MAX_DEFAULT,
            1_048_576,
            WORKSPACE_BYTES_MAX_DEFAULT,
            WORKSPACE_DIRECTORY_DEPTH_MAX_DEFAULT,
        )
        .expect("every bound is positive");
        let index = WorkspaceIndex::build(
            root,
            limits,
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("the fixture workspace must index");
        assert!(index.warnings().is_empty());
        let lib_path = ProjectPath::new("src/lib.rs").expect("fixture path");

        // src/lib.rs turns invalid; the rebuild still lands, omitting it and warning.
        fs::write(root.join("src/lib.rs"), [0xff]).expect("corrupted source");
        let changes = resolved(&index, root, &["src/lib.rs"]);
        let corrupted = index
            .rebuilt(&changes)
            .expect("one invalid file must not fail the rebuild");
        assert!(
            corrupted.file(&lib_path).is_none(),
            "the corrupted file is dropped"
        );
        assert!(
            matches!(corrupted.warnings(), [warning]
                if warning_matches(warning, &lib_path, errors::index::workspace_invalid_source::SLUG)),
            "the rebuild carries a warning naming the corrupted file"
        );

        fs::write(root.join("src/lib.rs"), b"pub fn hidden() {}\0").expect("binary source");
        let changes = resolved(&corrupted, root, &["src/lib.rs"]);
        let binary = corrupted
            .rebuilt(&changes)
            .expect("one binary provider file must not fail rebuild");
        assert!(binary.file(&lib_path).is_none());
        assert!(binary.text_file(&lib_path).is_none());
        assert_eq!(
            binary.warnings(),
            [WorkspaceIndexWarning::BinarySource(lib_path.clone())]
        );
        assert!(
            binary
                .text_file(&ProjectPath::new("README.txt").expect("path"))
                .is_some(),
            "unrelated valid file remains indexed"
        );

        fs::write(
            root.join("src/lib.rs"),
            vec![b'x'; binary.limits.file_bytes_max() + 1],
        )
        .expect("oversized source");
        let changes = resolved(&binary, root, &["src/lib.rs"]);
        let oversized = binary
            .rebuilt(&changes)
            .expect("one oversized provider file must not fail rebuild");
        assert!(oversized.file(&lib_path).is_none());
        assert!(oversized.text_file(&lib_path).is_none());
        assert!(matches!(oversized.warnings(), [warning]
            if warning_matches(warning, &lib_path, errors::index::workspace_file_too_large::SLUG)));

        // Repairing the bytes and rebuilding again clears the warning and restores the file.
        fs::write(root.join("src/lib.rs"), "pub struct Rift;\n").expect("repaired source");
        let changes = resolved(&oversized, root, &["src/lib.rs"]);
        let repaired = oversized
            .rebuilt(&changes)
            .expect("the repaired file must rebuild");
        assert!(
            repaired.file(&lib_path).is_some(),
            "the repaired file is indexed again"
        );
        assert!(
            repaired.warnings().is_empty(),
            "the warning clears once the file is fixed"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_rebuilt_leaves_out_a_file_it_cannot_read_and_takes_it_back() {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = fixture();
        let root = directory.path();
        let source = root.join("src/lib.rs");
        let lib = project("src/lib.rs");
        let index = indexed(root, &TextFileInclusion::default());
        fs::set_permissions(&source, fs::Permissions::from_mode(0o000)).expect("close file");
        let changes = resolved(&index, root, &["src/lib.rs"]);
        let closed = index.rebuilt(&changes);
        fs::set_permissions(&source, fs::Permissions::from_mode(0o644)).expect("open file");

        let closed = closed.expect("one closed file must not fail the rebuild");
        assert!(closed.file(&lib).is_none());
        assert_eq!(
            closed.warnings(),
            [WorkspaceIndexWarning::UnreadableSource(lib.clone())]
        );
        assert!(closed.text_file(&project("README.txt")).is_some());

        let changes = resolved(&closed, root, &["src/lib.rs"]);
        let open = closed
            .rebuilt(&changes)
            .expect("the open file must rebuild");
        assert!(open.file(&lib).is_some());
        assert!(open.warnings().is_empty());
    }

    #[test]
    fn test_nested_ignore_file_narrows_only_its_own_directory() {
        // A pattern in a nested file addresses paths under that file's directory, so a
        // root-level file spelling the same name stays visible.
        let directory = tempfile::tempdir().expect("temporary workspace");
        let root = directory.path();
        fs::create_dir_all(root.join("nested")).expect("fixture directory");
        fs::write(root.join("nested/.gitignore"), "hidden.rs\n").expect("fixture ignore file");
        fs::write(root.join("nested/hidden.rs"), "pub fn hidden() {}\n").expect("fixture source");
        fs::write(root.join("hidden.rs"), "pub fn visible() {}\n").expect("fixture source");

        let policy = WorkspaceSourcePolicy::build(
            root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("the fixture policy must compile");
        let canonical = root.canonicalize().expect("canonical fixture root");
        assert!(
            !policy.visible(&canonical.join("nested/hidden.rs")),
            "the nested file excludes the path it names"
        );
        assert!(
            policy.visible(&canonical.join("hidden.rs")),
            "the same spelling above that directory stays visible"
        );
    }

    #[test]
    fn test_a_deeper_ignore_file_decides_over_a_shallower_one() {
        // Git lets a deeper file re-include what a shallower one excluded, and the policy
        // has to reach the same verdict as the walk that indexes the tree.
        let directory = tempfile::tempdir().expect("temporary workspace");
        let root = directory.path();
        fs::create_dir_all(root.join("nested")).expect("fixture directory");
        fs::write(root.join(".gitignore"), "*.rs\n").expect("root ignore file");
        fs::write(root.join("nested/.gitignore"), "!kept.rs\n").expect("nested ignore file");
        fs::write(root.join("nested/kept.rs"), "pub fn kept() {}\n").expect("fixture source");
        fs::write(root.join("dropped.rs"), "pub fn dropped() {}\n").expect("fixture source");

        let index = WorkspaceIndex::build(
            root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("the fixture workspace must index");
        let policy = WorkspaceSourcePolicy::build(
            root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("the fixture policy must compile");
        let canonical = root.canonicalize().expect("canonical fixture root");

        assert_eq!(
            index
                .file(&ProjectPath::new("nested/kept.rs").expect("fixture path"))
                .is_some(),
            policy.visible(&canonical.join("nested/kept.rs")),
            "the walk and the policy must agree on a re-included path"
        );
        assert_eq!(
            index
                .file(&ProjectPath::new("dropped.rs").expect("fixture path"))
                .is_some(),
            policy.visible(&canonical.join("dropped.rs")),
            "the walk and the policy must agree on an excluded path"
        );
    }

    #[test]
    fn test_index_builds_composed_direct_workspace_reads() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::test_index_builds_composed_direct_workspace_reads"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let directory = fixture();
        let index = WorkspaceIndex::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
        )
        .expect("workspace index");
        assert_eq!(index.file_count(), 1);
        assert_eq!(index.composition().steps().len(), 3);
        let symbols = index.symbols("update").expect("bounded symbol read");
        assert_eq!(symbols[0].symbol.qualified_name, "Rift::update");
        let source = index.source_matches("pub struct", 5).expect("lexical read");
        assert_eq!(source[0].1, 1);
        let path = ProjectPath::new("src/lib.rs").expect("fixture path");
        let file = index.file(&path).expect("indexed source");
        let provider = registry::provider_for_language(file.syntax().language())
            .expect("language has syntax provider");
        let complete = provider
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: file.source(),
                    identity: Some(&fixture_file_key_1),
                },
                index.limits().syntax(),
            )
            .expect("complete syntax parse");
        let expected = complete
            .syntax_elements_at(4)
            .into_iter()
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(
            index
                .syntax(&path)
                .map(|document| document.map(|document| document
                    .syntax_elements_at(4)
                    .into_iter()
                    .cloned()
                    .collect::<Vec<_>>()))
                .expect("syntax element parse"),
            Some(expected),
            "reparsed syntax elements preserve complete provider rows and order"
        );
    }

    /// `README.txt` reaches the index only through the text lane; `text_matches` finds its
    /// content lines directly, the same way `source_matches` finds a syntax file's.
    #[test]
    fn test_index_text_matches_finds_content_lines_in_an_included_text_file() {
        let directory = fixture();
        let index = WorkspaceIndex::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
        )
        .expect("workspace index");
        let text = index.text_matches("ignored", 5).expect("lexical read");
        assert_eq!(text.len(), 1);
        assert_eq!(text[0].0.path().as_str(), "README.txt");
        assert_eq!(text[0].1, 1);
        assert_eq!(text[0].2, "ignored");
    }

    #[test]
    fn test_workspace_source_policy_matches_configuration_gitignore_and_hard_floor() {
        let directory = fixture();
        let watched_root = directory.path().join(".");
        fs::create_dir_all(directory.path().join("src/generated")).expect("generated directory");
        fs::create_dir(directory.path().join("target")).expect("target directory");
        fs::write(directory.path().join(".gitignore"), "src/ignored.rs\n").expect("ignore policy");
        let visibility = SourceVisibility::new(
            vec!["src/**".to_owned()],
            vec!["src/generated/**".to_owned()],
            true,
        );
        let policy = WorkspaceSourcePolicy::build(
            &watched_root,
            WorkspaceIndexLimits::default(),
            &visibility,
            &TextFileInclusion::default(),
        )
        .expect("source policy");

        assert!(
            !policy.visible(std::path::Path::new("/nowhere/outside/the/root.rs")),
            "a path that does not normalize under the watched root is not visible"
        );
        assert!(policy.visible(&directory.path().join("src/lib.rs")));
        assert!(!policy.visible(&directory.path().join("src/ignored.rs")));
        assert!(!policy.visible(&directory.path().join("src/generated/code.rs")));
        assert!(!policy.visible(&directory.path().join("target/code.rs")));
        assert!(
            policy.visible(&directory.path().join("src/logo.png")),
            "visibility does not depend on a file extension"
        );
        assert!(!policy.visible(Path::new("outside.rs")));
        assert!(policy.may_include_descendant(&directory.path().join("src")));
        assert!(!policy.may_include_descendant(&directory.path().join("examples")));
        assert!(!policy.may_include_descendant(&directory.path().join("src/generated")));
        assert!(!policy.may_include_descendant(&directory.path().join("target")));
        let canonical_root = fs::canonicalize(directory.path()).expect("canonical workspace");
        assert!(policy.visible(&canonical_root.join("src/lib.rs")));
        assert!(policy.may_include_descendant(&canonical_root.join("src")));
    }

    #[test]
    fn test_workspace_source_policy_applies_same_visibility_to_all_files() {
        // `.gitignore` and `[source]` apply to provider files and baseline text alike.
        let directory = tempfile::tempdir().expect("temporary workspace");
        fs::create_dir_all(directory.path().join("docs/generated")).expect("directories");
        fs::write(directory.path().join(".gitignore"), "docs/ignored.mdx\n").expect("ignore file");
        fs::write(directory.path().join("docs/guide.mdx"), "guide").expect("guide");
        fs::write(directory.path().join("docs/ignored.mdx"), "ignored").expect("ignored");
        fs::write(directory.path().join("docs/generated/gen.mdx"), "generated").expect("generated");
        fs::write(directory.path().join("notes.txt"), "notes").expect("notes");
        fs::write(directory.path().join("logo.png"), "not text").expect("non-text");
        let visibility =
            SourceVisibility::new(Vec::new(), vec!["docs/generated/**".to_owned()], true);
        let policy = WorkspaceSourcePolicy::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &visibility,
            &TextFileInclusion::default(),
        )
        .expect("source policy");

        assert!(policy.visible(&directory.path().join("docs/guide.mdx")));
        assert!(policy.visible(&directory.path().join("notes.txt")));
        assert!(
            !policy.visible(&directory.path().join("docs/ignored.mdx")),
            "gitignore must hide a text candidate exactly as it would a source one"
        );
        assert!(
            !policy.visible(&directory.path().join("docs/generated/gen.mdx")),
            "[source] exclude must hide a text candidate exactly as it would a source one"
        );
        assert!(
            policy.visible(&directory.path().join("logo.png")),
            "visibility does not depend on a file extension"
        );
    }

    #[test]
    fn test_nested_linked_worktree_is_excluded_from_walk_capture_and_events() {
        use rift_history::fixture::{commit_all, git, init};

        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        init(root);
        fs::write(root.join("lib.rs"), "pub fn main_beacon() {}\n").expect("main source");
        commit_all(root, "initial source");
        git(root, &["worktree", "add", "--detach", "linked", "HEAD"]);
        let independent = root.join("independent");
        fs::create_dir(&independent).expect("nested repository");
        init(&independent);
        fs::write(
            independent.join("lib.rs"),
            "pub fn independent_beacon() {}\n",
        )
        .expect("independent source");
        let origin = tempfile::tempdir().expect("submodule origin");
        init(origin.path());
        fs::write(
            origin.path().join("lib.rs"),
            "pub fn submodule_beacon() {}\n",
        )
        .expect("submodule source");
        commit_all(origin.path(), "submodule source");
        let origin_path = origin.path().to_str().expect("fixture path");
        git(
            root,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                origin_path,
                "module",
            ],
        );
        let visibility = SourceVisibility::new(Vec::new(), Vec::new(), false)
            .with_force_include(vec!["linked/**".to_owned()]);
        let policy = WorkspaceSourcePolicy::build(
            root,
            WorkspaceIndexLimits::default(),
            &visibility,
            &TextFileInclusion::default(),
        )
        .expect("workspace policy");
        let paths = policy.visible_paths().expect("visible source");
        assert!(
            paths
                .iter()
                .all(|path| !path.as_str().starts_with("linked/"))
        );
        assert!(
            paths
                .iter()
                .any(|path| path.as_str() == "independent/lib.rs")
        );
        assert!(paths.iter().any(|path| path.as_str() == "module/lib.rs"));
        assert!(!policy.visible(&root.join("linked/lib.rs")));
        assert!(!policy.may_include_descendant(&root.join("linked")));
        let index = WorkspaceIndex::build(
            root,
            WorkspaceIndexLimits::default(),
            &visibility,
            &TextFileInclusion::default(),
        )
        .expect("workspace index");
        let capture = capture_changes(root, WorkspaceIndexLimits::default(), &visibility, &index)
            .expect("workspace capture");
        assert!(capture.is_current(), "{capture:?}");
        let files = captured_files(root, WorkspaceIndexLimits::default(), &visibility)
            .expect("workspace files");
        assert!(
            files
                .changes()
                .iter()
                .all(|(path, _)| !path.as_str().starts_with("linked/"))
        );
        assert!(has_symbol(&index, "independent_beacon"));
        assert!(has_symbol(&index, "submodule_beacon"));
        let linked_index = WorkspaceIndex::build(
            &root.join("linked"),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("linked worktree serves its own root");
        assert!(has_symbol(&linked_index, "main_beacon"));
    }

    /// Language selection answers only for a path visibility already accepted:
    /// one that does not normalize under the watched root, and one `[source]`
    /// excludes, both select nothing rather than reaching the language table.
    #[test]
    fn test_language_for_path_answers_none_outside_the_root_and_for_an_excluded_path() {
        let directory = fixture();
        fs::write(
            directory.path().join("excluded.rs"),
            "pub fn excluded() {}\n",
        )
        .expect("excluded source");
        let visibility = SourceVisibility::new(Vec::new(), vec!["excluded.rs".to_owned()], true);
        let policy = WorkspaceSourcePolicy::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &visibility,
            &TextFileInclusion::default(),
        )
        .expect("source policy");
        let selected = policy
            .language_for_path(&directory.path().join("src/lib.rs"))
            .expect("lookup")
            .expect("a visible Rust path selects the shipped entry");
        assert_eq!(selected.identity(), "rust");
        assert!(
            policy
                .language_for_path(Path::new("outside.rs"))
                .expect("lookup")
                .is_none(),
            "a path that does not normalize under the watched root selects nothing"
        );
        assert!(
            policy
                .language_for_path(&directory.path().join("excluded.rs"))
                .expect("lookup")
                .is_none(),
            "a [source] exclude match selects nothing"
        );
    }

    /// A file identity read answers for what the policy shows and stays silent for what
    /// it hides, so a hidden file never contributes workspace state.
    #[test]
    fn test_visible_key_answers_none_for_a_path_the_policy_hides() {
        let directory = fixture();
        fs::write(
            directory.path().join("excluded.rs"),
            "pub fn excluded() {}\n",
        )
        .expect("excluded source");
        let visibility = SourceVisibility::new(Vec::new(), vec!["excluded.rs".to_owned()], true);
        let policy = WorkspaceSourcePolicy::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &visibility,
            &TextFileInclusion::default(),
        )
        .expect("source policy");
        assert!(
            policy
                .visible_key(&directory.path().join("src/lib.rs"))
                .expect("file_key read")
                .is_some(),
            "a visible file answers with its file_key"
        );
        assert!(
            policy
                .visible_key(&directory.path().join("excluded.rs"))
                .expect("file_key read")
                .is_none(),
            "a hidden file answers with nothing"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_index_skips_symlinks_and_state_directories() {
        let directory = fixture();
        let outside = tempfile::tempdir().expect("outside directory");
        fs::write(outside.path().join("escape.rs"), "fn escaped() {}").expect("outside source");
        unix_fs::symlink(
            outside.path().join("escape.rs"),
            directory.path().join("src/escape.rs"),
        )
        .expect("source symlink");
        fs::create_dir(directory.path().join(".rift")).expect("state directory");
        fs::write(directory.path().join(".rift/hidden.rs"), "fn hidden() {}")
            .expect("state source");
        let index = WorkspaceIndex::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
        )
        .expect("workspace index");
        assert!(index.symbols("escaped").expect("symbol read").is_empty());
        assert!(index.symbols("hidden").expect("symbol read").is_empty());
    }

    /// A file replaced by a link, and one below a folder replaced by a link, leave the
    /// index: as the observation resolves them, and as a change that still names them.
    #[cfg(unix)]
    #[test]
    fn rebuilt_leaves_out_what_links_replaced_as_a_whole_build_does() {
        let directory = fixture();
        let root = directory.path();
        fs::create_dir_all(root.join("nested/deep")).expect("nested folder");
        fs::write(root.join("nested/deep/held.rs"), "pub fn held() {}\n").expect("nested source");
        fs::write(root.join("kept.rs"), "pub fn kept() {}\n").expect("kept source");
        let outside = tempfile::tempdir().expect("outside directory");
        fs::create_dir(outside.path().join("deep")).expect("outside folder");
        for name in ["lib.rs", "deep/held.rs"] {
            fs::write(outside.path().join(name), "pub fn elsewhere() {}\n")
                .expect("outside source");
        }
        let index = indexed(root, &TextFileInclusion::default());

        fs::remove_file(root.join("src/lib.rs")).expect("remove source");
        unix_fs::symlink(outside.path().join("lib.rs"), root.join("src/lib.rs"))
            .expect("file link");
        fs::remove_dir_all(root.join("nested")).expect("remove folder");
        unix_fs::symlink(outside.path(), root.join("nested")).expect("folder link");

        let names = ["kept.rs", "nested/deep/held.rs", "src/lib.rs"];
        let linked = PathChanges::resolve(
            names.iter().map(|name| {
                let path = root.join(name);
                let stat = FileStat::of(&fs::metadata(&path).expect("link target"));
                let moved = FileStat {
                    length: stat.length + 1,
                    ..stat
                };
                (
                    project(name),
                    Some(FileRecord::Identity(stat_key(&path, moved))),
                )
            }),
            |path| index.record(path),
        );
        assert_eq!(linked.indexed().count(), names.len());
        let whole = indexed(root, &TextFileInclusion::default());
        for changes in [resolved(&index, root, &names), linked] {
            let next = index.rebuilt(&changes).expect("the rebuild must land");
            assert_eq!(next.held_bytes(), whole.held_bytes());
            assert!(has_symbol(&next, "kept"));
            for gone in ["Rift", "held", "elsewhere"] {
                assert!(!has_symbol(&next, gone), "{gone}");
            }
            assert!(
                next.held_bytes()
                    .values()
                    .all(|(content, _)| !content.contains("elsewhere"))
            );
        }
    }

    /// Every path below one linked folder is named, and a workspace opened through a link
    /// names none for it.
    #[cfg(unix)]
    #[test]
    fn paths_below_links_checks_the_folders_under_the_root() {
        let directory = fixture();
        let outside = tempfile::tempdir().expect("outside directory");
        unix_fs::symlink(outside.path(), directory.path().join("linked")).expect("folder link");
        let elsewhere = tempfile::tempdir().expect("alias directory");
        let alias = elsewhere.path().join("workspace");
        unix_fs::symlink(directory.path(), &alias).expect("root link");
        let paths = ["linked", "linked/a.rs", "linked/deep/b.rs", "src/lib.rs"].map(project);
        for root in [directory.path(), alias.as_path()] {
            let policy = WorkspaceSourcePolicy::build(
                root,
                WorkspaceIndexLimits::default(),
                &SourceVisibility::default(),
                &TextFileInclusion::default(),
            )
            .expect("source policy");
            assert_eq!(
                policy
                    .paths_below_links(&paths)
                    .into_iter()
                    .map(ProjectPath::as_str)
                    .collect::<Vec<_>>(),
                ["linked/a.rs", "linked/deep/b.rs"]
            );
        }
    }

    /// The read that takes a file's bytes opens neither a link nor a pipe that took the
    /// file's place after the walk listed it.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_catalog_read_refuses_a_link_and_a_pipe() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path().canonicalize().expect("canonical root");
        let target = root.join("target.rs");
        fs::write(&target, "pub fn elsewhere() {}\n").expect("link target");
        let path = root.join("lib.rs");
        let read = || {
            read_catalog_file(&root, &path, WorkspaceIndexLimits::default(), &mut 0)
                .map(|_| ())
                .expect_err("only a regular file is read")
                .slug()
        };
        unix_fs::symlink(&target, &path).expect("file link");
        assert_eq!(
            read(),
            errors::index::workspace_changed_during_capture::SLUG
        );
        fs::remove_file(&path).expect("remove link");
        nix::unistd::mkfifo(&path, nix::sys::stat::Mode::S_IRUSR).expect("named pipe");
        assert_eq!(read(), errors::index::workspace_filesystem::SLUG);
    }

    #[cfg(unix)]
    #[test]
    fn test_discover_skips_entries_that_are_neither_file_nor_directory() {
        let directory = fixture();
        let status = std::process::Command::new("mkfifo")
            .arg(directory.path().join("src/pipe.rs"))
            .status()
            .expect("mkfifo must run");
        assert!(status.success(), "mkfifo must create the named pipe");
        let index = WorkspaceIndex::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
        )
        .expect("workspace index");
        assert_eq!(
            index.file_count(),
            1,
            "a named pipe is neither a directory nor a regular file and must be skipped"
        );
    }

    fn build_index(
        directory: &tempfile::TempDir,
        visibility: &SourceVisibility,
    ) -> Result<WorkspaceIndex, RiftError> {
        WorkspaceIndex::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            visibility,
            &rift_core::TextFileInclusion::default(),
        )
    }

    fn has_symbol(index: &WorkspaceIndex, name: &str) -> bool {
        !index.symbols(name).expect("bounded symbol read").is_empty()
    }

    #[test]
    fn test_force_include_reaches_gitignored_file_and_skips_already_indexed() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        fs::write(directory.path().join(".gitignore"), "hidden.rs\n").expect("root gitignore");
        fs::write(directory.path().join("lib.rs"), "pub fn kept() {}\n").expect("kept source");
        fs::write(directory.path().join("hidden.rs"), "pub fn phantom() {}\n")
            .expect("hidden source");
        let index = build_index(&directory, &SourceVisibility::default()).expect("index");
        assert!(has_symbol(&index, "kept"));
        assert!(!has_symbol(&index, "phantom"));

        let extra = index
            .force_include_files(&["hidden.rs".to_owned()], 10)
            .expect("force_include walk");
        assert_eq!(extra.len(), 1);
        assert_eq!(extra[0].path().as_str(), "hidden.rs");
        assert!(
            extra[0]
                .syntax()
                .symbols()
                .iter()
                .any(|symbol| symbol.name == "phantom")
        );

        let indexed_only = index
            .force_include_files(&["lib.rs".to_owned()], 10)
            .expect("force_include of an already-indexed file");
        assert!(
            indexed_only.is_empty(),
            "force_include of an indexed file must not duplicate it"
        );
    }

    #[test]
    fn test_force_include_respects_hard_floor_and_bound() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        fs::write(
            directory.path().join(".gitignore"),
            "a.rs\nb.rs\nfloor.rs\n",
        )
        .expect("root gitignore");
        fs::create_dir_all(directory.path().join(".git")).expect("git directory");
        fs::write(
            directory.path().join(".git/floor.rs"),
            "pub fn floor() {}\n",
        )
        .expect("floor source");
        fs::write(directory.path().join("a.rs"), "pub fn a() {}\n").expect("a source");
        fs::write(directory.path().join("b.rs"), "pub fn b() {}\n").expect("b source");
        let index = build_index(&directory, &SourceVisibility::default()).expect("index");

        let floor_reach = index
            .force_include_index(&[".git/**".to_owned()], 10)
            .expect("force_include walk");
        assert!(
            floor_reach.text_files().next().is_none(),
            "the hard floor must stay unreachable via force_include"
        );

        let one_provider = index
            .force_include_index(&["a.rs".to_owned()], 1)
            .expect("one provider path counts once");
        let a = ProjectPath::new("a.rs").expect("path");
        assert!(one_provider.file(&a).is_some());
        assert!(one_provider.text_file(&a).is_some());

        let bound_error = index
            .force_include_index(&["*.rs".to_owned()], 1)
            .expect_err("two matches must refuse a one-file bound");
        assert_eq!(
            bound_error.slug(),
            errors::index::workspace_too_many_files::SLUG
        );
    }

    /// Past `files_max`, the walk keeps counting the selector's matches without reading
    /// them, so the refusal names the first excess path and carries the bound and the
    /// match count as evidence.
    #[test]
    fn test_force_include_past_the_file_bound_carries_the_match_count_as_evidence() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        fs::write(directory.path().join(".gitignore"), "*.rs\n").expect("root gitignore");
        for name in ["a.rs", "b.rs", "c.rs"] {
            fs::write(directory.path().join(name), "pub fn hidden() {}\n").expect("hidden source");
        }
        let index = build_index(&directory, &SourceVisibility::default()).expect("index");

        let error = index
            .force_include_index(&["*.rs".to_owned()], 1)
            .expect_err("three matches must refuse a one-file bound");
        assert_eq!(error.slug(), errors::index::workspace_too_many_files::SLUG);
        assert!(
            error_path(&error).is_some_and(|path| path.ends_with("b.rs")),
            "the refusal names the first path past the bound: {:?}",
            error_path(&error)
        );
        assert_eq!(
            limit_evidence(&error),
            Some(("paths.force_include".to_owned(), 3, 1))
        );
    }

    #[test]
    fn test_force_include_reports_too_deep_like_the_ordinary_scan() {
        // `outer/` is gitignored, so the ordinary scan never walks deep enough to see `inner/`
        // and `WorkspaceIndex::build` succeeds under a depth bound of 1. `force_include`
        // ignores `.gitignore`, so its own walk reaches `inner/` and must report the same
        // `TooDeep` bound the ordinary scan would have, rather than silently stopping short.
        let directory = tempfile::tempdir().expect("temporary workspace");
        fs::write(directory.path().join(".gitignore"), "outer/\n").expect("root gitignore");
        fs::write(directory.path().join("kept.rs"), "pub fn kept() {}\n").expect("kept source");
        fs::create_dir_all(directory.path().join("outer/inner")).expect("nested directories");
        fs::write(
            directory.path().join("outer/inner/deep.rs"),
            "pub fn deep() {}\n",
        )
        .expect("nested source");
        let limits = WorkspaceIndexLimits::new(5, 1_000, 2_000, 1).expect("positive limits");
        let shallow = WorkspaceIndex::build(
            directory.path(),
            limits,
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
        )
        .expect("index bounded to depth 1, with the deep directory hidden by .gitignore");
        let error = shallow
            .force_include_files(&["outer/**".to_owned()], 10)
            .expect_err("a directory past the depth bound must refuse");
        assert_eq!(error.slug(), errors::index::workspace_too_deep::SLUG);
    }

    /// The force-include walk carries syntax facts only. A matched path the text
    /// lane claims is skipped there, so provider parsing stays separate from file
    /// content.
    #[test]
    fn test_force_include_skips_a_matched_path_the_text_lane_claims() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        fs::write(directory.path().join("notes.txt"), "prose\n").expect("prose");
        let index = build_index(&directory, &SourceVisibility::default()).expect("index");
        let extra = index
            .force_include_files(&["notes.txt".to_owned()], 10)
            .expect("force_include walk");
        assert!(
            extra.is_empty(),
            "a text-lane path carries no syntax facts to force-include"
        );
    }

    #[test]
    fn test_force_include_of_empty_list_returns_no_files() {
        let directory = fixture();
        let index = build_index(&directory, &SourceVisibility::default()).expect("index");
        let extra = index
            .force_include_files(&[], 10)
            .expect("an empty force_include list must not walk for matches");
        assert!(extra.is_empty());
    }

    /// One visible source file and one note below a directory `.gitignore` hides.
    fn hidden_notes_fixture() -> tempfile::TempDir {
        let directory = tempfile::tempdir().expect("temporary workspace");
        fs::create_dir_all(directory.path().join("src")).expect("source directory");
        fs::create_dir_all(directory.path().join("notes")).expect("notes directory");
        fs::write(directory.path().join(".gitignore"), "notes/\n").expect("ignore policy");
        fs::write(directory.path().join("src/lib.rs"), "pub fn beacon() {}\n").expect("source");
        fs::write(directory.path().join("notes/plan.txt"), "plan\n").expect("note");
        directory
    }

    /// Whether the built index holds `path` in its baseline text catalog.
    fn holds_text(index: &WorkspaceIndex, path: &str) -> bool {
        let path = ProjectPath::new(path).expect("fixture path");
        index.text_file(&path).is_some()
    }

    fn built(root: &Path, visibility: &SourceVisibility) -> WorkspaceIndex {
        WorkspaceIndex::build(
            root,
            WorkspaceIndexLimits::default(),
            visibility,
            &TextFileInclusion::default(),
        )
        .expect("index")
    }

    #[test]
    fn test_source_force_include_indexes_a_gitignored_path() {
        let directory = hidden_notes_fixture();
        let visibility =
            SourceVisibility::default().with_force_include(vec!["notes/**".to_owned()]);
        let index = built(directory.path(), &visibility);
        assert!(
            holds_text(&index, "notes/plan.txt"),
            "force_include must reach a path the workspace's own .gitignore hides"
        );
    }

    #[test]
    fn test_a_gitignored_path_stays_hidden_without_force_include() {
        let directory = hidden_notes_fixture();
        let index = built(directory.path(), &SourceVisibility::default());
        assert!(
            !holds_text(&index, "notes/plan.txt"),
            "the same tree without force_include indexes exactly what it indexed before"
        );
    }

    #[test]
    fn test_source_exclude_wins_over_force_include() {
        let directory = hidden_notes_fixture();
        let visibility = SourceVisibility::new(Vec::new(), vec!["notes/**".to_owned()], true)
            .with_force_include(vec!["notes/**".to_owned()]);
        let index = built(directory.path(), &visibility);
        assert!(
            !holds_text(&index, "notes/plan.txt"),
            "both lists are the operator's own statement, and the narrower one decides"
        );
    }

    #[test]
    fn test_source_force_include_needs_no_include_match() {
        let directory = hidden_notes_fixture();
        let visibility = SourceVisibility::new(vec!["src/**".to_owned()], Vec::new(), true)
            .with_force_include(vec!["notes/**".to_owned()]);
        let index = built(directory.path(), &visibility);
        assert!(
            holds_text(&index, "notes/plan.txt"),
            "a force_include match is kept although include names another subtree"
        );
        assert_eq!(index.file_count(), 1, "the included source stays indexed");
    }

    #[test]
    fn test_source_force_include_leaves_other_gitignored_paths_hidden() {
        let directory = hidden_notes_fixture();
        fs::create_dir_all(directory.path().join("cache")).expect("cache directory");
        fs::write(directory.path().join(".gitignore"), "notes/\ncache/\n").expect("ignore policy");
        fs::write(directory.path().join("cache/entry.txt"), "entry\n").expect("cache entry");
        let visibility =
            SourceVisibility::default().with_force_include(vec!["notes/**".to_owned()]);
        let index = built(directory.path(), &visibility);
        assert!(holds_text(&index, "notes/plan.txt"));
        assert!(
            !holds_text(&index, "cache/entry.txt"),
            "a gitignored path outside every force_include glob stays hidden"
        );
    }

    #[test]
    fn test_source_force_include_never_reaches_the_hard_floor() {
        let directory = hidden_notes_fixture();
        fs::create_dir_all(directory.path().join("target")).expect("target directory");
        fs::write(directory.path().join("target/note.txt"), "built\n").expect("built artifact");
        let visibility = SourceVisibility::default()
            .with_force_include(vec!["target/**".to_owned(), "notes/**".to_owned()]);
        let index = built(directory.path(), &visibility);
        assert!(holds_text(&index, "notes/plan.txt"));
        assert!(
            !holds_text(&index, "target/note.txt"),
            "the hard floor stays unreachable whatever the [source] table says"
        );
    }

    #[test]
    fn test_source_force_include_records_a_visible_path_once() {
        let directory = hidden_notes_fixture();
        let visibility = SourceVisibility::default()
            .with_force_include(vec!["notes/**".to_owned(), "src/**".to_owned()]);
        let index = built(directory.path(), &visibility);
        assert_eq!(
            index.file_count(),
            1,
            "a path the gitignore-respecting walk already recorded is not recorded twice"
        );
        assert!(holds_text(&index, "notes/plan.txt"));
    }

    #[test]
    fn test_source_force_include_shares_the_files_bound() {
        let directory = hidden_notes_fixture();
        let visibility =
            SourceVisibility::default().with_force_include(vec!["notes/**".to_owned()]);
        let limits = WorkspaceIndexLimits {
            files_max: 1,
            ..WorkspaceIndexLimits::default()
        };
        let error = WorkspaceIndex::build(
            directory.path(),
            limits,
            &visibility,
            &TextFileInclusion::default(),
        )
        .expect_err("the second walk spends the same budget as the first");
        assert_eq!(error.slug(), errors::index::workspace_too_many_files::SLUG);
        let (_, observed, maximum) = limit_evidence(&error).expect("limit evidence");
        assert_eq!((maximum, observed), (1, 2));
    }

    #[test]
    fn test_source_force_include_invalid_glob_refuses() {
        let directory = hidden_notes_fixture();
        let visibility = SourceVisibility::default().with_force_include(vec!["[".to_owned()]);
        let error = WorkspaceIndex::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &visibility,
            &TextFileInclusion::default(),
        )
        .expect_err("an unclosed character class must be refused");
        assert_eq!(error.slug(), errors::analysis::source_pattern_invalid::SLUG);
    }

    #[test]
    fn test_workspace_source_policy_force_include_survives_gitignore() {
        let directory = hidden_notes_fixture();
        let visibility = SourceVisibility::new(vec!["src/**".to_owned()], Vec::new(), true)
            .with_force_include(vec!["notes/**".to_owned()]);
        let policy = WorkspaceSourcePolicy::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &visibility,
            &TextFileInclusion::default(),
        )
        .expect("source policy");

        assert!(
            policy.visible(&directory.path().join("notes/plan.txt")),
            "a filesystem event on a force-included path reaches the index"
        );
        assert!(
            policy.may_include_descendant(&directory.path().join("notes")),
            "the walk descends toward a force_include glob although include names another subtree"
        );
        assert!(policy.visible(&directory.path().join("src/lib.rs")));
        assert!(!policy.visible(&directory.path().join("target/note.txt")));
    }

    #[cfg(unix)]
    #[test]
    fn test_force_include_skips_entries_that_are_neither_file_nor_directory() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        let status = std::process::Command::new("mkfifo")
            .arg(directory.path().join("pipe.rs"))
            .status()
            .expect("mkfifo must run");
        assert!(status.success(), "mkfifo must create the named pipe");
        let index = build_index(&directory, &SourceVisibility::default()).expect("index");
        let extra = index
            .force_include_files(&["*.rs".to_owned()], 10)
            .expect("force_include walk");
        assert!(
            extra.is_empty(),
            "a named pipe is neither a directory nor a regular file and must be skipped"
        );
    }

    #[test]
    fn test_force_include_invalid_glob_refuses() {
        let directory = fixture();
        let index = build_index(&directory, &SourceVisibility::default()).expect("index");
        let error = index
            .force_include_files(&["[".to_owned()], 10)
            .expect_err("an unclosed character class must be refused");
        assert_eq!(error.slug(), errors::analysis::source_pattern_invalid::SLUG);
    }

    #[test]
    fn test_gitignore_chain_hides_matching_files_including_nested() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        fs::create_dir_all(directory.path().join("src/generated")).expect("fixture directories");
        fs::write(directory.path().join("src/lib.rs"), "pub fn kept() {}\n").expect("kept source");
        fs::write(
            directory.path().join("src/generated/gen.rs"),
            "pub fn generated() {}\n",
        )
        .expect("generated source");
        fs::write(directory.path().join("src/generated/.gitignore"), "*.rs\n")
            .expect("nested gitignore");

        let index = build_index(&directory, &SourceVisibility::default()).expect("index");
        assert!(has_symbol(&index, "kept"));
        assert!(!has_symbol(&index, "generated"));
    }

    #[test]
    fn test_repository_exclude_applies_to_main_and_linked_worktree_sources() {
        use rift_history::fixture::{commit_all, git, init};

        // Issue #623: repository-local exclusions govern discovery and direct path checks.
        let directory = tempfile::tempdir().expect("repository fixture");
        let root = directory.path().join("main");
        fs::create_dir(&root).expect("main worktree");
        init(&root);
        fs::write(root.join("kept.rs"), "pub fn kept() {}\n").expect("committed source");
        commit_all(&root, "fixture source");
        let linked = directory.path().join("linked");
        git(
            &root,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                linked.to_str().expect("fixture path"),
            ],
        );
        fs::write(
            root.join(".git/info/exclude"),
            "\u{feff}generated.rs\r\nsubtree/generated.rs\r\n",
        )
        .expect("local exclusions");

        for workspace in [&root, &linked] {
            fs::write(workspace.join("generated.rs"), "pub fn generated() {}\n")
                .expect("generated source");
            fs::write(workspace.join("kept.rs"), "pub fn kept() {}\n").expect("kept source");
            let index = indexed(workspace, &TextFileInclusion::default());
            let policy = WorkspaceSourcePolicy::build(
                workspace,
                WorkspaceIndexLimits::default(),
                &SourceVisibility::default(),
                &TextFileInclusion::default(),
            )
            .expect("source policy");
            let canonical = workspace.canonicalize().expect("canonical worktree");
            assert!(has_symbol(&index, "kept"));
            assert!(
                !has_symbol(&index, "generated"),
                "excluded source in {}",
                workspace.display()
            );
            assert!(policy.visible(&canonical.join("kept.rs")));
            assert!(!policy.visible(&canonical.join("generated.rs")));
            assert!(!policy.may_include_descendant(&canonical.join("generated.rs")));
            git(workspace, &["check-ignore", "--quiet", "generated.rs"]);
            let subtree = workspace.join("subtree");
            fs::create_dir(&subtree).expect("nested workspace");
            fs::write(subtree.join("kept.rs"), "pub fn nested_kept() {}\n")
                .expect("nested kept source");
            fs::write(
                subtree.join("generated.rs"),
                "pub fn nested_generated() {}\n",
            )
            .expect("nested excluded source");
            git(
                workspace,
                &["check-ignore", "--quiet", "subtree/generated.rs"],
            );
            let nested_policy = WorkspaceSourcePolicy::build(
                &subtree,
                WorkspaceIndexLimits::default(),
                &SourceVisibility::default(),
                &TextFileInclusion::default(),
            )
            .expect("nested source policy");
            let canonical_subtree = subtree.canonicalize().expect("canonical nested workspace");
            assert!(nested_policy.visible(&canonical_subtree.join("kept.rs")));
            assert!(!nested_policy.visible(&canonical_subtree.join("generated.rs")));
            let nested_index = indexed(&subtree, &TextFileInclusion::default());
            assert!(has_symbol(&nested_index, "nested_kept"));
            assert!(!has_symbol(&nested_index, "nested_generated"));
            let forced =
                SourceVisibility::default().with_force_include(vec!["generated.rs".to_owned()]);
            assert!(has_symbol(&built(workspace, &forced), "generated"));
            let disabled = SourceVisibility::new(Vec::new(), Vec::new(), false);
            assert!(has_symbol(&built(workspace, &disabled), "generated"));
            fs::write(workspace.join(".gitignore"), "!generated.rs\n")
                .expect("higher-precedence ignore file");
            let whitelisted = indexed(workspace, &TextFileInclusion::default());
            assert!(has_symbol(&whitelisted, "generated"));
            let updated = WorkspaceSourcePolicy::build(
                workspace,
                WorkspaceIndexLimits::default(),
                &SourceVisibility::default(),
                &TextFileInclusion::default(),
            )
            .expect("updated source policy");
            assert!(updated.visible(&canonical.join("generated.rs")));
            assert!(!policy.same_inclusion_rules(&updated));
        }
    }

    #[test]
    fn discovery_reuses_the_ignore_layer_only_for_the_same_bytes() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path().canonicalize().expect("root");
        let ignore = root.join(".gitignore");
        let published = WorkspaceIndex::build(
            &root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("publication");
        let layer = |capture: &LastCapture| {
            let rules = capture
                .selection
                .as_ref()
                .and_then(|held| held.rules.as_ref())
                .expect("rules");
            let chain = rules.ignore_chain.as_ref().expect("ignore files");
            Arc::clone(
                &chain.layers[&root]
                    .iter()
                    .find(|(path, _)| path == &ignore)
                    .expect("root layer")
                    .1,
            )
        };
        fs::write(&ignore, "one.rs\n").expect("ignore file");
        let (_, first) = captured_against(&root, &published, &LastCapture::default());
        let (_, second) = captured_against(&root, &published, &first);
        assert!(Arc::ptr_eq(&layer(&first), &layer(&second)));
        fs::write(&ignore, "two.rs\n").expect("same-length edit");
        let (_, changed) = captured_against(&root, &published, &second);
        assert!(!Arc::ptr_eq(&layer(&second), &layer(&changed)));
    }

    #[test]
    fn visible_walk_rejects_an_ignore_edit_since_discovery() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        let path = root.join("notes.dat");
        fs::write(&path, "notes").expect("visible file");
        let policy = || {
            WorkspaceSourcePolicy::build(
                root,
                WorkspaceIndexLimits::default(),
                &SourceVisibility::default(),
                &TextFileInclusion::default(),
            )
            .expect("policy")
        };
        let first = policy();
        let notes = ProjectPath::new("notes.dat").expect("path");
        assert!(
            first
                .visible_file_states_cancellable(&|| false)
                .expect("unchanged")
                .get(&notes)
                .is_some()
        );
        let edited = std::sync::atomic::AtomicBool::new(false);
        let walked = first.visible_paths_cancellable(&|| {
            if !edited.swap(true, std::sync::atomic::Ordering::Relaxed) {
                fs::write(root.join(".gitignore"), "notes.dat\n").expect("new rules");
            }
            false
        });
        assert_eq!(
            walked.expect_err("rules changed during walk").slug(),
            errors::index::workspace_changed_during_capture::SLUG
        );
        assert_eq!(
            first
                .visible_file_states_cancellable(&|| false)
                .expect_err("stale policy")
                .slug(),
            errors::index::workspace_changed_during_capture::SLUG
        );
        assert!(
            policy()
                .visible_file_states_cancellable(&|| false)
                .expect("fresh policy")
                .get(&notes)
                .is_none()
        );
    }

    #[test]
    fn test_source_policy_compares_ignore_inputs_and_preserves_cancellation() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        fs::write(root.join("kept.rs"), "pub fn kept() {}\n").expect("source");
        let policy = || {
            WorkspaceSourcePolicy::build(
                root,
                WorkspaceIndexLimits::default(),
                &SourceVisibility::default(),
                &TextFileInclusion::default(),
            )
            .expect("source policy")
        };
        let initial = policy();
        assert!(initial.same_inclusion_rules(&policy()));
        fs::write(root.join(".gitignore"), "generated.rs\n").expect("ignore file");
        let changed = policy();
        assert!(!initial.same_inclusion_rules(&changed));
        assert!(changed.same_inclusion_rules(&policy()));
        fs::write(root.join(".gitignore"), "different.rs\n").expect("same-length rewrite");
        assert!(!changed.same_inclusion_rules(&policy()));
        fs::remove_file(root.join(".gitignore")).expect("remove ignore file");
        assert!(initial.same_inclusion_rules(&policy()));
        let capture = initial
            .visible_keys_cancellable(&|| false)
            .expect("visible capture");
        assert_eq!(capture, initial.visible_keys().expect("ordinary capture"));
        assert!(initial.visible_keys_cancellable(&|| true).is_err());
    }

    #[test]
    fn test_captured_ignore_parser_preserves_dependency_bom_and_line_endings() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory
            .path()
            .canonicalize()
            .expect("canonical workspace");
        let path = root.join(".gitignore");
        let generated = root.join("generated.rs");
        for text in ["\u{feff}generated.rs\n", "generated.rs\r\n", "generated.rs"] {
            fs::write(&path, text).expect("ignore input");
            let mut dependency = ignore::gitignore::GitignoreBuilder::new(&root);
            assert!(dependency.add(&path).is_none());
            let dependency = dependency.build().expect("dependency matcher");
            let (captured, bytes) =
                compiled_gitignore(&path, &root, WorkspaceIndexLimits::default(), false, None)
                    .expect("captured matcher");
            assert_eq!(&*bytes, text.as_bytes());
            assert!(
                dependency
                    .matched_path_or_any_parents(&generated, false)
                    .is_ignore()
            );
            assert!(
                captured
                    .matched_path_or_any_parents(&generated, false)
                    .is_ignore()
            );
        }
    }

    #[test]
    fn test_source_policy_preserves_ignore_input_refusal_context() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = fs::canonicalize(directory.path()).expect("canonical workspace");
        rift_history::fixture::init(&root);
        let exclude = rift_history::Repository::open(&root)
            .expect("repository")
            .exclude_path();
        if exclude.is_file() {
            fs::remove_file(&exclude).expect("remove repository exclusion file");
        }
        assert!(!exclude.exists());
        let path = root.join(".gitignore");
        let limits = WorkspaceIndexLimits::new(10, 8, 80, 4).expect("bounds");
        WorkspaceSourcePolicy::build(
            &root,
            limits,
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("absent repository exclusion file permits source policy");
        fs::write(&path, [b'#'; 81]).expect("ignore file past the bound");
        let error = WorkspaceSourcePolicy::build(
            &root,
            limits,
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect_err("an ignore file past the bound refuses source policy");
        assert_eq!(
            error.slug(),
            errors::index::workspace_ignore_file_too_large::SLUG
        );
        assert_eq!(
            error
                .context()
                .find(|(key, _)| *key == "path")
                .map(|(_, value)| value),
            Some(path.display().to_string()),
        );
    }

    #[test]
    fn test_repository_excluded_parent_cannot_be_restored_by_a_nested_ignore_file() {
        use rift_history::fixture::{git, init};

        let directory = tempfile::tempdir().expect("workspace");
        let root = directory
            .path()
            .canonicalize()
            .expect("canonical workspace");
        init(&root);
        fs::create_dir(root.join("generated")).expect("excluded directory");
        fs::write(root.join(".git/info/exclude"), "generated/\n").expect("parent exclusion");
        fs::write(root.join("generated/.gitignore"), "!kept.rs\n").expect("nested whitelist");
        fs::write(root.join("generated/kept.rs"), "pub fn kept() {}\n").expect("source");
        git(&root, &["check-ignore", "--quiet", "generated/kept.rs"]);
        let visibility = SourceVisibility::default();
        let policy = WorkspaceSourcePolicy::build(
            &root,
            WorkspaceIndexLimits::default(),
            &visibility,
            &TextFileInclusion::default(),
        )
        .expect("source policy");
        assert!(!has_symbol(&built(&root, &visibility), "kept"));
        assert!(!policy.visible(&root.join("generated/kept.rs")));
        assert!(!policy.may_include_descendant(&root.join("generated")));
        let forced = visibility.with_force_include(vec!["generated/**".to_owned()]);
        let forced_policy = WorkspaceSourcePolicy::build(
            &root,
            WorkspaceIndexLimits::default(),
            &forced,
            &TextFileInclusion::default(),
        )
        .expect("forced source policy");
        assert!(has_symbol(&built(&root, &forced), "kept"));
        assert!(forced_policy.visible(&root.join("generated/kept.rs")));
        assert!(has_symbol(
            &built(&root, &SourceVisibility::new(Vec::new(), Vec::new(), false)),
            "kept"
        ));
        fs::write(
            root.join(".git/info/exclude"),
            "generated/\n!generated/kept.rs\n",
        )
        .expect("same-file whitelist");
        git(&root, &["check-ignore", "--quiet", "generated/kept.rs"]);
        let unchanged = WorkspaceSourcePolicy::build(
            &root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("same-file source policy");
        assert!(!has_symbol(
            &built(&root, &SourceVisibility::default()),
            "kept"
        ));
        assert!(!unchanged.visible(&root.join("generated/kept.rs")));
        fs::write(root.join(".gitignore"), "!generated/\n").expect("restore parent directory");
        let restored = WorkspaceSourcePolicy::build(
            &root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("restored source policy");
        assert!(has_symbol(
            &built(&root, &SourceVisibility::default()),
            "kept"
        ));
        assert!(restored.visible(&root.join("generated/kept.rs")));
    }

    #[test]
    fn test_respect_gitignore_toggle_includes_or_hides_matching_files() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        fs::create_dir_all(directory.path().join("vendor")).expect("fixture directories");
        fs::write(directory.path().join(".gitignore"), "vendor/\n").expect("root gitignore");
        fs::write(
            directory.path().join("vendor/dep.rs"),
            "pub fn vendored() {}\n",
        )
        .expect("vendored source");

        let respecting = build_index(&directory, &SourceVisibility::default()).expect("index");
        assert!(!has_symbol(&respecting, "vendored"));

        let ignoring = SourceVisibility::new(Vec::new(), Vec::new(), false);
        let index = build_index(&directory, &ignoring).expect("index");
        assert!(has_symbol(&index, "vendored"));
    }

    #[test]
    fn test_include_narrows_visibility_to_matching_files() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        fs::create_dir_all(directory.path().join("src")).expect("fixture directories");
        fs::write(directory.path().join("src/lib.rs"), "pub fn kept() {}\n").expect("kept source");
        fs::write(directory.path().join("other.rs"), "pub fn other() {}\n").expect("other source");

        let visibility = SourceVisibility::new(vec!["src/**".to_owned()], Vec::new(), true);
        let index = build_index(&directory, &visibility).expect("index");
        assert_eq!(index.file_count(), 1);
        assert!(has_symbol(&index, "kept"));
        assert!(!has_symbol(&index, "other"));
    }

    #[test]
    fn test_exclude_drops_matching_files_even_when_included() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        fs::create_dir_all(directory.path().join("src/generated")).expect("fixture directories");
        fs::write(directory.path().join("src/lib.rs"), "pub fn kept() {}\n").expect("kept source");
        fs::write(
            directory.path().join("src/generated/gen.rs"),
            "pub fn generated() {}\n",
        )
        .expect("generated source");

        let visibility = SourceVisibility::new(
            vec!["src/**".to_owned()],
            vec!["src/generated/**".to_owned()],
            true,
        );
        let index = build_index(&directory, &visibility).expect("index");
        assert!(has_symbol(&index, "kept"));
        assert!(!has_symbol(&index, "generated"));
    }

    #[test]
    fn test_invalid_include_glob_reports_source_pattern_invalid() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        fs::write(directory.path().join("lib.rs"), "pub fn kept() {}\n").expect("kept source");

        let visibility = SourceVisibility::new(vec!["[".to_owned()], Vec::new(), true);
        let error = build_index(&directory, &visibility).expect_err("unclosed glob class");
        assert_eq!(error.slug(), errors::analysis::source_pattern_invalid::SLUG);
    }

    #[test]
    fn test_invalid_exclude_glob_reports_source_pattern_invalid() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        fs::write(directory.path().join("lib.rs"), "pub fn kept() {}\n").expect("kept source");

        let visibility = SourceVisibility::new(Vec::new(), vec!["[".to_owned()], true);
        let error = build_index(&directory, &visibility).expect_err("unclosed glob class");
        assert_eq!(error.slug(), errors::analysis::source_pattern_invalid::SLUG);
    }

    #[test]
    fn test_hard_floor_hides_git_rift_and_target_regardless_of_config() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        for name in [".git", ".rift", "target"] {
            fs::create_dir_all(directory.path().join(name)).expect("floor directory");
            fs::write(
                directory.path().join(name).join("floor.rs"),
                "pub fn floor() {}\n",
            )
            .expect("floor source");
        }

        // respect_gitignore is off and the hard-floor directories are force-listed in
        // include: the floor must still win.
        let visibility = SourceVisibility::new(
            vec![
                ".git/**".to_owned(),
                ".rift/**".to_owned(),
                "target/**".to_owned(),
            ],
            Vec::new(),
            false,
        );
        let index = build_index(&directory, &visibility).expect("index");
        assert!(!has_symbol(&index, "floor"));
        assert_eq!(index.file_count(), 0);
    }

    /// A file system that ignores case keeps the case a folder was created with, so the walk
    /// can meet Git's and Rift's own folders under another spelling.
    #[test]
    fn test_hard_floor_hides_git_and_rift_folders_stored_in_another_case() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        for (folder, symbol) in [(".Git", "git"), (".RIFT", "state"), ("Target", "ordinary")] {
            fs::create_dir(directory.path().join(folder)).expect("folder");
            fs::write(
                directory.path().join(folder).join("floor.rs"),
                format!("pub fn {symbol}() {{}}\n"),
            )
            .expect("source");
        }
        let index = build_index(&directory, &SourceVisibility::default()).expect("index");
        assert!(!has_symbol(&index, "git"));
        assert!(!has_symbol(&index, "state"));
        assert!(has_symbol(&index, "ordinary"));

        let policy = WorkspaceSourcePolicy::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
        )
        .expect("source policy");
        for path in [".Git/floor.rs", ".RIFT/floor.rs"] {
            assert!(!policy.visible(&directory.path().join(path)), "{path}");
            assert!(policy.source_bytes(path).is_err(), "{path}");
        }
        assert!(policy.source_bytes("Target/floor.rs").is_ok());
    }

    #[test]
    fn test_dotfiles_stay_visible() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        fs::write(directory.path().join(".hidden.rs"), "pub fn dotfile() {}\n")
            .expect("dotfile source");
        fs::create_dir_all(directory.path().join(".config")).expect("dot directory");
        fs::write(
            directory.path().join(".config/mod.rs"),
            "pub fn dotdir() {}\n",
        )
        .expect("dotdir source");

        let index = build_index(&directory, &SourceVisibility::default()).expect("index");
        assert!(has_symbol(&index, "dotfile"));
        assert!(has_symbol(&index, "dotdir"));
    }

    #[test]
    fn test_index_enforces_file_workspace_depth_and_page_bounds() {
        let directory = fixture();
        let bounded = WorkspaceIndex::build(
            directory.path(),
            WorkspaceIndexLimits::new(2, 4, 100, 4).expect("positive limits"),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
        )
        .expect("oversized files are omitted");
        assert_eq!(bounded.warnings().len(), 2);
        assert!(
            bounded
                .warnings()
                .iter()
                .all(|warning| matches!(warning, WorkspaceIndexWarning::FileTooLarge { .. }))
        );

        let index = WorkspaceIndex::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
        )
        .expect("workspace index");
        assert!(
            !index
                .symbols("Rift")
                .expect("matching declarations")
                .is_empty()
        );
        assert_eq!(
            index
                .source_matches("Rift", 0)
                .expect_err("zero result bound")
                .slug(),
            errors::index::workspace_result_limit::SLUG,
        );
    }

    #[test]
    fn test_index_enforces_scan_bounds_and_root_contract() {
        assert_eq!(
            WorkspaceIndexLimits::new(0, 1, 1, 1)
                .expect_err("zero bound")
                .slug(),
            errors::index::workspace_zero_limit::SLUG,
        );

        let missing = PathBuf::from("missing-rift-workspace");
        let missing_error = WorkspaceIndex::build(
            &missing,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
        )
        .expect_err("missing root");
        assert_eq!(
            missing_error.slug(),
            errors::index::workspace_invalid_root::SLUG
        );
        assert_eq!(error_path(&missing_error), Some(missing.clone()));
        assert!(std::error::Error::source(&missing_error).is_some());

        let directory = fixture();
        let file_root = directory.path().join("src/lib.rs");
        assert_eq!(
            WorkspaceIndex::build(
                &file_root,
                WorkspaceIndexLimits::default(),
                &SourceVisibility::default(),
                &rift_core::TextFileInclusion::default(),
            )
            .expect_err("file root")
            .slug(),
            errors::index::workspace_invalid_root::SLUG,
        );

        fs::write(directory.path().join("src/other.rs"), "fn other() {}").expect("second source");
        assert_eq!(
            WorkspaceIndex::build(
                directory.path(),
                WorkspaceIndexLimits::new(1, 1_000, 2_000, 4).expect("limits"),
                &SourceVisibility::default(),
                &rift_core::TextFileInclusion::default(),
            )
            .expect_err("file count bound")
            .slug(),
            errors::index::workspace_too_many_files::SLUG,
        );
        assert_eq!(
            WorkspaceIndex::build(
                directory.path(),
                WorkspaceIndexLimits::new(5, 1_000, 8, 4).expect("limits"),
                &SourceVisibility::default(),
                &rift_core::TextFileInclusion::default(),
            )
            .expect_err("workspace byte bound")
            .slug(),
            errors::index::workspace_workspace_too_large::SLUG,
        );

        fs::create_dir(directory.path().join("src/nested")).expect("nested directory");
        fs::write(directory.path().join("src/nested/deep.rs"), "fn deep() {}")
            .expect("nested source");
        assert_eq!(
            WorkspaceIndex::build(
                directory.path(),
                WorkspaceIndexLimits::new(5, 1_000, 2_000, 1).expect("limits"),
                &SourceVisibility::default(),
                &rift_core::TextFileInclusion::default(),
            )
            .expect_err("depth bound")
            .slug(),
            errors::index::workspace_too_deep::SLUG,
        );
    }

    #[test]
    fn test_index_queries_cover_rank_and_early_limit_paths() {
        let directory = fixture();
        let index = WorkspaceIndex::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
        )
        .expect("workspace index");
        assert_eq!(
            index.root(),
            fs::canonicalize(directory.path()).expect("root")
        );

        let exact = index.symbols("Rift::update").expect("qualified match");
        assert_eq!(exact[0].symbol.qualified_name, "Rift::update");
        assert_eq!(exact[0].rank.class(), IdentifierMatchClass::QualifiedExact);
        assert_eq!(
            index.symbols("update").expect("name match")[0].rank.class(),
            IdentifierMatchClass::NameExact
        );
        assert_eq!(
            index.symbols("upd").expect("prefix match")[0].rank.class(),
            IdentifierMatchClass::NamePrefix
        );
        assert_eq!(
            index.symbols("pda").expect("substring match")[0]
                .rank
                .class(),
            IdentifierMatchClass::Substring
        );
        assert_eq!(
            index
                .source_matches("pub", 1)
                .expect("early bounded source match")
                .len(),
            1,
        );
        let missing = ProjectPath::new("src/missing.rs").expect("missing path");
        assert!(index.file(&missing).is_none());
        assert!(
            index
                .syntax(&missing)
                .map(|document| document.map(|document| document
                    .syntax_elements_at(0)
                    .into_iter()
                    .cloned()
                    .collect::<Vec<_>>()))
                .expect("missing path has no syntax element parse")
                .is_none()
        );
    }

    fn readable_with_current_anchor(
        index: &WorkspaceIndex,
        readable: &super::ReadableSymbol,
        identity: &str,
    ) -> super::ReadableSymbol {
        let graph = index.semantics.graph();
        let key = readable
            .assembled()
            .contributions()
            .first()
            .expect("syntax key");
        let current = graph
            .contribution(key)
            .expect("captured syntax contribution");
        let anchored = rift_core::Contribution::builder(
            current.key().clone(),
            current.applicability(),
            current.facts().expect("portable facts").clone(),
            current.origin().clone(),
        )
        .source(current.source().expect("physical declaration").clone())
        .identity_anchor(
            rift_protocol::identity::SymbolAddress::parse(identity).expect("bounded anchor"),
        )
        .build()
        .expect("current anchored contribution");
        let publication = rift_provider::ProviderPublication::new(
            key.reference().provider().clone(),
            key.publication(),
            vec![anchored],
        )
        .expect("current publication");
        let publications = Arc::new(rift_provider::PublicationSet::empty().replaced(publication));
        let anchored_graph = rift_provider::Normalizer::normalize(
            graph.index_revision(),
            graph.source_revision(),
            graph.tree_revision(),
            &publications,
            None,
        )
        .expect("current normalized anchor");
        let record = anchored_graph.records().first().expect("normalized record");
        let assembled = rift_provider::SymbolAssembler::assemble(&anchored_graph, record, &[])
            .expect("current assembly");
        super::ReadableSymbol::new(assembled).expect("portable readable")
    }

    #[test]
    fn assembled_symbol_requires_normalized_record_and_portable_facts() {
        let directory = fixture();
        let index = WorkspaceIndex::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
        )
        .expect("workspace index");
        let matched = index
            .symbols("update")
            .expect("symbol query")
            .into_iter()
            .next()
            .expect("update symbol");
        let readable = index
            .assembled_symbol(matched)
            .expect("normalized readable symbol");
        assert!(readable.identity().is_none());
        assert_eq!(readable.facts().name(), "update");
        assert!(!readable.assembled().contributions().is_empty());

        let identity = rift_protocol::identity::SymbolAddress::new(
            &rift_protocol::read::Language::from_identity_segment("rust").expect("Rust language"),
            &SymbolPath::declaration(vec!["fixture".into()], vec!["Rift".into(), "update".into()]),
        )
        .expect("canonical current anchor")
        .as_str()
        .to_owned();
        let anchored_readable = readable_with_current_anchor(&index, &readable, &identity);
        assert_eq!(
            anchored_readable
                .identity()
                .map(rift_protocol::identity::SymbolAddress::as_str),
            Some(identity.as_str())
        );
        assert_eq!(anchored_readable.facts().name(), readable.facts().name());
        assert_eq!(
            anchored_readable.assembled().contributions(),
            readable.assembled().contributions()
        );
        assert!(readable.identity().is_none());

        let other_directory = tempfile::tempdir().expect("other workspace");
        fs::write(
            other_directory.path().join("other.rs"),
            "pub fn foreign() {}\n",
        )
        .expect("other source");
        let other = WorkspaceIndex::build(
            other_directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
        )
        .expect("other index");
        let foreign = other
            .symbols("foreign")
            .expect("foreign query")
            .into_iter()
            .next()
            .expect("foreign symbol");
        let error = index
            .assembled_symbol(foreign)
            .expect_err("foreign normalized record must be absent");
        assert_eq!(error.slug(), errors::index::workspace_provider::SLUG);
        let source =
            std::error::Error::source(&error).expect("provider failure must retain missing record");
        assert!(
            source.to_string().contains("foreign"),
            "missing record must name identity: {source}"
        );
    }

    #[test]
    fn test_error_display_appends_offending_path() {
        let error = errors::index::workspace_file_too_large()
            .path(Path::new("src/big.rs"))
            .maximum(64_usize)
            .error();
        assert_eq!(
            error.to_string(),
            "source file exceeds its accepted byte limit of 64: path src/big.rs; \
             reduce source file size below 64 bytes and retry"
        );
    }

    #[test]
    fn test_component_identity_failure_surfaces_as_composition_error() {
        let error = component::<(), WorkspaceFiles>("").expect_err("empty component id");
        assert_eq!(error.slug(), errors::index::workspace_composition::SLUG);
        assert!(std::error::Error::source(&error).is_some());
    }

    #[test]
    fn test_read_file_keys_the_file_by_its_stat_record() {
        let directory = fixture();
        let source_path = directory.path().join("src/lib.rs");
        let stat = FileStat::of(&fs::metadata(&source_path).expect("fixture stat"));
        let file = read_file(
            directory.path(),
            &source_path,
            &RustSyntaxProvider::default(),
            WorkspaceIndexLimits::default(),
            &mut 0,
        )
        .expect("read");
        assert_eq!(
            file.file_key(),
            &FileKey::captured(&source_path, FileIdentity::Stat(stat))
        );
        let content = fs::read_to_string(&source_path).expect("fixture text");
        fs::write(&source_path, format!("{content}\nfn added() {{}}\n")).expect("edit");
        let edited = read_file(
            directory.path(),
            &source_path,
            &RustSyntaxProvider::default(),
            WorkspaceIndexLimits::default(),
            &mut 0,
        )
        .expect("read edited");
        assert_ne!(edited.file_key(), file.file_key());
    }

    #[test]
    fn test_read_file_classifies_syntax_and_non_nfc_path_failures() {
        let directory = fixture();
        let strict_limits = WorkspaceIndexLimits {
            syntax: SyntaxLimits::new(1, 1, 1).expect("positive bounds"),
            ..WorkspaceIndexLimits::default()
        };
        let mut bytes = 0;
        let parser = RustSyntaxProvider::default();
        let source_path = directory.path().join("src/lib.rs");
        let syntax_error = read_file(
            directory.path(),
            &source_path,
            &parser,
            strict_limits,
            &mut bytes,
        )
        .expect_err("syntax byte bound");
        assert_eq!(syntax_error.slug(), errors::index::workspace_syntax::SLUG);
        assert_eq!(error_path(&syntax_error), Some(source_path.clone()));
        assert!(std::error::Error::source(&syntax_error).is_some());
        assert_eq!(
            source_rift_error(&syntax_error).map(RiftError::slug),
            Some(errors::syntax::source_too_large::SLUG),
            "a syntax failure must keep the underlying syntax classification"
        );

        let decomposed = directory.path().join("src/cafe\u{301}.rs");
        fs::write(&decomposed, "fn accent() {}").expect("decomposed source");
        let limits = WorkspaceIndexLimits::default();
        let path_error = read_file(directory.path(), &decomposed, &parser, limits, &mut bytes)
            .expect_err("non-NFC project path");
        assert_eq!(
            path_error.slug(),
            errors::index::workspace_invalid_path::SLUG
        );
        assert!(std::error::Error::source(&path_error).is_some());
    }

    /// A folder that can't be listed is left out and named itself. One that can be listed
    /// and not entered names each of its files, and its ignore file decides nothing. Every
    /// other file is indexed.
    #[cfg(unix)]
    #[test]
    fn test_build_leaves_out_only_the_folders_the_process_cannot_read() {
        use std::os::unix::fs::PermissionsExt as _;

        let folder = WorkspaceIndexWarning::UnreadableFolder(project("locked"));
        let file = WorkspaceIndexWarning::UnreadableSource(project("locked/entry.rs"));
        for (mode, named) in [(0o000, folder), (0o444, file)] {
            let directory = fixture();
            let locked = directory.path().join("locked");
            fs::create_dir(&locked).expect("locked directory");
            fs::write(locked.join("entry.rs"), "pub fn entry() {}\n").expect("entry source");
            fs::write(locked.join(".gitignore"), "ignored.rs\n").expect("ignore file");
            fs::set_permissions(&locked, fs::Permissions::from_mode(mode)).expect("close folder");
            let built = WorkspaceIndex::build(
                directory.path(),
                WorkspaceIndexLimits::default(),
                &SourceVisibility::default(),
                &TextFileInclusion::default(),
            );
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).expect("open folder");

            let index = built.expect("a closed folder costs its own files alone");
            assert!(index.file(&project("src/lib.rs")).is_some(), "{mode:o}");
            assert!(
                index.file(&project("locked/entry.rs")).is_none(),
                "{mode:o}"
            );
            assert!(
                index.warnings().contains(&named),
                "{mode:o}: {:?}",
                index.warnings()
            );
            assert!(index.denied_at_or_below(&project("locked")), "{mode:o}");
            assert!(!index.denied_at_or_below(&project("lock")), "{mode:o}");
            assert!(!index.denied_at_or_below(&project("src")), "{mode:o}");
        }
    }

    /// Beside the visible paths, a walk names a closed folder that can hold one, and no folder
    /// that the rules hide.
    #[cfg(unix)]
    #[test]
    fn test_visible_paths_come_with_the_closed_folders_the_rules_show() {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        for folder in ["shown", "ignored", "excluded"] {
            fs::create_dir(root.join(folder)).expect("fixture folder");
            fs::write(root.join(folder).join("held.rs"), "pub fn held() {}\n").expect("source");
        }
        fs::write(root.join("lib.rs"), "pub fn kept() {}\n").expect("source");
        fs::write(root.join(".gitignore"), "ignored/\n").expect("ignore file");
        let policy = WorkspaceSourcePolicy::build(
            root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::new(Vec::new(), vec!["excluded/**".to_owned()], true),
            &TextFileInclusion::default(),
        )
        .expect("source policy");
        let set_mode = |mode| {
            for folder in ["shown", "ignored", "excluded"] {
                fs::set_permissions(root.join(folder), fs::Permissions::from_mode(mode))
                    .expect("folder permissions");
            }
        };
        set_mode(0o000);
        let walked = policy.visible_paths_and_closed_folders();
        set_mode(0o755);
        let (paths, closed) = walked.expect("a closed folder does not stop the walk");
        assert!(paths.contains(&project("lib.rs")), "{paths:?}");
        assert_eq!(closed, [project("shown")]);
    }

    #[test]
    fn test_read_file_classifies_source_path_and_filesystem_failures() {
        let directory = fixture();
        let parser = RustSyntaxProvider::default();
        let limits = WorkspaceIndexLimits::default();
        let mut bytes = 0;
        let missing = directory.path().join("missing.rs");
        assert_eq!(
            read_file(directory.path(), &missing, &parser, limits, &mut bytes)
                .expect_err("missing source")
                .slug(),
            errors::index::workspace_filesystem::SLUG,
        );

        let outside = tempfile::tempdir().expect("outside directory");
        let outside_file = outside.path().join("outside.rs");
        fs::write(&outside_file, "fn outside() {}").expect("outside source");
        assert_eq!(
            read_file(directory.path(), &outside_file, &parser, limits, &mut bytes,)
                .expect_err("outside project path")
                .slug(),
            errors::index::workspace_invalid_path::SLUG,
        );

        let invalid = directory.path().join("src/invalid.rs");
        fs::write(&invalid, [0xff]).expect("invalid UTF-8");
        assert_eq!(
            read_file(directory.path(), &invalid, &parser, limits, &mut bytes)
                .expect_err("the file's own read refuses rather than returning empty content")
                .slug(),
            errors::index::workspace_invalid_source::SLUG,
        );

        let mut overflow = usize::MAX;
        assert_eq!(
            read_file(
                directory.path(),
                &directory.path().join("src/lib.rs"),
                &parser,
                limits,
                &mut overflow,
            )
            .expect_err("workspace byte overflow")
            .slug(),
            errors::index::workspace_workspace_too_large::SLUG,
        );
    }

    /// Builds a [`DiscoveredPaths`] with `source` classified as source and no text paths, for
    /// tests exercising [`capture_paths`] directly.
    fn source_only(source: Vec<PathBuf>) -> DiscoveredPaths {
        let provider = registry::provider_for_language(&rift_protocol::read::Language {
            name: "rust".to_owned(),
            dialect: None,
        })
        .expect("the shipped Rust provider");
        DiscoveredPaths {
            inputs: None,
            policy: None,
            source: source.into_iter().map(|path| (path, provider)).collect(),
            text: Vec::new(),
            lockfiles: Vec::new(),
            denied: BTreeSet::new(),
        }
    }

    #[test]
    fn file_byte_reads_stop_after_the_oversize_marker() {
        let limits = WorkspaceIndexLimits::new(5, 4, 100, 4).expect("limits");
        let mut reader = std::io::Cursor::new(b"123456789".as_slice());
        let bytes = super::read_file_bytes(&mut reader, Path::new("large.rs"), limits)
            .expect("the bounded prefix reads");
        assert_eq!(
            bytes, b"12345",
            "one excess byte proves the file is oversized"
        );
        assert_eq!(reader.position(), 5, "remaining bytes must not be consumed");

        let mut empty = std::io::empty();
        assert!(
            super::read_file_bytes(&mut empty, Path::new("empty.rs"), limits)
                .expect("empty file reads")
                .is_empty()
        );
    }

    #[test]
    fn file_byte_reads_preserve_errors_within_the_bound() {
        struct FailedReader;

        impl std::io::Read for FailedReader {
            fn read(&mut self, _buffer: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("capture read failed"))
            }
        }

        let limits = WorkspaceIndexLimits::new(5, 4, 100, 4).expect("limits");
        let directory = tempfile::tempdir().expect("workspace");
        let path = directory.path().join("failed.rs");
        fs::write(&path, "source").expect("existing source file");
        let error = super::read_file_bytes(FailedReader, &path, limits)
            .expect_err("a failed read must not become an omitted file");
        assert_eq!(error.slug(), errors::index::workspace_filesystem::SLUG);
        assert!(error.to_string().contains("failed.rs"), "{error}");
        assert!(
            rift_error::causes(&error)
                .iter()
                .any(|cause| cause.contains("capture read failed"))
        );
    }

    /// Captures `paths` below `root` with nothing recorded to reuse.
    fn captured_paths(
        root: &Path,
        paths: &DiscoveredPaths,
        limits: WorkspaceIndexLimits,
    ) -> Result<TreeCapture, RiftError> {
        capture_paths(root, paths, limits, &LastCapture::default()).map(|(captured, _)| captured)
    }

    #[test]
    fn test_capture_paths_counts_reused_lengths_against_the_workspace_bound() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = fs::canonicalize(directory.path()).expect("canonical root");
        let limits = WorkspaceIndexLimits::new(5, 8, 10, 4).expect("limits");
        let first = root.join("first.rs");
        let oversized = root.join("oversized.rs");
        fs::write(&first, b"123456").expect("first source");
        fs::write(&oversized, b"123456789").expect("oversized source");
        let both = source_only(vec![first.clone(), oversized.clone()]);
        if crate::capture::supports_stat_reuse(&root) {
            advance_capture_clock(&root, &[first.clone(), oversized.clone()]);
        }
        let (captured, last) =
            capture_paths(&root, &both, limits, &LastCapture::default()).expect("first fits");
        let alone =
            captured_paths(&root, &source_only(vec![first.clone()]), limits).expect("first alone");
        assert_eq!(captured, alone);
        let (_, next) = capture_paths(&root, &both, limits, &last).expect("nothing moved");
        assert_eq!(
            next.read_paths(),
            if crate::capture::supports_stat_reuse(&root) {
                0
            } else {
                2
            },
            "the left-out file stays omitted; supported filesystems reuse its recorded length"
        );
        let second = root.join("second.rs");
        fs::write(&second, b"123456").expect("second source");
        let all = source_only(vec![first, oversized, second]);
        let error = capture_paths(&root, &all, limits, &next).expect_err("workspace bound");
        assert_eq!(
            error.slug(),
            errors::index::workspace_workspace_too_large::SLUG,
            "a reused length still counts against workspace_bytes_max"
        );
    }

    #[test]
    fn test_refused_capture_retains_observations_and_recovers_after_input_changes() {
        // Issue #623: a deterministic byte refusal must not hash unchanged inputs again.
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("trace")
            .install()
            .expect("capture records");
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory
            .path()
            .canonicalize()
            .expect("canonical workspace");
        let paths = [root.join("first.rs"), root.join("second.rs")];
        for path in &paths {
            fs::write(path, b"//abc\n").expect("source");
        }
        if crate::capture::supports_stat_reuse(&root) {
            advance_capture_clock(&root, &paths);
        }
        let limits = WorkspaceIndexLimits::new(10, 8, 10, 4).expect("bounds");
        let capture = |limits, last: &mut LastCapture, cancelled: &(dyn Fn() -> bool + Sync)| {
            capture_visible_file_states_retaining_with_languages_cancellable(
                &root,
                limits,
                &SourceVisibility::default(),
                (
                    &TextFileInclusion::default(),
                    &LanguageFileSelections::default(),
                ),
                (empty_publication(), last),
                cancelled,
            )
        };
        let mut last = LastCapture::default();
        let first = capture(limits, &mut last, &|| false).expect_err("aggregate refusal");
        let records = drain.queued_records();
        let refused = records
            .iter()
            .find(|record| record.message() == "capture.read")
            .expect("the refused read records its outcome");
        let fields: serde_json::Value =
            serde_json::from_str(refused.fields()).expect("record fields");
        assert_eq!(fields["status.code"], "Error");
        assert_eq!(fields["error.type"], first.slug().as_str());
        assert_eq!(
            first.slug(),
            errors::index::workspace_workspace_too_large::SLUG
        );
        assert_eq!(last.read_paths(), 2);
        let repeated = capture(limits, &mut last, &|| false).expect_err("same aggregate refusal");
        assert_eq!(repeated.slug(), first.slug());
        assert_eq!(repeated.to_string(), first.to_string());
        assert_eq!(
            last.read_paths(),
            if crate::capture::supports_stat_reuse(&root) {
                0
            } else {
                2
            }
        );

        let raised = WorkspaceIndexLimits::new(10, 8, 12, 4).expect("raised bound");
        assert!(capture(raised, &mut last, &|| false).is_ok());
        assert_eq!(
            last.read_paths(),
            2,
            "changed limits do not reuse an old capture"
        );
        let cancelled = capture(limits, &mut last, &|| true).expect_err("cancelled capture");
        assert_eq!(cancelled.slug(), errors::index::workspace_cancelled::SLUG);
        fs::write(&paths[0], b"//\n").expect("shrink earlier source");
        let repaired = capture(limits, &mut last, &|| false).expect("input now fits");
        let mut cold = LastCapture::default();
        assert_eq!(
            repaired,
            capture(limits, &mut cold, &|| false).expect("cold capture")
        );
        fs::remove_file(&paths[1]).expect("remove excess source");
        assert_eq!(
            capture(limits, &mut last, &|| false)
                .expect("removed input fits")
                .0
                .changes()
                .len(),
            1
        );
        fs::write(root.join("raw.bin"), b"raw\0").expect("unindexed visible file");
        let (indexed, visible) =
            capture(limits, &mut last, &|| false).expect("complete visible capture");
        assert_eq!(indexed.changes().len(), 1);
        assert_eq!(visible.len(), 2);
    }

    #[test]
    fn test_capture_paths_preserves_bound_and_path_failures() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = fs::canonicalize(directory.path()).expect("canonical root");
        let limits = WorkspaceIndexLimits::new(5, 8, 10, 4).expect("limits");

        let missing = root.join("missing.rs");
        let error =
            captured_paths(&root, &source_only(vec![missing]), limits).expect_err("missing source");
        assert_eq!(
            error.slug(),
            errors::index::workspace_changed_during_capture::SLUG
        );
        assert!(
            !rift_error::causes(&error).is_empty(),
            "the missing path keeps its operating-system cause"
        );

        let oversized = root.join("oversized.rs");
        fs::write(&oversized, b"123456789").expect("oversized source");
        let captured = captured_paths(&root, &source_only(vec![oversized]), limits)
            .expect("oversized source is omitted");
        assert!(captured.is_current());

        let first = root.join("first.rs");
        let second = root.join("second.rs");
        fs::write(&first, b"123456").expect("first source");
        fs::write(&second, b"123456").expect("second source");
        let error = captured_paths(&root, &source_only(vec![first, second]), limits)
            .expect_err("workspace bound");
        assert_eq!(
            error.slug(),
            errors::index::workspace_workspace_too_large::SLUG
        );

        let outside = tempfile::NamedTempFile::new().expect("outside source");
        fs::write(outside.path(), b"fn x(){}").expect("outside bytes");
        let error = captured_paths(
            &root,
            &source_only(vec![outside.path().to_path_buf()]),
            limits,
        )
        .expect_err("outside path");
        assert_eq!(error.slug(), errors::index::workspace_invalid_path::SLUG);

        // Unlike every other case above, invalid UTF-8 does not fail the capture: the file
        // is omitted from the file_key set instead, matching what a build omits from the
        // index over the same tree.
        let invalid = root.join("invalid.rs");
        fs::write(&invalid, [0xff]).expect("invalid source");
        let captured = captured_paths(&root, &source_only(vec![invalid]), limits)
            .expect("invalid UTF-8 is omitted rather than failing the capture");
        assert!(captured.is_current(), "the invalid file reads as left out");
    }

    #[test]
    fn test_capture_paths_applies_per_file_bound_to_every_file_class() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = fs::canonicalize(directory.path()).expect("canonical root");
        // file_bytes_max is 4. Every file class shares this bound.
        let limits = WorkspaceIndexLimits::new(5, 4, 1_000, 4).expect("limits");
        let big_text = root.join("big.md");
        fs::write(&big_text, b"much larger than four bytes").expect("big text file");
        let paths = DiscoveredPaths {
            inputs: None,
            policy: None,
            source: Vec::new(),
            text: vec![big_text],
            lockfiles: Vec::new(),
            denied: BTreeSet::new(),
        };
        let captured = captured_paths(&root, &paths, limits)
            .expect("a text file over file_bytes_max is omitted");
        assert!(captured.is_current());

        let tight = WorkspaceIndexLimits::new(5, 4, 10, 4).expect("limits");
        let over_workspace = root.join("over.md");
        fs::write(&over_workspace, b"still more than ten bytes total").expect("oversized text");
        let paths = DiscoveredPaths {
            inputs: None,
            policy: None,
            source: Vec::new(),
            text: vec![over_workspace],
            lockfiles: Vec::new(),
            denied: BTreeSet::new(),
        };
        let captured =
            captured_paths(&root, &paths, tight).expect("the per-file bound applies first");
        assert!(captured.is_current());
    }

    #[test]
    fn test_capture_paths_text_class_omits_invalid_utf8_rather_than_refusing() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = fs::canonicalize(directory.path()).expect("canonical root");
        let limits = WorkspaceIndexLimits::default();
        let invalid = root.join("invalid.md");
        fs::write(&invalid, [0xff, 0xfe]).expect("invalid text bytes");
        let paths = DiscoveredPaths {
            inputs: None,
            policy: None,
            source: Vec::new(),
            text: vec![invalid],
            lockfiles: Vec::new(),
            denied: BTreeSet::new(),
        };
        let captured = captured_paths(&root, &paths, limits)
            .expect("invalid UTF-8 text is omitted rather than failing the capture");
        assert!(
            captured.is_current(),
            "the invalid text file reads as left out"
        );
    }

    #[test]
    fn test_descendant_inclusion_refuses_paths_outside_root() {
        let directory = fixture();
        let policy = WorkspaceSourcePolicy::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
        )
        .expect("source policy");
        assert!(!policy.may_include_descendant(Path::new("/rift-elsewhere")));
    }

    #[test]
    fn test_hard_floor_refuses_event_paths_outside_root() {
        assert!(!hard_floor_includes_path(
            Path::new("/rift-workspace"),
            Path::new("/rift-elsewhere/lib.rs")
        ));
    }

    #[test]
    fn test_gitignore_files_beyond_the_file_bound_are_refused() {
        let directory = fixture();
        fs::write(directory.path().join(".gitignore"), "target\n").expect("root ignore");
        fs::write(directory.path().join("src/.gitignore"), "generated\n").expect("nested ignore");
        let tight = WorkspaceIndexLimits::new(1, 4_096, 65_536, 8).expect("bounds");
        let error = WorkspaceSourcePolicy::build(
            directory.path(),
            tight,
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
        )
        .expect_err("second ignore file must breach the file bound");
        assert_eq!(error.slug(), errors::index::workspace_too_many_files::SLUG);
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_gitignore_leaves_its_files_visible() {
        use std::os::unix::fs::PermissionsExt as _;
        let directory = fixture();
        let ignore = directory.path().join(".gitignore");
        fs::write(&ignore, "hidden\n").expect("ignore fixture");
        fs::set_permissions(&ignore, fs::Permissions::from_mode(0o000)).expect("revoke read");
        let policy = WorkspaceSourcePolicy::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
        )
        .expect("an unreadable ignore file supplies no rules");
        fs::set_permissions(&ignore, fs::Permissions::from_mode(0o644)).expect("restore read");
        let hidden = directory.path().join("hidden");
        assert!(policy.visible(&hidden));
        let readable = WorkspaceSourcePolicy::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
        )
        .expect("readable ignore file");
        assert!(!readable.visible(&hidden));
    }

    #[test]
    fn test_build_applies_visibility_once_to_baseline_catalog() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        fs::create_dir_all(directory.path().join("docs/generated")).expect("directories");
        fs::write(directory.path().join(".gitignore"), "docs/ignored.md\n").expect("ignore file");
        fs::write(directory.path().join("docs/guide.md"), "guide body").expect("guide");
        fs::write(directory.path().join("docs/notes.mdx"), "notes body").expect("notes");
        fs::write(directory.path().join("docs/ignored.md"), "ignored body").expect("ignored");
        fs::write(
            directory.path().join("docs/generated/gen.md"),
            "generated body",
        )
        .expect("generated");
        let visibility =
            SourceVisibility::new(Vec::new(), vec!["docs/generated/**".to_owned()], true);
        let index = WorkspaceIndex::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &visibility,
            &TextFileInclusion::default(),
        )
        .expect("workspace index");
        let text_paths: Vec<&str> = index
            .text_files()
            .map(|file| file.path().as_str())
            .collect();
        assert_eq!(
            text_paths,
            [".gitignore", "docs/guide.md", "docs/notes.mdx"],
            "every visible path no language claims joins the text catalog"
        );
        let source_paths: Vec<&str> = index.files().map(|file| file.path().as_str()).collect();
        assert_eq!(source_paths, ["docs/guide.md", "docs/notes.mdx"]);
    }

    /// A workspace that gives a shipped language a nonstandard pattern gets syntax
    /// facts at that extension, and loses them at the extension the provider
    /// declares - a present `include` replaces the shipped patterns.
    #[test]
    fn test_configured_include_routes_a_nonstandard_extension_to_a_shipped_provider() {
        use rift_protocol::configuration::{LanguageConfiguration, WorkspaceConfiguration};
        use rift_protocol::read::PathPattern;

        let directory = tempfile::tempdir().expect("temporary workspace");
        fs::write(
            directory.path().join("component.rsx"),
            "pub fn beacon() {}\n",
        )
        .expect("nonstandard extension");
        fs::write(directory.path().join("plain.rs"), "pub fn plain() {}\n").expect("rust file");

        let mut configuration = WorkspaceConfiguration::default();
        configuration.languages.insert(
            "rust".to_owned(),
            LanguageConfiguration {
                include: Some(vec![PathPattern("**/*.rsx".to_owned())]),
                ..LanguageConfiguration::default()
            },
        );
        let index = WorkspaceIndex::build_with_languages(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::from(&configuration),
            &LanguageFileSelections::from(&configuration),
        )
        .expect("workspace index");

        let source_paths: Vec<&str> = index.files().map(|file| file.path().as_str()).collect();
        assert_eq!(
            source_paths,
            ["component.rsx"],
            "the configured pattern replaces the shipped one"
        );
        let component = index
            .file(&ProjectPath::new("component.rsx").expect("project path"))
            .expect("the nonstandard extension is indexed as source");
        assert!(
            component
                .syntax()
                .symbols()
                .iter()
                .any(|symbol| symbol.name == "beacon"),
            "the shipped Rust provider parses the configured extension"
        );
        let text_paths: Vec<&str> = index
            .text_files()
            .map(|file| file.path().as_str())
            .collect();
        assert_eq!(
            text_paths,
            ["component.rsx", "plain.rs"],
            "the file the pattern dropped falls through to the text lane"
        );
    }

    /// `[source]` decides visibility before any language entry is consulted, so a
    /// language `include` cannot reach an excluded path.
    #[test]
    fn test_source_exclusion_wins_over_a_language_include() {
        use rift_protocol::configuration::{LanguageConfiguration, WorkspaceConfiguration};
        use rift_protocol::read::PathPattern;

        let directory = tempfile::tempdir().expect("temporary workspace");
        fs::create_dir_all(directory.path().join("vendor")).expect("directories");
        fs::write(
            directory.path().join("vendor/copy.rsx"),
            "pub fn vendored() {}\n",
        )
        .expect("excluded candidate");
        fs::write(directory.path().join("own.rsx"), "pub fn own() {}\n").expect("own candidate");

        let mut configuration = WorkspaceConfiguration::default();
        configuration.languages.insert(
            "rust".to_owned(),
            LanguageConfiguration {
                include: Some(vec![PathPattern("**/*.rsx".to_owned())]),
                ..LanguageConfiguration::default()
            },
        );
        let visibility = SourceVisibility::new(Vec::new(), vec!["vendor/**".to_owned()], true);
        let index = WorkspaceIndex::build_with_languages(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &visibility,
            &TextFileInclusion::from(&configuration),
            &LanguageFileSelections::from(&configuration),
        )
        .expect("workspace index");

        let source_paths: Vec<&str> = index.files().map(|file| file.path().as_str()).collect();
        assert_eq!(
            source_paths,
            ["own.rsx"],
            "an excluded path stays out whatever a language entry claims"
        );
        let text_paths: Vec<&str> = index
            .text_files()
            .map(|file| file.path().as_str())
            .collect();
        assert_eq!(
            text_paths,
            ["own.rsx"],
            "the excluded path joins no lane at all"
        );
    }

    /// Two entries claiming one current path refuse the workspace candidate, so
    /// the conflict is met before publication and names the path and both keys.
    #[test]
    fn test_two_entries_claiming_one_path_refuse_the_workspace_candidate() {
        use rift_protocol::configuration::{LanguageConfiguration, WorkspaceConfiguration};
        use rift_protocol::read::PathPattern;

        let directory = tempfile::tempdir().expect("temporary workspace");
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n").expect("source file");

        let mut configuration = WorkspaceConfiguration::default();
        configuration.languages.insert(
            "python".to_owned(),
            LanguageConfiguration {
                include: Some(vec![PathPattern("**/*.rs".to_owned())]),
                ..LanguageConfiguration::default()
            },
        );
        let error = WorkspaceIndex::build_with_languages(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::from(&configuration),
            &LanguageFileSelections::from(&configuration),
        )
        .expect_err("a path two entries claim must refuse the candidate");

        assert_eq!(
            error.slug(),
            errors::index::workspace_language_match_conflict::SLUG
        );
        let message = error.to_string();
        assert!(
            message.contains("rust") && message.contains("python"),
            "the refusal names both entries: {message}"
        );
        assert!(
            error.context().any(|(_, value)| value.contains("lib.rs")),
            "the refusal names the conflicting path: {error:?}"
        );
    }

    /// A watcher reports the root in whatever spelling it was handed, and on macOS a
    /// temporary directory is reached through a symlink. The configuration file has to
    /// be recognized under that spelling too, or a workspace there rebuilds its whole
    /// tree for every `rift.toml` write.
    #[cfg(unix)]
    #[test]
    fn test_the_configuration_file_is_recognized_through_a_symlinked_root() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        let real = directory.path().join("workspace");
        fs::create_dir(&real).expect("workspace directory");
        fs::write(real.join("rift.toml"), "[source]\n").expect("configuration file");
        fs::write(real.join("lib.rs"), "pub fn beacon() {}\n").expect("source file");
        let linked = directory.path().join("linked");
        unix_fs::symlink(&real, &linked).expect("root symlink");

        let policy = WorkspaceSourcePolicy::build(
            &linked,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("source policy");

        assert!(
            policy.is_workspace_configuration(&linked.join("rift.toml")),
            "the watched spelling names the same configuration file"
        );
        let canonical = fs::canonicalize(&real).expect("canonical workspace");
        assert!(
            policy.is_workspace_configuration(&canonical.join("rift.toml")),
            "so does the canonical spelling"
        );
        assert!(
            !policy.is_workspace_configuration(&linked.join("lib.rs")),
            "no other file is the configuration file"
        );
        assert!(
            policy.decides_inclusion(&linked.join("rift.toml")),
            "writing it decides what the workspace includes"
        );
    }

    /// Provider facts enrich the baseline content unit under the same file path.
    #[test]
    fn test_build_indexes_a_markdown_file_as_source_and_one_content_unit() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        fs::write(
            directory.path().join("README.md"),
            "# Install\n\nRun the beacon.\n",
        )
        .expect("markdown fixture");
        let index = WorkspaceIndex::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("workspace index");

        assert_eq!(index.file_count(), 1, "the provider must publish syntax");
        assert_eq!(
            index.text_file_count(),
            1,
            "the baseline catalog must hold the same file once"
        );
        let units = index.index_documents();
        assert_eq!(
            units
                .iter()
                .filter(|unit| unit.kind() == DocumentKind::TextFile)
                .count(),
            1,
            "provider content must produce one whole-file unit: {units:#?}"
        );
        assert_eq!(
            units
                .iter()
                .filter(|unit| unit.kind() == DocumentKind::Symbol)
                .count(),
            1,
            "the heading remains a syntax fact: {units:#?}"
        );
        assert!(
            units
                .iter()
                .all(|unit| document_path(unit).as_str() == "README.md"),
            "syntax and content facts must share one file path: {units:#?}"
        );
    }

    #[test]
    fn test_build_indexes_json_and_yaml_as_content_and_syntax() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        fs::write(
            directory.path().join("config.json"),
            "{\"server\": {\"port\": 8080}}\n",
        )
        .expect("json fixture");
        fs::write(directory.path().join("deploy.yml"), "retries: 3\n").expect("yaml fixture");
        fs::create_dir_all(directory.path().join(".rift")).expect("state directory");
        fs::write(
            directory.path().join(".rift/server.json"),
            "{\"port\": 1}\n",
        )
        .expect("state file");
        let index = WorkspaceIndex::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("workspace index");
        let source_paths: Vec<&str> = index.files().map(|file| file.path().as_str()).collect();
        assert_eq!(source_paths, ["config.json", "deploy.yml"]);
        assert_eq!(index.text_file_count(), 2);
        let units = index.index_documents();
        let identities: Vec<&str> = units
            .iter()
            .map(|document| document.identity().as_str())
            .collect();
        assert!(identities.contains(&"rift://declaration/json/config.json/server"));
        assert!(identities.contains(&"rift://declaration/yaml/deploy.yml/retries"));
        assert_eq!(
            units
                .iter()
                .filter(|unit| unit.kind() == DocumentKind::TextFile)
                .count(),
            2
        );
    }

    #[test]
    fn test_build_omits_invalid_utf8_source_file_and_warns() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        fs::create_dir_all(directory.path().join("src")).expect("fixture directory");
        fs::write(directory.path().join("src/invalid.rs"), [0xff]).expect("invalid UTF-8 source");
        fs::write(directory.path().join("src/valid.rs"), "pub fn kept() {}\n")
            .expect("valid source");
        let index = WorkspaceIndex::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("one invalid source file must not fail the build");

        let invalid_path = ProjectPath::new("src/invalid.rs").expect("fixture path");
        let valid_path = ProjectPath::new("src/valid.rs").expect("fixture path");
        assert!(
            index.file(&invalid_path).is_none(),
            "the invalid source file is omitted from the index"
        );
        assert!(
            index.file(&valid_path).is_some(),
            "the valid source file remains available"
        );
        assert!(
            matches!(index.warnings(), [warning]
            if warning_matches(warning, &invalid_path, errors::index::workspace_invalid_source::SLUG)),
            "the build carries a warning naming the skipped file and its error"
        );
    }

    #[test]
    fn test_build_skips_visible_utf8_file_containing_nul_byte() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        fs::write(directory.path().join("artifact.txt"), b"note\0payload").expect("binary fixture");
        let index = WorkspaceIndex::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("binary file must not fail catalog build");
        let path = ProjectPath::new("artifact.txt").expect("fixture path");
        assert!(index.text_file(&path).is_none());
        assert_eq!(
            index.warnings(),
            &[WorkspaceIndexWarning::BinarySource(path)]
        );
    }

    #[test]
    fn test_build_skips_provider_files_that_fail_catalog_acceptance() {
        let directory = tempfile::tempdir().expect("workspace");
        fs::write(directory.path().join("binary.rs"), b"fn hidden() {}\0").expect("binary");
        fs::write(directory.path().join("large.rs"), vec![b'x'; 33]).expect("oversized");
        fs::write(directory.path().join("valid.rs"), "pub fn kept() {}\n").expect("valid");
        let limits = WorkspaceIndexLimits::new(3, 32, 1_024, 4).expect("limits");
        let index = WorkspaceIndex::build(
            directory.path(),
            limits,
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("invalid provider files must not hide valid file");
        assert!(
            index
                .file(&ProjectPath::new("binary.rs").expect("path"))
                .is_none()
        );
        assert!(
            index
                .file(&ProjectPath::new("large.rs").expect("path"))
                .is_none()
        );
        assert!(
            index
                .file(&ProjectPath::new("valid.rs").expect("path"))
                .is_some()
        );
        let large_path = ProjectPath::new("large.rs").expect("path");
        assert!(
            matches!(index.warnings(), [WorkspaceIndexWarning::BinarySource(binary), warning]
            if binary.as_str() == "binary.rs"
                && warning_matches(warning, &large_path, errors::index::workspace_file_too_large::SLUG))
        );
        assert_eq!(index.left_out_file_count(), 2);
    }

    #[test]
    fn binary_archive_does_not_stop_neighboring_source_or_raw_capture() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        let archive = project(
            "test/cli/install/registry/packages/no-deps-backward-tags/no-deps-backward-tags-1.0.0-rc.1.tgz",
        );
        let archive_path = root.join(archive.as_str());
        fs::create_dir_all(archive_path.parent().expect("archive directory"))
            .expect("archive directory");
        let bytes = b"archive\0bytes";
        fs::write(&archive_path, bytes).expect("binary archive");
        fs::write(root.join("valid.rs"), "pub fn kept() {}\n").expect("valid source");
        let index = indexed(root, &TextFileInclusion::default());
        assert!(index.file(&project("valid.rs")).is_some());
        assert_eq!(index.left_out_file_count(), 1);
        assert_eq!(
            index.warnings(),
            [WorkspaceIndexWarning::BinarySource(archive.clone())]
        );
        assert!(index.file_key(&archive).is_none());
        let archive_path = index.root().join(archive.as_str());
        let (first, captured) = captured_against(root, &index, &LastCapture::default());
        let raw = captured.captured(&archive_path).expect("captured archive");
        assert_eq!(raw.verdict(), crate::capture::Verdict::LeftOut);
        assert_eq!(raw.indexed_length(), None);
        assert_eq!(raw.stat().length, bytes.len() as u64);
        assert!(first.is_current(), "{first:?}");
        let (second, reused) = captured_against(root, &index, &captured);
        assert_eq!(second, first);
        assert_eq!(
            reused
                .captured(&archive_path)
                .expect("unchanged archive")
                .verdict(),
            raw.verdict()
        );
    }

    /// Parenthesis nesting past the shipped syntax depth bound of 512.
    const DEEP_NESTING: usize = 600;

    /// A Rust source whose syntax tree runs deeper than the provider accepts.
    fn deep_source() -> String {
        format!(
            "pub fn deep() -> i32 {{ {open}1{close} }}\n",
            open = "(".repeat(DEEP_NESTING),
            close = ")".repeat(DEEP_NESTING),
        )
    }

    /// The lexical store records each file's identity key beside its rows, so a file the
    /// build left out still needs one: without it, every later build would count that file
    /// as new and write it again.
    #[test]
    fn test_file_keys_name_every_file_the_build_held_or_left_out() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        fs::create_dir_all(root.join("src")).expect("fixture directory");
        fs::write(root.join("src/lib.rs"), "pub fn kept() {}\n").expect("source");
        fs::write(root.join("src/deep.rs"), deep_source()).expect("deep source");
        fs::write(root.join("notes.txt"), "plain notes\n").expect("text file");
        let index = indexed(
            root,
            &TextFileInclusion::new(vec!["**/*.txt".to_owned()], 1_024),
        );
        let file_keys = index.file_keys();
        let paths: Vec<&str> = file_keys.iter().map(|(path, _)| path.as_str()).collect();
        assert_eq!(
            paths,
            ["notes.txt", "src/deep.rs", "src/lib.rs"],
            "the text file, the file held as text, and the parsed file each carry a key"
        );
        for (path, file_key) in file_keys.iter() {
            assert_eq!(index.file_key(path), Some(&file_key));
        }
        let keys: BTreeSet<FileKey> = file_keys.iter().map(|(_, file_key)| file_key).collect();
        assert_eq!(keys.len(), 3, "each file carries its own key");
    }

    #[test]
    fn test_build_holds_a_file_past_a_syntax_bound_as_text_and_keeps_the_rest() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        fs::create_dir_all(root.join("src")).expect("fixture directory");
        fs::write(root.join("src/lib.rs"), "pub fn kept() {}\n").expect("source");
        fs::write(root.join("src/deep.rs"), deep_source()).expect("deep source");
        let index = indexed(root, &TextFileInclusion::default());
        let deep = ProjectPath::new("src/deep.rs").expect("path");
        assert!(index.file(&deep).is_none(), "the deep file is not parsed");
        assert_eq!(
            index.text_file(&deep).map(TextSourceFile::content),
            Some(deep_source().as_str()),
            "the deep file is held as text"
        );
        assert!(has_symbol(&index, "kept"), "the normal file still serves");
        assert_eq!(index.file_count(), 1);
        assert_eq!(index.left_out_file_count(), 1);
        // A request-time capture reads the deep file without parsing it, so the index
        // keeps that file's record or every read would see a tree that never settles.
        let capture = capture_changes(
            root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &index,
        )
        .expect("the capture must read the tree");
        assert!(capture.is_current(), "{capture:?}");
        assert_eq!(
            index
                .held_bytes()
                .get(&deep)
                .map(|(bytes, _)| bytes.as_str()),
            Some(deep_source().as_str()),
            "the unparsed file's bytes still resolve an observation"
        );
        assert!(matches!(index.warnings(), [warning]
            if warning_matches(warning, &deep, errors::syntax::too_deep::SLUG)));
    }

    #[test]
    fn test_rebuild_holds_a_file_turned_deep_as_text_and_parses_it_again_once_repaired() {
        let directory = fixture();
        let root = directory.path();
        let index = indexed(root, &TextFileInclusion::default());
        let lib_path = ProjectPath::new("src/lib.rs").expect("path");
        assert!(index.file(&lib_path).is_some());

        fs::write(root.join("src/lib.rs"), deep_source()).expect("deep source");
        let changes = resolved(&index, root, &["src/lib.rs"]);
        let deep = index
            .rebuilt(&changes)
            .expect("one deep file must not fail rebuild");
        assert!(deep.file(&lib_path).is_none());
        assert_eq!(
            deep.text_file(&lib_path).map(TextSourceFile::content),
            Some(deep_source().as_str())
        );
        assert_eq!(deep.left_out_file_count(), 1);
        assert_eq!(
            deep.held_bytes()
                .get(&lib_path)
                .map(|(bytes, _)| bytes.as_str()),
            Some(deep_source().as_str())
        );
        assert!(matches!(deep.warnings(), [warning]
            if warning_matches(warning, &lib_path, errors::syntax::too_deep::SLUG)));

        fs::write(root.join("src/lib.rs"), "pub struct Rift;\n").expect("repaired source");
        let changes = resolved(&deep, root, &["src/lib.rs"]);
        let repaired = deep
            .rebuilt(&changes)
            .expect("the repaired file must rebuild");
        assert!(
            repaired.file(&lib_path).is_some(),
            "the repaired file is parsed again"
        );
        assert_eq!(repaired.left_out_file_count(), 0);
        assert!(
            capture_changes(
                root,
                WorkspaceIndexLimits::default(),
                &SourceVisibility::default(),
                &repaired,
            )
            .expect("the capture must read the tree")
            .is_current()
        );
    }

    /// A long declaration retains its physical address even when its logical identity
    /// is unavailable.
    fn wide_source() -> String {
        format!("pub struct {};\n", "S".repeat(8_192))
    }

    #[test]
    fn test_force_include_preserves_read_warnings_and_complete_source() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        fs::write(root.join("kept.rs"), "pub fn kept() {}\n").expect("baseline source");
        let limits = WorkspaceIndexLimits::new(16, 16_384, 131_072, 8).expect("bounds");
        let index = WorkspaceIndex::build(
            root,
            limits,
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("baseline index");
        fs::create_dir(root.join("forced")).expect("request directory");
        fs::write(root.join("forced/invalid.rs"), [0xff]).expect("invalid UTF-8 source");
        fs::write(root.join("forced/binary.rs"), [0]).expect("binary source");
        fs::write(root.join("forced/large.rs"), "x".repeat(16_385)).expect("oversized source");
        fs::write(root.join("forced/wide.rs"), wide_source()).expect("complete wide source");
        fs::write(root.join("forced/normal.rs"), "pub fn normal() {}\n").expect("normal source");
        let selected = index
            .force_include_index(&["forced/**".to_owned()], 16)
            .expect("one refused file does not stop selected source");
        assert_eq!(selected.warnings().len(), 3);
        assert!(selected.warnings().iter().any(|warning| matches!(warning,
            WorkspaceIndexWarning::InvalidUtf8Source { path, .. } if path.as_str() == "forced/invalid.rs")));
        assert!(selected.warnings().iter().any(|warning| matches!(warning,
            WorkspaceIndexWarning::BinarySource(path) if path.as_str() == "forced/binary.rs")));
        assert!(selected.warnings().iter().any(|warning| matches!(warning,
            WorkspaceIndexWarning::FileTooLarge { path, .. } if path.as_str() == "forced/large.rs")));
        let wide = ProjectPath::new("forced/wide.rs").expect("selected path");
        assert_eq!(
            selected.file(&wide).expect("wide source retained").source(),
            wide_source()
        );
        assert_eq!(
            selected
                .text_file(&wide)
                .expect("wide text retained")
                .content(),
            wide_source()
        );
        assert!(
            has_symbol(&selected, "normal"),
            "other selected files still serve"
        );
        assert!(has_symbol(&index, "kept"), "baseline file still serves");
        let refused_bound = index
            .force_include_index(&["forced/**".to_owned()], 2)
            .expect_err("refused matches still spend the selected file bound");
        assert_eq!(
            refused_bound.slug(),
            errors::index::workspace_too_many_files::SLUG
        );

        assert!(selected.semantics.graph().records().iter().any(
            |record| record.identity().is_none()
                && record.contributions().iter().any(|key| {
                    selected
                        .semantics
                        .graph()
                        .contribution(key)
                        .and_then(rift_core::Contribution::facts)
                        .is_some_and(|facts| facts.name().len() == 8_192)
                })
        ));
    }

    #[test]
    fn test_build_keeps_exact_bound_names_with_unresolved_logical_identity() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        fs::create_dir_all(root.join("src")).expect("fixture directory");
        fs::write(root.join("src/lib.rs"), "pub fn kept() {}\n").expect("source");
        fs::write(root.join("src/wide.rs"), wide_source()).expect("wide source");
        let index = indexed(root, &TextFileInclusion::default());
        let wide = ProjectPath::new("src/wide.rs").expect("path");
        let held = index
            .file(&wide)
            .expect("valid exact-bound source stays indexed");
        assert_eq!(held.source(), wide_source());
        assert!(
            index.text_file(&wide).is_some(),
            "the original source remains in the text catalog"
        );
        assert!(has_symbol(&index, "kept"), "the normal file still serves");
        assert_eq!(index.file_count(), 2);
        assert_eq!(index.left_out_file_count(), 0);
        assert!(index.warnings().is_empty());
        let records = index.semantics.graph().records();
        assert!(records.iter().any(|record| record.identity().is_none()
            && record.contributions().iter().any(|key| {
                index
                    .semantics
                    .graph()
                    .contribution(key)
                    .and_then(rift_core::Contribution::facts)
                    .is_some_and(|facts| facts.name().len() == 8_192)
            })));
        let capture = capture_changes(
            root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &index,
        )
        .expect("the capture must read the tree");
        assert!(capture.is_current(), "{capture:?}");
        assert_eq!(
            index
                .held_bytes()
                .get(&wide)
                .map(|(bytes, _)| bytes.as_str()),
            Some(wide_source().as_str()),
            "the left-out file's bytes still resolve an observation"
        );
    }

    #[test]
    fn test_rebuild_keeps_exact_bound_source_and_restores_established_identity_when_repaired() {
        let directory = fixture();
        let root = directory.path();
        let index = indexed(root, &TextFileInclusion::default());
        let lib_path = ProjectPath::new("src/lib.rs").expect("path");

        fs::write(root.join("src/lib.rs"), wide_source()).expect("wide source");
        let changes = resolved(&index, root, &["src/lib.rs"]);
        let wide = index
            .rebuilt(&changes)
            .expect("one unresolved identity must not fail rebuild");
        assert_eq!(
            wide.file(&lib_path).expect("source held").source(),
            wide_source()
        );
        assert!(wide.text_file(&lib_path).is_some());
        assert_eq!(wide.left_out_file_count(), 0);
        assert!(wide.warnings().is_empty());
        assert!(
            wide.semantics
                .graph()
                .records()
                .iter()
                .any(|record| record.identity().is_none())
        );
        assert!(
            capture_changes(
                root,
                WorkspaceIndexLimits::default(),
                &SourceVisibility::default(),
                &wide,
            )
            .expect("the capture must read the tree")
            .is_current()
        );

        fs::write(root.join("src/lib.rs"), "pub struct Rift;\n").expect("repaired source");
        let changes = resolved(&wide, root, &["src/lib.rs"]);
        let repaired = wide
            .rebuilt(&changes)
            .expect("the repaired file must rebuild");
        assert!(repaired.file(&lib_path).is_some());
        assert_eq!(repaired.left_out_file_count(), 0);
        assert!(has_symbol(&repaired, "Rift"));
    }

    /// A provider error leaves a file out only when one document's Contribution was
    /// refused; an error raised elsewhere fails the build.
    #[test]
    fn test_left_out_file_names_a_refused_contribution_and_no_other_provider_fault() {
        let path = ProjectPath::new("src/wide.rs").expect("path");
        let error = errors::index::workspace_provider()
            .path(Path::new("/workspace/src/wide.rs"))
            .cause(rift_core::SourceRange::new(1, 0).expect_err("a reversed range is refused"))
            .error();
        assert_eq!(
            error_path(&error),
            Some(Path::new("/workspace/src/wide.rs").to_path_buf())
        );
        let Some(WorkspaceIndexWarning::Contribution {
            path: warning_path,
            error: warning_error,
        }) = left_out_file(error, path.clone()).expect("contribution is a left-out warning")
        else {
            panic!("contribution refusal leaves file out")
        };
        assert_eq!(warning_path, path);
        assert!(
            source_rift_error(&warning_error)
                .is_some_and(|source| source.context().any(|(key, _)| key == "field"))
        );

        let elsewhere = rift_core::SourceRange::new(1, 0)
            .expect_err("a reversed range is refused")
            .with(ctx::operation("index.normalize"));
        assert!(left_out_file(elsewhere, path).is_err());
    }

    #[test]
    fn catalog_and_syntax_share_source_until_last_reader_releases_it() {
        let path = ProjectPath::new("src/shared.rs").expect("path");
        let text = TextSourceFile::from_content(path, "pub fn original() {}\n".to_owned());
        let owner = Arc::downgrade(&text.content);
        let file = indexed_file_from_catalog(
            &text,
            Path::new("src/shared.rs"),
            &RustSyntaxProvider::default(),
            SyntaxLimits::default(),
        )
        .expect("source parses");
        assert_eq!(text.content().as_ptr(), file.source().as_ptr());
        let retained = file.clone();
        assert_eq!(retained.source().as_ptr(), file.source().as_ptr());
        drop(text);
        drop(file);
        assert_eq!(retained.source(), "pub fn original() {}\n");
        assert_eq!(retained.syntax().symbols()[0].name, "original");
        assert!(owner.upgrade().is_some(), "the last reader owns the source");
        drop(retained);
        assert!(
            owner.upgrade().is_none(),
            "no cache keeps released source alive"
        );
    }

    #[test]
    fn test_left_out_file_names_the_per_file_faults_and_no_other() {
        let path = ProjectPath::new("src/deep.rs").expect("path");
        let context = Path::new("src/deep.rs");
        let too_large = errors::index::workspace_file_too_large()
            .path(context)
            .field("source.file_bytes")
            .observed(64_usize)
            .maximum(32_usize)
            .error();
        assert!(matches!(
            left_out_file(too_large, path.clone()),
            Ok(Some(WorkspaceIndexWarning::FileTooLarge { .. }))
        ));
        let invalid_bytes = Vec::from([0xff_u8]);
        let invalid_source =
            std::str::from_utf8(&invalid_bytes).expect_err("invalid utf-8 fixture");
        let invalid = errors::index::workspace_invalid_source()
            .path(context)
            .source(invalid_source)
            .error();
        let warning = left_out_file(invalid, path.clone())
            .expect("invalid UTF-8 is a file omission")
            .expect("invalid UTF-8 names a warning");
        assert!(matches!(
            &warning,
            WorkspaceIndexWarning::InvalidUtf8Source { .. }
        ));
        assert_eq!(warning.reason(), "holds bytes that are not valid UTF-8");
        let other = errors::index::workspace_workspace_too_large()
            .field("source.workspace_bytes")
            .observed(64_usize)
            .maximum(32_usize)
            .error();
        assert!(left_out_file(other, path.clone()).is_err());
        let source = errors::index::workspace_syntax()
            .path(context)
            .source(std::io::Error::other("provider refused"))
            .error();
        assert!(
            left_out_file(source, path.clone()).is_err(),
            "a standard source without a syntax bound stays failure"
        );
        let syntax = errors::index::workspace_syntax()
            .path(context)
            .cause(
                errors::syntax::source_too_large()
                    .source_bytes(2_u64)
                    .source_bytes_max(1_u64)
                    .error(),
            )
            .error();
        assert!(
            matches!(
                left_out_file(syntax, path.clone()),
                Ok(Some(WorkspaceIndexWarning::SyntaxTooLarge { .. }))
            ),
            "syntax bound cause becomes a warning"
        );
    }

    #[test]
    fn test_a_file_past_a_syntax_limit_keeps_its_text_and_names_the_setting() {
        let path = ProjectPath::new("src/deep.rs").expect("path");
        let context = Path::new("src/deep.rs");
        let inline_ranges = errors::syntax::too_many_markdown_inline_ranges()
            .path(context)
            .observed(2_u64)
            .inline_ranges_max(1_u64)
            .error();
        let elements = errors::syntax::too_many_syntax_elements()
            .path(context)
            .syntax_elements_max(1_u64)
            .error();
        let depth = errors::syntax::too_deep()
            .path(context)
            .syntax_depth_max(1_u64)
            .error();
        for (bound, key) in [
            (elements, Some("max_syntax_elements")),
            (depth, Some("max_depth")),
            (inline_ranges, None),
            (
                errors::syntax::facts_count_exceeded().error(),
                Some("max_syntax_elements"),
            ),
            (
                errors::syntax::facts_depth_exceeded().error(),
                Some("max_depth"),
            ),
            (
                errors::syntax::facts_source_too_large().error(),
                Some("max_file"),
            ),
            (
                errors::syntax::facts_text_exceeded().error(),
                Some("max_file"),
            ),
        ] {
            let refused = errors::index::workspace_syntax()
                .path(context)
                .cause(bound)
                .error();
            let warning = left_out_file(refused, path.clone())
                .expect("a syntax bound is a file omission")
                .expect("a syntax bound names a warning");
            assert!(warning.holds_text(), "{warning:?}");
            assert_eq!(warning.syntax_limit_key(), key, "{warning:?}");
        }
    }

    #[test]
    fn test_a_refused_byte_count_leaves_the_file_out_with_its_error() {
        let path = ProjectPath::new("src/deep.rs").expect("path");
        let context = Path::new("src/deep.rs");
        let strict = SyntaxLimits::new(1, 1, 1).expect("positive bounds");
        let text = TextSourceFile::from_content(path.clone(), "pub fn deep() {}\n".to_owned());
        let refused =
            indexed_file_from_catalog(&text, context, &RustSyntaxProvider::default(), strict)
                .expect_err("the syntax byte bound refuses the file");
        let Some(WorkspaceIndexWarning::SyntaxTooLarge {
            path: warning_path,
            error,
        }) = left_out_file(refused, path.clone()).expect("syntax bound is a warning")
        else {
            panic!("syntax bound leaves file out")
        };
        assert_eq!(warning_path, path);
        assert_eq!(
            source_rift_error(&error).map(RiftError::slug),
            Some(errors::syntax::source_too_large::SLUG)
        );
    }

    /// A provider failing outside its bounds: the fault is not one that leaves the file
    /// out, so the read keeps failing the build.
    #[derive(Debug)]
    struct RefusingProvider {
        language: rift_protocol::read::Language,
    }

    impl SyntaxProvider for RefusingProvider {
        fn language(&self) -> &rift_protocol::read::Language {
            &self.language
        }

        fn analyze(
            &self,
            _source: SyntaxSource<'_>,
            _limits: SyntaxLimits,
        ) -> Result<SyntaxDocument, RiftError> {
            errors::index::workspace_provider().fail()
        }

        fn syntax_element_kinds(&self, _kind: &str) -> Vec<rift_protocol::read::SyntaxKind> {
            Vec::new()
        }
    }

    #[test]
    fn test_syntax_read_keeps_failing_the_build_on_a_provider_fault_outside_its_bounds() {
        let path = ProjectPath::new("lib.rs").expect("valid path");
        let text = TextSourceFile::from_content(path.clone(), "pub fn beacon() {}\n".to_owned());
        let provider = RefusingProvider {
            language: rift_protocol::read::Language::from_identity_segment("rust")
                .expect("rust is a language"),
        };

        let Err(error) = syntax_read(
            &text,
            Path::new("/workspace/lib.rs"),
            &provider,
            SyntaxLimits::default(),
        ) else {
            panic!("a provider fault outside its bounds fails the build");
        };

        assert_eq!(error.slug(), errors::index::workspace_syntax::SLUG);
        assert!(left_out_file(error, path).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn test_permission_only_change_updates_captured_and_indexed_file_state() {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = tempfile::tempdir().expect("workspace");
        let path = directory.path().join("script.txt");
        let project_path = ProjectPath::new("script.txt").expect("path");
        let raw_path = ProjectPath::new("opaque.unknown").expect("opaque path");
        let raw = directory.path().join(raw_path.as_str());
        fs::write(&path, "run\n").expect("script");
        fs::write(&raw, b"opaque\0bytes").expect("raw file");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("permissions");
        fs::set_permissions(&raw, fs::Permissions::from_mode(0o644)).expect("raw permissions");
        let index = indexed(directory.path(), &TextFileInclusion::default());

        let visible = |last: &mut LastCapture| {
            capture_visible_file_states_retaining_with_languages_cancellable(
                directory.path(),
                WorkspaceIndexLimits::default(),
                &SourceVisibility::default(),
                (
                    &TextFileInclusion::default(),
                    &LanguageFileSelections::default(),
                ),
                (&index, last),
                &|| false,
            )
            .expect("visible states")
            .1
        };
        let mut last = LastCapture::default();
        let before = visible(&mut last);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("permissions");
        fs::set_permissions(&raw, fs::Permissions::from_mode(0o755)).expect("raw permissions");
        let after = visible(&mut last);
        assert!(after.get(&raw_path).is_some());
        assert_ne!(before.get(&raw_path), after.get(&raw_path));
        assert_eq!(
            after.get(&project_path),
            None,
            "the index answers for the file it holds"
        );

        let observed = capture_changes(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &index,
        )
        .expect("capture");
        assert_eq!(
            observed.get(&project_path),
            Some(PathChange::Modified),
            "executable metadata must change captured file state"
        );

        let rebuilt = index.rebuilt(observed.changes()).expect("metadata rebuild");
        assert!(
            rebuilt
                .text_file(&project_path)
                .expect("rebuilt script")
                .executable(),
            "permission-only change must refresh indexed metadata"
        );
    }

    /// The effective language table compiles before any file is read, so an
    /// invalid `[search.text].include` pattern refuses the whole scan.
    #[test]
    fn test_build_refuses_an_invalid_text_include_pattern() {
        let directory = fixture();
        let error = WorkspaceIndex::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::new(vec!["[".to_owned()], 1_024),
        )
        .expect_err("an unclosed character class must refuse");
        assert_eq!(error.slug(), errors::analysis::source_pattern_invalid::SLUG);
    }

    /// An empty `[search.text].include` selects no plain text, so a path no
    /// language claims joins neither lane - on the whole scan and on the
    /// incremental rebuild that follows it.
    #[test]
    fn test_an_empty_text_selection_leaves_an_unclaimed_path_out_of_both_lanes() {
        let directory = fixture();
        fs::write(directory.path().join("notes.ini"), "[section]\nkey = 1\n")
            .expect("an extension no language claims");
        let source = ProjectPath::new("src/lib.rs").expect("project path");
        let notes = ProjectPath::new("notes.ini").expect("project path");
        let prose = ProjectPath::new("README.txt").expect("project path");
        let index = indexed(directory.path(), &TextFileInclusion::new(Vec::new(), 1_024));
        assert!(
            index.file(&source).is_some(),
            "a shipped language still claims its own path"
        );
        assert!(
            index.text_file(&notes).is_none(),
            "no text pattern selects the unclaimed path"
        );
        assert!(
            index.text_file(&prose).is_none(),
            "no text pattern selects prose either"
        );

        fs::write(directory.path().join("notes.ini"), "[section]\nkey = 2\n")
            .expect("unclaimed rewrite");
        let changes = resolved(&index, directory.path(), &["notes.ini"]);
        assert_eq!(changes.len(), 1, "the rewrite is one named change");
        let rebuilt = index.rebuilt(&changes).expect("incremental rebuild");
        assert!(
            rebuilt.text_file(&notes).is_none(),
            "the rebuild drops the unclaimed path the same way the scan did"
        );
        assert!(
            rebuilt.file(&source).is_some(),
            "the rebuild keeps every claimed path it shares with the previous index"
        );
    }

    #[test]
    fn a_file_with_many_declarations_keeps_every_row_in_source_order() {
        // No row is left out: the one of the text is the widest.
        const UNIT_BYTES_MAX: usize = 1 << 20;
        for count in [
            super::SYMBOLS_PER_TASK,
            super::SYMBOLS_PER_TASK + 1,
            2 * super::SYMBOLS_PER_TASK + 7,
        ] {
            let directory = tempfile::tempdir().expect("temporary workspace");
            let root = directory.path();
            let path = ProjectPath::new("many.ts").expect("project path");
            let source = (0..count)
                .map(|number| format!("export function marker_{number}() {{}}\n"))
                .collect::<Vec<_>>()
                .concat();
            fs::write(root.join(path.as_str()), source).expect("source");
            let index = indexed(root, &TextFileInclusion::default());
            let file = index.file(&path).expect("indexed file");
            let stated = file
                .syntax()
                .symbols()
                .iter()
                .map(|symbol| {
                    symbol.provider_address(
                        &file.syntax().language().identity_segment(),
                        path.as_str(),
                    )
                })
                .collect::<Vec<_>>();
            assert!(stated.len() >= count);
            let documents = index.index_documents_for([&path]);
            let derived = documents
                .iter()
                .filter(|document| document.kind() == DocumentKind::Symbol)
                .map(|document| document.identity().as_str().to_owned())
                .collect::<Vec<_>>();
            assert_eq!(derived, stated);

            let encoded = index
                .project_repository_paths([&path].into_iter(), UNIT_BYTES_MAX)
                .expect("encoded rows");
            let rows = serde_json::from_slice::<Vec<serde_json::Value>>(&encoded[&path])
                .expect("decoded rows");
            let identities = rows
                .iter()
                .map(|row| row["identity"].as_str().expect("row identity"))
                .collect::<Vec<_>>();
            let expected = documents
                .iter()
                .map(|document| document.identity().as_str())
                .collect::<Vec<_>>();
            assert_eq!(identities, expected);

            // A large file hands over the same rows without encoding them.
            let records = index
                .large_file_records(&path, UNIT_BYTES_MAX)
                .expect("derived records");
            let records = serde_json::to_value(&records).expect("record values");
            assert_eq!(records, serde_json::Value::Array(rows));
        }
    }

    #[test]
    fn an_edited_file_keeps_the_documentation_identities_of_its_names() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        let root = directory.path();
        let path = project("many.py");
        let mut names = (0..40)
            .map(|number| format!("name_{number}"))
            .collect::<Vec<_>>();
        let write = |names: &[String]| {
            let source = names
                .iter()
                .map(|name| format!("def {name}():\n    pass\n"))
                .collect::<Vec<_>>()
                .concat();
            fs::write(root.join(path.as_str()), source).expect("source");
        };
        write(&names);
        let mut index = indexed(root, &TextFileInclusion::default());
        for (edit, made) in [
            ("a renamed function", 1),
            ("a new first function", 1),
            ("a removed function", 0),
            ("two functions in each other's place", 2),
        ] {
            match edit {
                "a renamed function" => names[20] = "renamed_function".to_owned(),
                "a new first function" => names.insert(0, "first".to_owned()),
                "a removed function" => {
                    names.remove(10);
                }
                _ => names.swap(5, 30),
            }
            write(&names);
            let next = index
                .rebuilt(&resolved(&index, root, &["many.py"]))
                .expect("the rebuild must land");
            let fresh = indexed(root, &TextFileInclusion::default());
            let (stated, kept) = next
                .documentation_declarations
                .kept_from(&index.documentation_declarations, &path);
            let (expected, shared) = fresh
                .documentation_declarations
                .kept_from(&index.documentation_declarations, &path);
            assert_eq!(stated, expected, "{edit}");
            assert_eq!(shared, 0, "{edit}: a fresh index makes its own");
            let readable = stated.iter().flatten().count();
            assert!(readable >= names.len(), "{edit}: {readable}");
            assert_eq!(kept, readable - made, "{edit}");
            index = next;
        }
    }

    /// A large file reaches the store without its rows being encoded. The store then holds
    /// what it holds for the encoded rows, for a new file and for an edit of it.
    #[test]
    fn a_large_file_publishes_the_rows_of_its_encoded_form()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::repository_generation::{
            GenerationChange, LexicalRows, PublishResult, RepositoryLexicalBounds, RepositoryView,
        };
        use crate::repository_lexical::{KEPT_SOURCE_BYTES_MIN, mark_ready};

        fn stored(view: &RepositoryView) -> Result<Vec<String>, RiftError> {
            view.read("stored rows", |db| {
                let mut rows = Vec::new();
                for query in [
                    "SELECT json_array(id,projection,identity,kind,byte_offset,byte_length,
                                       tokens,fields)
                     FROM repo_lexical_documents ORDER BY id",
                    "SELECT json_array(projection,first,last,origin,shift)
                     FROM repo_lexical_runs ORDER BY projection,first",
                    "SELECT json_array(projection,document,byte_offset,byte_length,piece,
                                       first_token,tokens)
                     FROM repo_lexical_pieces ORDER BY projection,document,byte_offset",
                    "SELECT json_array(term,doc,col,offset)
                     FROM repo_lexical_words ORDER BY term,doc,col,offset",
                ] {
                    let mut statement = db.prepare(query)?;
                    let read = statement.query_map([], |row| row.get::<_, String>(0))?;
                    rows.extend(read.collect::<rusqlite::Result<Vec<_>>>()?);
                }
                Ok(rows)
            })
        }

        let (direct, encoded) = (tempfile::tempdir()?, tempfile::tempdir()?);
        rift_history::fixture::init(direct.path());
        rift_history::fixture::init(encoded.path());
        let encoded = WorkspaceContentCache::default()
            .for_workspace(encoded.path())?
            .repository_view(&SymbolNamespace::Local, "rows")?
            .ok_or("Git view")?;
        let path = ProjectPath::new("large.py")?;
        let bounds = RepositoryLexicalBounds {
            unit_bytes_max: 16 << 20,
        };
        let visibility = SourceVisibility::default();
        let mut head = None;
        for marker in ["first", "second edit"] {
            let source = (0..3_000)
                .map(|number| {
                    let word = if number == 1_500 { marker } else { "alpha" };
                    let padding = "padding ".repeat(12);
                    format!("def f{number}():\n    \"\"\"{word} {padding}\"\"\"\n")
                })
                .collect::<Vec<_>>()
                .concat();
            assert!(source.len() >= KEPT_SOURCE_BYTES_MIN);
            fs::write(direct.path().join(path.as_str()), source)?;
            let index = indexed(direct.path(), &TextFileInclusion::default());
            assert!(index.publish_repository_generation(
                "rows",
                bounds,
                false,
                None,
                (&visibility, 1),
                &|| false,
            )?);
            let direct = index
                .content_cache
                .repository_view(&index.owner, "rows")?
                .ok_or("Git view")?;

            let rows =
                index.project_repository_paths([&path].into_iter(), bounds.unit_bytes_max)?;
            let (mut file, _) = index.repository_file(&path).ok_or("captured file")?;
            file.lexical = Some(LexicalRows::Encoded(&rows[&path]));
            let changes = [GenerationChange {
                path: &path,
                file: Some(file),
            }];
            head = match encoded.publish_with(head, head, marker, None, &changes, mark_ready)? {
                PublishResult::Published(published) => Some(published.id),
                PublishResult::Conflict => return Err("the encoded rows conflicted".into()),
            };
            assert!(
                stored(&direct)? == stored(&encoded)?,
                "{marker}: both forms store the same rows"
            );
        }
        Ok(())
    }

    #[test]
    fn repository_projection_batches_keep_the_same_encoded_rows_as_one_pass() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        let root = directory.path();
        let paths = (0..21)
            .map(|number| {
                let path = format!("module_{number:02}.ts");
                fs::write(
                    root.join(&path),
                    format!("export function marker_{number}() {{ return {number}; }}\n"),
                )
                .expect("source");
                ProjectPath::new(path).expect("project path")
            })
            .collect::<Vec<_>>();
        let index = indexed(root, &TextFileInclusion::default());
        let one = index
            .project_repository_paths(paths.iter(), 8_192)
            .expect("one batch");
        let parallel = index
            .repository_lexical_rows(paths.iter(), 8_192)
            .expect("multiple batches");
        assert_eq!(one.len(), paths.len());
        assert_eq!(parallel, one);
    }

    #[test]
    fn documentation_reuses_unrelated_edits_and_checks_previously_missing_names() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        let root = directory.path();
        let inclusion = TextFileInclusion::default();
        fs::write(
            root.join("README.md"),
            "# Guide\n\nCall `original` or `soughtCall`. See [original](api#original).\n",
        )
        .expect("guide");
        let src = root.join("api.ts");
        let before = "export function original() {}\n";
        let unrelated = "export function original() {}\nexport function other() {}\n";
        fs::write(&src, before).expect("initial source");
        let initial = indexed(root, &inclusion);
        let snapshot = initial.documentation_snapshot();
        assert!(
            snapshot
                .index()
                .references
                .iter()
                .any(|row| row.authored == "original")
        );
        assert!(
            snapshot
                .index()
                .unresolved_references
                .iter()
                .any(|row| row.authored == "soughtCall")
        );

        let rebuild = |index: &WorkspaceIndex, text| {
            fs::write(&src, text).expect("saved source");
            let changes = resolved(index, root, &["api.ts"]);
            let next = index.rebuilt(&changes).expect("named rebuild");
            let fresh = indexed(root, &inclusion);
            assert_eq!(next.documentation().index(), fresh.documentation().index());
            next
        };

        let changed = rebuild(&initial, unrelated);
        assert!(Arc::ptr_eq(&snapshot, &changed.documentation_snapshot()));
        let moved = rebuild(
            &changed,
            "\nexport function original() {}\nexport function other() {}\n",
        );
        assert!(Arc::ptr_eq(&snapshot, &moved.documentation_snapshot()));
        let resolved = rebuild(&moved, "export function soughtCall() {}\n");
        let with_target = resolved.documentation_snapshot();
        assert!(!Arc::ptr_eq(&snapshot, &with_target));
        assert!(
            with_target
                .index()
                .references
                .iter()
                .any(|row| row.authored == "soughtCall")
        );

        let removed = rebuild(&resolved, before);
        assert!(!Arc::ptr_eq(
            &with_target,
            &removed.documentation_snapshot()
        ));
        assert_eq!(removed.documentation().index(), snapshot.index());
        let attached = rebuild(
            &removed,
            "/** Attached guidance. */\nexport function original() {}\n",
        );
        assert!(!Arc::ptr_eq(
            &removed.documentation_snapshot(),
            &attached.documentation_snapshot()
        ));
        assert!(
            attached
                .documentation()
                .index()
                .blocks
                .iter()
                .any(|block| block.symbol.is_some())
        );
    }

    #[test]
    fn test_documentation_metadata_tracks_edit_rename_delete_and_relink() {
        use rift_protocol::documentation::{
            DocumentationLinkResolution, DocumentationSourceIdentity,
        };

        let directory = tempfile::tempdir().expect("temporary workspace");
        let root = directory.path();
        fs::write(root.join("README.md"), "# Guide\n\n[Notes](notes.md)\n").expect("guide");
        fs::write(root.join("notes.md"), "# Notes\n\nOld text.\n").expect("notes");
        let inclusion = TextFileInclusion::new(Vec::new(), 1_024);
        let index = indexed(root, &inclusion);
        let path_of = |path: &str| DocumentationSourceIdentity::Project {
            path: rift_protocol::read::ProjectPath(path.to_owned()),
        };
        let link_resolves = |index: &WorkspaceIndex| {
            index.documentation().index().links.iter().any(|link| {
                link.authored == "notes.md"
                    && matches!(
                        link.resolution,
                        DocumentationLinkResolution::Resolved { .. }
                    )
            })
        };
        assert!(link_resolves(&index), "selected local source resolves");

        fs::write(root.join("notes.md"), "# Revised\n\nChanged text.\n").expect("edit source");
        fs::rename(root.join("notes.md"), root.join("moved.md")).expect("rename source");
        let changes = resolved(&index, root, &["notes.md", "moved.md"]);
        let renamed = index.rebuilt(&changes).expect("metadata rebuild");
        assert!(
            renamed
                .documentation()
                .index()
                .sources
                .iter()
                .any(|source| source.identity.source == path_of("moved.md"))
        );
        assert!(
            !renamed
                .documentation()
                .index()
                .sources
                .iter()
                .any(|source| source.identity.source == path_of("notes.md"))
        );
        assert!(
            !link_resolves(&renamed),
            "old destination becomes unresolved"
        );

        fs::write(root.join("README.md"), "# Guide\n\n[Notes](moved.md)\n").expect("relink");
        let changes = resolved(&renamed, root, &["README.md"]);
        let relinked = renamed.rebuilt(&changes).expect("relink rebuild");
        assert!(
            relinked.documentation().index().links.iter().any(|link| {
                link.authored == "moved.md"
                    && matches!(
                        link.resolution,
                        DocumentationLinkResolution::Resolved { .. }
                    )
            }),
            "new destination resolves"
        );

        fs::remove_file(root.join("moved.md")).expect("delete source");
        let changes = resolved(&relinked, root, &["moved.md"]);
        let deleted = relinked.rebuilt(&changes).expect("delete rebuild");
        assert!(
            !deleted
                .documentation()
                .index()
                .sources
                .iter()
                .any(|source| source.identity.source == path_of("moved.md"))
        );
        assert!(
            deleted
                .documentation()
                .index()
                .links
                .iter()
                .any(|link| link.authored == "moved.md"
                    && matches!(
                        link.resolution,
                        DocumentationLinkResolution::Unresolved { .. }
                    )),
            "deleted destination leaves unresolved link metadata"
        );
    }

    #[test]
    fn test_documentation_selection_rebuild_resolves_new_plain_text_target() {
        use rift_protocol::documentation::{
            DocumentationContentIdentity, DocumentationLinkResolution, DocumentationSourceIdentity,
        };
        use rift_protocol::read::SourceAddress;

        let directory = tempfile::tempdir().expect("temporary workspace");
        let root = directory.path();
        fs::write(root.join("README.md"), "# Guide\n\n[Notes](notes.txt)\n").expect("guide");
        fs::write(root.join("notes.txt"), "Plain notes.\n").expect("notes");
        let empty = TextFileInclusion::new(Vec::new(), 1_024);
        let before = indexed(root, &empty);
        assert!(
            !before
                .documentation()
                .index()
                .sources
                .iter()
                .any(|source| matches!(source.identity.source, DocumentationSourceIdentity::Project { ref path } if path.0 == "notes.txt"))
        );
        assert!(before.documentation().index().links.iter().any(|link| {
            link.authored == "notes.txt"
                && matches!(
                    link.resolution,
                    DocumentationLinkResolution::Unresolved { .. }
                )
        }));

        let all_text = TextFileInclusion::new(vec!["**".to_owned()], 1_024);
        let after = indexed(root, &all_text);
        assert!(
            after
                .documentation()
                .index()
                .sources
                .iter()
                .any(|source| matches!(source.identity.source, DocumentationSourceIdentity::Project { ref path } if path.0 == "notes.txt"))
        );
        assert!(after.documentation().index().links.iter().any(|link| {
            link.authored == "notes.txt"
                && matches!(
                    link.resolution,
                    DocumentationLinkResolution::Resolved { .. }
                )
        }));
        let package_owner = DocumentationContentIdentity {
            source: DocumentationSourceIdentity::Package {
                unit: SourceAddress::parse(
                    "rift://source?namespace=local&path=example@1.0.0/src/lib.rs",
                )
                .expect("source address"),
            },
            cell: None,
        };
        assert_eq!(after.documentation_content(&package_owner), None);
    }

    #[test]
    fn test_build_indexes_empty_file_and_lone_byte_order_mark() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        fs::create_dir_all(directory.path().join("src")).expect("fixture directory");
        fs::write(directory.path().join("src/empty.rs"), []).expect("empty source");
        fs::write(directory.path().join("src/bom.rs"), [0xef, 0xbb, 0xbf])
            .expect("byte-order-mark-only source");
        let index = WorkspaceIndex::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("an empty file and a lone byte-order mark are both valid UTF-8");
        assert!(index.warnings().is_empty());
        assert!(
            index
                .file(&ProjectPath::new("src/empty.rs").expect("fixture path"))
                .is_some(),
            "an empty file still indexes"
        );
        assert!(
            index
                .file(&ProjectPath::new("src/bom.rs").expect("fixture path"))
                .is_some(),
            "a lone byte-order mark still indexes"
        );
    }

    #[test]
    fn test_capture_and_index_agree_when_a_file_is_invalid_utf8() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        let root = directory.path();
        fs::create_dir_all(root.join("src")).expect("fixture directory");
        fs::write(root.join("src/lib.rs"), "pub fn kept() {}\n").expect("valid source");
        fs::write(root.join("src/invalid.rs"), [0xff]).expect("invalid UTF-8 source");

        let index = indexed(root, &TextFileInclusion::default());
        let captured = capture_changes(
            root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &index,
        )
        .expect("a request-time capture must not fail over the same invalid file");
        assert!(
            captured.is_current(),
            "the index and a request-time capture omit the same invalid file and still agree: \
             {captured:?}"
        );
    }

    #[test]
    fn test_build_omits_invalid_utf8_text_file_and_warns() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        fs::write(directory.path().join("invalid.txt"), [0xff, 0xfe]).expect("invalid text bytes");
        fs::write(directory.path().join("valid.txt"), "kept").expect("valid text bytes");
        let index = WorkspaceIndex::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("one invalid text file must not fail the build");

        let invalid_path = ProjectPath::new("invalid.txt").expect("fixture path");
        let valid_path = ProjectPath::new("valid.txt").expect("fixture path");
        assert!(
            index.text_file(&invalid_path).is_none(),
            "the invalid text file is omitted from the index"
        );
        assert!(
            index.text_file(&valid_path).is_some(),
            "the valid text file remains available"
        );
        assert!(
            matches!(index.warnings(), [warning]
            if warning_matches(warning, &invalid_path, errors::index::workspace_invalid_source::SLUG)),
            "the build carries a warning naming the skipped file and error"
        );
    }

    #[test]
    fn test_build_text_files_count_toward_the_shared_file_count_bound() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        fs::write(directory.path().join("a.rs"), "pub fn a() {}\n").expect("source");
        fs::write(directory.path().join("b.txt"), "text body").expect("text");
        let limits = WorkspaceIndexLimits::new(1, 1_000, 2_000, 4).expect("limits");
        let error = WorkspaceIndex::build(
            directory.path(),
            limits,
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect_err("one source file plus one text file must breach a one-file bound");
        assert_eq!(error.slug(), errors::index::workspace_too_many_files::SLUG);
    }

    #[test]
    fn test_text_files_accessor_returns_included_text_files() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        fs::write(directory.path().join("readme.txt"), "hello").expect("text file");
        let index = WorkspaceIndex::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("workspace index");
        assert_eq!(index.text_file_count(), 1);
        let text = index
            .text_file(&ProjectPath::new("readme.txt").expect("fixture path must be valid"))
            .expect("the baseline text file must be indexed");
        assert_eq!(text.path().as_str(), "readme.txt");
        assert_eq!(text.content(), "hello");
    }

    #[test]
    fn test_a_capture_names_a_text_file_that_changes_appears_or_disappears() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        let limits = WorkspaceIndexLimits::default();
        let visibility = SourceVisibility::default();
        let empty = indexed(directory.path(), &TextFileInclusion::default());
        assert!(
            capture_changes(directory.path(), limits, &visibility, &empty)
                .expect("capture of an empty workspace")
                .is_current()
        );

        let path = ProjectPath::new("readme.txt").expect("fixture path");
        fs::write(directory.path().join("readme.txt"), "first").expect("text file");
        let appeared = capture_changes(directory.path(), limits, &visibility, &empty)
            .expect("capture after the text file appears");
        assert_eq!(
            appeared.get(&path),
            Some(PathChange::Added),
            "a newly appeared text file must be captured as added"
        );
        let first = empty
            .rebuilt(appeared.changes())
            .expect("the added file publishes");

        fs::write(directory.path().join("readme.txt"), "second").expect("edited text file");
        let edited = capture_changes(directory.path(), limits, &visibility, &first)
            .expect("capture after the text file's bytes change");
        assert_eq!(
            edited.get(&path),
            Some(PathChange::Modified),
            "an edited text file's bytes must be captured as modified"
        );

        fs::remove_file(directory.path().join("readme.txt")).expect("remove text file");
        let removed = capture_changes(directory.path(), limits, &visibility, &first)
            .expect("capture after the text file disappears");
        assert_eq!(
            removed.get(&path),
            Some(PathChange::Removed),
            "removing the text file must be captured as removed"
        );
        assert!(
            capture_changes(directory.path(), limits, &visibility, &empty)
                .expect("capture against the empty publication")
                .is_current(),
            "removing the text file restores the tree the empty publication answers for"
        );
    }

    #[test]
    fn test_lexical_units_symbol_fqdn_name_and_content_match_the_parsed_declaration() {
        let directory = fixture();
        let index = WorkspaceIndex::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("workspace index");
        let units = index.index_documents();
        let update = units
            .iter()
            .find(|unit| {
                unit.kind() == DocumentKind::Symbol
                    && unit.fields().get(SearchableField::Name) == Some("update")
            })
            .expect("the update symbol must produce a lexical unit");
        assert_eq!(
            update.identity().as_str(),
            "rift://declaration/rust/src/lib.rs/Rift::update"
        );
        assert_eq!(document_path(update).as_str(), "src/lib.rs");
        assert_eq!(
            update.content(),
            "",
            "a declaration's source stays in its file's document"
        );
        assert_eq!(update.byte_offset(), None);
    }

    #[test]
    fn test_lexical_units_text_file_stem_and_content_match_the_whole_file() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        fs::write(directory.path().join("guide.txt"), "guide body").expect("text file");
        let index = WorkspaceIndex::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("workspace index");
        let units = index.index_documents();
        let text_unit = units
            .iter()
            .find(|unit| unit.kind() == DocumentKind::TextFile)
            .expect("the text file must produce a lexical unit");
        assert_eq!(text_unit.identity().as_str(), "guide.txt");
        assert_eq!(
            text_unit.fields().get(SearchableField::Name),
            Some("guide.txt")
        );
        assert_eq!(
            text_unit.fields().get(SearchableField::FileContent),
            Some("guide body")
        );
        assert!(
            index.chunked_text_files().is_empty(),
            "a file within the chunk bound must not be reported as chunked"
        );
    }

    #[test]
    fn test_lexical_units_chunks_an_oversized_text_file_and_chunked_text_files_reports_it() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        // Five lines of four bytes each: a 10-byte chunk bound packs two lines per chunk,
        // so the eight-line file below must split into several chunk units.
        let content = "aaa\nbbb\nccc\nddd\neee\nfff\nggg\nhhh\n";
        fs::write(directory.path().join("big.txt"), content).expect("oversized text file");
        let inclusion = TextFileInclusion::new(vec!["**".to_owned()], 10);
        let index = WorkspaceIndex::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &inclusion,
        )
        .expect("workspace index");

        let units: Vec<_> = index
            .index_documents()
            .into_iter()
            .filter(|unit| unit.kind() == DocumentKind::TextFile)
            .collect();
        assert_eq!(
            units.len(),
            4,
            "an 8-line file chunked two lines at a time yields 4 units"
        );
        let identities: Vec<_> = units
            .iter()
            .map(|document| document.identity().clone())
            .collect();
        let path = ProjectPath::new("big.txt").expect("valid path");
        assert_eq!(
            identities,
            [0, 1, 2, 3].map(|part| DocumentIdentity::for_file_part(&path, part))
        );
        let rejoined: String = units
            .iter()
            .map(|document| {
                document
                    .fields()
                    .get(SearchableField::FileContent)
                    .unwrap_or_default()
            })
            .collect();
        assert_eq!(
            rejoined, content,
            "chunk content must reconstruct the file exactly"
        );
        for unit in &units {
            assert_eq!(unit.fields().get(SearchableField::Name), Some("big.txt"));
            assert_eq!(document_path(unit).as_str(), "big.txt");
        }

        let chunked = index.chunked_text_files();
        assert_eq!(chunked.len(), 1);
        assert_eq!(chunked[0].0.as_str(), "big.txt");
        assert_eq!(chunked[0].1, 4);
    }

    #[test]
    fn test_read_text_file_of_directory_path_reports_filesystem_failure() {
        let directory = fixture();
        let mut workspace_bytes = 0_usize;
        let error = read_text_file(
            directory.path(),
            &directory.path().join("src"),
            WorkspaceIndexLimits::default(),
            &mut workspace_bytes,
        )
        .expect_err("reading a directory's bytes as a file must fail");
        assert_eq!(error.slug(), errors::index::workspace_filesystem::SLUG);
    }

    #[test]
    fn test_read_text_file_of_path_outside_root_reports_invalid_path() {
        let directory = fixture();
        let outside = tempfile::tempdir().expect("outside workspace");
        let outside_file = outside.path().join("outside.md");
        fs::write(&outside_file, "outside text").expect("outside fixture file");
        let mut workspace_bytes = 0_usize;
        let error = read_text_file(
            directory.path(),
            &outside_file,
            WorkspaceIndexLimits::default(),
            &mut workspace_bytes,
        )
        .expect_err("a path outside root must fail to strip its prefix");
        assert_eq!(error.slug(), errors::index::workspace_invalid_path::SLUG);
    }

    #[test]
    fn test_included_text_file_over_limit_without_overflow_reports_workspace_too_large() {
        let limits = WorkspaceIndexLimits::new(5, 1_000, 10, 4).expect("limits");
        let mut workspace_bytes = 6_usize;
        let project_path = ProjectPath::new("big.md").expect("fixture path");
        let error = included_text_file(
            project_path,
            b"12345".to_vec(),
            Path::new("big.md"),
            limits,
            &mut workspace_bytes,
            (
                FileIdentity::Blob {
                    id: rift_core::GitBlobId::from_bytes([0; 20]),
                    length: 5,
                },
                false,
            ),
        )
        .expect_err(
            "6 already-counted bytes plus 5 more must cross a ten-byte bound without overflowing",
        );
        assert_eq!(
            error.slug(),
            errors::index::workspace_workspace_too_large::SLUG
        );
    }

    #[test]
    fn test_included_file_over_limit_without_overflow_reports_workspace_too_large() {
        let limits = WorkspaceIndexLimits::new(5, 1_000, 10, 4).expect("limits");
        let mut workspace_bytes = 6_usize;
        let project_path = ProjectPath::new("big.rs").expect("fixture path");
        let error = included_file(
            project_path,
            b"12345".to_vec(),
            Path::new("big.rs"),
            &RustSyntaxProvider::default(),
            limits,
            &mut workspace_bytes,
            (
                FileIdentity::Stat(FileStat::of(&fs::metadata(".").expect("a stat record"))),
                false,
            ),
        )
        .expect_err(
            "6 already-counted bytes plus 5 more must cross a ten-byte bound without overflowing",
        );
        assert_eq!(
            error.slug(),
            errors::index::workspace_workspace_too_large::SLUG
        );
        assert_eq!(workspace_bytes, 11, "the refused file's bytes stay counted");
        let message = error.to_string();
        assert!(
            message.contains(SOURCE_WORKSPACE_SIZE_FIELD) && message.contains("big.rs"),
            "the refusal names the bound and the file: {message}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_visible_keys_key_a_file_the_process_cannot_read_by_its_stat() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().expect("workspace");
        fs::write(directory.path().join("kept.txt"), "kept\n").expect("readable file");
        let sealed = directory.path().join("sealed.txt");
        fs::write(&sealed, "sealed\n").expect("sealed file");
        fs::set_permissions(&sealed, fs::Permissions::from_mode(0o000))
            .expect("fixture permissions set");
        let policy = WorkspaceSourcePolicy::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("source policy");
        let outcome = policy.visible_keys();
        fs::set_permissions(&sealed, fs::Permissions::from_mode(0o644))
            .expect("fixture permissions restore");
        let file_keys = outcome.expect("a visible key reads metadata alone");
        assert!(
            file_keys
                .get(&ProjectPath::new("sealed.txt").expect("sealed path"))
                .is_some(),
            "the unreadable file is keyed by its stat"
        );
    }

    #[test]
    fn test_visible_keys_leave_out_a_file_past_the_per_file_bound() {
        let directory = tempfile::tempdir().expect("workspace");
        fs::write(directory.path().join("small.txt"), "kept\n").expect("small file");
        fs::write(directory.path().join("large.txt"), "x".repeat(64)).expect("large file");
        let limits = WorkspaceIndexLimits::new(8, 16, 1_024, 8).expect("bounds");
        let policy = WorkspaceSourcePolicy::build(
            directory.path(),
            limits,
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("source policy");
        let file_keys = policy
            .visible_keys()
            .expect("a file past the per-file bound is absent, never a refusal");
        let paths: Vec<&str> = file_keys.iter().map(|(path, _)| path.as_str()).collect();
        assert_eq!(paths, ["small.txt"]);
        let large = policy
            .visible_key(&directory.path().join("large.txt"))
            .expect_err("a read of one file key still refuses the oversized file");
        assert_eq!(large.slug(), errors::index::workspace_file_too_large::SLUG);
    }

    #[test]
    fn test_default_limits_hold_large_files_as_the_served_default_does() {
        let limits = WorkspaceIndexLimits::default();
        let served = TextFileInclusion::default().large_files();
        assert_eq!(served, LargeFileStrategy::Split);
        assert_eq!(limits, limits.with_large_files(served));
        assert_eq!(
            limits.file_bytes_max(),
            limits.workspace_bytes_max(),
            "split holds a file as text up to the workspace byte bound"
        );
        let syntax = SyntaxLimits::new(4_096, 250_000, 512).expect("syntax bounds");
        assert_eq!(
            limits.with_syntax(syntax).file_bytes_max(),
            limits.workspace_bytes_max(),
            "a new source bound keeps the strategy the bounds carry"
        );
        let skipped = limits
            .with_large_files(LargeFileStrategy::Skip)
            .with_syntax(syntax);
        assert_eq!(
            skipped.file_bytes_max(),
            4_096,
            "skip follows the source bound"
        );
    }

    #[test]
    fn test_with_workspace_bounds_replaces_the_two_source_bounds_alone() {
        let base = WorkspaceIndexLimits::new(8, 16, 1_024, 4).expect("bounds");
        let bounded = base
            .with_workspace_bounds(2_000, 4_096)
            .expect("positive bounds");
        assert_eq!(bounded.files_max(), 2_000);
        assert_eq!(bounded.workspace_bytes_max(), 4_096);
        assert_eq!(bounded.file_bytes_max(), 16);
        assert_eq!(bounded.directory_depth_max(), 4);
        for zero in [
            base.with_workspace_bounds(0, 4_096),
            base.with_workspace_bounds(2_000, 0),
        ] {
            let error = zero.expect_err("a zero bound refuses");
            assert_eq!(error.slug(), errors::index::workspace_zero_limit::SLUG);
        }
    }

    #[test]
    fn test_read_bounds_replace_depth_and_refuse_zero() {
        let base = WorkspaceIndexLimits::new(8, 16, 1_024, 4).expect("bounds");
        let bounded = base.with_read_bounds(2).expect("positive bounds");
        assert_eq!(bounded.directory_depth_max(), 2);
        assert_eq!(bounded.files_max(), base.files_max());
        assert_eq!(
            base.with_read_bounds(0).expect_err("zero bound").slug(),
            errors::index::workspace_zero_limit::SLUG
        );
    }

    #[test]
    fn test_source_bound_refusals_name_the_configuration_key() {
        let directory = tempfile::tempdir().expect("workspace");
        fs::write(directory.path().join("one.rs"), "pub fn one() {}\n").expect("source");
        fs::write(directory.path().join("two.rs"), "pub fn two() {}\n").expect("source");
        let one_file = WorkspaceIndexLimits::new(1, 1_000, 2_000, 4).expect("limits");
        let files = WorkspaceIndex::build(
            directory.path(),
            one_file,
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect_err("two files refuse a one-file bound");
        assert_eq!(files.slug(), errors::index::workspace_too_many_files::SLUG);
        let rendered = files.to_string();
        assert!(
            rendered.contains("accepted limit of 1") && rendered.contains("field source.files"),
            "{rendered}"
        );
        assert_eq!(
            limit_evidence(&files).map(|(field, _, _)| field),
            Some("source.files".to_owned())
        );

        let ten_bytes = WorkspaceIndexLimits::new(5, 1_000, 10, 4).expect("limits");
        let bytes = WorkspaceIndex::build(
            directory.path(),
            ten_bytes,
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect_err("sixteen bytes refuse a ten-byte bound");
        assert_eq!(
            bytes.slug(),
            errors::index::workspace_workspace_too_large::SLUG
        );
        let rendered = bytes.to_string();
        assert!(
            rendered.contains("accepted limit of 10")
                && rendered.contains("field source.workspace_size"),
            "{rendered}"
        );
    }

    #[test]
    fn test_included_text_file_refuses_invalid_utf8_rather_than_empty_content() {
        let limits = WorkspaceIndexLimits::default();
        let mut workspace_bytes = 0_usize;
        let project_path = ProjectPath::new("invalid.txt").expect("fixture path");
        let error = included_text_file(
            project_path,
            vec![0xff, 0xfe],
            Path::new("invalid.txt"),
            limits,
            &mut workspace_bytes,
            (
                FileIdentity::Blob {
                    id: rift_core::GitBlobId::from_bytes([0; 20]),
                    length: 2,
                },
                false,
            ),
        )
        .expect_err("invalid UTF-8 bytes refuse rather than indexing empty content");
        assert_eq!(error.slug(), errors::index::workspace_invalid_source::SLUG);
    }

    #[test]
    fn test_a_document_the_shape_refuses_is_left_out_rather_than_failing_the_build() {
        // `ProjectPath::new("")` is valid and names the workspace root, so a whole-file
        // document for it builds its identity from that empty path, which the document
        // shape refuses. A refusal leaves the document out; it does not stop the build,
        // because one such path would otherwise cost the workspace its whole index.
        let file = TextSourceFile::from_content(
            ProjectPath::new("").expect("an empty project path names the workspace root"),
            "hello".to_owned(),
        );
        let mut documents = Vec::new();
        push_text_documents(&mut documents, &file, 1_024, &mut LeftOut::default());
        assert!(
            documents.is_empty(),
            "a refused document is left out, not published"
        );
    }

    /// One source file declaring `count` functions, as the catalog holds it.
    fn declaring_file(name: &str, count: usize) -> TextSourceFile {
        let mut content = String::new();
        for index in 0..count {
            writeln!(content, "pub fn beacon_{index}() {{}}").expect("a string write succeeds");
        }
        TextSourceFile::from_content(ProjectPath::new(name).expect("a project path"), content)
    }

    fn captured_rust_contents(root: &Path, metadata: &str) -> IndexContents {
        let mut contents = IndexContents::default();
        contents
            .hold_source_file(
                declaring_file("src/lib.rs", 1),
                &root.join("src/lib.rs"),
                registry::provider_for_extension("rs").expect("Rust provider"),
                SyntaxLimits::default(),
            )
            .expect("captured source");
        contents.hold_text_file(TextSourceFile::from_content(
            ProjectPath::new("Cargo.toml").expect("manifest path"),
            metadata.to_owned(),
        ));
        contents
    }

    #[test]
    fn fixed_named_owner_survives_capture_rescan_and_incremental_rebuild() {
        fixed_owner_survives_capture_rescan_and_incremental_rebuild(&SymbolNamespace::NamedLocal {
            name: "api".to_owned(),
        });
    }

    #[test]
    fn fixed_profile_owner_survives_capture_rescan_and_incremental_rebuild() {
        fixed_owner_survives_capture_rescan_and_incremental_rebuild(
            &SymbolNamespace::ProfileLocal {
                name: "api".to_owned(),
            },
        );
    }

    fn fixed_owner_survives_capture_rescan_and_incremental_rebuild(owner: &SymbolNamespace) {
        let root = tempfile::tempdir().expect("workspace");
        fs::create_dir(root.path().join("src")).expect("source directory");
        fs::write(root.path().join("src/lib.rs"), "pub fn beacon_0() {}").expect("source bytes");
        fs::write(
            root.path().join("Cargo.toml"),
            "[package]\nname='beacon'\nversion='1.0.0'",
        )
        .expect("captured manifest");
        let limits = WorkspaceIndexLimits::default();
        let visibility = SourceVisibility::default();
        let text = TextFileInclusion::default();
        let languages = LanguageFileSelections::default();
        let named = WorkspaceIndex::build_with_owner(
            (root.path(), owner.clone()),
            limits,
            &visibility,
            &text,
            &languages,
            None,
            &|| false,
        )
        .expect("named capture");
        let primary = WorkspaceIndex::build(root.path(), limits, &visibility, &text)
            .expect("primary capture");
        let provider = declaration_address("rust", "src/lib.rs", "beacon_0", 0);
        let identity = named
            .semantics
            .assembled(&provider)
            .expect("named declaration")
            .identity()
            .expect("proved named identity")
            .clone();
        assert_eq!(named.namespace(), owner);
        assert_eq!(
            primary
                .semantics
                .assembled(&provider)
                .expect("primary declaration")
                .identity(),
            Some(&identity)
        );
        assert_eq!(primary.held_bytes(), named.held_bytes());
        let rebuilt = named
            .rebuilt(&PathChanges::default())
            .expect("incremental publication");
        let rescanned = named
            .rescanned_cancellable(&visibility, &|| false)
            .expect("rescan");
        for held in [&named, &rebuilt, &rescanned] {
            assert_eq!(held.namespace(), owner);
            assert_eq!(
                held.semantics
                    .assembled(&provider)
                    .expect("held declaration")
                    .identity(),
                Some(&identity)
            );
            assert_eq!(
                held.files
                    .get(&ProjectPath::new("src/lib.rs").expect("source path"))
                    .expect("physical source")
                    .source(),
                "pub fn beacon_0() {}"
            );
        }
        let preparation = WorkspaceIndexPreparation::new_with_owner(
            root.path(),
            owner.clone(),
            limits,
            &text,
            &languages,
        )
        .expect("fixed preparation");
        assert_eq!(
            preparation
                .empty_snapshot()
                .expect("empty captured view")
                .namespace(),
            owner
        );
        assert!(!preparation.accepts_previous(&primary));
    }

    #[test]
    fn invalid_fixed_owner_refuses_before_root_capture() {
        let root = Path::new("captured-owner-refusal");
        let limits = WorkspaceIndexLimits::default();
        let text = TextFileInclusion::default();
        let languages = LanguageFileSelections::default();
        for owner in [
            SymbolNamespace::NamedLocal {
                name: "Invalid".to_owned(),
            },
            SymbolNamespace::ProfileLocal {
                name: "Invalid".to_owned(),
            },
            SymbolNamespace::Runtime {
                runtime: "rust".to_owned(),
            },
        ] {
            let Err(error) = WorkspaceIndexPreparation::new_with_owner(
                root,
                owner.clone(),
                limits,
                &text,
                &languages,
            ) else {
                panic!("owner refused");
            };
            assert_eq!(
                error.slug().as_str(),
                "rift.analysis.package_input_identity_invalid"
            );
            let error = WorkspaceIndex::build_with_owner(
                (root, owner),
                limits,
                &SourceVisibility::default(),
                &text,
                &languages,
                None,
                &|| false,
            )
            .expect_err("owner refused before root lookup");
            assert_eq!(
                error.slug().as_str(),
                "rift.analysis.package_input_identity_invalid"
            );
        }
    }

    fn captured_python_contents(
        root: &Path,
        path: &str,
        text: &str,
        metadata: &str,
    ) -> IndexContents {
        let mut contents = IndexContents::default();
        contents
            .hold_source_file(
                TextSourceFile::from_content(
                    ProjectPath::new(path).expect("source path"),
                    text.to_owned(),
                ),
                &root.join(path),
                registry::provider_for_extension("py").expect("Python provider"),
                SyntaxLimits::default(),
            )
            .expect("captured Python source");
        contents.hold_text_file(TextSourceFile::from_content(
            ProjectPath::new("pyproject.toml").expect("metadata path"),
            metadata.to_owned(),
        ));
        contents
    }

    #[test]
    fn captured_pdm_entry_changes_preserve_file_keys_and_old_view() {
        let root = tempfile::tempdir().expect("workspace");
        fs::create_dir(root.path().join("fastapi")).expect("package directory");
        let source = "def serve():\n    return 1\n";
        let metadata = "[build-system]\nrequires=['pdm-backend']\nbuild-backend='pdm.backend'\n";
        fs::write(root.path().join("fastapi/__init__.py"), source).expect("package source");
        fs::write(root.path().join("pyproject.toml"), metadata).expect("captured metadata");
        let mut contents =
            captured_python_contents(root.path(), "fastapi/__init__.py", source, metadata);
        contents
            .capture_build_paths(
                root.path(),
                WorkspaceIndexLimits::default(),
                (&WorkspaceContentCache::default(), &|| false),
            )
            .expect("captured entry kinds");
        let provider = declaration_address("python", "fastapi/__init__.py", "serve", 0);
        let first = built_contents(
            root.path(),
            contents.clone(),
            WorkspaceIndexLimits::default(),
            None,
        )
        .expect("root package publication");
        let identity = first
            .semantics
            .assembled(&provider)
            .expect("retained facts")
            .identity()
            .expect("captured package identity")
            .clone();
        assert_eq!(
            contents
                .build_paths
                .get(&rift_protocol::read::ProjectPath("src".to_owned())),
            Some(&None)
        );
        fs::create_dir(root.path().join("src")).expect("empty source directory");
        contents
            .capture_build_paths(
                root.path(),
                WorkspaceIndexLimits::default(),
                (&WorkspaceContentCache::default(), &|| false),
            )
            .expect("changed directory observation");
        let second = built_contents(
            root.path(),
            contents,
            WorkspaceIndexLimits::default(),
            Some(&first.semantics),
        )
        .expect("empty source directory publication");
        assert_eq!(first.text_files, second.text_files);
        assert_ne!(
            first.semantics.graph().source_revision(),
            second.semantics.graph().source_revision()
        );
        assert_eq!(
            second
                .semantics
                .assembled(&provider)
                .expect("retained project facts")
                .identity(),
            Some(&identity)
        );
        assert_eq!(
            first
                .semantics
                .assembled(&provider)
                .expect("old captured view")
                .identity(),
            Some(&identity)
        );
        fs::remove_dir(root.path().join("src")).expect("remove empty source directory");
        let mut restored =
            captured_python_contents(root.path(), "fastapi/__init__.py", source, metadata);
        restored
            .capture_build_paths(
                root.path(),
                WorkspaceIndexLimits::default(),
                (&WorkspaceContentCache::default(), &|| false),
            )
            .expect("restored observations");
        let third = built_contents(
            root.path(),
            restored.clone(),
            WorkspaceIndexLimits::default(),
            None,
        )
        .expect("restored package publication");
        assert_eq!(
            third
                .semantics
                .assembled(&provider)
                .expect("restored facts")
                .identity(),
            Some(&identity)
        );
    }

    #[test]
    fn captured_pdm_hook_preserves_project_source_identity() {
        let root = tempfile::tempdir().expect("workspace");
        fs::create_dir(root.path().join("fastapi")).expect("package directory");
        let source = "def serve():\n    return 1\n";
        let metadata = "[build-system]\nrequires=['pdm-backend']\nbuild-backend='pdm.backend'\n";
        fs::write(root.path().join("fastapi/__init__.py"), source).expect("package source");
        fs::write(root.path().join("pyproject.toml"), metadata).expect("metadata");
        fs::write(root.path().join("pdm_build.py"), "pass\n").expect("build hook");
        let mut contents =
            captured_python_contents(root.path(), "fastapi/__init__.py", source, metadata);
        contents
            .capture_build_paths(
                root.path(),
                WorkspaceIndexLimits::default(),
                (&WorkspaceContentCache::default(), &|| false),
            )
            .expect("present hook observation");
        let hooked = built_contents(root.path(), contents, WorkspaceIndexLimits::default(), None)
            .expect("hook keeps project facts");
        let provider = declaration_address("python", "fastapi/__init__.py", "serve", 0);
        assert_eq!(
            hooked
                .semantics
                .assembled(&provider)
                .expect("retained facts")
                .identity()
                .map(rift_protocol::identity::SymbolAddress::as_str),
            Some("rift://symbol/python/fastapi#serve")
        );
    }

    #[test]
    fn workspace_declaration_directory_keeps_only_published_bindings() {
        let directory = tempfile::tempdir().expect("workspace");
        let source = "def serve(port: int) -> int:\n    return port\n\n\ndef caller() -> int:\n    return serve(8080)\n";
        fs::write(directory.path().join("service.py"), source).expect("Python service");
        fs::write(
            directory.path().join("pyproject.toml"),
            "[build-system]\nrequires=['setuptools==80.9.0']\nbuild-backend='setuptools.build_meta'\n[tool.setuptools]\npy-modules=['service']\n",
        )
        .expect("Python module metadata");
        let index = WorkspaceIndex::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("workspace capture");
        for name in ["serve", "caller"] {
            let provider = declaration_address("python", "service.py", name, 0);
            let declarations = index
                .symbols_by_provider_identity(&provider, 1)
                .expect("workspace declaration directory");
            assert_eq!(declarations.len(), 1);
            assert!(
                index
                    .assembled_symbol(declarations[0])
                    .expect("published workspace declaration")
                    .identity()
                    .is_some()
            );
        }
        let path = ProjectPath::new("service.py").expect("project path");
        let document = index
            .syntax(&path)
            .expect("workspace syntax")
            .expect("held workspace file");
        assert_eq!(
            document.symbols(),
            index
                .file(&path)
                .expect("held workspace file")
                .syntax()
                .symbols()
        );
        assert!(
            document
                .symbols()
                .iter()
                .all(|symbol| symbol.name != "port")
        );
        let port = source.find("port").expect("parameter token");
        let range = ByteRange {
            start: port as u64,
            end: (port + "port".len()) as u64,
        };
        assert_eq!(
            index
                .syntax_element_at(&path, range, SyntaxMatch::Exact)
                .expect("workspace syntax lookup")
                .expect("parameter syntax element")
                .range,
            range
        );
    }

    type CommonJsFolderCase = (
        &'static str,
        &'static str,
        Option<&'static str>,
        bool,
        Option<&'static str>,
    );

    const COMMONJS_FOLDER_INDEX: &str = "rift://symbol/javascript/sub/index#open";

    #[test]
    fn captured_commonjs_folder_observes_earlier_runtime_paths() {
        const MISSING: &str = r#"{"main":"missing"}"#;
        check_commonjs_folder_paths(&[
            ("", MISSING, None, true, Some(COMMONJS_FOLDER_INDEX)),
            ("/", MISSING, None, true, Some(COMMONJS_FOLDER_INDEX)),
            ("", MISSING, Some("sub.json"), true, None),
            ("", MISSING, Some("sub.node"), true, None),
            (
                "/",
                MISSING,
                Some("sub.json"),
                true,
                Some(COMMONJS_FOLDER_INDEX),
            ),
            (
                "/",
                MISSING,
                Some("sub.node"),
                true,
                Some(COMMONJS_FOLDER_INDEX),
            ),
            ("", MISSING, Some("sub/missing.json"), true, None),
            (
                "",
                MISSING,
                Some("sub/missing.ts"),
                true,
                Some(COMMONJS_FOLDER_INDEX),
            ),
            ("", MISSING, None, false, None),
            ("", r#"{"main":"#, None, true, None),
            ("", r#"{"main":"../../outside"}"#, None, true, None),
            (
                "",
                r#"{"main":"data.json"}"#,
                Some("sub/data.json"),
                true,
                None,
            ),
        ]);
    }

    #[test]
    fn captured_commonjs_folder_observes_explicit_script_candidates() {
        const WRITTEN_SCRIPT: &str = r#"{"main":"entry.js"}"#;
        check_commonjs_folder_paths(&[
            ("", WRITTEN_SCRIPT, None, true, Some(COMMONJS_FOLDER_INDEX)),
            ("", WRITTEN_SCRIPT, None, false, None),
            ("", WRITTEN_SCRIPT, Some("sub.json"), true, None),
            (
                "/",
                WRITTEN_SCRIPT,
                Some("sub.json"),
                true,
                Some(COMMONJS_FOLDER_INDEX),
            ),
            ("", WRITTEN_SCRIPT, Some("sub/entry.js.json"), true, None),
            ("", WRITTEN_SCRIPT, Some("sub/entry.js.node"), true, None),
            (
                "",
                WRITTEN_SCRIPT,
                Some("sub/entry.js"),
                true,
                Some("rift://symbol/javascript/sub/entry#open"),
            ),
            (
                "",
                WRITTEN_SCRIPT,
                Some("sub/entry.js"),
                false,
                Some("rift://symbol/javascript/sub/entry#open"),
            ),
            (
                "",
                WRITTEN_SCRIPT,
                Some("sub/entry.js.js"),
                true,
                Some("rift://symbol/javascript/sub/entry.js#open"),
            ),
            (
                "",
                WRITTEN_SCRIPT,
                Some("sub/entry.js/index.js"),
                true,
                Some("rift://symbol/javascript/sub/entry.js/index#open"),
            ),
        ]);
    }

    fn check_commonjs_folder_paths(cases: &[CommonJsFolderCase]) {
        use rift_protocol::read::EdgeKind;

        const CALLER: &str = "var i = require('./index');\nfunction use() { i.open(); }\nmodule.exports.use = use;\n";
        for &(suffix, manifest, earlier_file, index, expected) in cases {
            let directory = tempfile::tempdir().expect("workspace");
            let root = directory.path();
            fs::create_dir(root.join("sub")).expect("nested folder");
            fs::write(root.join("sub/package.json"), manifest).expect("nested manifest");
            fs::write(
                root.join("package.json"),
                r#"{"name":"beacon","version":"1.0.0","main":"index.js"}"#,
            )
            .expect("package manifest");
            fs::write(
                root.join("index.js"),
                format!("module.exports = require('./sub{suffix}');\n"),
            )
            .expect("package entry");
            fs::write(root.join("user.js"), CALLER).expect("caller");
            if index {
                fs::write(
                    root.join("sub/index.js"),
                    "exports.open = function open() {};\n",
                )
                .expect("nested index");
            }
            if let Some(earlier_file) = earlier_file {
                let earlier_file = root.join(earlier_file);
                fs::create_dir_all(earlier_file.parent().expect("runtime parent"))
                    .expect("runtime directory");
                let source = if earlier_file
                    .extension()
                    .is_some_and(|extension| extension == "js")
                {
                    "exports.open = function open() {};\n"
                } else {
                    "{}"
                };
                fs::write(earlier_file, source).expect("earlier runtime file");
            }
            let workspace = WorkspaceIndex::build(
                root,
                WorkspaceIndexLimits::default(),
                &SourceVisibility::default(),
                &TextFileInclusion::default(),
            )
            .expect("full workspace capture");
            for (kind, source) in [
                (EdgeKind::Aliases, "rift://symbol/javascript/beacon#open"),
                (EdgeKind::Calls, "rift://symbol/javascript/user#use"),
            ] {
                let source =
                    rift_protocol::identity::SymbolAddress::parse(source).expect("source identity");
                let edges = crate::test_occurrences::owned_occurrences(&workspace)
                    .into_iter()
                    .filter(|row| {
                        row.owner
                            .as_ref()
                            .is_some_and(|_| crate::test_occurrences::owner(row) == &source)
                    })
                    .filter(|edge| edge.kinds[0] == kind)
                    .collect::<Vec<_>>();
                assert_eq!(
                    edges
                        .iter()
                        .map(|edge| edge.target.candidate.owner.as_str().to_owned())
                        .collect::<Vec<_>>(),
                    expected.into_iter().collect::<Vec<_>>(),
                    "{suffix} {manifest} {earlier_file:?} {kind:?}",
                );
                if kind == EdgeKind::Calls {
                    for edge in edges {
                        let range = crate::test_occurrences::binding(&edge.source).range();
                        let start = usize::try_from(range.start()).expect("fixture call start");
                        let end = usize::try_from(range.end()).expect("fixture call end");
                        assert_eq!(CALLER.get(start..end), Some("i.open()"));
                    }
                }
            }
        }
    }

    #[test]
    fn captured_folder_paths_leave_declaration_and_esm_forwards_unchanged() {
        use rift_protocol::read::EdgeKind;

        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        fs::create_dir(root.join("sub")).expect("nested folder");
        for (path, source) in [
            (
                "package.json",
                r#"{"name":"beacon","version":"1.0.0","main":"index.js","types":"index.d.ts"}"#,
            ),
            ("index.js", "export { open } from './sub';\n"),
            ("index.d.ts", "export { open } from './sub';\n"),
            (
                "sub/package.json",
                r#"{"main":"missing","types":"types.d.ts"}"#,
            ),
            ("sub/index.js", "export function open() {}\n"),
            (
                "sub/types.d.ts",
                "export declare function open(): number;\n",
            ),
        ] {
            fs::write(root.join(path), source).expect("captured source");
        }
        let workspace = WorkspaceIndex::build(
            root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("full workspace capture");
        assert_eq!(
            workspace
                .build_paths()
                .get(&rift_protocol::read::ProjectPath(
                    "sub/missing.json".to_owned()
                )),
            Some(&None),
        );
        for (language, expected) in [
            ("javascript", None),
            (
                "typescript",
                Some("rift://symbol/typescript/sub/types#open"),
            ),
        ] {
            let source = rift_protocol::identity::SymbolAddress::parse(&format!(
                "rift://symbol/{language}/beacon#open"
            ))
            .expect("entry identity");
            assert_eq!(
                crate::test_occurrences::owned_occurrences(&workspace)
                    .into_iter()
                    .filter(|row| row
                        .owner
                        .as_ref()
                        .is_some_and(|_| crate::test_occurrences::owner(row) == &source))
                    .filter(|edge| edge.kinds[0] == EdgeKind::Aliases)
                    .map(|edge| edge.target.candidate.owner.as_str().to_owned())
                    .collect::<Vec<_>>(),
                expected.into_iter().collect::<Vec<_>>(),
                "{language}",
            );
        }
    }

    #[test]
    fn static_module_capture_uses_parsed_metadata_from_full_workspace_build() {
        let directory = tempfile::tempdir().expect("workspace");
        fs::write(
            directory.path().join("main.py"),
            "def serve():\n    return 1\n",
        )
        .expect("module source");
        fs::write(
            directory.path().join("pyproject.toml"),
            "[build-system]\nrequires=['setuptools==80.9.0']\nbuild-backend='setuptools.build_meta'\n[tool.setuptools]\npy-modules=['main']\n",
        )
        .expect("static module metadata");
        let index = WorkspaceIndex::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("complete workspace capture");
        assert!(
            index
                .file(&ProjectPath::new("pyproject.toml").expect("metadata path"))
                .is_some()
        );
        for path in ["setup.py", "setup.cfg"] {
            assert_eq!(
                index
                    .build_paths()
                    .get(&rift_protocol::read::ProjectPath(path.to_owned())),
                Some(&None)
            );
        }
        let provider = declaration_address("python", "main.py", "serve", 0);
        let matches = index
            .symbols_by_provider_identity(&provider, 1)
            .expect("captured provider directory");
        assert_eq!(matches.len(), 1);
        assert!(
            index
                .assembled_symbol(matches[0])
                .expect("retained module facts")
                .identity()
                .is_some()
        );
    }

    #[test]
    fn captured_unknown_build_paths_spend_count_and_byte_bounds() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path().join("not-directory");
        fs::write(&root, "retained").expect("regular root refuses child observations");
        let source = "def serve():\n    return 1\n";
        let metadata = "[build-system]\nrequires=['setuptools==80.9.0']\nbuild-backend='setuptools.build_meta'\n[tool.setuptools]\npy-modules=['main']\n";
        let mut contents = captured_python_contents(&root, "main.py", source, metadata);
        contents
            .capture_build_paths(
                &root,
                WorkspaceIndexLimits::default(),
                (&WorkspaceContentCache::default(), &|| false),
            )
            .expect("unknown child observations retain requests");
        assert!(contents.build_paths.len() < contents.build_path_requests.len());
        let count = 2 + contents.build_path_requests.len();
        let bytes = source.len()
            + metadata.len()
            + contents
                .build_path_requests
                .iter()
                .map(|path| path.0.len())
                .sum::<usize>();
        let limits = WorkspaceIndexLimits {
            files_max: count,
            workspace_bytes_max: bytes,
            ..WorkspaceIndexLimits::default()
        };
        contents
            .capture_build_paths(
                &root,
                limits,
                (&WorkspaceContentCache::default(), &|| false),
            )
            .expect("exact count and byte bounds admit unknown requests");
        let old_requests = contents.build_path_requests.clone();
        let old_observations = contents.build_paths.clone();
        let error = contents
            .capture_build_paths(
                &root,
                WorkspaceIndexLimits {
                    files_max: count - 1,
                    ..limits
                },
                (&WorkspaceContentCache::default(), &|| false),
            )
            .expect_err("unknown paths spend the count bound");
        assert_eq!(
            error.slug(),
            errors::analysis::package_input_too_many_files::SLUG
        );
        let error = contents
            .capture_build_paths(
                &root,
                WorkspaceIndexLimits {
                    workspace_bytes_max: bytes - 1,
                    ..limits
                },
                (&WorkspaceContentCache::default(), &|| false),
            )
            .expect_err("unknown paths spend the byte bound");
        assert_eq!(
            error.slug(),
            errors::index::workspace_workspace_too_large::SLUG
        );
        assert_eq!(contents.build_path_requests, old_requests);
        assert_eq!(contents.build_paths, old_observations);
    }

    #[test]
    fn captured_static_modules_keep_project_identity_with_unknown_configuration() {
        let root = tempfile::tempdir().expect("workspace");
        let source = "def serve():\n    return 1\n";
        let metadata = "[build-system]\nrequires=['setuptools==80.9.0']\nbuild-backend='setuptools.build_meta'\n[tool.setuptools]\npy-modules=['main']\n";
        fs::write(root.path().join("main.py"), source).expect("module source");
        fs::write(root.path().join("pyproject.toml"), metadata).expect("static metadata");
        let mut contents = captured_python_contents(root.path(), "main.py", source, metadata);
        let provider = declaration_address("python", "main.py", "serve", 0);
        let unknown = built_contents(
            root.path(),
            contents.clone(),
            WorkspaceIndexLimits::default(),
            None,
        )
        .expect("unknown observations preserve facts");
        assert_eq!(
            unknown
                .semantics
                .assembled(&provider)
                .expect("retained facts")
                .identity()
                .map(rift_protocol::identity::SymbolAddress::as_str),
            Some("rift://symbol/python/main#serve")
        );
        contents
            .capture_build_paths(
                root.path(),
                WorkspaceIndexLimits::default(),
                (&WorkspaceContentCache::default(), &|| false),
            )
            .expect("complete requested observations");
        let current = built_contents(
            root.path(),
            contents.clone(),
            WorkspaceIndexLimits::default(),
            None,
        )
        .expect("explicit module publication");
        assert!(
            current
                .semantics
                .assembled(&provider)
                .expect("module facts")
                .identity()
                .is_some()
        );
        let key = rift_protocol::read::ProjectPath("setup.cfg".to_owned());
        contents.build_paths.remove(&key);
        let unknown = built_contents(root.path(), contents, WorkspaceIndexLimits::default(), None)
            .expect("unknown configuration preserves facts");
        assert_eq!(
            unknown
                .semantics
                .assembled(&provider)
                .expect("retained facts")
                .identity()
                .map(rift_protocol::identity::SymbolAddress::as_str),
            Some("rift://symbol/python/main#serve")
        );
    }

    #[test]
    fn captured_metadata_invalidates_local_identity_without_changing_source_or_history() {
        let root = tempfile::tempdir().expect("workspace");
        let first = built_contents(
            root.path(),
            captured_rust_contents(root.path(), "[package]\nname='beacon'\nversion='1.0.0'"),
            WorkspaceIndexLimits::default(),
            None,
        )
        .expect("first captured publication");
        let second = built_contents(
            root.path(),
            captured_rust_contents(root.path(), "[package]\nname='compass'\nversion='1.0.0'"),
            WorkspaceIndexLimits::default(),
            Some(&first.semantics),
        )
        .expect("changed metadata publication");
        let provider = declaration_address("rust", "src/lib.rs", "beacon_0", 0);
        let before = first.semantics.assembled(&provider).expect("first symbol");
        let after = second
            .semantics
            .assembled(&provider)
            .expect("current symbol");
        let expected = |name: &str| {
            rift_protocol::identity::SymbolAddress::new(
                &rift_protocol::read::Language::from_identity_segment("rust")
                    .expect("Rust language"),
                &SymbolPath::declaration(vec![name.to_owned()], vec!["beacon_0".into()]),
            )
            .expect("canonical identity")
            .as_str()
            .to_owned()
        };
        assert_eq!(
            before.identity().map(SymbolAddress::as_str),
            Some(expected("beacon").as_str())
        );
        assert_eq!(
            after.identity().map(SymbolAddress::as_str),
            Some(expected("compass").as_str())
        );
        assert_ne!(first.text_files, second.text_files);
        assert_eq!(
            first.files.values().next().expect("first file").source(),
            second.files.values().next().expect("current file").source()
        );
        assert_eq!(
            first
                .semantics
                .assembled(&provider)
                .expect("retained view")
                .identity(),
            before.identity()
        );
    }

    fn assert_canonical_physical_bindings(
        index: &WorkspaceIndex,
        id: &rift_protocol::identity::SymbolAddress,
    ) {
        let bindings = index.symbols_by_identity(id, 10).expect("exact bindings");
        assert_eq!(bindings.len(), 2);
        assert_eq!(bindings[0].file.path().as_str(), "index.d.ts");
        assert_eq!(bindings[1].file.path().as_str(), "index.js");
        assert_eq!(bindings[0].file.syntax().language().name, "typescript");
        assert_eq!(bindings[1].file.syntax().language().name, "javascript");
        assert_eq!(
            bindings[0]
                .symbol
                .signatures
                .first()
                .map(|signature| signature.display.as_str()),
            Some("function open(path: string): void")
        );
        assert_eq!(
            bindings[1]
                .symbol
                .signatures
                .first()
                .map(|signature| signature.display.as_str()),
            Some("function open(path)")
        );
        assert_eq!(
            index
                .symbols_by_identity(id, 1)
                .expect("bounded page")
                .len(),
            1
        );
        assert!(index.symbols_by_identity(id, 0).is_err());
    }

    #[test]
    fn canonical_identity_directory_retains_physical_bindings_and_fixed_owner() {
        let root = tempfile::tempdir().expect("workspace");
        fs::write(
            root.path().join("package.json"),
            r#"{"name":"beacon","version":"1.0.0","main":"index.js","types":"index.d.ts"}"#,
        )
        .expect("captured package metadata");
        fs::write(
            root.path().join("index.js"),
            "export function open(path) {}\n",
        )
        .expect("implementation");
        fs::write(
            root.path().join("index.d.ts"),
            "export declare function open(path: string): void;\n",
        )
        .expect("declaration");
        let build = |owner| {
            WorkspaceIndex::build_with_owner(
                (root.path(), owner),
                WorkspaceIndexLimits::default(),
                &SourceVisibility::default(),
                &TextFileInclusion::default(),
                &LanguageFileSelections::default(),
                Some(&WorkspaceContentCache::default()),
                &|| false,
            )
            .expect("captured index")
        };
        let primary = build(SymbolNamespace::Local);
        let named = build(SymbolNamespace::NamedLocal {
            name: "api".to_owned(),
        });
        let identity = |index: &WorkspaceIndex| {
            let matched = index.symbols("open").expect("name lookup");
            assert_eq!(matched.len(), 2);
            let first = index.assembled_symbol(matched[0]).expect("first binding");
            let second = index.assembled_symbol(matched[1]).expect("second binding");
            assert_eq!(first.identity(), second.identity());
            first.identity().expect("established identity").clone()
        };
        let primary_id = identity(&primary);
        let named_id = identity(&named);
        assert_eq!(primary_id, named_id);
        assert_ne!(primary.namespace(), named.namespace());
        let package_name = || {
            let language = rift_protocol::read::Language::from_identity_segment("json")
                .expect("JSON language");
            let identity = rift_protocol::identity::SymbolAddress::new(
                &language,
                &SymbolPath::file("package.json", vec!["name".into()]),
            )
            .expect("document identity");
            SymbolAddress::parse(identity.as_str()).expect("canonical identity")
        };
        assert_eq!(
            primary.canonical_examples(2).expect("deduplicated sample"),
            [primary_id.clone(), package_name()]
        );
        assert_eq!(
            named.canonical_examples(2).expect("named sample"),
            [named_id.clone(), package_name()]
        );
        assert_eq!(
            rift_protocol::identity::SymbolAddress::parse(primary_id.as_str())
                .expect("established logical identity")
                .language()
                .name,
            "javascript"
        );
        for (index, id) in [(&primary, &primary_id), (&named, &named_id)] {
            assert_canonical_physical_bindings(index, id);
        }
        assert_canonical_physical_bindings(&primary, &named_id);
        assert_canonical_physical_bindings(&named, &primary_id);
    }

    fn split_documentation_fixture(module: &str) -> (tempfile::TempDir, WorkspaceIndex) {
        let root = tempfile::tempdir().expect("workspace");
        fs::create_dir(root.path().join("src")).expect("source directory");
        fs::write(
            root.path().join("Cargo.toml"),
            "[package]\nname='beacon'\nversion='1.0.0'\n",
        )
        .expect("manifest");
        fs::write(
            root.path().join("src/lib.rs"),
            format!("pub mod task; pub mod {module};\n"),
        )
        .expect("modules");
        fs::write(
            root.path().join("src/task.rs"),
            "/// The type.\npub struct Task;\n",
        )
        .expect("type");
        fs::write(
            root.path().join(format!("src/{module}.rs")),
            "use crate::task::Task;\n/// The block.\nimpl Task { pub fn start() {} }\n",
        )
        .expect("implementation");
        let index = WorkspaceIndex::build(
            root.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("index");
        (root, index)
    }

    #[test]
    fn documentation_owners_keep_only_the_blocks_attached_to_their_declaration() {
        for module in ["facade", "zfacade"] {
            let (_root, index) = split_documentation_fixture(module);
            let projection = crate::DocumentationProjection::default()
                .with_layer(index.documentation_layer().expect("layer"));
            let declarations = index.symbols("Task").expect("declarations");
            let mut owners = 0;
            for matched in declarations
                .into_iter()
                .filter(|matched| matched.symbol.name == "Task")
            {
                owners += 1;
                let identity = declaration_identity(matched);
                assert_eq!(
                    projection
                        .document_source(&identity)
                        .expect("source")
                        .source,
                    DocumentationSourceIdentity::Project {
                        path: rift_protocol::read::ProjectPath(
                            matched.file.path().as_str().to_owned()
                        )
                    },
                    "{module}: declaration must own its own documentation"
                );
                let inputs = [rift_ranking::RankingInput::new(
                    rift_ranking::RankingInputKind::Lexical,
                    vec![rift_ranking::RankedIdentity::new(
                        identity,
                        rift_ranking::FieldSet::EMPTY,
                    )],
                )];
                let result = projection
                    .project(
                        &inputs,
                        crate::DocumentationProjectionTarget::Documentation,
                        |_, _| None,
                    )
                    .expect("projection");
                let block = projection
                    .block(result[0].order()[0].identity())
                    .expect("block");
                assert!(
                    matched
                        .symbol
                        .documentation_ranges
                        .iter()
                        .any(|range| range.start == block.range.start
                            && range.end == block.range.end)
                );
                assert_eq!(
                    block.source.source,
                    DocumentationSourceIdentity::Project {
                        path: rift_protocol::read::ProjectPath(
                            matched.file.path().as_str().to_owned()
                        )
                    }
                );
            }
            assert_eq!(owners, 2, "struct and implementation share the symbol");
        }
    }

    #[test]
    fn documentation_projection_screens_each_declaration_by_its_own_path() {
        for module in ["facade", "zfacade"] {
            let (root, index) = split_documentation_fixture(module);
            let projection = crate::DocumentationProjection::default()
                .with_layer(index.documentation_layer().expect("layer"));
            for included in ["src/task.rs".to_owned(), format!("src/{module}.rs")] {
                let matcher = rift_analysis::PathMatcher::build(
                    root.path(),
                    std::slice::from_ref(&included),
                    &[],
                )
                .expect("paths.include");
                for matched in index
                    .symbols("Task")
                    .expect("declarations")
                    .into_iter()
                    .filter(|matched| matched.symbol.name == "Task")
                {
                    let identity = declaration_identity(matched);
                    let source = projection.document_source(&identity).expect("source");
                    let DocumentationSourceIdentity::Project { path } = &source.source else {
                        panic!("project source")
                    };
                    assert_eq!(
                        matcher.includes(&root.path().join(&path.0)),
                        matched.file.path().as_str() == included,
                        "{module}: paths.include={included}"
                    );
                }
            }
        }
    }

    #[test]
    fn documentation_projection_prefers_the_defining_declaration_independent_of_path_order() {
        for module in ["facade", "zfacade"] {
            let (_root, index) = split_documentation_fixture(module);
            let projection = crate::DocumentationProjection::default()
                .with_layer(index.documentation_layer().expect("layer"));
            let block = index.documentation().index().blocks.iter().find(|block| {
                matches!(&block.source.source, DocumentationSourceIdentity::Project { path } if path.0 == "src/task.rs")
            }).expect("type documentation");
            let identity =
                rift_ranking::DocumentIdentity::new(block.symbol.as_ref().expect("owner").as_str())
                    .expect("canonical identity");
            let inputs = [rift_ranking::RankingInput::new(
                rift_ranking::RankingInputKind::Lexical,
                vec![rift_ranking::RankedIdentity::new(
                    identity,
                    rift_ranking::FieldSet::EMPTY,
                )],
            )];
            let result = projection
                .project(
                    &inputs,
                    crate::DocumentationProjectionTarget::Documentation,
                    |_, _| None,
                )
                .expect("projection");
            let selected = projection
                .block(result[0].order()[0].identity())
                .expect("block");
            assert_eq!(
                selected.identity, block.identity,
                "{module}: defining documentation wins"
            );
        }
    }

    #[test]
    fn documentation_owner_associations_are_cached_deduplicated_and_bounded() {
        let root = tempfile::tempdir().expect("workspace");
        fs::create_dir(root.path().join("src")).expect("source directory");
        fs::write(
            root.path().join("src/lib.rs"),
            "/// Measures transit bearings.\npub fn calibrate() {}\n",
        )
        .expect("attached source");
        fs::write(
            root.path().join("Cargo.toml"),
            "[package]\nname='beacon'\nversion='1.0.0'\n",
        )
        .expect("captured namespace");
        fs::write(
            root.path().join("README.md"),
            "# Beacon\n\nCalibrates bearings before each transit.\n",
        )
        .expect("workspace documentation");
        let index = WorkspaceIndex::build(
            root.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("captured index");

        let mut layer = DocumentationLayer::shared([Arc::clone(&index.documentation)])
            .expect("canonical owner layer");
        let original_count = layer.mapping_count();
        let blocks = &index.documentation.index().blocks;
        assert_eq!(
            blocks.iter().filter(|block| block.symbol.is_some()).count(),
            1
        );
        // The README's blocks name no owner, so the association below skips them.
        assert!(blocks.iter().any(|block| block.symbol.is_none()));
        index
            .associate_documentation_owners(&mut layer)
            .expect("physical owner association");
        assert_eq!(layer.mapping_count(), original_count + 1);
        index
            .associate_documentation_owners(&mut layer)
            .expect("existing association");
        assert_eq!(layer.mapping_count(), original_count + 1);
        let cached = index.documentation_layer().expect("cached layer");
        assert_eq!(cached.mapping_count(), layer.mapping_count());
        assert!(std::ptr::eq(
            cached,
            index.documentation_layer().expect("same layer")
        ));
    }

    /// Reads that run as jobs of a worker pool wait for the documentation layer, so its build
    /// must not wait for the pool in turn. Here every worker is busy while it is built.
    #[test]
    fn the_documentation_layer_is_built_without_the_worker_pool() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let root = directory.path();
        fs::create_dir(root.join("docs")).expect("documentation directory");
        for page in 0..30 {
            let mut text = String::new();
            for section in 0..100 {
                writeln!(text, "## Section {page}.{section}\n\nText {section}.\n")
                    .expect("page text");
            }
            fs::write(root.join(format!("docs/page-{page}.md")), text).expect("page");
        }
        let index = indexed(root, &TextFileInclusion::default());
        // A parallel sort hands nothing to the pool up to 2,000 entries.
        assert!(index.documentation().index().blocks.len() > 2_000);
        assert!(index.documentation_layer.get().is_none());

        let gate = Arc::new(std::sync::Barrier::new(rayon::current_num_threads() + 1));
        let held = Arc::clone(&gate);
        rayon::spawn_broadcast(move |_| {
            held.wait();
            held.wait();
        });
        gate.wait();
        let built = std::thread::scope(|scope| {
            let (sender, receiver) = std::sync::mpsc::channel();
            let index = &index;
            scope.spawn(move || sender.send(index.documentation_layer().is_ok()));
            let built = receiver.recv_timeout(std::time::Duration::from_secs(20));
            // The workers go on, so a build that waits for them ends too, and the test fails
            // instead of hanging.
            gate.wait();
            built
        });
        assert_eq!(built, Ok(true), "the build waits for no worker");
    }

    #[test]
    fn canonical_examples_sample_captured_identities_without_directory_initialization() {
        let root = tempfile::tempdir().expect("workspace");
        fs::create_dir(root.path().join("src")).expect("source directory");
        fs::write(
            root.path().join("Cargo.toml"),
            "[package]\nname='beacon'\nversion='1.0.0'\n",
        )
        .expect("captured metadata");
        fs::write(
            root.path().join("src/lib.rs"),
            "pub fn open() {}\npub fn close() {}\n",
        )
        .expect("source");
        let index = WorkspaceIndex::build(
            root.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("index");
        assert!(index.symbol_declarations.get().is_none());
        assert_eq!(index.canonical_examples(2).expect("cold sample").len(), 2);
        assert!(index.symbol_declarations.get().is_none());
        let matched = index.symbols("open").expect("physical match")[0];
        let readable = index.assembled_symbol(matched).expect("retained identity");
        let identity = readable.identity().expect("canonical identity");
        assert_eq!(
            index
                .symbols_by_identity(identity, 1)
                .expect("initialize directory")
                .len(),
            1
        );
        let examples = index.canonical_examples(2).expect("captured sample");
        assert_eq!(examples.len(), 2);
        assert!(
            examples
                .windows(2)
                .all(|pair| pair[0].as_str() < pair[1].as_str())
        );
        for identity in &examples {
            assert_eq!(
                index
                    .symbols_by_identity(identity, 1)
                    .expect("physical sample")
                    .len(),
                1
            );
        }
        assert_eq!(
            index.canonical_examples(1).expect("bounded sample"),
            examples[..1]
        );
        assert!(index.canonical_examples(0).is_err());
        let (_, named_examples) = crate::documentation::declarations(
            index.files.own(),
            &index.semantics,
            &SymbolNamespace::NamedLocal {
                name: "api".to_owned(),
            },
            crate::documentation::AttachmentSelection::Scan,
            None,
        );
        assert_eq!(named_examples, examples);
    }

    #[test]
    fn canonical_examples_deduplicate_bindings_and_include_document_ids() {
        let root = tempfile::tempdir().expect("workspace");
        fs::write(
            root.path().join("package.json"),
            r#"{"name":"beacon","version":"1.0.0","main":"index.js","types":"index.d.ts"}"#,
        )
        .expect("captured package metadata");
        fs::write(
            root.path().join("index.js"),
            "export function open(path) {}\n",
        )
        .expect("implementation");
        fs::write(
            root.path().join("index.d.ts"),
            "export declare function open(path: string): void;\nexport declare function open(path: number): void;\n",
        )
        .expect("overloads");
        let index = WorkspaceIndex::build(
            root.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("captured index");
        assert!(index.symbol_declarations.get().is_none());
        let examples = index.canonical_examples(2).expect("cold first request");
        assert_eq!(examples.len(), 2, "one code symbol and one document symbol");
        let document = rift_protocol::identity::SymbolAddress::new(
            &rift_protocol::read::Language::from_identity_segment("json").expect("language"),
            &SymbolPath::file("package.json", vec!["name".into()]),
        )
        .expect("document identity");
        assert_eq!(examples[1].as_str(), document.as_str().to_owned());
        assert!(index.symbol_declarations.get().is_none());
        assert_eq!(index.symbols("open").expect("bindings").len(), 3);
        assert_eq!(
            index
                .symbols_by_identity(&examples[0], 10)
                .expect("established bindings")
                .len(),
            3
        );
    }

    #[test]
    fn directory_reads_each_declaration_from_its_record() {
        let root = tempfile::tempdir().expect("workspace");
        fs::write(
            root.path().join("package.json"),
            r#"{"name":"beacon","version":"1.0.0","main":"index.js","types":"index.d.ts"}"#,
        )
        .expect("captured package metadata");
        fs::write(
            root.path().join("index.js"),
            "export function open(path) {}\nfunction local() {}\n",
        )
        .expect("implementation");
        fs::write(
            root.path().join("index.d.ts"),
            "export declare function open(path: string): void;\nexport declare function open(path: number): void;\n",
        )
        .expect("overloads");
        let index = WorkspaceIndex::build(
            root.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("captured index");
        let declarations = index.build_symbol_declarations().expect("directory");
        let records = RecordObjects::of(&index.semantics);
        let mut held = 0;
        for file in index.files() {
            for position in 0..file.syntax().symbols().len() {
                let matched = index
                    .declaration_match(file.path(), position)
                    .expect("captured declaration");
                let provider = matched.symbol.provider_address(
                    &file.syntax().language().identity_segment(),
                    file.path().as_str(),
                );
                let assembled = index.assembled_symbol(matched).expect("readable symbol");
                match index.declared_record(&declarations.objects, &records, &provider) {
                    DeclaredRecord::Identified(identity) => {
                        let (identity, object) =
                            declarations.object(identity).expect("the held object");
                        let object = object.read(identity).as_ref().expect("readable object");
                        assert_eq!(object, &assembled, "{provider}");
                        held += 1;
                    }
                    DeclaredRecord::Unidentified => {
                        assert!(assembled.identity().is_none(), "{provider}");
                    }
                    DeclaredRecord::Unknown => panic!("{provider} has no held record"),
                }
            }
        }
        assert_eq!(held, declarations.canonical.len());
        assert!(
            declarations
                .canonical
                .chunk_by(|a, b| a.0 == b.0)
                .any(|bindings| bindings.len() == 3),
            "three declarations of open share one record assembly"
        );
    }

    #[test]
    fn canonical_identity_directory_does_not_promote_unproved_source_or_previous_view() {
        let root = tempfile::tempdir().expect("workspace");
        fs::create_dir(root.path().join("src")).expect("source directory");
        fs::write(root.path().join("src/lib.rs"), "pub fn open() {}\n").expect("source");
        let build = || {
            WorkspaceIndex::build(
                root.path(),
                WorkspaceIndexLimits::default(),
                &SourceVisibility::default(),
                &TextFileInclusion::default(),
            )
            .expect("index")
        };
        let previous = build();
        let matched = previous.symbols("open").expect("physical declaration");
        let provider = declaration_address("rust", "src/lib.rs", "open", 0);
        let retained = previous
            .symbols_by_provider_identity(&provider, 1)
            .expect("opaque provider identity");
        assert_eq!(retained.len(), 1);
        assert_eq!(retained[0].symbol.item_range, matched[0].symbol.item_range);
        assert!(
            previous
                .assembled_symbol(matched[0])
                .expect("retained facts")
                .identity()
                .is_none()
        );
        fs::write(
            root.path().join("Cargo.toml"),
            "[package]\nname='beacon'\nversion='1.0.0'\n",
        )
        .expect("captured root metadata");
        let current = build();
        let matched = current.symbols("open").expect("current declaration");
        let readable = current.assembled_symbol(matched[0]).expect("current facts");
        let id = readable.identity().expect("current identity");
        assert!(
            current
                .object_by_identity(id)
                .expect("current object")
                .is_some()
        );
        assert!(
            previous
                .object_by_identity(id)
                .expect("unproved prior object")
                .is_none()
        );
        assert_eq!(
            current
                .symbols_by_identity(id, 1)
                .expect("current binding")
                .len(),
            1
        );
        assert!(
            previous
                .symbols_by_identity(id, 1)
                .expect("unproved prior view")
                .is_empty()
        );
    }

    #[test]
    fn canonical_object_positions_require_established_identity_without_physical_paths() {
        use rift_core::{
            ContributionKey, IndexRevision, ProviderId, ProviderRevision, ProviderSymbolId,
            SymbolRecord, SymbolResolution,
        };
        use rift_protocol::read::Language;

        let identity = rift_protocol::identity::SymbolAddress::new(
            &Language::from_identity_segment("rust").expect("language"),
            &SymbolPath::declaration(vec!["beacon".into()], vec!["kept".into()]),
        )
        .expect("canonical identity");
        let identity = SymbolAddress::parse(identity.as_str()).expect("symbol");
        let key = ContributionKey::new(
            ProviderId::new("object.fixture").expect("provider"),
            ProviderRevision::new(1).expect("provider revision"),
            ProviderSymbolId::for_symbol(identity.as_str()).expect("provider key"),
        );
        let records = [
            SymbolRecord::new(
                IndexRevision::new(1).expect("index revision"),
                None,
                SymbolResolution::Unresolved,
                vec![key.clone()],
            )
            .expect("unresolved record"),
            SymbolRecord::new(
                IndexRevision::new(1).expect("index revision"),
                Some(identity.clone()),
                SymbolResolution::Established,
                vec![key],
            )
            .expect("established record"),
        ];
        let objects = SymbolDeclarations::object_positions(
            records.iter().map(rift_core::SymbolRecord::identity),
        );
        assert_eq!(objects.len(), 1);
        assert_eq!(objects.get(&identity), Some(&Some(1)));
        let duplicates =
            SymbolDeclarations::object_positions([Some(&identity), Some(&identity)].into_iter());
        assert_eq!(
            duplicates.get(&identity),
            Some(&None),
            "an address cannot select one independent candidate"
        );
    }

    #[test]
    fn canonical_object_lookup_keeps_facts_and_physical_bindings_separate() {
        use rift_protocol::read::Language;

        let root = tempfile::tempdir().expect("workspace");
        fs::create_dir(root.path().join("src")).expect("source directory");
        fs::write(
            root.path().join("Cargo.toml"),
            "[package]\nname='beacon'\nversion='1.0.0'\n",
        )
        .expect("captured metadata");
        let name = "n".repeat(4097);
        fs::write(
            root.path().join("src/lib.rs"),
            format!("pub fn kept() {{}}\npub fn {name}() {{}}\n"),
        )
        .expect("captured source");
        let index = indexed(root.path(), &TextFileInclusion::default());
        for name in ["kept", name.as_str()] {
            let matched = index.symbols(name).expect("physical name lookup");
            let readable = index.assembled_symbol(matched[0]).expect("captured facts");
            let identity = readable.identity().expect("established identity");
            let object = index
                .object_by_identity(identity)
                .expect("canonical object lookup")
                .expect("retained object");
            assert_eq!(object.identity(), Some(identity));
            assert_eq!(object.facts(), readable.facts());
            let wire = object.assembled().to_protocol_symbol(object.facts());
            assert_eq!(wire.name, name);
            let bindings = index.symbols_by_identity(identity, 1).expect("bindings");
            assert_eq!(bindings.len(), 1);
            assert_eq!(bindings[0].file.path().as_str(), "src/lib.rs");
            assert_eq!(bindings[0].symbol.item_range, matched[0].symbol.item_range);
        }
        let missing = rift_protocol::identity::SymbolAddress::new(
            &Language::from_identity_segment("rust").expect("language"),
            &SymbolPath::declaration(vec!["beacon".into()], vec!["missing".into()]),
        )
        .expect("valid exact miss");
        let missing = SymbolAddress::parse(missing.as_str()).expect("symbol");
        assert!(
            index
                .object_by_identity(&missing)
                .expect("exact miss")
                .is_none()
        );
    }

    #[test]
    fn semantic_admissions_advance_without_reusing_a_revision() {
        let mut previous = next_semantic_revision().expect("first admission");
        for _ in 0..8 {
            let current = next_semantic_revision().expect("next admission");
            assert!(current > previous);
            previous = current;
        }
    }

    #[test]
    fn captured_metadata_duplicates_require_the_same_capture_identity() {
        let root = tempfile::tempdir().expect("workspace");
        let metadata = "[package]\nname='beacon'\nversion='1.0.0'";
        let mut contents = captured_rust_contents(root.path(), metadata);
        let path = ProjectPath::new("Cargo.toml").expect("metadata path");
        let same = Arc::clone(contents.text_files.get(&path).expect("captured metadata"));
        contents.framework_sources.insert(path.clone(), same);
        validate_captured_source_identities(&contents).expect("same captured identity");
        contents.framework_sources.insert(
            path.clone(),
            Arc::new(TextSourceFile::from_content(
                path.clone(),
                metadata.to_owned(),
            )),
        );
        assert!(
            validate_captured_source_identities(&contents).is_err(),
            "identical text from a different capture is a different file"
        );
        contents.framework_sources.insert(
            path.clone(),
            Arc::new(TextSourceFile::from_content(
                path,
                "[package]\nname='compass'\nversion='1.0.0'".to_owned(),
            )),
        );
        assert!(
            built_contents(root.path(), contents, WorkspaceIndexLimits::default(), None).is_err()
        );
    }

    #[test]
    fn long_python_names_keep_structural_provider_keys_in_one_batch() {
        let root = tempfile::tempdir().expect("temporary workspace");
        let provider = registry::provider_for_extension("py").expect("the Python provider");
        let limits = SyntaxLimits::default();
        let mut contents = IndexContents::default();
        let valid_path = ProjectPath::new("src/valid.py").expect("valid path");
        let valid_content = "def beacon():\n    return 1\n".to_owned();
        let valid = TextSourceFile::from_content(valid_path, valid_content);
        contents
            .hold_source_file(
                valid.clone(),
                &root.path().join("src/valid.py"),
                provider,
                limits,
            )
            .expect("valid Python source");

        let name = "S".repeat(8_192);
        for path in ["src/wide_a.py", "src/wide_b.py"] {
            let content = format!("def {name}():\n    return 1\n");
            let project_path = ProjectPath::new(path).expect("wide path");
            let file = TextSourceFile::from_content(project_path, content);
            contents
                .hold_source_file(file, &root.path().join(path), provider, limits)
                .expect("provider parses long name");
        }

        let built = built_contents(
            root.path(),
            contents.sorted(),
            WorkspaceIndexLimits::default(),
            None,
        )
        .expect("valid long names build together");
        assert_eq!(built.left_out.len(), 0);
        assert!(built.warnings.is_empty());
        let graph = built.semantics.graph();
        assert_eq!(graph.records().len(), 6);
        let wide_records = graph
            .records()
            .iter()
            .filter(|record| {
                record.contributions().iter().any(|key| {
                    graph
                        .contribution(key)
                        .filter(|value| value.facts().is_some_and(|facts| facts.name() == name))
                        .and_then(|value| value.source())
                        .is_some_and(|binding| {
                            matches!(
                                binding.unit().key().as_str(),
                                "src/wide_a.py" | "src/wide_b.py"
                            )
                        })
                })
            })
            .collect::<Vec<_>>();
        assert_eq!(wide_records.len(), 2);
        assert!(
            graph
                .records()
                .iter()
                .any(|record| record.contributions().iter().any(|key| {
                    graph.contribution(key).is_some_and(|value| {
                        value
                            .source()
                            .is_some_and(|binding| binding.unit().key().as_str() == "src/valid.py")
                            && value.facts().is_some_and(|facts| facts.name() == "beacon")
                    })
                }))
        );
        for record in wide_records {
            let identity = record.identity().expect("long canonical address");
            assert_eq!(identity.path().declarations(), std::slice::from_ref(&name));
            assert_eq!(record.contributions().len(), 1);
            let key = &record.contributions()[0];
            let contribution = graph.contribution(key).expect("retained contribution");
            assert_eq!(contribution.facts().expect("retained facts").name(), name);
            let binding = contribution.source().expect("original physical binding");
            assert_eq!(
                key.reference().symbol().as_str(),
                rift_core::declaration_address("python", binding.unit().key().as_str(), &name, 0)
            );
            assert!(matches!(
                binding.unit().key().as_str(),
                "src/wide_a.py" | "src/wide_b.py"
            ));
            assert!(binding.range().end() > binding.range().start());
        }
    }

    #[test]
    fn test_a_path_the_wire_can_address_publishes_a_document() {
        // The document shape's address ceiling is the wire's own, so a path at the
        // longest a project path may be still publishes. A shorter ceiling here would
        // leave a legal file out of the corpus.
        let deep = std::iter::repeat_n("d".repeat(49), 19)
            .collect::<Vec<_>>()
            .join("/");
        let path = format!("{deep}/notes.md");
        assert!(
            path.len() > 512,
            "the fixture path must be longer than a short address ceiling: {}",
            path.len()
        );
        let file = TextSourceFile::from_content(
            ProjectPath::new(path).expect("a long project path is legal"),
            "hello".to_owned(),
        );
        let mut documents = Vec::new();
        push_text_documents(&mut documents, &file, 1_024, &mut LeftOut::default());
        assert_eq!(
            documents.len(),
            1,
            "a legal path publishes rather than being left out"
        );
    }

    /// A workspace whose `src/lib.rs` calls a function `src/run.rs` defines.
    fn cross_unit_fixture() -> tempfile::TempDir {
        let directory = tempfile::tempdir().expect("temporary workspace");
        fs::create_dir_all(directory.path().join("src")).expect("fixture directory");
        fs::write(
            directory.path().join("src/lib.rs"),
            "mod run;\nuse run::helper;\npub fn beacon() {\n    helper();\n}\n",
        )
        .expect("fixture source");
        fs::write(directory.path().join("src/run.rs"), "pub fn helper() {}\n")
            .expect("fixture source");
        directory
    }

    /// No shipped provider resolves a reference to the declaration it names, so the
    /// normalized graph carries no reference whatever the source spells.
    #[test]
    fn test_workspace_index_publishes_no_resolved_reference() {
        let directory = cross_unit_fixture();
        let index = indexed(directory.path(), &TextFileInclusion::default());
        assert!(
            index.own_graph().references().is_empty(),
            "the syntax publication carries declarations alone"
        );
        assert_eq!(index.static_uses().count(), 0);
    }

    #[test]
    fn test_workspace_index_publishes_the_syntax_provider_alone() {
        let directory = cross_unit_fixture();
        let index = indexed(directory.path(), &TextFileInclusion::default());
        let syntax =
            rift_core::ProviderId::new(rift_syntax::SYNTAX_PROVIDER_ID).expect("provider identity");
        let publications = index.own_graph().publications();
        assert!(publications.provider(&syntax).is_some());
        assert_eq!(
            publications.provider_count(),
            1,
            "syntax is the one provider an index build publishes"
        );
    }

    /// Captures `root` under the default policies against [`empty_publication`], reusing
    /// what `last` recorded.
    fn captured_after(root: &Path, last: &LastCapture) -> (TreeCapture, LastCapture) {
        captured_files_with_languages(
            root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
            &LanguageFileSelections::default(),
            last,
        )
        .expect("the capture must read the tree")
    }

    /// Captures `root` under the default policies against `published`, reusing what `last`
    /// recorded.
    fn captured_against(
        root: &Path,
        published: &WorkspaceIndex,
        last: &LastCapture,
    ) -> (TreeCapture, LastCapture) {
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
        .expect("the capture must read the tree")
    }

    /// Whether `root` lacks a verified status change time, after checking that the retained
    /// selection then asks for discovery: such a selection test has nothing further to prove,
    /// and says so before it returns.
    fn selection_needs_discovery(root: &Path, last: &LastCapture) -> bool {
        if crate::capture::supports_stat_reuse(root) {
            return false;
        }
        assert!(
            last.recapture_selected_cancellable(
                root,
                WorkspaceIndexLimits::default(),
                empty_publication(),
                &|| false,
            )
            .expect("metadata capture")
            .is_none(),
            "selection reuse needs a verified status change time"
        );
        eprintln!(
            "skipped: {} has no verified status change time, so the selection always asks for discovery",
            root.display()
        );
        true
    }

    #[test]
    fn selected_capture_reuses_validated_paths_and_matches_cold_after_an_edit() {
        let (directory, _) = two_file_workspace();
        let root = directory
            .path()
            .canonicalize()
            .expect("canonical workspace");
        let source = root.join("src/lib.rs");
        let text = root.join("notes.txt");
        fs::write(root.join("refused.rs"), [0xff, 0]).expect("refused source");
        // Discovery retains directory metadata, including the root changed by creating `.rift`.
        advance_capture_clock(
            &root,
            &[
                root.clone(),
                root.join("src"),
                source.clone(),
                text,
                root.join("refused.rs"),
            ],
        );
        let (first, last) = captured_after(&root, &LastCapture::default());
        if selection_needs_discovery(&root, &last) {
            return;
        }
        let project = last
            .project_path(&root, &source)
            .expect("validated source path");
        assert!(last.project_path(&root.join("src"), &source).is_none());
        let (same, next) = last
            .recapture_selected_cancellable(
                &root,
                WorkspaceIndexLimits::default(),
                empty_publication(),
                &|| false,
            )
            .expect("metadata capture")
            .expect("selection retained");
        assert_eq!(same, first);
        assert!(Arc::ptr_eq(
            project,
            next.project_path(&root, &source)
                .expect("retained validation")
        ));
        assert_eq!(next.read_paths(), 0);

        fs::write(&source, "pub fn changed_source() {}\n").expect("source edit");
        let (edited, next) = next
            .recapture_selected_cancellable(
                &root,
                WorkspaceIndexLimits::default(),
                empty_publication(),
                &|| false,
            )
            .expect("changed metadata")
            .expect("same selected paths");
        assert_eq!(next.read_paths(), 1);
        let (cold, _) = captured_after(&root, &LastCapture::default());
        assert_eq!(edited, cold);

        fs::remove_file(&source).expect("remove selected source");
        assert!(
            next.recapture_selected_cancellable(
                &root,
                WorkspaceIndexLimits::default(),
                empty_publication(),
                &|| false
            )
            .expect("removed path requests discovery")
            .is_none()
        );
        let smaller = WorkspaceIndexLimits::new(1, 1024, 4096, 4).expect("smaller bounds");
        assert!(
            next.recapture_selected_cancellable(&root, smaller, empty_publication(), &|| false)
                .expect("new limits request discovery")
                .is_none()
        );
    }

    #[test]
    fn a_folder_that_names_the_same_files_keeps_the_selection() {
        let (directory, _) = two_file_workspace();
        let root = directory.path().canonicalize().expect("workspace");
        let source = root.join("src/lib.rs");
        let ignore = root.join(".gitignore");
        rift_history::fixture::init(&root);
        fs::write(&ignore, "*.staged\n").expect("ignore policy");
        fs::create_dir(root.join("src/inner")).expect("inner folder");
        fs::write(root.join("src/inner/mod.rs"), "pub fn inner() {}\n").expect("inner source");
        let folders = [root.clone(), root.join("src"), root.join("src/inner")];
        advance_capture_clock(&root, &folders);
        advance_capture_clock(&root, &[ignore, source.clone()]);
        let (_, last) = captured_after(&root, &LastCapture::default());
        if selection_needs_discovery(&root, &last) {
            return;
        }
        let limits = WorkspaceIndexLimits::default();
        let recaptured = |last: &LastCapture| {
            last.recapture_selected_cancellable(&root, limits, empty_publication(), &|| false)
                .expect("metadata capture")
        };
        let cold = || captured_after(&root, &LastCapture::default()).0;

        for saved in [&source, &root.join("notes.txt")] {
            let staged = saved.with_extension("staged");
            fs::write(&staged, "pub fn renamed() {}\n").expect("staged save");
            fs::rename(&staged, saved).expect("renamed save");
            let (renamed, _) = recaptured(&last).expect("each folder names the same files");
            assert_eq!(renamed, cold(), "{}", saved.display());
        }
        // A file no discovery takes changes the folder and not the selection.
        fs::write(root.join("src/left.staged"), "").expect("ignored file");
        let (ignored, next) = recaptured(&last).expect("an ignored file is not selected");
        assert_eq!(ignored, cold());

        let added = root.join("src/added.rs");
        fs::write(&added, "pub fn added() {}\n").expect("added source");
        assert!(recaptured(&next).is_none(), "a new file");
        fs::remove_file(&added).expect("remove the new file");
        assert!(recaptured(&next).is_some(), "the same files again");
        fs::rename(&source, &added).expect("another name");
        assert!(recaptured(&next).is_none(), "another name");
        fs::rename(&added, &source).expect("the old name");
        fs::create_dir(root.join("src/new")).expect("new folder");
        assert!(recaptured(&next).is_none(), "a new folder");
        fs::remove_dir(root.join("src/new")).expect("remove the new folder");
        fs::write(root.join("src/.gitignore"), "lib.rs\n").expect("new ignore file");
        assert!(recaptured(&next).is_none(), "a new ignore file");
    }

    /// The `.git` file of a linked worktree keeps the discovery out of its folder, so the
    /// selection holds only while that file stays as it was observed.
    #[test]
    fn a_linked_worktree_keeps_the_selection_while_its_git_file_stays() {
        let (directory, _) = two_file_workspace();
        let root = directory.path().canonicalize().expect("workspace");
        rift_history::fixture::init(&root);
        rift_history::fixture::commit_all(&root, "introduce sources");
        let folders = [root.clone(), root.join("src")];
        advance_capture_clock(&root, &folders);
        let (_, before) = captured_after(&root, &LastCapture::default());
        if selection_needs_discovery(&root, &before) {
            return;
        }
        let limits = WorkspaceIndexLimits::default();
        let recaptured = |last: &LastCapture| {
            last.recapture_selected_cancellable(&root, limits, empty_publication(), &|| false)
                .expect("metadata capture")
        };

        let linked = root.join("linked");
        let folder = linked.to_str().expect("the fixture path is UTF-8");
        let arguments = ["worktree", "add", "-q", "--detach", folder, "HEAD"];
        rift_history::fixture::git(&root, &arguments);
        assert!(recaptured(&before).is_none(), "a `.git` file nobody saw");
        let marker = linked.join(".git");
        let source = linked.join("src/lib.rs");
        advance_capture_clock(&root, &[root.clone(), marker.clone(), source]);
        let found = ProjectPath::new("linked/src/lib.rs").expect("project path");
        let (skipped, last) = captured_after(&root, &before);
        assert!(skipped.get(&found).is_none(), "{skipped:?}");
        assert!(recaptured(&last).is_some(), "the same `.git` file");

        fs::remove_file(&marker).expect("remove the `.git` file");
        assert!(recaptured(&last).is_none(), "the `.git` file is gone");
        let (entered, _) = captured_after(&root, &last);
        assert!(entered.get(&found).is_some(), "{entered:?}");
    }

    fn completed_capture_seed(root: &Path) -> (WorkspaceIndex, LastCapture) {
        let limits = WorkspaceIndexLimits::default();
        let visibility = SourceVisibility::default();
        let cancelled = || false;
        let mut preparation = WorkspaceIndexPreparation::new(
            root,
            limits,
            &TextFileInclusion::default(),
            &LanguageFileSelections::default(),
        )
        .expect("preparation");
        let total = preparation
            .discover(&visibility, &cancelled)
            .expect("discovery");
        let empty = preparation.empty_snapshot().expect("empty index");
        let (_, mut partial) = preparation
            .capture_prepared_paths(&empty, &LastCapture::default(), &cancelled)
            .expect("partial capture");
        assert!(
            preparation
                .retain_complete_capture_selection(&visibility, &mut partial, &cancelled)
                .expect("match partial discovery")
        );
        assert!(
            partial
                .recapture_selected_cancellable(root, limits, &empty, &cancelled)
                .expect("partial selection check")
                .is_none()
        );
        let index = preparation
            .advance_to(total, &cancelled)
            .expect("complete index");
        let (verified, mut seeded) = preparation
            .capture_prepared_paths(&index, &LastCapture::default(), &cancelled)
            .expect("final physical capture");
        assert!(verified.is_current(), "{verified:?}");
        let cancelled_error = preparation
            .retain_complete_capture_selection(&visibility, &mut seeded, &|| true)
            .expect_err("cancelled selection verification");
        assert_eq!(
            cancelled_error.slug(),
            errors::index::workspace_cancelled::SLUG
        );
        assert!(
            seeded
                .recapture_selected_cancellable(root, limits, &index, &cancelled)
                .expect("unseeded selection check")
                .is_none()
        );
        assert!(
            preparation
                .retain_complete_capture_selection(&visibility, &mut seeded, &cancelled)
                .expect("same complete discovery")
        );
        (index, seeded)
    }

    #[test]
    fn completed_preparation_seeds_the_first_capture_and_detects_silent_changes() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path().canonicalize().expect("canonical root");
        let source = root.join("index.ts");
        let source_path = ProjectPath::new("index.ts").expect("path");
        let ignore = root.join(".gitignore");
        let delayed = root.join("candidate.ts");
        let delayed_path = ProjectPath::new("candidate.ts").expect("path");
        let original = "export { leaf } from './candidate.js';\n";
        fs::write(&source, original).expect("initial source");
        fs::write(&ignore, "").expect("initial ignore policy");
        advance_capture_clock(&root, &[root.clone(), source.clone(), ignore.clone()]);
        let (index, seeded) = completed_capture_seed(&root);
        let limits = WorkspaceIndexLimits::default();
        let cancelled = || false;
        if selection_needs_discovery(&root, &seeded) {
            return;
        }
        let (same, unchanged) = seeded
            .recapture_selected_cancellable(&root, limits, &index, &cancelled)
            .expect("first request metadata")
            .expect("builder selection retained");
        assert!(same.is_current(), "{same:?}");
        assert_eq!(unchanged.read_paths(), 0);

        fs::write(&source, original.replace("leaf", "twig")).expect("silent existing-file edit");
        let (changed, changed_capture) = seeded
            .recapture_selected_cancellable(&root, limits, &index, &cancelled)
            .expect("changed capture")
            .expect("file edit keeps selection");
        assert_eq!(changed_capture.read_paths(), 1);
        assert_eq!(changed.get(&source_path), Some(PathChange::Modified));
        assert_eq!(
            changed.changes(),
            captured_against(&root, &index, &LastCapture::default())
                .0
                .changes()
        );
        fs::write(&source, original).expect("restore source bytes");
        let (restored, _) = seeded
            .recapture_selected_cancellable(&root, limits, &index, &cancelled)
            .expect("restored capture")
            .expect("restore keeps selection");
        assert_eq!(restored.get(&source_path), Some(PathChange::Modified));
        assert_eq!(
            index
                .held_bytes()
                .get(&source_path)
                .map(|(bytes, _)| bytes.as_str()),
            Some(original),
            "held index stays exact"
        );

        fs::write(&delayed, "export function leaf() {}\n")
            .expect("silent earlier module candidate");
        assert!(
            seeded
                .recapture_selected_cancellable(&root, limits, &index, &cancelled)
                .expect("recheck directory metadata")
                .is_none()
        );
        let (added, rediscovered) = captured_against(&root, &index, &seeded);
        assert_eq!(
            added.changes(),
            captured_against(&root, &index, &LastCapture::default())
                .0
                .changes()
        );
        assert_eq!(added.get(&delayed_path), Some(PathChange::Added));
        fs::write(&ignore, "candidate.ts\n").expect("silent policy edit");
        assert!(
            rediscovered
                .recapture_selected_cancellable(&root, limits, &index, &cancelled)
                .expect("recheck ignore metadata")
                .is_none()
        );
        assert_eq!(
            captured_against(&root, &index, &rediscovered).0.changes(),
            captured_against(&root, &index, &LastCapture::default())
                .0
                .changes()
        );
        fs::remove_file(&delayed).expect("remove late candidate");
        fs::write(&ignore, "").expect("restore ignore input");
        let (restored, _) = captured_against(&root, &index, &LastCapture::default());
        assert_eq!(restored.get(&source_path), Some(PathChange::Modified));
        let next = index
            .rebuilt(restored.changes())
            .expect("restored publication");
        assert_eq!(next.held_bytes(), index.held_bytes());
        assert!(
            captured_against(&root, &next, &LastCapture::default())
                .0
                .is_current()
        );
    }

    #[test]
    fn selected_capture_requires_the_same_root_identity() {
        let directory = tempfile::tempdir().expect("workspace parent");
        let root = directory.path().join("workspace");
        fs::create_dir(&root).expect("workspace root");
        let root = root.canonicalize().expect("canonical root");
        fs::write(root.join("lib.rs"), "pub fn original() {}\n").expect("original source");
        advance_capture_clock(&root, std::slice::from_ref(&root));
        let (first, last) = captured_after(&root, &LastCapture::default());
        fs::rename(&root, directory.path().join("previous")).expect("move original root");
        fs::create_dir(&root).expect("replacement root");
        fs::write(root.join("lib.rs"), "pub fn replacement() {}\n").expect("replacement source");
        assert!(
            last.recapture_selected_cancellable(
                &root,
                WorkspaceIndexLimits::default(),
                empty_publication(),
                &|| false
            )
            .expect("new root requests discovery")
            .is_none()
        );
        let (cold, _) = captured_after(&root, &last);
        assert_ne!(first, cold);
    }

    #[test]
    fn selected_capture_invalidates_nested_repository_excludes() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path().canonicalize().expect("canonical root");
        let nested = root.join("nested");
        fs::create_dir(&nested).expect("nested repository");
        rift_history::fixture::init(&nested);
        let source = nested.join("lib.rs");
        let exclude = nested.join(".git/info/exclude");
        fs::write(&source, "pub fn kept() {}\n").expect("source");
        fs::write(&exclude, "").expect("empty excludes");
        advance_capture_clock(&root, &[root.clone(), nested.clone(), exclude.clone()]);
        let (first, last) = captured_after(&root, &LastCapture::default());
        if selection_needs_discovery(&root, &last) {
            return;
        }
        assert!(
            first
                .get(&ProjectPath::new("nested/lib.rs").expect("path"))
                .is_some()
        );
        assert!(
            last.recapture_selected_cancellable(
                &root,
                WorkspaceIndexLimits::default(),
                empty_publication(),
                &|| false
            )
            .expect("unchanged selection")
            .is_some()
        );
        fs::write(exclude, "lib.rs\n").expect("changed nested excludes");
        assert!(
            last.recapture_selected_cancellable(
                &root,
                WorkspaceIndexLimits::default(),
                empty_publication(),
                &|| false
            )
            .expect("changed policy")
            .is_none()
        );
        let (cold, _) = captured_after(&root, &last);
        assert!(
            cold.get(&ProjectPath::new("nested/lib.rs").expect("path"))
                .is_none()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_capture_reads_no_rules_behind_a_linked_ignore_file() {
        let directory = tempfile::tempdir().expect("workspace");
        let policy = tempfile::NamedTempFile::new().expect("external ignore policy");
        let root = directory.path().canonicalize().expect("canonical root");
        fs::write(root.join("lib.rs"), "pub fn kept() {}\n").expect("source");
        fs::write(policy.path(), "").expect("empty ignore policy");
        std::os::unix::fs::symlink(policy.path(), root.join(".gitignore")).expect("policy link");
        advance_capture_clock(&root, &[root.clone(), policy.path().to_path_buf()]);
        let (first, last) = captured_after(&root, &LastCapture::default());
        assert!(
            first
                .get(&ProjectPath::new("lib.rs").expect("path"))
                .is_some()
        );
        fs::write(policy.path(), "lib.rs\n").expect("changed linked policy");
        let (second, _) = captured_after(&root, &last);
        assert!(
            second
                .get(&ProjectPath::new("lib.rs").expect("path"))
                .is_some()
        );
    }

    /// The paths the production discovery policy admits in one test workspace.
    fn discovered_files_for_test(root: &Path) -> Vec<PathBuf> {
        let languages = LanguageFileSelections::default();
        let text_inclusion = TextFileInclusion::default();
        let language = WorkspaceLanguagePolicy::build(root, &languages, &text_inclusion)
            .expect("language policy");
        let paths = discover_counted(
            root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &Arc::new(language),
            &WorkspacePathRules::default(),
            &PreparationProgress::default(),
            &|| false,
        )
        .expect("discover fixture paths");
        paths
            .source
            .into_iter()
            .map(|(path, _)| path)
            .chain(paths.text)
            .chain(paths.lockfiles)
            .collect()
    }

    /// Waits until a filesystem marker has newer modification and status-change times than
    /// every path, so the next capture can prove unchanged file keys safe to reuse.
    fn advance_capture_clock(root: &Path, paths: &[PathBuf]) {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt as _;

        fs::create_dir_all(root.join(".rift")).expect("state directory");
        let marker = root.join(".rift/stat-probe");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            fs::write(&marker, b"timestamp probe").expect("advance filesystem timestamp");
            let marker_metadata = fs::metadata(&marker).expect("marker stat");
            #[cfg(unix)]
            let marker_changed = (marker_metadata.ctime(), marker_metadata.ctime_nsec());
            let marker_modified = marker_metadata.modified().expect("marker mtime");
            let old_files = paths.iter().all(|path| {
                let metadata = fs::metadata(path).expect("source stat");
                #[cfg(unix)]
                let old_status = (metadata.ctime(), metadata.ctime_nsec()) < marker_changed;
                #[cfg(not(unix))]
                let old_status = true;
                metadata.modified().expect("source mtime") < marker_modified && old_status
            });
            if old_files {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "filesystem timestamps advance beyond every fixture file"
            );
            std::thread::yield_now();
        }
    }

    /// A two-file workspace a server has claimed, `src/lib.rs` and `notes.txt`, and the
    /// modification time `src/lib.rs` holds.
    fn two_file_workspace() -> (tempfile::TempDir, std::time::SystemTime) {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        fs::create_dir(root.join(".rift")).expect("state directory");
        fs::create_dir_all(root.join("src")).expect("fixture directory");
        fs::write(root.join("src/lib.rs"), "pub fn kept() {}\n").expect("source");
        fs::write(root.join("notes.txt"), "plain notes\n").expect("text");
        let modified = fs::metadata(root.join("src/lib.rs"))
            .and_then(|metadata| metadata.modified())
            .expect("modification time");
        (directory, modified)
    }

    /// Rewrites `path` in place, keeping its inode, and sets its modification time.
    fn rewrite(path: &Path, bytes: &[u8], modified: std::time::SystemTime) {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(path)
            .expect("open for rewrite");
        std::io::Write::write_all(&mut file, bytes).expect("rewrite");
        file.set_modified(modified).expect("set modification time");
    }

    #[test]
    fn a_file_no_record_holds_is_keyed_by_its_captured_stat() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path().canonicalize().expect("canonical root");
        let path = root.join("opaque.bin");
        fs::write(&path, b"first bytes!").expect("fixture bytes");
        let policy = WorkspaceSourcePolicy::build(
            &root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("the fixture policy must compile");
        let stat = || {
            policy
                .visible_stat(&path)
                .expect("stat")
                .expect("visible file")
        };
        let key = || {
            policy
                .unheld_key(&path, stat())
                .expect("key")
                .expect("visible file")
        };
        let before = stat();
        let content = key();
        assert_eq!(content, stat_key(&path, before));
        assert_eq!(
            key(),
            stat_key(&path, before),
            "a verified status change time needs no read"
        );
        // On Unix the status change time distinguishes same-length rewrites even
        // when their modification time is restored.
        rewrite(
            &path,
            b"other bytes!",
            before.modified.expect("modification time"),
        );
        let after = stat();
        assert_eq!(
            (after.length, after.modified),
            (before.length, before.modified)
        );
        #[cfg(unix)]
        assert_ne!(key(), content);
        assert_eq!(key(), stat_key(&path, after));
        fs::remove_file(&path).expect("remove fixture");
        assert_eq!(policy.unheld_key(&path, after).expect("key"), None);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_visible_capture_refuses_a_symbolic_link_that_replaced_a_file() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        let path = root.join("opaque.bin");
        let replacement = root.join("replacement.bin");
        fs::write(&path, "original").expect("visible file");
        fs::write(&replacement, "replacement").expect("replacement");
        let policy = WorkspaceSourcePolicy::build(
            root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("source policy");
        let stat = policy.visible_stat(&path).expect("stat").expect("file");
        fs::remove_file(&path).expect("remove original file");
        std::os::unix::fs::symlink(&replacement, &path).expect("replace with symbolic link");
        let error = policy
            .unheld_key(&path, stat)
            .expect_err("the observed file changed before opening it");
        assert_eq!(
            error.slug(),
            errors::index::workspace_changed_during_capture::SLUG
        );
    }

    #[test]
    fn visible_capture_reuses_selected_reads_and_retains_refused_raw_bytes() {
        visible_capture_reuses_selected_reads_from(&LastCapture::default);
    }

    #[test]
    fn visible_capture_without_verified_status_change_time_reads_raw_edits() {
        visible_capture_reuses_selected_reads_from(&unverified_status_change_time);
    }

    /// Captures visible raw bytes in a chain of records that starts from `start`.
    fn visible_capture_reuses_selected_reads_from(start: &dyn Fn() -> LastCapture) {
        let directory = tempfile::tempdir().expect("workspace");
        let physical_root = directory.path().canonicalize().expect("physical root");
        let root = physical_root.as_path();
        let entries: [(&str, &[u8]); 4] = [
            ("lib.rs", b"pub fn kept() {}\n"),
            ("binary.rs", b"source\0bytes"),
            ("invalid.rs", &[0xff, 0xfe]),
            ("opaque.bin", b"unclassified bytes"),
        ];
        for (path, bytes) in entries {
            fs::write(root.join(path), bytes).expect("fixture bytes");
        }
        let text = TextFileInclusion::new(vec!["**/*.txt".to_owned()], 1_024);
        let limits = WorkspaceIndexLimits::default();
        let capture = |last: &LastCapture| {
            capture_visible_keys_with_languages_cancellable(
                root,
                limits,
                &SourceVisibility::default(),
                (&text, &LanguageFileSelections::default()),
                (empty_publication(), last),
                &|| false,
            )
            .expect("bounded visible capture")
        };
        advance_capture_clock(
            root,
            &entries
                .iter()
                .map(|(path, _)| root.join(path))
                .collect::<Vec<_>>(),
        );
        let selected = entries.len() - 1;
        let (indexed, visible, last) = capture(&start());
        assert_eq!(last.read_paths(), selected, "selected files are read once");
        assert_eq!(
            indexed.changes().len(),
            1,
            "only valid selected source is indexed"
        );
        for (path, _) in entries {
            assert!(
                visible
                    .get(&ProjectPath::new(path).expect("path"))
                    .is_some(),
                "visible keys include refused and unclassified files",
            );
        }
        let (again_indexed, again_visible, next) = capture(&last);
        assert_eq!(again_indexed, indexed);
        assert_eq!(again_visible, visible);
        assert_eq!(
            next.read_paths(),
            if start().boundary_at(root).is_some() {
                0
            } else {
                selected
            },
            "unchanged raw content uses the original stat proof, otherwise a full read"
        );
        let binary = root.join("binary.rs");
        let before_binary = FileStat::of(&fs::metadata(&binary).expect("binary stat"));
        let modified = fs::metadata(&binary)
            .expect("binary stat")
            .modified()
            .expect("mtime");
        rewrite(&binary, b"changed\0raw!", modified);
        let (_, changed, reused) = capture(&next);
        assert!(
            reused.read_paths() >= 1,
            "restored modification time does not hide raw edits"
        );
        let after_binary = FileStat::of(&fs::metadata(&binary).expect("binary stat"));
        assert_eq!(changed != visible, before_binary != after_binary);
        let (_, cold, _) = capture(&start());
        assert_eq!(changed, cold, "stat reuse equals a fresh raw read");
        if start().status_change_time_at(root) == StatusChangeTime::Unverified {
            let binary_stat = FileStat::of(&fs::metadata(&binary).expect("binary stat"));
            assert_eq!(
                changed.get(&ProjectPath::new("binary.rs").expect("path")),
                Some(stat_key(
                    &binary.canonicalize().expect("physical file"),
                    binary_stat
                )),
                "selected files use the stat already captured"
            );
            let policy =
                WorkspaceSourcePolicy::build(root, limits, &SourceVisibility::default(), &text)
                    .expect("source policy");
            let opaque = root.join("opaque.bin");
            let before_opaque = policy.visible_stat(&opaque).expect("stat").expect("file");
            let modified = fs::metadata(&opaque)
                .expect("opaque stat")
                .modified()
                .expect("mtime");
            rewrite(&opaque, b"unclassified edits", modified);
            let (_, edited, _) = capture(&reused);
            let path = ProjectPath::new("opaque.bin").expect("path");
            let opaque_record = policy.visible_stat(&opaque).expect("stat").expect("file");
            assert_eq!(
                edited.get(&path) != changed.get(&path),
                opaque_record != before_opaque
            );
            assert_eq!(
                edited.get(&path),
                policy.unheld_key(&opaque, opaque_record).expect("key")
            );
        }
    }

    #[test]
    fn visible_capture_enforces_raw_file_count_byte_bounds_and_cancellation() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        for path in ["a.bin", "b.bin"] {
            fs::write(root.join(path), b"raw\0").expect("raw source");
        }
        let text = TextFileInclusion::new(Vec::new(), 1_024);
        let capture = |limits, cancelled: &(dyn Fn() -> bool + Sync)| {
            capture_visible_keys_with_languages_cancellable(
                root,
                limits,
                &SourceVisibility::default(),
                (&text, &LanguageFileSelections::default()),
                (empty_publication(), &LastCapture::default()),
                cancelled,
            )
        };
        let limits = |files, file_bytes, total_bytes| {
            WorkspaceIndexLimits::new(files, file_bytes, total_bytes, 16).expect("bounds")
        };
        let error = capture(limits(1, 4, 8), &|| false)
            .expect_err("visible raw files retain the file-count bound");
        assert_eq!(error.slug(), errors::index::workspace_too_many_files::SLUG);
        let (indexed, visible, _) = capture(limits(2, 4, 7), &|| false)
            .expect("unindexed raw bytes do not count against the indexed source budget");
        assert!(indexed.is_current());
        assert_eq!(visible.iter().count(), 2);
        let (_, visible, last) =
            capture(limits(2, 3, 8), &|| false).expect("oversized files left out");
        assert!(
            visible.is_empty(),
            "no key describes a file past the per-file bound"
        );
        assert_eq!(last.read_paths(), 0, "no selected file is read");
        let error = capture(limits(2, 4, 8), &|| true).expect_err("cancelled capture");
        assert_eq!(error.slug(), errors::index::workspace_cancelled::SLUG);
        for (path, bytes) in [("a.rs", b"// a"), ("b.rs", b"// b")] {
            fs::write(root.join(path), bytes).expect("selected source");
        }
        let error = capture(limits(4, 4, 7), &|| false)
            .expect_err("indexed source still counts against the workspace-byte bound");
        assert_eq!(
            error.slug(),
            errors::index::workspace_workspace_too_large::SLUG
        );
        let (indexed, visible, _) = capture(limits(4, 4, 8), &|| false)
            .expect("source at its bound and raw bytes beyond it remain admitted");
        assert_eq!(indexed.changes().len(), 2);
        assert_eq!(visible.iter().count(), 4);
    }

    #[test]
    fn test_capture_of_an_unchanged_tree_equals_the_one_before() {
        let (directory, _) = two_file_workspace();
        let root = directory.path();
        let (first, last) = captured_after(root, &LastCapture::default());
        assert_eq!(
            last.read_paths(),
            2,
            "the first capture reads every admitted path: {:?}",
            discovered_files_for_test(root)
        );
        let (second, next) = captured_after(root, &last);
        assert!(
            next.read_paths() <= 2,
            "a proved boundary reuses both files; unavailable timestamp proof reads both"
        );
        assert_eq!(second, first);
        let (_, again) = captured_after(root, &next);
        assert!(
            again.read_paths() <= 2,
            "reuse keeps its original proof; no proof reads both files"
        );
    }

    #[test]
    fn test_capture_tracks_case_distinct_paths_and_case_only_rename() {
        use same_file::Handle;

        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        let source_directory = root.join("src");
        fs::create_dir(&source_directory).expect("source directory");
        let upper = source_directory.join("Case.rs");
        let lower = source_directory.join("case.rs");
        let intermediate = source_directory.join("rename.rs");
        fs::write(&upper, "pub fn upper() {}\n").expect("upper-case source");

        let (first, first_capture) = captured_after(root, &LastCapture::default());
        assert_eq!(
            first.changes().len(),
            1,
            "first capture records one source path"
        );
        assert_eq!(first_capture.read_paths(), 1, "first capture reads source");

        fs::write(&lower, "pub fn lower() {}\n").expect("lower-case source");
        let upper_identity = Handle::from_path(&upper).expect("open upper-case path identity");
        let lower_identity = Handle::from_path(&lower).expect("open lower-case path identity");
        let paths_are_distinct = upper_identity != lower_identity;
        let (both_spellings, both_capture) = captured_after(root, &first_capture);
        assert_eq!(
            both_spellings.changes().len(),
            if paths_are_distinct { 2 } else { 1 },
            "capture follows filesystem path identity for case-distinct names"
        );
        if paths_are_distinct {
            assert!(
                both_spellings
                    .get(&ProjectPath::new("src/Case.rs").expect("upper project path"))
                    .is_some(),
                "case-sensitive filesystem retains upper-case path"
            );
            assert!(
                both_spellings
                    .get(&ProjectPath::new("src/case.rs").expect("lower project path"))
                    .is_some(),
                "case-sensitive filesystem retains lower-case path"
            );
        } else {
            assert!(
                both_spellings
                    .changes()
                    .iter()
                    .all(|(path, _)| { matches!(path.as_str(), "src/Case.rs" | "src/case.rs") }),
                "case-insensitive filesystem records one spelling of shared path"
            );
            assert_eq!(
                fs::read(&upper).expect("read upper-case alias"),
                fs::read(&lower).expect("read lower-case alias"),
                "case-insensitive names resolve to same file"
            );
        }
        if paths_are_distinct {
            fs::remove_file(&lower).expect("remove lower-case path before rename");
        }
        fs::rename(&upper, &intermediate).expect("rename source to intermediate spelling");
        fs::rename(&intermediate, &lower).expect("rename source to lower-case spelling");
        fs::write(&lower, "pub fn renamed() {}\n").expect("write renamed source");

        let (renamed, renamed_capture) = captured_after(root, &both_capture);
        assert_eq!(
            renamed.changes().len(),
            1,
            "renamed tree contains one source path"
        );
        assert!(
            renamed
                .get(&ProjectPath::new("src/Case.rs").expect("upper project path"))
                .is_none(),
            "capture drops the old path spelling"
        );
        assert!(
            renamed
                .get(&ProjectPath::new("src/case.rs").expect("lower project path"))
                .is_some(),
            "capture records the renamed path spelling"
        );
        assert_eq!(renamed_capture.read_paths(), 1, "renamed file is read");

        let cold = WorkspaceIndex::build(
            root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("cold build after case-only rename");
        assert!(
            captured_against(root, &cold, &LastCapture::default())
                .0
                .is_current(),
            "incremental capture matches cold build after case-only rename"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_capture_reuses_files_after_filesystem_timestamp_advances() {
        let (directory, _) = two_file_workspace();
        let root = directory.path();
        let paths = [root.join("src/lib.rs"), root.join("notes.txt")];
        if !crate::capture::supports_stat_reuse(root) {
            let (first, last) = captured_after(root, &LastCapture::default());
            let (second, next) = captured_after(root, &last);
            assert_eq!(
                next.read_paths(),
                last.read_paths(),
                "unsupported filesystem type uses full reads on every capture"
            );
            assert_eq!(second, first);
            return;
        }
        advance_capture_clock(root, &paths);

        let (first, last) = captured_after(root, &LastCapture::default());
        assert_eq!(
            last.read_paths(),
            2,
            "first capture reads each fixture file"
        );
        let (second, next) = captured_after(root, &last);
        assert_eq!(
            next.read_paths(),
            0,
            "strictly older files reuse captured verdicts"
        );
        assert_eq!(second, first);
    }

    #[test]
    fn test_capture_does_not_recreate_a_removed_root() {
        let parent = tempfile::tempdir().expect("parent directory");
        let root = parent.path().join("removed");
        let error = captured_files(
            &root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
        )
        .expect_err("a removed root refuses capture");
        assert_eq!(error.slug(), errors::index::workspace_invalid_root::SLUG);
        assert!(!root.exists(), "capture must not recreate a removed root");
    }

    /// `git clean -fdx` deletes `.rift` under a running server. The captures after it reuse
    /// their records as before, and leave the folder gone.
    #[test]
    fn test_captures_reuse_their_records_after_the_state_directory_is_deleted() {
        let (directory, _) = two_file_workspace();
        let root = directory.path();
        if !crate::capture::supports_stat_reuse(root) {
            eprintln!("skipped: filesystem does not verify stat identities");
            return;
        }
        rift_history::fixture::init(root);
        fs::create_dir(root.join(".git/.rift")).expect("shared state directory");
        advance_capture_clock(root, &[root.join("src/lib.rs"), root.join("notes.txt")]);
        let (_, last) = captured_after(root, &LastCapture::default());

        fs::remove_dir_all(root.join(".rift")).expect("delete the state directory");
        let (_, next) = captured_after(root, &last);
        assert_eq!(next.read_paths(), 0, "unchanged files are not read again");
        assert!(!root.join(".rift").exists());
        assert_eq!(
            fs::read_dir(root.join(".git/.rift"))
                .expect("entries")
                .count(),
            0,
            "a capture adds nothing to the shared state directory"
        );
    }

    /// Git deletes the entries of a worktree it removes, then the folder. The folder a server
    /// still captures at that moment gains no `.rift` again, so Git can delete it.
    #[test]
    fn test_a_capture_beside_a_removal_leaves_the_folder_empty() {
        let (directory, _) = two_file_workspace();
        let root = directory.path();
        let state = root.join(rift_core::constants::RIFT_STATE_DIRECTORY);
        let (_, last) = captured_after(root, &LastCapture::default());

        fs::remove_dir_all(&state).expect("remove the state directory");
        let (_, next) = captured_after(root, &last);
        assert_eq!(next.read_paths(), 2, "no boundary proves an earlier read");
        fs::remove_dir_all(root.join("src")).expect("remove the source folder");
        fs::remove_file(root.join("notes.txt")).expect("remove the text file");
        let (_, _) = captured_after(root, &next);

        fs::remove_dir(root).expect("the folder is empty");
    }

    #[cfg(unix)]
    #[test]
    fn test_capture_does_not_reuse_across_a_symlinked_state_directory() {
        use std::os::unix::fs::symlink;

        let (directory, _) = two_file_workspace();
        let root = directory.path();
        let (_, last) = captured_after(root, &LastCapture::default());
        let state = root.join(rift_core::constants::RIFT_STATE_DIRECTORY);
        fs::create_dir_all(&state).expect("state directory");
        fs::remove_dir_all(&state).expect("remove state directory");
        let external = tempfile::tempdir().expect("external state directory");
        symlink(external.path(), &state).expect("symlink state directory");

        let (_, next) = captured_after(root, &last);
        assert_eq!(
            next.read_paths(),
            2,
            "a state path that leaves the workspace filesystem disables reuse"
        );
    }

    /// A capture record prints how many paths it holds and how many it read, never the
    /// paths or their file keys.
    #[test]
    fn test_a_capture_record_prints_its_counts() {
        let (directory, _) = two_file_workspace();
        let root = directory.path();
        let (first, last) = captured_after(root, &LastCapture::default());
        assert_eq!(format!("{last:?}"), "LastCapture { paths: 2, read: 2, .. }");
        let (second, next) = captured_after(root, &last);
        assert!(
            next.read_paths() <= 2,
            "capture record counts each path independently"
        );
        assert_eq!(
            format!("{next:?}"),
            format!(
                "LastCapture {{ paths: 2, read: {}, .. }}",
                next.read_paths()
            )
        );
        assert_eq!(second, first);
    }

    /// A request-time capture refuses a language selection the build refuses, before it
    /// reads a file.
    #[test]
    fn test_capture_refuses_a_language_selection_the_build_refuses() {
        let (directory, _) = two_file_workspace();
        let mut configuration = rift_protocol::configuration::WorkspaceConfiguration::default();
        configuration.languages.insert(
            "ruby".to_owned(),
            rift_protocol::configuration::LanguageConfiguration::default(),
        );
        let languages = LanguageFileSelections::from(&configuration);
        let error = captured_files_with_languages(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
            &languages,
            &LastCapture::default(),
        )
        .expect_err("an unshipped language names no include");
        assert_eq!(
            error.slug(),
            errors::index::workspace_language_include_required::SLUG
        );
    }

    /// A file and a folder closed when the index was built are no change to a capture that
    /// meets them closed, and both are named once they open.
    #[cfg(unix)]
    #[test]
    fn test_capture_agrees_with_an_index_over_entries_the_process_cannot_read() {
        use std::os::unix::fs::PermissionsExt as _;

        for mode in [0o000, 0o444] {
            let (directory, _) = two_file_workspace();
            let root = fs::canonicalize(directory.path()).expect("canonical root");
            let (locked, sealed) = (root.join("locked"), root.join("sealed.rs"));
            fs::create_dir(&locked).expect("locked directory");
            fs::write(locked.join("inner.rs"), "pub fn inner() {}\n").expect("inner source");
            fs::write(&sealed, "pub fn sealed() {}\n").expect("sealed source");
            fs::set_permissions(&locked, fs::Permissions::from_mode(mode)).expect("close folder");
            fs::set_permissions(&sealed, fs::Permissions::from_mode(0o000)).expect("close file");
            let index = indexed(&root, &TextFileInclusion::default());
            let (closed, last) = captured_against(&root, &index, &LastCapture::default());
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).expect("open folder");
            fs::set_permissions(&sealed, fs::Permissions::from_mode(0o644)).expect("open file");
            let (open, _) = captured_against(&root, &index, &last);

            assert!(closed.is_current(), "{mode:o}: {closed:?}");
            for path in ["locked/inner.rs", "sealed.rs"] {
                assert_eq!(
                    open.get(&project(path)),
                    Some(PathChange::Added),
                    "{mode:o}: {path}"
                );
            }
        }
    }

    /// Files the index holds that the process can read no more are changes, and no other
    /// file is.
    #[cfg(unix)]
    #[test]
    fn test_capture_names_held_files_the_process_can_no_longer_read() {
        use std::os::unix::fs::PermissionsExt as _;

        for mode in [0o000, 0o444] {
            let (directory, _) = two_file_workspace();
            let root = fs::canonicalize(directory.path()).expect("canonical root");
            let (locked, sealed) = (root.join("locked"), root.join("sealed.rs"));
            fs::create_dir(&locked).expect("locked directory");
            fs::write(locked.join("inner.rs"), "pub fn inner() {}\n").expect("inner source");
            fs::write(&sealed, "pub fn sealed() {}\n").expect("sealed source");
            let index = indexed(&root, &TextFileInclusion::default());
            fs::set_permissions(&locked, fs::Permissions::from_mode(mode)).expect("close folder");
            fs::set_permissions(&sealed, fs::Permissions::from_mode(0o000)).expect("close file");
            let (capture, _) = captured_against(&root, &index, &LastCapture::default());
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).expect("open folder");
            fs::set_permissions(&sealed, fs::Permissions::from_mode(0o644)).expect("open file");

            assert_eq!(
                capture.get(&project("locked/inner.rs")),
                Some(PathChange::Removed),
                "{mode:o}"
            );
            assert_eq!(
                capture.get(&project("sealed.rs")),
                Some(PathChange::Modified),
                "{mode:o}"
            );
            assert_eq!(capture.changes().len(), 2, "{mode:o}: {capture:?}");
        }
    }

    /// An indexed capture never opens a file no language or text rule selects. A visible
    /// capture can key that file without opening it when the status change time is verified.
    #[cfg(unix)]
    #[test]
    fn test_visible_capture_keys_an_unselected_file_the_process_cannot_read() {
        use std::os::unix::fs::PermissionsExt as _;

        let (directory, _) = two_file_workspace();
        let root = fs::canonicalize(directory.path()).expect("canonical root");
        let sealed = root.join("sealed.bin");
        fs::write(&sealed, b"sealed\0bytes").expect("sealed file");
        fs::set_permissions(&sealed, fs::Permissions::from_mode(0o000)).expect("remove read");
        let limits = WorkspaceIndexLimits::default();
        let visibility = SourceVisibility::default();
        let text = TextFileInclusion::new(vec!["**/*.txt".to_owned()], 1_024);
        let languages = LanguageFileSelections::default();
        let last = LastCapture::with_status_change_time(StatusChangeTime::Verified);
        let indexed =
            captured_files_with_languages(&root, limits, &visibility, &text, &languages, &last);
        let visible = capture_visible_keys_with_languages_cancellable(
            &root,
            limits,
            &visibility,
            (&text, &languages),
            (empty_publication(), &last),
            &|| false,
        );
        fs::set_permissions(&sealed, fs::Permissions::from_mode(0o644)).expect("restore read");
        indexed.expect("the indexed capture never opens an unselected file");
        let (_, visible, _) = visible.expect("an unselected file is keyed by its stat alone");
        assert!(
            visible
                .get(&ProjectPath::new("sealed.bin").expect("sealed path"))
                .is_some()
        );
    }

    /// Every cancellation check a visible capture makes refuses it as cancelled: the
    /// indexed capture's, the source policy's, and each visible read's.
    #[test]
    fn test_visible_capture_stops_when_cancelled_at_each_check() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (directory, _) = two_file_workspace();
        let root = directory.path();
        let limits = WorkspaceIndexLimits::default();
        let visibility = SourceVisibility::default();
        let text = TextFileInclusion::default();
        let languages = LanguageFileSelections::default();
        let last = LastCapture::default();
        let checks = AtomicUsize::new(0);
        let counted = || {
            checks.fetch_add(1, Ordering::SeqCst);
            false
        };
        capture_visible_keys_with_languages_cancellable(
            root,
            limits,
            &visibility,
            (&text, &languages),
            (empty_publication(), &last),
            &counted,
        )
        .expect("an uncancelled visible capture completes");
        let made = checks.load(Ordering::SeqCst);
        for passed in 0..made {
            let checks = AtomicUsize::new(0);
            let cancelled = || checks.fetch_add(1, Ordering::SeqCst) >= passed;
            let error = capture_visible_keys_with_languages_cancellable(
                root,
                limits,
                &visibility,
                (&text, &languages),
                (empty_publication(), &last),
                &cancelled,
            )
            .expect_err("a cancelled visible capture refuses");
            assert_eq!(
                error.slug(),
                errors::index::workspace_cancelled::SLUG,
                "the check after {passed} passed checks"
            );
        }
    }

    /// A directory removed while a capture walks the tree leaves the capture, whichever
    /// check the removal lands at: a walk that meets the listed directory gone treats it
    /// as absent, and the capture answers the tree without it rather than refusing with
    /// a filesystem failure. Regression for the root workspace read refused with
    /// `storage_failure` naming a build directory deleted beside the server.
    #[test]
    fn test_visible_capture_drops_a_directory_removed_during_the_walk() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        fn workspace() -> tempfile::TempDir {
            let directory = tempfile::tempdir().expect("workspace");
            let root = directory.path();
            for (path, text) in [
                ("a/kept.rs", "pub fn first() {}\n"),
                ("b/nested/gone.rs", "pub fn removed() {}\n"),
                ("c/kept.rs", "pub fn last() {}\n"),
            ] {
                let path = root.join(path);
                fs::create_dir_all(path.parent().expect("fixture parent")).expect("directory");
                fs::write(path, text).expect("source");
            }
            directory
        }
        let limits = WorkspaceIndexLimits::default();
        let visibility = SourceVisibility::default();
        let text = TextFileInclusion::default();
        let languages = LanguageFileSelections::default();
        let last = LastCapture::default();
        let checks = AtomicUsize::new(0);
        let counted = || {
            checks.fetch_add(1, Ordering::SeqCst);
            false
        };
        let directory = workspace();
        capture_visible_keys_with_languages_cancellable(
            directory.path(),
            limits,
            &visibility,
            (&text, &languages),
            (empty_publication(), &last),
            &counted,
        )
        .expect("an undisturbed visible capture completes");
        let made = checks.load(Ordering::SeqCst);
        let kept = ProjectPath::new("a/kept.rs").expect("kept path");
        for passed in 0..made {
            let directory = workspace();
            let removed = directory.path().join("b");
            let checks = AtomicUsize::new(0);
            let done = AtomicBool::new(false);
            let removing = || {
                if checks.fetch_add(1, Ordering::SeqCst) == passed
                    && !done.swap(true, Ordering::SeqCst)
                {
                    fs::remove_dir_all(&removed).expect("remove the directory mid-walk");
                }
                false
            };
            let (indexed, visible, _) = capture_visible_keys_with_languages_cancellable(
                directory.path(),
                limits,
                &visibility,
                (&text, &languages),
                (empty_publication(), &last),
                &removing,
            )
            .unwrap_or_else(|error| {
                panic!("a removal at check {passed} refused the capture: {error:?}")
            });
            assert!(indexed.get(&kept).is_some(), "check {passed}: {indexed:?}");
            assert!(visible.get(&kept).is_some(), "check {passed}: {visible:?}");
        }
    }

    /// A walk drops a removed entry even after a permission error (#785).
    #[test]
    fn test_walk_drops_removed_entries_after_a_permission_error() {
        for remove_parent in [false, true] {
            let directory = tempfile::tempdir().expect("workspace");
            let root = directory.path();
            let parent = root.join("nested");
            fs::create_dir(&parent).expect("parent directory");
            let path = parent.join("gone.rs");
            fs::write(&path, "pub fn removed() {}\n").expect("source");
            let error = ignore::Error::WithPath {
                path: path.clone(),
                err: Box::new(ignore::Error::Io(std::io::Error::from(
                    std::io::ErrorKind::PermissionDenied,
                ))),
            };
            if remove_parent {
                fs::remove_dir_all(&parent).expect("remove parent after the failure");
            } else {
                fs::remove_file(&path).expect("remove entry after the failure");
            }
            let entry = super::walked_entry(root, Err(error)).expect("removed entry is absent");
            assert!(entry.is_none());
        }
    }

    /// A walk passes over an entry it has no permission to read, and refuses when that is
    /// the root itself.
    #[test]
    fn test_walk_passes_over_a_permission_error_below_the_root_only() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        let path = root.join("kept.rs");
        fs::write(&path, "pub fn kept() {}\n").expect("source");
        let denied = |path: &Path| ignore::Error::WithPath {
            path: path.to_path_buf(),
            err: Box::new(ignore::Error::Io(std::io::Error::from(
                std::io::ErrorKind::PermissionDenied,
            ))),
        };
        assert_eq!(
            super::denied_below(root, &denied(&path)),
            Some(path.clone())
        );
        let entry = super::walked_entry(root, Err(denied(&path))).expect("the walk goes on");
        assert!(entry.is_none());

        assert_eq!(super::denied_below(root, &denied(root)), None);
        let error = super::walked_entry(root, Err(denied(root))).expect_err("a closed root");
        assert_eq!(error.slug(), errors::index::workspace_filesystem::SLUG);
        assert_eq!(error_path(&error).as_deref(), Some(root));
    }

    #[test]
    fn test_walk_refuses_a_missing_root_or_a_path_outside_the_root() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path().join("removed");
        for path in [&root, directory.path()] {
            let error = ignore::Error::WithPath {
                path: path.to_path_buf(),
                err: Box::new(ignore::Error::Io(std::io::Error::from(
                    std::io::ErrorKind::NotFound,
                ))),
            };
            let error = super::walked_entry(&root, Err(error)).expect_err("walk boundary refuses");
            assert_eq!(error.slug(), errors::index::workspace_filesystem::SLUG);
            assert_eq!(error_path(&error).as_deref(), Some(path));
        }
    }

    #[test]
    fn test_capture_reads_again_a_path_whose_modification_time_moved() {
        let (directory, modified) = two_file_workspace();
        let root = directory.path();
        let (first, last) = captured_after(root, &LastCapture::default());
        rewrite(
            &root.join("src/lib.rs"),
            b"pub fn moved() {}\n",
            modified + std::time::Duration::from_secs(2),
        );
        let (second, next) = captured_after(root, &last);
        assert!(
            matches!(next.read_paths(), 1 | 2),
            "the edited path is read; files without boundary proof use full-read fallback"
        );
        assert_ne!(second, first);
        let (fresh, _) = captured_after(root, &LastCapture::default());
        assert_eq!(
            second, fresh,
            "the reused capture names what a full read names"
        );
    }

    #[test]
    fn test_capture_reads_again_under_other_limits() {
        let (directory, _) = two_file_workspace();
        let root = directory.path();
        let (_, last) = captured_after(root, &LastCapture::default());
        let limits = WorkspaceIndexLimits {
            files_max: WorkspaceIndexLimits::default().files_max - 1,
            ..WorkspaceIndexLimits::default()
        };
        let (_, next) = captured_files_with_languages(
            root,
            limits,
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
            &LanguageFileSelections::default(),
            &last,
        )
        .expect("the capture must read the tree");
        assert_eq!(
            next.read_paths(),
            2,
            "a record under other limits is not reused"
        );
    }

    /// A same-size rewrite that restores the modification time still moves the status
    /// change time, so the capture reads the file again and sees the rewrite.
    #[cfg(unix)]
    #[test]
    fn test_capture_reads_again_a_same_size_rewrite_that_restores_the_modification_time() {
        use std::os::unix::fs::MetadataExt as _;

        let (directory, modified) = two_file_workspace();
        let root = directory.path();
        let path = root.join("src/lib.rs");
        let (first, last) = captured_after(root, &LastCapture::default());
        if !crate::capture::supports_stat_reuse(root) {
            rewrite(&path, b"pub fn keep() {}\n", modified);
            let (second, next) = captured_after(root, &last);
            let (fresh, _) = captured_after(root, &LastCapture::default());
            assert_eq!(
                next.read_paths(),
                last.read_paths(),
                "unsupported filesystem type reads every path after restored-time rewrite"
            );
            assert_ne!(second, first);
            assert_eq!(second, fresh);
            return;
        }
        let recorded = fs::metadata(&path).expect("recorded stat");
        let changed = |metadata: &fs::Metadata| (metadata.ctime(), metadata.ctime_nsec());
        // The rewrite repeats until the status change clock moves, so the case under test
        // isolates a restored modification time.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            rewrite(&path, b"pub fn keep() {}\n", modified);
            let current = fs::metadata(&path).expect("rewritten stat");
            if changed(&current) != changed(&recorded) {
                assert_eq!(
                    current.len(),
                    recorded.len(),
                    "the rewrite keeps the length"
                );
                assert_eq!(current.ino(), recorded.ino(), "the rewrite keeps the inode");
                assert_eq!(
                    current.modified().expect("modification time"),
                    modified,
                    "the rewrite restores the modification time"
                );
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "status change clock moved before the test deadline"
            );
            std::thread::yield_now();
        }
        let (second, next) = captured_after(root, &last);
        assert!(
            matches!(next.read_paths(), 1 | 2),
            "the moved status change time reads it; unproved paths use full-read fallback"
        );
        assert_ne!(second, first);
        let (fresh, _) = captured_after(root, &LastCapture::default());
        assert_eq!(second, fresh);
    }

    #[cfg(unix)]
    #[test]
    fn test_capture_repeated_restored_modification_time_rewrites_match_full_reads() {
        let (directory, modified) = two_file_workspace();
        let root = directory.path();
        let path = root.join("src/lib.rs");
        let (_, first) = captured_after(root, &LastCapture::default());
        let mut last;
        if crate::capture::supports_stat_reuse(root) {
            advance_capture_clock(root, &[path.clone(), root.join("notes.txt")]);
            let (_, first) = captured_after(root, &LastCapture::default());
            let (_, next) = captured_after(root, &first);
            assert_eq!(
                next.read_paths(),
                0,
                "restored-time rewrites start after proven file_key reuse"
            );
            last = next;
        } else {
            let (_, next) = captured_after(root, &first);
            assert_eq!(
                next.read_paths(),
                first.read_paths(),
                "unsupported filesystem type reads every file"
            );
            last = next;
        }
        for (index, name) in (0..32)
            .map(|index| if index % 2 == 0 { "beta" } else { "zeta" })
            .enumerate()
        {
            let contents = format!("pub fn {name}() {{}}\n");
            rewrite(&path, contents.as_bytes(), modified);
            assert_eq!(
                fs::metadata(&path).expect("rewritten stat").len(),
                u64::try_from(contents.len()).expect("fixture length fits u64")
            );
            let (captured, next) = captured_after(root, &last);
            let (fresh, _) = captured_after(root, &LastCapture::default());
            assert_eq!(
                captured, fresh,
                "capture after rewrite {index} matches full read"
            );
            if crate::capture::supports_stat_reuse(root) {
                assert!(matches!(next.read_paths(), 1 | 2));
            } else {
                assert_eq!(
                    next.read_paths(),
                    last.read_paths(),
                    "unsupported filesystem type reads every file after rewrite {index}"
                );
            }
            last = next;
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_capture_reads_files_after_root_directory_replacement() {
        let parent = tempfile::tempdir().expect("workspace parent");
        let root = parent.path().join("workspace");
        fs::create_dir_all(root.join("src")).expect("source directory");
        fs::create_dir(root.join(".rift")).expect("state directory");
        fs::write(root.join("src/lib.rs"), "pub fn kept() {}\n").expect("source file");
        fs::write(root.join("notes.txt"), "plain notes\n").expect("text file");
        let index = indexed(&root, &TextFileInclusion::default());
        let (first, last) = captured_against(&root, &index, &LastCapture::default());
        assert!(first.is_current(), "{first:?}");
        let displaced = parent.path().join("displaced");
        fs::rename(&root, &displaced).expect("move captured root aside");
        fs::create_dir(&root).expect("replace root directory");
        fs::create_dir(root.join("src")).expect("replacement source directory");
        fs::create_dir(root.join(".rift")).expect("replacement state directory");
        fs::write(root.join("src/lib.rs"), "pub fn kept() {}\n").expect("replacement source");
        fs::write(root.join("notes.txt"), "plain notes\n").expect("replacement notes");

        let (second, next) = captured_against(&root, &index, &last);
        assert_eq!(
            next.read_paths(),
            2,
            "a replacement root cannot reuse the displaced root's file records"
        );
        assert_eq!(
            second.changes().len(),
            index
                .text_files
                .values()
                .filter(|file| file.read_record().is_some_and(|read| read.proven))
                .count(),
            "replacement files with proven stat identities have new keys"
        );
    }

    /// A record whose captures run without a verified status change time, as on Windows.
    fn unverified_status_change_time() -> LastCapture {
        LastCapture::with_status_change_time(crate::capture::StatusChangeTime::Unverified)
    }

    #[test]
    fn test_capture_without_verified_status_change_time_has_no_boundary() {
        let (directory, _) = two_file_workspace();
        let root = directory.path();
        assert!(
            crate::capture::CaptureBoundary::create(
                root,
                crate::capture::StatusChangeTime::Unverified
            )
            .is_none()
        );
        assert!(unverified_status_change_time().boundary_at(root).is_none());
        let (_, last) = captured_after(root, &unverified_status_change_time());
        let (_, next) = captured_after(root, &last);
        assert_eq!(
            next.read_paths(),
            2,
            "a record keeps the status change time it was captured with"
        );
        assert!(
            next.recapture_selected_cancellable(
                root,
                WorkspaceIndexLimits::default(),
                empty_publication(),
                &|| false
            )
            .expect("metadata capture")
            .is_none(),
            "selection reuse needs a verified status change time"
        );
    }

    #[test]
    fn test_capture_full_reads_windows_rewrites_with_writer_open()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::fs::OpenOptions;
        use std::io::{Seek, SeekFrom, Write};

        let (directory, modified) = two_file_workspace();
        let root = directory.path();
        let path = root.join("src/lib.rs");
        let mut writer = OpenOptions::new().read(true).write(true).open(&path)?;
        let (_, mut last) = captured_after(root, &unverified_status_change_time());
        for (index, name) in (0..32)
            .map(|index| if index % 2 == 0 { "beta" } else { "zeta" })
            .enumerate()
        {
            writer.seek(SeekFrom::Start(0))?;
            let contents = format!("pub fn {name}() {{}}\n");
            writer.write_all(contents.as_bytes())?;
            writer.set_modified(modified)?;
            assert_eq!(fs::metadata(&path)?.len(), contents.len() as u64);
            let (captured, next) = captured_after(root, &last);
            assert_eq!(
                next.read_paths(),
                2,
                "capture reads both files while writer remains open after rewrite {index}"
            );
            let (fresh, _) = captured_after(root, &LastCapture::default());
            assert_eq!(
                captured, fresh,
                "capture after rewrite {index} matches full read"
            );
            last = next;
        }
        Ok(())
    }

    #[test]
    fn test_capture_full_reads_repeated_same_size_rewrites_with_restored_modification_time() {
        let (directory, modified) = two_file_workspace();
        let root = directory.path();
        let path = root.join("src/lib.rs");
        let (_, mut last) = captured_after(root, &unverified_status_change_time());
        for (index, name) in (0..32)
            .map(|index| if index % 2 == 0 { "beta" } else { "zeta" })
            .enumerate()
        {
            rewrite(
                &path,
                format!("pub fn {name}() {{}}\n").as_bytes(),
                modified,
            );
            let (captured, next) = captured_after(root, &last);
            assert_eq!(
                next.read_paths(),
                2,
                "platform without verified status change time reads every path at rewrite {index}"
            );
            let (fresh, _) = captured_after(root, &LastCapture::default());
            assert_eq!(
                captured, fresh,
                "capture after rewrite {index} matches a full read"
            );
            last = next;
        }
    }

    /// The file keys a rebuild of `previous` holds where a cold build of the same tree is
    /// `cold`: the same ones, but for a file whose stat record `previous` holds too. There
    /// the key counts the contents found under that record, and a cold build finds the first.
    fn states_after(
        previous: &WorkspaceIndex,
        cold: &WorkspaceIndex,
    ) -> WorkspaceFileKeys<FileState> {
        let bytes = cold.held_bytes();
        WorkspaceFileKeys::new(cold.file_states().iter().map(|(path, state)| {
            let held = previous.held_record(path).filter(|held| {
                held.state.key().capture_identity() == state.key().capture_identity()
            });
            let state = match held {
                Some(held) if held.bytes == bytes[path].0.as_bytes() => held.state,
                Some(held) => held.state.key().rewritten().file_state(state.executable()),
                None => state,
            };
            (path.clone(), state)
        }))
    }

    /// Same-size rewrites that restore an earlier modification time, as Git's racily-clean
    /// check exercises them: each capture in one chain of records names what a fresh
    /// capture names, and the publication it moves to holds what a cold build holds. Where
    /// no status change time shows such a rewrite, the file's key counts it.
    fn retained_capture_matches_cold_build_across_restored_rewrites(start: &LastCapture) {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        let source = root.join("source.rs");
        fs::write(&source, b"fn alpha() {}\n").expect("source");
        let published = std::cell::RefCell::new(indexed(root, &TextFileInclusion::default()));
        let paired = |last: &LastCapture, case: &str| {
            let current = published.borrow();
            let (captured, next) = captured_against(root, &current, last);
            assert_eq!(
                captured,
                captured_against(
                    root,
                    &current,
                    &if start.boundary_at(root).is_some() {
                        LastCapture::default()
                    } else {
                        unverified_status_change_time()
                    }
                )
                .0,
                "incremental capture must match a fresh capture after {case}"
            );
            let next_publication = current
                .rebuilt(captured.changes())
                .expect("the capture's changes publish");
            let cold = indexed(root, &TextFileInclusion::default());
            assert_eq!(
                next_publication.held_bytes(),
                cold.held_bytes(),
                "the publication holds what a cold build holds after {case}"
            );
            assert_eq!(
                next_publication.file_states(),
                states_after(&current, &cold),
                "each key names the bytes a cold build reads after {case}"
            );
            drop(current);
            *published.borrow_mut() = next_publication;
            (captured, next)
        };
        let (initial, mut last) = paired(start, "initial capture");
        assert!(initial.is_current(), "{initial:?}");
        for _ in 0..3 {
            let (unchanged, next) = paired(&last, "unchanged publication");
            assert!(unchanged.is_current(), "{unchanged:?}");
            if start.status_change_time_at(root) == StatusChangeTime::Unverified {
                assert_eq!(next.read_paths(), 1, "unproven stats require fresh bytes");
            }
            assert_eq!(unchanged.revision, initial.revision);
            last = next;
        }
        fs::write(&source, b"fn bravo() {}\n").expect("ordinary edit");
        let (captured, next) = paired(&last, "ordinary edit");
        assert!(!captured.is_current(), "ordinary edit changes the capture");
        last = next;
        for (case, restored, bytes) in [
            (
                "racy rewrite",
                std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_750_000_000),
                b"fn delta() {}\n",
            ),
            (
                "restored old modification time rewrite",
                std::time::UNIX_EPOCH + std::time::Duration::from_hours(438_288),
                b"fn gamma() {}\n",
            ),
        ] {
            fs::OpenOptions::new()
                .write(true)
                .open(&source)
                .and_then(|file| file.set_modified(restored))
                .expect("set baseline modification time");
            let (baseline, next) = paired(&last, "baseline");
            assert!(!baseline.is_current(), "a time change moves the capture");
            rewrite(&source, bytes, restored);
            let (captured, next) = paired(&next, case);
            assert!(!captured.is_current(), "{case} changes the capture");
            last = next;
        }
    }

    #[test]
    fn retained_capture_matches_cold_build_across_restored_rewrites_on_this_platform() {
        retained_capture_matches_cold_build_across_restored_rewrites(&LastCapture::default());
    }

    #[test]
    fn retained_capture_without_verified_status_change_time_matches_cold_build() {
        retained_capture_matches_cold_build_across_restored_rewrites(
            &unverified_status_change_time(),
        );
    }

    #[test]
    fn test_workspace_rebuild_stops_when_cancelled_between_changed_paths() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let directory = tempfile::tempdir().expect("workspace");
        fs::write(directory.path().join("a.rs"), "pub fn first() {}\n").expect("source");
        fs::write(directory.path().join("b.rs"), "pub fn second() {}\n").expect("source");
        let index = indexed(directory.path(), &TextFileInclusion::default());
        fs::write(directory.path().join("a.rs"), "pub fn changed_first() {}\n")
            .expect("changed source");
        fs::write(
            directory.path().join("b.rs"),
            "pub fn changed_second() {}\n",
        )
        .expect("changed source");
        let changes = resolved(&index, directory.path(), &["a.rs", "b.rs"]);
        assert_eq!(changes.len(), 2, "both named paths need replacement");
        let checks = AtomicUsize::new(0);
        // The parallel batch checks once before each changed path. Cancellation refuses
        // whichever path checks second, regardless of worker order.
        let cancelled = || checks.fetch_add(1, Ordering::SeqCst) >= 1;
        let error = index
            .rebuilt_cancellable(&changes, &cancelled)
            .expect_err("cancelled rebuild must stop between changed paths");
        assert_eq!(error.slug(), errors::index::workspace_cancelled::SLUG);
        assert_eq!(
            checks.load(Ordering::SeqCst),
            2,
            "the second check observes cancellation"
        );
    }

    #[test]
    fn test_workspace_rebuild_stops_when_cancelled_at_each_phase_boundary() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // One changed path is checked before its read and once after the loop.
        // Check the later framework, build-path, semantic admission, documentation,
        // and symbol document boundaries in the order a complete rebuild reaches them.
        // The build-path step looks once at each build manifest; this one names its library,
        // so it asks for no path to look at.
        const CHECKS: usize = 9;
        const MANIFEST: &str =
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\n\n[lib]\npath = \"a.rs\"\n";

        let directory = tempfile::tempdir().expect("workspace");
        fs::write(directory.path().join("Cargo.toml"), MANIFEST).expect("manifest");
        fs::write(directory.path().join("a.rs"), "pub fn first() {}\n").expect("source");
        let index = indexed(directory.path(), &TextFileInclusion::default());
        fs::write(directory.path().join("a.rs"), "pub fn changed_first() {}\n")
            .expect("changed source");
        let changes = resolved(&index, directory.path(), &["a.rs"]);
        assert_eq!(changes.len(), 1, "the named path needs replacement");
        for passed in 2..CHECKS {
            let checks = AtomicUsize::new(0);
            let cancelled = || checks.fetch_add(1, Ordering::SeqCst) >= passed;
            let error = index
                .rebuilt_cancellable(&changes, &cancelled)
                .expect_err("cancelled rebuild must stop at the phase boundary");
            assert_eq!(error.slug(), errors::index::workspace_cancelled::SLUG);
            assert_eq!(
                checks.load(Ordering::SeqCst),
                passed + 1,
                "the boundary after {passed} passed checks observes cancellation"
            );
        }
        let checks = AtomicUsize::new(0);
        let counted = || {
            checks.fetch_add(1, Ordering::SeqCst);
            false
        };
        let rebuilt = index
            .rebuilt_cancellable(&changes, &counted)
            .expect("an uncancelled rebuild completes");
        assert_eq!(rebuilt.file_count(), index.file_count());
        assert_eq!(
            checks.load(Ordering::SeqCst),
            CHECKS,
            "one changed path checks every rebuild boundary"
        );
    }

    /// A tree holding lockfiles under the default exclusion list, beside one source file.
    fn lockfile_workspace() -> tempfile::TempDir {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        fs::create_dir_all(root.join("web")).expect("fixture directory");
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n").expect("source");
        fs::write(root.join("Cargo.lock"), "version = 4\n").expect("lockfile");
        fs::write(root.join("deno.lock"), "{\"version\": \"4\"}\n").expect("lockfile");
        fs::write(root.join("web/package-lock.json"), "{\"name\": \"web\"}\n").expect("lockfile");
        directory
    }

    fn project(path: &str) -> ProjectPath {
        ProjectPath::new(path).expect("fixture path")
    }

    /// A lockfile the default list names is parsed by no provider and holds no text row,
    /// yet its file key stays recorded, so a capture of the tree agrees with the index.
    #[test]
    fn test_lockfiles_leave_search_and_keep_their_file_keys() {
        let directory = lockfile_workspace();
        let root = directory.path();
        let index = indexed(root, &TextFileInclusion::default());
        for path in ["Cargo.lock", "deno.lock", "web/package-lock.json"] {
            let path = project(path);
            assert!(
                index.file(&path).is_none(),
                "{path} is parsed by no provider"
            );
            assert!(index.text_file(&path).is_none(), "{path} holds no text row");
            assert!(index.file_key(&path).is_some(), "{path} keeps its file_key");
        }
        assert_eq!(
            index
                .excluded_lockfiles()
                .map(ProjectPath::as_str)
                .collect::<Vec<_>>(),
            ["Cargo.lock", "deno.lock", "web/package-lock.json"]
        );
        let documents = index.index_documents();
        assert!(
            documents
                .iter()
                .all(|document| document_path(document).as_str() == "lib.rs"),
            "only the source file publishes rows"
        );
        assert!(
            index.warnings().is_empty(),
            "an excluded lockfile warns of nothing"
        );
        let (captured, _) = captured_against(root, &index, &LastCapture::default());
        assert!(captured.is_current(), "{captured:?}");
    }

    /// A lockfile holding a NUL byte is left out as any binary file is, file identity and all, and
    /// the capture of the tree agrees with the index.
    #[test]
    fn test_a_binary_lockfile_is_left_out_with_its_warning() {
        let directory = lockfile_workspace();
        let root = directory.path();
        fs::write(root.join("Cargo.lock"), "version = 4\0\n").expect("binary lockfile");
        let index = indexed(root, &TextFileInclusion::default());
        let path = project("Cargo.lock");
        assert_eq!(
            index.warnings(),
            [WorkspaceIndexWarning::BinarySource(path.clone())]
        );
        assert!(index.file_key(&path).is_none());
        let (captured, _) = captured_against(root, &index, &LastCapture::default());
        assert!(captured.is_current(), "{captured:?}");
    }

    /// Lockfile bytes count against `workspace_bytes_max` as a text file's do, so a
    /// lockfile past the bound refuses the build and the capture alike, naming it.
    #[test]
    fn test_a_lockfile_past_the_workspace_bound_refuses_naming_it() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = fs::canonicalize(directory.path()).expect("canonical root");
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n").expect("source");
        fs::write(root.join("Cargo.lock"), "version = 4\n").expect("lockfile");
        let limits = WorkspaceIndexLimits::new(8, 1_024, 24, 8).expect("bounds");
        let visibility = SourceVisibility::default();
        let text = TextFileInclusion::default();
        let built = WorkspaceIndex::build(&root, limits, &visibility, &text)
            .expect_err("the lockfile passes the workspace bound");
        let languages = LanguageFileSelections::default();
        let last = LastCapture::default();
        let captured =
            captured_files_with_languages(&root, limits, &visibility, &text, &languages, &last)
                .expect_err("the capture counts the lockfile too");
        let lockfile = root.join("Cargo.lock");
        for error in [built, captured] {
            assert_eq!(
                error.slug(),
                errors::index::workspace_workspace_too_large::SLUG
            );
            assert_eq!(error_path(&error), Some(lockfile.clone()));
        }
    }

    /// `paths.force_include` reaches a lockfile the index leaves out, and parses it when a
    /// provider claims its extension.
    #[test]
    fn test_force_include_reaches_a_parsed_lockfile() {
        let directory = lockfile_workspace();
        let index = indexed(directory.path(), &TextFileInclusion::default());
        let forced = index
            .force_include_index(&["web/package-lock.json".to_owned()], 8)
            .expect("the force-included lockfile reads");
        let file = forced
            .file(&project("web/package-lock.json"))
            .expect("the JSON provider parses the lockfile");
        assert!(
            !file.syntax().symbols().is_empty(),
            "its keys are declarations"
        );
    }

    /// An empty exclusion list indexes every lockfile again.
    #[test]
    fn test_an_empty_exclusion_list_indexes_lockfiles() {
        let directory = lockfile_workspace();
        let inclusion = TextFileInclusion::default().excluding_lockfiles(Vec::new());
        let index = indexed(directory.path(), &inclusion);
        assert!(index.text_file(&project("Cargo.lock")).is_some());
        assert!(index.file(&project("web/package-lock.json")).is_some());
        assert_eq!(index.excluded_lockfiles().count(), 0);
    }

    /// An edit to an excluded lockfile moves the workspace: the rebuild over that one path
    /// records its new file identity and still stores no row for it.
    #[test]
    fn test_an_edited_lockfile_moves_the_workspace_and_stays_out_of_search() {
        let directory = lockfile_workspace();
        let root = directory.path();
        let index = indexed(root, &TextFileInclusion::default());
        let before = index.file_key(&project("Cargo.lock"));
        fs::write(root.join("Cargo.lock"), "version = 4\n\n[[package]]\n").expect("edit");
        let (captured, _) = captured_against(root, &index, &LastCapture::default());
        let changes = captured.into_changes();
        assert_eq!(
            changes.paths().map(ProjectPath::as_str).collect::<Vec<_>>(),
            ["Cargo.lock"]
        );
        let rebuilt = index
            .rebuilt(&changes)
            .expect("the rebuild reads the lockfile");
        assert_ne!(rebuilt.file_key(&project("Cargo.lock")), before);
        assert!(rebuilt.text_file(&project("Cargo.lock")).is_none());
        assert!(
            captured_against(root, &rebuilt, &LastCapture::default())
                .0
                .is_current()
        );
        assert!(rebuilt.index_documents_for(changes.paths()).is_empty());
    }

    /// A text file past the chunk bound publishes each chunk at its start in the file, and a
    /// file within the bound publishes itself at offset zero.
    #[test]
    fn test_text_rows_record_where_their_text_starts_in_the_file() {
        let directory = tempfile::tempdir().expect("workspace");
        let text = "one line of chunked text\n".repeat(120);
        fs::write(directory.path().join("big.txt"), &text).expect("big text");
        fs::write(directory.path().join("small.txt"), "small\n").expect("small text");
        let index = indexed(
            directory.path(),
            &TextFileInclusion::new(vec!["**".to_owned()], 1_024),
        );
        let documents = index.index_documents();
        let small = documents
            .iter()
            .find(|document| document.identity().as_str() == "small.txt")
            .expect("the small file publishes one row");
        assert_eq!(small.byte_offset(), Some(0));
        let chunks: Vec<&IndexDocument> = documents
            .iter()
            .filter(|document| document.identity().as_file_part() == Some("big.txt"))
            .collect();
        assert!(chunks.len() > 2, "the big file splits: {}", chunks.len());
        for chunk in chunks {
            let start = usize::try_from(chunk.byte_offset().expect("a chunk records its start"))
                .expect("offset fits");
            assert_eq!(&text[start..start + chunk.content().len()], chunk.content());
        }
    }

    /// One contribution as a test compares it: its file, name, and byte range.
    type ComparedContribution = (ProjectPath, String, u64, u64);

    /// The contributions of every identity `index` samples.
    fn sampled_contributions(
        index: &WorkspaceIndex,
    ) -> Vec<(SymbolAddress, Vec<ComparedContribution>)> {
        index
            .canonical_examples
            .iter()
            .map(|identity| {
                let (contributions, _) = index
                    .symbols_by_identity_page(identity, 0, 16)
                    .expect("contributions of a sampled identity");
                let contributions = contributions
                    .iter()
                    .map(|contribution| {
                        (
                            contribution.file.path().clone(),
                            contribution.symbol.name.clone(),
                            contribution.symbol.range.start,
                            contribution.symbol.range.end,
                        )
                    })
                    .collect();
                (identity.clone(), contributions)
            })
            .collect()
    }

    /// What one publication answers with, revisions excluded: held
    /// bytes, declarations, edges, lexical rows, warnings, the published documentation
    /// with the blocks declarations attach and their references, sampled identities with
    /// their contributions, and the files left out.
    fn assert_publishes_as_cold(published: &WorkspaceIndex, root: &Path, case: &str) {
        let cold = indexed(root, &TextFileInclusion::default());
        assert_eq!(
            published.documentation().index(),
            cold.documentation().index(),
            "documentation: {case}"
        );
        assert_eq!(
            published.canonical_examples, cold.canonical_examples,
            "sampled identities: {case}"
        );
        assert_eq!(
            sampled_contributions(published),
            sampled_contributions(&cold),
            "contributions: {case}"
        );
        assert_facts_as_cold(published, root, case);
    }

    /// What [`assert_publishes_as_cold`] asserts but the pages: an overlay holds the pages
    /// of its own files alone until the documentation reads through the base.
    fn assert_facts_as_cold(published: &WorkspaceIndex, root: &Path, case: &str) {
        let cold = indexed(root, &TextFileInclusion::default());
        assert_eq!(
            published.left_out.keys().collect::<Vec<_>>(),
            cold.left_out.keys().collect::<Vec<_>>(),
            "left out: {case}"
        );
        let declarations = |index: &WorkspaceIndex| {
            index
                .files()
                .flat_map(|file| {
                    file.syntax().symbols().iter().map(|symbol| {
                        (
                            file.path().clone(),
                            symbol.name.clone(),
                            symbol.range.start,
                            symbol.range.end,
                        )
                    })
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(published.held_bytes(), cold.held_bytes(), "bytes: {case}");
        assert_eq!(
            declarations(published),
            declarations(&cold),
            "declarations: {case}"
        );
        let uses = |index: &WorkspaceIndex| {
            let mut rows = index
                .static_uses()
                .map(|row| format!("{row:?}"))
                .collect::<Vec<_>>();
            rows.sort();
            rows
        };
        assert_eq!(uses(published), uses(&cold), "static uses: {case}");
        assert_eq!(
            published.index_documents(),
            cold.index_documents(),
            "lexical rows: {case}"
        );
        assert_eq!(published.warnings(), cold.warnings(), "warnings: {case}");
        let (captured, _) = captured_against(root, published, &LastCapture::default());
        assert!(
            captured.is_current()
                || captured.changes().indexed().all(|path| {
                    published
                        .held_record(path)
                        .is_some_and(|held| held.read.is_some_and(|read| !read.proven))
                }),
            "a proven publication answers for the tree; an unproven one requires a fresh read: {case}"
        );
    }

    /// A main checkout and a linked worktree of it, each clean file proven by its Git
    /// index entry. The linked worktree then edits a module, the library root, and a page,
    /// adds a module, and removes one.
    fn edited_linked_checkout() -> (tempfile::TempDir, tempfile::TempDir, PathBuf) {
        use rift_history::fixture::git;

        let first = tempfile::tempdir().expect("main checkout");
        let parent = tempfile::tempdir().expect("linked checkout parent");
        let second = parent.path().join("linked");
        fs::create_dir(first.path().join("src")).expect("source directory");
        let files = [
            (
                "Cargo.toml",
                "[package]\nname = \"seeded\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "src/lib.rs",
                "pub mod a;\npub mod b;\npub mod gone;\npub mod mode;\npub mod user;\n\npub fn entry() {\n    a::first();\n    b::second();\n}\n",
            ),
            ("src/a.rs", "/// The first.\npub fn first() {}\n"),
            (
                "src/b.rs",
                "/// The second.\npub fn second() {\n    crate::a::first();\n}\n",
            ),
            // Unchanged in the linked worktree, while both declarations it calls change.
            (
                "src/user.rs",
                "pub fn user() {\n    crate::gone::gone();\n    crate::b::second();\n}\n",
            ),
            // Unchanged in the linked worktree but for its executable bit.
            ("src/mode.rs", "/// The mode.\npub fn mode() {}\n"),
            ("src/gone.rs", "pub fn gone() {}\n"),
            ("README.md", "# Seeded\n\nText.\n"),
            ("notes.txt", "Notes.\n"),
        ];
        for (path, text) in files {
            fs::write(first.path().join(path), text).expect("fixture file");
        }
        commit_settled(
            first.path(),
            &files.map(|(path, _)| first.path().join(path)),
        );
        git(
            first.path(),
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "linked",
                second.to_str().expect("UTF-8 path"),
            ],
        );
        // The checkout wrote the files and the index in one moment; settled, each clean
        // file names its blob in the linked worktree as it does in the main one.
        for (path, _) in files {
            fs::File::options()
                .write(true)
                .open(second.join(path))
                .expect("settled file")
                .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(60))
                .expect("settle the modification time");
        }
        git(&second, &["update-index", "--refresh"]);
        fs::write(
            second.join("src/b.rs"),
            "/// The second, by way of the third.\npub fn second() {\n    crate::c::third();\n}\n",
        )
        .expect("edited module");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(
                second.join("src/mode.rs"),
                fs::Permissions::from_mode(0o755),
            )
            .expect("executable bit");
        }
        fs::write(
            second.join("src/c.rs"),
            "pub fn third() {\n    crate::a::first();\n}\n",
        )
        .expect("added module");
        fs::write(
            second.join("src/lib.rs"),
            "pub mod a;\npub mod b;\npub mod c;\npub mod mode;\npub mod user;\n\npub fn entry() {\n    a::first();\n    b::second();\n}\n",
        )
        .expect("edited library root");
        fs::remove_file(second.join("src/gone.rs")).expect("removed module");
        fs::write(second.join("README.md"), "# Seeded\n\nOther text.\n").expect("edited page");

        (first, parent, second)
    }

    /// The sources of `seeded` that are not the files `peer` parsed.
    fn parsed_apart_from<'index>(
        seeded: &'index WorkspaceIndex,
        peer: &WorkspaceIndex,
    ) -> Vec<&'index str> {
        seeded
            .files
            .iter()
            .filter(|(path, file)| {
                !peer
                    .files
                    .get(*path)
                    .is_some_and(|held| Arc::ptr_eq(held.syntax_facts(), file.syntax_facts()))
            })
            .map(|(path, _)| path.as_str())
            .collect()
    }

    /// A linked worktree laid over the main checkout's index publishes what a cold build
    /// of its own tree publishes, reads only the files that differ from the main checkout,
    /// and parses only the sources among them.
    #[cfg(unix)]
    #[test]
    fn test_an_overlay_preparation_reads_only_the_files_that_differ_from_its_base() {
        let (first, _parent, second) = edited_linked_checkout();
        let peer = Arc::new(indexed(first.path(), &TextFileInclusion::default()));
        let mut preparation = WorkspaceIndexPreparation::new(
            &second,
            WorkspaceIndexLimits::default(),
            &TextFileInclusion::default(),
            &LanguageFileSelections::default(),
        )
        .expect("preparation configuration");
        assert!(
            preparation.overlay_on(WorkspaceBase::new(None, Arc::clone(&peer))),
            "the same accepted inputs permit a base of another root"
        );
        let total = preparation
            .discover(&SourceVisibility::default(), &|| false)
            .expect("selected paths");
        assert_eq!(total, 9);
        let seeded = preparation
            .advance_to(total, &|| false)
            .expect("seeded publication");

        assert_publishes_as_cold(&seeded, &second, "laid over a base");
        assert!(
            seeded.lexical_projection_changes().is_empty(),
            "a first publication names no projection change, beside a peer or not"
        );
        assert_eq!(
            preparation.files_taken_from_base(),
            4,
            "the manifest, the first module, the calling module, and the notes hold the \
             blobs the peer holds"
        );
        let parsed = parsed_apart_from(&seeded, &peer);
        assert_eq!(
            parsed,
            [
                "README.md",
                "src/b.rs",
                "src/c.rs",
                "src/lib.rs",
                "src/mode.rs"
            ],
            "the file whose executable bit alone moved is read and parsed again"
        );
        assert_eq!(seeded.sources_shared_with(&peer), 3);
        let notes = project("notes.txt");
        assert!(
            Arc::ptr_eq(
                &seeded.text_file(&notes).expect("seeded notes").content,
                &peer.text_file(&notes).expect("peer notes").content
            ),
            "a text file taken from the peer shares its content"
        );
        assert_eq!(
            peer.file_count(),
            8,
            "the peer keeps the file the linked worktree removed"
        );
    }

    /// A rebuild of a linked worktree's overlay finds the tree it published and prepares
    /// the Rust modules of that tree once: it takes them from the build before it, which
    /// the base's preparation cannot answer for, and states the uses a cold build states.
    #[cfg(unix)]
    #[test]
    fn test_a_rebuild_of_an_overlay_takes_the_prepared_rust_modules_of_the_build_before_it() {
        let (first, _parent, second) = main_and_linked_checkouts();
        let peer = Arc::new(indexed(first.path(), &TextFileInclusion::default()));
        let seeded = seeded_publication(&second, &peer);
        let held = seeded
            .resolved_edges()
            .expect("the overlay resolves its edges beside its base");
        assert!(
            !peer.semantics.shares_rust_modules_with(held),
            "the edited tree is not the base's"
        );
        // The worktree writes a changed file again under the bytes it holds.
        let text = fs::read_to_string(second.join("b.rs")).expect("changed file");
        fs::write(second.join("b.rs"), text).expect("rewritten file");
        let changes = resolved(&seeded, &second, &["b.rs"]);
        assert!(!changes.is_empty(), "the rewrite is observed");
        let next = seeded.rebuilt(&changes).expect("the rebuild must land");
        assert!(
            held.shares_rust_modules_with(
                next.resolved_edges().expect("the rebuild stays an overlay")
            ),
            "the rebuild prepares no Rust module again"
        );
        let rows = |index: &WorkspaceIndex| {
            let mut rows = index
                .static_uses()
                .map(|used| format!("{used:?}"))
                .collect::<Vec<_>>();
            rows.sort();
            rows
        };
        let cold = indexed(&second, &TextFileInclusion::default());
        assert_eq!(rows(&next), rows(&cold));
    }

    /// An edit of a linked worktree's overlay takes over the recorded passes of the build
    /// before it for the other files the overlay holds, and states the uses a cold build
    /// states. Over another base it resolves them once more.
    #[cfg(unix)]
    #[test]
    fn test_an_edit_of_an_overlay_keeps_the_resolved_files_of_the_build_before_it() {
        let (main, _parent, linked) = main_and_linked_checkouts();
        let base = Arc::new(indexed(main.path(), &TextFileInclusion::default()));
        // One more file differs. With a third one the tree would be built whole.
        fs::write(linked.join("c.rs"), "pub fn c() {\n    crate::a::a();\n}\n")
            .expect("changed source");
        let first = seeded_publication(&linked, &base);
        fs::write(
            linked.join("b.rs"),
            "pub fn b() {\n    crate::a::a();\n}\npub fn added() {}\n",
        )
        .expect("edited source");
        let changes = resolved(&first, &linked, &["b.rs"]);
        let next = first.rebuilt(&changes).expect("the rebuild must land");
        let rows = |index: &WorkspaceIndex| {
            let mut rows = index
                .static_uses()
                .map(|used| format!("{used:?}"))
                .collect::<Vec<_>>();
            rows.sort();
            rows
        };
        let edges = |index: &WorkspaceIndex| {
            Arc::clone(
                index
                    .resolved_edges()
                    .expect("an overlay resolves its edges"),
            )
        };
        let shares = |next: &WorkspaceIndex, first: &WorkspaceIndex, name: &str| {
            let path = ProjectPath::new(name).expect("source path");
            edges(next).shares_static_pass_with(&edges(first), &path)
        };
        assert!(
            shares(&next, &first, "c.rs"),
            "a file the edit does not concern is not resolved again"
        );
        assert!(!shares(&next, &first, "b.rs"), "the edited file is");
        let cold = indexed(&linked, &TextFileInclusion::default());
        assert_eq!(rows(&next), rows(&cold));

        let other_base = Arc::new(indexed(main.path(), &TextFileInclusion::default()));
        let beside = seeded_publication(&linked, &other_base);
        assert!(
            !shares(&beside, &next, "c.rs"),
            "another base proves nothing"
        );
        assert_eq!(rows(&beside), rows(&cold));
    }

    /// The complete preparation of a linked worktree's overlay still owns the selection it
    /// captured: the check after the build answers that nothing moved.
    #[cfg(unix)]
    #[test]
    fn test_a_prepared_overlay_keeps_its_complete_capture_selection() {
        let (first, _parent, second) = main_and_linked_checkouts();
        // A server creates its state directory before the first capture.
        fs::create_dir_all(second.join(rift_core::constants::RIFT_STATE_DIRECTORY))
            .expect("server state directory");
        let peer = Arc::new(indexed(first.path(), &TextFileInclusion::default()));
        // A page that sorts after the sources moves ahead of them when pages are read first.
        fs::write(second.join("z.md"), "# Guide\n").expect("page");
        fs::write(second.join("zz.rst"), "Guide notes.\n").expect("text page");
        let limits = WorkspaceIndexLimits::default();
        let visibility = SourceVisibility::default();
        let cancelled = || false;
        let mut preparation = WorkspaceIndexPreparation::new(
            &second,
            limits,
            &TextFileInclusion::default(),
            &LanguageFileSelections::default(),
        )
        .expect("preparation");
        assert!(preparation.overlay_on(WorkspaceBase::new(None, Arc::clone(&peer))));
        let total = preparation
            .discover(&visibility, &cancelled)
            .expect("discovery");
        // The pages are read ahead of the sources, as the server's initial build does.
        preparation.read_pages(&cancelled).expect("pages");
        let index = preparation.advance_to(total, &cancelled).expect("index");
        let (verified, mut last) = preparation
            .capture_prepared_paths(&index, &LastCapture::default(), &cancelled)
            .expect("capture");
        assert!(verified.is_current(), "{verified:?}");
        assert!(
            preparation
                .retain_complete_capture_selection(&visibility, &mut last, &cancelled)
                .expect("the selection check"),
            "the batch just prepared still owns its selection"
        );
        let retained = last
            .selection_for(limits)
            .expect("the capture records its selection");
        assert!(
            retained.inputs.is_some(),
            "the selection keeps the inputs its discovery read"
        );
    }

    /// A rescan of a linked worktree's overlay that reads the bytes the overlay held finds
    /// the tree it resolved and takes its edges; a rescan that reads other bytes resolves
    /// the tree again and states the uses a cold build states.
    #[cfg(unix)]
    #[test]
    fn test_a_rescan_of_an_overlay_over_the_bytes_it_held_takes_the_edges_of_the_build_before_it() {
        let (first, _parent, second) = main_and_linked_checkouts();
        let peer = Arc::new(indexed(first.path(), &TextFileInclusion::default()));
        let seeded = seeded_publication(&second, &peer);
        let held = Arc::clone(
            seeded
                .resolved_edges()
                .expect("the overlay resolves its edges beside its base"),
        );
        let visibility = SourceVisibility::default();
        let same = seeded
            .rescanned(&visibility)
            .expect("rescan of the same tree");
        assert!(
            Arc::ptr_eq(
                &held,
                same.resolved_edges().expect("the rescan stays an overlay")
            ),
            "the rescan resolves nothing again"
        );
        let rows = |index: &WorkspaceIndex| {
            let mut rows = index
                .static_uses()
                .map(|used| format!("{used:?}"))
                .collect::<Vec<_>>();
            rows.sort();
            rows
        };
        assert_eq!(
            rows(&same),
            rows(&indexed(&second, &TextFileInclusion::default()))
        );

        let text = fs::read_to_string(second.join("b.rs")).expect("changed file");
        fs::write(
            second.join("b.rs"),
            format!("{text}pub fn added() {{ b(); }}\n"),
        )
        .expect("rewritten file");
        let moved = same
            .rescanned(&visibility)
            .expect("rescan of the edited tree");
        assert!(
            !Arc::ptr_eq(
                &held,
                moved.resolved_edges().expect("the rescan stays an overlay")
            ),
            "other bytes resolve again"
        );
        assert_eq!(
            rows(&moved),
            rows(&indexed(&second, &TextFileInclusion::default()))
        );
    }

    /// A main checkout of a committed Rust crate of seven modules, and a linked worktree of it.
    #[cfg(unix)]
    fn crate_and_linked_checkouts() -> (tempfile::TempDir, tempfile::TempDir, PathBuf) {
        use rift_history::fixture::{commit_settled, git, init, settle_worktree};

        let first = tempfile::tempdir().expect("main checkout");
        let parent = tempfile::tempdir().expect("linked checkout parent");
        let second = parent.path().join("linked");
        init(first.path());
        fs::create_dir(first.path().join("src")).expect("source folder");
        fs::write(
            first.path().join("Cargo.toml"),
            "[package]\nname = \"sample\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .expect("manifest");
        let modules = ["a", "b", "c", "d", "e", "f", "g"];
        let library = modules
            .map(|module| format!("pub mod {module};\n"))
            .concat();
        fs::write(first.path().join("src/lib.rs"), library).expect("source");
        for module in modules {
            fs::write(
                first.path().join(format!("src/{module}.rs")),
                format!("pub fn {module}() {{}}\n"),
            )
            .expect("source");
        }
        let files = ["Cargo.toml".to_owned(), "src/lib.rs".to_owned()]
            .into_iter()
            .chain(modules.map(|module| format!("src/{module}.rs")))
            .collect::<Vec<_>>();
        commit_settled(first.path(), "add sources", &files);
        git(
            first.path(),
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                second.to_str().expect("temporary path is UTF-8"),
                "HEAD",
            ],
        );
        settle_worktree(&second, &files);
        (first, parent, second)
    }

    /// A rescan that reads the same bytes of a touched file finds a new file key, so it
    /// resolves the tree again: the uses state the key of the file now on disk, as a cold
    /// build states it.
    #[cfg(unix)]
    #[test]
    fn test_a_rescan_of_the_same_bytes_under_a_new_file_key_states_the_current_key_in_its_uses() {
        let (first, _parent, second) = crate_and_linked_checkouts();
        let peer = Arc::new(indexed(first.path(), &TextFileInclusion::default()));
        let edited = second.join("src/b.rs");
        fs::write(
            &edited,
            "pub fn b() {}\npub fn added() {\n    crate::a::a();\n}\n",
        )
        .expect("edited source");
        let seeded = seeded_publication(&second, &peer);
        let held = Arc::clone(
            seeded
                .resolved_edges()
                .expect("the overlay resolves its edges beside its base"),
        );
        let name = ProjectPath::new("src/b.rs").expect("project path");
        let key_before = seeded.file_key(&name).expect("held file").clone();

        let modified = fs::metadata(&edited)
            .expect("stat")
            .modified()
            .expect("mtime");
        fs::File::options()
            .write(true)
            .open(&edited)
            .expect("source handle")
            .set_modified(modified - std::time::Duration::from_secs(60))
            .expect("touch");
        let touched = seeded
            .rescanned(&SourceVisibility::default())
            .expect("rescan of the touched tree");
        let key_after = touched.file_key(&name).expect("held file").clone();
        assert_ne!(key_before, key_after, "the touch changed the file's key");
        assert!(
            !Arc::ptr_eq(
                &held,
                touched
                    .resolved_edges()
                    .expect("the rescan stays an overlay")
            ),
            "a new key resolves again"
        );

        let cold = indexed(&second, &TextFileInclusion::default());
        let evidence = |index: &WorkspaceIndex| {
            let edges = index.resolved_edges().unwrap_or(&index.semantics);
            let mut keys = index
                .static_uses()
                .filter(|used| used.source.unit().key().as_str() == "src/b.rs")
                .filter_map(|used| match used.target {
                    rift_provider::NormalizedTarget::Symbol(target) => Some(target),
                    rift_provider::NormalizedTarget::Contribution(_) => None,
                })
                .flat_map(|target| {
                    edges
                        .static_usage_evidence(&target)
                        .map(|usage| (usage.binding.unit().key().to_string(), usage.file_key))
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>();
            keys.sort();
            keys.dedup();
            keys
        };
        let touched_keys = evidence(&touched);
        assert!(
            touched_keys.iter().any(|(unit, _)| unit == "src/b.rs"),
            "the fixture states a use in the touched file"
        );
        for (unit, key) in &touched_keys {
            if unit == "src/b.rs" {
                assert_eq!(key, &key_after, "a use states the key of the file on disk");
            }
        }
        assert_eq!(
            touched_keys
                .iter()
                .filter(|(unit, _)| unit == "src/b.rs")
                .map(|(_, key)| key)
                .collect::<BTreeSet<_>>(),
            evidence(&cold)
                .iter()
                .filter(|(unit, _)| unit == "src/b.rs")
                .map(|(_, key)| key)
                .collect::<BTreeSet<_>>(),
            "the keys equal a cold build's"
        );
    }

    const SEED_SHARED: &str = "/// The first.\npub fn first() {}\n";
    const SEED_CHANGED: &str = "/// The second.\npub fn second() {}\n";

    /// A main checkout of two modules and a linked worktree that edits the second alone,
    /// both settled so each clean file names its blob, after `earlier` versions of the
    /// first module were committed one by one before the settled one: the history the seed
    /// window walks.
    #[cfg(unix)]
    fn linked_checkout_after_history(
        earlier: &[&str],
    ) -> (tempfile::TempDir, tempfile::TempDir, PathBuf) {
        use rift_history::fixture::git;

        let first = tempfile::tempdir().expect("main checkout");
        let parent = tempfile::tempdir().expect("linked checkout parent");
        let second = parent.path().join("linked");
        fs::create_dir(first.path().join("src")).expect("source directory");
        let files = [
            (
                "Cargo.toml",
                "[package]\nname = \"seeded\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            ("src/lib.rs", "pub mod a;\npub mod b;\n"),
            ("src/a.rs", SEED_SHARED),
            ("src/b.rs", SEED_CHANGED),
        ];
        for (path, text) in files {
            fs::write(first.path().join(path), text).expect("fixture file");
        }
        let all = files.map(|(path, _)| first.path().join(path));
        let versions = earlier.iter().copied().chain([SEED_SHARED]);
        let mut written: &[PathBuf] = &all;
        for version in versions {
            fs::write(first.path().join("src/a.rs"), version).expect("fixture file");
            commit_settled(first.path(), written);
            written = &all[2..3];
        }
        git(
            first.path(),
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "linked",
                second.to_str().expect("UTF-8 path"),
            ],
        );
        for (path, _) in files {
            fs::File::options()
                .write(true)
                .open(second.join(path))
                .expect("settled file")
                .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(60))
                .expect("settle the modification time");
        }
        git(&second, &["update-index", "--refresh"]);
        fs::write(
            second.join("src/b.rs"),
            "/// The second, edited.\npub fn second() {}\n",
        )
        .expect("edited module");
        (first, parent, second)
    }

    /// Seeds the repository syntax over the linked checkout of `earlier` versions of the
    /// first module and the settled one, through a window of `commits_max` commits, and
    /// answers whether the content table then holds the syntax facts of a source text
    /// as a committed blob.
    #[cfg(unix)]
    fn seeded_over_overlay(earlier: &[&str], commits_max: usize) -> impl Fn(&str) -> bool {
        let (first, parent, second) = linked_checkout_after_history(earlier);
        let peer = Arc::new(indexed(first.path(), &TextFileInclusion::default()));
        let mut preparation = WorkspaceIndexPreparation::new(
            &second,
            WorkspaceIndexLimits::default(),
            &TextFileInclusion::default(),
            &LanguageFileSelections::default(),
        )
        .expect("preparation configuration");
        assert!(preparation.overlay_on(WorkspaceBase::new(None, Arc::clone(&peer))));
        let total = preparation
            .discover(&SourceVisibility::default(), &|| false)
            .expect("selected paths");
        let overlay = preparation
            .advance_to(total, &|| false)
            .expect("overlay publication");
        assert!(
            overlay.takes_from_base(&project("src/a.rs")),
            "the delta is the edited module alone"
        );
        let visibility = SourceVisibility::default();
        let limits = WorkspaceIndexLimits::default();
        let provider = rift_syntax::registry::provider_for_extension("rs").expect("Rust provider");
        let cache = WorkspaceContentCache::default()
            .for_workspace(overlay.root())
            .expect("repository content table");
        let files = crate::FileProgress::over(4);
        overlay
            .seed_repository_syntax(
                &visibility,
                (commits_max, "policy"),
                &cache,
                (&files, &|| false),
            )
            .expect("repository seed");
        move |text: &str| {
            let _checkouts = (&first, &parent, &peer, &overlay);
            let probe = tempfile::tempdir().expect("probe directory");
            fs::write(probe.path().join("probe"), text).expect("probe file");
            let hex = rift_history::fixture::hash_object(probe.path(), "probe");
            let mut bytes = [0_u8; 20];
            for (position, byte) in bytes.iter_mut().enumerate() {
                *byte = u8::from_str_radix(&hex[position * 2..position * 2 + 2], 16)
                    .expect("hex object id");
            }
            let key = FileKey::captured(
                Path::new("probe"),
                FileIdentity::Blob {
                    id: rift_core::GitBlobId::from_bytes(bytes),
                    length: text.len() as u64,
                },
            );
            cache.holds_syntax(&key, (limits.syntax(), 0), provider)
        }
    }

    /// A repository seed over an overlay writes the syntax facts of the files that differ
    /// from the base alone: a file the overlay takes from the base as the committed blob
    /// is left to the base's own build, and a file a whole index would seed is seeded.
    #[cfg(unix)]
    #[test]
    fn test_a_repository_seed_over_an_overlay_covers_only_the_delta() {
        let seeded = seeded_over_overlay(&[], 1);
        assert!(
            !seeded(SEED_SHARED),
            "a file taken from the base as its committed blob is not seeded"
        );
        assert!(
            seeded(SEED_CHANGED),
            "a file the worktree changed is seeded at its committed blob"
        );
    }

    /// A module changed in history and then reverted to the blob the base holds leaves
    /// that blob out of the seed in every commit of the window, while the blob it held in
    /// between is seeded: the window's old blobs keep the delta-only boundary of the tip.
    #[cfg(unix)]
    #[test]
    fn test_a_repository_seed_window_leaves_a_reverted_shared_blob_to_the_base() {
        const BETWEEN: &str = "/// Held for a while in between.\npub fn between() {}\n";
        let seeded = seeded_over_overlay(&[SEED_SHARED, BETWEEN], 3);
        assert!(
            !seeded(SEED_SHARED),
            "a blob the base holds is not read again from an older commit"
        );
        assert!(
            seeded(BETWEEN),
            "a blob only an older commit held is seeded"
        );
    }

    /// The files [`main_and_linked_checkouts`] commits and its worktree leaves as they were.
    const EQUAL_FILES: [&str; 8] = [
        "Cargo.lock",
        "README.md",
        "a.rs",
        "c.rs",
        "d.rs",
        "e.rs",
        "lib.rs",
        "notes.rst",
    ];

    /// Moves the modification time of the file at `path` to `time`.
    fn set_modified(path: &Path, time: std::time::SystemTime) {
        fs::File::options()
            .write(true)
            .open(path)
            .expect("fixture handle")
            .set_modified(time)
            .expect("modification time");
    }

    /// Moves the modification time of the file at `path` an hour back, to another second than
    /// the one [`main_and_linked_checkouts`] settled it at a minute back. Git on Windows
    /// compares whole seconds and the creation time, so in the same second the file written
    /// again would still prove its blob.
    fn set_written_again(path: &Path) {
        let earlier = std::time::SystemTime::now() - std::time::Duration::from_secs(3_600);
        set_modified(path, earlier);
    }

    /// `overlay`, of the worktree at `linked`, lies over `base` and holds `b.rs` alone. It
    /// shares every other file by its text, under a read that Git proves no blob for. The
    /// lockfile keeps the key of this checkout's own read.
    fn assert_shares_equal_texts(
        overlay: &WorkspaceIndex,
        base: &WorkspaceIndex,
        linked: &Path,
        case: &str,
    ) {
        assert_facts_as_cold(overlay, linked, case);
        assert!(overlay.base().is_some(), "{case}");
        let own = overlay.files.own().keys().map(ProjectPath::as_str);
        assert_eq!(own.collect::<Vec<_>>(), ["b.rs"], "{case}");
        assert_eq!(parsed_apart_from(overlay, base), ["b.rs"], "{case}");
        for name in EQUAL_FILES {
            let path = ProjectPath::new(name).expect("fixture path");
            let read = overlay
                .held_record(&path)
                .and_then(|record| record.read.copied())
                .expect("the read of this checkout");
            let metadata = fs::metadata(linked.join(name)).expect("metadata");
            assert_eq!(
                read.identity,
                FileIdentity::Stat(FileStat::of(&metadata)),
                "Git proves no blob for {name}: {case}"
            );
            assert_eq!(
                overlay.file_key(&path) == base.file_key(&path),
                name != "Cargo.lock",
                "{name}: {case}"
            );
        }
    }

    /// A file newer than the index Git wrote has no stat that proves its blob.
    #[test]
    fn test_an_overlay_preparation_shares_equal_texts_without_a_proven_blob_identity() {
        let (main, _parent, linked) = main_and_linked_checkouts();
        for name in EQUAL_FILES {
            let later = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
            set_modified(&linked.join(name), later);
        }
        let peer = Arc::new(indexed(main.path(), &TextFileInclusion::default()));
        let seeded = seeded_publication(&linked, &peer);

        assert_shares_equal_texts(&seeded, &peer, &linked, "files newer than the index");
    }

    /// Git writes the files and the index of a new worktree within a second. Where only
    /// whole seconds count, as on Windows or for a worktree on another device than the
    /// repository, no stat then proves a blob.
    #[test]
    fn test_an_overlay_preparation_of_a_new_worktree_shares_its_files_in_whole_seconds() {
        use rift_history::fixture::git;

        let (main, _parent, linked) = main_and_linked_checkouts();
        git(main.path(), &["config", "core.checkStat", "minimal"]);
        let second = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        for name in EQUAL_FILES {
            set_modified(&linked.join(name), second);
            git(&linked, &["add", name]);
        }
        let index = main.path().join(".git/worktrees/linked/index");
        set_modified(&index, second + std::time::Duration::from_millis(400));
        let peer = Arc::new(indexed(main.path(), &TextFileInclusion::default()));
        let seeded = seeded_publication(&linked, &peer);

        assert_shares_equal_texts(&seeded, &peer, &linked, "a new worktree in whole seconds");
    }

    /// A copy, as `cp -R` makes one, has another stat than the file Git wrote.
    #[test]
    fn test_an_overlay_preparation_shares_copied_files() {
        let (main, parent, linked) = main_and_linked_checkouts();
        for name in EQUAL_FILES {
            let copy = parent.path().join("copy");
            fs::copy(linked.join(name), &copy).expect("copied file");
            fs::rename(&copy, linked.join(name)).expect("copy in place of the file");
            set_written_again(&linked.join(name));
        }
        let peer = Arc::new(indexed(main.path(), &TextFileInclusion::default()));
        let seeded = seeded_publication(&linked, &peer);

        assert_shares_equal_texts(&seeded, &peer, &linked, "copied files");
    }

    /// A whole index of the worktree shares the same files once it is laid over the base.
    #[test]
    fn test_a_whole_index_rebased_onto_the_main_checkout_shares_files_written_again() {
        let (main, _parent, linked) = main_and_linked_checkouts();
        for name in EQUAL_FILES {
            let text = fs::read(linked.join(name)).expect("text");
            fs::write(linked.join(name), text).expect("the same text");
            set_written_again(&linked.join(name));
        }
        let whole = indexed(&linked, &TextFileInclusion::default());
        let peer = Arc::new(indexed(main.path(), &TextFileInclusion::default()));

        let rebased = whole
            .rebased_cancellable(
                &WorkspaceBase::new(None, Arc::clone(&peer)),
                &SourceVisibility::default(),
                &|| false,
            )
            .expect("the rebase must land")
            .expect("the base was derived under the same inputs");

        assert_shares_equal_texts(&rebased, &peer, &linked, "files written again");
    }

    /// A main checkout of six committed Rust sources, a page, a text file no provider
    /// parses, and a lockfile, and a linked worktree of it whose `b.rs` holds one more
    /// declaration.
    fn main_and_linked_checkouts() -> (tempfile::TempDir, tempfile::TempDir, PathBuf) {
        use rift_history::fixture::{commit_settled, git, init, settle_worktree};

        let main = tempfile::tempdir().expect("main checkout");
        let parent = tempfile::tempdir().expect("linked checkout parent");
        let linked = parent.path().join("linked");
        let modules = ["a", "b", "c", "d", "e"];
        init(main.path());
        let library = modules
            .map(|module| format!("pub mod {module};\n"))
            .concat();
        fs::write(main.path().join("lib.rs"), library).expect("source");
        for module in modules {
            fs::write(
                main.path().join(format!("{module}.rs")),
                format!("pub fn {module}() {{}}\n"),
            )
            .expect("source");
        }
        fs::write(main.path().join("README.md"), "# Kept\n").expect("page");
        fs::write(main.path().join("notes.rst"), "Kept notes.\n").expect("text file");
        fs::write(main.path().join("Cargo.lock"), "version = 4\n").expect("lockfile");
        let files = ["lib.rs", "README.md", "notes.rst", "Cargo.lock"]
            .map(str::to_owned)
            .into_iter()
            .chain(modules.map(|module| format!("{module}.rs")))
            .collect::<Vec<_>>();
        commit_settled(main.path(), "add sources", &files);
        git(
            main.path(),
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                linked.to_str().expect("temporary path is UTF-8"),
                "HEAD",
            ],
        );
        settle_worktree(&linked, &files);
        fs::write(linked.join("b.rs"), "pub fn b() {}\npub fn added() {}\n")
            .expect("edited source");
        (main, parent, linked)
    }

    /// The complete publication of the checkout at `root`, seeded from `peer`.
    fn seeded_publication(root: &Path, peer: &Arc<WorkspaceIndex>) -> WorkspaceIndex {
        let mut preparation = WorkspaceIndexPreparation::new(
            root,
            WorkspaceIndexLimits::default(),
            &TextFileInclusion::default(),
            &LanguageFileSelections::default(),
        )
        .expect("preparation configuration");
        assert!(preparation.overlay_on(WorkspaceBase::new(None, Arc::clone(peer))));
        let total = preparation
            .discover(&SourceVisibility::default(), &|| false)
            .expect("selected paths");
        preparation
            .advance_to(total, &|| false)
            .expect("seeded publication")
    }

    /// A linked worktree that changed one source publishes an overlay: it holds that file
    /// alone, shadows it, resolves its edges, and reads every other file from the main
    /// checkout's index.
    #[test]
    fn test_an_overlay_publication_holds_the_files_that_differ_and_reads_the_rest_from_its_base() {
        let (main, _parent, linked) = main_and_linked_checkouts();
        let base = Arc::new(indexed(main.path(), &TextFileInclusion::default()));
        let overlay = seeded_publication(&linked, &base);

        let held = overlay.base().expect("the publication is an overlay");
        assert!(Arc::ptr_eq(held.index(), &base));
        assert_eq!(
            overlay
                .files
                .own()
                .keys()
                .map(ProjectPath::as_str)
                .collect::<Vec<_>>(),
            ["b.rs"],
            "the overlay holds the file that differs from its base and none it shares"
        );
        assert!(overlay.shadows(&project("b.rs")));
        assert!(!overlay.shadows(&project("a.rs")));
        assert!(overlay.resolved_edges().is_some(), "its edges are resolved");
        assert_eq!(overlay.file_count(), base.file_count());
        assert!(overlay.owned_bytes() < base.owned_bytes());
        let cold = indexed(&linked, &TextFileInclusion::default());
        let uses = |index: &WorkspaceIndex| {
            let mut rows = index
                .static_uses()
                .map(|row| format!("{row:?}"))
                .collect::<Vec<_>>();
            rows.sort();
            rows
        };
        assert_eq!(uses(&overlay), uses(&cold), "its edges are a cold build's");
        assert_eq!(overlay.held_bytes(), cold.held_bytes());
        assert_eq!(overlay.warnings(), cold.warnings());
    }

    /// A worktree whose index holds every file is laid over the main checkout's index: it
    /// keeps the one file it changed and answers as before. Both indexes share one content
    /// cache, as every index of a server does.
    #[test]
    fn test_a_whole_index_rebased_onto_the_main_checkout_holds_the_files_that_differ() {
        let (main, _parent, linked) = main_and_linked_checkouts();
        let cache = WorkspaceContentCache::default();
        let built = |root: &Path| {
            WorkspaceIndex::build_with_languages_cancellable_and_cache(
                root,
                WorkspaceIndexLimits::default(),
                &SourceVisibility::default(),
                &TextFileInclusion::default(),
                &LanguageFileSelections::default(),
                &cache,
                &|| false,
            )
            .expect("the checkout must index")
        };
        let whole = built(&linked);
        assert!(whole.base().is_none(), "the index holds every file");
        let base = Arc::new(built(main.path()));

        let rebased = whole
            .rebased_cancellable(
                &WorkspaceBase::new(None, Arc::clone(&base)),
                &SourceVisibility::default(),
                &|| false,
            )
            .expect("the rebase must land")
            .expect("the base was derived under the same inputs");

        let held = rebased.base().expect("the rebased index is an overlay");
        assert!(Arc::ptr_eq(held.index(), &base));
        assert_eq!(
            rebased
                .files
                .own()
                .keys()
                .map(ProjectPath::as_str)
                .collect::<Vec<_>>(),
            ["b.rs"]
        );
        assert!(rebased.owned_bytes() < whole.owned_bytes());
        assert_facts_as_cold(&rebased, &linked, "a rebased whole index");
    }

    /// A main checkout of committed files and a linked worktree of it, each file settled so
    /// that its stat proves its blob; the worktree is returned before it changes anything.
    #[cfg(unix)]
    fn settled_linked_checkout(
        files: &[(&str, &str)],
    ) -> (tempfile::TempDir, tempfile::TempDir, PathBuf) {
        use rift_history::fixture::git;

        let first = tempfile::tempdir().expect("first checkout");
        let parent = tempfile::tempdir().expect("linked checkout parent");
        let second = parent.path().join("linked");
        for (path, text) in files {
            fs::write(first.path().join(path), text).expect("fixture file");
        }
        commit_settled(
            first.path(),
            &files
                .iter()
                .map(|(path, _)| first.path().join(path))
                .collect::<Vec<_>>(),
        );
        git(
            first.path(),
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "linked",
                second.to_str().expect("UTF-8 path"),
            ],
        );
        for (path, _) in files {
            fs::File::options()
                .write(true)
                .open(second.join(path))
                .expect("settled file")
                .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(60))
                .expect("settle the modification time");
        }
        git(&second, &["update-index", "--refresh"]);
        (first, parent, second)
    }

    /// An Angular component added over a template the worktree did not change gives the
    /// template the syntax a cold build gives it, though the template is the base's file.
    #[cfg(unix)]
    #[test]
    fn test_an_overlay_applies_a_new_component_to_the_template_it_shares() {
        let (first, _parent, second) = settled_linked_checkout(&[
            ("package.json", "{}\n"),
            ("view.html", "<div>{{title}}</div>\n"),
            ("lib.ts", "export const lantern = 1;\n"),
        ]);
        fs::write(
            second.join("component.ts"),
            "import {Component} from '@angular/core'; @Component({templateUrl:'./view.html'}) export class Beacon {}\n",
        )
        .expect("added component");
        let peer = Arc::new(indexed(first.path(), &TextFileInclusion::default()));
        let template = project("view.html");
        assert_eq!(
            peer.file(&template)
                .expect("base template")
                .syntax()
                .language()
                .identity_segment(),
            "html",
            "the base holds the template as ordinary markup"
        );

        let seeded = seeded_publication(&second, &peer);

        let cold = indexed(&second, &TextFileInclusion::default());
        let language = |index: &WorkspaceIndex| {
            index
                .file(&template)
                .expect("template")
                .syntax()
                .language()
                .identity_segment()
                .clone()
        };
        assert_eq!(language(&cold), "html:angular");
        assert_eq!(language(&seeded), language(&cold));
        assert!(
            seeded.shadows(&template),
            "the template moves into the overlay"
        );
        assert_eq!(
            seeded.index_documents(),
            cold.index_documents(),
            "and answers as a cold build does"
        );
        assert_eq!(seeded.warnings(), cold.warnings());
    }

    /// The warning the framework interpretation of an unchanged template left is in the
    /// overlay's list, as it is in the list of the index that interpreted it.
    #[cfg(unix)]
    #[test]
    fn test_an_overlay_keeps_the_framework_warning_of_a_template_it_shares() {
        let (first, _parent, second) = settled_linked_checkout(&[
            ("package.json", "{}\n"),
            ("view.html", "<div>{{title}}</div>\n"),
            (
                "component.ts",
                "import {Component} from '@angular/core'; @Component({templateUrl:'./view.html'}) export class Beacon {}\n",
            ),
            ("lib.ts", "export const lantern = 1;\n"),
        ]);
        fs::write(second.join("lib.ts"), "export const lantern = 22;\n").expect("edited source");
        let template = project("view.html");
        // No source is known whose interpreted facts are refused, so the test records the
        // refusal where the build of the base records it.
        let refused = WorkspaceIndexWarning::FrameworkContextUnresolved {
            path: template.clone(),
            framework: rift_protocol::read::SyntaxFramework::Angular,
            detail: "the interpretation was refused".to_owned(),
        };
        let mut peer = indexed(first.path(), &TextFileInclusion::default());
        peer.raw_syntax
            .own_mut()
            .get_mut(&template)
            .expect("the template is interpreted")
            .warnings = Arc::from([refused.clone()]);
        peer.warnings = vec![refused.clone()];

        let seeded = seeded_publication(&second, &Arc::new(peer));

        assert!(!seeded.shadows(&template), "the template is the base's");
        assert_eq!(seeded.warnings(), [refused]);
    }

    /// A worktree whose edit takes a file over a syntax bound, or back under it, holds the
    /// file as a cold build does, and so does the edit that undoes it.
    #[cfg(unix)]
    #[test]
    fn test_an_overlay_holds_a_file_past_a_syntax_bound_as_text_and_parses_it_below_it() {
        /// Files the edit does not reach: a tree with more than half of its files to
        /// resolve again is built whole.
        const OTHERS: [&str; 8] = [
            "a.py", "b.py", "c.py", "d.py", "e.py", "f.py", "g.py", "h.py",
        ];
        let shallow = "pub fn deep() -> i32 { 1 }\n".to_owned();
        let deep = deep_source();
        let path = project("deep.rs");
        for (before, after) in [(&shallow, &deep), (&deep, &shallow)] {
            let mut files = vec![
                (
                    "Cargo.toml",
                    "[package]\nname = \"held\"\nversion = \"0.1.0\"\n[lib]\npath = \"lib.rs\"\n",
                ),
                (
                    "lib.rs",
                    "pub mod deep;\npub fn entry() -> i32 {\n    deep::deep()\n}\n",
                ),
                ("deep.rs", before.as_str()),
            ];
            files.extend(OTHERS.map(|name| (name, "def kept():\n    pass\n")));
            let (first, _parent, second) = settled_linked_checkout(&files);
            fs::write(second.join("deep.rs"), after).expect("edited source");
            let peer = Arc::new(indexed(first.path(), &TextFileInclusion::default()));
            let seeded = seeded_publication(&second, &peer);
            let assert_held = |index: &WorkspaceIndex, text: &String, case: &str| {
                assert_eq!(index.file(&path).is_some(), text == &shallow, "{case}");
                assert_eq!(
                    index.text_file(&path).map(TextSourceFile::content),
                    Some(text.as_str()),
                    "{case}"
                );
                assert_facts_as_cold(index, &second, case);
            };
            assert!(seeded.shadows(&path), "the worktree holds its own file");
            assert_held(&seeded, after, "the worktree's edit");

            fs::write(second.join("deep.rs"), before).expect("undone edit");
            let changes = resolved(&seeded, &second, &["deep.rs"]);
            let undone = seeded.rebuilt(&changes).expect("the edit must rebuild");
            assert_held(&undone, before, "the undone edit");
        }
    }

    /// A source past a syntax bound, unchanged, keeps its text, file key, record and
    /// warning, as it does in a cold build, though the worktree changed another file.
    #[cfg(unix)]
    #[test]
    fn test_an_overlay_keeps_the_records_of_an_unchanged_file_past_a_syntax_bound() {
        let large = "pub fn large() {}\n".repeat(80);
        let (first, _parent, second) = settled_linked_checkout(&[
            ("lib.rs", "pub mod large;\npub fn entry() {}\n"),
            ("large.rs", &large),
        ]);
        fs::write(
            second.join("lib.rs"),
            "pub mod large;\npub fn entry() {}\npub fn added() {}\n",
        )
        .expect("edited source");
        let limits = WorkspaceIndexLimits::default()
            .with_syntax(SyntaxLimits::new(1_048_576, 64, 512).expect("syntax bounds"));
        let build = |root: &Path| {
            WorkspaceIndex::build(
                root,
                limits,
                &SourceVisibility::default(),
                &TextFileInclusion::default(),
            )
            .expect("index")
        };
        let peer = Arc::new(build(first.path()));
        let omitted = project("large.rs");
        assert!(
            peer.file(&omitted).is_none() && peer.text_file(&omitted).is_some(),
            "the bound leaves it its text alone"
        );
        let mut preparation = WorkspaceIndexPreparation::new(
            &second,
            limits,
            &TextFileInclusion::default(),
            &LanguageFileSelections::default(),
        )
        .expect("preparation configuration");
        assert!(preparation.overlay_on(WorkspaceBase::new(None, Arc::clone(&peer))));
        let total = preparation
            .discover(&SourceVisibility::default(), &|| false)
            .expect("selected paths");
        let seeded = preparation
            .advance_to(total, &|| false)
            .expect("seeded publication");

        let cold = build(&second);
        assert!(!seeded.shadows(&omitted), "an unchanged file is the base's");
        assert_eq!(seeded.warnings(), cold.warnings());
        assert_eq!(seeded.file_key(&omitted), cold.file_key(&omitted));
        assert!(seeded.file_key(&omitted).is_some());
        assert_eq!(seeded.record(&omitted), cold.record(&omitted));
        assert_eq!(
            seeded.text_file(&omitted).map(TextSourceFile::content),
            Some(large.as_str())
        );
    }

    /// Moves the files the worktree at `linked` left as they were past the index Git wrote and
    /// past every boundary of a read, so that no stat proves one. Answers the time they have.
    fn leave_unproven(linked: &Path) -> std::time::SystemTime {
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
        for name in EQUAL_FILES {
            set_modified(&linked.join(name), later);
        }
        later
    }

    /// The first build shares files no stat proves by their text, and so does every whole scan
    /// after it.
    #[test]
    fn test_a_whole_scan_of_an_overlay_shares_equal_texts_without_a_proven_blob_identity() {
        let (main, _parent, linked) = main_and_linked_checkouts();
        leave_unproven(&linked);
        let peer = Arc::new(indexed(main.path(), &TextFileInclusion::default()));
        let mut overlay = seeded_publication(&linked, &peer);

        for case in ["the first whole scan", "the second whole scan"] {
            overlay = overlay
                .rescanned(&SourceVisibility::default())
                .expect("whole scan");
            assert_shares_equal_texts(&overlay, &peer, &linked, case);
            let held = overlay.base().expect("the scan is an overlay");
            assert!(Arc::ptr_eq(held.index(), &peer), "{case}");
        }
    }

    /// An edited main checkout lies over its own earlier index. A switch to a branch and back
    /// writes its files again, and a whole scan then keeps the parse of those with equal text.
    #[test]
    fn test_a_whole_scan_of_an_edited_main_checkout_shares_files_written_again() {
        let (main, _parent, _linked) = main_and_linked_checkouts();
        let root = main.path();
        let whole = Arc::new(indexed(root, &TextFileInclusion::default()));
        fs::write(root.join("b.rs"), "pub fn b() {}\npub fn added() {}\n").expect("edited source");
        let changes = resolved(&whole, root, &["b.rs"]);
        let edited = whole
            .edited_cancellable(&changes, &|| false)
            .expect("the edit must land");
        for name in EQUAL_FILES {
            let text = fs::read(root.join(name)).expect("text");
            fs::write(root.join(name), text).expect("the same text");
            let earlier = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
            set_modified(&root.join(name), earlier);
        }

        let scanned = edited
            .rescanned(&SourceVisibility::default())
            .expect("whole scan");

        assert_shares_equal_texts(&scanned, &whole, root, "an edited main checkout");
        let held = scanned.base().expect("the scan is an overlay");
        assert!(Arc::ptr_eq(held.index(), &whole), "of its earlier index");
    }

    /// A whole scan takes nothing from the base that the worktree changed: neither a file
    /// written again in the same length under the same modification time, nor one it removed.
    #[test]
    fn test_a_whole_scan_of_an_overlay_takes_no_changed_file_from_its_base() {
        let (main, _parent, linked) = main_and_linked_checkouts();
        let later = leave_unproven(&linked);
        let peer = Arc::new(indexed(main.path(), &TextFileInclusion::default()));
        let seeded = seeded_publication(&linked, &peer);
        let (rewritten, removed, added) = (project("d.rs"), project("e.rs"), project("f.rs"));
        assert_eq!(seeded.file_key(&rewritten), peer.file_key(&rewritten));
        fs::write(linked.join("d.rs"), "pub fn x() {}\n").expect("rewritten source");
        set_modified(&linked.join("d.rs"), later);
        fs::remove_file(linked.join("e.rs")).expect("removed source");
        fs::write(linked.join("f.rs"), "pub fn f() {}\n").expect("added source");

        let scanned = seeded
            .rescanned(&SourceVisibility::default())
            .expect("whole scan");

        let text = |path| scanned.text_file(path).map(TextSourceFile::content);
        assert_eq!(text(&rewritten), Some("pub fn x() {}\n"));
        assert_ne!(scanned.file_key(&rewritten), peer.file_key(&rewritten));
        assert_eq!(text(&removed), None);
        assert_eq!(text(&added), Some("pub fn f() {}\n"));
        assert_facts_as_cold(&scanned, &linked, "a whole scan of a changed worktree");
    }

    /// A file written after a whole scan took its bytes counts as the base's for that scan
    /// alone: the read proves nothing, so the next look at the file finds the write.
    #[test]
    fn test_a_file_written_while_a_whole_scan_reads_it_is_found_changed_after_it() {
        let (main, _parent, linked) = main_and_linked_checkouts();
        let later = leave_unproven(&linked);
        let peer = Arc::new(indexed(main.path(), &TextFileInclusion::default()));
        let seeded = seeded_publication(&linked, &peer);
        let path = project("a.rs");
        let written = linked.join("a.rs");
        crate::capture::on_catalog_read(
            &linked.join("a.rs"),
            Box::new(move || {
                fs::write(&written, "pub fn z() {}\n").expect("write under the read");
                set_modified(&written, later);
            }),
        );

        let scanned = seeded
            .rescanned(&SourceVisibility::default())
            .expect("whole scan");

        assert_eq!(
            scanned.text_file(&path).map(TextSourceFile::content),
            Some("pub fn a() {}\n"),
            "the scan read the file before the write"
        );
        assert!(!resolved(&scanned, &linked, &["a.rs"]).is_empty());
        let next = scanned
            .rescanned(&SourceVisibility::default())
            .expect("the scan after the write");
        assert_eq!(
            next.text_file(&path).map(TextSourceFile::content),
            Some("pub fn z() {}\n")
        );
        assert_facts_as_cold(&next, &linked, "a whole scan after a write under a read");
    }

    /// A file written again with the same text while a whole scan runs keeps the key of the
    /// base under a read that proves nothing. A comparison with the publication before the
    /// scan found it changed, which says nothing of the scan's own read.
    #[test]
    fn test_a_file_touched_during_a_whole_scan_is_unchanged_for_the_next_comparison() {
        let (main, _parent, linked) = main_and_linked_checkouts();
        let peer = Arc::new(indexed(main.path(), &TextFileInclusion::default()));
        let seeded = seeded_publication(&linked, &peer);
        let notes = linked.join("notes.rst");
        let touched = notes.clone();
        // A scan reads its sources before its other text files.
        crate::capture::on_catalog_read(
            &linked.join("a.rs"),
            Box::new(move || fs::write(&touched, "Kept notes.\n").expect("the same text")),
        );

        let scanned = seeded
            .rescanned(&SourceVisibility::default())
            .expect("whole scan");

        advance_capture_clock(&linked, std::slice::from_ref(&notes));
        let (before, last) = captured_against(&linked, &seeded, &LastCapture::default());
        assert_eq!(
            before.get(&project("notes.rst")),
            Some(PathChange::Modified),
            "the publication before the scan read another stat"
        );
        let (after, _) = captured_against(&linked, &scanned, &last);
        assert!(after.is_current(), "{after:?}");
    }

    /// A whole scan of an overlay that gained a file stays an overlay of its base: it
    /// holds the files that differ alone, and answers as a cold build of the tree does.
    #[test]
    fn test_a_whole_scan_of_an_overlay_stays_an_overlay_of_its_base() {
        let (main, _parent, linked) = main_and_linked_checkouts();
        let peer = Arc::new(indexed(main.path(), &TextFileInclusion::default()));
        let seeded = seeded_publication(&linked, &peer);
        fs::write(linked.join("f.rs"), "pub fn f() {}\n").expect("added source");

        let scanned = seeded
            .rescanned(&SourceVisibility::default())
            .expect("whole scan");

        let held = scanned.base().expect("the scan is an overlay");
        assert!(Arc::ptr_eq(held.index(), &peer), "of the same base");
        assert_eq!(
            scanned
                .files
                .own()
                .keys()
                .map(ProjectPath::as_str)
                .collect::<Vec<_>>(),
            ["b.rs", "f.rs"],
            "the overlay holds the file that differs and the file added"
        );
        assert!(scanned.owned_bytes() < peer.owned_bytes());
        assert_facts_as_cold(&scanned, &linked, "a whole scan of an overlay");
    }

    /// Issue #1807: a whole scan of a seeded checkout that changed nothing keeps every
    /// parsed file and every file's declarations. The files taken from the peer are held
    /// under the peer's identity key, which the scan's own read does not observe.
    #[test]
    fn test_a_whole_scan_of_an_overlay_keeps_the_files_taken_from_its_base() {
        let (main, _parent, linked) = main_and_linked_checkouts();
        // The edited file is newer than both reads of it, so neither proves it by its stat,
        // however long the build between them takes.
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(3_600);
        set_modified(&linked.join("b.rs"), later);
        let peer = Arc::new(indexed(main.path(), &TextFileInclusion::default()));
        let seeded = seeded_publication(&linked, &peer);

        let scanned = seeded
            .rescanned(&SourceVisibility::default())
            .expect("whole scan");

        assert_eq!(scanned.file_count(), 7, "six sources and the page");
        assert_eq!(
            scanned.sources_shared_with(&seeded),
            7,
            "no file is parsed again"
        );
        assert!(
            Arc::ptr_eq(scanned.base().expect("an overlay").index(), &peer),
            "every other file stays the base's, with its declarations"
        );
        assert_facts_as_cold(&scanned, &linked, "a whole scan of a seeded checkout");
    }

    /// A whole scan retains the identity of a text file taken from the peer and captures
    /// the new stat identity of a touched lockfile, even when its bytes are unchanged.
    #[test]
    fn test_a_whole_scan_reuses_text_keys_and_captures_touched_lockfiles() {
        let (main, _parent, linked) = main_and_linked_checkouts();
        let peer = Arc::new(indexed(main.path(), &TextFileInclusion::default()));
        let seeded = seeded_publication(&linked, &peer);
        let notes = ProjectPath::new("notes.rst").expect("text path");
        let lock = ProjectPath::new("Cargo.lock").expect("lockfile path");
        assert!(
            seeded.files().all(|file| file.path() != &notes),
            "no provider parses the text file"
        );
        let held = seeded
            .text_file(&notes)
            .expect("seeded text file")
            .file_key();
        let held_lock = seeded.file_key(&lock).expect("seeded lockfile");
        // The lockfile is keyed by this checkout's own read, so its key moves only with
        // its stat: the same bytes under another modification time.
        fs::File::options()
            .write(true)
            .open(linked.join("Cargo.lock"))
            .expect("lockfile handle")
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(90))
            .expect("lockfile modification time");

        let scanned = seeded
            .rescanned(&SourceVisibility::default())
            .expect("whole scan");

        assert_eq!(
            scanned
                .text_file(&notes)
                .expect("scanned text file")
                .file_key(),
            held
        );
        assert!(Arc::ptr_eq(
            &scanned
                .text_file(&notes)
                .expect("scanned text file")
                .content,
            &seeded.text_file(&notes).expect("seeded text file").content,
        ));
        assert_ne!(scanned.file_key(&lock), Some(held_lock));
        let captured = FileKey::captured(
            &linked
                .join("Cargo.lock")
                .canonicalize()
                .expect("lockfile path"),
            FileIdentity::Stat(FileStat::of(
                &fs::metadata(linked.join("Cargo.lock")).expect("lockfile metadata"),
            )),
        );
        assert_eq!(scanned.file_key(&lock), Some(&captured));
        assert_facts_as_cold(&scanned, &linked, "a whole scan beside text files");
    }

    /// A peer derived under other inputs is left out, and the preparation publishes what
    /// a cold build publishes.
    #[test]
    fn test_a_preparation_leaves_out_a_base_derived_under_other_inputs() {
        let first = tempfile::tempdir().expect("first checkout");
        let second = tempfile::tempdir().expect("second checkout");
        for root in [first.path(), second.path()] {
            fs::write(root.join("lib.rs"), "pub fn held() {}\n").expect("source");
            fs::write(root.join("notes.txt"), "Notes\n").expect("text");
        }
        let peer = Arc::new(indexed(
            first.path(),
            &TextFileInclusion::new(vec!["**/*.txt".to_owned()], 1_024),
        ));
        let mut preparation = WorkspaceIndexPreparation::new(
            second.path(),
            WorkspaceIndexLimits::default(),
            &TextFileInclusion::default(),
            &LanguageFileSelections::default(),
        )
        .expect("preparation configuration");
        assert!(
            !preparation.overlay_on(WorkspaceBase::new(None, Arc::clone(&peer))),
            "another text selection derives other facts"
        );
        let total = preparation
            .discover(&SourceVisibility::default(), &|| false)
            .expect("selected paths");
        let cold = preparation
            .advance_to(total, &|| false)
            .expect("unseeded publication");
        assert_publishes_as_cold(&cold, second.path(), "without a base");
        assert_eq!(cold.sources_shared_with(&peer), 0);
    }

    /// Captures the tree against `published` and publishes what the capture found.
    fn published_after(published: &WorkspaceIndex, root: &Path, case: &str) -> WorkspaceIndex {
        let (captured, _) = captured_against(root, published, &LastCapture::default());
        assert!(!captured.is_current(), "{case} moves the capture");
        let next = published
            .rebuilt(captured.changes())
            .expect("the capture's changes publish");
        assert!(
            next.revision().serial() > published.revision().serial(),
            "{case} moves the serial"
        );
        assert_publishes_as_cold(&next, root, case);
        next
    }

    /// Trees are made ahead for the large Rust sources alone. The first edit of one with such a
    /// tree is parsed through it, and publishes what a cold index holds.
    #[test]
    fn the_first_edit_of_a_large_source_is_parsed_through_the_tree_made_ahead() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        let line = "// A long line of light, seen from the shore.\n";
        let text = |bytes: usize| line.repeat(bytes / line.len() + 1) + "pub fn beacon() {}\n";
        for (name, bytes) in [
            ("large.rs", HELD_FILE_BYTES_MIN),
            ("larger.rs", 2 * HELD_FILE_BYTES_MIN),
            ("small.rs", 1),
            ("huge.rs", HELD_AHEAD_FILE_BYTES_MAX),
        ] {
            fs::write(root.join(name), text(bytes)).expect("source");
        }
        let python = line
            .replace("//", "#")
            .repeat(2 * HELD_FILE_BYTES_MIN / line.len());
        fs::write(root.join("large.py"), python).expect("source");
        let published = indexed(root, &TextFileInclusion::default());
        let large = published.large_sources();
        assert_eq!(large, [project("larger.rs"), project("large.rs")]);

        assert!(published.hold_ahead(&large[0]));
        assert!(!published.hold_ahead(&large[0]), "one tree per file");
        assert!(!published.hold_ahead(&project("absent.rs")));
        for (path, bytes) in large
            .iter()
            .zip([2 * HELD_FILE_BYTES_MIN, HELD_FILE_BYTES_MIN])
        {
            let edited = text(bytes) + "pub fn lantern() {}\n";
            fs::write(root.join(path.as_str()), edited).expect("edited source");
        }
        published_after(&published, root, "the first edits of large sources");
        let through_a_tree = &published.content_cache.edits_through_a_tree;
        assert_eq!(
            through_a_tree.load(Ordering::Relaxed),
            1,
            "one of the two edited files had a tree"
        );
    }

    /// A publication that read other bytes under a file's current stat, as a same-length
    /// rewrite restoring the modification time leaves it where no status change time moves:
    /// the rebuild keeps the bytes it read under an unproven stat, never the Git blob the
    /// unmoved stat still matches.
    #[test]
    fn other_bytes_under_an_unmoved_stat_name_neither_the_stat_nor_the_blob() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        fs::write(root.join("notes.txt"), "gamma\n").expect("fixture source");
        commit_settled(root, &[root.join("notes.txt")]);
        let mut published = indexed(root, &TextFileInclusion::default());
        let path = project("notes.txt");
        let held = Arc::clone(&published.text_files.own()[&path]);
        assert!(matches!(
            held.capture_identity,
            Some(FileIdentity::Blob { .. })
        ));
        published.text_files.own_mut().insert(
            path.clone(),
            Arc::new(TextSourceFile {
                content: Arc::new("delta\n".to_owned()),
                ..(*held).clone()
            }),
        );
        let (captured, _) = captured_against(root, &published, &unverified_status_change_time());
        let next = published.rebuilt(captured.changes()).expect("rebuild");
        assert_publishes_as_cold(&next, root, "other bytes under an unmoved stat");
        let stat = FileStat::of(&fs::metadata(root.join("notes.txt")).expect("stat"));
        assert_eq!(
            next.text_files.own()[&path].read_record(),
            Some(ReadRecord::unproven(stat))
        );
        let key = next.file_key(&path).expect("the read file");
        assert_eq!(key.capture_identity(), Some(FileIdentity::Stat(stat)));
    }

    /// A scripted edit sequence publishes, after each step, what a cold build of the same
    /// tree publishes, including a stat move with identical bytes.
    #[test]
    fn scripted_edits_publish_what_a_cold_build_publishes() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        fs::create_dir_all(root.join("src")).expect("source directory");
        let files = [
            (
                "Cargo.toml",
                "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\n",
            ),
            (
                "src/lib.rs",
                "pub mod util;\npub fn alpha() -> u8 { util::beta() }\n",
            ),
            ("src/util.rs", "pub fn beta() -> u8 { 1 }\n"),
            ("src/gone.rs", "pub fn gone() {}\n"),
            ("notes.txt", "notes\n"),
        ];
        for (path, text) in files {
            fs::write(root.join(path), text).expect("fixture file");
        }
        commit_settled(root, &files.map(|(path, _)| root.join(path)));
        let mut published = indexed(root, &TextFileInclusion::default());
        assert_publishes_as_cold(&published, root, "initial build");
        let util = project("src/util.rs");
        let Some(ReadRecord {
            identity: FileIdentity::Blob { id, .. },
            ..
        }) = published
            .text_file(&util)
            .and_then(TextSourceFile::read_record)
        else {
            panic!("a clean tracked file names its blob");
        };
        assert_eq!(
            id.to_string(),
            rift_history::fixture::hash_object(root, "src/util.rs")
        );

        fs::write(root.join("src/util.rs"), "pub fn beta() -> u8 { 2 }\n").expect("edit");
        published = published_after(&published, root, "edit");
        assert!(matches!(
            published
                .text_file(&util)
                .and_then(TextSourceFile::read_record),
            Some(ReadRecord {
                identity: FileIdentity::Stat(_),
                ..
            })
        ));

        fs::write(root.join("src/added.rs"), "pub fn added() {}\n").expect("add");
        published = published_after(&published, root, "add");

        fs::remove_file(root.join("src/gone.rs")).expect("delete");
        published = published_after(&published, root, "delete");

        fs::rename(root.join("src/added.rs"), root.join("src/renamed.rs")).expect("rename");
        published = published_after(&published, root, "rename");

        let bytes = fs::read(root.join("src/util.rs")).expect("current bytes");
        fs::write(root.join("src/util.rs"), &bytes).expect("rewrite identical bytes");
        let changes = resolved(&published, root, &["src/util.rs"]);
        let cold = indexed(root, &TextFileInclusion::default());
        assert_eq!(
            changes.is_empty(),
            published.file_states() == cold.file_states()
        );
        published = published.rebuilt(&changes).expect("identical-byte rewrite");
        assert_publishes_as_cold(&published, root, "identical-byte rewrite");

        let modified = fs::metadata(root.join("src/util.rs"))
            .and_then(|metadata| metadata.modified())
            .expect("modification time");
        rewrite(
            &root.join("src/util.rs"),
            b"pub fn beta() -> u8 { 3 }\n",
            modified,
        );
        published = published_after(&published, root, "same-length same-mtime rewrite");

        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"fixture\"\nversion = \"0.2.0\"\n",
        )
        .expect("manifest edit");
        published = published_after(&published, root, "manifest edit");

        fs::write(root.join("racy.rs"), "pub fn racy() {}\n").expect("racy file");
        fs::File::options()
            .write(true)
            .open(root.join("racy.rs"))
            .expect("racy handle")
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(60))
            .expect("a modification time past the build boundary");
        published = published_after(&published, root, "racy add");
        assert!(matches!(
            published
                .text_file(&project("racy.rs"))
                .and_then(TextSourceFile::read_record),
            Some(ReadRecord {
                identity: FileIdentity::Stat(_),
                proven: false,
                ..
            })
        ));
    }

    #[test]
    fn a_file_with_no_proven_record_is_keyed_by_its_captured_stat() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        let root = directory.path();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\n",
        )
        .expect("manifest");
        fs::write(root.join("racy.rs"), "pub fn racy() {}\n").expect("racy file");
        fs::File::options()
            .write(true)
            .open(root.join("racy.rs"))
            .expect("racy handle")
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(60))
            .expect("a modification time past the build boundary");
        let published = indexed(root, &TextFileInclusion::default());
        let key = |index: &WorkspaceIndex| {
            index
                .text_file(&project("racy.rs"))
                .map(|file| file.file_key().clone())
        };
        assert!(key(&published).is_some());
        let identity = FileIdentity::Stat(rift_core::FileStat::of(
            &fs::metadata(root.join("racy.rs")).expect("captured stat"),
        ));
        assert_eq!(
            key(&published),
            Some(FileKey::captured(
                &root.canonicalize().expect("physical root").join("racy.rs"),
                identity
            ))
        );
        let restarted = indexed(root, &TextFileInclusion::default());
        assert_eq!(key(&restarted), key(&published));
        let manifest = published
            .text_file(&project("Cargo.toml"))
            .expect("manifest");
        let read = manifest.read_record().expect("captured record");
        assert_eq!(
            manifest.file_key(),
            &FileKey::captured(
                &root
                    .canonicalize()
                    .expect("physical root")
                    .join("Cargo.toml"),
                read.identity
            )
        );
    }

    #[test]
    fn test_a_capture_names_what_moved_and_a_publication_moves_the_revision() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        let root = directory.path();
        fs::create_dir_all(root.join("src")).expect("fixture directory");
        fs::write(root.join("src/lib.rs"), "pub fn beacon() {}\n").expect("source");
        fs::write(root.join("src/main.rs"), "pub fn lantern() {}\n").expect("source");
        fs::write(root.join("NOTES.txt"), "notes\n").expect("text");
        let index = indexed(root, &TextFileInclusion::default());
        let (origin, serial) = index
            .tree_revision()
            .split_once('.')
            .map(|(origin, serial)| (origin.to_owned(), serial.parse::<u64>()))
            .expect("origin and serial");
        assert_eq!(origin.len(), 16);
        assert!(serial.is_ok());
        let (captured, _) = captured_against(root, &index, &LastCapture::default());
        assert!(captured.is_current(), "{captured:?}");

        fs::write(root.join("NOTES.txt"), "edited notes\r\n").expect("text");
        fs::File::options()
            .write(true)
            .open(root.join("NOTES.txt"))
            .expect("text handle")
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(60))
            .expect("unproven text stat");
        let (text_moved, _) = captured_against(root, &index, &LastCapture::default());
        assert_eq!(
            text_moved.get(&project("NOTES.txt")),
            Some(PathChange::Modified),
            "a text file's bytes move the capture"
        );
        let next = index
            .rebuilt(text_moved.changes())
            .expect("the text edit publishes");
        assert!(next.revision().serial() > index.revision().serial());
        assert!(next.tree_revision().starts_with(&origin));
        assert!(
            next.text_file(&project("NOTES.txt"))
                .and_then(TextSourceFile::read_record)
                .is_some_and(|read| !read.proven)
        );

        let unchanged = next
            .rebuilt(text_moved.changes())
            .expect("a rebuild over unchanged bytes publishes");
        assert_eq!(
            unchanged.revision(),
            next.revision(),
            "a publication that changes no file keeps the serial"
        );
    }
}

#[cfg(test)]
mod framework_cache_tests {
    use super::*;

    #[test]
    fn ordinary_edits_keep_framework_context_and_component_edits_replace_it() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::ordinary_edits_keep_framework_context_and_component_edits_replace_it"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        fs::write(root.join("package.json"), "{}").expect("manifest");
        let source = ProjectPath::new("component.ts").expect("source path");
        let template = ProjectPath::new("view.html").expect("template path");
        fs::write(root.join(source.as_str()), "export class Beacon {}").expect("source");
        fs::write(root.join(template.as_str()), "<p>{{title}}</p>").expect("template");
        let first = WorkspaceIndex::build(
            root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("index");

        let rebuild = |previous: &WorkspaceIndex, text: &str| {
            fs::write(root.join(source.as_str()), text).expect("save source");
            let changes = PathChanges::resolve(
                [(
                    source.clone(),
                    Some(FileRecord::Identity(
                        fixture_file_key_1.clone().file_state(false),
                    )),
                )],
                |path| previous.record(path),
            );
            previous.rebuilt(&changes).expect("named rebuild")
        };
        let ordinary = rebuild(&first, "export class Beacon { title = 'hello'; }");
        assert!(Arc::ptr_eq(&first.frameworks, &ordinary.frameworks));
        assert_eq!(first.warnings, ordinary.warnings);

        let angular = rebuild(
            &ordinary,
            "import {Component} from '@angular/core'; @Component({templateUrl:'./view.html'}) export class Beacon {}",
        );
        assert!(!Arc::ptr_eq(&ordinary.frameworks, &angular.frameworks));
        assert_eq!(
            angular
                .file(&template)
                .expect("template")
                .syntax()
                .language()
                .identity_segment(),
            "html:angular"
        );
    }

    #[test]
    fn framework_facts_keep_raw_cache_alive_across_publications() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::framework_facts_keep_raw_cache_alive_across_publications"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        std::fs::write(root.join("package.json"), "{}").expect("manifest");
        std::fs::write(root.join("component.ts"), "import {Component} from '@angular/core'; @Component({templateUrl:'./view.html'}) export class Beacon {}")
            .expect("component");
        std::fs::write(root.join("view.html"), "<div>{{title}}</div>").expect("source");
        super::tests::commit_settled(
            root,
            &["package.json", "component.ts", "view.html"].map(|path| root.join(path)),
        );
        let limits = WorkspaceIndexLimits::default();
        let cache = WorkspaceContentCache::default();
        let first = WorkspaceIndex::build_with_languages_cancellable_and_cache(
            root,
            limits,
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
            &LanguageFileSelections::default(),
            &cache,
            &|| false,
        )
        .expect("index");
        let path = ProjectPath::new("view.html").expect("path");
        let provider = registry::provider_for_extension("html").expect("HTML provider");
        let (_, raw) = cache.get(
            &first.text_files.own()[&path]
                .cache_identity()
                .expect("captured file"),
            (limits.syntax(), 0),
            provider,
        );
        let raw = raw.expect("raw facts remain alive after contextual facts replace file");
        assert_eq!(
            raw.language(),
            &rift_syntax::ShippedLanguage::Html.language()
        );
        assert_eq!(
            first.file(&path).expect("file").syntax().language(),
            &rift_syntax::ShippedLanguage::HtmlAngular.language()
        );
        let notes = ProjectPath::new("NOTES.txt").expect("notes path");
        let source = "Project notes.";
        std::fs::write(root.join(notes.as_str()), source).expect("unrelated edit");
        let changes = PathChanges::resolve(
            [(
                notes,
                Some(FileRecord::Identity(
                    fixture_file_key_1.clone().file_state(false),
                )),
            )],
            |path| first.record(path),
        );
        let warm = first.rebuilt(&changes).expect("incremental build");
        assert!(Arc::ptr_eq(
            &first.files.own()[&path],
            &warm.files.own()[&path]
        ));
        assert!(!warm.lexical_projection_changes().contains(&path));
        let second = warm
            .rescanned(&SourceVisibility::default())
            .expect("rescan");
        drop((first, warm));
        let (_, retained) = cache.get(
            &second.text_files.own()[&path]
                .cache_identity()
                .expect("captured file"),
            (limits.syntax(), 0),
            provider,
        );
        assert!(Arc::ptr_eq(
            &raw,
            &retained.expect("next publication retains raw facts")
        ));
        std::fs::write(root.join("component.ts"), "export class Beacon {}")
            .expect("remove component ownership");
        let ordinary = second
            .rescanned(&SourceVisibility::default())
            .expect("ordinary rescan");
        assert!(ordinary.lexical_projection_changes().contains(&path));
        drop(second);
        assert!(Arc::ptr_eq(
            &raw,
            ordinary.file(&path).expect("file").syntax_facts()
        ));
    }
}

#[cfg(test)]
mod source_policy_depth_tests {
    use super::*;

    fn excluded_tree() -> tempfile::TempDir {
        let directory = tempfile::tempdir().expect("workspace");
        fs::create_dir_all(directory.path().join("build/deep")).expect("excluded directories");
        fs::write(directory.path().join("kept.rs"), "pub fn kept() {}\n").expect("visible source");
        fs::write(
            directory.path().join("build/deep/hidden.rs"),
            "pub fn hidden() {}\n",
        )
        .expect("excluded source");
        directory
    }

    fn shallow_limits() -> WorkspaceIndexLimits {
        WorkspaceIndexLimits::new(10, 1_024, 4_096, 1).expect("bounds")
    }

    fn excluding_build(respect_gitignore: bool) -> SourceVisibility {
        SourceVisibility::new(
            vec!["*.rs".to_owned()],
            vec!["build/**".to_owned()],
            respect_gitignore,
        )
    }

    #[test]
    fn excluded_directories_do_not_reach_validation_depth() {
        let directory = excluded_tree();
        let policy = WorkspaceSourcePolicy::build(
            directory.path(),
            shallow_limits(),
            &excluding_build(false),
            &TextFileInclusion::default(),
        )
        .expect("source policy");
        let paths = policy
            .visible_paths()
            .expect("excluded directories stay outside the walk");
        assert_eq!(
            paths,
            vec![ProjectPath::new("kept.rs").expect("visible path")]
        );
    }

    #[test]
    fn excluded_directories_do_not_reach_capture_depth() {
        let directory = excluded_tree();
        let captured = captured_files(directory.path(), shallow_limits(), &excluding_build(false))
            .expect("excluded directories stay outside capture");
        assert_eq!(captured.changes().len(), 1);
    }

    #[test]
    fn excluded_directories_do_not_reach_the_forced_walk() {
        let directory = excluded_tree();
        fs::write(directory.path().join(".gitignore"), "build/\n").expect("ignored directory");
        let visibility = excluding_build(true).with_force_include(vec!["build/**".to_owned()]);
        let index = WorkspaceIndex::build(
            directory.path(),
            shallow_limits(),
            &visibility,
            &TextFileInclusion::default(),
        )
        .expect("exclude decides before force_include descends");
        assert_eq!(index.file_count(), 1);
    }

    #[test]
    fn excluded_directory_ignore_files_are_not_read() {
        let directory = excluded_tree();
        fs::write(directory.path().join("build/.gitignore"), [b'x'; 2_048])
            .expect("ignore file past the byte bound");
        let policy = WorkspaceSourcePolicy::build(
            directory.path(),
            shallow_limits(),
            &excluding_build(true),
            &TextFileInclusion::default(),
        )
        .expect("excluded ignore files stay outside the policy walk");
        assert_eq!(policy.visible_paths().expect("visible files").len(), 1);
    }

    #[test]
    fn forced_walk_keeps_partial_glob_components() {
        for (pattern, directory) in [
            ("src/g*/**", "src/generated"),
            ("src/{generated,other}/**", "src/generated"),
            ("src/ke*.rs", "src"),
        ] {
            let root = tempfile::tempdir().expect("workspace");
            fs::create_dir_all(root.path().join(directory)).expect("source directory");
            fs::write(
                root.path().join(directory).join("kept.rs"),
                "pub fn kept() {}\n",
            )
            .expect("source");
            fs::write(root.path().join(".gitignore"), "src/\n").expect("ignored source");
            let visibility = SourceVisibility::new(vec![pattern.to_owned()], Vec::new(), true)
                .with_force_include(vec![pattern.to_owned()]);
            let index = WorkspaceIndex::build(
                root.path(),
                WorkspaceIndexLimits::default(),
                &visibility,
                &TextFileInclusion::default(),
            )
            .expect("force_include reaches matching files");
            assert_eq!(index.file_count(), 1, "{pattern}");
        }
    }

    #[test]
    fn visible_paths_respect_directory_depth_bound() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = fs::canonicalize(directory.path()).expect("canonical workspace");
        let at_bound = root.join("first/second");
        let beyond = at_bound.join("third");
        fs::create_dir_all(&beyond).expect("source directories");
        let at_bound_file = at_bound.join("kept.rs");
        let beyond_file = beyond.join("refused.rs");
        fs::write(&at_bound_file, "pub fn kept() {}\n").expect("source at depth bound");
        fs::write(&beyond_file, "pub fn refused() {}\n").expect("source beyond depth bound");
        let limits = WorkspaceIndexLimits::new(10, 1_024, 4_096, 2).expect("bounds");
        let policy = WorkspaceSourcePolicy::build(
            &root,
            limits,
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("source policy");

        assert!(policy.visible(&at_bound_file));
        assert!(policy.may_include_descendant(&at_bound));
        assert!(!policy.visible(&beyond_file));
        assert!(!policy.may_include_descendant(&beyond));
    }
}
