//! Current-index validation: filesystem observation, serialized rebuilds,
//! and atomic publication of the workspace snapshot.

mod background;
mod map;
pub(crate) use map::prepare_workspace_map;
mod checkout;
mod git_position;
mod progress_rate;
mod watch_release;
mod watcher;

#[cfg(test)]
pub(crate) use git_position::compare_commits;
pub(crate) use progress_rate::{PreparationSampler, SAMPLE_INTERVAL};
#[cfg(test)]
pub(crate) use watch_release::release_hold;

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as SyncMutex, OnceLock, RwLock as SyncRwLock, Weak};
use std::time::Duration;

use futures_util::FutureExt as _;
use notify::event::{CreateKind, ModifyKind, RemoveKind, RenameMode};
use notify::{Event, EventKind};
use rift_core::ProjectPath;
use rift_core::constants::{VCS_IGNORE_FILE, WORKSPACE_CONFIGURATION_FILE};
use rift_core::{LanguageFileSelections, SourceVisibility, TextFileInclusion};
use rift_dependency::DependencyContext;
use rift_error::{RiftError, errors};
use rift_index::repository_generation::CheckoutHead;
use rift_index::{
    ChangeSet, FileRecord, LastCapture, LexicalChange, LexicalSource, LexicalStamp, PathChange,
    PathChanges, TreeCapture, TrigramBatch, WorkspaceFileKeys, WorkspaceIndexLimits,
    WorkspaceIndexPreparation, WorkspaceRevision, WorkspaceSourcePolicy,
    capture_changes_with_languages_cancellable, capture_selected_paths_cancellable,
};
use rift_protocol::configuration::{
    GlobalConfiguration, HistoryConfiguration, LanguageLspConfiguration, LogsConfiguration,
    LspConfiguration, SearchConfiguration, ServerConfiguration, SyntaxConfiguration,
    WorkspaceConfiguration,
};
use rift_protocol::dependencies::DependenciesConfiguration;
use rift_protocol::error as wire;
use rift_protocol::map::{LspState, MapLanguage, MapLsp, WorkspaceMap};
use rift_protocol::read::{Language, PathPattern};
use rift_protocol::source::SourceConfiguration;
use rift_ranking::IndexDocument;
use rift_search::SearchIndex;
use rift_server::{
    DependencyContextState, LspProcessKey, ReadService, ReadServiceBuild, load_configuration,
};
use tokio::sync::futures::Notified;
use tokio::sync::{Mutex as AsyncMutex, Notify, RwLock, mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use watcher::WorkspaceWatcher;

use crate::blocking::{CollectionLane, WorkerLanes};
use crate::collection_gate::{CollectionBuild, CollectionTurn, READS_WAIT_MAX, ReadsWait};
use crate::failure::{McpErrorExt as _, McpErrorFailExt as _};
use crate::metrics::SCOPE;
use crate::server::EngineHold;
use crate::server_settings::ServerSettings;

/// Filesystem events coalesced while one rebuild is pending.
pub(crate) const INDEX_INVALIDATIONS_MAX: usize = 1;
/// Delay collecting one bounded filesystem-event batch.
pub(crate) const INDEX_DEBOUNCE: Duration = Duration::from_millis(50);
/// The quiet period can restart during a burst. A continuous stream still gets a capture.
const INDEX_DEBOUNCE_WINDOWS_MAX: usize = 3;
/// Complete capture retries while the tree keeps moving.
pub(crate) const INDEX_CAPTURE_ATTEMPTS_MAX: usize = 3;

/// What the next rebuild must cover, accumulated between publications.
///
/// A watcher event and a change tool both name paths, so an ordinary rebuild reads only
/// what moved. An ignore-file write or directory event asks for the whole workspace and
/// retains the event paths. A watch failure or path-count overflow requires another
/// complete capture. A gap in events asks the background to check all files alongside
/// any paths the watcher did report. A `rift.toml` write keeps its
/// exact path so acceptance can decide whether index-owned configuration changed.
#[derive(Clone, Debug, Default)]
pub(crate) struct PendingWork {
    /// The collection turn the rebuild of this work runs on.
    turn: RebuildTurn,
    paths: BTreeSet<ProjectPath>,
    /// Named saves leave a comparison valid for the epoch it started at.
    /// Taking, returning or changing the scope of the work clears this epoch.
    comparing_epoch: Option<u64>,
    /// Files a read found changing under capture, to omit from this publication.
    rewritten: BTreeSet<ProjectPath>,
    scan: WorkspaceScan,
    /// The files events named while the whole workspace is asked for, or before it was. Their
    /// rebuild waits for no Git index lock; see [`Self::split_files`].
    files: BTreeSet<ProjectPath>,
    /// Whether the files left ahead of the whole work: a candidate built meanwhile stands
    /// behind that work and publishes.
    whole_waits: bool,
    requested_by_read: bool,
    /// The commit whose moved files `paths` name, all of them that the publication did not
    /// hold: a rebuild of this work holds every file of the commit.
    commit: Option<String>,
}

/// Only an unscoped scan with a live signal can cover another report of lost events.
/// Taking the work consumes that signal. Returning work through `absorb` leaves
/// any newer signal in place.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum WorkspaceScan {
    #[default]
    None,
    /// The background checks for unnamed edits. A file can still publish first.
    Checking,
    Requested,
    /// A full scan was explicitly requested. It supersedes a running capture.
    RescanQueued,
    /// The watcher lost events. A complete capture can publish with this scan still owed.
    GapQueued,
}

impl PendingWork {
    /// The observation a caller makes when it cannot name what moved.
    #[cfg(test)]
    pub(crate) fn whole_workspace() -> Self {
        Self {
            scan: WorkspaceScan::Requested,
            ..Self::default()
        }
    }

    /// The observation a caller makes when it knows exactly which files moved.
    #[cfg(test)]
    pub(crate) fn naming(paths: impl IntoIterator<Item = ProjectPath>) -> Self {
        Self {
            paths: paths.into_iter().collect(),
            ..Self::default()
        }
    }

    /// Whether this observation asks for every visible file to be read again.
    pub(crate) const fn covers_whole_workspace(&self) -> bool {
        !matches!(self.scan, WorkspaceScan::None | WorkspaceScan::Checking)
    }

    /// The first gap during publication requires one more policy comparison.
    fn has_gap(&self) -> bool {
        matches!(
            self.scan,
            WorkspaceScan::Checking | WorkspaceScan::GapQueued
        )
    }

    /// The turn a rebuild of this work asks for first: work that does not ask for the whole
    /// workspace is an edit, until its capture finds that it needs a whole index.
    const fn first_turn(&self) -> RebuildTurn {
        if self.covers_whole_workspace() {
            RebuildTurn::Comparison
        } else {
            RebuildTurn::Edit
        }
    }

    /// Whether this observation names files and asks for no more than them.
    fn names_files_alone(&self) -> bool {
        !self.covers_whole_workspace() && !self.paths.is_empty()
    }

    /// The first `limit` files named, with or beside the whole workspace.
    fn named_files(&self, limit: usize) -> Vec<ProjectPath> {
        let files = if self.names_files_alone() {
            &self.paths
        } else {
            &self.files
        };
        files.iter().take(limit).cloned().collect()
    }

    /// Takes the files named beside the whole work, which stays owed.
    fn split_files(&mut self) -> Self {
        self.comparing_epoch = None;
        self.whole_waits = true;
        Self {
            paths: std::mem::take(&mut self.files),
            rewritten: std::mem::take(&mut self.rewritten),
            ..Self::default()
        }
    }

    /// Asks for the whole workspace, beside the files named so far.
    fn ask_whole(&mut self) {
        if !self.covers_whole_workspace() {
            self.scan = WorkspaceScan::Requested;
            self.files.clone_from(&self.paths);
        }
    }

    /// Whether no named path can identify the whole-workspace observation.
    fn is_unscoped(&self) -> bool {
        self.covers_whole_workspace() && self.paths.is_empty()
    }

    fn has_read_capture(&self) -> bool {
        self.requested_by_read && self.names_files_alone()
    }

    /// Retains the event paths whose complete subtree or ignore policy requires capture.
    fn scope(&mut self, paths: impl IntoIterator<Item = ProjectPath>, paths_max: usize) {
        if self.is_unscoped() {
            return;
        }
        self.comparing_epoch = None;
        self.ask_whole();
        self.paths.extend(paths);
        if self.paths.len() > paths_max {
            self.escalate();
        }
    }

    /// The `index.rebuild.trigger` of the rebuild this observation starts: `rescan` when
    /// it reads every visible file again, `filesystem` when it reads the paths it names.
    const fn rebuild_trigger(&self) -> &'static str {
        if self.covers_whole_workspace() {
            REBUILD_TRIGGER_RESCAN
        } else {
            REBUILD_TRIGGER_FILESYSTEM
        }
    }

    /// The paths this observation retains, in project-path order.
    #[cfg(test)]
    pub(crate) fn paths(&self) -> impl Iterator<Item = &ProjectPath> {
        self.paths.iter()
    }

    /// Retains `paths` for the next rebuild, or escalates to the whole workspace once
    /// more paths are retained than the workspace may hold files.
    fn retain(&mut self, paths: impl IntoIterator<Item = ProjectPath>, paths_max: usize) {
        let unscoped = self.is_unscoped();
        for path in paths {
            if self.covers_whole_workspace() {
                self.files.insert(path.clone());
            }
            if !unscoped {
                self.paths.insert(path);
            }
        }
        if self.paths.len().max(self.files.len()) > paths_max {
            self.escalate();
            self.files.clear();
        }
    }

    /// Rewrites are a subset of the bounded named work. A whole scan
    /// that dropped the names takes its own evidence from the files.
    fn retain_rewritten(&mut self, paths: impl IntoIterator<Item = ProjectPath>) {
        self.rewritten
            .extend(paths.into_iter().filter(|path| self.paths.contains(path)));
    }

    /// Asks for the whole workspace and drops the paths that scope it.
    fn escalate(&mut self) {
        self.comparing_epoch = None;
        self.ask_whole();
        if self.scan == WorkspaceScan::GapQueued {
            self.scan = WorkspaceScan::RescanQueued;
        }
        self.paths.clear();
        self.rewritten.clear();
        self.commit = None;
    }

    /// Whether a rebuild of this work, whose capture starts while `HEAD` names `head`,
    /// holds every file of that commit.
    fn completes(&self, head: &str) -> bool {
        self.covers_whole_workspace() || self.commit.as_deref() == Some(head)
    }

    /// Takes back the paths one superseded attempt drained, beside whatever landed while
    /// it ran. Publication is the acknowledgement that lets them be dropped, so an attempt
    /// that never published returns its work here.
    fn absorb(&mut self, other: Self, paths_max: usize) {
        self.comparing_epoch = None;
        if other.is_unscoped() {
            // A failed attempt cannot consume a newer gap's signal.
            if other.scan != WorkspaceScan::GapQueued || self.scan != WorkspaceScan::GapQueued {
                self.escalate();
            }
            self.retain(other.files, paths_max);
            return;
        }
        if other.covers_whole_workspace() {
            self.scope(other.paths, paths_max);
            self.retain(other.files, paths_max);
        } else {
            self.retain(other.paths, paths_max);
        }
        self.retain_rewritten(other.rewritten);
        self.requested_by_read |= other.requested_by_read;
        self.commit = self.commit.take().or(other.commit);
    }
}

/// The collection turn a rebuild runs on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum RebuildTurn {
    /// A turn a waiting read withholds unless a request waits on this workspace. The rebuild
    /// may build a whole index on it.
    #[default]
    Whole,
    /// The turn of an edit, which no waiting read withholds. A rebuild that needs a whole
    /// index gives it back; see [`WorkspaceCandidate::NeedsWhole`].
    Edit,
    /// The turn of an edit when a read waits as it is granted, and [`Self::Whole`] otherwise.
    Comparison,
    /// As [`Self::Whole`], after a comparison of the whole workspace on the turn given back
    /// found that named files do not reach the tree: the rebuild does not compare again.
    Compared,
}

/// One rebuild's inputs: the observation it answers, and the publication it may share
/// unchanged files with.
pub(crate) struct RebuildRequest {
    /// The filesystem-event epoch this rebuild answers for.
    pub(crate) epoch: u64,
    /// What the observation asked for.
    pub(crate) work: PendingWork,
    /// The current publication, absent only at startup, when nothing is published yet.
    pub(crate) previous: Option<Arc<PublishedWorkspace>>,
    /// Supervisor stop state, checked between files by index capture.
    pub(crate) cancellation: CancellationToken,
    /// The validation whose observation this rebuild answers, asked between files and at
    /// phase boundaries whether a later observation already supersedes the capture.
    /// Absent for a request a test builds without one.
    pub(crate) observation: Option<Weak<IndexValidation>>,
}

impl RebuildRequest {
    /// The rebuild startup runs: every visible file, with nothing to share.
    #[cfg(test)]
    pub(crate) fn initial(epoch: u64) -> Self {
        Self {
            epoch,
            work: PendingWork::whole_workspace(),
            previous: None,
            cancellation: CancellationToken::new(),
            observation: None,
        }
    }

    /// Resolves this observation into the change set the candidate builds from.
    ///
    /// Changed source, language, text-search, dependency, or syntax configuration asks for the
    /// whole workspace, which [`named_changes`] narrows to the files that moved where it can.
    /// Any other setting changes the text of `rift.toml` alone, which is compared as every
    /// named file is. A path whose bytes cannot be read for any reason other than its absence,
    /// a directory, or the per-file byte bound asks for a whole scan, because that scan
    /// decides whether the path is a refusal or a removal.
    fn change_set(&self, root: &Path, configuration: &ConfigurationState) -> ChangeSet {
        let Some(previous) = self.previous.as_ref() else {
            return ChangeSet::Full;
        };
        if self.work.covers_whole_workspace() {
            return ChangeSet::Full;
        }
        if previous.configuration.file_state != configuration.file_state
            && previous
                .configuration
                .index_configuration_differs(configuration)
        {
            return ChangeSet::Full;
        }
        let named = &self.work.paths;
        if previous.holds_files_below_a_gone_path(root, named)
            || previous.names_an_opened_folder(root, named)
        {
            return ChangeSet::Full;
        }
        let Some(source_policy) = previous.source_policy.as_deref() else {
            return ChangeSet::Full;
        };
        let Some(observed) = observed_records(root, &previous.reads, named, source_policy) else {
            return ChangeSet::Full;
        };
        let changes = PathChanges::resolve(observed, |path| previous.file_record(path));
        ChangeSet::Incremental(changes)
    }
}

/// Reads each observed path into the record one change set compares against, or nothing
/// when a read failed for a reason other than the path being gone, a directory, or past
/// the per-file byte bound.
///
/// A path the workspace's policy no longer includes reads as absent, so an excluded file
/// leaves the index exactly as a deleted one does. So does a path below a folder that is a
/// link, which a whole scan never reaches.
fn observed_records(
    root: &Path,
    reads: &ReadService,
    paths: &BTreeSet<ProjectPath>,
    policy: &WorkspaceSourcePolicy,
) -> Option<Vec<(ProjectPath, Option<FileRecord>)>> {
    let below_links = policy.paths_below_links(paths);
    let mut observed = Vec::with_capacity(paths.len());
    for path in paths {
        if below_links.contains(path) {
            observed.push((path.clone(), None));
            continue;
        }
        match observed_record(policy, root, reads, path) {
            Ok(record) => observed.push((path.clone(), record)),
            Err(_) => return None,
        }
    }
    Some(observed)
}

/// One observed path's record under `policy`, as the index `reads` serves compares it:
/// the identity key of what it holds, the warning of a file past the per-file byte bound,
/// or none for a path the policy excludes, one gone from the disk, or a directory.
///
/// A file the index holds keeps that file's key while its stat matches and either that stat
/// is proven or the bytes are equal.
/// A file past the bound is still on disk, and its warning is what a publication that left
/// it out records too, so the two compare equal while a deleted one compares as removed.
/// A directory reaches here as a path a modify event named, which Windows reports for a
/// directory whenever an entry inside it changes. Reading it as a file fails, and that
/// failure would otherwise ask for the whole workspace; the disk probe runs only once the
/// read has failed.
///
/// # Errors
///
/// Returns [`RiftError`] when the read fails for any other reason.
fn observed_record(
    policy: &WorkspaceSourcePolicy,
    root: &Path,
    reads: &ReadService,
    path: &ProjectPath,
) -> Result<Option<FileRecord>, RiftError> {
    let path = reads
        .workspace_index()
        .text_file(path)
        .map_or(path, |file| file.path());
    match reads.workspace_index().observed_record(policy, path) {
        Ok(Some(_)) if !spelled_as_on_disk(root, path) => Ok(None),
        Ok(record) => Ok(record),
        Err(_) if root.join(path.stored_name()).is_dir() => Ok(None),
        Err(error) => error.fail(),
    }
}

/// Whether the entry on disk has the name `path` spells.
///
/// A filesystem that ignores case, or the Unicode form of a name, opens a renamed file
/// under its old name too. A whole scan lists the name on disk alone, so the other spelling
/// is a path that is gone. An entry that cannot be resolved keeps the record it was read as.
fn spelled_as_on_disk(root: &Path, path: &ProjectPath) -> bool {
    std::fs::canonicalize(root.join(path.stored_name())).map_or(true, |found| {
        rift_index::composed_below(root, &found).ends_with(path.as_str())
    })
}

#[derive(Clone, Debug)]
struct VisibleWorkspaceFileKeys {
    file_keys: Arc<WorkspaceFileKeys<rift_core::FileState>>,
    refused: Arc<BTreeMap<ProjectPath, rift_index::WorkspaceIndexWarning>>,
}

/// Shared by the startup publication, its context twin and edits made
/// under the same policy until a reader takes the selection.
type PreparedCapture = Arc<SyncMutex<Option<(u64, Arc<LastCapture>)>>>;

/// Read index and configuration policy published as one immutable value.
#[derive(Debug)]
pub(crate) struct PublishedWorkspace {
    pub(crate) engine_inventory: Arc<crate::server::candidates::EngineInventoryCache>,
    pub(crate) reads: Arc<ReadService>,
    pub(crate) configuration: ConfigurationState,
    pub(crate) revision: WorkspaceRevision,
    pub(crate) source_policy: Option<Arc<WorkspaceSourcePolicy>>,
    pub(crate) preparation: Option<LocalIndexPreparation>,
    /// The complete startup capture and its discovery epoch, offered to one request.
    pub(crate) prepared_read_capture: PreparedCapture,
    /// Identity keys of the visible files the index holds no record for, captured
    /// for file observation. Prepared publications carry none; the index answers for
    /// every file it holds.
    pub(crate) visible_keys: Arc<WorkspaceFileKeys<rift_core::FileState>>,
    /// Visible files left out by the per-file bound, keyed for observation comparisons.
    visible_refused: Arc<BTreeMap<ProjectPath, rift_index::WorkspaceIndexWarning>>,
    /// Workspace orientation with the settings of this publication.
    pub(crate) map: Arc<OnceLock<crate::resource::CachedMap>>,
    pub(crate) map_structure: Arc<map::PreparedMap>,
    pub(crate) epoch: u64,
}

/// The caches of the next publication: the installed declarations earlier answers printed,
/// which hold as long as their installed files do, and no engine answer.
fn previous_kept_targets(
    previous: Option<&PublishedWorkspace>,
    configuration: &ConfigurationState,
) -> Arc<crate::server::candidates::EngineInventoryCache> {
    previous
        .filter(|previous| previous.configuration.file_state == configuration.file_state)
        .map_or_else(Arc::default, |previous| {
            Arc::new(previous.engine_inventory.after_edit())
        })
}

impl PublishedWorkspace {
    /// Apply the request's captured changes to a private view while publication
    /// is queued. Only reads independent of the search store can use this view.
    pub(crate) fn for_queued_read(
        &self,
        changes: &PathChanges,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Self, RiftError> {
        shared_workspace_candidate(
            self.reads.workspace_index().root(),
            (self, None),
            (changes, &changes.paths().cloned().collect()),
            None,
            self.configuration.clone(),
            self.epoch,
            cancelled,
        )
    }

    /// Name each file once when it first leaves the index.
    fn warn_rewritten(&self, previous: &Self) {
        for warning in self.reads.workspace_index().warnings() {
            if let rift_index::WorkspaceIndexWarning::Rewritten(path) = warning
                && previous.reads.file_warning(path) != Some(warning)
            {
                rift_tracing::warn!(
                    component = "index",
                    operation = "index.build",
                    path = path.as_str(),
                    detail = %warning.reason(),
                    "file left out of the index"
                );
            }
        }
    }

    /// The accepted configuration with the snapshot a committed read selected.
    pub(crate) fn at_reads(&self, reads: Arc<ReadService>) -> Self {
        let mut selected = self.under(self.configuration.clone(), self.epoch);
        selected.reads = reads;
        selected.engine_inventory = Arc::new(self.engine_inventory.for_snapshot());
        selected.map = Arc::default();
        selected.map_structure = Arc::default();
        selected.preparation = None;
        selected.source_policy = None;
        selected
    }

    /// Whether this publication answers from the files Git keeps, of a commit or staged, not
    /// from those of the working tree.
    pub(crate) fn serves_git_files(&self) -> bool {
        self.reads.serves_staged()
            || self
                .reads
                .served_revision()
                .is_ok_and(|served| served.git_revision().is_some())
    }

    fn prepare_first_map(&self, cancelled: &dyn Fn() -> bool) -> Result<(), RiftError> {
        self.map_structure.prepare(&self.reads, cancelled)?;
        self.workspace_map();
        Ok(())
    }

    pub(crate) fn workspace_map(&self) -> &WorkspaceMap {
        &self.cached_map().map
    }

    pub(crate) fn cached_map(&self) -> &crate::resource::CachedMap {
        self.map.get_or_init(|| {
            let mut cached = self
                .map_structure
                .get_or_init(|| self.reads.workspace_map().into())
                .clone();
            cached.map.packages = self.reads.workspace_map_packages();
            update_map_configuration(
                &mut cached.map,
                &self.reads,
                self.preparation.as_ref(),
                &self.configuration,
            );
            cached
        })
    }

    /// Offers the complete startup capture to the first current request alone.
    pub(crate) fn take_prepared_read_capture(&self) -> Option<(u64, Arc<LastCapture>)> {
        self.prepared_read_capture
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    /// The record this publication uses to compare a path capture, including visible paths
    /// the read index does not classify.
    fn file_record(&self, path: &ProjectPath) -> Option<FileRecord> {
        self.reads
            .file_state(path)
            .or_else(|| self.visible_keys.get(path))
            .map(FileRecord::Identity)
            .or_else(|| {
                self.visible_refused
                    .get(path)
                    .cloned()
                    .map(FileRecord::LeftOut)
            })
            .or_else(|| self.reads.file_record(path))
    }

    fn prepared_for(&self, configuration: &ConfigurationState) -> PreparedCapture {
        if self.configuration.file_state == configuration.file_state {
            Arc::clone(&self.prepared_read_capture)
        } else {
            Arc::default()
        }
    }

    /// This publication's twin under `configuration` and `epoch`.
    ///
    /// Loaded source is shared. Unchanged configuration also shares the cached map.
    /// A configuration change refreshes its settings on the blocking publication
    /// lane before the same tree answers the later observation.
    fn under(&self, configuration: ConfigurationState, epoch: u64) -> Self {
        let map = if self.configuration.file_state == configuration.file_state {
            Arc::clone(&self.map)
        } else if let Some(map) = self.map.get() {
            let mut cached = map.clone();
            update_map_configuration(
                &mut cached.map,
                &self.reads,
                self.preparation.as_ref(),
                &configuration,
            );
            Arc::new(OnceLock::from(cached))
        } else {
            Arc::default()
        };
        Self {
            engine_inventory: if self.configuration.file_state == configuration.file_state {
                Arc::clone(&self.engine_inventory)
            } else {
                Arc::default()
            },
            reads: Arc::clone(&self.reads),
            prepared_read_capture: self.prepared_for(&configuration),
            configuration,
            revision: self.revision,
            source_policy: self.source_policy.as_ref().map(Arc::clone),
            preparation: self.preparation.clone(),
            visible_keys: Arc::clone(&self.visible_keys),
            visible_refused: Arc::clone(&self.visible_refused),
            map,
            map_structure: Arc::clone(&self.map_structure),
            epoch,
        }
    }

    /// This publication over the same index with `context` as its known dependency
    /// context: the same epoch, files, configuration and map, and no row built again.
    ///
    /// Engine occurrence answers stay while no resolver input changed identity, including a
    /// lookup that found no file; any other change resolves them again on their next read.
    fn with_dependency_context(&self, context: Arc<DependencyContext>) -> Self {
        let mut twin = self.under(self.configuration.clone(), self.epoch);
        if self
            .reads
            .dependency_context()
            .invalidates_occurrence(&context, None)
        {
            twin.engine_inventory = Arc::new(self.engine_inventory.after_edit());
        }
        twin.reads = Arc::new(self.reads.with_dependency_context(context));
        // Refresh packages and settings while retaining the map structure, including a
        // build still in progress. The startup capture waits for its first request.
        twin.map = Arc::default();
        // Keep a prepared map ready across a context publication. If the
        // structure is still being built, its readers join the existing build.
        if self.map.get().is_some() {
            twin.workspace_map();
        }
        twin
    }

    /// Replaces request-named paths in the visible set the index holds no record for.
    ///
    /// A path the index `reads` holds leaves the set. The set is copied only when a
    /// named path moves it, so an edit to a file the
    /// index holds copies nothing. A file the build missed is not recorded; see
    /// [`unindexed_record`].
    fn update_visible_keys(
        &self,
        root: &Path,
        reads: &ReadService,
        paths: &BTreeSet<ProjectPath>,
    ) -> Result<VisibleWorkspaceFileKeys, RiftError> {
        let unchanged = VisibleWorkspaceFileKeys {
            file_keys: Arc::clone(&self.visible_keys),
            refused: Arc::clone(&self.visible_refused),
        };
        if self.preparation.is_some() || paths.is_empty() {
            return Ok(unchanged);
        }
        // The rules `reads` was built under, which an ignore file may have moved since.
        let policy = reads.source_policy().unwrap_or_else(|| {
            unreachable!("a complete current-tree publication holds its source policy")
        });
        let below_links =
            policy.paths_below_links(paths.iter().filter(|path| reads.file_state(path).is_none()));
        let mut updates = Vec::new();
        for path in paths {
            let record = if reads.file_state(path).is_some() || below_links.contains(path) {
                None
            } else {
                unindexed_record(policy, root, reads, path)?
            };
            let held = self
                .visible_keys
                .get(path)
                .map(FileRecord::Identity)
                .or_else(|| {
                    self.visible_refused
                        .get(path)
                        .cloned()
                        .map(FileRecord::LeftOut)
                });
            if held != record {
                updates.push((path, record));
            }
        }
        if updates.is_empty() {
            return Ok(unchanged);
        }
        let mut file_keys: BTreeMap<ProjectPath, rift_core::FileState> = self
            .visible_keys
            .iter()
            .map(|(path, file_key)| (path.clone(), file_key))
            .collect();
        let mut refused = self.visible_refused.as_ref().clone();
        for (path, record) in updates {
            file_keys.remove(path);
            refused.remove(path);
            match record {
                Some(FileRecord::Identity(file_key)) => {
                    file_keys.insert(path.clone(), file_key);
                }
                Some(FileRecord::LeftOut(warning)) => {
                    refused.insert(path.clone(), warning);
                }
                None => {}
            }
        }
        Ok(VisibleWorkspaceFileKeys {
            file_keys: Arc::new(WorkspaceFileKeys::new(file_keys)),
            refused: Arc::new(refused),
        })
    }

    /// A checkout can report a creation long after discovery read the entry.
    /// A rename, a removal or a gap can stand for other paths too.
    fn already_observed(&self, roots: &WatchRoots, event: &Event) -> bool {
        let [path] = event.paths.as_slice() else {
            return false;
        };
        let single_entry = match event.kind {
            // Other also covers mounts, which can replace a whole tree.
            EventKind::Create(CreateKind::Other) => event.info() == Some("is: symlink"),
            EventKind::Create(_)
            | EventKind::Modify(ModifyKind::Data(_) | ModifyKind::Metadata(_) | ModifyKind::Any) => {
                true
            }
            _ => false,
        };
        if self.preparation.is_some() || event.need_rescan() || !single_entry {
            return false;
        }
        let Some(path) = roots
            .placed(path)
            .and_then(|placed| roots.project_path(&placed))
        else {
            return false;
        };
        self.reads.workspace_index().holds_watch_entry(
            &path,
            &self.visible_keys,
            &self.visible_refused,
        )
    }

    /// Whether this publication already holds what every one of `paths` holds on disk,
    /// read under its own policy, which reads a path it excludes as absent.
    ///
    /// A file left out under the per-file byte bound matches only a publication that left
    /// it out the same way; an I/O error matches nothing.
    fn holds_observed(&self, root: &Path, paths: &BTreeSet<ProjectPath>) -> bool {
        if !matches!(
            captured_build_paths_match(root, &self.reads, &|| false),
            Ok(true)
        ) {
            return false;
        }
        self.source_policy
            .as_deref()
            .and_then(|policy| observed_records(root, &self.reads, paths, policy))
            .is_some_and(|observed| {
                PathChanges::resolve(observed, |path| self.file_record(path)).is_empty()
            })
    }

    /// Whether a file parsed for this publication holds the same facts under `configuration`,
    /// whose index bounds are laid over `limits`.
    ///
    /// The `[source]` rules and the `[dependencies]` table are no input of a parse. The bounds
    /// must be equal because a rescan keeps those of the index it shares files with.
    fn shares_parses(
        &self,
        configuration: &ConfigurationState,
        limits: WorkspaceIndexLimits,
    ) -> Result<bool, RiftError> {
        Ok(!self.configuration.file_facts_differ(configuration)
            && self.configuration.text_inclusion().documentation()
                == configuration.text_inclusion().documentation()
            && configuration.index_limits(limits)? == self.reads.workspace_index().limits())
    }

    /// Whether a rebuild naming `paths` moves every one of them: each reads, under this
    /// publication's own policy, as something other than what this publication holds.
    ///
    /// This is the comparison [`RebuildRequest::change_set`] makes, so a path that fails it
    /// is one a rebuild naming it leaves as it is. A read that fails asks for the whole
    /// workspace there, and answers `false` here.
    pub(crate) fn rebuild_moves_every(&self, root: &Path, paths: &BTreeSet<ProjectPath>) -> bool {
        self.source_policy
            .as_deref()
            .and_then(|policy| observed_records(root, &self.reads, paths, policy))
            .is_some_and(|observed| {
                PathChanges::resolve(observed, |path| self.file_record(path)).len() == paths.len()
            })
    }

    /// Whether `path` lies at the workspace root, or in a folder this publication holds a
    /// file in or below.
    fn holds_files_beside(&self, path: &ProjectPath) -> bool {
        path.as_str().rsplit_once('/').is_none_or(|(folder, _)| {
            ProjectPath::new(folder).is_ok_and(|folder| self.reads.holds_files_below(&folder))
        })
    }

    /// Whether this publication holds files below one of `paths` that is no longer a
    /// directory on disk. A link in its place is no directory, whatever it names.
    ///
    /// Such a path is a directory renamed or removed by an event classified before this
    /// publication held its files: before the first publication, or against an earlier
    /// one. Reading the path finds nothing, so only a scan of the whole workspace drops
    /// the files it held. Work is one ordered-map probe per path, and a disk probe only for
    /// a path this publication holds files below.
    fn holds_files_below_a_gone_path(&self, root: &Path, paths: &BTreeSet<ProjectPath>) -> bool {
        paths.iter().any(|path| {
            self.reads.holds_files_below(path)
                && !std::fs::symlink_metadata(root.join(path.stored_name()))
                    .is_ok_and(|metadata| metadata.is_dir())
        })
    }

    /// Whether one of `paths` is a folder that was closed to the process when this
    /// publication was read, wholly or for files in it, and is open now.
    ///
    /// A folder that opens again reports one event for itself and none for its files, so
    /// only a scan of the whole workspace reads them. A folder that is still closed asks for
    /// none.
    fn names_an_opened_folder(&self, root: &Path, paths: &BTreeSet<ProjectPath>) -> bool {
        paths.iter().any(|path| {
            self.reads.opened_at_or_below(path) && root.join(path.stored_name()).is_dir()
        })
    }
}

/// Progress carried by one local publication while discovery or file preparation remains.
/// Such a publication holds no file: the next one holds every selected file.
#[derive(Clone, Debug)]
pub(crate) struct LocalIndexPreparation {
    pub(crate) total: Option<usize>,
    pub(crate) discovered_paths: Arc<Vec<ProjectPath>>,
    /// The preparation's live counts: files found while discovering, then files
    /// prepared, and the symbols and edges counted so far. They move between publications.
    pub(crate) progress: Arc<rift_index::PreparationProgress>,
}

/// What a status request reads of a running preparation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LiveStatus {
    pub(crate) phase: rift_protocol::lock::IndexPhase,
    pub(crate) files: u64,
    pub(crate) total: Option<u64>,
    pub(crate) rate: Option<progress_rate::RateReading>,
    pub(crate) symbols: Option<u64>,
    pub(crate) edges: Option<u64>,
}

impl LocalIndexPreparation {
    /// The live counts at `now`, added to `sampler`'s rate window.
    ///
    /// Once every selected file is read, the index assembles: the phase reads `assembling`
    /// with no rate or time left, since the count waits for the assembly rather than for
    /// files.
    pub(crate) fn live_status(
        &self,
        sampler: &mut PreparationSampler,
        now: std::time::Instant,
    ) -> LiveStatus {
        use rift_protocol::lock::IndexPhase;
        let files = self.progress.files();
        let rate = sampler.sample(now, self.total.is_none(), files, self.total);
        let phase = match self.total {
            None => IndexPhase::Discovering,
            Some(total) if files >= total => IndexPhase::Assembling,
            Some(_) => IndexPhase::Preparing,
        };
        let wide = |count: usize| u64::try_from(count).unwrap_or(u64::MAX);
        LiveStatus {
            phase,
            files: wide(files),
            total: self.total.map(wide),
            rate: rate.filter(|_| phase == IndexPhase::Preparing),
            symbols: self.progress.symbols(),
            edges: self.progress.edges(),
        }
    }
}

/// Adds accepted language settings and advisory observations to the cached index map.
fn update_map_configuration(
    map: &mut WorkspaceMap,
    reads: &ReadService,
    preparation: Option<&LocalIndexPreparation>,
    configuration: &ConfigurationState,
) {
    map.recommendations.clear();
    let accepted = configuration.accepted.as_ref().ok();
    if let Some(policy) = reads.source_policy() {
        let mut totals: BTreeMap<_, _> = std::mem::take(&mut map.languages)
            .into_iter()
            .map(|language| (language.language.identity_segment(), language))
            .collect();
        let (_, lsp_bindings) = configuration.lsp_runtime_configuration();
        for effective in policy.language_policy().languages() {
            let identity = effective.identity();
            let Ok(language) = Language::from_identity_segment(identity) else {
                continue;
            };
            let counts = totals
                .entry(identity.to_owned())
                .or_insert_with(|| MapLanguage::indexed(language, 0, 0));
            counts.enabled = effective.enabled();
            counts.execution = counts.enabled
                && accepted
                    .and_then(|accepted| accepted.languages.get(identity))
                    .is_some_and(|input| input.execution);
            counts.syntax = effective.has_syntax();
            counts.include = effective
                .include()
                .iter()
                .cloned()
                .map(PathPattern)
                .collect();
            counts.exclude = effective
                .exclude()
                .iter()
                .cloned()
                .map(PathPattern)
                .collect();
            counts.lsp = lsp_bindings.get(identity).map(|key| MapLsp {
                process: key.as_str().to_owned(),
                state: LspState::Stopped,
            });
        }
        map.languages = totals.into_values().collect();
        map.languages
            .sort_by_key(|language| !language.has_indexed_content());
    }
    let Some(accepted) = accepted.filter(|_| preparation.is_none()) else {
        return;
    };
    match reads.workspace_recommendations(accepted) {
        Ok(recommendations) => map.recommendations = recommendations,
        Err(error) => rift_tracing::warn!(
            component = "index",
            operation = "index.recommendations",
            error = %error,
            "language server recommendations unavailable"
        ),
    }
}

/// `index.epoch`: the epoch the index last published and the filesystem epoch it last
/// observed, recorded where each one moves. An observed epoch running ahead of the
/// published one is an index behind the tree.
static INDEX_EPOCH: rift_tracing::Gauge<u64, 1> =
    rift_tracing::Gauge::declare(SCOPE, "index.epoch", "{epoch}", &["index.epoch.kind"]);
/// The `index.epoch.kind` of the epoch a publication installs.
const INDEX_EPOCH_PUBLISHED: &str = "published";
/// The `index.epoch.kind` of the epoch an observation reaches.
const INDEX_EPOCH_OBSERVED: &str = "observed";

/// `index.invalidation.dropped`: observations whose signal the supervisor's invalidation
/// channel refused because it was full, by the `event` route the observation took. The
/// channel holds [`INDEX_INVALIDATIONS_MAX`] signals and the supervisor takes all pending
/// work on the turn one signal starts, so a refused signal loses no work: the count is the
/// observations that joined a turn already announced. No record is written per refusal.
static INDEX_INVALIDATION_DROPPED: rift_tracing::Counter<1> =
    rift_tracing::Counter::declare(SCOPE, "index.invalidation.dropped", "{event}", &["event"]);

/// `watch.events`: native watch events, by `watch.event.kind`, notify's spelling of the
/// event's kind, and `watch.event.route`, the [`WatchImpact`] it took.
static WATCH_EVENTS: rift_tracing::Counter<2> = rift_tracing::Counter::declare(
    SCOPE,
    "watch.events",
    "{event}",
    &["watch.event.kind", "watch.event.route"],
);
/// The `watch.event.route` of an event that cannot change the index.
const WATCH_ROUTE_NONE: &str = "none";
/// The `watch.event.route` of an event naming the visible files it moved.
const WATCH_ROUTE_PATHS: &str = "paths";
/// The `watch.event.route` of an event of a Git control file, noted until the supervisor
/// compares the commits.
const WATCH_ROUTE_GIT: &str = "git";
/// The `watch.event.route` of an event that asks for every visible file to be read again.
const WATCH_ROUTE_WHOLE_WORKSPACE: &str = "whole_workspace";

/// `index.rebuilds`: rebuilds by `index.rebuild.trigger`, and by `error.type` for one that
/// ended without an outcome: the failure's registered identity, or `cancelled`.
static INDEX_REBUILDS: rift_tracing::Counter<2> = rift_tracing::Counter::declare(
    SCOPE,
    "index.rebuilds",
    "{rebuild}",
    &["index.rebuild.trigger", "error.type"],
);
/// The `index.rebuild.trigger` of the preparation a server runs once as it starts.
const REBUILD_TRIGGER_STARTUP: &str = "startup";
/// The `index.rebuild.trigger` of a rebuild that reads the paths its observation names.
const REBUILD_TRIGGER_FILESYSTEM: &str = "filesystem";
/// The `index.rebuild.trigger` of a rebuild that reads every visible file again.
const REBUILD_TRIGGER_RESCAN: &str = "rescan";
/// The `error.type` of a rebuild the supervisor's cancellation ended.
const REBUILD_CANCELLED: &str = "cancelled";

/// Counts one rebuild `trigger` started into `index.rebuilds`, under `error_type`: empty
/// for a rebuild that reached an outcome.
fn count_rebuild(trigger: &'static str, error_type: &'static str) {
    INDEX_REBUILDS.labeled([trigger, error_type]).add(1);
}

/// The `error.type` of a rebuild that ended with `result`.
fn rebuild_error_type(result: &Result<RebuildOutcome, RiftError>) -> &'static str {
    match result {
        Ok(RebuildOutcome::Cancelled) => REBUILD_CANCELLED,
        Ok(_) => "",
        Err(error) => error.slug().as_str(),
    }
}

/// The lock a write of the published snapshot, [`IndexState`], is recorded under.
pub(crate) const PUBLISHED_SNAPSHOT_LOCK: &str = "index.snapshot";

/// Takes the published snapshot's write lock on a blocking thread, recorded as the lock
/// [`PUBLISHED_SNAPSHOT_LOCK`]: the wait for its readers to leave and the time the write
/// stays held. The held write stays in the table of operations in flight until the guard
/// drops. Tokio's `RwLock` is write-preferring, so every read that arrives meanwhile waits
/// for that guard.
fn write_published(
    published: &RwLock<IndexState>,
) -> rift_tracing::Held<tokio::sync::RwLockWriteGuard<'_, IndexState>> {
    let Ok(state) = rift_tracing::lock(PUBLISHED_SNAPSHOT_LOCK)
        .try_acquire(|| Ok::<_, std::convert::Infallible>(published.blocking_write()));
    state
}

/// One writer's hold on the publication; see [`enter_publication`].
struct PublicationEntry<'entry, Answer> {
    state: rift_tracing::Held<tokio::sync::RwLockWriteGuard<'entry, IndexState>>,
    pending: std::sync::MutexGuard<'entry, PendingWork>,
    writer: std::sync::MutexGuard<'entry, ()>,
    observed_epoch: u64,
    answer: Answer,
}

/// Compare before taking any publication lock. A waiting worker can run
/// another writer. Only the supervisor compares candidates, one at a time.
/// Later saves keep their own epoch, pending paths and wake.
fn enter_publication<'entry, Answer>(
    validation: &'entry IndexValidation,
    published: &'entry RwLock<IndexState>,
    compare: impl FnOnce(&PendingWork, u64) -> Result<Option<Answer>, RiftError>,
) -> PublicationEntry<'entry, Option<Answer>> {
    let (work, epoch) = {
        let mut pending = validation.locked_pending();
        let work = pending.clone();
        let epoch = validation.observed_epoch();
        pending.comparing_epoch = Some(epoch);
        (work, epoch)
    };
    let answer = compare(&work, epoch);
    #[cfg(test)]
    if let Some(edit) = validation.edit_during_comparison.get() {
        edit(validation);
    }
    let writer = validation.locked_writer();
    let mut pending = validation.locked_pending();
    let valid = pending.comparing_epoch.take() == Some(epoch);
    let mut entry = take_snapshot(validation, published, writer, pending, None);
    if valid {
        match answer {
            Ok(answer) => entry.answer = answer,
            Err(error) => {
                // A failed comparison answers only the observation it checked.
                if !validation.cancellation.is_cancelled()
                    && entry
                        .state
                        .record_failure(epoch, entry.observed_epoch, error)
                {
                    validation.changed.notify_waiters();
                }
            }
        }
    }
    entry
}

/// If the first gap arrived during comparison, compare once more with the
/// full scan pending. Further gaps then only advance discovery. No writer
/// or publication lock is held while checking the inclusion rules.
fn compare_publication<'entry, Answer>(
    validation: &'entry IndexValidation,
    published: &'entry RwLock<IndexState>,
    compare: impl Fn(&PendingWork, u64) -> Result<Option<Answer>, RiftError>,
) -> PublicationEntry<'entry, Option<Answer>> {
    let mut compared_gap = false;
    let entry = enter_publication(validation, published, |pending, epoch| {
        compared_gap = pending.has_gap();
        compare(pending, epoch)
    });
    if !compared_gap && entry.pending.has_gap() && entry.answer.is_none() {
        drop(entry);
        return enter_publication(validation, published, compare);
    }
    entry
}

/// A writer with no candidate to compare takes both locks directly.
fn lock_publication<'entry>(
    validation: &'entry IndexValidation,
    published: &'entry RwLock<IndexState>,
) -> PublicationEntry<'entry, ()> {
    let writer = validation.locked_writer();
    take_snapshot(
        validation,
        published,
        writer,
        validation.locked_pending(),
        (),
    )
}

/// Wait for readers without holding the pending work. Observations during the
/// wait stay owed under a later epoch. Keep the writer so the watcher classifies
/// events against the new publication and no other writer gets ahead of it.
fn take_snapshot<'entry, Answer>(
    validation: &'entry IndexValidation,
    published: &'entry RwLock<IndexState>,
    writer: std::sync::MutexGuard<'entry, ()>,
    pending: std::sync::MutexGuard<'entry, PendingWork>,
    answer: Answer,
) -> PublicationEntry<'entry, Answer> {
    let free = rift_tracing::lock(PUBLISHED_SNAPSHOT_LOCK).try_acquire(|| published.try_write());
    let (state, pending) = if let Ok(state) = free {
        (state, pending)
    } else {
        drop(pending);
        let state = write_published(published);
        (state, validation.locked_pending())
    };
    PublicationEntry {
        state,
        pending,
        writer,
        observed_epoch: validation.observed_epoch(),
        answer,
    }
}

/// Takes the published snapshot's read lock, recorded as the lock
/// [`PUBLISHED_SNAPSHOT_LOCK`] in shared mode: a read that waits behind a held or queued
/// write records that wait and the time the read stays held.
///
/// # Cancel safety
///
/// As cancel-safe as `RwLock::read`: dropping the future gives up its place in the queue.
pub(crate) async fn read_published(
    published: &RwLock<IndexState>,
) -> rift_tracing::Held<tokio::sync::RwLockReadGuard<'_, IndexState>> {
    rift_tracing::lock(PUBLISHED_SNAPSHOT_LOCK)
        .shared()
        .acquire(published.read())
        .await
}

/// Published workspace plus failure for latest observed epoch.
#[derive(Debug)]
pub(crate) struct IndexState {
    pub(crate) current: Arc<PublishedWorkspace>,
    pub(crate) failure: Option<(u64, Arc<RiftError>)>,
}

impl IndexState {
    /// Retains a source file-count or byte refusal until its input changes.
    fn retains_source_limit_failure(&self, observed_epoch: u64) -> bool {
        self.failure.as_ref().is_some_and(|(epoch, error)| {
            *epoch == observed_epoch
                && matches!(error.slug(), slug if slug == errors::index::workspace_too_many_files::SLUG
                    || slug == errors::index::workspace_workspace_too_large::SLUG)
        })
    }

    /// Clones one validated publication and its latest failure.
    pub(crate) fn snapshot(&self) -> (Arc<PublishedWorkspace>, Option<(u64, Arc<RiftError>)>) {
        (Arc::clone(&self.current), self.failure.clone())
    }

    /// Publishes candidate only while its observation remains current.
    pub(crate) fn publish(
        &mut self,
        candidate: Arc<PublishedWorkspace>,
        observed_epoch: u64,
    ) -> bool {
        if candidate.epoch != observed_epoch {
            return false;
        }
        INDEX_EPOCH
            .labeled_value([INDEX_EPOCH_PUBLISHED], candidate.epoch)
            .record();
        self.current = candidate;
        self.failure = None;
        true
    }

    /// Replaces the current publication with `with_context`, the same index at the same
    /// epoch with its dependency context read; it observes no file.
    ///
    /// A recorded failure stays: the rebuild it names failed past that epoch, and
    /// `with_context` answers that rebuild's observations no more than the publication it
    /// replaces.
    pub(crate) fn publish_dependency_context(
        &mut self,
        with_context: Arc<PublishedWorkspace>,
    ) -> bool {
        if with_context.epoch != self.current.epoch {
            return false;
        }
        self.current = with_context;
        true
    }

    /// Records failure only while its observation remains current.
    pub(crate) fn record_failure(
        &mut self,
        epoch: u64,
        observed_epoch: u64,
        error: RiftError,
    ) -> bool {
        if epoch != observed_epoch {
            return false;
        }
        self.failure = Some((epoch, Arc::new(error)));
        true
    }
}

/// The rebuilds reads asked for and are owed.
///
/// Asking for the whole workspace supersedes the capture that runs. Were each read to ask,
/// the reads that wait for a whole capture would restart it until they gave up.
#[derive(Debug, Default)]
struct ReadAsks {
    /// The last ask, for a request that captures again and every other read of its tree.
    last: Option<ReadAsk>,
    /// The epoch of the last ask for the whole workspace. While its rebuild is owed, a read
    /// that found another tree names the paths it found, which stops no capture.
    whole_epoch: Option<u64>,
}

/// The rebuild a read asked for: the tree and the configuration it captured ahead of the
/// publication, and the epoch of its observation. Its capture is bounded as every
/// request-time capture is.
#[derive(Debug)]
struct ReadAsk {
    epoch: u64,
    names_reach: bool,
    capture: TreeCapture,
    configuration: ConfigurationFileState,
}

impl ReadAsks {
    /// The epoch of the last ask, when it was made after the same capture and the publication
    /// at `published_epoch` predates it.
    fn owed(
        &self,
        published_epoch: u64,
        capture: &TreeCapture,
        configuration: &ConfigurationFileState,
    ) -> Option<(u64, bool)> {
        self.last
            .as_ref()
            .filter(|ask| {
                published_epoch < ask.epoch
                    && ask.capture == *capture
                    && ask.configuration == *configuration
            })
            .map(|ask| (ask.epoch, ask.names_reach))
    }

    /// Whether the publication at `published_epoch` predates an ask for the whole workspace.
    fn owes_whole(&self, published_epoch: u64) -> bool {
        self.whole_epoch
            .is_some_and(|asked| published_epoch < asked)
    }
}

/// How long reads wait for the files a Git command writes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum GitWrites {
    /// The index holds no part of a checkout, so no read waits.
    #[default]
    Over,
    /// Reads wait until this time, also when the rebuild of the files takes longer.
    Until(Instant),
    /// Reads wait until the supervisor finds the command at its end.
    Checkout,
}

/// Filesystem observation and supervisor ownership shared with handlers.
#[derive(Debug)]
pub(crate) struct IndexValidation {
    pub(crate) observed_epoch: Arc<AtomicU64>,
    /// Selection generation. Every gap advances it, even when two gaps share a scan.
    discovery_epoch: AtomicU64,
    pub(crate) commit_policy: Arc<AtomicU64>,
    pub(crate) commit_snapshots: Arc<crate::server::CommitSnapshots>,
    pub(crate) commit_task: SyncMutex<Option<JoinHandle<()>>>,
    pub(crate) watch_failed: Arc<AtomicBool>,
    pub(crate) invalidations: mpsc::Sender<()>,
    pub(crate) changed: Arc<Notify>,
    #[cfg(test)]
    pub(crate) waiting_for_context: Notify,
    read_capture: Notify,
    /// Latest epoch no publication answers yet: that of a capture superseded while it ran
    /// or at publication, or the observed epoch a publication landed behind. A publication at or
    /// beyond this epoch makes the recorded movement obsolete.
    superseded_epoch: AtomicU64,
    /// Whether a question about this worktree arrived, once one did.
    questioned: AtomicBool,
    /// How long reads wait for the files a Git command writes while it holds its index lock;
    /// see [`Self::git_ended`].
    git_writes: SyncMutex<GitWrites>,
    read_asks: SyncMutex<ReadAsks>,
    /// The publication linearization point, holding the work the next rebuild owes.
    /// Observation and publication both take it, so a path observed between a rebuild's
    /// capture and its publication cannot be lost.
    pub(crate) publication_lane: SyncMutex<PendingWork>,
    /// Keeps writers in turn and orders the watch's final check with publication.
    /// See [`enter_publication`]. Entered before the
    /// publication lane, by a writer on a blocking thread and by the watch on its own.
    publication_writer: SyncMutex<()>,
    #[cfg(test)]
    edit_during_comparison: OnceLock<fn(&Self)>,
    #[cfg(test)]
    check_context_locks: OnceLock<fn(&Self)>,
    /// The epoch assigned by the native watcher to a path a test is waiting for.
    #[cfg(test)]
    watched_path: OnceLock<(ProjectPath, mpsc::Sender<u64>)>,
    /// Signals the claim before a commit gives way to a build outside the pool.
    #[cfg(test)]
    watched_preparation: OnceLock<(String, Notify)>,
    paths_max: usize,
    /// Whether this validation serves reads. A one-shot sync serves none: it prepares no
    /// read and starts no dependency context read, whose probes nothing would wait for.
    pub(crate) serves_reads: bool,
    initial_preparation: SyncMutex<Option<WorkspaceIndexPreparation>>,
    /// Configuration edits and queued maintenance retain the admitted stores.
    pub(crate) workspace: OnceLock<Arc<crate::storage::WorkspaceIdentity>>,

    /// The current publication as event classification sees it: the inclusion policy
    /// the index was built under, and the index itself for what it holds. Absent before
    /// the first publication, when an event names its path by its spelling below the root
    /// and the startup candidate's own policy decides what that path holds.
    pub(crate) published: SyncRwLock<Option<Arc<PublishedWorkspace>>>,
    pub(crate) cancellation: CancellationToken,
    pub(crate) task: AsyncMutex<Option<JoinHandle<()>>>,
    /// Whether the index supervisor is still running.
    ///
    /// The supervisor is the only writer of published snapshots. If it ends -
    /// cancelled, or unwound by a panic in a rebuild - the observed epoch keeps
    /// advancing with every filesystem event and nothing ever publishes again,
    /// so every read waits its whole readiness budget and refuses. The flag
    /// makes that a named refusal on the first request rather than a timeout on
    /// every one.
    pub(crate) supervisor_running: Arc<AtomicBool>,
    /// Whether a dependency context read started by
    /// [`start_dependency_context_read`] is under way.
    dependency_context_read: Arc<AtomicBool>,
    /// The task of the last dependency context read started, which a shutdown joins
    /// after the supervisor so that a probe it runs is killed before the server stops.
    dependency_context_task: SyncMutex<Option<JoinHandle<()>>>,
    map_task: SyncMutex<Option<JoinHandle<()>>>,
    pub(crate) comparisons: tokio_util::task::TaskTracker,
    /// The payload of the panic that ended the index supervisor, when one did.
    pub(crate) supervisor_panic: OnceLock<String>,
    /// The engine hold each publication hands its changed files to, set once the server
    /// holds one. Absent in a test that builds no server.
    engines: std::sync::OnceLock<Arc<EngineHold>>,
    /// Fired when the watcher reports the workspace's `rift.toml`, for the server that
    /// follows that file. Absent for a worktree whose `rift.toml` no server reads.
    configuration_edits: std::sync::OnceLock<Arc<Notify>>,
    /// The `[server]` values in force of the server that holds this workspace. Absent in a
    /// test that builds no server: the workspace's own table applies then.
    server_settings: std::sync::OnceLock<ServerSettings>,
    /// Fired when [`Self::server_settings`] is set.
    server_settings_fed: Notify,
    /// A full comparison is due when the watch starts or reports a gap.
    /// A notice during a comparison asks for another one after it ends.
    check_requested: Notify,
    /// The server's retained views, notified when a workspace publication becomes current.
    local_views: std::sync::OnceLock<Arc<std::sync::OnceLock<rift_server::LocalSymbolViews>>>,
    retrieval_views: std::sync::OnceLock<Arc<rift_server::LocalSymbolViews>>,
    /// The watch failures recorded since the last report of their repeats.
    watch_failures: SyncMutex<WatchFailures>,
    /// The rate window over the current preparation's live file count.
    pub(crate) preparation_rate: SyncMutex<PreparationSampler>,
    /// The newest publication the main checkout offered this linked worktree as its base, for
    /// a new `HEAD`. A whole capture is laid over it. It leaves once the worktree was found
    /// far from it, or took a base.
    rebase_target: SyncMutex<Option<rift_index::WorkspaceBase>>,
    /// The base the next build of this checkout lies over in place of the one its
    /// publication does.
    next_base: SyncMutex<Option<NextBase>>,
    /// What Git commands left to compare, and the commit compared last.
    git_position: SyncMutex<git_position::GitPosition>,
}

/// Owned shutdown handle for the workspace index supervisor.
#[derive(Debug, Clone)]
pub(crate) struct IndexSupervisor {
    pub(crate) validation: Arc<IndexValidation>,
}

/// Rebuild dependencies owned by index supervisor task.
pub(crate) struct IndexSupervisorContext {
    pub(crate) root: PathBuf,
    pub(crate) limits: WorkspaceIndexLimits,
    pub(crate) published: Arc<RwLock<IndexState>>,
    pub(crate) validation: Arc<IndexValidation>,
    pub(crate) lanes: WorkerLanes,
    /// The workspace's population lane. A served workspace always has one; a supervisor
    /// that runs no population passes none.
    pub(crate) population: Option<PopulationLane>,
    /// The workspace's lexical lane, handed each published candidate's write. A served
    /// workspace always has one; a one-shot sync clears it, as it commits the lexical
    /// rows itself.
    pub(crate) lexical: Option<LexicalLane>,
    /// Reads the dependency context of the complete selected set, after the complete
    /// publication; see [`publish_dependency_context_after`].
    pub(crate) context_reader: DependencyContextReader,
    /// The other checkouts of the same repository this process serves. A process that
    /// serves one workspace passes none.
    pub(crate) peers: Option<crate::peers::PeerIndexes>,
}

impl IndexSupervisorContext {
    /// Registers the whole build of this workspace with the process's collection gate, at
    /// the priority its root collects at, or asked when a read or a sync waits on it.
    pub(crate) fn collection_build(&self) -> CollectionBuild {
        let gate = &self.lanes.gate;
        gate.build(&self.root, gate.whole_build_priority(&self.root))
    }

    /// Waits for one turn of a single-batch build of this workspace, or answers none once
    /// the supervisor is cancelled.
    pub(crate) async fn collection_turn(&self) -> Option<CollectionTurn> {
        let gate = &self.lanes.gate;
        gate.turn(
            &self.root,
            gate.priority(&self.root),
            &self.validation.cancellation,
        )
        .await
    }

    /// As [`Self::collection_turn`], for a rebuild on `turn`.
    async fn rebuild_turn(&self, turn: RebuildTurn) -> Option<CollectionTurn> {
        match turn {
            RebuildTurn::Whole | RebuildTurn::Compared => self.collection_turn().await,
            RebuildTurn::Edit => {
                let gate = &self.lanes.gate;
                gate.edit_turn(
                    &self.root,
                    gate.priority(&self.root),
                    &self.validation.cancellation,
                )
                .await
            }
            RebuildTurn::Comparison => {
                let gate = &self.lanes.gate;
                gate.comparison_turn(
                    &self.root,
                    gate.priority(&self.root),
                    &self.validation.cancellation,
                )
                .await
            }
        }
    }

    /// The part of this context a background check needs. It holds no lane a publication
    /// feeds, so a check that ends after the supervisor keeps none of them open.
    fn for_check(&self) -> Self {
        Self {
            root: self.root.clone(),
            limits: self.limits,
            published: Arc::clone(&self.published),
            validation: Arc::clone(&self.validation),
            lanes: self.lanes.clone(),
            population: None,
            lexical: None,
            context_reader: Arc::clone(&self.context_reader),
            peers: None,
        }
    }
}

/// Reads one workspace's dependency context under a compiled source policy and the
/// accepted `[dependencies]` table, observing the cancellation check it is handed.
pub(crate) type DependencyContextReader = Arc<
    dyn Fn(
            &Path,
            &WorkspaceSourcePolicy,
            &ReadService,
            &(dyn Fn() -> bool + Sync),
        ) -> Result<DependencyContext, RiftError>
        + Send
        + Sync,
>;

/// The reader a served workspace prepares with: the manifests, lockfiles and version
/// probes of the workspace itself.
pub(crate) fn workspace_context_reader() -> DependencyContextReader {
    Arc::new(ReadService::dependency_context_for_policy)
}

/// The last acceptance of the workspace's `rift.toml`, kept with the file
/// state it was read from so an edited file is re-accepted on the next
/// request and an unchanged one is not re-parsed per call.
#[derive(Debug, Clone)]
pub(crate) struct ConfigurationState {
    /// Set when attaching a checkout to a server or an offline command.
    /// The accepted file still describes what would apply after a restart.
    pub(crate) startup_memory: Option<u64>,
    pub(crate) path_rules: Arc<rift_index::WorkspacePathRules>,
    pub(crate) accepted: Result<WorkspaceConfiguration, Arc<RiftError>>,
    pub(crate) file_state: ConfigurationFileState,
}

impl ConfigurationState {
    /// Accepts the workspace's current `rift.toml`.
    pub(crate) fn accept(root: &Path) -> Self {
        let file_state = configuration_file_state(root);
        Self {
            startup_memory: None,
            path_rules: Arc::default(),
            accepted: load_configuration(root).map_err(Arc::new),
            file_state,
        }
    }

    /// Accept edits without changing the budget that the workers started with.
    pub(crate) fn reload(&self, root: &Path) -> Self {
        Self {
            startup_memory: self.startup_memory,
            path_rules: Arc::clone(&self.path_rules),
            ..Self::accept(root)
        }
    }

    /// The worker budget, or the configured budget before startup.
    pub(crate) fn index_memory(&self) -> u64 {
        self.startup_memory.unwrap_or_else(|| {
            self.accepted.as_ref().map_or(
                rift_protocol::configuration::SERVER_MEMORY_DEFAULT,
                |configuration| configuration.server.limits.memory.bytes(),
            )
        })
    }

    /// An offline build can start its own workers for a linked checkout.
    pub(crate) fn worker_configuration(&self) -> ServerConfiguration {
        let mut server = self.server_configuration();
        if let Some(bytes) = self.startup_memory {
            server.limits.memory = rift_protocol::configuration::ByteSize::from_bytes(bytes);
        }
        server
    }

    /// Returns the accepted configuration or its registered tool failure.
    pub(crate) fn accepted_for_tool(
        &self,
        phase: wire::ErrorPhase,
    ) -> Result<WorkspaceConfiguration, crate::output::ToolFailure> {
        match &self.accepted {
            Ok(configuration) => Ok(configuration.clone()),
            Err(error) => error.mcp().tool_failure(phase).fail(),
        }
    }

    /// Whether the last acceptance of `rift.toml` succeeded.
    ///
    /// Every table accessor below answers the shipped default while it did not, so a
    /// caller that must tell "the operator asked for this" from "nobody could read what
    /// the operator asked for" reads this first.
    pub(crate) const fn is_accepted(&self) -> bool {
        self.accepted.is_ok()
    }

    /// The `[server]` table from the last acceptance, or the default table
    /// while `rift.toml` is invalid.
    pub(crate) fn server_configuration(&self) -> ServerConfiguration {
        self.accepted
            .as_ref()
            .map(|configuration| configuration.server.clone())
            .unwrap_or_default()
    }

    /// The values of the [`SERVER_START_PROPERTIES`](crate::repository::SERVER_START_PROPERTIES)
    /// in the last acceptance, in that order, or `None` while `rift.toml` is invalid. A
    /// property the configuration leaves out reads as `null`.
    pub(crate) fn server_start_settings(&self) -> Option<Vec<serde_json::Value>> {
        let configuration = serde_json::to_value(self.accepted.as_ref().ok()?).ok()?;
        Some(
            crate::repository::SERVER_START_PROPERTIES
                .iter()
                .map(|keys| {
                    keys.iter()
                        .try_fold(&configuration, |value, key| value.get(key))
                        .cloned()
                        .unwrap_or(serde_json::Value::Null)
                })
                .collect(),
        )
    }

    /// The `[global]` table from the last acceptance, or the default table while
    /// `rift.toml` is invalid or absent.
    pub(crate) fn global_configuration(&self) -> GlobalConfiguration {
        self.accepted
            .as_ref()
            .map(|configuration| configuration.global.clone())
            .unwrap_or_default()
    }

    /// The `[source]` table from the last acceptance, or the default table while
    /// `rift.toml` is invalid.
    pub(crate) fn source_configuration(&self) -> SourceConfiguration {
        self.accepted
            .as_ref()
            .map(|configuration| configuration.source.clone())
            .unwrap_or_default()
    }

    /// A change to the memory budget affects stored rows only when a different
    /// number of declarations fits in one file.
    fn declaration_limit(&self) -> u64 {
        WorkspaceIndexLimits::declarations_for_memory(self.index_memory())
    }

    /// Applies accepted source, syntax, and read collection bounds to the index.
    pub(crate) fn index_limits(
        &self,
        base: WorkspaceIndexLimits,
    ) -> Result<WorkspaceIndexLimits, RiftError> {
        let source = self.source_configuration();
        let files_max = usize::try_from(source.files).unwrap_or(usize::MAX);
        let workspace_bytes_max =
            usize::try_from(source.workspace_size.bytes()).unwrap_or(usize::MAX);
        let directory_depth_max = usize::try_from(source.directory_depth).unwrap_or(usize::MAX);
        let syntax = self.syntax_configuration();
        let collection = self
            .accepted
            .as_ref()
            .map(|config| config.dependencies.collection)
            .unwrap_or_default();
        base.with_server_memory(self.index_memory())
            .with_record_size(collection.record_size)
            .with_workspace_bounds(files_max, workspace_bytes_max)
            .and_then(|limits| limits.with_read_bounds(directory_depth_max))
            .and_then(|limits| limits.with_syntax_configuration(&syntax))
    }

    /// Whether a comparison with a commit is answered: `rift.toml` is valid and
    /// `[providers.history]` enabled.
    fn compares_commits(&self) -> bool {
        self.accepted
            .as_ref()
            .is_ok_and(|configuration| configuration.providers.history.enabled)
    }

    /// The `[source]` policy from the last acceptance, or the default policy
    /// while `rift.toml` is invalid.
    pub(crate) fn source_visibility(&self) -> SourceVisibility {
        self.accepted.as_ref().map_or_else(
            |_| SourceVisibility::default(),
            |configuration| SourceVisibility::from(&configuration.source),
        )
    }

    /// The `[search.text]` inclusion and `[documentation]` table from the last acceptance, or
    /// the defaults while `rift.toml` is invalid.
    pub(crate) fn text_inclusion(&self) -> TextFileInclusion {
        self.accepted
            .as_ref()
            .map_or_else(|_| TextFileInclusion::default(), TextFileInclusion::from)
    }

    /// Effective language file entries from the last acceptance.
    pub(crate) fn language_file_selections(&self) -> LanguageFileSelections {
        self.accepted.as_ref().map_or_else(
            |_| LanguageFileSelections::default(),
            LanguageFileSelections::from,
        )
    }

    /// Whether the new file changes only the selection of documentation pages.
    pub(crate) fn only_documentation_changed(&self, other: &Self) -> bool {
        let (Ok(before), Ok(after)) = (&self.accepted, &other.accepted) else {
            return false;
        };
        if before.documentation == after.documentation {
            return false;
        }
        let mut updated = before.clone();
        updated.documentation.clone_from(&after.documentation);
        updated == *after
    }

    /// Whether index-owned configuration differs from another acceptance.
    ///
    /// The `[dependencies]` table counts as index-owned: the read service reads its
    /// dependency context under the table's packages and resolution policy.
    ///
    /// `[providers.syntax]` counts too: its bounds decide which declarations a file's parse
    /// keeps, so a publication built under other bounds holds other units. The
    /// `[documentation]` table rides the text inclusion: it decides which text files the
    /// index collects as documentation.
    fn index_configuration_differs(&self, other: &Self) -> bool {
        self.source_configuration() != other.source_configuration()
            || self.text_inclusion() != other.text_inclusion()
            || self.language_file_selections() != other.language_file_selections()
            || self.dependencies_configuration() != other.dependencies_configuration()
            || self.syntax_configuration() != other.syntax_configuration()
            || self.declaration_limit() != other.declaration_limit()
    }

    /// Whether `other` derives other facts from the bytes of a file both include, or reads
    /// it as another language.
    ///
    /// The `[source]` table decides which files are read, and `[dependencies]` which packages
    /// the dependency context names. Neither changes what an included file holds.
    fn file_facts_differ(&self, other: &Self) -> bool {
        !self.text_inclusion().same_text(&other.text_inclusion())
            || self.language_file_selections() != other.language_file_selections()
            || self.syntax_configuration() != other.syntax_configuration()
            || self.declaration_limit() != other.declaration_limit()
    }

    /// Settings that decide the contents of a stored row, including the number
    /// of declarations that fit in a file. The `[source]` table selects files
    /// without changing their rows. An invalid `rift.toml` uses the defaults.
    pub(crate) fn index_configuration(&self) -> serde_json::Value {
        let defaults = WorkspaceConfiguration::default();
        let configuration = self.accepted.as_ref().unwrap_or(&defaults);
        serde_json::json!({
            "text": configuration.search.text,
            "documentation": configuration.documentation,
            "lexical": configuration.search.lexical,
            "languages": configuration.languages,
            "syntax": configuration.providers.syntax,
            "declarations_max": self.declaration_limit(),
        })
    }

    /// The `[providers.syntax]` bounds from the last acceptance, or the defaults while
    /// `rift.toml` is invalid.
    fn syntax_configuration(&self) -> SyntaxConfiguration {
        self.accepted
            .as_ref()
            .map(|configuration| configuration.providers.syntax.clone())
            .unwrap_or_default()
    }

    /// The `[providers.history]` table from the last acceptance, or the
    /// default table while `rift.toml` is invalid.
    pub(crate) fn history_configuration(&self) -> HistoryConfiguration {
        self.accepted
            .as_ref()
            .map(|configuration| configuration.providers.history.clone())
            .unwrap_or_default()
    }

    /// How many revisions `[providers.history]` keeps of the default branch.
    pub(crate) fn revisions_max(&self) -> usize {
        usize::try_from(self.history_configuration().max_revisions).unwrap_or(usize::MAX)
    }

    /// The `[dependencies]` table from the last acceptance, or the default table
    /// while `rift.toml` is invalid.
    pub(crate) fn dependencies_configuration(&self) -> DependenciesConfiguration {
        self.accepted
            .as_ref()
            .map(|configuration| configuration.dependencies.clone())
            .unwrap_or_default()
    }

    /// The `[search]` table from the last acceptance, or the default table
    /// while `rift.toml` is invalid.
    pub(crate) fn search_configuration(&self) -> SearchConfiguration {
        self.accepted
            .as_ref()
            .map(|configuration| configuration.search.clone())
            .unwrap_or_default()
    }

    /// The `[logs]` table from the last acceptance, or the default table while
    /// `rift.toml` is invalid. A `rift server logs` read is answered under this
    /// table exactly when the file the read is meant to explain is the one that
    /// failed acceptance, so the default has to serve that case.
    pub(crate) fn logs_configuration(&self) -> LogsConfiguration {
        self.accepted
            .as_ref()
            .map(|configuration| configuration.logs.clone())
            .unwrap_or_default()
    }
}

/// Captured stat identity of the configuration policy source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ConfigurationFileState {
    /// There is no configuration file. Defaults apply.
    Missing,
    /// The file could not be opened or is not a regular file.
    Unreadable,
    /// The selected readable file and its captured stat.
    Captured {
        path: PathBuf,
        stat: rift_protocol::file_identity::FileStat,
    },
}

/// The current `rift.toml` file state. Acceptance reads bytes only when this state changes.
pub(crate) fn configuration_file_state(root: &Path) -> ConfigurationFileState {
    let path = rift_server::configuration_file(root);
    let metadata = match rift_server::open_configuration_file(&path) {
        Ok((_, metadata)) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return ConfigurationFileState::Missing;
        }
        Err(_) => return ConfigurationFileState::Unreadable,
    };
    ConfigurationFileState::Captured {
        path,
        stat: rift_protocol::file_identity::FileStat::of(&metadata),
    }
}

impl ConfigurationFileState {
    pub(crate) fn stat(&self) -> Option<rift_protocol::file_identity::FileStat> {
        match self {
            Self::Captured { stat, .. } => Some(*stat),
            Self::Missing | Self::Unreadable => None,
        }
    }

    /// Whether the file exists and holds at least one byte.
    pub(crate) fn holds_text(&self) -> bool {
        matches!(self, Self::Captured { stat, .. } if stat.length > 0)
    }
}

impl IndexValidation {
    /// The next read can capture the tree again and reload immutable Git bytes.
    pub(crate) fn release_read_cache(&self) {
        if let Some(current) = self.current_publication() {
            drop(current.take_prepared_read_capture());
            current
                .reads
                .workspace_index()
                .content_cache()
                .clear_objects();
        }
    }

    pub(crate) fn release_answer(&self) -> bool {
        self.local_views
            .get()
            .and_then(|views| views.get())
            .is_some_and(rift_server::LocalSymbolViews::release_oldest)
            || self
                .retrieval_views
                .get()
                .is_some_and(|views| views.release_oldest())
            || self
                .current_publication()
                .as_ref()
                .is_some_and(|published| published.engine_inventory.release_target())
            || self.commit_snapshots.release_ready()
    }

    pub(crate) async fn stop_idle_engines(&self) {
        if let Some(engines) = self.engines.get() {
            engines.shutdown_idle().await;
        }
    }

    /// Creates one bounded invalidation stream and its receiver.
    pub(crate) fn new(paths_max: usize) -> (Arc<Self>, mpsc::Receiver<()>) {
        Self::with_read_preparation(paths_max, true)
    }

    pub(crate) fn new_for_sync(paths_max: usize) -> (Arc<Self>, mpsc::Receiver<()>) {
        Self::with_read_preparation(paths_max, false)
    }

    fn with_read_preparation(
        paths_max: usize,
        serves_reads: bool,
    ) -> (Arc<Self>, mpsc::Receiver<()>) {
        let (invalidations, receiver) = mpsc::channel(INDEX_INVALIDATIONS_MAX);
        (
            Arc::new(Self {
                observed_epoch: Arc::new(AtomicU64::new(0)),
                discovery_epoch: AtomicU64::new(0),
                commit_policy: Arc::default(),
                commit_snapshots: Arc::default(),
                commit_task: SyncMutex::default(),
                watch_failed: Arc::new(AtomicBool::new(false)),
                supervisor_running: Arc::new(AtomicBool::new(true)),
                dependency_context_read: Arc::default(),
                dependency_context_task: SyncMutex::new(None),
                map_task: SyncMutex::new(None),
                comparisons: tokio_util::task::TaskTracker::new(),
                supervisor_panic: OnceLock::new(),
                invalidations,
                changed: Arc::new(Notify::new()),
                #[cfg(test)]
                waiting_for_context: Notify::new(),
                read_capture: Notify::new(),
                superseded_epoch: AtomicU64::new(0),
                questioned: AtomicBool::new(false),
                git_writes: SyncMutex::default(),
                read_asks: SyncMutex::default(),
                publication_lane: SyncMutex::new(PendingWork::default()),
                publication_writer: SyncMutex::default(),
                #[cfg(test)]
                edit_during_comparison: OnceLock::new(),
                #[cfg(test)]
                check_context_locks: OnceLock::new(),
                #[cfg(test)]
                watched_path: OnceLock::new(),
                #[cfg(test)]
                watched_preparation: OnceLock::new(),
                paths_max,
                serves_reads,
                initial_preparation: SyncMutex::new(None),
                workspace: OnceLock::new(),
                published: SyncRwLock::new(None),
                cancellation: CancellationToken::new(),
                task: AsyncMutex::new(None),
                engines: std::sync::OnceLock::new(),
                configuration_edits: std::sync::OnceLock::new(),
                server_settings: std::sync::OnceLock::new(),
                server_settings_fed: Notify::new(),
                check_requested: Notify::new(),
                local_views: std::sync::OnceLock::new(),
                retrieval_views: std::sync::OnceLock::new(),
                watch_failures: SyncMutex::new(WatchFailures::default()),
                preparation_rate: SyncMutex::new(PreparationSampler::default()),
                rebase_target: SyncMutex::new(None),
                next_base: SyncMutex::new(None),
                git_position: SyncMutex::default(),
            }),
            receiver,
        )
    }

    /// Gives the supervisor the one preparation created for this workspace.
    pub(crate) fn prepare_initial(&self, preparation: WorkspaceIndexPreparation) {
        *self
            .initial_preparation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(preparation);
    }

    /// Takes the initial preparation once, transferring its retained file state to supervisor.
    fn take_initial_preparation(&self) -> Option<WorkspaceIndexPreparation> {
        self.initial_preparation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    /// Hands every later publication's changed files to `engines`.
    ///
    /// The server builds one hold for its one validation, so the first hold handed here
    /// is the one fed, and a second is ignored.
    pub(crate) fn feed_engines(&self, engines: Arc<EngineHold>) {
        let _first_hold_stays = self.engines.set(engines);
    }

    /// Fires `moved` for each event of the workspace's `rift.toml`; the first signal stays.
    pub(crate) fn feed_configuration_edits(&self, moved: Arc<Notify>) {
        let _first_signal_stays = self.configuration_edits.set(moved);
    }

    /// Runs the workspace under `settings`, the values of the server that holds it; the first
    /// ones stay.
    pub(crate) fn feed_server_settings(&self, settings: ServerSettings) {
        let _first_settings_stay = self.server_settings.set(settings);
        self.server_settings_fed.notify_one();
    }

    /// The `[server]` values in force of the server that holds this workspace, once it named
    /// them.
    pub(crate) fn server_settings(&self) -> Option<&ServerSettings> {
        self.server_settings.get()
    }

    /// Waits until the server's values moved past those `settings` last read, or until the
    /// server names its values for the first time.
    async fn server_settings_moved(
        &self,
        settings: &mut Option<watch::Receiver<ServerConfiguration>>,
    ) {
        match settings {
            // The sender lives in `self`, so the channel never closes here.
            Some(settings) => {
                let _open = settings.changed().await;
            }
            None => self.server_settings_fed.notified().await,
        }
    }

    /// Registers the view store and its initial publication before serving reads.
    pub(crate) fn feed_local_views(
        &self,
        views: Arc<std::sync::OnceLock<rift_server::LocalSymbolViews>>,
        retrieval: Arc<rift_server::LocalSymbolViews>,
        published: &PublishedWorkspace,
    ) {
        let _ = self.retrieval_views.set(retrieval);
        if self.local_views.set(views).is_ok() {
            self.bound_local_views(published);
        }
    }

    fn bound_local_views(&self, published: &PublishedWorkspace) {
        let limits = published.configuration.is_accepted().then(|| {
            let limits = self.server_settings().map_or_else(
                || published.configuration.server_configuration().limits,
                |settings| settings.current().limits,
            );
            published
                .engine_inventory
                .bound_targets(limits.memory.bytes());
            rift_server::RetainedViewLimits::for_server(
                &published.configuration.search_configuration().query,
                limits.memory.bytes(),
            )
        });
        if let Some(views) = self.local_views.get().and_then(|views| views.get()) {
            views.accept_limits(limits);
        }
        if let Some(views) = self.retrieval_views.get() {
            views.accept_limits(limits);
        }
    }

    /// Records one observation that names no path, so the next rebuild reads every visible
    /// file.
    pub(crate) fn observe_whole_workspace(&self) -> Result<u64, RiftError> {
        let mut publication = self.locked_pending();
        publication.escalate();
        let result = self.observe_locked(&mut publication, WATCH_ROUTE_WHOLE_WORKSPACE);
        drop(publication);
        result
    }

    /// Records `base`, the publication the main checkout made for its new `HEAD`, as the one
    /// this worktree is compared with. Nothing is rebuilt until [`Self::take_base`] asks: a
    /// newer base replaces this one meanwhile, so a burst of main publications is one rebase
    /// onto the newest.
    pub(crate) fn set_rebase_target(&self, base: rift_index::WorkspaceBase) {
        *self
            .rebase_target
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(base);
    }

    /// Records `base`, the one the main checkout holds now, as the one this worktree is
    /// compared with, unless the main checkout offered one that is not taken or dropped yet:
    /// that one is newer.
    pub(crate) fn set_rebase_target_if_none(&self, base: rift_index::WorkspaceBase) {
        self.rebase_target
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_or_insert(base);
    }

    /// The base the main checkout offered last, while this worktree was not compared with it.
    pub(crate) fn rebase_target(&self) -> Option<rift_index::WorkspaceBase> {
        self.rebase_target
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The main checkout's base a whole capture of this worktree is laid over, when the
    /// worktree takes files from the main checkout and lies over another one.
    fn rebase_target_beside(
        &self,
        previous: &PublishedWorkspace,
    ) -> Option<rift_index::WorkspaceBase> {
        let index = previous.reads.workspace_index();
        let held = index.base()?;
        self.rebase_target().filter(|target| {
            !Arc::ptr_eq(held.index(), target.index()) && takes_files_of_another_checkout(index)
        })
    }

    /// The base a worktree whose index holds every file, or whose edits lie over its own
    /// whole index, is to be laid over by a whole capture that comes before the comparison
    /// with that base ended.
    pub(crate) fn whole_index_target(
        &self,
        previous: &PublishedWorkspace,
    ) -> Option<rift_index::WorkspaceBase> {
        if previous.preparation.is_some()
            || takes_files_of_another_checkout(previous.reads.workspace_index())
        {
            return None;
        }
        self.rebase_target()
    }

    /// Asks this checkout to lie over the base of `laid`, an index of the tree it published,
    /// while its publication still lies over `found`: `laid` is the fold of its own edits, or
    /// lies over a whole index of the main checkout. An observation that
    /// names nothing wakes the supervisor, which lays the publication over it in memory. An
    /// edit that comes first is laid over it itself, so neither waits for the other.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the supervisor stopped.
    pub(crate) fn take_base(
        &self,
        found: Arc<rift_index::WorkspaceIndex>,
        laid: Arc<rift_index::WorkspaceIndex>,
    ) -> Result<(), RiftError> {
        let taken = laid
            .base()
            .map_or_else(|| Arc::clone(&laid), |base| Arc::clone(base.index()));
        *self.locked_next_base() = Some(NextBase {
            found,
            laid,
            is_tried: false,
        });
        // One the main checkout offered meanwhile stays: its comparison is still to come.
        self.drop_target(&taken);
        self.observe_paths([])?;
        Ok(())
    }

    /// Whether the publication still lies over the whole index `found`, or is that index.
    pub(crate) fn lies_over(&self, found: &Arc<rift_index::WorkspaceIndex>) -> bool {
        self.current_publication()
            .as_deref()
            .is_some_and(|current| Arc::ptr_eq(&whole_index_beneath(current), found))
    }

    /// The base for a build of named files that follows `previous`, as [`Self::next_base`]
    /// names it. The publication of that build settles it, whether the build took it or not. A
    /// whole capture takes none and does not ask: the base stays for the build after it.
    fn base_to_try(
        &self,
        previous: &PublishedWorkspace,
    ) -> Option<Arc<rift_index::WorkspaceIndex>> {
        let beneath = whole_index_beneath(previous);
        self.locked_next_base()
            .as_mut()
            .filter(|next| Arc::ptr_eq(&beneath, &next.found))
            .map(|next| {
                next.is_tried = true;
                Arc::clone(&next.laid)
            })
    }

    /// Whether a base is still to be taken by the checkout that published `current`: one
    /// asked for while the build of that publication ran.
    pub(crate) fn owes_base(&self, current: &PublishedWorkspace) -> bool {
        self.next_base(current).is_some()
    }

    /// The index over the base the build that follows `previous` is laid over, when it was
    /// asked for one.
    pub(crate) fn next_base(
        &self,
        previous: &PublishedWorkspace,
    ) -> Option<Arc<rift_index::WorkspaceIndex>> {
        self.locked_next_base()
            .as_ref()
            .filter(|next| Arc::ptr_eq(&whole_index_beneath(previous), &next.found))
            .map(|next| Arc::clone(&next.laid))
    }

    /// Drops the base asked for once the publication took it, or another one, or refused it.
    /// One asked for while the publication was built, or before a whole capture, stays for the
    /// next build, and the supervisor is woken for it: the signal that announced it may be
    /// taken.
    fn settle_next_base(&self) {
        let current = self.current_publication();
        let Some(published) = current.as_deref() else {
            return;
        };
        let beneath = whole_index_beneath(published);
        drop(current);
        let is_owed = {
            let mut next_base = self.locked_next_base();
            next_base.take_if(|next| next.is_tried || !Arc::ptr_eq(&beneath, &next.found));
            next_base.is_some()
        };
        if is_owed {
            let mut pending = self.locked_pending();
            // A supervisor that stopped takes no base; the refusal marks the watch unhealthy.
            let _ = self.signal_locked(&mut pending, WATCH_ROUTE_PATHS);
        }
    }

    fn locked_next_base(&self) -> std::sync::MutexGuard<'_, Option<NextBase>> {
        self.next_base
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Drops the target `settled`: one this worktree takes or lies over, or is not to lie
    /// over, because it was derived under other inputs or differs in too many files. A newer
    /// target that replaced it stays. After a refusal the index stays as it is, and the next
    /// edit reads the files it names, until the main checkout records another target.
    pub(crate) fn drop_target(&self, settled: &Arc<rift_index::WorkspaceIndex>) {
        let mut target = self
            .rebase_target
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if target
            .as_ref()
            .is_some_and(|target| Arc::ptr_eq(target.index(), settled))
        {
            *target = None;
        }
    }

    /// Records one observation naming exactly the paths whose bytes may have moved.
    pub(crate) fn observe_paths(
        &self,
        paths: impl IntoIterator<Item = ProjectPath>,
    ) -> Result<u64, RiftError> {
        self.observe_named_paths(paths, false, std::iter::empty())
    }

    /// Queues a named rebuild after a read has captured changed source bytes.
    #[cfg(test)]
    pub(crate) fn observe_read_paths(
        &self,
        paths: impl IntoIterator<Item = ProjectPath>,
    ) -> Result<u64, RiftError> {
        self.observe_named_paths(paths, true, std::iter::empty())
    }

    fn observe_named_paths(
        &self,
        paths: impl IntoIterator<Item = ProjectPath>,
        requested_by_read: bool,
        rewritten: impl Iterator<Item = ProjectPath>,
    ) -> Result<u64, RiftError> {
        let mut publication = self.locked_pending();
        let mut named_by_read = false;
        let current = self.current_publication();
        let mut discovery_required = false;
        publication.retain(
            paths.into_iter().inspect(|path| {
                if Self::commit_policy_path(path) {
                    self.commit_policy.fetch_add(1, Ordering::SeqCst);
                }
                discovery_required |= Self::path_requires_discovery(current.as_deref(), path);
                named_by_read |= requested_by_read;
            }),
            self.paths_max,
        );
        drop(current);
        if discovery_required && !publication.covers_whole_workspace() {
            self.invalidate_discovery_locked();
        }
        publication.retain_rewritten(rewritten);
        publication.requested_by_read |= named_by_read;
        let result = self.observe_locked(&mut publication, WATCH_ROUTE_PATHS);
        let wake = result.is_ok() && named_by_read && publication.has_read_capture();
        drop(publication);
        if wake {
            self.read_capture.notify_waiters();
        }
        result
    }

    /// Marks watcher unhealthy and records invalidation in one critical section.
    pub(crate) fn observe_watch_failure(&self) -> Result<u64, RiftError> {
        let mut publication = self.locked_pending();
        self.watch_failed.store(true, Ordering::Release);
        publication.escalate();
        let result = self.observe_locked(&mut publication, WATCH_ROUTE_WHOLE_WORKSPACE);
        drop(publication);
        result
    }

    /// Records `error` from the watch callback's `step`: see [`WatchFailures::record`].
    fn record_watch_failure(&self, step: WatchStep, error: RiftError) {
        self.locked_watch_failures().record(step, error);
    }

    /// Records the repeats of each watch failure since it was recorded, once, and forgets
    /// the failures: see [`WatchFailures::report`]. The supervisor calls it on each turn
    /// and when the watch stops.
    fn report_watch_failures(&self) {
        self.locked_watch_failures().report();
    }

    fn locked_watch_failures(&self) -> std::sync::MutexGuard<'_, WatchFailures> {
        self.watch_failures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Takes the work the next rebuild owes, with the epoch it answers for, under the one
    /// lane observation also takes.
    pub(crate) fn take_pending(self: &Arc<Self>) -> RebuildRequest {
        let mut publication = self.locked_pending();
        publication.comparing_epoch = None;
        let work = std::mem::take(&mut *publication);
        let epoch = self.observed_epoch();
        drop(publication);
        self.request(epoch, work)
    }

    fn request(self: &Arc<Self>, epoch: u64, work: PendingWork) -> RebuildRequest {
        RebuildRequest {
            epoch,
            work,
            previous: None,
            cancellation: self.cancellation.clone(),
            observation: Some(Arc::downgrade(self)),
        }
    }

    /// Notes a question about this worktree. The first one wakes the supervisor, which then
    /// prepares the commit of the worktree for the first comparison.
    pub(crate) fn note_question(&self) {
        if !self.questioned.swap(true, Ordering::AcqRel) {
            // A supervisor that stopped prepares nothing.
            let _ = self.observe_git_control();
        }
    }

    /// Whether somebody asked about this worktree since it is served.
    fn is_questioned(&self) -> bool {
        self.questioned.load(Ordering::Acquire)
    }

    /// Records how long reads wait for the files a Git command writes.
    pub(crate) fn note_git_writes(&self, writes: GitWrites) {
        let mut held = self.locked_git_writes();
        let earlier = std::mem::replace(&mut *held, writes);
        drop(held);
        if earlier != writes && earlier != GitWrites::Over {
            self.changed.notify_waiters();
        }
    }

    fn locked_git_writes(&self) -> std::sync::MutexGuard<'_, GitWrites> {
        self.git_writes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// What reads wait for now, and none when they do not wait.
    pub(crate) fn git_writes(&self) -> Option<GitWrites> {
        let writes = *self.locked_git_writes();
        let is_held = match writes {
            GitWrites::Over => false,
            GitWrites::Until(end) => Instant::now() < end,
            GitWrites::Checkout => true,
        };
        (is_held && self.supervisor_running.load(Ordering::Acquire)).then_some(writes)
    }

    /// Waits until the index holds no part of what a running Git command writes, and answers
    /// whether it waited. The supervisor ends the wait when the lock is gone or filled, or when
    /// no more files of a checkout come under it. A wait for files that need not be of a
    /// checkout ends at its time, whatever the supervisor does then.
    ///
    /// # Cancel safety
    ///
    /// Dropping this future ends the wait; it changes no state.
    pub(crate) async fn git_ended(&self) -> bool {
        let mut waited = false;
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let Some(writes) = self.git_writes() else {
                return waited;
            };
            if !waited {
                rift_tracing::debug!(
                    component = "index",
                    operation = "index.lock",
                    "a read waits for the files a Git command writes"
                );
            }
            waited = true;
            if let GitWrites::Until(end) = writes {
                // The next look tells which of the two ended the wait.
                let _ = tokio::time::timeout_at(end, changed).await;
            } else {
                changed.await;
            }
        }
    }

    /// Takes the files the pending work names, for a rebuild while Git holds its index lock.
    /// Work that asks for the whole workspace stays pending, as an observation after the one
    /// this rebuild answers for, so no request takes its publication for that work's.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the epoch cannot advance.
    fn take_files(self: &Arc<Self>) -> Result<RebuildRequest, RiftError> {
        let mut pending = self.locked_pending();
        if !pending.covers_whole_workspace() {
            drop(pending);
            return Ok(self.take_pending());
        }
        let epoch = self.observed_epoch();
        self.invalidate_discovery_locked();
        self.advance_locked(&mut pending)?;
        let work = pending.split_files();
        drop(pending);
        Ok(self.request(epoch, work))
    }

    /// Leaves the files a refused rebuild returned to the whole work that covers them, and
    /// answers whether there is such work.
    fn leave_files_to_whole_work(&self) -> bool {
        let mut pending = self.locked_pending();
        pending.comparing_epoch = None;
        pending.files.clear();
        pending.covers_whole_workspace()
    }

    /// Returns one superseded or failed attempt's work, so the next rebuild covers it
    /// beside whatever landed while that attempt ran.
    pub(crate) fn restore_pending(&self, work: PendingWork) {
        let mut publication = self.locked_pending();
        publication.absorb(work, self.paths_max);
        // The supervisor already took the signal that announced this work.
        let _ = self.signal_locked(&mut publication, WATCH_ROUTE_PATHS);
    }

    /// Takes the turn of a writer of the publication; see [`enter_publication`].
    fn locked_writer(&self) -> std::sync::MutexGuard<'_, ()> {
        self.publication_writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Enters the publication lane, taking the pending work it guards.
    fn locked_pending(&self) -> std::sync::MutexGuard<'_, PendingWork> {
        self.publication_lane
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Records one invalidation while caller owns publication lane; `event` is the
    /// `watch.event.route` the observation took, the label a refused signal counts under.
    fn observe_locked(
        &self,
        pending: &mut PendingWork,
        event: &'static str,
    ) -> Result<u64, RiftError> {
        if pending.covers_whole_workspace() {
            self.invalidate_discovery_locked();
        }
        self.notify_locked(pending, event)
    }

    /// Advances the observation and wakes the supervisor. The caller has
    /// already decided whether readers must repeat discovery.
    fn notify_locked(
        &self,
        pending: &mut PendingWork,
        event: &'static str,
    ) -> Result<u64, RiftError> {
        let epoch = self.advance_locked(pending)?;
        self.signal_locked(pending, event)?;
        if pending.is_unscoped() && pending.scan != WorkspaceScan::GapQueued {
            pending.scan = WorkspaceScan::RescanQueued;
        }
        Ok(epoch)
    }

    /// Advances the observed epoch while caller owns publication lane.
    fn advance_locked(&self, pending: &mut PendingWork) -> Result<u64, RiftError> {
        let previous = self
            .observed_epoch
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |epoch| {
                epoch.checked_add(1)
            })
            .map_err(|_| {
                self.watch_failed.store(true, Ordering::Release);
                pending.escalate();
                errors::server::read_unavailable()
                    .operation("index observation")
                    .detail("filesystem event epoch exhausted")
                    .error()
            })?;
        let epoch = previous + 1;
        INDEX_EPOCH
            .labeled_value([INDEX_EPOCH_OBSERVED], epoch)
            .record();
        Ok(epoch)
    }

    /// Wakes the supervisor while caller owns publication lane. A signal the full channel
    /// refuses counts under `event`; one that meets no supervisor marks the watch unhealthy.
    fn signal_locked(
        &self,
        pending: &mut PendingWork,
        event: &'static str,
    ) -> Result<(), RiftError> {
        match self.invalidations.try_send(()) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(())) => {
                INDEX_INVALIDATION_DROPPED.labeled([event]).add(1);
                Ok(())
            }
            Err(mpsc::error::TrySendError::Closed(())) => {
                self.watch_failed.store(true, Ordering::Release);
                pending.escalate();
                errors::server::read_unavailable()
                    .operation("index observation")
                    .detail("index supervisor is not running")
                    .fail()
            }
        }
    }

    /// Invalidates selection before advancing the observation, under the publication lane.
    fn invalidate_discovery_locked(&self) {
        self.discovery_epoch.fetch_add(1, Ordering::SeqCst);
    }

    fn commit_policy_path(path: &ProjectPath) -> bool {
        path.as_str() == WORKSPACE_CONFIGURATION_FILE
    }

    /// Whether an event at `path` asks the next request to walk the workspace.
    ///
    /// A new file beside held ones asks for none: it moved the metadata of its folder, and
    /// each request compares that, whether the event arrived or not. Any other new file asks
    /// for one, because the last walk may not have entered its folder, such as a checkout
    /// that was a linked worktree then.
    fn path_requires_discovery(current: Option<&PublishedWorkspace>, path: &ProjectPath) -> bool {
        let policy_file = path.as_str() == WORKSPACE_CONFIGURATION_FILE
            || Path::new(path.as_str()).file_name() == Some(std::ffi::OsStr::new(VCS_IGNORE_FILE));
        let Some(current) = current else {
            return true;
        };
        let unknown = current.file_record(path).is_none() && !current.holds_files_beside(path);
        policy_file || unknown
    }

    /// A capture needs no publication lock. An invalidation stores this epoch
    /// before advancing the observation. A racing capture keeps the earlier stamp
    /// and cannot reuse its selection for the new epoch.
    pub(crate) fn discovery_epoch(&self) -> u64 {
        self.discovery_epoch.load(Ordering::SeqCst)
    }

    /// Returns latest filesystem-event epoch.
    pub(crate) fn observed_epoch(&self) -> u64 {
        self.observed_epoch.load(Ordering::SeqCst)
    }

    /// The latest observed epoch, for a lane that prepares reads; `None` in a process that
    /// serves none.
    pub(crate) fn observed_by_reads(&self) -> Option<Arc<AtomicU64>> {
        self.serves_reads.then(|| Arc::clone(&self.observed_epoch))
    }

    /// Latest capture superseded after this publication was built, if any.
    pub(crate) fn superseded_after(&self, published_epoch: u64) -> Option<u64> {
        let epoch = self.superseded_epoch();
        (epoch > published_epoch).then_some(epoch)
    }

    /// Epoch of the latest capture superseded while it ran or at publication.
    ///
    /// Zero before the first one.
    pub(crate) fn superseded_epoch(&self) -> u64 {
        self.superseded_epoch.load(Ordering::SeqCst)
    }

    /// Asks for the rebuild owed to a read that captured `capture` and `configuration` ahead
    /// of the publication at `published_epoch`, and answers the epoch of the observation.
    ///
    /// The ask names the captured paths when `names_reach` says that a rebuild naming them
    /// reaches the capture, and is for the whole workspace otherwise. An ask for the same
    /// capture that is still owed is answered again. While an ask for the whole workspace
    /// is, the paths are named whatever `names_reach` says: that rebuild reads the rules
    /// again, and what it leaves is found by the next capture.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the observation cannot be recorded.
    pub(crate) fn ask_for_read(
        &self,
        published_epoch: u64,
        capture: &TreeCapture,
        configuration: &ConfigurationFileState,
        names_reach: bool,
    ) -> Result<u64, RiftError> {
        let mut asks = self.locked_read_asks();
        if let Some((epoch, _)) = asks.owed(published_epoch, capture, configuration) {
            return Ok(epoch);
        }
        let epoch = if names_reach || asks.owes_whole(published_epoch) {
            self.observe_named_paths(
                capture.changes().paths().cloned(),
                true,
                capture.changes().rewritten().cloned(),
            )?
        } else {
            let epoch = self.observe_whole_workspace()?;
            asks.whole_epoch = Some(epoch);
            epoch
        };
        asks.last = Some(ReadAsk {
            epoch,
            names_reach,
            capture: capture.clone(),
            configuration: configuration.clone(),
        });
        Ok(epoch)
    }

    /// Asks for the whole workspace after a read's capture failed, unless an ask for it that
    /// the publication at `published_epoch` predates is still owed.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the observation cannot be recorded.
    pub(crate) fn ask_after_failed_capture(&self, published_epoch: u64) -> Result<(), RiftError> {
        let mut asks = self.locked_read_asks();
        if !asks.owes_whole(published_epoch) {
            asks.whole_epoch = Some(self.observe_whole_workspace()?);
        }
        Ok(())
    }

    /// The epoch and whether named edits cover the capture a read already asked for, while the
    /// publication at `published_epoch` predates it. A superseded rebuild leaves its work
    /// owed, so the ask holds across restarts; a recorded failure forgets it.
    pub(crate) fn asked_by_a_read(
        &self,
        published_epoch: u64,
        capture: &TreeCapture,
        configuration: &ConfigurationFileState,
    ) -> Option<(u64, bool)> {
        self.locked_read_asks()
            .owed(published_epoch, capture, configuration)
    }

    /// Forgets the asks up to `epoch`: their rebuild ended without a publication.
    fn forget_read_asks(&self, epoch: u64) {
        let mut asks = self.locked_read_asks();
        asks.last.take_if(|ask| ask.epoch <= epoch);
        asks.whole_epoch.take_if(|asked| *asked <= epoch);
    }

    /// Enters the reads' asks. The publication lane is entered inside this lock, never
    /// around it.
    fn locked_read_asks(&self) -> std::sync::MutexGuard<'_, ReadAsks> {
        self.read_asks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Records that `epoch` has no publication yet, and wakes the reads waiting on one so
    /// each captures the tree again and answers stale when it moved: the epoch of a
    /// capture that was superseded, or the observed epoch a publication landed behind.
    fn record_superseded(&self, epoch: u64) {
        self.superseded_epoch.fetch_max(epoch, Ordering::SeqCst);
        self.changed.notify_waiters();
    }

    /// Installs one publication under publication linearization.
    #[cfg(test)]
    fn install_publication(&self, published: &Arc<PublishedWorkspace>) {
        let publication = self.locked_pending();
        self.replace_publication_locked(published);
        drop(publication);
    }

    /// Replaces the publication event classification answers from, while the caller
    /// owns the publication lane.
    fn replace_publication_locked(&self, published: &Arc<PublishedWorkspace>) {
        let mut current = self
            .published
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // The bounds of the incoming publication hold before a reader can resolve it.
        self.bound_local_views(published);
        *current = Some(Arc::clone(published));
    }

    /// Classify without locks. A path may need a disk probe. If a writer
    /// changed the publication, classify again against its new policy.
    fn observe_event(&self, roots: &WatchRoots, event: &Event) -> Result<Option<u64>, RiftError> {
        self.observe_classified(roots, event, || watch_event_impact(roots, self, event))
    }

    fn observe_classified(
        &self,
        roots: &WatchRoots,
        event: &Event,
        classify: impl Fn() -> WatchImpact,
    ) -> Result<Option<u64>, RiftError> {
        let (writer, mut publication, impact) = loop {
            let before = self.current_publication();
            let mut impact = classify();
            if impact != WatchImpact::None
                && before
                    .as_ref()
                    .is_some_and(|current| current.already_observed(roots, event))
            {
                impact = WatchImpact::None;
            }
            let writer = self.locked_writer();
            let publication = self.locked_pending();
            let current = self.current_publication();
            if before.as_ref().map(Arc::as_ptr) == current.as_ref().map(Arc::as_ptr) {
                break (writer, publication, impact);
            }
        };
        let route = if event.need_rescan() {
            WATCH_ROUTE_WHOLE_WORKSPACE
        } else {
            impact.route()
        };
        WATCH_EVENTS
            .labeled([watch_event_kind(event.kind), route])
            .add(1);
        // A gap that names an inclusion rule already asks for a full rebuild.
        // Otherwise compare beside reads and deliver named edits on their own turn.
        if event.need_rescan() && impact != WatchImpact::WholeWorkspace {
            if self.invalidations.is_closed() {
                self.signal_locked(&mut publication, route)?;
            }
            if impact == WatchImpact::None {
                self.invalidate_discovery_locked();
                if publication.scan == WorkspaceScan::None {
                    publication.comparing_epoch = None;
                    publication.scan = WorkspaceScan::Checking;
                }
            }
            self.check_requested.notify_one();
        }
        let result = match impact {
            WatchImpact::None => Ok(None),
            WatchImpact::WholeWorkspace if event.need_rescan() => {
                self.observe_gap(&mut publication)
            }
            WatchImpact::WholeWorkspace => {
                let paths = event
                    .paths
                    .iter()
                    .map(|path| roots.project_path(path))
                    .collect::<Option<Vec<_>>>();
                match paths {
                    Some(paths) if !paths.is_empty() => publication.scope(paths, self.paths_max),
                    Some(_) | None => publication.escalate(),
                }
                // Creation reports can arrive long after a checkout. The
                // supervisor still checks the entire subtree. A reader can
                // first verify the retained folders, policy and file stats.
                // New folders and changed rules still force discovery.
                if matches!(
                    event.kind,
                    EventKind::Create(CreateKind::Folder | CreateKind::File | CreateKind::Any)
                ) && !publication.is_unscoped()
                {
                    self.notify_locked(&mut publication, route).map(Some)
                } else {
                    self.observe_locked(&mut publication, route).map(Some)
                }
            }
            WatchImpact::Paths(paths) => {
                if paths.iter().any(Self::commit_policy_path) {
                    self.commit_policy.fetch_add(1, Ordering::SeqCst);
                }
                let current = self.current_publication();
                let discovery_required = paths
                    .iter()
                    .any(|path| Self::path_requires_discovery(current.as_deref(), path));
                drop(current);
                publication.retain(paths, self.paths_max);
                if discovery_required && !publication.covers_whole_workspace() {
                    self.invalidate_discovery_locked();
                }
                self.observe_locked(&mut publication, route).map(Some)
            }
        };
        drop(publication);
        drop(writer);
        result
    }

    /// A later request must walk the tree again, even if a pending scan will
    /// cover both reports. A scan already taken needs a new epoch and signal.
    fn observe_gap(&self, pending: &mut PendingWork) -> Result<Option<u64>, RiftError> {
        if matches!(
            pending.scan,
            WorkspaceScan::RescanQueued | WorkspaceScan::GapQueued
        ) && !self.invalidations.is_closed()
        {
            self.invalidate_discovery_locked();
            return Ok(None);
        }
        pending.escalate();
        let epoch = self.observe_locked(pending, WATCH_ROUTE_WHOLE_WORKSPACE)?;
        pending.scan = WorkspaceScan::GapQueued;
        Ok(Some(epoch))
    }

    /// The publication event classification answers from, absent before the first one.
    fn current_publication(&self) -> Option<Arc<PublishedWorkspace>> {
        self.published
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The project path one event path names, under the current inclusion policy.
    ///
    /// Before the first publication there is no policy to ask, so the path's spelling below
    /// the canonical root names it. The startup candidate records that path and its stat under its own
    /// policy before it publishes, which reads a path the policy excludes as absent.
    fn source_project_path(&self, roots: &WatchRoots, path: &Path) -> Option<ProjectPath> {
        self.current_publication().as_ref().map_or_else(
            || roots.project_path(path),
            |published| {
                published
                    .source_policy
                    .as_deref()
                    .and_then(|policy| policy.project_path(path))
                    .or_else(|| roots.project_path(path))
            },
        )
    }

    fn build_path_impact(&self, root: &Path, path: &Path, kind: EventKind) -> Option<WatchImpact> {
        let relative = path
            .strip_prefix(root)
            .ok()
            .and_then(|path| rift_index::relative_path(path).ok())?;
        let requested = rift_protocol::read::ProjectPath(relative.as_str().to_owned());
        let current = self.current_publication();
        let published = current.as_ref()?;
        let modified = matches!(
            kind,
            EventKind::Modify(
                ModifyKind::Any | ModifyKind::Data(_) | ModifyKind::Metadata(_) | ModifyKind::Other
            )
        );
        if !matches!(kind, EventKind::Access(_))
            && published.reads.python_inputs().keys().any(|entry| {
                let target = root.join(entry);
                // A write to an ancestor directory leaves the observed entry in place.
                target == path
                    || (!modified && target.starts_with(path))
                    || path.parent() == Some(target.as_path())
            })
        {
            return Some(WatchImpact::WholeWorkspace);
        }
        if !published.reads.build_path_requests().contains(&requested) {
            return None;
        }
        let held = published.reads.build_paths().get(&requested);
        // The build reads the kind of the entry alone, which a write to a file leaves, and
        // so does a save that renames a new file over it: both are an edit of that file,
        // such as a crate's `src/lib.rs`.
        if held == Some(&Some(rift_index::ArchiveMemberKind::File))
            && (modified || std::fs::symlink_metadata(path).is_ok_and(|entry| entry.is_file()))
        {
            return None;
        }
        let directory_modified =
            modified && held == Some(&Some(rift_index::ArchiveMemberKind::Directory));
        Some(
            if directory_modified || matches!(kind, EventKind::Access(_)) {
                WatchImpact::None
            } else {
                WatchImpact::WholeWorkspace
            },
        )
    }

    /// Returns whether current policy includes one source event path.
    fn source_path_is_relevant(&self, path: &Path) -> bool {
        self.current_publication().as_ref().is_none_or(|published| {
            published
                .source_policy
                .as_deref()
                .is_none_or(|policy| policy.visible(path))
        })
    }

    /// Returns whether current policy can include source below one directory.
    fn source_directory_is_relevant(&self, path: &Path) -> bool {
        self.current_publication().as_ref().is_none_or(|published| {
            published
                .source_policy
                .as_deref()
                .is_none_or(|policy| policy.may_include_descendant(path))
        })
    }

    /// Whether the current publication holds at least one file below one event path.
    ///
    /// A path outside the policy's root, or one observed before the first publication,
    /// holds nothing the index knows about. Before that publication the startup candidate
    /// answers the same question for the paths it is observed with, through
    /// [`PublishedWorkspace::holds_files_below_a_gone_path`].
    fn published_holds_files_below(&self, path: &Path) -> bool {
        let current = self.current_publication();
        let Some(published) = current.as_ref() else {
            return false;
        };
        published
            .source_policy
            .as_deref()
            .and_then(|policy| policy.project_path(path))
            .is_some_and(|directory| published.reads.holds_files_below(&directory))
    }

    /// Whether the current publication left out one event path, or files below it, for want
    /// of permission, and can read them now.
    fn published_folder_opened(&self, path: &Path) -> bool {
        self.current_publication()
            .as_ref()
            .is_some_and(|published| {
                published
                    .source_policy
                    .as_deref()
                    .and_then(|policy| policy.project_path(path))
                    .is_some_and(|folder| published.reads.opened_at_or_below(&folder))
            })
    }

    /// Whether one watched path is the workspace's own configuration file.
    ///
    /// Before the first publication there is no policy to normalize through, so the
    /// raw spelling decides; afterwards the policy answers, which is what makes the
    /// comparison hold on a platform whose temporary root is a symlink.
    fn is_workspace_configuration(&self, root: &Path, path: &Path) -> bool {
        self.current_publication().as_ref().map_or_else(
            || path == root.join(WORKSPACE_CONFIGURATION_FILE),
            |published| {
                published
                    .source_policy
                    .as_deref()
                    .is_none_or(|policy| policy.is_workspace_configuration(path))
            },
        )
    }

    /// Whether writing this path changes what the workspace includes.
    ///
    /// Before the first publication installs a policy there is nothing to ask, so only the
    /// root `rift.toml` and a `.gitignore` are taken as inclusion deciders; a published
    /// policy answers for its own root spellings and excluded directories.
    pub(crate) fn decides_inclusion(&self, root: &Path, path: &Path) -> bool {
        self.current_publication().as_ref().map_or_else(
            || {
                path == root.join(WORKSPACE_CONFIGURATION_FILE)
                    || path.file_name() == Some(std::ffi::OsStr::new(VCS_IGNORE_FILE))
            },
            |published| {
                published
                    .source_policy
                    .as_deref()
                    .is_none_or(|policy| policy.decides_inclusion(path))
            },
        )
    }
}

impl Drop for IndexValidation {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

/// How one supervisor shutdown ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SupervisorJoin {
    /// The supervisor ended inside the deadline, or had ended before the shutdown.
    Joined,
    /// The supervisor was still running at the deadline and was aborted. Blocking work it
    /// started keeps running on the blocking pool until it reads its cancellation or the
    /// process exits. The caller stops waiting at the deadline.
    Aborted,
}

impl IndexSupervisor {
    /// Cancels the supervisor and joins it, bounded by `deadline`.
    ///
    /// `deadline` is the whole stop's shared deadline, so the join takes only
    /// what earlier stages left of it; a supervisor still running when it
    /// passes is aborted rather than waited on.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the task panics or outlasts `deadline`.
    ///
    /// # Cancel safety
    ///
    /// Cancellation is requested before the join begins. Dropping this future
    /// after it takes task ownership detaches that terminating task.
    pub(crate) async fn shutdown(&self, deadline: Instant) -> Result<(), RiftError> {
        match self.joined_by(deadline).await? {
            SupervisorJoin::Joined => Ok(()),
            SupervisorJoin::Aborted => errors::server::read_unavailable()
                .operation("index supervisor shutdown")
                .detail("shutdown deadline elapsed")
                .fail(),
        }
    }

    /// Cancels the supervisor and joins it by `deadline`, then the dependency context
    /// read it started, answering whether both joined or one was aborted at `deadline`.
    ///
    /// The read runs on the blocking pool and observes the same cancellation: a version
    /// probe it waits on is killed, and the read ends before the server stops.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the task panics.
    ///
    /// # Cancel safety
    ///
    /// Cancellation is requested before the join begins. Dropping this future
    /// after it takes task ownership detaches that terminating task.
    pub(crate) async fn joined_by(&self, deadline: Instant) -> Result<SupervisorJoin, RiftError> {
        self.validation.cancellation.cancel();
        let task = self.validation.task.lock().await.take();
        let supervisor = match task {
            Some(mut task) => Self::joined_task_by(&mut task, deadline).await?,
            None => SupervisorJoin::Joined,
        };
        let mut outcome = supervisor;
        for task in [
            &self.validation.map_task,
            &self.validation.commit_task,
            &self.validation.dependency_context_task,
        ] {
            let task = task
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if let Some(mut task) = task
                && Self::joined_task_by(&mut task, deadline).await? == SupervisorJoin::Aborted
            {
                outcome = SupervisorJoin::Aborted;
            }
        }
        self.validation.comparisons.close();
        if tokio::time::timeout_at(deadline, self.validation.comparisons.wait())
            .await
            .is_err()
        {
            outcome = SupervisorJoin::Aborted;
        }
        Ok(outcome)
    }

    /// Joins `task` by `deadline`, aborting it when the deadline passes first.
    async fn joined_task_by(
        task: &mut JoinHandle<()>,
        deadline: Instant,
    ) -> Result<SupervisorJoin, RiftError> {
        if let Ok(result) = tokio::time::timeout_at(deadline, &mut *task).await {
            result.map(|()| SupervisorJoin::Joined).map_err(|error| {
                errors::server::read_task()
                    .operation("index supervisor shutdown")
                    .detail(error.to_string())
                    .error()
            })
        } else {
            task.abort();
            Ok(SupervisorJoin::Aborted)
        }
    }
}

/// The two spellings one watcher compares an event path against.
///
/// `canonical` is the root the index scan and the published source policy use; `watched`
/// is the spelling the server was started with, which a platform whose temporary root
/// reaches the watcher through a symlink hands back in its events.
/// [`WorkspaceSourcePolicy`](rift_index::WorkspaceSourcePolicy) carries the same pair for
/// the same reason and answers for it once a publication is installed; this pair answers
/// from the first event, which is the window the initial index build runs in.
#[derive(Clone, Debug)]
pub(crate) struct WatchRoots {
    canonical: PathBuf,
    watched: PathBuf,
    git_directory: Option<PathBuf>,
    /// The Git directory every worktree of the repository shares, which holds the branch
    /// files; `git_directory` itself outside a linked worktree.
    git_common: Option<PathBuf>,
    git_exclude: Option<PathBuf>,
}

impl WatchRoots {
    /// The spellings a watch over `root` compares against.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when `root` cannot be canonicalized.
    pub(crate) fn resolve(root: &Path) -> Result<Self, RiftError> {
        let canonical = std::fs::canonicalize(root).map_err(|error| {
            errors::server::read_unavailable()
                .operation("workspace watch")
                .detail(error.to_string())
                .error()
        })?;
        let repository = rift_history::Repository::open(&canonical).ok();
        Ok(Self {
            git_directory: repository.as_ref().and_then(|repository| {
                repository.index_lock_path().parent().map(Path::to_path_buf)
            }),
            git_common: repository
                .as_ref()
                .map(|repository| repository.common_directory().to_path_buf()),
            git_exclude: repository
                .as_ref()
                .map(rift_history::Repository::exclude_path),
            canonical,
            watched: root.to_path_buf(),
        })
    }

    /// The canonical root, which every comparison runs against.
    pub(crate) fn canonical(&self) -> &Path {
        &self.canonical
    }

    /// The folder of the branch files, where the recursive watch of the root does not reach
    /// it: in a linked worktree, and in a checkout whose Git directory lies elsewhere.
    fn branches_outside_root(&self) -> Option<PathBuf> {
        let branches = self.git_common.as_ref()?.join("refs").join("heads");
        (!branches.starts_with(&self.canonical)).then_some(branches)
    }

    /// One spelling standing for both, for a test whose root is not on disk to
    /// canonicalize.
    #[cfg(test)]
    pub(crate) fn at(root: &Path) -> Self {
        Self {
            canonical: root.to_path_buf(),
            watched: root.to_path_buf(),
            git_directory: None,
            git_common: None,
            git_exclude: None,
        }
    }

    /// `path`'s project-relative form under either spelling, or nothing when it lies
    /// under neither.
    fn relative<'a>(&self, path: &'a Path) -> Option<&'a Path> {
        path.strip_prefix(&self.canonical)
            .or_else(|_| path.strip_prefix(&self.watched))
            .ok()
    }

    /// The project path `path` spells below either root spelling, or nothing when it lies
    /// under neither or spells no valid project path.
    fn project_path(&self, path: &Path) -> Option<ProjectPath> {
        rift_index::relative_path(self.relative(path)?).ok()
    }

    /// Keep the event's spelling below the canonical root for disk probes. The policy
    /// composes it when looking up a project path.
    fn placed<'a>(&self, path: &'a Path) -> Option<std::borrow::Cow<'a, Path>> {
        if path.starts_with(&self.canonical) {
            return Some(std::borrow::Cow::Borrowed(path));
        }
        let path = self.canonical.join(path.strip_prefix(&self.watched).ok()?);
        Some(std::borrow::Cow::Owned(path))
    }
}

/// One watcher start over a workspace root: the native watcher production runs, or a test's
/// watcher on no path.
pub(crate) trait WatchWorkspace:
    FnOnce(&Path, &Arc<IndexValidation>) -> Result<WorkspaceWatcher, RiftError> + Send + 'static
{
}

impl<Watch> WatchWorkspace for Watch where
    Watch: FnOnce(&Path, &Arc<IndexValidation>) -> Result<WorkspaceWatcher, RiftError>
        + Send
        + 'static
{
}

/// Creates one native watcher over the workspace root and the Git paths beside it, and tells
/// `validation` once it runs.
///
/// The watcher can outlive its workspace until the system releases it: its callback holds
/// `validation` weakly and takes no event once the workspace is cancelled.
pub(crate) fn workspace_watcher(
    root: &Path,
    validation: &Arc<IndexValidation>,
) -> Result<WorkspaceWatcher, RiftError> {
    #[cfg(test)]
    watcher_hold::wait(root);
    let roots = WatchRoots::resolve(root)?;
    let event_roots = roots.clone();
    let observing = Arc::downgrade(validation);
    let watcher = WorkspaceWatcher::start(&roots, move |result| {
        if let Some(validation) = observing.upgrade()
            && !validation.cancellation.is_cancelled()
        {
            report_watch_outcome(&event_roots, &validation, result);
        }
    })
    .map_err(|error| workspace_watch_error(&error))?;
    validation.check_requested.notify_one();
    Ok(watcher)
}

fn workspace_watch_error(error: &notify::Error) -> RiftError {
    errors::server::read_unavailable()
        .operation("workspace watch")
        .detail(error.to_string())
        .error()
}

/// A native watcher that waits for its turn on the build lane, or one that already runs.
///
/// Native setup takes seconds on a large tree, so a served workspace starts it after the
/// workspace is admitted, after a background turn of the process's collection gate and under a
/// collection lane permit, and goes on. The watcher names only the changes after its start.
/// Every read captures the tree itself, so it finds a change made before that start, and
/// without a read the supervisor finds it: it compares the files once the watcher runs.
pub(crate) enum PendingWatcher {
    /// A watcher that already runs.
    Running(WorkspaceWatcher),
    /// A watcher start that waits for a build lane turn.
    Waiting(WatcherStart),
}

/// The start of one native watcher, held until its build lane turn.
pub(crate) struct WatcherStart {
    root: PathBuf,
    validation: Arc<IndexValidation>,
    span: rift_tracing::Span,
    watch: BoxedWatchWorkspace,
}

/// One watcher start, boxed to wait in [`WatcherStart`].
type BoxedWatchWorkspace =
    Box<dyn FnOnce(&Path, &Arc<IndexValidation>) -> Result<WorkspaceWatcher, RiftError> + Send>;

impl From<WorkspaceWatcher> for PendingWatcher {
    fn from(watcher: WorkspaceWatcher) -> Self {
        Self::Running(watcher)
    }
}

impl PendingWatcher {
    /// Holds `watch` over `root` until [`Self::settle`] takes its turn.
    pub(crate) fn start(
        root: &Path,
        validation: &Arc<IndexValidation>,
        watch: impl WatchWorkspace,
    ) -> Self {
        Self::Waiting(WatcherStart {
            root: root.to_path_buf(),
            validation: Arc::clone(validation),
            span: rift_tracing::info_span!(
                "index.watch",
                component = "index",
                operation = "watch.setup"
            ),
            watch: Box::new(watch),
        })
    }

    /// Waits for a collection turn of `lanes` at background priority, behind every build of
    /// the process, then for a permit of the collection lane, and creates the watcher on
    /// the blocking pool under that permit. A refused start is a watch
    /// failure, which refuses every rebuild, as a watcher that failed while running does.
    /// A cancellation before or during the wait starts nothing, and one during the start does
    /// not wait for it: the watcher is released once it runs. While too many earlier watchers
    /// wait for their release, the start waits too.
    async fn settle(
        self,
        lanes: &crate::blocking::WorkerLanes,
        validation: &Arc<IndexValidation>,
    ) -> Option<WatchRunning> {
        let start = match self {
            Self::Running(watcher) => return Some(WatchRunning::new(watcher, validation)),
            Self::Waiting(start) => start,
        };
        watch_release::room(&validation.cancellation).await?;
        // The turn orders the start behind the builds of the process and is released at
        // once: a rebuild a read waits on takes its own turn while the setup runs.
        drop(
            lanes
                .gate
                .turn(
                    &start.root,
                    crate::collection_gate::CollectionPriority::Background,
                    &validation.cancellation,
                )
                .await?,
        );
        let root = start.root.clone();
        let mut pending = start;
        let failure = loop {
            let lane = lanes.collection.clone();
            let Ok((place, permit)) = lane
                .admit_blocking("workspace watch", &validation.cancellation)
                .await
            else {
                if validation.cancellation.is_cancelled() {
                    return None;
                }
                continue;
            };
            // A probe and the first lexical write can fill the blocking pool.
            // Leave the worker and memory for edits until a thread is ready.
            drop(permit);
            let mut setup = tokio::task::spawn_blocking(move || {
                let _place = place;
                pending.try_start(&lane)
            });
            let started = tokio::select! {
                biased;
                started = &mut setup => started,
                () = validation.cancellation.cancelled() => return None,
            };
            match started {
                Ok(Ok(Ok(running))) => return Some(running),
                Ok(Ok(Err(_))) if watcher::missing_metadata(&root) => {
                    validation.cancellation.cancel();
                    return None;
                }
                Ok(Ok(Err(error))) => break error.to_string(),
                Ok(Err(retry)) => pending = retry,
                Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
                Err(error) => break error.to_string(),
            }
        };
        rift_tracing::error!(
            component = "index",
            operation = "watch.setup",
            error = %failure,
            "workspace watch did not start"
        );
        let _ = validation.observe_watch_failure();
        None
    }
}

impl WatcherStart {
    /// Never queue for a collection permit on a blocking thread. The holder
    /// might itself be waiting to start on this pool.
    fn try_start(
        self,
        lane: &crate::blocking::CollectionLane,
    ) -> Result<Result<WatchRunning, RiftError>, Self> {
        let Some(Ok(_permit)) = lane
            .resume("workspace watch", &self.validation.cancellation)
            .now_or_never()
        else {
            return Err(self);
        };
        let started = self
            .span
            .in_scope(|| (self.watch)(&self.root, &self.validation));
        Ok(started.map(|watcher| WatchRunning::new(watcher, &self.validation)))
    }
}

/// A test's hold on the native watcher start of one root: the start blocks until the hold
/// drops, and the hold reports that the start reached it.
#[cfg(test)]
pub(crate) mod watcher_hold {
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Condvar, LazyLock, Mutex, PoisonError};

    #[derive(Default)]
    struct State {
        reached: bool,
        released: bool,
    }

    type Shared = Arc<(Mutex<State>, Condvar)>;

    static HELD: LazyLock<Mutex<Vec<(PathBuf, Shared)>>> = LazyLock::new(Mutex::default);

    /// The hold on `root`'s watcher start, released on drop.
    pub(crate) struct WatcherHold {
        root: PathBuf,
        shared: Shared,
    }

    /// Holds the next native watcher start over `root` until the answer drops.
    #[must_use]
    pub(crate) fn hold(root: &Path) -> WatcherHold {
        let shared = Shared::default();
        HELD.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((root.to_path_buf(), Arc::clone(&shared)));
        WatcherHold {
            root: root.to_path_buf(),
            shared,
        }
    }

    impl WatcherHold {
        /// Whether a watcher start reached the hold.
        pub(crate) fn reached(&self) -> bool {
            self.shared
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .reached
        }
    }

    impl Drop for WatcherHold {
        fn drop(&mut self) {
            let (state, changed) = &*self.shared;
            state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .released = true;
            changed.notify_all();
            HELD.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .retain(|(root, _)| *root != self.root);
        }
    }

    /// Blocks the calling thread while a hold names `root`.
    pub(super) fn wait(root: &Path) {
        let canonical = std::fs::canonicalize(root).ok();
        let shared = HELD
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|(held, _)| {
                held == root
                    || canonical.as_deref().is_some_and(|canonical| {
                        std::fs::canonicalize(held).is_ok_and(|held| held == canonical)
                    })
            })
            .map(|(_, shared)| Arc::clone(shared));
        let Some(shared) = shared else { return };
        let (state, changed) = &*shared;
        let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
        state.reached = true;
        while !state.released {
            state = changed.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// A watcher on no path for one-shot captures and tests that move the epoch themselves.
///
/// A native watcher over the test's directory can report a write the test made before the
/// watcher started: `FSEvents` did on macOS, and Windows detects a last-write change "only
/// when the file is written to the disk" (`ReadDirectoryChangesW`). Each report moves the
/// epoch past the one the test asserts.
///
/// # Errors
///
/// Returns [`RiftError`] when the platform refuses to create a watcher.
pub(crate) fn unwatched(
    _root: &Path,
    _validation: &Arc<IndexValidation>,
) -> Result<WorkspaceWatcher, RiftError> {
    WorkspaceWatcher::unwatched().map_err(|error| workspace_watch_error(&error))
}

/// Observes one watcher callback: a delivered event enters the inclusion filter, and a
/// backend failure marks the watch unhealthy.
///
/// A failure of either step is held in [`WatchFailures`], which records it once and
/// counts its repeats until the supervisor's next turn reports them.
pub(crate) fn report_watch_outcome(
    roots: &WatchRoots,
    validation: &IndexValidation,
    outcome: notify::Result<Event>,
) {
    // A worktree can leave before the repository releases its supervisor.
    // Only the watch of the removed root ends. Its parent still needs the event.
    let root = roots.canonical();
    let removed = match &outcome {
        Ok(event) => {
            matches!(event.kind, EventKind::Remove(_))
                && event
                    .paths
                    .iter()
                    .any(|path| path == root || path == &roots.watched)
        }
        Err(error) => watcher::path_missing(root, error),
    };
    if removed && watcher::missing_metadata(root) {
        validation.cancellation.cancel();
        return;
    }
    let event = match outcome {
        Ok(event) => event,
        Err(error) => {
            let _ = validation.observe_watch_failure();
            let error = errors::server::read_unavailable()
                .operation("workspace watch")
                .detail(error.to_string())
                .error();
            validation.record_watch_failure(WatchStep::Receive, error);
            return;
        }
    };
    // Git control changes live outside linked worktrees. Route them before the source
    // floor; reading a control file never schedules another capture. An event that says the
    // history may have gaps is a rescan, whatever it names.
    let observed = if event.need_rescan() {
        validation.observe_event(roots, &event)
    } else if names_git_exclude(roots, &event) {
        WATCH_EVENTS
            .labeled([watch_event_kind(event.kind), WATCH_ROUTE_WHOLE_WORKSPACE])
            .add(1);
        validation.observe_whole_workspace().map(Some)
    } else if names_git_control(roots, &event) {
        WATCH_EVENTS
            .labeled([watch_event_kind(event.kind), WATCH_ROUTE_GIT])
            .add(1);
        validation.observe_git_control().map(|()| None)
    } else {
        validation.observe_event(roots, &event)
    };
    #[cfg(test)]
    if let Ok(Some(epoch)) = &observed
        && let Some((path, sender)) = validation.watched_path.get()
        && event
            .paths
            .iter()
            .any(|name| roots.project_path(name).as_ref() == Some(path))
    {
        let _ = sender.try_send(*epoch);
    }
    if let Err(error) = observed {
        validation.record_watch_failure(WatchStep::Observe, error);
    }
}

/// Whether a write names the repository exclusion file, whose rules decide what the
/// workspace includes.
fn names_git_exclude(roots: &WatchRoots, event: &Event) -> bool {
    !matches!(event.kind, EventKind::Access(_))
        && roots
            .git_exclude
            .as_ref()
            .is_some_and(|exclude| event.paths.contains(exclude))
}

/// Whether a write names `HEAD`, the branch file `HEAD` names, or `index.lock`.
///
/// `git commit` releases `index.lock` before it moves the branch, so a comparison
/// `index.lock` started can still read the commit before; the branch file is the write that
/// ends a commit. A linked worktree's branch file is in the Git directory its repository
/// shares, beside those of the other worktrees.
fn names_git_control(roots: &WatchRoots, event: &Event) -> bool {
    let Some(directory) = roots.git_directory.as_ref() else {
        return false;
    };
    !matches!(event.kind, EventKind::Access(_))
        && event.paths.iter().any(|path| {
            (path.parent() == Some(directory.as_path())
                && matches!(
                    path.file_name().and_then(|name| name.to_str()),
                    Some("HEAD" | "index.lock")
                ))
                || is_head_branch(roots, path)
        })
}

/// Whether `path` is the branch file the watched checkout's `HEAD` names. Another worktree's
/// branch is not, though both files are in one folder.
fn is_head_branch(roots: &WatchRoots, path: &Path) -> bool {
    let (Some(git_directory), Some(common)) = (&roots.git_directory, &roots.git_common) else {
        return false;
    };
    path.starts_with(common.join("refs").join("heads"))
        && std::fs::read_to_string(git_directory.join("HEAD")).is_ok_and(|head| {
            head.trim()
                .strip_prefix("ref: ")
                .is_some_and(|branch| path == common.join(branch))
        })
}

/// The `watch.event.kind` of `kind`: notify's own serde spelling of its top-level kind.
const fn watch_event_kind(kind: EventKind) -> &'static str {
    match kind {
        EventKind::Any => "any",
        EventKind::Access(_) => "access",
        EventKind::Create(_) => "create",
        EventKind::Modify(_) => "modify",
        EventKind::Remove(_) => "remove",
        EventKind::Other => "other",
    }
}

/// The step of a watcher callback that failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WatchStep {
    /// The watch backend delivered an error in place of an event: `watch.receive`.
    Receive,
    /// An event could not be observed: `watch.observe`.
    Observe,
}

impl WatchStep {
    /// Records `error` as this step's failure; `count` is the number of repeats a report
    /// carries, absent on the failure's first record.
    fn record(self, error: &RiftError, count: Option<u64>) {
        let error_type = error.slug().as_str();
        match self {
            Self::Receive => rift_tracing::warn!(
                component = "index",
                operation = "watch.receive",
                error = %error,
                error.type = error_type,
                count,
                "index watch backend reported failure"
            ),
            Self::Observe => rift_tracing::error!(
                component = "index",
                operation = "watch.observe",
                error = %error,
                error.type = error_type,
                count,
                "index watch failed"
            ),
        }
    }
}

/// The failure one watch step last recorded, and how often it repeated since.
#[derive(Debug)]
struct RepeatedFailure {
    error: RiftError,
    repeats: u64,
}

/// Watch failures between two reports: one slot per [`WatchStep`], so the held state is
/// bounded by construction whatever the backend delivers.
///
/// A failure records once, with its error and `error.type`, its registered identity. A
/// repeat of the same identity in the same step records nothing and counts. A report
/// records each held failure's repeats once, with `count`, and empties the slots, so the
/// next failure records at once again. A different identity in a step reports the held
/// one's repeats before it takes the slot. A step whose every event fails, as a stopped
/// supervisor makes them, writes one record per identity and one per report rather than
/// one per event.
#[derive(Debug, Default)]
struct WatchFailures {
    receive: Option<RepeatedFailure>,
    observe: Option<RepeatedFailure>,
}

impl WatchFailures {
    const fn slot(&mut self, step: WatchStep) -> &mut Option<RepeatedFailure> {
        match step {
            WatchStep::Receive => &mut self.receive,
            WatchStep::Observe => &mut self.observe,
        }
    }

    /// Records `error` from `step` at its first sighting, and counts a repeat of the
    /// identity the step holds.
    fn record(&mut self, step: WatchStep, error: RiftError) {
        let slot = self.slot(step);
        if let Some(held) = slot.as_mut()
            && held.error.slug() == error.slug()
        {
            held.repeats = held.repeats.saturating_add(1);
            return;
        }
        if let Some(previous) = slot.take() {
            report_repeats(step, &previous);
        }
        step.record(&error, None);
        *slot = Some(RepeatedFailure { error, repeats: 0 });
    }

    /// Records each held failure's repeats once and empties every slot.
    fn report(&mut self) {
        for step in [WatchStep::Receive, WatchStep::Observe] {
            if let Some(held) = self.slot(step).take() {
                report_repeats(step, &held);
            }
        }
    }
}

/// Records `held`'s repeats as one `step` record with their count; no repeat, no record.
fn report_repeats(step: WatchStep, held: &RepeatedFailure) {
    if held.repeats > 0 {
        step.record(&held.error, Some(held.repeats));
    }
}

/// Marks the index supervisor running for as long as it is held.
///
/// Dropping it - on return, on cancellation, or while a panic unwinds the task -
/// clears the flag and records the end, so a request that finds no publication
/// coming can say so instead of waiting.
struct SupervisorRunning {
    running: Arc<AtomicBool>,
    changed: Arc<Notify>,
}

impl SupervisorRunning {
    fn new(running: Arc<AtomicBool>, changed: Arc<Notify>) -> Self {
        running.store(true, Ordering::Release);
        Self { running, changed }
    }
}

impl Drop for SupervisorRunning {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Release);
        self.changed.notify_waiters();
        rift_tracing::warn!(
            component = "index",
            operation = "index.supervisor",
            "the index supervisor stopped; no further snapshot publishes in this process"
        );
    }
}

/// Holds the filesystem watcher for as long as the index supervisor runs.
///
/// Its end hands the native watcher to [`watch_release`] and waits for nothing: the watcher
/// takes no event of a cancelled workspace, however long the system needs to release it.
struct WatchRunning<Watcher: Send + 'static = WorkspaceWatcher> {
    watcher: Option<Watcher>,
    validation: Arc<IndexValidation>,
}

impl<Watcher: Send + 'static> WatchRunning<Watcher> {
    fn new(watcher: Watcher, validation: &Arc<IndexValidation>) -> Self {
        Self {
            watcher: Some(watcher),
            validation: Arc::clone(validation),
        }
    }

    /// Hands the native watcher over to its release.
    fn release(&mut self) {
        if let Some(watcher) = self.watcher.take() {
            watch_release::release(watcher);
        }
    }

    /// Ends the watch of a supervisor that ended, and reports the held watch failures.
    fn shutdown(mut self) {
        self.release();
        self.validation.report_watch_failures();
        rift_tracing::info!(
            component = "index",
            operation = "index.supervisor",
            "index watch stopped"
        );
    }
}

impl<Watcher: Send + 'static> Drop for WatchRunning<Watcher> {
    fn drop(&mut self) {
        self.release();
    }
}

/// What one native event tells the supervisor about the next rebuild.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) enum WatchImpact {
    /// The event cannot change the index.
    #[default]
    None,
    /// The event names visible files, and only those files need reading again.
    Paths(Vec<ProjectPath>),
    /// The event changes what the workspace includes, or reshapes a directory, so the
    /// next rebuild reads every visible file.
    WholeWorkspace,
}

impl WatchImpact {
    /// The `watch.event.route` of this impact.
    const fn route(&self) -> &'static str {
        match self {
            Self::None => WATCH_ROUTE_NONE,
            Self::Paths(_) => WATCH_ROUTE_PATHS,
            Self::WholeWorkspace => WATCH_ROUTE_WHOLE_WORKSPACE,
        }
    }

    /// Folds one path's impact into the event's, keeping the widest one seen.
    fn absorb(self, other: Self) -> Self {
        match (self, other) {
            (Self::WholeWorkspace, _) | (_, Self::WholeWorkspace) => Self::WholeWorkspace,
            (Self::Paths(mut held), Self::Paths(more)) => {
                held.extend(more);
                Self::Paths(held)
            }
            (Self::Paths(paths), Self::None) | (Self::None, Self::Paths(paths)) => {
                Self::Paths(paths)
            }
            (Self::None, Self::None) => Self::None,
        }
    }
}

/// What one native event asks the next rebuild to cover.
pub(crate) fn watch_event_impact(
    roots: &WatchRoots,
    validation: &IndexValidation,
    event: &Event,
) -> WatchImpact {
    if matches!(event.kind, EventKind::Access(_)) {
        return WatchImpact::None;
    }
    event
        .paths
        .iter()
        .filter(|path| hard_floor_includes_watch_path(roots, path))
        // A rescan may name the folder the gap covers, including the root.
        .filter(|path| !event.need_rescan() || !names_a_directory(validation, event.kind, path))
        .map(|path| watch_path_impact(roots, validation, event.kind, path))
        .fold(WatchImpact::None, WatchImpact::absorb)
}

/// Whether one event path stays above Rift's hard floor.
///
/// The path is placed under the canonical root first, because the watcher reports
/// whatever spelling the platform hands it, and the floor's names say nothing about a
/// path it cannot place. A path under neither spelling is dropped. Admitting such a path
/// would admit the server's own `.rift` state: the workspace database moves continuously
/// while SQLite runs, so every one of those writes would move the filesystem epoch that
/// reads and the initial build both wait on.
///
/// Dropping an unplaceable path is safe only beside that placement. On a platform whose
/// root reaches the watcher through a symlink every event carries the other spelling, so
/// a floor that dropped them without mapping first would leave the index never
/// invalidated at all.
pub(crate) fn hard_floor_includes_watch_path(roots: &WatchRoots, path: &Path) -> bool {
    let Some(relative) = roots.relative(path) else {
        return false;
    };
    !relative
        .components()
        .any(|component| rift_core::is_ignored_workspace_name(component.as_os_str()))
}

/// What one event path asks for, without trusting editor-specific event shapes.
///
/// The path is placed under the canonical root first, so every comparison below runs on
/// the spelling the index and the published source policy use rather than on the bytes
/// the event carried.
///
/// A policy file rewrites what the workspace includes and a directory event can add or
/// drop many files at once, so both ask for the whole workspace. Only a path that is
/// itself a visible file narrows the next rebuild to that file. Before the first
/// publication no policy decides visibility yet, so every such path names itself, and the
/// startup candidate's own policy decides what it holds.
///
/// A name event, and a create or remove event whose kind does not say it names a file,
/// asks for the whole workspace only when its path names a directory the index can hold
/// files under: one on disk right now, or one the publication holds files below, as a
/// directory renamed or removed is. notify reports every create and remove on Windows as
/// `Create(Any)` and `Remove(Any)`, so a directory moved in or out arrives in that shape,
/// with no event for the files it carries. External writes can stage each file as an
/// extensionless temporary file beside its target and rename it over the target; the
/// publication holds nothing under that staging name, so its name event takes the
/// per-path route a file event takes.
///
/// A modify event on a directory adds nothing: Windows reports a directory's last-write
/// time moving whenever an entry inside it is added or removed, and the entries report
/// their own events. One the publication holds files below is known a directory without a
/// disk probe and has no impact; any other directory reaches the rebuild as a path, where
/// [`observed_record`] reads it as holding no file.
pub(crate) fn watch_path_impact(
    roots: &WatchRoots,
    validation: &IndexValidation,
    kind: EventKind,
    path: &Path,
) -> WatchImpact {
    let Some(placed) = roots.placed(path) else {
        return WatchImpact::None;
    };
    let path = placed.as_ref();
    let root = roots.canonical();
    let modified = matches!(
        kind,
        EventKind::Modify(
            ModifyKind::Any | ModifyKind::Data(_) | ModifyKind::Metadata(_) | ModifyKind::Other,
        )
    );
    // A changed entry reports its own event. The workspace directory can
    // also report a timestamp change above every observed build input.
    if modified
        && path == root
        && validation.current_publication().is_some()
        && !validation.published_folder_opened(path)
    {
        return WatchImpact::None;
    }
    if let Some(impact) = validation.build_path_impact(root, path, kind) {
        return impact;
    }
    if validation.is_workspace_configuration(root, path) {
        if let Some(moved) = validation.configuration_edits.get() {
            moved.notify_one();
        }
        return ProjectPath::new(WORKSPACE_CONFIGURATION_FILE.to_owned())
            .map_or(WatchImpact::WholeWorkspace, |path| {
                WatchImpact::Paths(vec![path])
            });
    }
    let policy_file = validation.decides_inclusion(root, path);
    let directory_event = matches!(
        kind,
        EventKind::Create(CreateKind::Folder) | EventKind::Remove(RemoveKind::Folder)
    );
    if matches!(kind, EventKind::Access(_)) {
        return WatchImpact::None;
    }
    if policy_file {
        return WatchImpact::WholeWorkspace;
    }
    if directory_event {
        return if validation.source_directory_is_relevant(path) {
            WatchImpact::WholeWorkspace
        } else {
            WatchImpact::None
        };
    }
    // The files of a folder that opens report no event, so the folder is named whatever else
    // the publication holds below it, and though the policy includes no file of its name.
    let opened = modified && validation.published_folder_opened(path);
    if modified && !opened && validation.published_holds_files_below(path) {
        return WatchImpact::None;
    }
    let reshapes_tree = match kind {
        EventKind::Create(CreateKind::File)
        | EventKind::Remove(RemoveKind::File)
        | EventKind::Modify(
            ModifyKind::Any | ModifyKind::Data(_) | ModifyKind::Metadata(_) | ModifyKind::Other,
        )
        | EventKind::Access(_) => false,
        EventKind::Create(_)
        | EventKind::Remove(_)
        | EventKind::Modify(ModifyKind::Name(_))
        | EventKind::Any
        | EventKind::Other => names_a_directory(validation, kind, path),
    };
    if reshapes_tree {
        return WatchImpact::WholeWorkspace;
    }
    if !opened && !validation.source_path_is_relevant(path) {
        return WatchImpact::None;
    }
    let Some(project) = validation.source_project_path(roots, path) else {
        return WatchImpact::WholeWorkspace;
    };
    // A rename or removal can expose another spelling of this file. Re-select
    // complete paths before committing the change to the publication.
    if !modified
        && (project.stored_name() != project.as_str()
            || rift_core::decomposed(project.as_str()).is_some())
    {
        return WatchImpact::WholeWorkspace;
    }
    let current = validation.current_publication();
    let selected = current
        .as_ref()
        .and_then(|published| published.reads.workspace_index().text_file(&project));
    let path = selected.map_or(project, |file| file.path().clone());
    WatchImpact::Paths(vec![path])
}

/// Whether one event path names a directory the index can hold files under: a path the
/// policy may include descendants of, that the publication holds files below or, unless the
/// event reports the side a removal or a rename left, that is a directory on disk now.
///
/// The side decides which fact is read, whatever the path's spelling. A path that left is
/// gone from the disk, so only the publication knows what it held, and asking it is an
/// ordered-map probe. Only a path an event may have created or renamed into place costs a
/// disk probe, so a file's content write costs none. A directory's name may carry a dot like
/// a file's, which is why the spelling decides nothing.
fn names_a_directory(validation: &IndexValidation, kind: EventKind, path: &Path) -> bool {
    if !validation.source_directory_is_relevant(path) {
        return false;
    }
    let left = matches!(
        kind,
        EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(RenameMode::From))
    );
    validation.published_holds_files_below(path) || (!left && path.is_dir())
}

/// Creates an empty readable publication and retains its owner for background preparation.
#[cfg(test)]
pub(crate) fn empty_workspace_preparation(
    root: &Path,
    limits: WorkspaceIndexLimits,
    configuration: ConfigurationState,
    epoch: u64,
    content_cache: &rift_index::WorkspaceContentCache,
) -> Result<(Arc<PublishedWorkspace>, WorkspaceIndexPreparation), RiftError> {
    empty_workspace_preparation_with_owner(
        (root, &rift_protocol::identity::SymbolNamespace::Local, None),
        limits,
        configuration,
        epoch,
        content_cache,
    )
}

/// Creates an empty publication under one fixed local owner.
pub(crate) fn empty_workspace_preparation_with_owner(
    (root, owner, state): (
        &Path,
        &rift_protocol::identity::SymbolNamespace,
        Option<PathBuf>,
    ),
    limits: WorkspaceIndexLimits,
    configuration: ConfigurationState,
    epoch: u64,
    content_cache: &rift_index::WorkspaceContentCache,
) -> Result<(Arc<PublishedWorkspace>, WorkspaceIndexPreparation), RiftError> {
    rift_index::validate_project_owner(owner)?;
    let limits = configuration.index_limits(limits)?;
    let content_cache = scoped_repository_replay(content_cache, owner, &configuration);
    let preparation = WorkspaceIndexPreparation::new_in(
        root,
        owner.clone(),
        limits,
        &configuration.text_inclusion(),
        &configuration.language_file_selections(),
        state,
    )?
    .with_content_cache(content_cache);
    let index = preparation.empty_snapshot()?;
    let reads = ReadService::from_prepared_index(
        index,
        None,
        Arc::new(DependencyContext::default()),
        configuration.history_configuration(),
        configuration.dependencies_configuration(),
    );
    let preparation_state = LocalIndexPreparation {
        total: None,
        discovered_paths: Arc::new(Vec::new()),
        progress: preparation.progress(),
    };
    let published = Arc::new(PublishedWorkspace {
        engine_inventory: Arc::default(),
        revision: *reads.workspace_revision(),
        reads: Arc::new(reads),
        configuration,
        source_policy: None,
        preparation: Some(preparation_state),
        prepared_read_capture: Arc::default(),
        visible_keys: Arc::new(WorkspaceFileKeys::default()),
        visible_refused: Arc::new(BTreeMap::new()),
        map: Arc::default(),
        map_structure: Arc::default(),
        epoch,
    });
    Ok((published, preparation))
}

fn scoped_repository_replay(
    cache: &rift_index::WorkspaceContentCache,
    owner: &rift_protocol::identity::SymbolNamespace,
    configuration: &ConfigurationState,
) -> rift_index::WorkspaceContentCache {
    let policy = derivation_revision(&rift_analysis::analyzer_revision().0, configuration);
    cache
        .clone()
        .with_repository_replay(owner, &policy)
        .unwrap_or_else(|error| {
            rift_tracing::warn!(
                component = "index",
                operation = "index.repository.replay",
                %error,
                "the repository replay scope could not open"
            );
            cache.clone()
        })
        .with_path_rules(Arc::clone(&configuration.path_rules))
}

/// Compares captured entry kinds without reading or hashing file contents.
pub(crate) fn captured_build_paths_match(
    root: &Path,
    reads: &ReadService,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<bool, RiftError> {
    let mut observed = BTreeMap::new();
    for (path, held) in reads.python_inputs() {
        if cancelled() {
            return errors::server::read_cancelled().fail();
        }
        if std::fs::symlink_metadata(root.join(path))
            .ok()
            .as_ref()
            .map(rift_core::FileStat::of)
            != *held
        {
            return Ok(false);
        }
    }
    let mut names = rift_index::StoredNames::default();
    for path in reads.build_path_requests() {
        if cancelled() {
            return errors::server::read_cancelled().fail();
        }
        let mut metadata = std::fs::symlink_metadata(root.join(&path.0));
        if metadata.is_err()
            && let Some(file) = names.alternative(
                root,
                &path.0,
                reads.workspace_limits().files_max(),
                cancelled,
            )?
        {
            metadata = std::fs::symlink_metadata(file);
        }
        let kind = match metadata {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                Some(rift_index::ArchiveMemberKind::Link)
            }
            Ok(metadata) if metadata.is_dir() => Some(rift_index::ArchiveMemberKind::Directory),
            Ok(metadata) if metadata.is_file() => Some(rift_index::ArchiveMemberKind::File),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Ok(_) | Err(_) => continue,
        };
        observed.insert(path.clone(), kind);
    }
    Ok(observed == *reads.build_paths())
}

/// Captures only paths held by one immutable publication.
pub(crate) fn capture_prepared_workspace(
    root: &Path,
    published: &PublishedWorkspace,
    last: &LastCapture,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<(TreeCapture, LastCapture), RiftError> {
    if !captured_build_paths_match(root, &published.reads, cancelled)? {
        return errors::server::read_unavailable()
            .operation("workspace capture")
            .detail("captured build paths changed during validation")
            .fail();
    }
    let limits = published.reads.workspace_limits();
    if published.preparation.is_some() {
        // The publication of a preparation holds no file to compare.
        return capture_selected_paths_cancellable(
            root,
            limits,
            (&[], &[]),
            (published.reads.workspace_index(), last),
            cancelled,
        );
    }
    let visibility = published.configuration.source_visibility();
    let text_inclusion = published.configuration.text_inclusion();
    let languages = published.configuration.language_file_selections();
    capture_changes_with_languages_cancellable(
        root,
        limits,
        &visibility,
        (&text_inclusion, &languages),
        (published.reads.workspace_index(), last),
        cancelled,
    )
}

/// One candidate capture: the whole-workspace scan, or a test's stand-in for it.
pub(crate) trait CaptureWorkspace:
    Fn(&Path, WorkspaceIndexLimits, &RebuildRequest) -> Result<WorkspaceCandidate, RiftError>
{
}

impl<Capture> CaptureWorkspace for Capture where
    Capture:
        Fn(&Path, WorkspaceIndexLimits, &RebuildRequest) -> Result<WorkspaceCandidate, RiftError>
{
}

/// The capture production runs: the whole-workspace scan.
#[cfg(test)]
pub(crate) fn workspace_capture() -> impl CaptureWorkspace + Clone + Send + 'static {
    build_workspace_candidate
}

fn workspace_capture_with_cache(
    content_cache: rift_index::WorkspaceContentCache,
) -> impl CaptureWorkspace + Clone + Send + 'static {
    move |root, limits, request| {
        build_workspace_candidate_with_cache(root, limits, request, &content_cache)
    }
}

/// Result of one bounded workspace candidate capture.
pub(crate) enum WorkspaceCandidate {
    /// Index, configuration, and source policy share one stable capture, alongside the
    /// change set that produced it - which is what the lexical index applies before this
    /// candidate publishes.
    Stable {
        /// The candidate publication.
        published: Arc<PublishedWorkspace>,
        /// What this candidate replaced, in the shape the lexical index consumes.
        change_set: ChangeSet,
    },
    /// The rebuild runs on the turn of an edit and needs a whole index. The capture built
    /// nothing.
    NeedsWhole {
        /// Whether the capture compared the whole workspace to find that out.
        compared: bool,
    },
    /// Configuration moved during capture.
    ConfigurationChanged,
    /// An observation made while the capture ran asks for the whole workspace and names no
    /// path. The capture stopped between files or at a phase boundary and built no candidate.
    Superseded,
}

/// One running capture's standing against the observation made since its rebuild took
/// its work.
///
/// A capture that started runs to its end and publishes what it read. An observation
/// that names paths while it runs stays the publication lane's pending work and goes into
/// the following rebuild; see [`CandidateAnswer::publication`]. Only an observation with
/// no trustworthy paths stops a capture, between files or at a phase boundary, because
/// publication refuses every candidate under it and asks for another whole capture.
///
/// The comparison runs once for each observed epoch the capture meets and reads no file.
struct RunningCapture<'request> {
    request: &'request RebuildRequest,
    /// The validation's epoch counter, absent when the request names no validation or it
    /// is already gone.
    observed_epoch: Option<Arc<AtomicU64>>,
    /// The observed epoch the last comparison answered for.
    compared_epoch: AtomicU64,
    /// Set once a comparison found the capture superseded; pending work never narrows
    /// while the capture runs, so the answer stands.
    superseded: AtomicBool,
}

impl<'request> RunningCapture<'request> {
    fn new(request: &'request RebuildRequest) -> Self {
        let observed_epoch = request
            .observation
            .as_ref()
            .and_then(Weak::upgrade)
            .map(|validation| Arc::clone(&validation.observed_epoch));
        Self {
            request,
            observed_epoch,
            compared_epoch: AtomicU64::new(request.epoch),
            superseded: AtomicBool::new(false),
        }
    }

    /// Whether an observation made since the rebuild took its work supersedes this
    /// capture. An unmoved epoch costs one atomic read.
    fn is_superseded(&self) -> bool {
        let Some(observed_epoch) = self.observed_epoch.as_ref() else {
            return false;
        };
        if self.superseded.load(Ordering::SeqCst) {
            return true;
        }
        let observed = observed_epoch.load(Ordering::SeqCst);
        if self.compared_epoch.swap(observed, Ordering::SeqCst) == observed {
            return false;
        }
        let superseded = self
            .request
            .observation
            .as_ref()
            .and_then(Weak::upgrade)
            .is_some_and(|validation| {
                let pending = validation.locked_pending();
                pending.is_unscoped()
                    && pending.scan != WorkspaceScan::GapQueued
                    && !pending.whole_waits
            });
        if superseded {
            self.superseded.store(true, Ordering::SeqCst);
        }
        superseded
    }
}

/// Whether `index` takes files from the index of another checkout. The edits of a checkout
/// lie over its own last whole index, which is no other checkout's.
pub(crate) fn takes_files_of_another_checkout(index: &rift_index::WorkspaceIndex) -> bool {
    index
        .base()
        .is_some_and(|base| base.index().root() != index.root())
}

/// The base one checkout is asked to lie over, and the whole index its publication lay over
/// as it was chosen: a publication that left that one is asked for nothing.
#[derive(Debug)]
struct NextBase {
    found: Arc<rift_index::WorkspaceIndex>,
    /// The tree the checkout published then, over that base, or as that base.
    laid: Arc<rift_index::WorkspaceIndex>,
    /// Whether a build was given it: a publication that then lies over `found` refused it.
    is_tried: bool,
}

/// The whole index `published` lies over, or its own index when that holds every file.
pub(crate) fn whole_index_beneath(
    published: &PublishedWorkspace,
) -> Arc<rift_index::WorkspaceIndex> {
    published.reads.workspace_index().base().map_or_else(
        || published.reads.workspace_index_handle(),
        |base| Arc::clone(base.index()),
    )
}

/// The base one capture is to lay its index over in place of the one its publication lies
/// over, with the validation that recorded it.
struct RebaseTarget<'request> {
    base: rift_index::WorkspaceBase,
    observation: &'request Weak<IndexValidation>,
    /// Whether the worktree gives up a whole index of its own for this base.
    gives_up_whole: bool,
}

impl<'request> RebaseTarget<'request> {
    /// The base a capture that is whole anyway takes: the one the main checkout offered last.
    /// An edit does not wait for one, and neither does one of the index configuration: it lays
    /// none of the files it holds over that base.
    fn of_whole_capture(
        request: &'request RebuildRequest,
        configuration: &ConfigurationState,
    ) -> Option<Self> {
        let previous = request.previous.as_deref()?;
        if previous
            .configuration
            .index_configuration_differs(configuration)
        {
            return None;
        }
        Self::recorded(request).or_else(|| Self::recorded_for_whole_index(request))
    }

    /// The target recorded for the worktree whose rebuild `request` describes, when its
    /// publication lies over another base.
    fn recorded(request: &'request RebuildRequest) -> Option<Self> {
        let observation = request.observation.as_ref()?;
        let previous = request.previous.as_deref()?;
        let base = observation.upgrade()?.rebase_target_beside(previous)?;
        Some(Self {
            base,
            observation,
            gives_up_whole: false,
        })
    }

    /// The target recorded for the worktree whose whole capture `request` describes, when
    /// its publication holds every file.
    fn recorded_for_whole_index(request: &'request RebuildRequest) -> Option<Self> {
        let observation = request.observation.as_ref()?;
        let previous = request.previous.as_deref()?;
        let base = observation.upgrade()?.whole_index_target(previous)?;
        Some(Self {
            base,
            observation,
            gives_up_whole: true,
        })
    }

    /// Whether `reads` answer from an index that lies over this base.
    fn holds(&self, reads: &ReadService) -> bool {
        reads
            .workspace_index()
            .base()
            .is_some_and(|held| Arc::ptr_eq(held.index(), self.base.index()))
    }

    /// Whether a worktree with a whole index of its own is too far from this base to give
    /// that index up for `reads`, which lie over the base.
    fn keeps_whole(&self, reads: &ReadService) -> bool {
        let index = reads.workspace_index();
        self.gives_up_whole
            && self.holds(reads)
            && index.resolved_file_count() > crate::peers::returning_files_max(index.file_count())
    }

    /// Records that the worktree's index cannot lie over this base: a later capture would
    /// be refused, or built whole, as well.
    fn refused(&self) {
        if let Some(validation) = self.observation.upgrade() {
            validation.drop_target(self.base.index());
        }
    }
}

/// Builds one snapshot candidate and verifies configuration around its scan.
///
/// An incremental request reads only the paths its change set names and shares every other
/// file, its `[source]` policy, and its acceptance with the publication it was resolved
/// against; a full request scans the workspace. Either way the acceptance is verified
/// against `rift.toml` after the read, so a candidate built under configuration that moved
/// underneath it is reported as changed rather than published.
///
/// The content cache is the one a server of `root` starts with.
#[cfg(test)]
pub(crate) fn build_workspace_candidate(
    root: &Path,
    limits: WorkspaceIndexLimits,
    request: &RebuildRequest,
) -> Result<WorkspaceCandidate, RiftError> {
    build_workspace_candidate_with_cache(root, limits, request, &served_content_cache(root)?)
}

/// The content cache a server of `root` starts with: it holds the Git repository that
/// contains `root`, when there is one.
///
/// It is opened on a thread of its own, as a server opens it on a worker: the first open of a
/// repository's index waits for the write turn of that file, which no thread of the async
/// runtime may wait for.
#[cfg(test)]
fn served_content_cache(root: &Path) -> Result<rift_index::WorkspaceContentCache, RiftError> {
    std::thread::scope(|scope| {
        scope
            .spawn(|| rift_index::WorkspaceContentCache::default().for_workspace(root))
            .join()
    })
    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

fn build_workspace_candidate_with_cache(
    root: &Path,
    limits: WorkspaceIndexLimits,
    request: &RebuildRequest,
    content_cache: &rift_index::WorkspaceContentCache,
) -> Result<WorkspaceCandidate, RiftError> {
    rift_tracing::debug!(
        component = "index",
        operation = "index.build",
        phase = "start",
        epoch = request.epoch,
        "index capture started"
    );
    let configuration = match &request.previous {
        Some(previous) => previous.configuration.reload(root),
        None => ConfigurationState::accept(root),
    };
    let change_set = request.change_set(root, &configuration);
    let rebase = matches!(change_set, ChangeSet::Full)
        .then(|| RebaseTarget::of_whole_capture(request, &configuration))
        .flatten();
    let running = RunningCapture::new(request);
    let cancelled = || request.cancellation.is_cancelled() || running.is_superseded();
    let compares = matches!(change_set, ChangeSet::Full)
        && rebase.is_none()
        && request.work.turn != RebuildTurn::Compared;
    let named = if compares {
        named_changes(root, limits, request, &configuration, &cancelled)
    } else {
        Ok(None)
    };
    // A capture stopped by its own comparison is superseded, as below.
    if !request.cancellation.is_cancelled() && running.is_superseded() {
        return Ok(WorkspaceCandidate::Superseded);
    }
    let (mut change_set, observed_paths, moved_policy) = match named? {
        Some(NamedChanges {
            changes,
            observed,
            moved_policy,
        }) => (
            ChangeSet::Incremental(changes),
            Cow::Owned(observed),
            moved_policy,
        ),
        None => (change_set, Cow::Borrowed(&request.work.paths), None),
    };
    if let ChangeSet::Incremental(changes) = &mut change_set {
        for path in &request.work.rewritten {
            changes.omit_rewritten(path.clone());
        }
    }
    if matches!(change_set, ChangeSet::Full) && request.work.turn == RebuildTurn::Edit {
        return Ok(WorkspaceCandidate::NeedsWhole { compared: compares });
    }
    let captured = match &change_set {
        ChangeSet::Full => {
            let sharing = match request.previous.as_deref() {
                Some(previous) if previous.shares_parses(&configuration, limits)? => Some(previous),
                _ => None,
            };
            whole_workspace_candidate(
                root,
                limits,
                configuration,
                request.epoch,
                (sharing, rebase.as_ref()),
                &cancelled,
                content_cache,
            )
        }
        ChangeSet::Incremental(changes) => {
            let previous = request
                .previous
                .as_ref()
                .unwrap_or_else(|| unreachable!("an incremental change set names a publication"));
            let next_base = request
                .observation
                .as_ref()
                .and_then(Weak::upgrade)
                .and_then(|validation| validation.base_to_try(previous));
            shared_workspace_candidate(
                root,
                (previous, next_base.as_ref()),
                (changes, &*observed_paths),
                moved_policy,
                configuration,
                request.epoch,
                &cancelled,
            )
        }
    };
    // A capture stopped by its own comparison ends as superseded, whatever error the
    // stop surfaced as; a supervisor stop keeps its error, which the caller reads as
    // cancelled.
    if !request.cancellation.is_cancelled() && running.is_superseded() {
        return Ok(WorkspaceCandidate::Superseded);
    }
    let candidate = captured?;
    if candidate.configuration.file_state != configuration_file_state(root) {
        return Ok(WorkspaceCandidate::ConfigurationChanged);
    }
    if !captured_build_paths_match(root, &candidate.reads, &cancelled)? {
        return Ok(WorkspaceCandidate::Superseded);
    }
    Ok(WorkspaceCandidate::Stable {
        published: Arc::new(candidate),
        change_set,
    })
}

/// What a comparison of the whole workspace found moved.
struct NamedChanges {
    changes: PathChanges,
    /// Every path compared, the files the index holds no record for included.
    observed: BTreeSet<ProjectPath>,
    /// The compiled source policy, when its ignore files, the `[source]` table or the
    /// `[dependencies]` table read otherwise than the publication's.
    moved_policy: Option<Arc<WorkspaceSourcePolicy>>,
}

/// The files that moved under an observation of the whole workspace, found by comparing the
/// stat of every visible file with what the publication holds, with every path compared. The
/// rebuild then reads those files and shares the others: a folder that was added, moved or
/// removed, a commit, and a `git add` each cost what their files cost. So does an ignore file
/// or a `[source]` table that changed: the walk follows the rules as they read now, so a file
/// they hide compares as removed, and one they show as added. A changed `[dependencies]`
/// table reads no source.
///
/// Answers `None` when named files cannot reach the tree: the publication is a part of a
/// preparation, a table that decides what a file holds, a bound, the build paths or a project
/// environment moved, or more than half of the files did.
///
/// It answers `None` as well when files kept moving while they were compared: the whole
/// capture reads each file once and refuses no tree for that.
///
/// Work is one walk of the tree and one stat per file; a file is read when its stat moved.
fn named_changes(
    root: &Path,
    limits: WorkspaceIndexLimits,
    request: &RebuildRequest,
    configuration: &ConfigurationState,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Option<NamedChanges>, RiftError> {
    let Some(previous) = request.previous.as_deref().filter(|previous| {
        previous.preparation.is_none() && !previous.configuration.file_facts_differ(configuration)
    }) else {
        return Ok(None);
    };
    let Some(held_policy) = previous.source_policy.as_deref() else {
        return Ok(None);
    };
    let limits = configuration.index_limits(limits)?;
    if limits != previous.reads.workspace_index().limits() {
        return Ok(None);
    }
    let visibility = configuration.source_visibility();
    let text_inclusion = configuration.text_inclusion();
    let languages = configuration.language_file_selections();
    if previous.reads.project_environment_moved()
        || !captured_build_paths_match(root, &previous.reads, cancelled)?
    {
        return Ok(None);
    }
    let index = previous.reads.workspace_index();
    let mut capture = LastCapture::default();
    let compared = rift_index::capture_visible_file_states_retaining_with_languages_cancellable(
        root,
        limits,
        &visibility,
        (&text_inclusion, &languages),
        (index, &mut capture),
        cancelled,
    );
    let (indexed, visible) = match compared {
        Err(error) if error.slug() == errors::index::workspace_changed_during_capture::SLUG => {
            return Ok(None);
        }
        compared => compared?,
    };
    let Some(policy) = capture.discovered_policy(root, limits)? else {
        return Ok(None);
    };
    let observed: BTreeSet<ProjectPath> = indexed
        .changes()
        .paths()
        .chain(PathChanges::between(&previous.visible_keys, &visible).paths())
        .chain(previous.visible_refused.keys())
        .chain(indexed.left_out())
        .chain(index.denied_paths())
        .cloned()
        .collect();
    let documentation = previous
        .configuration
        .only_documentation_changed(configuration);
    if observed.len().saturating_mul(2) > index.file_count()
        && !(documentation
            && observed
                .iter()
                .all(|path| path.as_str() == WORKSPACE_CONFIGURATION_FILE))
        && indexed.changes().rewritten().next().is_none()
        && request.work.rewritten.is_empty()
    {
        return Ok(None);
    }
    let Some(records) = observed_records(root, &previous.reads, &observed, &policy) else {
        return Ok(None);
    };
    let mut changes = PathChanges::resolve(records, |path| previous.file_record(path));
    // The capture reads the bytes of a file whose stat proves none, while `records` takes two
    // kinds of file by their stat alone. One is a file that Git holds clean, rewritten under an
    // equal stat. The other is a file the index left out as it read it, whose stat was recorded
    // once it had turned into a source: the capture finds it added. A file that stays
    // unreadable, binary or too large is no change of the capture.
    for (path, change) in indexed.changes().iter() {
        if change == PathChange::Rewritten {
            changes.omit_rewritten(path.clone());
        } else if change != PathChange::Removed {
            changes.record(path.clone(), change);
        }
    }
    let same_rules = policy.same_inclusion_rules(held_policy)
        && (documentation
            || !previous
                .configuration
                .index_configuration_differs(configuration));
    let moved_policy = (!same_rules).then(|| Arc::new(policy));
    Ok(Some(NamedChanges {
        changes,
        observed,
        moved_policy,
    }))
}

/// What one candidate owes the lexical index before it publishes.
///
/// A change set names exactly the paths whose rows move. In a Git repository the lane derives
/// their units when it writes the generation, so the candidate hands over the paths alone and
/// publishes without them. Elsewhere deriving them is the candidate's own work, so it runs
/// beside the parse rather than inside the commit. A whole rebuild names no difference: the
/// lane compares every file the publication holds with the file keys the store recorded, and
/// derives units only for the files that differ.
pub(crate) fn lexical_write(
    published: &PublishedWorkspace,
    change_set: &ChangeSet,
) -> LexicalWrite {
    if published.preparation.is_some() {
        return LexicalWrite::Hold;
    }
    match change_set {
        ChangeSet::Full => LexicalWrite::Whole,
        ChangeSet::Incremental(changes) => rift_tracing::traced!(
            component = "index",
            operation = "index.lexical_write",
            paths = changes.len(),
            {
                if published.reads.workspace_index().has_git_repository() {
                    LexicalWrite::Paths(published.reads.lexical_paths(changes))
                } else {
                    LexicalWrite::Change(published.reads.lexical_change(changes))
                }
            }
        ),
    }
}

/// The record of a file on disk that the index `reads` serves leaves alone, or nothing for
/// one the build missed: a file it is to read that appeared after it read its files.
///
/// Recorded as a file the index leaves alone, that one would compare as held, and no later
/// observation would read it. A path that names no visible file is not classified, so a file
/// two language entries match stops no rebuild once it is gone.
fn unindexed_record(
    policy: &WorkspaceSourcePolicy,
    root: &Path,
    reads: &ReadService,
    path: &ProjectPath,
) -> Result<Option<FileRecord>, RiftError> {
    if matches!(
        reads.file_warning(path),
        Some(rift_index::WorkspaceIndexWarning::Rewritten(_))
    ) {
        return Ok(None);
    }
    let record = observed_record(policy, root, reads, path)?;
    let missed = record.is_some() && reads.file_record(path).is_none() && policy.selects(path)?;
    Ok(record.filter(|_| !missed))
}

/// Keys every visible file the index holds no record for, except one the build missed; see
/// [`unindexed_record`].
fn complete_visible_keys(
    root: &Path,
    reads: &ReadService,
    policy: &WorkspaceSourcePolicy,
) -> Result<VisibleWorkspaceFileKeys, RiftError> {
    let mut file_keys = Vec::new();
    let mut refused = BTreeMap::new();
    for path in policy.visible_paths()? {
        if reads.file_state(&path).is_some() {
            continue;
        }
        match unindexed_record(policy, root, reads, &path)? {
            Some(FileRecord::Identity(file_key)) => file_keys.push((path, file_key)),
            Some(FileRecord::LeftOut(warning)) => {
                refused.insert(path, warning);
            }
            None => {}
        }
    }
    Ok(VisibleWorkspaceFileKeys {
        file_keys: Arc::new(WorkspaceFileKeys::new(file_keys)),
        refused: Arc::new(refused),
    })
}

/// Scans every visible file, taking the `[source]` policy `reads` already compiled
/// rather than compiling a second one - one predicate per snapshot, one walk of the
/// tree's `.gitignore` files instead of two.
///
/// A publication in `sharing` parsed its files as `configuration` asks for, so every file
/// whose bytes it already parsed is shared rather than parsed again: a folder event, an
/// ignore-file write, or a `[source]` table that moves most files costs a walk and a read of
/// the tree, and a parse of the files that moved. The new `[dependencies]` table holds.
///
/// A `rebase` target the publication's index refuses is dropped, and the capture goes on as
/// one without a target. A target the rebuilt index does not lie over, because it shares
/// less than half of the tree, is dropped as well: kept, it would make every later capture
/// a whole one. So is one that a worktree with a whole index of its own is not near enough to.
fn whole_workspace_candidate(
    root: &Path,
    limits: WorkspaceIndexLimits,
    configuration: ConfigurationState,
    epoch: u64,
    (sharing, rebase): (Option<&PublishedWorkspace>, Option<&RebaseTarget<'_>>),
    cancelled: &(dyn Fn() -> bool + Sync),
    content_cache: &rift_index::WorkspaceContentCache,
) -> Result<PublishedWorkspace, RiftError> {
    let visibility = configuration.source_visibility();
    let limits = configuration.index_limits(limits)?;
    let text_inclusion = configuration.text_inclusion();
    let languages = configuration.language_file_selections();
    let dependencies_configuration = configuration.dependencies_configuration();
    let rebased = match (sharing, rebase) {
        (Some(previous), Some(target)) => {
            let rebased = previous
                .reads
                .rebased_cancellable(
                    root,
                    &target.base,
                    (&visibility, &text_inclusion, &languages),
                    cancelled,
                )?
                .filter(|reads| !target.keeps_whole(reads));
            if !rebased.as_ref().is_some_and(|reads| target.holds(reads)) {
                target.refused();
            }
            rebased
        }
        _ => None,
    };
    if let Some(previous) = sharing
        && rebased.is_none()
        && previous.preparation.is_none()
        && !previous
            .configuration
            .index_configuration_differs(&configuration)
        && unchanged_whole_workspace(root, previous, &configuration, limits, cancelled)?
    {
        return Ok(previous.under(configuration, epoch));
    }
    let content_cache = scoped_repository_replay(
        content_cache,
        &rift_protocol::identity::SymbolNamespace::Local,
        &configuration,
    );
    let reads = match (rebased, sharing) {
        (Some(reads), _) => reads,
        (None, Some(previous)) => previous
            .reads
            .rescanned_cancellable(root, &visibility, &text_inclusion, &languages, cancelled)?
            .under_dependencies(dependencies_configuration),
        (None, None) => ReadService::build_awaiting_context(ReadServiceBuild {
            root,
            limits,
            visibility: &visibility,
            text_inclusion: &text_inclusion,
            languages: &languages,
            history: configuration.history_configuration(),
            dependencies: dependencies_configuration,
            content_cache: Some(&content_cache),
            cancelled,
        })?,
    };
    let source_policy = Some(reads.source_policy_handle().unwrap_or_else(|| {
        unreachable!("a current-tree read service always compiles its source policy")
    }));
    let visible_files =
        rift_tracing::traced!(component = "index", operation = "index.visible_keys", {
            complete_visible_keys(
                root,
                &reads,
                source_policy.as_deref().unwrap_or_else(|| {
                    unreachable!("a current-tree read service always compiles its source policy")
                }),
            )
        })?;
    Ok(PublishedWorkspace {
        engine_inventory: previous_kept_targets(sharing, &configuration),
        revision: *reads.workspace_revision(),
        reads: Arc::new(reads),
        configuration,
        source_policy,
        preparation: None,
        prepared_read_capture: Arc::default(),
        visible_keys: visible_files.file_keys,
        visible_refused: visible_files.refused,
        map: Arc::default(),
        map_structure: Arc::default(),
        epoch,
    })
}

/// Where a complete publication stands against the whole workspace as it is now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WholeWorkspaceStanding {
    /// The same inclusion rules select the same files with the same bytes.
    Unchanged,
    /// The inclusion rules stand, and a file appeared, went, or holds other bytes, or a path a
    /// build manifest names is another kind of entry, such as an ignored `dist/index.js` that
    /// was built.
    FilesMoved,
    /// The repository ignore files hold other bytes, or the publication carries no
    /// policy to compare: its selection was made under rules that no longer hold.
    RulesChanged,
}

/// Validates complete visible bytes and inclusion rules before reusing captured facts.
fn unchanged_whole_workspace(
    root: &Path,
    previous: &PublishedWorkspace,
    configuration: &ConfigurationState,
    limits: WorkspaceIndexLimits,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<bool, RiftError> {
    whole_workspace_standing(root, previous, configuration, limits, cancelled)
        .map(|standing| standing == WholeWorkspaceStanding::Unchanged)
}

/// The current policy if the capture's inclusion rules still apply.
fn matching_policy(
    root: &Path,
    previous: &PublishedWorkspace,
    configuration: &ConfigurationState,
    limits: WorkspaceIndexLimits,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Option<WorkspaceSourcePolicy>, RiftError> {
    let Some(previous_policy) = previous.source_policy.as_deref() else {
        return Ok(None);
    };
    let policy = configuration.path_rules.policy(
        root,
        limits,
        &configuration.source_visibility(),
        (
            &configuration.text_inclusion(),
            &configuration.language_file_selections(),
        ),
        cancelled,
    )?;
    if !policy.same_inclusion_rules(previous_policy) {
        return Ok(None);
    }
    Ok(Some(policy))
}

/// Compares the inclusion rules first, then every visible file, with `previous`.
///
/// The rules are the bytes of the repository ignore files the policy compiled. An ignore
/// file whose bytes changed is a rules change even when it selects the same files.
fn whole_workspace_standing(
    root: &Path,
    previous: &PublishedWorkspace,
    configuration: &ConfigurationState,
    limits: WorkspaceIndexLimits,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<WholeWorkspaceStanding, RiftError> {
    let Some(policy) = matching_policy(root, previous, configuration, limits, cancelled)? else {
        return Ok(WholeWorkspaceStanding::RulesChanged);
    };
    if !previous.visible_refused.is_empty()
        || previous.reads.project_environment_moved()
        || !captured_build_paths_match(root, &previous.reads, cancelled)?
    {
        return Ok(WholeWorkspaceStanding::FilesMoved);
    }
    let (observed, refused) = previous
        .reads
        .workspace_index()
        .observed_records(&policy, cancelled)?;
    let held = previous
        .reads
        .workspace_index()
        .record_count()
        .saturating_add(previous.visible_keys.len());
    let unchanged = refused.is_empty()
        && observed.len() == held
        && observed.iter().all(|(path, file_key)| {
            previous.file_record(path) == Some(FileRecord::Identity(file_key))
        });
    Ok(if unchanged {
        WholeWorkspaceStanding::Unchanged
    } else {
        WholeWorkspaceStanding::FilesMoved
    })
}

/// Replaces the files `changes` names and shares every other file with `previous`.
///
/// The tables that decide what a file holds, the dependency plan, and the dependency store
/// carry over unchanged. So does the compiled source policy unless `moved_policy` replaces
/// it, whose hidden and shown files `changes` names; with it comes the `[dependencies]` table
/// of `configuration`. A policy that hides and shows no file keeps the index as it is, and all
/// that was derived from it. Other accepted configuration may change without
/// rebuilding source files. An empty change set still produces a candidate because
/// current-tree requests wait for its observation epoch; it shares `previous` whole unless
/// a project environment the dependency context listed lists differently now, the one
/// movement no changed path reports, in which case the rebuilt publication awaits a new
/// read of the context.
///
/// With `next_base` the candidate lies over the base of that index in place of the one
/// `previous` does.
fn shared_workspace_candidate(
    root: &Path,
    (previous, next_base): (
        &PublishedWorkspace,
        Option<&Arc<rift_index::WorkspaceIndex>>,
    ),
    (changes, observed_paths): (&PathChanges, &BTreeSet<ProjectPath>),
    moved_policy: Option<Arc<WorkspaceSourcePolicy>>,
    configuration: ConfigurationState,
    epoch: u64,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<PublishedWorkspace, RiftError> {
    let inclusion = configuration.text_inclusion();
    let reselect =
        previous.configuration.text_inclusion().documentation() != inclusion.documentation();
    if changes.is_empty()
        && !reselect
        && moved_policy.is_none()
        && !previous.reads.project_environment_moved()
        && previous.holds_observed(root, observed_paths)
    {
        let mut candidate = previous.under(configuration, epoch);
        if let Some(laid) = next_base
            && let Some(reads) = previous.reads.relaid_as(laid, cancelled)?
        {
            candidate.reads = Arc::new(reads);
        }
        return Ok(candidate);
    }
    // A publication of a running preparation holds a part of the sources, so it is no base.
    let source_policy = moved_policy
        .clone()
        .or_else(|| previous.source_policy.clone());
    let prepared_read_capture = if moved_policy.is_some() {
        Arc::default()
    } else {
        previous.prepared_for(&configuration)
    };
    let ruled = moved_policy.map(|policy| {
        let dependencies = configuration.dependencies_configuration();
        previous.reads.under_rules(policy, dependencies)
    });
    let reads = match (ruled, next_base) {
        (ruled, _) if reselect => ruled
            .as_ref()
            .unwrap_or(&previous.reads)
            .reselect_documentation(changes, &inclusion, cancelled)?,
        // The rules moved and no file did: the index stands, under the new rules.
        (Some(ruled), laid) if changes.is_empty() => match laid {
            Some(laid) => ruled.relaid_as(laid, cancelled)?.unwrap_or(ruled),
            None => ruled,
        },
        (ruled, next_base) => {
            let held = ruled.as_ref().unwrap_or(&previous.reads);
            match next_base {
                Some(laid) => held.edited_as_cancellable(laid, changes, cancelled)?,
                None if previous.preparation.is_none() => {
                    held.edited_cancellable(changes, cancelled)?
                }
                None => held.rebuilt_cancellable(changes, cancelled)?,
            }
        }
    };
    let visible_files = rift_tracing::traced!(
        component = "index",
        operation = "index.visible_keys",
        paths = observed_paths.len(),
        { previous.update_visible_keys(root, &reads, observed_paths) }
    )?;
    Ok(PublishedWorkspace {
        engine_inventory: previous_kept_targets(Some(previous), &configuration),
        revision: *reads.workspace_revision(),
        reads: Arc::new(reads),
        configuration,
        source_policy,
        preparation: previous.preparation.clone(),
        prepared_read_capture,
        visible_keys: visible_files.file_keys,
        visible_refused: visible_files.refused,
        map: Arc::default(),
        map_structure: Arc::default(),
        epoch,
    })
}

/// Reports the visible files `published` indexed in chunks, so an operator can exclude or
/// raise the bound for them. A process that serves reads also counts, in one `warn`
/// record, the files the publication left out, held unparsed, or indexed in chunks: the
/// per-file records are `info`, and an index sync prints these files itself.
///
/// The lexical set is not written here. The lexical lane commits it in publication order.
pub(crate) fn populate_search(published: &PublishedWorkspace, serves_reads: bool) {
    if serves_reads {
        count_warned_files(published);
    }
    for (path, chunks) in published.reads.chunked_text_files() {
        rift_tracing::info!(
            component = "search",
            operation = "search.populate",
            path = %path.as_str(),
            chunks,
            "a visible file exceeds search.text.max_chunk and was indexed in chunks; {}",
            rift_protocol::lock::CHUNKED_FILE_HINT
        );
    }
}

/// Builds what the next query and the next edit over `published` ask for, on the index workers,
/// so neither waits for it.
///
/// The query reads the symbol view. An edit replaces it, so none is built once `observed`, the
/// latest observed epoch, passed the publication, or once nobody else holds the publication.
///
/// The edit reads tables of the index that holds every file, and so does a read of the edges
/// of a symbol. The edits over that index share them: behind each of those nothing is left to
/// build. `prepare_tables` makes them, on a thread this does not wait for: they take long after
/// a first build, and the view of an edit published meanwhile is built beside them. A question
/// or an edit that comes before a table is done waits for the rest of that table.
async fn prepare_behind(
    published: Arc<PublishedWorkspace>,
    observed: Arc<AtomicU64>,
    prepare_tables: impl FnOnce(&rift_index::WorkspaceIndex) + Send + 'static,
) {
    let index = published.reads.workspace_index_handle();
    let whole = whole_index_beneath(&published);
    let epoch = published.epoch;
    let retired = Arc::downgrade(&published);
    drop(published);
    if !(whole.edits_prepared() && whole.uses_prepared() && whole.counts_prepared()) {
        let span = rift_tracing::Span::current();
        drop(crate::blocking::prepare_index(&whole, move |whole| {
            span.in_scope(|| prepare_tables(whole));
        }));
    }
    if index.view_prepared() {
        return;
    }
    let span = rift_tracing::Span::current();
    let _ = crate::blocking::prepare_index(&index, move |index| {
        span.in_scope(|| {
            rift_tracing::traced!(component = "index", operation = "index.prepare_view", {
                index.prepare_view(&|| {
                    observed.load(Ordering::SeqCst) > epoch || retired.strong_count() == 0
                });
            });
        });
    })
    .await;
}

/// Builds the tables of `whole` that [`prepare_behind`] names, those asked for soonest first:
/// an edit asks within its build, a question about a symbol after it, and the counts are for
/// the recorded totals alone.
fn prepare_tables(whole: &rift_index::WorkspaceIndex) {
    rift_tracing::traced!(component = "index", operation = "index.prepare_edits", {
        whole.prepare_edits();
    });
    rift_tracing::traced!(component = "index", operation = "index.prepare_uses", {
        whole.prepare_uses();
    });
    let _ = whole.static_use_count();
}

/// Most files past a limit that one warning names.
const FILES_PAST_LIMIT_MAX: usize = 8;

/// The first files `published` holds no declarations of because of a limit, each with the
/// limit it is past, or `None` when no file is past one.
fn files_past_limit(published: &PublishedWorkspace) -> Option<String> {
    let named = published
        .reads
        .workspace_index()
        .warnings()
        .iter()
        .filter(|warning| warning.is_left_out_by_bound())
        .take(FILES_PAST_LIMIT_MAX)
        .map(|warning| {
            let path = warning.path().as_str();
            warning.syntax_limit_key().map_or_else(
                || format!("{path}: {}", warning.reason()),
                |key| format!("{path}: past [providers.syntax] {key}"),
            )
        })
        .collect::<Vec<_>>();
    (!named.is_empty()).then(|| named.join("; "))
}

/// Writes one `warn` record counting the files `published` warns about, by kind, and naming
/// the first ones past a limit, or no record when it warns about no file.
fn count_warned_files(published: &PublishedWorkspace) {
    let warnings = crate::index_management::sync_warnings(&published.reads);
    if warnings.is_empty() {
        return;
    }
    let count = |kind: rift_protocol::lock::SyncWarningKind| {
        warnings
            .iter()
            .find(|warning| warning.kind == kind)
            .map_or(0, |warning| warning.paths.len())
    };
    rift_tracing::warn!(
        component = "index",
        operation = "index.build",
        left_out = count(rift_protocol::lock::SyncWarningKind::LeftOut),
        held_unparsed = count(rift_protocol::lock::SyncWarningKind::HeldUnparsed),
        chunked = count(rift_protocol::lock::SyncWarningKind::Chunked),
        past_limit = files_past_limit(published),
        "files left out of the index, held unparsed, or indexed in chunks; a capture of \
         rift_index=info,rift_mcp=info names each file"
    );
}

/// How long the lane lets one lexical transaction run before it records the delay.
///
/// The bound is the store's own, never a rebuild's: a rebuild hands its write to the lane
/// when it publishes and does not wait for the transaction. The lane keeps waiting for a
/// transaction past this deadline, because a second one would only queue behind it on
/// the database's write turn, so the deadline bounds when `rift server logs` names the delay,
/// and the transaction's own end decides what the store is owed. A transaction writing
/// many units gets a longer deadline, derived by [`commit_deadline`].
///
/// Fixed, not `server.timeouts.index`: a slow lexical transaction is an internal
/// write-side condition independent of how long an operator lets a read wait for the
/// workspace to settle.
pub(crate) const LEXICAL_COMMIT_TIMEOUT: Duration = Duration::from_secs(30);
/// What each written unit adds to a lexical transaction's deadline, before the cap.
pub(crate) const LEXICAL_UNIT_COMMIT_BUDGET: Duration = Duration::from_millis(1);
/// The longest deadline any one lexical transaction gets, whatever its unit count.
pub(crate) const LEXICAL_COMMIT_TIMEOUT_MAX: Duration = Duration::from_secs(600);
/// Paths one held write names before it compares the whole publication instead: past
/// it, reading every recorded file key costs less than deriving each named path.
pub(crate) const LEXICAL_HELD_PATHS_MAX: usize = 65_536;
/// Tree revisions one held write answers for, the newest kept. A revision past it reads as
/// settled, and a request that captured it recaptures the publication the store holds.
pub(crate) const LEXICAL_HELD_REVISIONS_MAX: usize = 64;

/// The deadline one transaction writing `unit_count` units gets: at least
/// [`LEXICAL_COMMIT_TIMEOUT`], one [`LEXICAL_UNIT_COMMIT_BUDGET`] per unit when that is
/// longer, and never past [`LEXICAL_COMMIT_TIMEOUT_MAX`].
pub(crate) fn commit_deadline(unit_count: usize) -> Duration {
    let units = u32::try_from(unit_count).unwrap_or(u32::MAX);
    LEXICAL_UNIT_COMMIT_BUDGET
        .checked_mul(units)
        .unwrap_or(LEXICAL_COMMIT_TIMEOUT_MAX)
        .clamp(LEXICAL_COMMIT_TIMEOUT, LEXICAL_COMMIT_TIMEOUT_MAX)
}

/// Derivation revision of lexical rows from the analyzer, corpus, and configuration.
///
/// The analyzer build revision identifies the sources deriving stored rows. Cargo advances
/// it when a watched analysis input changes, invalidating reuse across builds.
pub(crate) fn derivation_revision(
    analyzer_revision: &str,
    configuration: &ConfigurationState,
) -> String {
    serde_json::json!([
        analyzer_revision,
        rift_ranking::CorpusRevision::current().as_str(),
        configuration.index_configuration(),
    ])
    .to_string()
}

/// What one lexical commit writes.
#[derive(Debug)]
pub(crate) enum LexicalWrite {
    /// The publication is partial and must not change stored rows.
    Hold,
    /// Every file the publication holds, compared with the sources the store recorded: only
    /// a file whose source differs, or that one side lacks, is written.
    Whole,
    /// Every recorded or captured path, including paths with unchanged content.
    Refresh,
    /// The units one change set names, derived beside the parse.
    Change(LexicalChange),
    /// The paths one or several writes named, derived from the newest of their publications
    /// when the lane runs them.
    Paths(BTreeSet<ProjectPath>),
}

impl LexicalWrite {
    fn changed_paths(&self) -> Option<BTreeSet<ProjectPath>> {
        match self {
            Self::Change(change) => Some(change.replaced().iter().cloned().collect()),
            Self::Paths(paths) => Some(paths.clone()),
            Self::Hold | Self::Whole | Self::Refresh => None,
        }
    }

    /// Whether this write would leave the stored set exactly as it is, so the store owes
    /// nothing for it and no transaction opens.
    ///
    /// An empty change set and a build that kept its predecessor's revision reach this: the
    /// stamp already names the tree revision the candidate answers under.
    pub(crate) fn is_empty(&self) -> bool {
        match self {
            Self::Hold => true,
            Self::Whole | Self::Refresh => false,
            Self::Change(change) => change.is_empty(),
            Self::Paths(paths) => paths.is_empty(),
        }
    }

    /// Whether this write covers the whole tree.
    const fn is_whole(&self) -> bool {
        matches!(self, Self::Whole | Self::Refresh)
    }

    /// The write's form, as a record names it.
    const fn form(&self) -> &'static str {
        match self {
            Self::Hold => "hold",
            Self::Whole => "whole",
            Self::Refresh => "refresh",
            Self::Change(_) => "change",
            Self::Paths(_) => "paths",
        }
    }

    /// This write and a newer one as one write.
    ///
    /// A change replaces whole paths and writing it twice leaves what writing it once left,
    /// so the union of two writes' paths, derived from the newer publication, leaves the
    /// store exactly as running both in order would. A whole write on either side stays
    /// whole, and a union past [`LEXICAL_HELD_PATHS_MAX`] becomes one.
    fn merged_with(self, newer: Self) -> Self {
        if matches!(self, Self::Refresh) || matches!(newer, Self::Refresh) {
            return Self::Refresh;
        }
        let (Some(mut paths), Some(newer)) = (self.named_paths(), newer.named_paths()) else {
            return Self::Whole;
        };
        paths.extend(newer);
        if paths.len() > LEXICAL_HELD_PATHS_MAX {
            return Self::Whole;
        }
        Self::Paths(paths)
    }

    /// The paths this write names, or nothing for a whole write.
    fn named_paths(self) -> Option<BTreeSet<ProjectPath>> {
        match self {
            Self::Hold => Some(BTreeSet::new()),
            Self::Whole | Self::Refresh => None,
            Self::Change(change) => Some(change.replaced().iter().cloned().collect()),
            Self::Paths(paths) => Some(paths),
        }
    }
}

/// `change` without every unit whose `content` exceeds `unit_bytes_max`, beside the units
/// left out.
///
/// The store refuses a whole batch over one oversized unit, and a publication cannot wait
/// on an operator raising a bound the configuration does not expose. The unit is left out
/// of the lexical index instead: its file stays in the syntax index and keeps answering
/// `symbols` and symbol search, and only its text ranking is absent. The change keeps
/// every replaced path and recorded file key, so the stored units of a file whose one unit
/// grew past the bound are still deleted, and the file is not derived again until its
/// bytes change.
fn within_unit_bound(
    change: LexicalChange,
    unit_bytes_max: usize,
) -> (LexicalChange, Vec<IndexDocument>) {
    let (replaced, inserted, recorded) = change.into_parts();
    let (kept, left_out) = inserted
        .into_iter()
        .partition(|unit| unit.content().len() <= unit_bytes_max);
    (
        LexicalChange::new(replaced, kept).with_recorded(recorded),
        left_out,
    )
}

/// Records each unit one commit left out of the lexical index, once per build, in the
/// form `file left out of the index` takes.
fn record_units_left_out(left_out: &[IndexDocument], unit_bytes_max: usize) {
    for unit in left_out {
        rift_tracing::warn!(
            component = "index",
            operation = "index.build",
            path = unit.project_path().map_or("", ProjectPath::as_str),
            observed = unit.content().len(),
            maximum = unit_bytes_max,
            "lexical unit left out of the search index: its content exceeds the unit byte \
             bound; the file still answers symbols and symbol search"
        );
    }
}

/// The store one lexical lane writes: the workspace search index, or a test's stand-in.
pub(crate) trait LexicalStore: Send + Sync + 'static {
    fn accepts_repository_generations(&self) -> bool {
        false
    }

    /// What each stored file's rows were derived from under `derivation_revision`, or `None`
    /// when no stored row can be kept.
    fn recorded(
        &self,
        derivation_revision: &str,
    ) -> impl Future<Output = Result<Option<WorkspaceFileKeys<LexicalSource>>, RiftError>> + Send;

    /// Deletes every row and recorded file key, and stamps no publication under
    /// `derivation_revision`.
    fn clear(
        &self,
        derivation_revision: &str,
    ) -> impl Future<Output = Result<(), RiftError>> + Send;

    /// Applies `change` and stamps `stamp` in one transaction, replacing the documentation
    /// metadata with `documentation` when one is given and keeping it otherwise.
    fn apply(
        &self,
        change: &LexicalChange,
        stamp: &LexicalStamp,
        documentation: Option<&rift_index::DocumentationCollection>,
    ) -> impl Future<Output = Result<(), RiftError>> + Send;

    /// Indexes the oldest file rows the trigram index lacks in one bounded transaction, and
    /// answers what it indexed and how many rows it still lacks.
    fn index_trigrams(&self) -> impl Future<Output = Result<TrigramBatch, RiftError>> + Send;

    /// Carries the committed pages in the store's write-ahead log over into its file. It
    /// blocks on the file, beside the store's writers and readers.
    fn carry_log_over(&self) -> Result<(), RiftError>;
}

impl LexicalStore for SearchIndex {
    fn accepts_repository_generations(&self) -> bool {
        true
    }

    fn recorded(
        &self,
        derivation_revision: &str,
    ) -> impl Future<Output = Result<Option<WorkspaceFileKeys<LexicalSource>>, RiftError>> + Send
    {
        self.recorded_lexical_files(derivation_revision)
    }

    fn clear(
        &self,
        derivation_revision: &str,
    ) -> impl Future<Output = Result<(), RiftError>> + Send {
        self.clear_lexical(derivation_revision)
    }

    async fn apply(
        &self,
        change: &LexicalChange,
        stamp: &LexicalStamp,
        documentation: Option<&rift_index::DocumentationCollection>,
    ) -> Result<(), RiftError> {
        match documentation {
            Some(documentation) => {
                self.apply_lexical_with_documentation(change, stamp, documentation)
                    .await
            }
            None => self.apply_lexical(change, stamp).await,
        }
    }

    fn index_trigrams(&self) -> impl Future<Output = Result<TrigramBatch, RiftError>> + Send {
        SearchIndex::index_trigrams(self)
    }

    fn carry_log_over(&self) -> Result<(), RiftError> {
        SearchIndex::carry_log_over(self)
    }
}

/// The bounds one lexical lane writes under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(clippy::struct_field_names)]
pub(crate) struct LexicalLaneBounds {
    /// Content bytes one unit may carry before it is left out.
    pub(crate) unit_bytes_max: usize,
    /// Units one transaction writes, at most, whole files kept together.
    pub(crate) transaction_units_max: usize,
    /// Content bytes one transaction writes, at most, whole files kept together.
    pub(crate) transaction_bytes_max: usize,
}

impl LexicalLaneBounds {
    /// The bounds the lexical store's own limits name.
    pub(crate) fn of(limits: rift_index::LexicalIndexLimits) -> Self {
        Self {
            unit_bytes_max: usize::try_from(limits.unit_bytes_max()).unwrap_or(usize::MAX),
            transaction_units_max: limits.transaction_units_max(),
            transaction_bytes_max: limits.transaction_bytes_max(),
        }
    }
}

/// One write handed to the lane, with the publication it was derived for.
#[derive(Debug)]
struct LexicalCommit {
    write: LexicalWrite,
    head: CheckoutHead,
    /// The publication the write answers for. It names the tree revision the last
    /// transaction stamps, and derives the units the store is owed.
    published: Arc<PublishedWorkspace>,
    /// Every tree revision this write answers for once it lands, oldest first: its own,
    /// and those of the writes merged into it, at most [`LEXICAL_HELD_REVISIONS_MAX`].
    answers: VecDeque<String>,
    /// The count a sync that handed this write reads its files from.
    files: Option<Arc<rift_index::FileProgress>>,
}

impl LexicalCommit {
    fn new(write: LexicalWrite, published: Arc<PublishedWorkspace>) -> Self {
        let answers = VecDeque::from([published.reads.tree_revision().to_owned()]);
        Self {
            write,
            head: CheckoutHead::Current,
            published,
            answers,
            files: None,
        }
    }

    /// This write and a newer one as one write answering for both, beside the older
    /// publication the merge no longer needs.
    fn merged_with(self, newer: Self) -> (Self, Arc<PublishedWorkspace>) {
        let mut answers = self.answers;
        answers.extend(newer.answers);
        let past = answers.len().saturating_sub(LEXICAL_HELD_REVISIONS_MAX);
        answers.drain(..past);
        let merged = Self {
            write: self.write.merged_with(newer.write),
            head: newer.head,
            published: newer.published,
            answers,
            // One sync runs per workspace at a time: it holds the sync lock
            // (`index_management::claim_sync`) until it ends, so at most one held write
            // carries a count. A write merged into it is written by the same transaction
            // that sync waits for.
            files: newer.files.or(self.files),
        };
        (merged, self.published)
    }

    fn answers_for(&self, tree_revision: &str) -> bool {
        self.answers
            .iter()
            .any(|answered| answered == tree_revision)
    }
}

/// Where one tree revision stands with the lexical lane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LexicalCommitState {
    /// The write for it is held or running: the store holds it once that write lands.
    Committing,
    /// No write for it is held or running, and the store missed a commit for the reason
    /// `cause` renders: the next write compares every file the publication holds with
    /// the file keys the store recorded.
    Owed {
        /// The refused transaction's own rendering.
        cause: String,
    },
    /// No write for it is held or running, and nothing is owed: the store holds it, or has
    /// moved past it to a newer publication.
    Settled,
}

/// What the lane has been handed and not yet run, and what the store is owed.
#[derive(Debug, Default)]
struct LexicalBacklog {
    /// Whether the last trigram batch finished every row after the latest write.
    trigrams_ready: bool,
    /// The write waiting behind the running one. A write handed while one waits merges
    /// into it, so the lane holds one write however long the running one takes.
    held: Option<LexicalCommit>,
    /// The tree revisions the running write answers for, while one runs.
    running: Vec<String>,
    /// Number of completed turns, including failed writes.
    settled: u64,
    /// Whether the running write covers the whole tree, while one runs.
    running_whole: bool,
    /// Why the store missed a commit, while it has. The next write then compares every file
    /// its publication holds with the file keys the store recorded.
    whole_owed: Option<String>,
    /// Whether the lane's task has ended, so a later write has no one to run it.
    ended: bool,
    /// When the held write was first handed, while one is held: a merge keeps the
    /// instant of the write it merges into.
    held_since: Option<Instant>,
    /// When the lane took the running write, while one runs.
    running_since: Option<Instant>,
    /// The part the running write commits, counted from one, and how many parts it
    /// has, once its parts are derived.
    running_part: Option<(usize, usize)>,
}

impl LexicalBacklog {
    /// Holds `commit` for the task, merging it into the held write when there is one, and
    /// returns the publication the merge released.
    fn hand(&mut self, commit: LexicalCommit) -> Option<Arc<PublishedWorkspace>> {
        self.trigrams_ready = false;
        let Some(held) = self.held.take() else {
            self.held = Some(commit);
            self.held_since = Some(Instant::now());
            return None;
        };
        let (merged, released) = held.merged_with(commit);
        self.held = Some(merged);
        Some(released)
    }

    /// Takes the held write for the task, with whether a whole comparison is owed. The owed
    /// comparison becomes that write's responsibility: a failure hands it back through
    /// [`Self::owe_whole`].
    fn take_next(&mut self) -> Option<(LexicalCommit, bool)> {
        let commit = self.held.take()?;
        let whole_owed = self.whole_owed.take().is_some();
        self.running = commit.answers.iter().cloned().collect();
        self.running_whole = whole_owed || commit.write.is_whole();
        self.held_since = None;
        self.running_since = Some(Instant::now());
        self.running_part = None;
        Some((commit, whole_owed))
    }

    /// Records that the running write ended, success or failure.
    fn end_running(&mut self) {
        self.settled = self.settled.wrapping_add(1);
        self.running.clear();
        self.running_whole = false;
        self.running_since = None;
        self.running_part = None;
    }

    /// Whether a write of the whole tree runs, is held, or is owed.
    fn whole_unwritten(&self) -> bool {
        self.whole_owed.is_some() || self.writing_whole()
    }

    /// A failed write is owed, but has no worker to wait for.
    fn writing_whole(&self) -> bool {
        self.running_whole
            || self
                .held
                .as_ref()
                .is_some_and(|commit| commit.write.is_whole())
    }

    /// Records that the store missed a commit for the reason `cause` renders, so the next
    /// write compares its whole publication with what the store recorded.
    fn owe_whole(&mut self, cause: String) {
        self.whole_owed = Some(cause);
    }

    /// Where `tree_revision` stands: held or running, missed, or settled.
    fn state_of(&self, tree_revision: &str) -> LexicalCommitState {
        let running = self
            .running
            .iter()
            .any(|answered| answered == tree_revision);
        let held = self
            .held
            .as_ref()
            .is_some_and(|commit| commit.answers_for(tree_revision));
        if running || held {
            return LexicalCommitState::Committing;
        }
        match &self.whole_owed {
            Some(cause) => LexicalCommitState::Owed {
                cause: cause.clone(),
            },
            None => LexicalCommitState::Settled,
        }
    }

    /// Where `tree_revision` stands, with what the lane was doing when that was read.
    fn report_of(&self, tree_revision: &str) -> LexicalCommitReport {
        let now = Instant::now();
        let running = !self.running.is_empty();
        let write = if self
            .running
            .iter()
            .any(|answered| answered == tree_revision)
        {
            Some("running")
        } else if self
            .held
            .as_ref()
            .is_some_and(|commit| commit.answers_for(tree_revision))
        {
            Some("held")
        } else {
            None
        };
        LexicalCommitReport {
            state: self.state_of(tree_revision),
            write,
            held_for: self
                .held
                .as_ref()
                .and(self.held_since)
                .map(|since| now.saturating_duration_since(since)),
            running_for: self
                .running_since
                .filter(|_| running)
                .map(|since| now.saturating_duration_since(since)),
            running_part: self.running_part.filter(|_| running),
        }
    }
}

/// Where one tree revision stands with the lexical lane, and what the lane was doing when
/// that was read, from one read of its backlog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LexicalCommitReport {
    pub(crate) state: LexicalCommitState,
    /// Which write answers for the revision, `running` or `held`, while one does.
    write: Option<&'static str>,
    /// How long the held write has waited for the lane, while one is held.
    held_for: Option<Duration>,
    /// How long the running write has run, while one runs.
    running_for: Option<Duration>,
    /// The part the running write commits, counted from one, and how many parts it has.
    running_part: Option<(usize, usize)>,
}

impl LexicalCommitReport {
    /// A settled report for tests of commit diagnostics.
    #[cfg(test)]
    const fn settled() -> Self {
        Self {
            state: LexicalCommitState::Settled,
            write: None,
            held_for: None,
            running_for: None,
            running_part: None,
        }
    }

    /// Logs why a search for `tree_revision` answered without the lexical ranking, when
    /// this report's state is the reason: a commit held or running, or one the store
    /// missed. A settled state logs nothing.
    pub(crate) fn record_unranked(&self, tree_revision: &str) {
        let (commit_state, cause) = match &self.state {
            LexicalCommitState::Committing => ("committing", None),
            LexicalCommitState::Owed { cause } => ("owed", Some(cause.as_str())),
            LexicalCommitState::Settled => return,
        };
        rift_tracing::info!(
            component = "search",
            operation = "search.commit",
            tree_revision,
            commit_state,
            cause,
            write = self.write,
            held_ms = self.held_for.map(|held| held.as_millis()),
            running_ms = self.running_for.map(|running| running.as_millis()),
            part = self.running_part.map(|(part, _)| part),
            parts = self.running_part.map(|(_, parts)| parts),
            "search answered without the lexical ranking for a tree revision the lexical lane \
             has not committed"
        );
    }
}

#[cfg(test)]
type HeldColdBatch = (
    usize,
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);

/// The backlog and the wake-ups the lane's handles and its task share.
#[derive(Debug, Default)]
struct LexicalQueue {
    #[cfg(test)]
    first_base: OnceLock<WorkspaceRevision>,
    #[cfg(test)]
    pauses: SyncMutex<VecDeque<HeldColdBatch>>,
    backlog: SyncMutex<LexicalBacklog>,
    /// Coalesce saves behind a whole write into one waiter for the latest HEAD.
    comparison_waiter: Arc<tokio::sync::Mutex<()>>,
    /// Written once before assembly hands the lane a publication.
    counts_target: OnceLock<IndexCountsTarget>,
    /// Requests that can start as soon as the first write lands.
    activity: OnceLock<Arc<crate::http::IdleTracker>>,
    /// Wakes the task when a write lands.
    handed: Notify,
    /// Wakes every waiter when a commit lands: a write ended, success or failure, or a
    /// merge moved the revisions a held write answers for. Each can move some tree
    /// revision out of `Committing`, which is what a waiter reads again.
    landed: Notify,
}

/// A named write after a whole publication can replace its paths before the
/// generation becomes visible. Leave it queued until the stage commits. If the
/// stage fails, the lane still owes the whole write.
#[derive(Debug)]
struct QueuedEdits<'a> {
    queue: &'a LexicalQueue,
    configuration: &'a ConfigurationState,
}

#[cfg(test)]
impl LexicalQueue {
    async fn pause_before(&self, turn: usize) {
        let hold = self
            .pauses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop_front_if(|(at, _, _)| *at == turn);
        if let Some((_, arrived, release)) = hold {
            let _ = arrived.send(());
            let _ = release.await;
        }
    }
}

impl rift_index::repository_generation::PublicationEdits for QueuedEdits<'_> {
    fn visible(&self) {
        self.queue.landed.notify_waiters();
    }

    fn pending(
        &self,
        revision: &WorkspaceRevision,
        commit: Option<&str>,
    ) -> Option<(Arc<rift_index::WorkspaceIndex>, BTreeSet<ProjectPath>)> {
        let mut backlog = self.queue.locked();
        let held = backlog.held.as_mut()?;
        // A save across a branch change keeps its place for the next checkout.
        let CheckoutHead::Captured(captured) = &held.head else {
            return None;
        };
        if captured.as_deref() != commit
            || held.write.is_whole()
            || held.published.reads.workspace_revision() == revision
            || self
                .configuration
                .index_configuration_differs(&held.published.configuration)
        {
            return None;
        }
        // Keep the publication queued for settlement. On failure the lane
        // owes a full comparison. Only later paths need another replacement.
        let paths = std::mem::replace(&mut held.write, LexicalWrite::Hold).named_paths()?;
        Some((held.published.reads.workspace_index_handle(), paths))
    }
}

impl LexicalQueue {
    fn locked(&self) -> std::sync::MutexGuard<'_, LexicalBacklog> {
        self.backlog
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The lexical lane: one long-lived task owning every write to the lexical index, and the
/// handle a publication hands its write to.
///
/// A publication hands its write over and returns. The lane runs one write at a time:
/// `SQLite` would otherwise meet two rebuilds' writes as contention rather than as an
/// order. A request that captures a publication before its write lands waits for the
/// landing under `server.timeouts.index`, and answers from identifier matching,
/// saying so, only once that budget runs out.
///
/// The lane holds one write behind the running one. A write handed while one waits merges
/// into it: the population lane coalesces the same way, running the newest publication
/// rather than a backlog of superseded ones, and a merged write answers for every revision
/// it absorbed. A burst of publications therefore costs one write per lane turn however
/// long it runs, and a missed commit costs a comparison of every file with the file keys
/// the store recorded, never a rewrite of every row.
///
/// Every write runs in transactions of at most [`LexicalLaneBounds::transaction_units_max`]
/// units and [`LexicalLaneBounds::transaction_bytes_max`] bytes, and only the last one makes
/// the tree readable. In a workspace without Git, every part before it stamps no
/// publication: a reader meets no tree rather than a mix of two, and the next start keeps
/// those parts. In a Git repository, a write past either bound is staged as a generation no
/// checkout names: a reader keeps the generation before it, the other worktrees' writes
/// take their turns in between, and a stopped write starts again.
///
/// Between writes the lane indexes the file rows the trigram index lacks, one transaction
/// under the same two bounds at a time, and a held write always runs before the next one.
/// Reads wait for those transactions within their request deadline before selecting rows.
#[derive(Clone, Debug)]
pub(crate) struct LexicalLane {
    queue: Arc<LexicalQueue>,
}

impl LexicalLane {
    /// A sync must leave the worker to a queued edit. A whole publication
    /// can itself be waiting for this sync's seed lock.
    pub(crate) async fn edits_first(&self) {
        // Only the running and held writes at entry can delay this batch.
        // A stream of later saves must not keep the seed lock forever.
        let (start, count) = {
            let queue = self.queue.locked();
            (
                queue.settled,
                u64::from(!queue.running.is_empty()) + u64::from(queue.held.is_some()),
            )
        };
        loop {
            let landed = self.landed();
            {
                let queue = self.queue.locked();
                if queue.ended
                    || queue.whole_unwritten()
                    || queue.settled.wrapping_sub(start) >= count
                {
                    return;
                }
            }
            landed.await;
        }
    }

    pub(crate) fn track_reads(&self, activity: Arc<crate::http::IdleTracker>) {
        self.queue
            .activity
            .set(activity)
            .expect("one workspace per lane");
    }

    /// Give requests woken by the commit a turn before either background
    /// task takes the writer. Count the whole request, including the gaps
    /// between its workers. Continuous traffic cannot postpone work forever.
    async fn first_reads(&self) {
        if let Some(activity) = self.queue.activity.get() {
            let calm = crate::collection_gate::CALM_TIME;
            tokio::time::sleep(calm).await;
            activity.settled(READS_WAIT_MAX.saturating_sub(calm)).await;
        }
    }

    /// Spawns the lane's task over `index` and returns the handle a publication hands its
    /// write to. `analyzer_revision` names the build deriving the rows.
    ///
    /// The task ends when the server does, racing the same cancellation token the index
    /// supervisor runs under. A write handed over after that is dropped with a debug line:
    /// no later search reads the store it would have written.
    pub(crate) fn spawn(
        index: Arc<SearchIndex>,
        collection: CollectionLane,
        cancellation: CancellationToken,
        analyzer_revision: Arc<str>,
    ) -> Self {
        let bounds = LexicalLaneBounds::of(index.lexical_limits());
        Self::spawn_over(index, bounds, collection, cancellation, analyzer_revision)
    }

    /// Spawns the lane's task over any [`LexicalStore`], writing under `bounds`. Units the
    /// lane derives itself are derived on `collection`.
    pub(crate) fn spawn_over<Store: LexicalStore>(
        store: Arc<Store>,
        bounds: LexicalLaneBounds,
        collection: CollectionLane,
        cancellation: CancellationToken,
        analyzer_revision: Arc<str>,
    ) -> Self {
        let queue = Arc::new(LexicalQueue::default());
        let task = LexicalTask {
            store,
            collection,
            queue: Arc::clone(&queue),
            bounds,
            cancellation,
            analyzer_revision,
        };
        tokio::spawn(rift_tracing::Span::current().instrument(task.run()));
        Self { queue }
    }

    /// Records each committed publication's totals in this workspace's state directory.
    pub(crate) fn record_counts_in(
        &self,
        directory: PathBuf,
        election: Option<Weak<crate::ElectionGuard>>,
    ) {
        let _ = self.queue.counts_target.set(IndexCountsTarget {
            directory,
            election,
            #[cfg(test)]
            held: None,
        });
    }

    /// Hands `write` to the lane for `published` and returns, never awaiting the
    /// transaction.
    ///
    /// A write that changes nothing is dropped unless the store is owed a comparison: the
    /// stored stamp already names the tree revision `published` answers under. A write
    /// handed while another waits merges into it, and the waiters on [`Self::landed`] are
    /// woken to read the revisions the merged write answers for.
    ///
    /// Answers `false` when the lane has ended and drops the write; every other case,
    /// including a write that owes nothing, answers `true`.
    pub(crate) fn request(&self, write: LexicalWrite, published: Arc<PublishedWorkspace>) -> bool {
        self.hand(LexicalCommit::new(write, published))
    }

    /// Hands `write` as [`Self::request`] does, counting the files it writes in `files`,
    /// which a sync reads while it waits for this write.
    pub(crate) fn request_counted(
        &self,
        write: LexicalWrite,
        published: Arc<PublishedWorkspace>,
        files: Arc<rift_index::FileProgress>,
    ) -> bool {
        let mut commit = LexicalCommit::new(write, published);
        commit.files = Some(files);
        self.hand(commit)
    }

    fn hand(&self, commit: LexicalCommit) -> bool {
        let LexicalCommit {
            write,
            published,
            files,
            ..
        } = &commit;
        // A write the lane drops writes nothing: its artifact and row steps hold no file.
        let nothing_written = || {
            if let Some(files) = files {
                files.skip(rift_index::WriteStep::Artifacts);
                files.skip(rift_index::WriteStep::Rows);
            }
        };
        if published.preparation.is_some() {
            nothing_written();
            return true;
        }
        let tree_revision = published.reads.tree_revision().to_owned();
        let mut backlog = self.queue.locked();
        if backlog.ended {
            drop(backlog);
            rift_tracing::debug!(
                component = "search",
                operation = "search.commit",
                tree_revision,
                "the lexical lane has ended, so this publication is not committed"
            );
            return false;
        }
        if write.is_empty() && backlog.whole_owed.is_none() {
            drop(backlog);
            nothing_written();
            return true;
        }
        let released = backlog.hand(commit);
        drop(backlog);
        rift_tracing::info!(
            component = "search",
            operation = "search.commit",
            tree_revision,
            "lexical commit handed"
        );
        if released.is_some() {
            rift_tracing::debug!(
                component = "search",
                operation = "search.commit",
                tree_revision,
                "the lexical lane merged this write into the one it holds"
            );
            self.queue.landed.notify_waiters();
        }
        drop(released);
        self.queue.handed.notify_one();
        true
    }

    /// Where `tree_revision` stands with the lane, for a search that found the store
    /// holding another tree.
    #[cfg(test)]
    pub(crate) fn commit_state(&self, tree_revision: &str) -> LexicalCommitState {
        self.queue.locked().state_of(tree_revision)
    }

    /// Where `tree_revision` stands with the lane, for a search that found the store
    /// holding another tree, with what the lane was doing when that was read, from one
    /// read of the backlog.
    pub(crate) fn commit_report(&self, tree_revision: &str) -> LexicalCommitReport {
        self.queue.locked().report_of(tree_revision)
    }

    /// Waits for the write that answers for this revision, even if it merges
    /// into a later one. Reports the cause if the store missed the write.
    pub(crate) async fn write_finished(
        &self,
        revision: &str,
        operation: &'static str,
    ) -> Result<(), RiftError> {
        loop {
            let landed = self.landed();
            match self.commit_report(revision).state {
                LexicalCommitState::Settled => return Ok(()),
                LexicalCommitState::Owed { cause } => {
                    return Err(crate::index_management::unavailable(operation, cause));
                }
                LexicalCommitState::Committing => landed.await,
            }
        }
    }

    /// Whether a write of the whole tree runs, is held, or is owed: the store then lacks
    /// rows of any number of files for as long as that write takes.
    pub(crate) fn whole_unwritten(&self) -> bool {
        self.queue.locked().whole_unwritten()
    }

    /// Whether the trigram batches have indexed every row handed to the lane.
    pub(crate) fn trigrams_ready(&self) -> bool {
        self.queue.locked().trigrams_ready
    }

    /// A wake-up for the lane's next landing: a write's end, success or failure, or a
    /// merge into the held write, or a trigram batch.
    ///
    /// Created before [`Self::commit_report`] is read, it cannot miss a landing between
    /// that read and its await: tokio's `Notified` "is guaranteed to receive wakeups
    /// from `notify_waiters()` as soon as it has been created, even if it has not yet
    /// been polled".
    pub(crate) fn landed(&self) -> Notified<'_> {
        self.queue.landed.notified()
    }

    /// Whether the lane's task has ended, which a cancelled token causes.
    #[cfg(test)]
    pub(crate) fn has_ended(&self) -> bool {
        self.queue.locked().ended
    }

    /// Whether the store is owed a whole comparison right now.
    #[cfg(test)]
    pub(crate) fn owes_whole(&self) -> bool {
        self.queue.locked().whole_owed.is_some()
    }
}

/// The write one candidate owes the lexical index, handed to the lane once the candidate
/// publishes, under the same linearization publication takes, so the lane runs writes in
/// publication order.
pub(crate) struct LexicalHandoff {
    lane: LexicalLane,
    write: LexicalWrite,
    head: CheckoutHead,
}

impl LexicalHandoff {
    pub(crate) const fn new(lane: LexicalLane, write: LexicalWrite) -> Self {
        Self {
            lane,
            write,
            head: CheckoutHead::Current,
        }
    }

    /// Hands the write to the lane for `published`, the candidate that just became
    /// current.
    fn hand_over(self, published: Arc<PublishedWorkspace>) {
        if matches!(self.head, CheckoutHead::Captured(_)) {
            let mut commit = LexicalCommit::new(self.write, published);
            commit.head = self.head;
            self.lane.hand(commit);
        } else {
            self.lane.request(self.write, published);
        }
    }
}

/// The lane's task: takes each held write in order and runs it.
struct LexicalTask<Store> {
    store: Arc<Store>,
    collection: CollectionLane,
    queue: Arc<LexicalQueue>,
    bounds: LexicalLaneBounds,
    cancellation: CancellationToken,
    analyzer_revision: Arc<str>,
}

/// The counts file shares the lexical writer's election, including during its last write.
#[derive(Clone, Debug)]
struct IndexCountsTarget {
    directory: PathBuf,
    election: Option<Weak<crate::ElectionGuard>>,
    /// Holds the counting until a test sends or drops the other end.
    #[cfg(test)]
    held: Option<Arc<SyncMutex<std::sync::mpsc::Receiver<()>>>>,
}

#[cfg(test)]
impl IndexCountsTarget {
    fn wait_while_held(&self) {
        if let Some(held) = &self.held {
            let _ = held
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .recv();
        }
    }
}

/// The counts of one publication, and where they are recorded, while they are made.
type CountedPublication =
    tokio::task::JoinHandle<(IndexCountsTarget, crate::index_management::IndexCounts)>;

/// Counts the symbols and edges of `reads` on the blocking pool, beside the write that
/// commits them.
fn count_published(
    target: IndexCountsTarget,
    reads: Arc<ReadService>,
    lane: crate::blocking::CollectionLane,
) -> CountedPublication {
    tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        target.wait_while_held();
        let counts =
            lane.blocking_analysis(|| crate::index_management::IndexCounts::capture(&reads));
        (target, counts)
    })
}

/// Writes the counts once they are made. A count or a write that failed is a warning: the
/// commit stands without it.
async fn write_published_counts(counted: CountedPublication) {
    let (target, counts) = match counted.await {
        Ok(counted) => counted,
        Err(error) => {
            rift_tracing::warn!(
                component = "search",
                operation = "search.commit",
                %error,
                "could not count the indexed symbols and edges"
            );
            return;
        }
    };
    let election = match target.election {
        Some(guard) => {
            let Some(guard) = guard.upgrade() else { return };
            Some(guard)
        }
        None => None,
    };
    let result = tokio::task::spawn_blocking(move || {
        let result = crate::index_management::write_counts(&target.directory, &counts);
        drop(election);
        result
    })
    .await
    .map_err(|error| crate::index_management::unavailable("record index totals", error))
    .and_then(std::convert::identity);
    if let Err(error) = result {
        rift_tracing::warn!(
            component = "search",
            operation = "search.commit",
            %error,
            "could not record the indexed symbol and edge totals"
        );
    }
}

/// The lane task's next piece of work.
enum LaneTurn {
    /// A held write, and whether the store is owed a whole comparison.
    Write(LexicalCommit, bool),
    /// One batch of the file rows the trigram index lacks, while no write is held.
    Trigrams,
}

impl<Store: LexicalStore> LexicalTask<Store> {
    /// Runs held writes, and trigram batches while no write is held, until the token is
    /// cancelled, then marks the lane ended.
    ///
    /// The lane starts owing a trigram batch: a store this process opened may hold rows an
    /// earlier process wrote and stopped before indexing. Every write owes one after it,
    /// since each file row it stored waits for the trigram index. A held write always runs
    /// before the next batch, so a batch delays a write by one bounded transaction at most.
    async fn run(self) {
        let mut trigrams_owed = true;
        let mut repository_base = None;
        while let Some(turn) = self.next_turn(trigrams_owed).await {
            match turn {
                LaneTurn::Write(commit, whole_owed) => {
                    repository_base = self.write(commit, whole_owed, repository_base).await;
                    trigrams_owed = true;
                }
                LaneTurn::Trigrams => trigrams_owed = self.index_trigrams().await,
            }
        }
        self.queue.locked().ended = true;
    }

    /// Runs one held write, then wakes the waiters on [`LexicalLane::landed`] once the
    /// backlog records its end, success or failure.
    async fn write(
        &self,
        commit: LexicalCommit,
        whole_owed: bool,
        repository_base: Option<WorkspaceRevision>,
    ) -> Option<WorkspaceRevision> {
        let tree_revision = commit.published.reads.tree_revision().to_owned();
        rift_tracing::info!(
            component = "search",
            operation = "search.commit",
            tree_revision,
            phase = "start",
            "lexical commit committing"
        );
        let counted = self.queue.counts_target.get().map(|target| {
            count_published(
                target.clone(),
                Arc::clone(&commit.published.reads),
                self.collection.clone(),
            )
        });
        let outcome = self.transaction(commit, whole_owed, repository_base).await;
        let next_base = outcome.as_ref().ok().copied().flatten();
        #[cfg(test)]
        if let Some(base) = next_base {
            let _ = self.queue.first_base.set(base);
        }
        // A refused commit already recorded its cause, which the store is now owed.
        if outcome.is_ok() {
            if let Some(counted) = counted {
                write_published_counts(counted).await;
            }
            rift_tracing::info!(
                component = "search",
                operation = "search.commit",
                tree_revision,
                outcome = "ok",
                "lexical commit settled"
            );
        }
        let mut backlog = self.queue.locked();
        backlog.end_running();
        if let Err(error) = outcome {
            backlog.owe_whole(error.to_string());
        }
        drop(backlog);
        self.queue.landed.notify_waiters();
        next_base
    }

    /// Waits for the next held write, or for the token; a trigram batch when no write is
    /// held and one is owed; nothing once the token is cancelled.
    async fn next_turn(&self, trigrams_owed: bool) -> Option<LaneTurn> {
        loop {
            if self.cancellation.is_cancelled() {
                return None;
            }
            if let Some((commit, whole_owed)) = self.queue.locked().take_next() {
                return Some(LaneTurn::Write(commit, whole_owed));
            }
            if trigrams_owed {
                return Some(LaneTurn::Trigrams);
            }
            tokio::select! {
                () = self.cancellation.cancelled() => return None,
                () = self.queue.handed.notified() => {}
            }
        }
    }

    /// Runs one trigram batch on its own task, as a write's parts run, and answers whether
    /// the trigram index still lacks rows.
    ///
    /// A refused batch leaves reads waiting for readiness until their deadline. The next
    /// lexical write retries the batch.
    async fn index_trigrams(&self) -> bool {
        let store = Arc::clone(&self.store);
        let running = tokio::spawn(async move { store.index_trigrams().await });
        match self.store_answer(running).await {
            Ok(batch) => {
                rift_tracing::debug!(
                    component = "search",
                    operation = "search.commit",
                    indexed = batch.indexed(),
                    pending = batch.pending(),
                    "the trigram index took a batch of file rows"
                );
                let pending = batch.pending() > 0;
                let caught_up = {
                    let mut backlog = self.queue.locked();
                    backlog.trigrams_ready =
                        !pending && backlog.held.is_none() && backlog.running.is_empty();
                    backlog.trigrams_ready
                };
                self.queue.landed.notify_waiters();
                if caught_up {
                    self.carry_log_over();
                }
                pending
            }
            Err(error) => {
                if !self.cancellation.is_cancelled() {
                    rift_tracing::warn!(
                        component = "search",
                        operation = "search.commit",
                        error = %error,
                        "the trigram index could not take a batch of file rows; reads wait \
                         for readiness and the next lexical write retries"
                    );
                }
                false
            }
        }
    }

    /// Carries the store's log over on the blocking pool, once no write is held. The lane
    /// goes on beside it, so a write handed meanwhile runs at once. Without it, a later
    /// commit carries the log over.
    fn carry_log_over(&self) {
        let store = Arc::clone(&self.store);
        drop(tokio::task::spawn_blocking(move || {
            if let Err(error) = store.carry_log_over() {
                rift_tracing::debug!(
                    component = "search",
                    operation = "search.commit",
                    error = %error,
                    "the store's log could not be carried over"
                );
            }
        }));
    }

    /// Runs one write: derives the change it owes, then commits it in parts, the last one
    /// stamping the publication and writing its documentation metadata.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the change could not be derived, when a part failed in
    /// the store, when its task ended without an answer, or when the lane was cancelled
    /// while it ran. Every one leaves the store owing a whole comparison.
    ///
    /// # Cancel safety
    ///
    /// The lane's token cancels the part running, never the other way round: the lane
    /// aborts the part's task and waits for the abort to land before it answers. The abort
    /// drops the store's future, and with it the write turn it holds and the driver's
    /// `Transaction`, whose drop sends `ROLLBACK` to its connection's task without waiting
    /// for it (`toasty::db::Transaction`: "If dropped without calling commit or rollback,
    /// the transaction is automatically rolled back"). The connection runs the rollback
    /// after the statement it is executing, so the write turn frees within one statement's
    /// time. The parts already committed stay: each recorded its paths' file keys with their
    /// rows and stamped no publication, so the next start's comparison
    /// (`RebuildRequest::initial` publishes a whole write) writes only the paths the
    /// interrupted write did not reach.
    async fn transaction(
        &self,
        commit: LexicalCommit,
        whole_owed: bool,
        repository_base: Option<WorkspaceRevision>,
    ) -> Result<Option<WorkspaceRevision>, RiftError> {
        let LexicalCommit {
            write,
            published,
            files,
            head,
            ..
        } = commit;
        let files = files.unwrap_or_default();
        let tree_revision = published.reads.tree_revision().to_owned();
        let derivation = derivation_revision(&self.analyzer_revision, &published.configuration);
        let write = if whole_owed && !matches!(write, LexicalWrite::Refresh) {
            LexicalWrite::Whole
        } else {
            write
        };
        let form = write.form();
        if self.store.accepts_repository_generations() {
            let reads = Arc::clone(&published.reads);
            let policy = derivation.clone();
            let (bounds, transaction) = self.publication_bounds();
            let refresh = matches!(write, LexicalWrite::Refresh);
            let queue = Arc::clone(&self.queue);
            let configuration = published.configuration.clone();
            let whole = write.is_whole();
            let changed = repository_base.and_then(|base| Some((base, write.changed_paths()?)));
            let visibility = published.configuration.source_visibility();
            let commits_max = published.configuration.revisions_max();
            let counted = Arc::clone(&files);
            #[cfg(test)]
            let mut turns = 0..;
            let shared = self
                .collection
                .run_steps(
                    "repository index publication",
                    self.cancellation.clone(),
                    || {
                        #[cfg(test)]
                        let turn = turns.next().expect("next publication turn");
                        async move {
                            #[cfg(test)]
                            if whole {
                                self.queue.pause_before(turn).await;
                            }
                            Ok(None)
                        }
                    },
                    move |token, _, capacity| async move {
                        let edits = QueuedEdits {
                            queue: &queue,
                            configuration: &configuration,
                        };
                        let work = rift_index::repository_generation::PublicationWork {
                            edits: whole.then_some(&edits),
                            pool: None,
                            capacity: Some(&capacity),
                            transaction,
                        };
                        reads
                            .workspace_index()
                            .publish_in_turns(
                                &policy,
                                (bounds, work),
                                refresh,
                                changed.as_ref().map(|(base, paths)| (base, paths)),
                                (&visibility, commits_max),
                                (&counted, || token.is_cancelled(), head),
                            )
                            .await
                    },
                )
                .await
                .inspect_err(|error| record_commit_failure(&tree_revision, form, error))?;
            if shared.is_some() {
                drop(tokio::task::spawn_blocking(move || drop(published)));
                return Ok(shared);
            }
        }
        let documentation = published.reads.documentation_snapshot();
        // A store without repository generations derives no static replay facts per file.
        files.skip(rift_index::WriteStep::Artifacts);
        let (parts, left_out) = self
            .derived_parts(write, published, &derivation)
            .await
            .inspect_err(|error| record_commit_failure(&tree_revision, form, error))?;
        record_units_left_out(&left_out, self.bounds.unit_bytes_max);
        self.commit_parts(
            parts,
            &documentation,
            (&tree_revision, &derivation),
            (form, &files),
        )
        .await?;
        Ok(None)
    }

    fn publication_bounds(
        &self,
    ) -> (
        rift_index::repository_generation::RepositoryLexicalBounds,
        rift_index::repository_generation::TransactionBounds,
    ) {
        let bounds = rift_index::repository_generation::RepositoryLexicalBounds {
            unit_bytes_max: self.bounds.unit_bytes_max,
        };
        let transaction = rift_index::repository_generation::TransactionBounds {
            units_max: self.bounds.transaction_units_max,
            bytes_max: self.bounds.transaction_bytes_max,
        };
        (bounds, transaction)
    }

    /// Commits `parts` in order, each as one transaction; the last stamps the publication
    /// `tree_revision` names and writes `documentation`.
    async fn commit_parts(
        &self,
        parts: Vec<LexicalChange>,
        documentation: &Arc<rift_index::DocumentationCollection>,
        (tree_revision, derivation): (&str, &str),
        (form, files): (&'static str, &rift_index::FileProgress),
    ) -> Result<(), RiftError> {
        // A source selection or resolved reference can change metadata without changing
        // lexical documents, so the last part stamps and writes metadata even when empty.
        let count = parts.len();
        let last = count.saturating_sub(1);
        files.grow(
            rift_index::WriteStep::Rows,
            parts.iter().map(|part| part.recorded().len()).sum(),
        );
        for (index, part) in parts.into_iter().enumerate() {
            self.queue.locked().running_part = Some((index.saturating_add(1), count));
            // A part commits as one transaction, so its files count together once it does.
            let written = part.recorded().len();
            let closing = index == last;
            let stamp = if closing {
                LexicalStamp::published(tree_revision, derivation)
            } else {
                LexicalStamp::unpublished(derivation)
            };
            let documentation = closing.then(|| Arc::clone(documentation));
            self.part(part, stamp, documentation, tree_revision, form)
                .await?;
            files.advance(rift_index::WriteStep::Rows, written);
        }
        Ok(())
    }

    /// The change `write` owes the store for `published`.
    ///
    /// A change set's units were derived beside the parse. Named paths are derived here from
    /// the newest publication, on the worker pool. A whole write reads the sources the
    /// store recorded under `derivation_revision` and compares every file `published` holds
    /// with them, so only a file whose bytes or reading moved, or that one side lacks, is
    /// derived; a store holding rows another derivation wrote is cleared first, and every
    /// file then reads as added.
    async fn derived_parts(
        &self,
        write: LexicalWrite,
        published: Arc<PublishedWorkspace>,
        derivation_revision: &str,
    ) -> Result<(Vec<LexicalChange>, Vec<IndexDocument>), RiftError> {
        let recorded = if write.is_whole() {
            self.recorded_or_cleared(derivation_revision).await?
        } else {
            WorkspaceFileKeys::default()
        };
        // Derive and partition on the same worker. A writer that has cleared
        // the store should not queue a second time before its first apply.
        let bounds = self.bounds;
        self.collection
            .run_with_cancellation(
                "lexical unit derivation",
                self.cancellation.clone(),
                move |token| {
                    let change = match write {
                        LexicalWrite::Hold => LexicalChange::default(),
                        LexicalWrite::Change(change) => change,
                        LexicalWrite::Paths(paths) => published.reads.lexical_change_for(&paths),
                        LexicalWrite::Whole => {
                            let current = published.reads.lexical_sources();
                            let changes = PathChanges::between(&recorded, &current);
                            published.reads.lexical_change(&changes)
                        }
                        LexicalWrite::Refresh => {
                            let current = published.reads.lexical_sources();
                            let paths: BTreeSet<_> = recorded
                                .iter()
                                .chain(current.iter())
                                .map(|(path, _)| path)
                                .collect();
                            published.reads.lexical_change_for(paths)
                        }
                    };
                    if token.is_cancelled() {
                        return errors::server::read_cancelled().fail();
                    }
                    let (change, left_out) = within_unit_bound(change, bounds.unit_bytes_max);
                    let parts = change.into_parts_within(
                        bounds.transaction_units_max,
                        bounds.transaction_bytes_max,
                    );
                    Ok((parts, left_out))
                },
            )
            .await
    }

    /// The sources the store recorded under `derivation_revision`, or none once a store
    /// holding rows another derivation wrote has been cleared.
    async fn recorded_or_cleared(
        &self,
        derivation_revision: &str,
    ) -> Result<WorkspaceFileKeys<LexicalSource>, RiftError> {
        let store = Arc::clone(&self.store);
        let derivation = derivation_revision.to_owned();
        let running = tokio::spawn(async move {
            if let Some(recorded) = store.recorded(&derivation).await? {
                return Ok(recorded);
            }
            store.clear(&derivation).await?;
            Ok(WorkspaceFileKeys::default())
        });
        self.store_answer(running).await
    }

    /// Runs one part as one transaction, under the deadline its unit count derives.
    ///
    /// The transaction runs on its own task: the store executes its statements inline,
    /// so the lane's own task could not observe the deadline while running them. The lane
    /// keeps waiting past the deadline - it records the delay and lets the transaction
    /// end - because a second transaction would only queue behind this one on the
    /// database's write turn.
    async fn part(
        &self,
        part: LexicalChange,
        stamp: LexicalStamp,
        documentation: Option<Arc<rift_index::DocumentationCollection>>,
        tree_revision: &str,
        form: &'static str,
    ) -> Result<(), RiftError> {
        let deadline = commit_deadline(part.replaced().len().saturating_add(part.inserted().len()));
        let store = Arc::clone(&self.store);
        let mut running =
            tokio::spawn(async move { store.apply(&part, &stamp, documentation.as_deref()).await });
        let ended = tokio::select! {
            ended = wait_for_transaction(&mut running, tree_revision, form, deadline) => ended,
            () = self.cancellation.cancelled() => {
                abort_transaction(running).await;
                return errors::server::read_unavailable()
                    .operation("lexical index commit")
                    .detail("the lexical lane ended while the transaction ran")
                    .fail();
            }
        };
        let outcome = match ended {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(error)) => errors::server::read_unavailable()
                .operation("lexical index commit")
                .detail(error.detail())
                .error(),
            Err(_) => errors::server::read_unavailable()
                .operation("lexical index commit")
                .detail("the lexical transaction's task ended without an answer")
                .error(),
        };
        record_commit_failure(tree_revision, form, &outcome);
        Err(outcome)
    }

    /// Waits for one store call running on its own task, aborting it when the lane's token
    /// is cancelled first.
    async fn store_answer<T: Send + 'static>(
        &self,
        mut running: JoinHandle<Result<T, RiftError>>,
    ) -> Result<T, RiftError> {
        tokio::select! {
            ended = &mut running => match ended {
                Ok(Ok(answer)) => Ok(answer),
                Ok(Err(error)) => errors::server::read_unavailable()
                    .operation("lexical index commit")
                    .detail(error.detail())
                    .fail(),
                Err(_) => errors::server::read_unavailable()
                    .operation("lexical index commit")
                    .detail("the lexical store's task ended without an answer")
                    .fail(),
            },
            () = self.cancellation.cancelled() => {
                abort_transaction(running).await;
                errors::server::read_unavailable()
                    .operation("lexical index commit")
                    .detail("the lexical lane ended while the store ran")
                    .fail()
            }
        }
    }
}

/// Waits for a transaction, recording its diagnostic deadline once without ending the wait.
/// The caller races this entire future against cancellation, including the delayed wait.
async fn wait_for_transaction(
    running: &mut JoinHandle<Result<(), RiftError>>,
    tree_revision: &str,
    form: &'static str,
    deadline: Duration,
) -> Result<Result<(), RiftError>, tokio::task::JoinError> {
    if let Ok(ended) = tokio::time::timeout(deadline, &mut *running).await {
        ended
    } else {
        record_commit_delay(tree_revision, form, deadline);
        running.await
    }
}

/// Aborts a running store call's task and waits for the abort to land, so the future
/// holding the store's transaction and the write turn is dropped before the lane goes on.
///
/// The join answers with the abort, or with the outcome of a call that ended before the
/// abort reached it. The lane is ending either way and the next start compares what the
/// store recorded, so neither answer changes what it does.
async fn abort_transaction<T>(running: JoinHandle<T>) {
    running.abort();
    let _ = running.await;
}

/// Records one transaction that ran past its deadline, once.
fn record_commit_delay(tree_revision: &str, form: &'static str, deadline: Duration) {
    rift_tracing::error!(
        component = "search",
        operation = "search.commit",
        tree_revision,
        form,
        deadline_ms = u64::try_from(deadline.as_millis()).unwrap_or(u64::MAX),
        "the lexical transaction ran past its deadline; the lane waits for it to end, and \
         search answers from identifier matching meanwhile"
    );
}

/// Records one commit the store did not take, with its cause.
fn record_commit_failure(tree_revision: &str, form: &'static str, error: &RiftError) {
    let causes = rift_error::causes(error).join("; ");
    rift_tracing::error!(
        component = "search",
        operation = "search.commit",
        tree_revision,
        form,
        outcome = "error",
        error = %error,
        causes,
        "the lexical commit failed; the next publication compares every file with the \
         file keys the store recorded"
    );
}

/// The population lane: one long-lived task that reports each publication's chunked files
/// and, in a process that serves reads, prepares the next query and the next edit over it,
/// and the handle a caller hands one publication to. The lane runs one pass per publication on
/// its own task, so no request, no edit and no startup step awaits a pass.
///
/// Requests coalesce. The channel holds exactly one publication, so a request landing while
/// an earlier one still waits overwrites it, and the lane always runs the newest tree it
/// was handed rather than a backlog of superseded ones. The pass takes the publication out
/// of the channel: a checkout that takes a new base hands no publication on, so one left
/// there would keep the whole index of the former base until the next edit.
#[derive(Clone, Debug)]
pub(crate) struct PopulationLane {
    publications: Arc<watch::Sender<Option<PopulationRequest>>>,
}

/// One publication the population lane owes a pass.
#[derive(Debug)]
struct PopulationRequest {
    published: Arc<PublishedWorkspace>,
    /// Whether its chunked files are still to be reported.
    owes_report: bool,
}

impl PopulationLane {
    /// Spawns the lane's task and returns the handle a caller requests on.
    ///
    /// The task ends when the server does. It races the same cancellation token the index
    /// supervisor runs under, which the last server clone's drop guard cancels.
    ///
    /// `observed` is the latest observed epoch of a process that serves reads, and `None` in
    /// one that serves none.
    pub(crate) fn spawn(cancellation: CancellationToken, observed: Option<Arc<AtomicU64>>) -> Self {
        let (publications, mut requests) = watch::channel::<Option<PopulationRequest>>(None);
        let publications = Arc::new(publications);
        let waiting = Arc::downgrade(&publications);
        tokio::spawn(rift_tracing::Span::current().instrument(async move {
            loop {
                let received = tokio::select! {
                    () = cancellation.cancelled() => return,
                    received = requests.changed() => received,
                };
                if received.is_err() {
                    return;
                }
                let Some(publications) = waiting.upgrade() else {
                    return;
                };
                let mut requested = None;
                publications.send_if_modified(|held| {
                    requested = held.take();
                    false
                });
                drop(publications);
                let Some(PopulationRequest {
                    published,
                    owes_report,
                }) = requested
                else {
                    continue;
                };
                if owes_report {
                    populate_search(&published, observed.is_some());
                }
                if let Some(observed) = &observed {
                    prepare_behind(published, Arc::clone(observed), prepare_tables).await;
                }
            }
        }));
        Self { publications }
    }

    /// Hands `published` to the lane and returns, never awaiting the pass it asks for.
    ///
    /// A publication older than the one that still waits is dropped.
    /// Epochs are minted in publication order, so keeping the higher one keeps the newest tree.
    ///
    /// A closed channel is a server already shutting down: the lane's task ended with the
    /// cancellation token, and no later search will read the store this pass would have
    /// written. That is a debug line rather than a caller's failure, because the work this
    /// publication came from already landed.
    pub(crate) fn request(&self, published: Arc<PublishedWorkspace>) {
        self.hand(PopulationRequest {
            published,
            owes_report: true,
        });
    }

    /// Hands on a publication that an observation without a change stamped with its epoch.
    ///
    /// The pass before it built no symbol view when that observation was already made. The
    /// files were reported then, or are by the pass this one takes the place of.
    fn request_unchanged(&self, published: Arc<PublishedWorkspace>) {
        self.hand(PopulationRequest {
            published,
            owes_report: false,
        });
    }

    fn hand(&self, mut request: PopulationRequest) {
        if request.published.preparation.is_some() {
            return;
        }
        if self.publications.is_closed() {
            rift_tracing::debug!(
                component = "search",
                operation = "search.populate",
                "the population lane has ended, so this publication is not populated for"
            );
            return;
        }
        self.publications.send_if_modified(|waiting| {
            if let Some(held) = waiting {
                if held.published.epoch > request.published.epoch {
                    return false;
                }
                request.owes_report |= held.owes_report;
            }
            *waiting = Some(request);
            true
        });
    }
}

/// Outcome of one background reconciliation attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RebuildOutcome {
    /// Candidate became current and was published.
    Published,
    /// Every path the observation named already held the bytes the publication holds,
    /// under the same configuration: nothing was built, the publication now carries the
    /// observation's epoch, and only the population lane is handed it, for its symbol view.
    Unchanged,
    /// New observation invalidated candidate before publication.
    Superseded,
    /// The supervisor was cancelled while the capture or the publication ran; nothing
    /// publishes and the blocking thread ends on its own.
    Cancelled,
}

/// Owns native watcher and reconciles coalesced invalidations until shutdown.
///
/// Each turn runs the rebuild pending work owes. A due background check starts on a turn and
/// runs beside the following ones, so no edit waits for it; what it finds is observed as an
/// event of the watcher is.
///
/// A published rebuild hands its snapshot to the population lane, then moves on to the
/// next batch. The supervisor awaiting a pass itself
/// would hold the whole reconciliation loop for as long as that pass ran, and the filesystem
/// does not stop moving meanwhile.
pub(crate) async fn run_index_supervisor(
    watcher: impl Into<PendingWatcher>,
    invalidations: mpsc::Receiver<()>,
    context: IndexSupervisorContext,
) {
    let capture = workspace_capture_with_cache(context.lanes.content_cache());
    run_index_supervisor_with(watcher, invalidations, context, capture).await;
}

/// Discovers and publishes the selected local index before the supervisor accepts events.
pub(crate) async fn prepare_initial_workspace(
    context: &IndexSupervisorContext,
) -> Result<(), RiftError> {
    // Keep the discovery result out of every caller's future.
    Box::pin(prepare_initial_workspace_with_epoch(context))
        .await
        .map_err(|failure| failure.error)
}

/// Startup failure and exact invalidation epoch queued for its retry.
struct InitialPreparationFailure {
    error: RiftError,
    queued_epoch: Option<u64>,
}

/// Runs the startup preparation and counts it once into `index.rebuilds` under the trigger
/// `startup`: a failure under its registered identity, and a preparation that ended with
/// the supervisor's cancellation under `cancelled`. A discovery that leaves nothing to
/// prepare - the validation held no preparation, or the cancellation ended the first
/// publication - counts nothing.
async fn prepare_initial_workspace_with_epoch(
    context: &IndexSupervisorContext,
) -> Result<(), Box<InitialPreparationFailure>> {
    let result = match discover_initial_workspace(context).await {
        Ok(Some(initial)) => prepare_until_accepted(context, initial).await,
        Ok(None) => return Ok(()),
        Err(error) => Err(Box::new(initial_preparation_failure(context, error))),
    };
    let error_type = match &result {
        Ok(()) if context.validation.cancellation.is_cancelled() => REBUILD_CANCELLED,
        Ok(()) => "",
        Err(failure) => failure.error.slug().as_str(),
    };
    count_rebuild(REBUILD_TRIGGER_STARTUP, error_type);
    result
}

/// Builds one discovery result. When its rules or its configuration moved under the build, the
/// workspace is discovered and built once more under the ones in force, as a first build: a
/// linked worktree lies over the main checkout's index again. Rules that move under that build
/// too leave the whole workspace to the supervisor's next rebuild.
async fn prepare_until_accepted(
    context: &IndexSupervisorContext,
    initial: InitialWorkspacePreparation,
) -> Result<(), Box<InitialPreparationFailure>> {
    prepare_initial_workspace_from_with_epoch(context, initial).await?;
    let validation = &context.validation;
    if !validation.serves_reads
        || validation.cancellation.is_cancelled()
        || read_published(&context.published)
            .await
            .current
            .preparation
            .is_none()
    {
        return Ok(());
    }
    // Boxed as the build itself is: few startups run it.
    match Box::pin(discover_workspace(context, None)).await {
        Ok(Some(initial)) => prepare_initial_workspace_from_with_epoch(context, initial).await,
        Ok(None) => Ok(()),
        Err(error) => Err(Box::new(initial_preparation_failure(context, error))),
    }
}

/// Builds one discovery result as the startup preparation does.
#[cfg(test)]
pub(crate) async fn prepare_discovered_workspace(
    context: &IndexSupervisorContext,
    initial: InitialWorkspacePreparation,
) -> Result<(), RiftError> {
    prepare_until_accepted(context, initial)
        .await
        .map_err(|failure| failure.error)
}

/// Retained owner and immutable discovery result for one startup preparation.
pub(crate) struct InitialWorkspacePreparation {
    preparation: WorkspaceIndexPreparation,
    source_policy: Arc<WorkspaceSourcePolicy>,
    configuration: ConfigurationState,
    total: usize,
}

/// Discovers visible paths and publishes their names before reading and parsing files.
pub(crate) async fn discover_initial_workspace(
    context: &IndexSupervisorContext,
) -> Result<Option<InitialWorkspacePreparation>, RiftError> {
    let Some(created) = context.validation.take_initial_preparation() else {
        return Ok(None);
    };
    // Boxed with the preparation it holds, as the build after it is.
    Box::pin(discover_workspace(context, Some(created))).await
}

/// The preparation a discovery starts from, and the configuration it was made under: `created`,
/// or a new one when there is none or `rift.toml` moved since the publication accepted it.
///
/// A server accepts `rift.toml` as it opens the workspace, and `git worktree add` can write the
/// file after that. The wait for the Git index lock ends before the discovery starts.
async fn starting_preparation(
    context: &IndexSupervisorContext,
    created: Option<WorkspaceIndexPreparation>,
) -> Result<(WorkspaceIndexPreparation, ConfigurationState), RiftError> {
    let current = Arc::clone(&read_published(&context.published).await.current);
    let root = context.root.clone();
    let limits = context.limits;
    let state = context
        .validation
        .workspace
        .get()
        .map(|workspace| workspace.state.clone());
    let content_cache = context.lanes.content_cache();
    context
        .lanes
        .collection
        .run_unawaited(
            "initial index configuration",
            context.validation.cancellation.clone(),
            move |_| {
                if let Some(preparation) = created
                    && current.configuration.file_state == configuration_file_state(&root)
                {
                    return Ok((preparation, current.configuration.clone()));
                }
                let configuration = current.configuration.reload(&root);
                let (_, preparation) = empty_workspace_preparation_with_owner(
                    (&root, current.reads.workspace_index().namespace(), state),
                    limits,
                    configuration.clone(),
                    current.epoch,
                    &content_cache,
                )?;
                Ok((preparation, configuration))
            },
        )
        .await
}

/// Discovers as [`discover_initial_workspace`] does, from `created` or from a new preparation.
async fn discover_workspace(
    context: &IndexSupervisorContext,
    created: Option<WorkspaceIndexPreparation>,
) -> Result<Option<InitialWorkspacePreparation>, RiftError> {
    let (preparation, configuration) = Box::pin(starting_preparation(context, created)).await?;
    let validation = Arc::clone(&context.validation);
    let root = context.root.clone();
    let limits = context.limits;
    let cancellation = validation.cancellation.clone();
    let visibility = configuration.source_visibility();
    let text_inclusion = configuration.text_inclusion();
    let languages = configuration.language_file_selections();
    let effective_limits = configuration.index_limits(limits)?;
    git_position::record_start(context).await?;
    if let Some(peers) = &context.peers {
        peers.preparation_started(&context.root).await;
    }
    // A checkout already published is taken before anything is read, so the pages read
    // ahead of the sources come from it too. One still preparing is waited for later,
    // after this checkout published its names.
    let published_base = match &context.peers {
        Some(peers) => peers.published_beside(&context.root).await,
        None => None,
    };
    let path_rules = Arc::clone(&configuration.path_rules);
    let overlay_root = context.root.clone();
    let (preparation, source_policy, total, discovered_paths, empty_index) = context
        .lanes
        .collection
        .run_with_cancellation(
            "initial index discovery",
            cancellation.clone(),
            move |token| {
                let cancelled = || token.is_cancelled();
                let empty_index = preparation.empty_snapshot()?;
                let mut preparation = preparation;
                if let Some((base, base_root)) = published_base {
                    offer_base(&mut preparation, &overlay_root, base, &base_root);
                }
                let total = preparation.discover(&visibility, &cancelled)?;
                let policy = path_rules.policy(
                    &root,
                    effective_limits,
                    &visibility,
                    (&text_inclusion, &languages),
                    &cancelled,
                )?;
                let discovered_paths = preparation.discovered_paths()?;
                // `rift index sync` counts the pages while the sources are still read.
                if total > 0 {
                    preparation.read_pages(&cancelled)?;
                }
                Ok((
                    preparation,
                    Arc::new(policy),
                    total,
                    Arc::new(discovered_paths),
                    empty_index,
                ))
            },
        )
        .await?;
    let initial = InitialWorkspacePreparation {
        preparation,
        source_policy,
        configuration: configuration.clone(),
        total,
    };
    // Boxed: the publication future holds the discovery result, the empty index, and the
    // configuration by value (9,416 bytes on aarch64), and every startup caller and the
    // supervisor would otherwise embed it in their own state. One allocation per startup.
    Box::pin(publish_initial_empty(
        context,
        initial,
        (empty_index, discovered_paths),
        configuration,
    ))
    .await
}

async fn publish_initial_empty(
    context: &IndexSupervisorContext,
    initial: InitialWorkspacePreparation,
    (empty_index, discovered_paths): (rift_index::WorkspaceIndex, Arc<Vec<ProjectPath>>),
    configuration: ConfigurationState,
) -> Result<Option<InitialWorkspacePreparation>, RiftError> {
    let total = initial.total;
    let root = context.root.clone();
    let state = Arc::clone(&context.published);
    let validation = Arc::clone(&context.validation);
    let source_policy = Arc::clone(&initial.source_policy);
    let progress = initial.preparation.progress();
    let lexical = context.lexical.clone();
    let cancellation = validation.cancellation.clone();
    let empty = context
        .lanes
        .collection
        .run_with_cancellation(
            "initial index empty publication",
            cancellation,
            move |token| {
                let cancelled = || token.is_cancelled();
                let preparation_state = (total > 0).then(|| LocalIndexPreparation {
                    total: Some(total),
                    discovered_paths,
                    progress: Arc::clone(&progress),
                });
                let candidate = preparation_publication(
                    &root,
                    empty_index,
                    source_policy,
                    &configuration,
                    preparation_state,
                    validation.observed_epoch(),
                    &cancelled,
                )?;
                if token.is_cancelled() {
                    return errors::server::read_cancelled().fail();
                }
                if total == 0 && validation.serves_reads {
                    candidate.prepare_first_map(&cancelled)?;
                }
                let lexical = if total == 0 {
                    lexical.map(|lane| LexicalHandoff::new(lane, LexicalWrite::Whole))
                } else {
                    None
                };
                Ok(publish_preparation_after(
                    &root,
                    &state,
                    &validation,
                    &Arc::new(candidate),
                    lexical,
                ))
            },
        )
        .await?;
    if empty == RebuildOutcome::Cancelled {
        return Ok(None);
    }
    Ok(Some(initial))
}

/// Reads and publishes the files of one discovery result, preserving its visibility policy.
#[cfg(test)]
pub(crate) async fn prepare_initial_workspace_from(
    context: &IndexSupervisorContext,
    initial: InitialWorkspacePreparation,
) -> Result<(), RiftError> {
    prepare_initial_workspace_from_with_epoch(context, initial)
        .await
        .map_err(|failure| failure.error)
}

async fn prepare_initial_workspace_from_with_epoch(
    context: &IndexSupervisorContext,
    initial: InitialWorkspacePreparation,
) -> Result<(), Box<InitialPreparationFailure>> {
    // Boxed: the build holds the discovery result across its blocking read (10,656 bytes on
    // aarch64), and every startup caller and the supervisor would otherwise embed it in
    // their own state. One allocation per startup.
    let result = Box::pin(prepare_initial_workspace_steps(context, initial)).await;
    result.map_err(|error| Box::new(initial_preparation_failure(context, error)))
}

fn schedule_initial_rebuild(context: &IndexSupervisorContext) -> Result<Option<u64>, RiftError> {
    if context.validation.cancellation.is_cancelled() {
        return Ok(None);
    }
    context.validation.observe_whole_workspace().map(Some)
}

fn initial_preparation_failure(
    context: &IndexSupervisorContext,
    error: RiftError,
) -> InitialPreparationFailure {
    match schedule_initial_rebuild(context) {
        Ok(queued_epoch) => InitialPreparationFailure {
            error,
            queued_epoch,
        },
        Err(error) => InitialPreparationFailure {
            error,
            queued_epoch: None,
        },
    }
}

async fn prepare_initial_workspace_steps(
    context: &IndexSupervisorContext,
    mut initial: InitialWorkspacePreparation,
) -> Result<(), RiftError> {
    let validation = Arc::clone(&context.validation);
    let cancellation = validation.cancellation.clone();
    let total = initial.total;
    // Registered before the wait for the peers' index, so the line for the collection lane
    // counts this build while it waits; it starts once no read and no build of higher
    // priority waits.
    let build = context.collection_build();
    // Held until this preparation ends: while it derives its whole index, the other
    // checkouts of the repository wait for that index instead of deriving their own.
    let (_whole, overlaid) = match &context.peers {
        Some(_) if initial.preparation.is_overlay() => (None, true),
        Some(peers) => {
            // The build this one waits for goes at this one's priority at least.
            let awaits = build.awaits_whole();
            let Some(seed) = peers.seed_for(&context.root, &cancellation).await else {
                return Ok(());
            };
            drop(awaits);
            if matches!(seed, crate::peers::PeerSeed::Whole(_)) {
                build.derives_whole();
            }
            seed_initial_preparation(context, &mut initial, seed)
        }
        None => (None, false),
    };
    rift_tracing::info!(
        component = "index",
        operation = "index.build",
        total,
        phase = "start",
        "index preparation started"
    );
    // How many files the build took from its base.
    let mut taken = 0;
    if total > 0 {
        let Some(turn) = build.turn(&cancellation).await else {
            return Ok(());
        };
        let (outcome, from_base) =
            build_initial_workspace(context, initial, cancellation.clone(), turn).await?;
        taken = from_base;
        if outcome == RebuildOutcome::Cancelled {
            return Ok(());
        }
        rift_tracing::info!(
            component = "index",
            operation = "index.build",
            prepared = total,
            total,
            "index preparation progressed"
        );
    }
    drop(build);
    if overlaid {
        rift_tracing::info!(
            component = "index",
            operation = "index.build",
            total,
            taken,
            "index prepared over another checkout of the repository; taken counts the \
             files whose bytes were not read"
        );
    }
    // A one-shot build ends with its publication: no edit follows that another base would
    // make cheaper.
    let peers = context.peers.as_ref().filter(|_| validation.serves_reads);
    // The main checkout may have moved on while this worktree prepared over its old base, or
    // have become ready while it prepared over none.
    if let Some(peers) = peers {
        peers.compare_with_offered(&context.root, &context.lanes.gate);
    }
    let current = Arc::clone(&read_published(&context.published).await.current);
    if current.preparation.is_none() {
        if validation.serves_reads && total > 0 {
            flush_initial_syntax(context, &current);
        }
        if let Some(peers) = peers {
            peers
                .main_prepared(&context.root, &context.lanes.gate)
                .await;
            peers
                .fold_outgrown(&context.root, &context.lanes.gate)
                .await;
        }
        start_dependency_context_read(context, &current);
        if let Some(population) = &context.population {
            population.request(current);
        }
    } else if validation.serves_reads {
        // The build ended with nothing complete to read, because its rules or its
        // configuration moved under it. The watcher starts after it, so no event names
        // what moved, and the whole workspace is owed.
        validation.observe_whole_workspace()?;
    }
    Ok(())
}

/// The first search needs both the workspace and its rows. A failed build
/// or write also leaves the workers free for background work.
pub(crate) struct FirstIndex {
    pub(crate) published: Arc<RwLock<IndexState>>,
    pub(crate) changed: Arc<Notify>,
    pub(crate) lexical: LexicalLane,
}

impl FirstIndex {
    /// The publisher hands the write to the lane under the state lock.
    /// Keep neither that lock nor the snapshot while waiting.
    pub(crate) async fn written(self) {
        loop {
            let notified = self.changed.notified();
            let state = read_published(&self.published).await;
            if state.current.preparation.is_none() {
                let revision = state.current.reads.tree_revision().to_owned();
                drop(state);
                let _ = self
                    .lexical
                    .write_finished(&revision, "start history")
                    .await;
                self.lexical.first_reads().await;
                return;
            }
            if state.failure.is_some() {
                return;
            }
            drop(state);
            notified.await;
        }
    }
}

/// Saving syntax takes a blocking thread and the same database writer as the
/// first search index. Wait off the supervisor so it can still accept edits.
fn flush_initial_syntax(context: &IndexSupervisorContext, current: &PublishedWorkspace) {
    let cache = context.lanes.content_cache();
    let Some(lane) = context.lexical.clone() else {
        cache.schedule_repository_flush();
        return;
    };
    let revision = current.reads.tree_revision().to_owned();
    let stop = context.validation.cancellation.clone();
    tokio::spawn(async move {
        tokio::select! {
            () = stop.cancelled() => {}
            // Even a missed write frees the writer for the syntax cache.
            () = async {
                let _ = lane.write_finished(&revision, "save syntax").await;
                lane.first_reads().await;
            } => cache.schedule_repository_flush(),
        }
    });
}

/// Gives `seed` to the initial preparation and answers the guard of a whole derivation,
/// for its holder to keep, and whether the preparation accepted a base to lay its index
/// over.
fn seed_initial_preparation(
    context: &IndexSupervisorContext,
    initial: &mut InitialWorkspacePreparation,
    seed: crate::peers::PeerSeed,
) -> (Option<tokio::sync::OwnedMutexGuard<()>>, bool) {
    match seed {
        crate::peers::PeerSeed::Whole(whole) => (Some(whole), false),
        crate::peers::PeerSeed::Base(base, base_root) => (
            None,
            offer_base(&mut initial.preparation, &context.root, base, &base_root),
        ),
    }
}

/// Offers `base`, the complete index of the checkout at `base_root`, to the preparation
/// of the checkout at `root`, and answers whether the preparation accepted it.
fn offer_base(
    preparation: &mut rift_index::WorkspaceIndexPreparation,
    root: &Path,
    base: rift_index::WorkspaceBase,
    base_root: &Path,
) -> bool {
    let overlaid = preparation.overlay_on(base);
    rift_tracing::info!(
        component = "index",
        operation = "index.build",
        root = %root.display(),
        workspace = %root.display(),
        base = %base_root.display(),
        overlaid,
        "index preparation offered the index of another checkout of the repository"
    );
    overlaid
}

/// Builds the whole index of one discovery result in one turn of the collection lane, and
/// answers how many files it took from its base.
async fn build_initial_workspace(
    context: &IndexSupervisorContext,
    initial: InitialWorkspacePreparation,
    cancellation: CancellationToken,
    turn: CollectionTurn,
) -> Result<(RebuildOutcome, usize), RiftError> {
    let batch = InitialWorkspaceBatch {
        initial,
        root: context.root.clone(),
        state: Arc::clone(&context.published),
        validation: Arc::clone(&context.validation),
        lexical: context.lexical.clone(),
    };
    context
        .lanes
        .collection
        .run_with_cancellation("initial index preparation", cancellation, move |token| {
            // The turn ends with the build, not with a caller that stops waiting on it.
            let _turn = turn;
            prepare_initial_batch(token, batch)
        })
        .await
}

struct InitialWorkspaceBatch {
    initial: InitialWorkspacePreparation,
    root: PathBuf,
    state: Arc<RwLock<IndexState>>,
    validation: Arc<IndexValidation>,
    lexical: Option<LexicalLane>,
}

/// Reads every selected file, assembles the index over all of them, and publishes it.
fn prepare_initial_batch(
    token: &CancellationToken,
    batch: InitialWorkspaceBatch,
) -> Result<(RebuildOutcome, usize), RiftError> {
    let cancelled = || token.is_cancelled();
    let epoch = batch.validation.observed_epoch();
    let InitialWorkspacePreparation {
        mut preparation,
        source_policy,
        configuration,
        total,
    } = batch.initial;
    let mut index = preparation.advance_to(total, &cancelled)?;
    rift_index::read_turn();
    let (captured, mut last) =
        preparation.capture_prepared_paths(&index, &LastCapture::default(), &cancelled)?;
    let changes = captured.into_changes();
    if !changes.is_empty() {
        index = index.rebuilt_cancellable(&changes, &cancelled)?;
        preparation.retain_rebuilt_snapshot(&index);
        let (verified, refreshed_last) =
            preparation.capture_prepared_paths(&index, &last, &cancelled)?;
        if verified.is_current() {
            last = refreshed_last;
        } else {
            // A file that moved again stays pending for the next rebuild; the batch
            // publishes what it read, behind that observation.
            batch
                .validation
                .observe_paths(verified.into_changes().paths().cloned())?;
        }
    }
    // Publish the other files. The next observation can put a resting file back.
    let pending = preparation.pending_paths()?;
    if !pending.is_empty() {
        let mut omitted = PathChanges::default();
        for path in &pending {
            omitted.omit_rewritten(path.clone());
        }
        index = index.rebuilt_cancellable(&omitted, &cancelled)?;
        batch.validation.observe_paths(pending)?;
    }
    let from_base = preparation.files_taken_from_base();
    let mut candidate = match preparation_publication(
        &batch.root,
        index,
        Arc::clone(&source_policy),
        &configuration,
        None,
        epoch,
        &cancelled,
    ) {
        Ok(candidate) => candidate,
        // A visible walk can find changed ignore rules before the final selection check.
        // The batch is superseded and the startup caller schedules a whole capture.
        Err(error) if error.slug() == errors::index::workspace_changed_during_capture::SLUG => {
            return Ok((RebuildOutcome::Superseded, from_base));
        }
        Err(error) => return error.fail(),
    };
    let selection = finish_initial_capture(
        &batch.root,
        &mut candidate,
        &preparation,
        &source_policy,
        &batch.validation,
        &mut last,
        &cancelled,
    )?;
    if selection == CompleteSelection::RulesChanged {
        return Ok((RebuildOutcome::Superseded, from_base));
    }
    let selection_moved = selection == CompleteSelection::Moved;
    if selection_moved {
        // The visible file states were read from the moved tree, so they name files this
        // batch never prepared. Dropped, they cannot make the next whole capture compare
        // this publication equal to that tree.
        candidate.visible_keys = Arc::new(WorkspaceFileKeys::default());
        candidate.visible_refused = Arc::new(BTreeMap::new());
    }
    let handoff = batch
        .lexical
        .map(|lane| LexicalHandoff::new(lane, LexicalWrite::Whole));
    let outcome = publish_preparation(
        &batch.root,
        &batch.state,
        &batch.validation,
        &Arc::new(candidate),
        handoff,
        selection_moved,
    );
    if selection_moved && outcome == RebuildOutcome::Superseded {
        // Nothing published, and the selection the batch no longer matches is still owed
        // a whole capture.
        batch.validation.observe_whole_workspace()?;
    }
    Ok((outcome, from_base))
}

/// Where the complete batch stands against the paths and inclusion rules it captured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CompleteSelection {
    /// The batch still owns the selected paths under the same rules.
    Kept,
    /// The rules stand and the selected paths moved: a file appeared or went. The batch
    /// publishes what it prepared, behind a whole-workspace observation.
    Moved,
    /// The inclusion rules changed. That is another selection, so nothing publishes.
    RulesChanged,
}

/// Prepares the reads and verifies the complete batch before it can offer its capture.
fn finish_initial_capture(
    root: &Path,
    candidate: &mut PublishedWorkspace,
    preparation: &WorkspaceIndexPreparation,
    source_policy: &WorkspaceSourcePolicy,
    validation: &IndexValidation,
    last: &mut LastCapture,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<CompleteSelection, RiftError> {
    // The complete publication is read as soon as it is published. Prepare its reads
    // on this worker instead of charging the first request's deadline.
    if cancelled() {
        return errors::server::read_cancelled().fail();
    }
    if validation.serves_reads {
        rift_tracing::traced!(component = "index", operation = "index.prepare_reads", {
            candidate.reads.prepare_reads();
        });
        rift_index::read_turn();
        candidate.prepare_first_map(cancelled)?;
    }
    let discovery_epoch = validation.discovery_epoch();
    let selection = complete_preparation_matches(
        root,
        &candidate.configuration,
        source_policy,
        preparation,
        candidate.reads.workspace_limits(),
        last,
        cancelled,
    )?;
    if selection == CompleteSelection::RulesChanged {
        let pending = validation.locked_pending();
        trace_preparation_superseded(candidate.epoch, validation.observed_epoch(), &pending);
        return Ok(selection);
    }
    if selection == CompleteSelection::Moved {
        return Ok(selection);
    }
    if cancelled() {
        return errors::server::read_cancelled().fail();
    }
    if last.reuses_unchanged_paths() {
        candidate.prepared_read_capture = Arc::new(SyncMutex::new(Some((
            discovery_epoch,
            Arc::new(std::mem::take(last)),
        ))));
    }
    Ok(CompleteSelection::Kept)
}

/// Proves the complete batch still owns the selected paths and inclusion rules it captured.
fn complete_preparation_matches(
    root: &Path,
    configuration: &ConfigurationState,
    source_policy: &WorkspaceSourcePolicy,
    preparation: &WorkspaceIndexPreparation,
    limits: WorkspaceIndexLimits,
    last: &mut LastCapture,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<CompleteSelection, RiftError> {
    let visibility = configuration.source_visibility();
    let selected = preparation.retain_complete_capture_selection(&visibility, last, cancelled)?;
    let current = configuration.path_rules.policy(
        root,
        limits,
        &visibility,
        (
            &configuration.text_inclusion(),
            &configuration.language_file_selections(),
        ),
        cancelled,
    )?;
    Ok(if !source_policy.same_inclusion_rules(&current) {
        CompleteSelection::RulesChanged
    } else if selected {
        CompleteSelection::Kept
    } else {
        CompleteSelection::Moved
    })
}

/// Builds one publication of the startup preparation: the preparation counts alone while
/// `preparation` is given, and every visible file state for the complete index without it.
///
/// Neither reads the dependency context: a version probe that hangs must not keep
/// prepared files from being served. Both publish with the empty context, and the
/// complete index marks it [`DependencyContextState::Pending`];
/// [`publish_dependency_context_after`] reads the context after that publication.
///
/// `cancelled` is read before the build starts and before the visible file states are read. A
/// cancelled build answers `rift.server.read_cancelled` and builds nothing.
fn preparation_publication(
    root: &Path,
    index: rift_index::WorkspaceIndex,
    source_policy: Arc<WorkspaceSourcePolicy>,
    configuration: &ConfigurationState,
    preparation: Option<LocalIndexPreparation>,
    epoch: u64,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<PublishedWorkspace, RiftError> {
    if cancelled() {
        return errors::server::read_cancelled().fail();
    }
    let reads = ReadService::from_prepared_index(
        index,
        Some(Arc::clone(&source_policy)),
        Arc::new(DependencyContext::default()),
        configuration.history_configuration(),
        configuration.dependencies_configuration(),
    );
    let reads = if preparation.is_some() {
        reads
    } else {
        reads.awaiting_dependency_context()
    };
    let visible_files = if preparation.is_some() {
        VisibleWorkspaceFileKeys {
            file_keys: Arc::new(WorkspaceFileKeys::default()),
            refused: Arc::new(BTreeMap::new()),
        }
    } else {
        if cancelled() {
            return errors::server::read_cancelled().fail();
        }
        complete_visible_keys(root, &reads, &source_policy)?
    };
    Ok(PublishedWorkspace {
        engine_inventory: Arc::default(),
        revision: *reads.workspace_revision(),
        reads: Arc::new(reads),
        configuration: configuration.clone(),
        source_policy: Some(source_policy),
        preparation,
        prepared_read_capture: Arc::default(),
        visible_keys: visible_files.file_keys,
        visible_refused: visible_files.refused,
        map: Arc::default(),
        map_structure: Arc::default(),
        epoch,
    })
}

/// Marks the one dependency context read under way, and its end however the read ends.
struct DependencyContextRead(Arc<AtomicBool>);

impl Drop for DependencyContextRead {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Starts the dependency context read `current` awaits, unless `current` is a part of a
/// preparation, holds a known context, a read is already under way, or the validation
/// serves no reads, as a one-shot sync does.
///
/// Every place that can leave a pending publication current calls it: the startup
/// preparation after its complete publication, the supervisor as it starts, and a rebuild
/// after it publishes. One flag admits one reader. The reader clears the flag under the
/// state lock as it ends, so a publication that lands pending afterwards finds the flag
/// clear here, and one that landed before is met by the reader under that lock.
fn start_dependency_context_read(
    context: &IndexSupervisorContext,
    current: &Arc<PublishedWorkspace>,
) {
    if !context.validation.serves_reads
        || current.preparation.is_some()
        || current.reads.dependency_context_state() != DependencyContextState::Pending
        || context
            .validation
            .dependency_context_read
            .swap(true, Ordering::AcqRel)
    {
        return;
    }
    let task = publish_dependency_context_after(context, Arc::clone(current));
    *context
        .validation
        .dependency_context_task
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(task);
}

/// Starts the context read the current publication awaits, if it awaits one.
async fn ensure_dependency_context_read(context: &IndexSupervisorContext) {
    let current = Arc::clone(&read_published(&context.published).await.current);
    start_dependency_context_read(context, &current);
}

/// Whether a context read for `pending` answers for `current`, which still awaits one.
///
/// "Same" is one awaited read under one configuration: both snapshots await the same
/// read (see [`ReadService::awaits_same_context_read`]), so every rebuild between them
/// left the context inputs and the set of languages in the index as they were, and their
/// configuration file states are equal, so the same `[dependencies]` table. A source
/// edit therefore keeps the read under way. A rebuild that touched a manifest, a
/// lockfile or the set of languages, and every rescan, awaits a read of its own, so a
/// context read for another one is never published onto it.
fn awaits_same_context(current: &PublishedWorkspace, pending: &PublishedWorkspace) -> bool {
    current.preparation.is_none()
        && current.reads.awaits_same_context_read(&pending.reads)
        && current.configuration.file_state == pending.configuration.file_state
}

/// Reads the dependency context the complete publication `pending` awaits and publishes it
/// as a second publication over the same index.
///
/// The read runs on the runtime's blocking pool, outside the CPU pool shared by requests
/// and rebuilds. A version probe waiting for a child must leave the CPU workers available.
/// This task alone runs the version probes for the first read and every later one.
///
/// The read holds the validation weakly: a server dropped without a stop drops its
/// validation, whose drop cancels the read, and the read then publishes nothing.
///
/// The read stops when the supervisor is cancelled or when the current publication no
/// longer awaits the read under way; see [`awaits_same_context`]. Under the publication lane
/// and the state lock, the context is published only onto that publication. A current
/// publication that awaits a context for another snapshot drops the result, and the read
/// runs again for it in this same task; one that holds a known context ends the task.
/// The publication takes the epoch of the one it replaces. It observes no file, so it
/// answers exactly what that publication answered, leaves the lane's pending work as it
/// is, keeps a rebuild failure recorded past that epoch, and is not compared with it
/// through [`answered_candidate`]. No lexical write is
/// handed over, since no row changed.
///
/// A failed read publishes its cause. A change to a dependency input starts another read.
fn publish_dependency_context_after(
    context: &IndexSupervisorContext,
    pending: Arc<PublishedWorkspace>,
) -> JoinHandle<()> {
    let root = context.root.clone();
    let published = Arc::clone(&context.published);
    let owner = Arc::downgrade(&context.validation);
    let cancellation = context.validation.cancellation.clone();
    let reading = DependencyContextRead(Arc::clone(&context.validation.dependency_context_read));
    let reader = Arc::clone(&context.context_reader);
    let span = rift_tracing::Span::current();
    tokio::task::spawn_blocking(move || {
        span.in_scope(|| {
            let mut pending = pending;
            loop {
                let Some(source_policy) = pending.source_policy.as_deref() else {
                    return;
                };
                let cancelled = || {
                    cancellation.is_cancelled()
                        || !awaits_same_context(&published.blocking_read().current, &pending)
                };
                let read = reader(&root, source_policy, &pending.reads, &cancelled);
                let Some(validation) = owner.upgrade() else {
                    return;
                };
                let PublicationEntry {
                    mut state,
                    pending: lane,
                    writer,
                    ..
                } = lock_publication(&validation, &published);
                let previous = Arc::clone(&state.current);
                let awaited = !validation.cancellation.is_cancelled()
                    && previous.preparation.is_none()
                    && previous.reads.dependency_context_state() == DependencyContextState::Pending;
                if awaited && !awaits_same_context(&previous, &pending) {
                    drop(state);
                    drop(lane);
                    drop(writer);
                    drop(validation);
                    pending = previous;
                    continue;
                }
                let answer = match read {
                    Ok(dependency_context) if awaited => Some(Arc::new(
                        previous.with_dependency_context(Arc::new(dependency_context)),
                    )),
                    // A failed read ends the wait: the context is known to be unavailable, so
                    // reads refuse at once with its cause. A later change to a context
                    // input reads again.
                    Err(error) if awaited => {
                        rift_tracing::warn!(
                            component = "index",
                            operation = "index.build",
                            error.slug = error.slug().as_str(),
                            error = %error,
                            "dependency context read after the complete publication failed"
                        );
                        let unavailable = DependencyContext::unavailable(format!(
                            "the dependency context could not be read: {error}"
                        ));
                        Some(Arc::new(
                            previous.with_dependency_context(Arc::new(unavailable)),
                        ))
                    }
                    Ok(_) | Err(_) => None,
                };
                let answer =
                    answer.filter(|answer| state.publish_dependency_context(Arc::clone(answer)));
                if let Some(answer) = &answer {
                    validation.replace_publication_locked(answer);
                    if let Some(engines) = validation.engines.get() {
                        engines.owe_publication(
                            &previous,
                            answer,
                            &ChangeSet::Incremental(PathChanges::default()),
                        );
                    }
                }
                // The flag clears under the state lock: a publication that lands pending
                // after this one takes that lock first and then finds no read under way.
                drop(reading);
                drop(state);
                drop(lane);
                drop(writer);
                if let Some(answer) = answer {
                    validation.changed.notify_waiters();
                    rift_tracing::info!(
                        component = "index",
                        operation = "index.publish",
                        trigger = REBUILD_TRIGGER_STARTUP,
                        epoch = answer.epoch,
                        tree_revision = answer.reads.tree_revision(),
                        "dependency context published"
                    );
                }
                return;
            }
        });
    })
}

/// The candidate a rebuild publishes over `current`: `candidate`, or its twin holding the
/// known context of `current` when the context arrived while the candidate was captured.
///
/// A candidate awaits a context only when the publication it was captured from did.
/// Rebuilds run one at a time and only the context publication lands beside one, so a
/// pending candidate that meets a known `current` was captured from the publication
/// `current` replaced: the same files, with the context now read. That context moves to
/// the candidate when it kept the source policy and `[dependencies]` table, and
/// `change_set` moves nothing the context was read from. New source rules can also
/// invalidate the old read while it runs, so its failure belongs to the old policy.
fn carrying_known_context(
    candidate: Arc<PublishedWorkspace>,
    current: &PublishedWorkspace,
    change_set: &ChangeSet,
) -> Arc<PublishedWorkspace> {
    let ChangeSet::Incremental(changes) = change_set else {
        return candidate;
    };
    let comparable = candidate.preparation.is_none()
        && candidate.reads.dependency_context_state() == DependencyContextState::Pending
        && current.preparation.is_none()
        && current.reads.dependency_context_state() != DependencyContextState::Pending
        && candidate
            .source_policy
            .as_ref()
            .zip(current.source_policy.as_ref())
            .is_some_and(|(candidate, current)| Arc::ptr_eq(candidate, current))
        && current.configuration.dependencies_configuration()
            == candidate.configuration.dependencies_configuration();
    let carried = comparable
        .then(|| {
            current
                .reads
                .dependency_context_after(changes, candidate.reads.workspace_index())
        })
        .flatten();
    match carried {
        Some(context) => Arc::new(candidate.with_dependency_context(context)),
        None => candidate,
    }
}

/// Publishes one preparation batch's candidate under the publication lane, unless the
/// observation the lane holds supersedes it.
///
/// A `rift.toml` that moved, an observation the candidate cannot answer, or a pathless
/// full observation over a batch that is not the complete one leaves the publication to
/// the supervisor's next rebuild. The refusal records `index preparation superseded` once
/// with the pending work's trigger.
///
/// The complete batch publishes behind a pathless full observation, under its own epoch
/// alone: the whole capture the observation is owed then shares every file the batch
/// prepared, instead of reading and parsing the tree a second time.
fn publish_preparation_after(
    root: &Path,
    published: &RwLock<IndexState>,
    validation: &IndexValidation,
    candidate: &Arc<PublishedWorkspace>,
    lexical: Option<LexicalHandoff>,
) -> RebuildOutcome {
    publish_preparation(root, published, validation, candidate, lexical, false)
}

/// A complete startup capture can publish behind an unscoped rescan.
/// It cannot advance past the epoch it captured until the scan runs.
fn preparation_answer(
    root: &Path,
    candidate: &Arc<PublishedWorkspace>,
    pending: &PendingWork,
    observed_epoch: u64,
    selection_moved: bool,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Option<(bool, Arc<PublishedWorkspace>)>, RiftError> {
    let complete = candidate.preparation.is_none();
    if (pending.is_unscoped() && !complete)
        || candidate.configuration.file_state != configuration_file_state(root)
    {
        return Ok(None);
    }
    let owed_whole = selection_moved || (complete && pending.is_unscoped());
    let answer = if owed_whole && !pending.has_gap() {
        captured_build_paths_match(root, &candidate.reads, cancelled)?
            .then(|| Arc::clone(candidate))
    } else {
        answered_candidate(root, candidate, pending, observed_epoch, cancelled)
            .publication(candidate)?
    };
    // A watcher gap already signalled under a later epoch supplies the follow-up.
    let queued = pending.scan == WorkspaceScan::GapQueued && candidate.epoch < observed_epoch;
    Ok(answer.map(|answer| (owed_whole && !queued, answer)))
}

/// Publishes as [`publish_preparation_after`] documents. A complete batch whose
/// `selection_moved`, like one behind a pathless full observation, never answers a later
/// observation: it publishes under its own epoch alone, whatever the paths the lane holds.
fn publish_preparation(
    root: &Path,
    published: &RwLock<IndexState>,
    validation: &IndexValidation,
    candidate: &Arc<PublishedWorkspace>,
    lexical: Option<LexicalHandoff>,
    selection_moved: bool,
) -> RebuildOutcome {
    let PublicationEntry {
        mut state,
        mut pending,
        writer: _writer,
        observed_epoch,
        answer,
    } = compare_publication(validation, published, |pending, observed_epoch| {
        preparation_answer(
            root,
            candidate,
            pending,
            observed_epoch,
            selection_moved,
            &|| validation.cancellation.is_cancelled(),
        )
    });
    let Some((owed_whole, answer)) = answer else {
        drop(state);
        trace_preparation_superseded(candidate.epoch, observed_epoch, &pending);
        drop(pending);
        return RebuildOutcome::Superseded;
    };
    if validation.cancellation.is_cancelled() {
        return RebuildOutcome::Cancelled;
    }
    if state.current.preparation.is_none() || answer.epoch < state.current.epoch {
        drop(state);
        drop(pending);
        return RebuildOutcome::Superseded;
    }
    let previous = Arc::clone(&state.current);
    if !state.publish(Arc::clone(&answer), answer.epoch) {
        drop(state);
        drop(pending);
        return RebuildOutcome::Superseded;
    }
    validation.replace_publication_locked(&answer);
    if let Some(engines) = validation.engines.get() {
        engines.owe_publication(&previous, &answer, &ChangeSet::Full);
    }
    if let Some(handoff) = lexical {
        handoff.hand_over(Arc::clone(&answer));
    }
    // The whole capture is observed under the publication lane and the state lock, so no
    // read meets this publication as current.
    let observed_epoch = if owed_whole {
        pending.escalate();
        match validation.observe_locked(&mut pending, WATCH_ROUTE_WHOLE_WORKSPACE) {
            Ok(epoch) => epoch,
            Err(error) => {
                // The publication stands; the failed observation has already escalated
                // the pending work, and this is its only trace.
                rift_tracing::warn!(
                    component = "index",
                    operation = "index.build",
                    error.slug = error.slug().as_str(),
                    error = %error,
                    "whole-workspace observation after a publication owed a whole capture failed"
                );
                observed_epoch
            }
        }
    } else {
        observed_epoch
    };
    drop(state);
    drop(pending);
    answer.warn_rewritten(&previous);
    if answer.epoch < observed_epoch {
        validation.record_superseded(observed_epoch);
    }
    validation.changed.notify_waiters();
    if answer.preparation.is_none() {
        let published_epoch = answer.epoch;
        rift_tracing::info!(
            component = "index",
            operation = "index.publish",
            trigger = REBUILD_TRIGGER_STARTUP,
            epoch = published_epoch,
            "index snapshot published"
        );
    }
    RebuildOutcome::Published
}

/// Runs the supervisor loop over an injectable capture, so a test can hold one capture
/// open at the moment a cancellation lands.
///
/// A cancelled rebuild ends the loop: the token is cancelled only at shutdown, and the
/// capture it interrupted finishes on its own thread with nothing left to publish.
pub(crate) async fn run_index_supervisor_with(
    watcher: impl Into<PendingWatcher>,
    invalidations: mpsc::Receiver<()>,
    context: IndexSupervisorContext,
    capture: impl CaptureWorkspace + Clone + Send + 'static,
) {
    // The loop never waits for the watcher: its reads capture the tree themselves.
    let validation = Arc::clone(&context.validation);
    let lanes = context.lanes.clone();
    let pending = watcher.into();
    // The watcher asks for its turn once the initial build is done, so it never takes the
    // lane ahead of the build a read waits on.
    let (prepared, prepared_signal) = tokio::sync::oneshot::channel::<()>();
    let watch = tokio::spawn(rift_tracing::Span::current().instrument(async move {
        let pending = match pending {
            PendingWatcher::Running(watcher) => {
                return Some(WatchRunning::new(watcher, &validation));
            }
            waiting @ PendingWatcher::Waiting(_) => waiting,
        };
        tokio::select! {
            () = validation.cancellation.cancelled() => return None,
            Ok(()) = prepared_signal => {}
        }
        pending.settle(&lanes, &validation).await
    }));
    Box::pin(run_index_supervisor_loop(
        invalidations,
        context,
        capture,
        prepared,
    ))
    .await;
    match watch.await {
        Ok(Some(running)) => running.shutdown(),
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Ok(None) | Err(_) => {}
    }
}

/// Reconciles observations until cancellation, before the native watcher is handed over.
async fn run_index_supervisor_loop(
    invalidations: mpsc::Receiver<()>,
    context: IndexSupervisorContext,
    capture: impl CaptureWorkspace + Clone + Send + 'static,
    prepared: tokio::sync::oneshot::Sender<()>,
) {
    let validation = Arc::clone(&context.validation);
    // The guard reports the supervisor's end however it comes: a return, a cancellation, or
    // a panic unwinding this task. A reader that meets the readiness deadline needs to know
    // which of those happened, and the process that panicked cannot tell them afterwards.
    let _running = SupervisorRunning::new(
        Arc::clone(&validation.supervisor_running),
        Arc::clone(&validation.changed),
    );
    // A panic keeps its payload for the refusal every later read answers with, before the
    // guard clears the running flag and the panic goes on to end the task.
    ensure_dependency_context_read(&context).await;
    let supervised = std::panic::AssertUnwindSafe(Box::pin(supervise(
        invalidations,
        context,
        capture,
        prepared,
    )))
    .catch_unwind()
    .await;
    if let Err(payload) = supervised {
        let _ = validation
            .supervisor_panic
            .set(rift_tracing::panic_payload(payload.as_ref()));
        std::panic::resume_unwind(payload);
    }
}

/// Hands the current publication to the population lane, after a rebuild that published it or
/// that found it `Unchanged`.
async fn hand_to_population(context: &IndexSupervisorContext, outcome: RebuildOutcome) {
    let (current, _) = read_published(&context.published).await.snapshot();
    let Some(lane) = context.population.as_ref() else {
        return;
    };
    if outcome == RebuildOutcome::Unchanged {
        lane.request_unchanged(current);
    } else {
        lane.request(current);
    }
}

/// Prepares the commit `HEAD` names for the next comparison with it, after `HEAD` moved and
/// after the checkout took a new base. It asks no Git command: `HEAD` is the commit compared
/// last. See [`CommitPreparer::begin`].
pub(crate) async fn prepare_commit_behind(
    context: &IndexSupervisorContext,
) -> Option<JoinHandle<()>> {
    let commit = context.validation.compared_commit()?;
    prepare_commit_at(context, &commit).await
}

async fn prepare_commit_at(
    context: &IndexSupervisorContext,
    commit: &str,
) -> Option<JoinHandle<()>> {
    // Do not claim the commit while the search rows are being written.
    // A client calls CommitPreparer::begin directly and can still claim it.
    if let Some(lane) = &context.lexical {
        let backlog = lane.queue.locked();
        if backlog.writing_whole() && !backlog.ended {
            let waiter = Arc::clone(&lane.queue.comparison_waiter)
                .try_lock_owned()
                .ok()?;
            drop(backlog);
            return Some(prepare_after_search(context, lane.clone(), waiter));
        }
    }
    let preparer = CommitPreparer {
        root: &context.root,
        published: &context.published,
        validation: &context.validation,
        lanes: &context.lanes,
        peers: context.peers.as_ref(),
    };
    preparer.begin(commit).await
}

/// Wait without holding a worker, a revision, or the supervisor's next turn.
/// Saves and Git changes during the write can replace both sides of the comparison.
fn prepare_after_search(
    context: &IndexSupervisorContext,
    lane: LexicalLane,
    waiter: tokio::sync::OwnedMutexGuard<()>,
) -> JoinHandle<()> {
    let root = context.root.clone();
    let published = Arc::clone(&context.published);
    let validation = Arc::downgrade(&context.validation);
    let cancellation = context.validation.cancellation.clone();
    let lanes = context.lanes.clone();
    let peers = context.peers.clone();
    tokio::spawn(rift_tracing::Span::current().instrument(async move {
        loop {
            let landed = lane.landed();
            {
                let backlog = lane.queue.locked();
                if !backlog.writing_whole() || backlog.ended {
                    drop(waiter);
                    break;
                }
            }
            tokio::select! {
                () = cancellation.cancelled() => return,
                () = landed => {}
            }
        }
        let Some(validation) = validation.upgrade() else {
            return;
        };
        let preparer = CommitPreparer {
            root: &root,
            published: &published,
            validation: &validation,
            lanes: &lanes,
            peers: peers.as_ref(),
        };
        if !cancellation.is_cancelled()
            && let Some(commit) = validation.compared_commit()
            && let Some(task) = preparer.begin(&commit).await
        {
            let _ = task.await;
        }
    }))
}

impl PublishedWorkspace {
    fn expect_comparison(&self) {
        self.reads.expect_first_comparison(
            self.configuration.source_visibility(),
            self.configuration.text_inclusion(),
            self.configuration.language_file_selections(),
        );
    }
}

/// The parts of a served checkout that the preparation of its commit works on.
pub(crate) struct CommitPreparer<'checkout> {
    pub(crate) root: &'checkout Path,
    pub(crate) published: &'checkout Arc<RwLock<IndexState>>,
    pub(crate) validation: &'checkout Arc<IndexValidation>,
    pub(crate) lanes: &'checkout WorkerLanes,
    pub(crate) peers: Option<&'checkout crate::peers::PeerIndexes>,
}

impl CommitPreparer<'_> {
    /// Reads `commit`, the one `HEAD` names, over the index in memory behind the publication:
    /// in the main checkout from its first publication on, and in a linked worktree from its
    /// first question on.
    ///
    /// The work gives way to builds and reads until a comparison waits for it, also for the
    /// build of a save it compares the commit with, and ends once the checkout lies over
    /// another base. It runs on as many threads as the read lane has, so that comparison waits
    /// no longer than its own build would take. Answers its task, or none where nothing is owed
    /// or a preparation is under way: that one asks again for a commit made meanwhile.
    pub(crate) async fn begin(&self, commit: &str) -> Option<JoinHandle<()>> {
        let (current, _) = read_published(self.published).await.snapshot();
        if current.preparation.is_some() {
            return None;
        }
        let is_main = self.peers.is_none_or(|peers| peers.is_main(self.root));
        let is_expected = is_main || self.validation.is_questioned();
        if is_expected && current.configuration.compares_commits() {
            current.expect_comparison();
        }
        let taken = current.reads.begin_preparation(commit)?;
        #[cfg(test)]
        if let Some((wanted, claimed)) = self.validation.watched_preparation.get()
            && wanted == commit
        {
            claimed.notify_one();
        }
        let validation = Arc::downgrade(self.validation);
        let found = whole_index_beneath(&current);
        let work = crate::peers::Yielding {
            gate: self.lanes.gate.clone(),
            reads: ReadsWait::new(READS_WAIT_MAX),
            cancellation: self.validation.cancellation.clone(),
            validation: Weak::clone(&validation),
            found: Arc::clone(&found),
        };
        let ended = EndedPreparation {
            reads: Arc::clone(&current.reads),
            commit: commit.to_owned(),
            compared: self.validation.compared_commit(),
            validation,
            found,
        };
        Some(tokio::spawn(rift_tracing::Span::current().instrument(
            async move {
                // A comparison can already hold the read lock while queued
                // on this pool. Give the worker back before trying again.
                let prepared = loop {
                    let reads = Arc::clone(&ended.reads);
                    let awaited = Arc::clone(&reads);
                    match work
                        .clone()
                        .run_awaited(
                            move || awaited.is_comparison_waiting(),
                            move |gives_way| reads.try_prepare_commit(gives_way),
                        )
                        .await
                    {
                        Ok(true) => break Ok(()),
                        Err(error) => break Err(error),
                        Ok(false) => {
                            if work.cancellation.is_cancelled() {
                                return;
                            }
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                    }
                };
                drop(taken);
                ended.settle(prepared);
            },
        )))
    }
}

/// What the end of a preparation is judged by.
struct EndedPreparation {
    reads: Arc<ReadService>,
    /// The commit that was owed.
    commit: String,
    /// The commit compared last when the preparation began.
    compared: Option<String>,
    validation: Weak<IndexValidation>,
    /// The whole index it was read over.
    found: Arc<rift_index::WorkspaceIndex>,
}

impl EndedPreparation {
    /// Asks for the commit `HEAD` moved to meanwhile, and records a failure.
    fn settle(&self, prepared: Result<(), RiftError>) {
        let Some(validation) = self.validation.upgrade() else {
            return;
        };
        if let Err(error) = prepared {
            if validation.cancellation.is_cancelled()
                || !crate::peers::lies_over(&self.validation, &self.found)
            {
                return;
            }
            self.reads.note_failed_preparation(&self.commit);
            rift_tracing::warn!(
                component = "index",
                operation = "index.prepare_commit",
                error = %error,
                "the commit HEAD names could not be prepared for the next comparison"
            );
        }
        // The supervisor's next turn prepares it. The same commit is not asked for again, for
        // its preparation found another `HEAD` or failed.
        let newest = validation.compared_commit();
        if newest != self.compared
            && let Some(newest) = newest
            && newest != self.commit
            && self.reads.owes_commit(&newest)
        {
            // A supervisor that stopped prepares nothing.
            let _ = validation.observe_git_control();
        }
    }
}

/// Stops waiting for map preparation as soon as the checkout stops. Its build thread
/// belongs to no runtime and observes cancellation between map phases.
async fn prepare_map_until_stopped(
    current: Arc<PublishedWorkspace>,
    lanes: WorkerLanes,
    validation: Arc<IndexValidation>,
) {
    let cancellation = validation.cancellation.clone();
    tokio::select! {
        biased;
        () = cancellation.cancelled() => {}
        result = prepare_workspace_map(Arc::clone(&current), lanes, Arc::clone(&validation), false) => {
            if let Err(error) = result {
                if cancellation.is_cancelled() || validation.current_publication().as_ref()
                    .is_none_or(|newest| !Arc::ptr_eq(&newest.map_structure, &current.map_structure))
                {
                    rift_tracing::debug!(component = "index", "workspace map preparation stopped");
                } else {
                    rift_tracing::warn!(component = "index", %error, "workspace map preparation failed");
                }
            }
        }
    }
}

/// Starts the map of the first publication on a task of its own, which a shutdown joins.
async fn begin_workspace_map(context: &IndexSupervisorContext) {
    if !context.validation.serves_reads {
        return;
    }
    let current = Arc::clone(&read_published(&context.published).await.current);
    if current.preparation.is_some() || current.map.get().is_some() {
        return;
    }
    let lanes = context.lanes.clone();
    let owner = Arc::downgrade(&context.validation);
    let task = tokio::spawn(async move {
        let Some(validation) = owner.upgrade() else {
            return;
        };
        prepare_map_until_stopped(current, lanes, validation).await;
    });
    *context
        .validation
        .map_task
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(task);
}

/// The supervisor's work: background preparation, the initial publication, then one
/// rebuild per coalesced batch of invalidations until cancellation.
async fn supervise(
    mut invalidations: mpsc::Receiver<()>,
    context: IndexSupervisorContext,
    capture: impl CaptureWorkspace + Clone + Send + 'static,
    prepared: tokio::sync::oneshot::Sender<()>,
) {
    let validation = Arc::clone(&context.validation);
    let Some((mut background, mut version_control)) = start_background(&context).await else {
        return;
    };
    prepare_supervised(&context).await;
    drop(prepare_commit_behind(&context).await);
    begin_workspace_map(&context).await;
    // A closed receiver means the watcher task ended, which needs no start.
    let _ = prepared.send(());
    // Whether the last turn rebuilt named files while Git held its index lock. What waits for
    // the lock is owed then, and its signal is taken.
    let mut lock_held = false;
    let mut follow_up = validation.locked_pending().names_files_alone();
    let mut retry_delay = Duration::ZERO;
    // The values of the server that holds the workspace: main's, also in a linked worktree.
    let mut settings = None;
    loop {
        let tail = std::mem::take(&mut follow_up);
        let immediate = std::mem::take(&mut lock_held) || tail;
        let Some(trigger) = next_rebuild_trigger(
            &context,
            &mut settings,
            &mut background,
            &mut version_control,
            &mut invalidations,
            immediate,
        )
        .await
        else {
            return;
        };
        // The history fill gives way from here until this turn ends.
        let rebuilding = context.lanes.gate.rebuilding();
        if validation.cancellation.is_cancelled()
            || (!tail && !wait_for_index_quiet(&validation).await)
        {
            return;
        }
        validation.report_watch_failures();
        let named = || {
            validation
                .locked_pending()
                .named_files(background::CHECKOUT_FILES_MAX)
        };
        match version_control.wait_or_named(&context, named).await {
            Ok(background::LockWait::Passed) => {}
            Ok(background::LockWait::Named) => lock_held = true,
            Ok(background::LockWait::Cancelled) => return,
            Err(error) => {
                publish_rebuild_failure(&context, validation.observed_epoch(), error).await;
                continue;
            }
        }
        if trigger == background::Trigger::Validation && !lock_held {
            background.begin(&context);
        }
        // The bounded signal may remain after a timer took the work it announced.
        // Drain before taking pending work, so a later observation retains its signal.
        let _ = invalidations.try_recv();
        if !lock_held && compare_commits_owed(&context).await {
            return;
        }
        // Before the rebuild: a comparison right after a commit and a save waits for both.
        drop(prepare_commit_behind(&context).await);
        if owes_no_rebuild(&context).await {
            continue;
        }
        let request = if lock_held {
            match validation.take_files() {
                Ok(request) => request,
                Err(error) => {
                    publish_rebuild_failure(&context, validation.observed_epoch(), error).await;
                    continue;
                }
            }
        } else {
            validation.take_pending()
        };
        let epoch = request.epoch;
        let result = rebuild_observed(&context, request, capture.clone()).await;
        match result {
            Ok(outcome @ (RebuildOutcome::Published | RebuildOutcome::Unchanged)) => {
                retry_delay = Duration::ZERO;
                hand_to_population(&context, outcome).await;
                drop(prepare_commit_behind(&context).await);
                // Saves during publication already waited for the capture.
                follow_up = validation.locked_pending().names_files_alone();
                continue;
            }
            Ok(RebuildOutcome::Superseded) => {
                trace_superseded(epoch, validation.observed_epoch());
                if epoch != validation.observed_epoch() {
                    retry_delay = Duration::ZERO;
                    continue;
                }
            }
            Ok(RebuildOutcome::Cancelled) => return,
            Err(error) => {
                // Whole work can retry these files once the Git lock is gone.
                lock_held = lock_held && validation.leave_files_to_whole_work();
                publish_rebuild_failure(&context, epoch, error).await;
            }
        }
        drop(rebuilding);
        if !wait_before_retry(&validation, &mut retry_delay).await {
            return;
        }
    }
}

/// Retry once promptly. Repeated failures must leave time for recovery.
async fn wait_before_retry(validation: &IndexValidation, delay: &mut Duration) -> bool {
    if !delay.is_zero() {
        tokio::select! {
            () = validation.cancellation.cancelled() => return false,
            () = tokio::time::sleep(*delay) => {}
        }
    }
    *delay = ((*delay).max(INDEX_DEBOUNCE) * 2).min(Duration::from_secs(1));
    true
}

/// Follow settings changes until a rebuild or background check is due.
/// Work left over from the last turn already has a reason to run.
async fn next_rebuild_trigger(
    context: &IndexSupervisorContext,
    settings: &mut Option<watch::Receiver<ServerConfiguration>>,
    background: &mut background::BackgroundValidation,
    version_control: &mut background::VersionControlHold,
    invalidations: &mut mpsc::Receiver<()>,
    immediate: bool,
) -> Option<background::Trigger> {
    let validation = &context.validation;
    loop {
        follow_server_settings(context, settings, background, version_control).await;
        background.hold_large_sources(context).await;
        if validation
            .check_requested
            .notified()
            .now_or_never()
            .is_some()
        {
            background.owe();
        }
        if immediate {
            return Some(background.trigger_now());
        }
        validation.note_git_writes(GitWrites::Over);
        tokio::select! {
            biased;
            next = background.next(invalidations, &validation.cancellation) => return next,
            () = validation.server_settings_moved(settings) => {}
            () = validation.check_requested.notified() => background.owe(),
        }
    }
}

/// Starts the background preparation. A failure is published; the supervisor ends with it, and
/// with a stop.
async fn start_background(
    context: &IndexSupervisorContext,
) -> Option<(
    background::BackgroundValidation,
    background::VersionControlHold,
)> {
    match background::start(context).await {
        Ok(started) => started,
        Err(error) => {
            let validation = &context.validation;
            if !validation.cancellation.is_cancelled() {
                publish_rebuild_failure(context, validation.observed_epoch(), error).await;
            }
            None
        }
    }
}

/// The initial publication; a failure is published under the epoch the preparation queued.
async fn prepare_supervised(context: &IndexSupervisorContext) {
    if let Err(failure) = prepare_initial_workspace_with_epoch(context).await
        && let Some(epoch) = failure.queued_epoch
    {
        publish_rebuild_failure(context, epoch, failure.error).await;
    }
}

/// Takes over the `[server]` values in force: those of the server that holds the workspace
/// once it named them, else those of the accepted configuration published last.
async fn follow_server_settings(
    context: &IndexSupervisorContext,
    settings: &mut Option<watch::Receiver<ServerConfiguration>>,
    background: &mut background::BackgroundValidation,
    version_control: &mut background::VersionControlHold,
) {
    if settings.is_none() {
        *settings = context
            .validation
            .server_settings()
            .map(ServerSettings::subscribe);
    }
    if let Some(settings) = settings {
        let server = settings.borrow_and_update();
        background.follow(&server);
        version_control.follow(&server);
        return;
    }
    let (current, _) = read_published(&context.published).await.snapshot();
    if current.configuration.is_accepted() {
        let server = current.configuration.server_configuration();
        background.follow(&server);
        version_control.follow(&server);
    }
}

/// Compares the commits after a Git command. A failure stays owed for the next turn, and named
/// work goes on. Answers whether the supervisor stopped meanwhile.
async fn compare_commits_owed(context: &IndexSupervisorContext) -> bool {
    let Err(error) = git_position::compare_commits(context).await else {
        return false;
    };
    if context.validation.cancellation.is_cancelled() {
        return true;
    }
    rift_tracing::warn!(
        component = "index",
        operation = "index.git.compare",
        error.slug = error.slug().as_str(),
        error = %error,
        "the comparison after a Git command failed"
    );
    false
}

/// Whether the publication in force leaves nothing to rebuild.
async fn owes_no_rebuild(context: &IndexSupervisorContext) -> bool {
    let validation = &context.validation;
    let pending_is_empty = {
        let pending = validation.locked_pending();
        !pending.covers_whole_workspace() && pending.paths.is_empty()
    };
    let state = read_published(&context.published).await;
    let current = state.snapshot().0;
    // A publication answers for a base asked for while it was built, and did not take it.
    (pending_is_empty
        && validation.observed_epoch() <= current.epoch
        && !validation.owes_base(&current))
        || state.retains_source_limit_failure(validation.observed_epoch())
}

/// Rebuilds what `request` took, under the span that names its trigger.
async fn rebuild_observed(
    context: &IndexSupervisorContext,
    request: RebuildRequest,
    capture: impl CaptureWorkspace + Send + 'static,
) -> Result<RebuildOutcome, RiftError> {
    let epoch = request.epoch;
    rift_tracing::debug!(
        component = "index",
        operation = "watch.batch",
        epoch,
        whole_workspace = request.work.covers_whole_workspace(),
        "filesystem invalidations coalesced"
    );
    let span = rift_tracing::info_span!(
        "index.build",
        component = "index",
        workspace = %context.root.display(),
        trigger = request.work.rebuild_trigger(),
        epoch
    );
    span.instrument(rebuild_workspace(context, request, capture))
        .await
}

/// Waits for a quiet observation window before taking the work announced by a burst.
async fn wait_for_index_quiet(validation: &IndexValidation) -> bool {
    for _ in 0..INDEX_DEBOUNCE_WINDOWS_MAX {
        let read_capture = validation.read_capture.notified();
        tokio::pin!(read_capture);
        read_capture.as_mut().enable();
        if validation.locked_pending().has_read_capture() {
            return !validation.cancellation.is_cancelled();
        }
        let before = validation.observed_epoch();
        tokio::select! {
            biased;
            () = validation.cancellation.cancelled() => return false,
            () = &mut read_capture => {
                if validation.locked_pending().has_read_capture() {
                    return true;
                }
                continue;
            }
            () = tokio::time::sleep(INDEX_DEBOUNCE) => {}
        }
        if validation.observed_epoch() == before {
            break;
        }
    }
    true
}

/// Records one failed rebuild under the publication lane and wakes the requests waiting
/// on it; a failure the pool can no longer record marks the watch unhealthy instead.
async fn publish_rebuild_failure(context: &IndexSupervisorContext, epoch: u64, error: RiftError) {
    let causes = rift_error::causes(&error).join("; ");
    rift_tracing::warn!(
        component = "index",
        operation = "index.build",
        epoch,
        error_code = crate::failure::wire_code_for_error(&error)
            .unwrap_or_else(|| "internal_error".to_owned()),
        error = %error,
        causes,
        "index rebuild failed"
    );
    let failed_state = Arc::clone(&context.published);
    let failed_validation = Arc::clone(&context.validation);
    let recorded = context
        .lanes
        .collection
        .run("index failure publication", move || {
            Ok(record_rebuild_failure(
                &failed_state,
                &failed_validation,
                epoch,
                error,
            ))
        })
        .await;
    if recorded.is_err() {
        let _ = context.validation.observe_watch_failure();
    }
    context.validation.changed.notify_waiters();
}

/// Rebuilds and atomically publishes only a still-current candidate, handing the lexical
/// lane what the candidate owes the store as it publishes.
///
/// The capture and the publication run as separate operations. The candidate is captured
/// with the change lane held, so no workspace mutation lands inside it. The publication
/// check then takes the same linearization point filesystem observation takes, so a
/// candidate superseded while it was built cannot become current, and the lexical write
/// is handed over under that same point, so the lane runs writes in publication order.
/// The rebuild never waits for the transaction: a request that captures the publication
/// before the transaction lands is told so by `search`.
///
/// An observation whose every named path already holds the bytes the publication holds,
/// under the same configuration, is answered by that publication: the capture builds
/// nothing and answers [`CapturedRebuild::Unchanged`], the candidate sharing the
/// publication's read service is stamped with the observation's epoch under the same
/// linearization, so requests waiting on that epoch proceed, and the outcome is
/// [`RebuildOutcome::Unchanged`]: nothing is recorded as a publication, and the supervisor
/// hands it to the population lane alone.
///
/// A superseded candidate hands nothing to the lane. A capture superseded while it runs
/// stops between files or at a phase boundary; see [`RunningCapture`]. That capture, and
/// one superseded at publication, records its epoch and wakes reads, so a read captures
/// the tree again and answers stale when it moved since that read's previous capture,
/// while changes keep waiting for a current publication.
///
/// Each blocking operation races the supervisor's cancellation token. A stop that lands
/// while the capture scans a large tree answers [`RebuildOutcome::Cancelled`] at once
/// instead of after the scan, and the supervisor ends on that answer.
///
/// # Errors
///
/// Returns [`RiftError`] when the capture fails. Nothing publishes then, so a current-tree
/// request meets the recorded rebuild failure and answers from the previous snapshot.
///
/// # Cancel safety
///
/// Dropping this future, or losing the race to the token, stops neither the capture nor
/// the publication once its closure runs. [`Lane::run`](crate::blocking::Lane::run) moves its permit into
/// the `spawn_blocking` closure and drops it only when that closure returns, and tokio
/// documents the closure's thread as beyond reach: "tasks spawned using `spawn_blocking`
/// cannot be aborted because they are not async", and "If a `JoinHandle` is dropped, then
/// the task continues running in the background and its return value is lost". The
/// running closure therefore holds the change lane and its permit until it ends on its
/// own, and its result is dropped. A future dropped while it still queues for the permit
/// spawns nothing. The capture meets the token at its next phase boundary and returns
/// its work to the observation; a publication that took its locks before the token was
/// cancelled still lands, and nobody hands it to the lanes.
///
/// Each rebuild counts once into `index.rebuilds` under the trigger its observation names,
/// [`PendingWork::rebuild_trigger`].
pub(crate) async fn rebuild_workspace(
    context: &IndexSupervisorContext,
    request: RebuildRequest,
    capture: impl CaptureWorkspace + Send + 'static,
) -> Result<RebuildOutcome, RiftError> {
    let trigger = request.work.rebuild_trigger();
    let result = rebuild_captured(context, request, capture, trigger).await;
    count_rebuild(trigger, rebuild_error_type(&result));
    result
}

/// Captures and publishes one rebuild, as [`rebuild_workspace`] documents; a publication
/// records `trigger`.
///
/// Work that does not ask for the whole workspace runs on the turn of an edit first, and so
/// does work that asks for it while a read waits. When the capture finds that it needs a whole
/// index, that turn ends and the same work is captured again on a turn that may build one.
/// A move of `HEAD` during capture also requires a whole capture at the new commit.
/// No turn after the first is an edit's.
async fn rebuild_captured<Capture: CaptureWorkspace + Send + 'static>(
    context: &IndexSupervisorContext,
    mut request: RebuildRequest,
    mut capture: Capture,
    trigger: &'static str,
) -> Result<RebuildOutcome, RiftError> {
    request.work.turn = request.work.first_turn();
    loop {
        match rebuild_on_turn(context, request, capture, trigger).await? {
            RebuildAttempt::Ended(outcome) => return Ok(outcome),
            RebuildAttempt::NeedsWhole(again, used, head) => {
                // A retry skips the supervisor turn that normally starts the new
                // commit alongside the build of the save that followed it.
                if let Some(head) = head {
                    drop(prepare_commit_at(context, &head).await);
                }
                (request, capture) = (again, used);
            }
        }
    }
}

/// How one attempt of [`rebuild_captured`] ended.
enum RebuildAttempt<Capture> {
    Ended(RebuildOutcome),
    /// The request to capture again, its capture, and the new commit if `HEAD` moved.
    NeedsWhole(RebuildRequest, Capture, Option<String>),
}

/// Captures and publishes `request` on the turn its work names.
async fn rebuild_on_turn<Capture: CaptureWorkspace + Send + 'static>(
    context: &IndexSupervisorContext,
    mut request: RebuildRequest,
    capture: Capture,
    trigger: &'static str,
) -> Result<RebuildAttempt<Capture>, RiftError> {
    let epoch = request.epoch;
    let root = context.root.clone();
    let limits = context.limits;
    let captured_state = Arc::clone(&context.published);
    let captured_validation = Arc::clone(&context.validation);
    // One turn covers the capture and its publication. Each blocking closure keeps its
    // own share, so a cancelled caller that stops waiting leaves the turn with the
    // closure that still runs.
    let Some(turn) = context.rebuild_turn(request.work.turn).await else {
        return Ok(RebuildAttempt::Ended(RebuildOutcome::Cancelled));
    };
    if request.work.turn == RebuildTurn::Comparison {
        request.work.turn = if turn.is_edit() {
            RebuildTurn::Edit
        } else {
            RebuildTurn::Whole
        };
    }
    let turn = Arc::new(turn);
    let capture_turn = Arc::clone(&turn);
    let is_main = context
        .peers
        .as_ref()
        .is_some_and(|peers| peers.is_main(&root));
    let (captured, capture, captured_at, next_head) = tokio::select! {
        () = context.validation.cancellation.cancelled() => {
            return Ok(RebuildAttempt::Ended(RebuildOutcome::Cancelled));
        }
        captured = context.lanes.collection.run_rebuild("filesystem index rebuild", capture_turn, move || {
            // Read HEAD on the edit worker, just before capturing files. The first
            // publication can still be using every Tokio blocking thread.
            let captured_at = crate::peers::main_head(&root).map(|head| {
                let complete = is_main && request.work.completes(&head);
                (head, complete)
            });
            let mut moved = false;
            let mut next_head = None;
            let mut captured = capture_rebuild_with(
                &root, limits, &captured_state, &captured_validation, request,
                |root, limits, request| {
                    let result = capture(root, limits, request)?;
                    let after = crate::peers::main_head(root);
                    if after.as_ref() == captured_at.as_ref().map(|(head, _)| head) {
                        return Ok(result);
                    }
                    moved = true;
                    next_head = after;
                    Ok(WorkspaceCandidate::NeedsWhole { compared: false })
                },
            )?;
            if moved && let CapturedRebuild::NeedsWhole(again) = &mut captured {
                again.work.escalate();
            }
            Ok((captured, capture, captured_at, next_head))
        }) => captured?,
    };
    let head = CheckoutHead::Captured(captured_at.as_ref().map(|(head, _)| head.clone()));
    let captured_at = captured_at.filter(|_| is_main);
    let outcome = match captured {
        CapturedRebuild::Candidate {
            published,
            change_set,
            write,
            work,
        } => {
            let lexical = context
                .lexical
                .clone()
                .map(|lane| LexicalHandoff { lane, write, head });
            let outcome =
                publish_captured(context, published, change_set, work, lexical, turn).await?;
            if outcome == RebuildOutcome::Published {
                ensure_dependency_context_read(context).await;
                context.lanes.content_cache().schedule_repository_flush();
                trace_publication(epoch, trigger);
                offer_published_base(context, captured_at).await;
            }
            outcome
        }
        CapturedRebuild::Unchanged { published, work } => {
            let unchanged = ChangeSet::Incremental(PathChanges::default());
            let outcome = publish_captured(context, published, unchanged, work, None, turn).await?;
            if outcome == RebuildOutcome::Published {
                ensure_dependency_context_read(context).await;
                offer_published_base(context, captured_at).await;
            }
            match outcome {
                RebuildOutcome::Published => RebuildOutcome::Unchanged,
                other => other,
            }
        }
        CapturedRebuild::NeedsWhole(again) => {
            return Ok(RebuildAttempt::NeedsWhole(again, capture, next_head));
        }
        CapturedRebuild::Superseded => RebuildOutcome::Superseded,
        CapturedRebuild::Cancelled => RebuildOutcome::Cancelled,
    };
    Ok(RebuildAttempt::Ended(outcome))
}

/// Tells the linked worktrees of the repository that the main checkout published, when this
/// is the main checkout: they rebase when its `HEAD` moved. Folds the difference of any
/// checkout once it outgrew the whole index it lies over, and compares a linked worktree
/// whose own `HEAD` moved with the main checkout's base.
///
/// `captured_at` is the commit `HEAD` named as the capture started, and whether the capture
/// covered every file of that commit: a whole one, or one of the files the commit moved. A
/// capture of other named paths can miss files of a commit whose events are still on their
/// way, so it is no base: the supervisor is asked to compare the commits, and the
/// publication that holds the files that differ is.
async fn offer_published_base(
    context: &IndexSupervisorContext,
    captured_at: Option<(String, bool)>,
) {
    context.validation.settle_next_base();
    let Some(peers) = &context.peers else {
        return;
    };
    let gate = &context.lanes.gate;
    // A head is captured for the main checkout alone.
    match captured_at {
        Some((head, true)) => peers.main_published(&context.root, head, gate).await,
        Some((head, false)) if peers.bases_differ_from(&head) => {
            let _ = context.validation.observe_git_control();
        }
        _ => peers.fold_outgrown(&context.root, gate).await,
    }
    if context.validation.take_moved_head() {
        peers.head_moved(&context.root, gate);
    }
}

/// Publishes one captured candidate on the pool, racing the supervisor's cancellation.
///
/// # Errors
///
/// Returns [`RiftError`] when the pool refuses the publication.
///
/// # Cancel safety
///
/// As for [`rebuild_workspace`]: a publication whose closure already runs still lands,
/// and this future answers [`RebuildOutcome::Cancelled`] without waiting for it.
async fn publish_captured(
    context: &IndexSupervisorContext,
    candidate: Arc<PublishedWorkspace>,
    change_set: ChangeSet,
    work: PendingWork,
    lexical: Option<LexicalHandoff>,
    turn: Arc<CollectionTurn>,
) -> Result<RebuildOutcome, RiftError> {
    let root = context.root.clone();
    let published = Arc::clone(&context.published);
    let validation = Arc::clone(&context.validation);
    let publication =
        context
            .lanes
            .collection
            .run_rebuild("filesystem index publication", turn, move || {
                Ok(finish_rebuild(
                    &root,
                    &published,
                    &validation,
                    &candidate,
                    &change_set,
                    work,
                    lexical,
                ))
            });
    tokio::select! {
        () = context.validation.cancellation.cancelled() => Ok(RebuildOutcome::Cancelled),
        outcome = publication => outcome,
    }
}

/// What one capture leaves for the commit and the publication that follow it.
pub(crate) enum CapturedRebuild {
    /// A stable candidate, what it owes the lexical index, and the observation it answers.
    Candidate {
        /// The candidate publication.
        published: Arc<PublishedWorkspace>,
        /// What the rebuild covers against the publication it captured from, which the
        /// engine feed hands on.
        change_set: ChangeSet,
        /// What the lexical index applies before that candidate publishes.
        write: LexicalWrite,
        /// The observation's work, returned to the supervisor when nothing publishes.
        work: PendingWork,
    },
    /// Every path the observation named already holds the bytes the publication holds,
    /// under the same configuration. The candidate shares the publication's read service
    /// and carries the observation's epoch; publishing it answers the requests waiting on
    /// that epoch with nothing built and no lexical write owed.
    Unchanged {
        /// The publication's twin under the observation's epoch.
        published: Arc<PublishedWorkspace>,
        /// The observation's work, returned to the supervisor when nothing publishes.
        work: PendingWork,
    },
    /// The rebuild ran on the turn of an edit and needs a whole index. The request asks for
    /// the same work on a turn that may build one.
    NeedsWhole(RebuildRequest),
    /// The observation was already superseded, a later observation superseded the capture
    /// while it ran, or configuration moved during the capture.
    Superseded,
    /// The supervisor was cancelled before the capture ran, or before its candidate was
    /// handed on; the observation's work is returned and nothing publishes.
    Cancelled,
}

/// Runs one serialized capture over an injectable candidate builder, so tests can force
/// each superseded arm deterministically instead of racing the scan.
///
/// An attempt that captures nothing returns its observation's work to the supervisor:
/// publication is the acknowledgement that lets those paths be dropped, so a superseded
/// candidate leaves the next rebuild owing exactly what this one owed plus whatever landed
/// while it ran.
///
/// A stable candidate whose change set is empty, under the configuration the publication
/// was built under, built nothing: `shared_workspace_candidate` shares the publication's
/// read service when [`PathChanges::resolve`] dropped every observed path, so no file was
/// read again and no lexical write is owed. Such a capture answers
/// [`CapturedRebuild::Unchanged`], and the caller stamps the publication with the
/// observation's epoch instead of publishing and handing on a twin of it.
///
/// A capture that a later observation superseded while it ran answers
/// [`WorkspaceCandidate::Superseded`]. The attempt returns its work, records its epoch as
/// superseded, and wakes the reads waiting on it, exactly as a candidate superseded at
/// publication does.
///
/// The supervisor's cancellation is checked at the phase boundaries: before the capture
/// runs, and before the candidate's lexical write is derived. A stop that lands during a
/// long scan therefore ends the attempt at the next boundary, with its work returned.
pub(crate) fn capture_rebuild_with(
    root: &Path,
    limits: WorkspaceIndexLimits,
    published: &RwLock<IndexState>,
    validation: &IndexValidation,
    mut request: RebuildRequest,
    capture: impl FnOnce(
        &Path,
        WorkspaceIndexLimits,
        &RebuildRequest,
    ) -> Result<WorkspaceCandidate, RiftError>,
) -> Result<CapturedRebuild, RiftError> {
    if let Err(error) = accept_rebuild(validation) {
        validation.restore_pending(request.work);
        return error.fail();
    }
    if validation.cancellation.is_cancelled() {
        validation.restore_pending(request.work);
        return Ok(CapturedRebuild::Cancelled);
    }
    let previous = published.blocking_read().snapshot().0;
    request.previous = Some(Arc::clone(&previous));
    let candidate = match capture(root, limits, &request) {
        Ok(candidate) => candidate,
        Err(error) => {
            validation.restore_pending(request.work);
            if request.cancellation.is_cancelled() || validation.cancellation.is_cancelled() {
                return Ok(CapturedRebuild::Cancelled);
            }
            return error.fail();
        }
    };
    let (candidate, change_set) = match candidate {
        WorkspaceCandidate::Stable {
            published,
            change_set,
        } => (published, change_set),
        WorkspaceCandidate::NeedsWhole { compared } => {
            request.previous = None;
            request.work.turn = if compared {
                RebuildTurn::Compared
            } else {
                RebuildTurn::Whole
            };
            return Ok(CapturedRebuild::NeedsWhole(request));
        }
        WorkspaceCandidate::ConfigurationChanged => {
            let _ = validation.observe_whole_workspace();
            return Ok(CapturedRebuild::Superseded);
        }
        WorkspaceCandidate::Superseded => {
            validation.restore_pending(request.work);
            validation.record_superseded(request.epoch);
            return Ok(CapturedRebuild::Superseded);
        }
    };
    if validation.cancellation.is_cancelled() {
        validation.restore_pending(request.work);
        return Ok(CapturedRebuild::Cancelled);
    }
    let unchanged = (change_set.is_empty() || Arc::ptr_eq(&candidate.reads, &previous.reads))
        && candidate.configuration.file_state == previous.configuration.file_state;
    if unchanged {
        return Ok(CapturedRebuild::Unchanged {
            published: candidate,
            work: request.work,
        });
    }
    // The base already holds its use directory. Finish the edited layer here
    // so attaching local edges needs no blocking preparation on a read.
    if validation.serves_reads {
        candidate.reads.workspace_index().prepare_uses();
    }
    // The store keeps the rows of one derivation apart from those of another, so the first
    // publication under a new one writes every file.
    let write = if candidate.configuration.index_configuration()
        != previous.configuration.index_configuration()
    {
        lexical_write(&candidate, &ChangeSet::Full)
    } else if matches!(change_set, ChangeSet::Incremental(_))
        && candidate.revision == previous.revision
    {
        // A file that keeps changing is left out again. Its rows stand, and a
        // new write would keep every search waiting.
        LexicalWrite::Paths(BTreeSet::new())
    } else {
        lexical_write(&candidate, &change_set)
    };
    Ok(CapturedRebuild::Candidate {
        published: candidate,
        change_set,
        write,
        work: request.work,
    })
}

/// Publishes one candidate and hands the lane its lexical write, or returns its
/// observation's work when the tree moved underneath it or the supervisor was cancelled.
pub(crate) fn finish_rebuild(
    root: &Path,
    published: &RwLock<IndexState>,
    validation: &IndexValidation,
    candidate: &Arc<PublishedWorkspace>,
    change_set: &ChangeSet,
    work: PendingWork,
    lexical: Option<LexicalHandoff>,
) -> RebuildOutcome {
    let outcome = publish_rebuild_after(
        root,
        published,
        validation,
        candidate,
        change_set,
        lexical,
        || {},
    );
    if outcome == RebuildOutcome::Published {
        validation.changed.notify_waiters();
    } else {
        validation.restore_pending(work);
        if outcome == RebuildOutcome::Superseded {
            validation.record_superseded(candidate.epoch);
        }
    }
    outcome
}

/// Refuses a rebuild when the watcher failed.
///
/// A rebuild whose observation moved on before its capture starts still runs: its
/// candidate publishes under its own epoch; see [`CandidateAnswer::publication`].
pub(crate) fn accept_rebuild(validation: &IndexValidation) -> Result<(), RiftError> {
    if validation.watch_failed.load(Ordering::Acquire) {
        return errors::server::read_unavailable()
            .operation("filesystem index rebuild")
            .detail("filesystem watcher failed")
            .fail();
    }
    Ok(())
}

/// Atomically publishes candidate when observation still matches, with no lexical write to
/// hand over.
#[cfg(test)]
pub(crate) fn publish_rebuild(
    root: &Path,
    published: &RwLock<IndexState>,
    validation: &IndexValidation,
    candidate: &Arc<PublishedWorkspace>,
) -> RebuildOutcome {
    publish_rebuild_after(
        root,
        published,
        validation,
        candidate,
        &ChangeSet::Full,
        None,
        || {},
    )
}

/// Publishes under observation lane; hook enables deterministic overlap tests.
///
/// A published candidate's lexical write is handed to the lane before the lane's lock
/// releases, so two publications hand their writes over in the order they published.
/// Its `change_set`, the rebuild's own against the publication it captured from, reaches
/// the engine hold under the same locks.
/// A candidate that meets a cancelled token under those locks is refused unpublished:
/// the token is cancelled only at shutdown, and the lane it would be handed to has ended.
///
/// A candidate whose epoch the observation already passed still publishes: under the
/// observed epoch when it holds what every path observed since its capture now holds, and
/// under its own epoch when it does not, with those paths left pending for the next
/// rebuild; see [`answered_candidate`] and [`CandidateAnswer::publication`]. Only an
/// observation that asks for another whole capture, or a publication already past the
/// candidate's epoch, refuses it.
pub(crate) fn publish_rebuild_after(
    root: &Path,
    published: &RwLock<IndexState>,
    validation: &IndexValidation,
    candidate: &Arc<PublishedWorkspace>,
    change_set: &ChangeSet,
    lexical: Option<LexicalHandoff>,
    after_state_lock: impl FnOnce(),
) -> RebuildOutcome {
    let PublicationEntry {
        mut state,
        pending: publication,
        writer: _writer,
        observed_epoch,
        answer: candidate,
    } = compare_publication(validation, published, |pending, observed_epoch| {
        let answer = answered_candidate(root, candidate, pending, observed_epoch, &|| {
            validation.cancellation.is_cancelled()
        })
        .publication(candidate)?;
        // Checking a known context can read a manifest or list an environment.
        // Only the context reader can publish beside this rebuild.
        Ok(answer.map(|answer| {
            let Some(current) = validation.current_publication() else {
                return answer;
            };
            #[cfg(test)]
            if let Some(check) = validation.check_context_locks.get() {
                check(validation);
            }
            carrying_known_context(answer, &current, change_set)
        }))
    });
    after_state_lock();
    if validation.cancellation.is_cancelled() {
        drop(state);
        drop(publication);
        return RebuildOutcome::Cancelled;
    }
    let Some(candidate) = candidate.filter(|candidate| candidate.epoch >= state.current.epoch)
    else {
        drop(state);
        drop(publication);
        return RebuildOutcome::Superseded;
    };
    let publishing = Arc::clone(&candidate);
    let previous = Arc::clone(&state.current);
    let published_epoch = candidate.epoch;
    let published = state.publish(candidate, published_epoch);
    if published {
        validation.replace_publication_locked(&publishing);
        // Under the state lock, so no request reads this publication before its
        // engines owe its changed files (engine_read.rs opens and maps index bytes).
        if let Some(engines) = validation.engines.get() {
            engines.owe_publication(&previous, &publishing, change_set);
        }
        if let Some(handoff) = lexical {
            handoff.hand_over(Arc::clone(&publishing));
        }
    }
    drop(state);
    drop(publication);
    if !published {
        return RebuildOutcome::Superseded;
    }
    publishing.warn_rewritten(&previous);
    if published_epoch < observed_epoch {
        validation.record_superseded(observed_epoch);
    }
    RebuildOutcome::Published
}

/// Where one captured candidate stands against the observation made since its capture.
#[derive(Debug)]
enum CandidateAnswer {
    /// The candidate answers the observed epoch: as itself when nothing was observed since
    /// its capture, or as its twin under that epoch when it already holds what every
    /// observed path holds.
    Current(Arc<PublishedWorkspace>),
    /// The observation names a path whose bytes the candidate does not hold, or could not
    /// read under its own policy; a rebuild reading the named paths answers it. A named
    /// whole-workspace observation leaves a complete candidate here too when its inclusion
    /// rules still hold and the visible files moved; the next whole capture answers it.
    Behind,
    /// The observation has no trustworthy paths, the inclusion rules changed, the
    /// candidate is a part of a preparation, or the accepted configuration moved; another
    /// full capture answers it and the candidate does not publish.
    Rescan,
    /// Readers need the cause even if the supervisor retries.
    Failed(RiftError),
}

impl CandidateAnswer {
    /// The publication this answer allows, or nothing when the workspace has to be
    /// captured again.
    ///
    /// A candidate behind the observation still publishes, under the epoch its own capture
    /// took. The paths it does not hold stay the publication lane's pending work, so the
    /// next rebuild reads them as an incremental change, through the same lexical lane and
    /// epoch sequence as every other change. A capture that ran to its end is therefore
    /// never thrown away because another file moved meanwhile, and a workspace whose files
    /// keep changing publishes once for each capture.
    fn publication(
        self,
        candidate: &Arc<PublishedWorkspace>,
    ) -> Result<Option<Arc<PublishedWorkspace>>, RiftError> {
        match self {
            Self::Current(answering) => Ok(Some(answering)),
            Self::Behind => Ok(Some(Arc::clone(candidate))),
            Self::Rescan => Ok(None),
            Self::Failed(error) => Err(error),
        }
    }
}

/// Where `candidate` stands against the observation `pending` holds under
/// `observed_epoch`.
///
/// A candidate answers the epoch its capture took. When the observation moved while the
/// capture ran, the paths that moved are still the lane's pending work, so the same
/// comparison a rebuild makes - [`PathChanges::resolve`] against the candidate's own
/// file keys - says whether the candidate already holds what they name. A candidate that
/// holds all of them answers the later observation too, as its twin under that epoch: a
/// change's own write reaches the watcher after the change captured it, and reading the
/// same bytes a second time is the work this drops. An observation that names a path the
/// candidate does not hold leaves it behind. A named whole-workspace observation compares
/// the inclusion rules and the complete visible file set with the candidate: the same rules
/// and files answer it, the same rules and other files leave a complete candidate behind,
/// and other rules ask for a rescan. A watcher gap leaves a complete capture behind
/// when its rules still hold. An explicit rescan or changed configuration supersedes it.
///
/// Named full observations inspect the whole tree under [`WorkspaceIndexLimits`]. Other
/// observations read one file state per retained path. Both run before publication takes the locks.
fn answered_candidate(
    root: &Path,
    candidate: &Arc<PublishedWorkspace>,
    pending: &PendingWork,
    observed_epoch: u64,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> CandidateAnswer {
    if !matches!(
        captured_build_paths_match(root, &candidate.reads, cancelled),
        Ok(true)
    ) {
        return CandidateAnswer::Rescan;
    }
    if pending.has_gap() && candidate.preparation.is_none() {
        // Check the rules now and leave the file walk to the pending scan.
        // Partial preparations still answer the files captured so far.
        if candidate.configuration.file_state != configuration_file_state(root) {
            return CandidateAnswer::Rescan;
        }
        let configuration = &candidate.configuration;
        return match configuration
            .index_limits(candidate.reads.workspace_limits())
            .and_then(|limits| matching_policy(root, candidate, configuration, limits, cancelled))
        {
            Ok(Some(_)) => CandidateAnswer::Behind,
            Ok(None) => CandidateAnswer::Rescan,
            Err(error) => CandidateAnswer::Failed(error),
        };
    }
    if pending.whole_waits {
        // The whole work waits for the Git index lock, so its answer comes later whatever
        // it finds. This candidate holds the files named before it.
        return if candidate.configuration.file_state == configuration_file_state(root) {
            CandidateAnswer::Behind
        } else {
            CandidateAnswer::Rescan
        };
    }
    if candidate.epoch == observed_epoch {
        return CandidateAnswer::Current(Arc::clone(candidate));
    }
    if pending.is_unscoped()
        || candidate.configuration.file_state != configuration_file_state(root)
        || candidate.holds_files_below_a_gone_path(root, &pending.paths)
        || candidate.names_an_opened_folder(root, &pending.paths)
    {
        return CandidateAnswer::Rescan;
    }
    if pending.covers_whole_workspace() {
        if candidate.preparation.is_some() {
            return CandidateAnswer::Rescan;
        }
        let standing = candidate
            .configuration
            .index_limits(candidate.reads.workspace_limits())
            .and_then(|limits| {
                whole_workspace_standing(
                    root,
                    candidate,
                    &candidate.configuration,
                    limits,
                    cancelled,
                )
            });
        return match standing {
            Ok(WholeWorkspaceStanding::Unchanged) => CandidateAnswer::Current(Arc::new(
                candidate.under(candidate.configuration.clone(), observed_epoch),
            )),
            // The capture ran to its end under rules that still hold. It publishes under
            // its own epoch, and the observation stays pending for the next whole capture.
            Ok(WholeWorkspaceStanding::FilesMoved) => CandidateAnswer::Behind,
            Ok(WholeWorkspaceStanding::RulesChanged) => CandidateAnswer::Rescan,
            Err(error) => {
                rift_tracing::warn!(
                    component = "index",
                    operation = "index.build",
                    error.slug = error.slug().as_str(),
                    error = %error,
                    "whole-workspace comparison of a captured candidate failed"
                );
                CandidateAnswer::Failed(error)
            }
        };
    }
    if !candidate.holds_observed(root, &pending.paths) {
        return CandidateAnswer::Behind;
    }
    let twin = candidate.under(candidate.configuration.clone(), observed_epoch);
    CandidateAnswer::Current(Arc::new(twin))
}

/// Records failure under same observation linearization as publication.
pub(crate) fn record_rebuild_failure(
    published: &RwLock<IndexState>,
    validation: &IndexValidation,
    epoch: u64,
    error: RiftError,
) -> bool {
    let PublicationEntry {
        mut state,
        pending: publication,
        writer,
        observed_epoch,
        ..
    } = lock_publication(validation, published);
    let recorded = state.record_failure(epoch, observed_epoch, error);
    drop(state);
    drop(publication);
    drop(writer);
    if recorded {
        validation.forget_read_asks(observed_epoch);
    }
    recorded
}

/// Emits the one record of a superseded rebuild: the epoch it answered for and the epoch
/// the observation stood at when the supervisor took its outcome.
///
/// A superseded rebuild publishes nothing and records no failure, so this record is what
/// names the rebuild a waiting read was woken by.
fn trace_superseded(epoch: u64, observed_epoch: u64) {
    rift_tracing::debug!(
        component = "index",
        operation = "index.build",
        epoch,
        observed_epoch,
        "index rebuild superseded"
    );
}

/// Emits the one record of a preparation batch whose publication the observation under
/// the publication lane superseded: the epoch its candidate answers, the epoch the
/// observation stood at, and the `index.rebuild.trigger` of the rebuild `pending` starts.
///
/// The record is at `info`, beside the preparation's own progress records, because the
/// startup publication it names falls to the supervisor's next rebuild.
fn trace_preparation_superseded(epoch: u64, observed_epoch: u64, pending: &PendingWork) {
    rift_tracing::info!(
        component = "index",
        operation = "index.build",
        epoch,
        observed_epoch,
        trigger = pending.rebuild_trigger(),
        "index preparation superseded"
    );
}

/// Emits one path-free publication event for a rebuild `trigger` started.
pub(crate) fn trace_publication(epoch: u64, trigger: &'static str) {
    rift_tracing::info!(
        component = "index",
        operation = "index.publish",
        trigger,
        epoch,
        "index snapshot published"
    );
}

#[cfg(test)]
pub(crate) mod lexical_double {
    //! A lexical store a test controls, for the lane and for a server built over it.

    use std::future::Future;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use rift_error::{RiftError, errors};
    use rift_index::{LexicalChange, LexicalSource, LexicalStamp, TrigramBatch, WorkspaceFileKeys};
    use rift_search::SearchIndex;
    use tokio::sync::{Semaphore, watch};

    use super::{LexicalLaneBounds, LexicalStore};

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    /// Polls one lane pass a test waits on before it gives up: three seconds, at
    /// [`LANE_POLL`] each.
    pub(crate) const LANE_ATTEMPTS_MAX: usize = 60;
    /// Longest a test waits for the lexical lane, this double, or the supervisor to reach
    /// a state it expects.
    ///
    /// Each wait ends as soon as the state holds, so a passing test never spends this
    /// bound: it only ends a wait for a state that never comes, with that wait's own
    /// message, well inside nextest's one-minute deadline. The slowest of these tests took
    /// 2.4 s from start to end on the slowest CI runner, macos-15-intel, so a runner three
    /// times slower still ends every wait inside half of it.
    pub(crate) const LANE_WAIT_MAX: Duration = Duration::from_secs(15);
    /// Time between checks for work on another thread.
    const LANE_POLL: Duration = Duration::from_millis(50);

    /// A paused Tokio clock can run through every attempt before the worker gets a turn.
    /// A blocking task keeps that clock still while the worker gets real time to run.
    pub(super) async fn wait_for_lane_poll() {
        tokio::task::spawn_blocking(|| std::thread::sleep(LANE_POLL))
            .await
            .expect("the wait between lane polls must finish");
    }

    /// Bounds that never leave a unit out and never split a write into parts.
    pub(crate) const UNBOUNDED: LexicalLaneBounds = LexicalLaneBounds {
        unit_bytes_max: usize::MAX,
        transaction_units_max: usize::MAX,
        transaction_bytes_max: usize::MAX,
    };
    /// The product version a test lane derives its rows under.
    pub(crate) const PRODUCT_VERSION: &str = "0.0.45";

    /// A lexical store a test controls: every write records what it was asked and waits for
    /// one permit before it answers, refusing changes, recorded-file-key reads, or trigram
    /// batches when told to, and writing through to the attached index when one is held. A write whose future is dropped while the
    /// store still holds it is counted, so a test can prove an abort reached it.
    ///
    /// Trigram batches pass through to the attached index without a permit, and wait at a
    /// gate of their own while a test holds them.
    pub(crate) struct StoreDouble {
        permits: Semaphore,
        calls: Mutex<Vec<(&'static str, String)>>,
        applied: Mutex<Vec<Vec<rift_core::ProjectPath>>>,
        refuse_changes: AtomicBool,
        refuse_reads: AtomicBool,
        refuse_trigrams: AtomicBool,
        inner: Mutex<Option<Arc<SearchIndex>>>,
        dropped_while_held: AtomicUsize,
        trigram_gate: watch::Sender<TrigramGate>,
        trigram_arrivals: watch::Sender<usize>,
        trigram_batches: AtomicUsize,
        log_carries: watch::Sender<usize>,
    }

    /// Which trigram batches wait at the double's gate, and how many held ones may pass.
    #[derive(Clone, Copy, Debug, Default)]
    struct TrigramGate {
        /// Batches arriving once the store took at least this many writes wait; `None`
        /// lets every batch through.
        held_after_writes: Option<usize>,
        /// Held batches that may still pass.
        permits: usize,
    }

    impl TrigramGate {
        /// Whether a batch arriving after `writes` writes waits at the gate.
        fn holds(self, writes: usize) -> bool {
            self.held_after_writes.is_some_and(|after| writes >= after)
        }

        /// Whether such a batch may go on now.
        fn passes(self, writes: usize) -> bool {
            !self.holds(writes) || self.permits > 0
        }

        /// Spends a permit on such a batch, when it was held.
        fn spend(&mut self, writes: usize) {
            if self.holds(writes) {
                self.permits = self.permits.saturating_sub(1);
            }
        }
    }

    /// One write the store holds at its gate: its drop is counted unless the write was
    /// released first.
    struct HeldWrite<'store> {
        dropped_while_held: &'store AtomicUsize,
        released: bool,
    }

    impl HeldWrite<'_> {
        /// The write got its permit, so its later drop is a write that ran.
        fn release(mut self) {
            self.released = true;
        }
    }

    impl Drop for HeldWrite<'_> {
        fn drop(&mut self) {
            if !self.released {
                self.dropped_while_held.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    impl StoreDouble {
        pub(crate) fn new() -> Arc<Self> {
            Arc::new(Self {
                permits: Semaphore::new(0),
                calls: Mutex::new(Vec::new()),
                applied: Mutex::new(Vec::new()),
                refuse_changes: AtomicBool::new(false),
                refuse_reads: AtomicBool::new(false),
                refuse_trigrams: AtomicBool::new(false),
                inner: Mutex::new(None),
                dropped_while_held: AtomicUsize::new(0),
                trigram_gate: watch::Sender::new(TrigramGate::default()),
                trigram_arrivals: watch::Sender::new(0),
                trigram_batches: AtomicUsize::new(0),
                log_carries: watch::Sender::new(0),
            })
        }

        /// Holds every trigram batch at its gate from now on, until
        /// [`Self::release_trigrams`] or [`Self::release_trigram_batch`].
        pub(crate) fn hold_trigrams(&self) {
            self.hold_trigrams_after_writes(0);
        }

        /// Holds every trigram batch arriving once the store took `writes` writes, so the
        /// batch a lane runs before its first write passes whenever it lands.
        pub(crate) fn hold_trigrams_after_writes(&self, writes: usize) {
            self.trigram_gate.send_replace(TrigramGate {
                held_after_writes: Some(writes),
                permits: 0,
            });
        }

        /// Lets exactly one held trigram batch, waiting or still to come, proceed.
        pub(crate) fn release_trigram_batch(&self) {
            self.trigram_gate.send_modify(|gate| gate.permits += 1);
        }

        /// Lets every held and later trigram batch proceed.
        pub(crate) fn release_trigrams(&self) {
            self.trigram_gate.send_replace(TrigramGate::default());
        }

        /// How many trigram batches reached the gate, held or not.
        pub(crate) fn trigram_arrivals(&self) -> usize {
            *self.trigram_arrivals.borrow()
        }

        /// Waits until `count` trigram batches reached the gate, held or not.
        pub(crate) async fn trigram_arrivals_reach(&self, count: usize) -> TestResult {
            let mut arrivals = self.trigram_arrivals.subscribe();
            arrivals
                .wait_for(|arrived| *arrived >= count)
                .await
                .map(drop)?;
            Ok(())
        }

        /// Refuses every trigram batch past the gate from now on, as a store that failed
        /// would.
        pub(crate) fn refuse_trigrams(&self) {
            self.refuse_trigrams.store(true, Ordering::SeqCst);
        }

        /// How many trigram batches passed the gate.
        pub(crate) fn trigram_batches(&self) -> usize {
            self.trigram_batches.load(Ordering::SeqCst)
        }

        /// How many times the lane had the log carried over.
        pub(crate) fn log_carries(&self) -> usize {
            *self.log_carries.borrow()
        }

        /// Waits until the lane had the log carried over `count` times.
        pub(crate) async fn log_carries_reach(&self, count: usize) -> TestResult {
            let mut carries = self.log_carries.subscribe();
            carries
                .wait_for(|carried| *carried >= count)
                .await
                .map(drop)?;
            Ok(())
        }

        /// How many writes had their future dropped while the store still held them.
        pub(crate) fn dropped_while_held(&self) -> usize {
            self.dropped_while_held.load(Ordering::SeqCst)
        }

        /// Writes every released write through to `index` from now on.
        pub(crate) fn attach(&self, index: Arc<SearchIndex>) {
            *self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(index);
        }

        /// Refuses every change write from now on, as a store that failed would.
        pub(crate) fn refuse_changes(&self) {
            self.refuse_changes.store(true, Ordering::SeqCst);
        }

        /// Accepts change writes again, as a store that recovered would.
        pub(crate) fn accept_changes(&self) {
            self.refuse_changes.store(false, Ordering::SeqCst);
        }

        /// Refuses every recorded-file-key read until [`Self::accept_reads`].
        pub(crate) fn refuse_reads(&self) {
            self.refuse_reads.store(true, Ordering::SeqCst);
        }

        /// Answers recorded-file-key reads again, as a store that recovered would.
        pub(crate) fn accept_reads(&self) {
            self.refuse_reads.store(false, Ordering::SeqCst);
        }

        /// The paths each write asked of the store replaced, in the order asked.
        pub(crate) fn applied(&self) -> Vec<Vec<rift_core::ProjectPath>> {
            self.applied
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }

        /// Lets exactly one write, held or still to come, proceed.
        pub(crate) fn release_one(&self) {
            self.permits.add_permits(1);
        }

        /// Every write asked of the store so far: its form and the revision it stamps.
        pub(crate) fn calls(&self) -> Vec<(&'static str, String)> {
            self.calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }

        /// Waits under a bound until `count` writes were asked of the store.
        pub(crate) async fn calls_within_bound(
            &self,
            count: usize,
        ) -> TestResult<Vec<(&'static str, String)>> {
            for _attempt in 0..LANE_ATTEMPTS_MAX {
                let calls = self.calls();
                if calls.len() >= count {
                    return Ok(calls);
                }
                wait_for_lane_poll().await;
            }
            Err(format!("the store never saw {count} writes: {:?}", self.calls()).into())
        }

        fn attached(&self) -> Option<Arc<SearchIndex>> {
            self.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }

        async fn write(
            &self,
            form: &'static str,
            tree_revision: &str,
            through: impl Future<Output = Result<(), RiftError>>,
        ) -> Result<(), RiftError> {
            self.calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((form, tree_revision.to_owned()));
            let held = HeldWrite {
                dropped_while_held: &self.dropped_while_held,
                released: false,
            };
            let permit = self
                .permits
                .acquire()
                .await
                .map_err(|source| errors::index::lexical_storage().source(source).error())?;
            held.release();
            permit.forget();
            through.await
        }
    }

    impl LexicalStore for StoreDouble {
        async fn recorded(
            &self,
            derivation_revision: &str,
        ) -> Result<Option<WorkspaceFileKeys<LexicalSource>>, RiftError> {
            if self.refuse_reads.load(Ordering::SeqCst) {
                return errors::index::lexical_storage()
                    .source(std::io::Error::other("the double refuses reads"))
                    .fail();
            }
            match self.attached() {
                Some(index) => index.recorded_lexical_files(derivation_revision).await,
                None => Ok(None),
            }
        }

        async fn clear(&self, derivation_revision: &str) -> Result<(), RiftError> {
            self.calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(("clear", String::new()));
            match self.attached() {
                Some(index) => index.clear_lexical(derivation_revision).await,
                None => Ok(()),
            }
        }

        async fn apply(
            &self,
            change: &LexicalChange,
            stamp: &LexicalStamp,
            documentation: Option<&rift_index::DocumentationCollection>,
        ) -> Result<(), RiftError> {
            let through = async {
                if self.refuse_changes.load(Ordering::SeqCst) {
                    return errors::index::lexical_storage()
                        .source(std::io::Error::other("the double refuses changes"))
                        .fail();
                }
                match self.attached() {
                    Some(index) => index.apply(change, stamp, documentation).await,
                    None => Ok(()),
                }
            };
            self.applied
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(change.replaced().to_vec());
            let tree_revision = stamp.tree_revision().unwrap_or_default();
            self.write("apply", tree_revision, through).await
        }

        async fn index_trigrams(&self) -> Result<TrigramBatch, RiftError> {
            self.trigram_arrivals.send_modify(|arrived| *arrived += 1);
            let writes = self.applied().len();
            self.trigram_gate
                .subscribe()
                .wait_for(|gate| gate.passes(writes))
                .await
                .map(drop)
                .map_err(|source| errors::index::lexical_storage().source(source).error())?;
            self.trigram_gate.send_modify(|gate| gate.spend(writes));
            if self.refuse_trigrams.load(Ordering::SeqCst) {
                return errors::index::lexical_storage()
                    .source(std::io::Error::other("the double refuses trigram batches"))
                    .fail();
            }
            self.trigram_batches.fetch_add(1, Ordering::SeqCst);
            match self.attached() {
                Some(index) => index.index_trigrams().await,
                None => Ok(TrigramBatch::default()),
            }
        }

        fn carry_log_over(&self) -> Result<(), RiftError> {
            self.log_carries.send_modify(|carried| *carried += 1);
            Ok(())
        }
    }
}

impl ConfigurationState {
    /// LSP process definitions and exact language bindings from the last acceptance.
    ///
    /// A named `[lsp.<name>]` entry becomes a definition whether or not a language
    /// selects it, so the pool can start it the moment one does. An inline table
    /// belongs to its own language entry alone, so a disabled entry contributes
    /// neither the definition nor the binding.
    pub(crate) fn lsp_runtime_configuration(
        &self,
    ) -> (
        BTreeMap<LspProcessKey, LspConfiguration>,
        BTreeMap<String, LspProcessKey>,
    ) {
        let Ok(configuration) = &self.accepted else {
            return (BTreeMap::new(), BTreeMap::new());
        };
        let mut definitions = configuration
            .lsp
            .iter()
            .map(|(name, lsp)| (LspProcessKey::Named(name.clone()), lsp.clone()))
            .collect::<BTreeMap<_, _>>();
        let mut bindings = BTreeMap::new();
        for (identity, language) in &configuration.languages {
            let Some(lsp) = &language.lsp else {
                continue;
            };
            if !language.enabled {
                continue;
            }
            let key = match lsp {
                LanguageLspConfiguration::Named(name) => LspProcessKey::Named(name.clone()),
                LanguageLspConfiguration::Inline(lsp) => {
                    let key = LspProcessKey::Inline(identity.clone());
                    definitions.insert(key.clone(), lsp.clone());
                    key
                }
            };
            bindings.insert(identity.clone(), key);
        }
        (definitions, bindings)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{ConfigurationFileState, ConfigurationState};
    use crate::failure::{McpErrorExt as _, WireFailure as _};
    use rift_core::{ProjectPath, SourceVisibility};
    use rift_error::errors;
    use rift_protocol::error as wire;
    use rift_server::LspProcessKey;
    #[test]
    fn profile_configuration_file_state_tracks_root_edits() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::create_dir(directory.path().join("docs"))?;
        let path = directory.path().join("rift.toml");
        fs::write(&path, "[profiles.docs]\nroot = 'docs'\n")?;
        let root = directory.path().join("docs");
        let before = super::configuration_file_state(&root);
        fs::write(
            &path,
            "[profiles.docs]\nroot = 'docs'\n[profiles.docs.languages.typescript]\nenabled = false\n",
        )?;
        let after = super::configuration_file_state(&root);
        assert_ne!(before, after);
        assert_eq!(after, super::configuration_file_state(directory.path()));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn replacing_configuration_with_identical_bytes_moves_its_stat_identity() -> TestResult {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("rift.toml");
        let replacement = directory.path().join("replacement.toml");
        let text = "[source]\nrespect_gitignore = false\n";
        fs::write(&path, text)?;
        fs::write(&replacement, text)?;
        let before = super::configuration_file_state(directory.path());
        fs::rename(&replacement, &path)?;
        let after = super::configuration_file_state(directory.path());
        assert_ne!(before, after);
        assert_eq!(
            after,
            ConfigurationFileState::Captured {
                stat: rift_protocol::file_identity::FileStat::of(&fs::metadata(&path)?),
                path: rift_server::configuration_file(directory.path()),
            }
        );
        Ok(())
    }

    #[test]
    fn configuration_capture_covers_content_invalid_policy_and_oversize() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("rift.toml"),
            "[source]\nrespect_gitignore = false\n",
        )?;
        assert!(matches!(
            super::configuration_file_state(directory.path()),
            ConfigurationFileState::Captured { .. }
        ));

        fs::write(directory.path().join("rift.toml"), "invalid = true\n")?;
        let invalid = ConfigurationState::accept(directory.path());
        assert!(invalid.accepted.is_err());
        assert_eq!(invalid.source_visibility(), SourceVisibility::default());
        let (definitions, bindings) = invalid.lsp_runtime_configuration();
        assert!(
            definitions.is_empty() && bindings.is_empty(),
            "an invalid file serves no LSP configuration"
        );

        fs::write(
            directory.path().join("rift.toml"),
            "[lsp.ty]\ncommand = \"uvx\"\n[languages.python]\ninclude = [\"**/*.py\"]\nlsp = \"ty\"\n",
        )?;
        let with_lsp = ConfigurationState::accept(directory.path());
        let (definitions, bindings) = with_lsp.lsp_runtime_configuration();
        let key = LspProcessKey::named("ty");
        assert_eq!(
            definitions
                .get(&key)
                .and_then(|configuration| configuration.command.as_ref())
                .map(rift_protocol::configuration::CommandInput::program),
            Some("uvx"),
            "an accepted LSP definition is served"
        );
        assert_eq!(bindings.get("python"), Some(&key));

        fs::write(
            directory.path().join("rift.toml"),
            vec![
                b'x';
                usize::try_from(rift_server::CONFIGURATION_FILE_BYTES_MAX)
                    .expect("configuration bound must fit usize")
                    + 1
            ],
        )?;
        assert!(matches!(
            super::configuration_file_state(directory.path()),
            ConfigurationFileState::Captured { stat, .. } if stat.length > rift_server::CONFIGURATION_FILE_BYTES_MAX
        ));
        Ok(())
    }

    use std::collections::{BTreeMap, BTreeSet};
    use std::error::Error;
    use std::fs;
    use std::sync::Arc;
    use std::sync::Barrier as ThreadBarrier;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use notify::event::{CreateKind, DataChange, ModifyKind, RemoveKind};
    use notify::{Event, EventKind};
    use rift_index::{LexicalChange, LexicalIndexLimits, LexicalSource, WorkspaceIndexLimits};
    use rift_protocol::configuration::{GlobalConfiguration, ServerConfiguration};
    use rift_protocol::map::WorkspaceMap;
    use rift_ranking::{
        DocumentFields, DocumentIdentity, DocumentKind, DocumentLocation, IndexDocument,
        ParsedQuery, Pattern, QueryPhase, RankingInput, SearchableField,
    };
    use rift_search::{RevisionScoped, SearchIndex};
    use tokio::sync::{Barrier as AsyncBarrier, RwLock};
    use tokio_util::sync::CancellationToken;

    use super::lexical_double::{
        LANE_ATTEMPTS_MAX, LANE_WAIT_MAX, StoreDouble, wait_for_lane_poll,
    };
    use super::{
        ChangeSet, IndexState, IndexValidation, LEXICAL_COMMIT_TIMEOUT, LEXICAL_COMMIT_TIMEOUT_MAX,
        LEXICAL_HELD_PATHS_MAX, LEXICAL_HELD_REVISIONS_MAX, LEXICAL_UNIT_COMMIT_BUDGET,
        LexicalCommitState, LexicalLane, LexicalWrite, PathChanges, PublishedWorkspace,
        RebuildOutcome, RebuildRequest, WorkerLanes, WorkspaceCandidate, build_workspace_candidate,
        commit_deadline, publish_rebuild, publish_rebuild_after, record_rebuild_failure, unwatched,
    };

    type TestResult<T = ()> = Result<T, Box<dyn Error>>;

    #[test]
    fn commit_preparation_policy_ignores_new_working_files() -> TestResult {
        let (validation, _events) = IndexValidation::new(16);
        validation.observe_paths([rift_core::ProjectPath::new("new/source.rs")?])?;
        assert_eq!(validation.commit_policy.load(Ordering::SeqCst), 0);
        validation.observe_paths([rift_core::ProjectPath::new(
            rift_core::constants::WORKSPACE_CONFIGURATION_FILE,
        )?])?;
        assert_eq!(validation.commit_policy.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[test]
    fn global_configuration_accessor_keeps_defaults_when_acceptance_fails() -> TestResult {
        let directory = tempfile::tempdir()?;
        let defaults = GlobalConfiguration::default();

        let missing = ConfigurationState::accept(directory.path());
        assert_eq!(missing.global_configuration(), defaults);

        fs::write(
            directory.path().join("rift.toml"),
            "[global]\nenabled = false\nattempts = 5\n",
        )?;
        let accepted = ConfigurationState::accept(directory.path());
        let mut expected = defaults.clone();
        expected.enabled = false;
        expected.attempts = 5;
        assert_eq!(accepted.global_configuration(), expected);

        fs::write(
            directory.path().join("rift.toml"),
            "[global]\nattempts = 6\n",
        )?;
        let invalid = ConfigurationState::accept(directory.path());
        assert!(invalid.accepted.is_err());
        assert_eq!(invalid.global_configuration(), defaults);
        Ok(())
    }

    #[test]
    fn accepted_tool_configuration_keeps_registered_failure() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("rift.toml"), "invalid = true\n")?;
        let configuration = ConfigurationState::accept(directory.path());
        let Err(crate::output::ToolFailure::Registered(failure, phase)) =
            configuration.accepted_for_tool(wire::ErrorPhase::Read)
        else {
            return Err("invalid configuration must retain its registered tool failure".into());
        };
        assert_eq!(failure.slug().as_str(), "rift.core.configuration_malformed");
        assert_eq!(phase, wire::ErrorPhase::Read);
        Ok(())
    }

    /// A workspace fixture whose package context reads its pins alone.
    ///
    /// Every publication a case builds reads the standard library versions first, and the
    /// default probes answer from the machine's own `rustup` and `rustc`, which no case here
    /// reads. The file that declares it is left out of the fixture's sources.
    pub(crate) fn pinned_workspace() -> TestResult<tempfile::TempDir> {
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("rift.toml"),
            "[dependencies]\nresolution = \"static\"\n[source]\nexclude = [\"rift.toml\"]\n",
        )?;
        Ok(directory)
    }

    /// Compares `HEAD` with the files `reads` holds of the checkout at `root`.
    pub(crate) fn compare_with_head(
        root: &std::path::Path,
        reads: &rift_server::ReadService,
    ) -> TestResult {
        let selection =
            serde_json::from_value(serde_json::json!({"from": {"revision": "HEAD"}, "to": {}}))?;
        let limits = reads.workspace_limits();
        let answer = rift_server::local_change(root, &selection, reads.into(), limits, &|| false)?;
        assert!(!answer.changes.is_empty(), "the files differ from HEAD");
        Ok(())
    }

    pub(crate) fn stable_candidate(
        root: &std::path::Path,
        epoch: u64,
    ) -> TestResult<Arc<PublishedWorkspace>> {
        candidate_with_limits(root, epoch, WorkspaceIndexLimits::default())
    }

    pub(crate) fn initial_preparation_context(
        root: &std::path::Path,
    ) -> TestResult<(
        super::IndexSupervisorContext,
        tokio::sync::mpsc::Receiver<()>,
    )> {
        preparation_context(root, IndexValidation::new)
    }

    /// The preparation context of `root` over the validation `validation` makes.
    fn preparation_context(
        root: &std::path::Path,
        validation: fn(usize) -> (Arc<IndexValidation>, tokio::sync::mpsc::Receiver<()>),
    ) -> TestResult<(
        super::IndexSupervisorContext,
        tokio::sync::mpsc::Receiver<()>,
    )> {
        let limits = WorkspaceIndexLimits::default();
        let (validation, invalidations) = validation(limits.files_max());
        let (empty, preparation) = super::empty_workspace_preparation(
            root,
            limits,
            ConfigurationState::accept(root),
            0,
            &super::served_content_cache(root)?,
        )?;
        validation.prepare_initial(preparation);
        let published = Arc::new(RwLock::new(IndexState {
            current: empty,
            failure: None,
        }));
        Ok((
            super::IndexSupervisorContext {
                context_reader: super::workspace_context_reader(),
                peers: None,
                root: root.to_path_buf(),
                limits,
                published,
                validation,
                lanes: WorkerLanes::isolated(2),
                population: None,
                lexical: None,
            },
            invalidations,
        ))
    }

    fn candidate_with_limits(
        root: &std::path::Path,
        epoch: u64,
        limits: WorkspaceIndexLimits,
    ) -> TestResult<Arc<PublishedWorkspace>> {
        match build_workspace_candidate(root, limits, &RebuildRequest::initial(epoch))? {
            WorkspaceCandidate::Stable { published, .. } => with_read_context(root, published),
            WorkspaceCandidate::NeedsWhole { .. }
            | WorkspaceCandidate::ConfigurationChanged
            | WorkspaceCandidate::Superseded => {
                Err("fixture configuration must remain stable".into())
            }
        }
    }

    /// The publication the context reader makes of `published`: the same index with the
    /// dependency context read for it. A capture reads no context itself.
    pub(crate) fn with_read_context(
        root: &std::path::Path,
        published: Arc<PublishedWorkspace>,
    ) -> TestResult<Arc<PublishedWorkspace>> {
        if published.reads.dependency_context_state()
            != rift_server::DependencyContextState::Pending
        {
            return Ok(published);
        }
        let source_policy = published
            .source_policy
            .as_deref()
            .ok_or("a current-tree publication holds its source policy")?;
        let context =
            super::workspace_context_reader()(root, source_policy, &published.reads, &|| false)?;
        Ok(Arc::new(
            published.with_dependency_context(Arc::new(context)),
        ))
    }

    #[tokio::test]
    async fn later_watch_epoch_rejects_queued_initial_preparation_failure() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("a.rs"), "pub fn first() {}\n")?;
        fs::write(directory.path().join("b.rs"), "pub fn second() {}\n")?;
        let (context, _invalidations) = initial_preparation_context(directory.path())?;
        let initial = super::discover_initial_workspace(&context)
            .await?
            .ok_or("initial discovery was cancelled")?;
        fs::remove_file(directory.path().join("b.rs"))?;

        let failure = super::prepare_initial_workspace_from_with_epoch(&context, initial)
            .await
            .expect_err("a missing discovered path must refuse its preparation batch");
        let queued_epoch = failure
            .queued_epoch
            .ok_or("preparation refusal must queue a full rebuild")?;
        assert_eq!(context.validation.observed_epoch(), queued_epoch);

        let later_epoch = context
            .validation
            .observe_paths([rift_core::ProjectPath::new("a.rs")?])?;
        assert_eq!(later_epoch, queued_epoch + 1);
        let published = Arc::clone(&context.published);
        let validation = Arc::clone(&context.validation);
        let error = failure.error;
        let recorded = tokio::task::spawn_blocking(move || {
            record_rebuild_failure(&published, &validation, queued_epoch, error)
        })
        .await?;
        assert!(
            !recorded,
            "failure for the queued startup epoch cannot replace later watcher state"
        );
        assert!(context.published.read().await.failure.is_none());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn named_read_capture_wakes_a_debouncing_watcher() -> TestResult {
        let (validation, _invalidations) = IndexValidation::new(8);
        let watched = ProjectPath::new("watched.rs")?;
        let read = ProjectPath::new("read.rs")?;
        validation.observe_paths([watched.clone()])?;
        let waiter = super::wait_for_index_quiet(&validation);
        tokio::pin!(waiter);
        std::future::poll_fn(|context| {
            assert!(std::future::Future::poll(waiter.as_mut(), context).is_pending());
            std::task::Poll::Ready(())
        })
        .await;

        let start = tokio::time::Instant::now();
        let epoch = validation.observe_read_paths([read.clone()])?;
        assert!(waiter.await);
        assert_eq!(tokio::time::Instant::now(), start);
        let request = validation.take_pending();
        assert_eq!(request.epoch, epoch);
        assert_eq!(request.work.paths, [read, watched.clone()].into());

        validation.observe_paths([watched])?;
        assert!(super::wait_for_index_quiet(&validation).await);
        assert!(start.elapsed() >= super::INDEX_DEBOUNCE);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn whole_workspace_capture_keeps_debounce_and_obeys_cancellation() -> TestResult {
        let (validation, _invalidations) = IndexValidation::new(8);
        let read = ProjectPath::new("read.rs")?;
        validation.observe_read_paths([read.clone()])?;
        validation.observe_whole_workspace()?;

        let start = tokio::time::Instant::now();
        assert!(super::wait_for_index_quiet(&validation).await);
        assert!(start.elapsed() >= super::INDEX_DEBOUNCE);
        assert!(validation.take_pending().work.covers_whole_workspace());

        validation.observe_read_paths([read])?;
        validation.cancellation.cancel();
        assert!(!super::wait_for_index_quiet(&validation).await);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn parallel_observations_are_monotonic_and_coalesce_one_signal() -> TestResult {
        const OBSERVATIONS: usize = 32;
        let (validation, mut invalidations) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let barrier = Arc::new(AsyncBarrier::new(OBSERVATIONS + 1));
        let mut tasks = Vec::with_capacity(OBSERVATIONS);
        for _ in 0..OBSERVATIONS {
            let validation = Arc::clone(&validation);
            let barrier = Arc::clone(&barrier);
            tasks.push(tokio::spawn(async move {
                barrier.wait().await;
                validation
                    .observe_whole_workspace()
                    .map_err(|error| error.to_string())
            }));
        }
        barrier.wait().await;
        let mut epochs = Vec::with_capacity(OBSERVATIONS);
        for task in tasks {
            epochs.push(task.await??);
        }
        epochs.sort_unstable();
        assert_eq!(epochs, (1..=OBSERVATIONS as u64).collect::<Vec<_>>());
        assert_eq!(invalidations.try_recv(), Ok(()));
        assert!(matches!(
            invalidations.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
        Ok(())
    }

    #[test]
    fn observation_refuses_closed_channel_and_exhausted_epoch() {
        let (closed, receiver) = IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        drop(receiver);
        assert!(closed.observe_whole_workspace().is_err());
        assert!(closed.watch_failed.load(Ordering::Acquire));

        let (exhausted, _receiver) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        exhausted.observed_epoch.store(u64::MAX, Ordering::Release);
        assert!(exhausted.observe_whole_workspace().is_err());
        assert!(exhausted.watch_failed.load(Ordering::Acquire));

        let (failed, _receiver) = IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        assert_eq!(failed.observe_watch_failure().expect("failure epoch"), 1);
        assert!(failed.watch_failed.load(Ordering::Acquire));
    }

    #[test]
    fn watcher_events_follow_source_policy_gitignore_and_hard_floor() -> TestResult {
        let directory = tempfile::tempdir()?;
        let watched_root = directory.path().join(".");
        let event_root = directory.path().canonicalize()?;
        fs::create_dir_all(directory.path().join("src/generated"))?;
        fs::create_dir_all(directory.path().join("examples"))?;
        fs::create_dir_all(directory.path().join("target"))?;
        fs::write(directory.path().join(".gitignore"), "src/ignored.rs\n")?;
        fs::write(
            directory.path().join("rift.toml"),
            "[source]\n\
             include = [\"src/**\"]\n\
             exclude = [\"src/generated/**\"]\n\
             respect_gitignore = true\n",
        )?;
        let current = stable_candidate(&watched_root, 0)?;
        let (validation, _invalidations) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        validation.install_publication(&current);
        let event = |kind, path: &str| Event::new(kind).add_path(event_root.join(path));

        let source_path = |path: &str| -> TestResult<super::WatchImpact> {
            Ok(super::WatchImpact::Paths(vec![
                rift_core::ProjectPath::new(path)?,
            ]))
        };
        let expectations: Vec<(EventKind, &str, super::WatchImpact, &str)> = vec![
            (
                EventKind::Modify(ModifyKind::Any),
                "src/lib.rs",
                source_path("src/lib.rs")?,
                "a visible source file names itself",
            ),
            (
                EventKind::Modify(ModifyKind::Any),
                "src/.Rift/metrics-wal",
                super::WatchImpact::None,
                "the server's own writes ask for no rebuild when its folder is stored in \
                 another case",
            ),
            (
                EventKind::Modify(ModifyKind::Any),
                "src/guide.txt",
                source_path("src/guide.txt")?,
                "a visible baseline text file is read again like provider source",
            ),
            (
                EventKind::Modify(ModifyKind::Any),
                "src/Cargo.lock",
                source_path("src/Cargo.lock")?,
                "a visible unclassified file names itself",
            ),
            (
                EventKind::Create(CreateKind::File),
                "src/tab\there.rs",
                super::WatchImpact::None,
                "a file no project path can spell is not in the index",
            ),
            (
                EventKind::Modify(ModifyKind::Any),
                "src/cafe\u{301}.rs",
                source_path("src/caf\u{e9}.rs")?,
                "a file is named in Unicode NFC, however the event spells it",
            ),
            (
                EventKind::Modify(ModifyKind::Any),
                "src/generated/code.rs",
                super::WatchImpact::None,
                "an excluded path changes nothing the index holds",
            ),
            (
                EventKind::Modify(ModifyKind::Any),
                "src/ignored.rs",
                super::WatchImpact::None,
                "a path the workspace's .gitignore excludes changes nothing",
            ),
            (
                EventKind::Remove(RemoveKind::Folder),
                "src",
                super::WatchImpact::WholeWorkspace,
                "a visible directory that disappears takes an unknown set of files with it",
            ),
            (
                EventKind::Create(CreateKind::Folder),
                "examples",
                super::WatchImpact::None,
                "a directory outside the visible globs holds nothing to read",
            ),
            (
                EventKind::Remove(RemoveKind::Folder),
                "src/generated",
                super::WatchImpact::None,
                "an excluded directory holds nothing to read",
            ),
            (
                EventKind::Modify(ModifyKind::Any),
                ".gitignore",
                super::WatchImpact::WholeWorkspace,
                "the workspace's ignore file decides what is included",
            ),
            (
                EventKind::Modify(ModifyKind::Any),
                "examples/.gitignore",
                super::WatchImpact::None,
                "an ignore file under an invisible directory decides nothing",
            ),
            (
                EventKind::Modify(ModifyKind::Any),
                "src/rift.toml",
                source_path("src/rift.toml")?,
                "a nested rift.toml is an ordinary visible source file; only the root \
                 configuration file drives a whole-workspace rebuild",
            ),
            (
                EventKind::Modify(ModifyKind::Any),
                "target/.gitignore",
                super::WatchImpact::None,
                "the hard floor refuses target/ before any policy is consulted",
            ),
            (
                EventKind::Modify(ModifyKind::Any),
                "rift.toml",
                super::WatchImpact::Paths(vec![
                    rift_core::ProjectPath::new("rift.toml").expect("project path"),
                ]),
                "a written configuration file names itself, and acceptance decides \
                 whether the tree rebuilds",
            ),
        ];
        for (kind, path, expected, reason) in expectations {
            assert_eq!(
                super::watch_event_impact(
                    &super::WatchRoots::resolve(&watched_root)?,
                    &validation,
                    &event(kind, path)
                ),
                expected,
                "{path}: {reason}"
            );
        }
        Ok(())
    }

    fn assert_workspace_identity(
        actual: &super::PublishedWorkspace,
        expected: &super::PublishedWorkspace,
    ) {
        assert_eq!(actual.epoch, expected.epoch);
        assert_eq!(actual.revision, expected.revision);
        assert_eq!(
            actual.configuration.file_state,
            expected.configuration.file_state
        );
        assert_eq!(
            actual.configuration.source_visibility().respect_gitignore(),
            expected
                .configuration
                .source_visibility()
                .respect_gitignore()
        );
        match (&actual.source_policy, &expected.source_policy) {
            (Some(actual), Some(expected)) => assert!(Arc::ptr_eq(actual, expected)),
            (None, None) => {}
            _ => panic!("publications must carry the same source policy state"),
        }
    }

    struct PublicationFixture {
        directory: tempfile::TempDir,
        before: Arc<super::PublishedWorkspace>,
        after: Arc<super::PublishedWorkspace>,
        state: Arc<RwLock<IndexState>>,
        validation: Arc<IndexValidation>,
        _invalidations: tokio::sync::mpsc::Receiver<()>,
    }

    impl PublicationFixture {
        /// The workspace root every candidate in this fixture was captured over.
        fn root(&self) -> &std::path::Path {
            self.directory.path()
        }
    }

    fn publication_fixture() -> TestResult<PublicationFixture> {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn before() {}\n")?;
        fs::write(
            directory.path().join("rift.toml"),
            "[source]\nrespect_gitignore = true\n",
        )?;
        let before = stable_candidate(directory.path(), 0)?;
        let state = Arc::new(RwLock::new(IndexState {
            current: Arc::clone(&before),
            failure: None,
        }));
        let (validation, invalidations) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        validation.install_publication(&before);
        fs::write(directory.path().join("lib.rs"), "pub fn after() {}\n")?;
        fs::write(
            directory.path().join("rift.toml"),
            "[source]\nrespect_gitignore = false\n",
        )?;
        let epoch = validation.observe_whole_workspace()?;
        let after = stable_candidate(directory.path(), epoch)?;
        Ok(PublicationFixture {
            directory,
            before,
            after,
            state,
            validation,
            _invalidations: invalidations,
        })
    }

    fn spawn_snapshot_readers(
        state: &Arc<RwLock<IndexState>>,
        expected: &Arc<super::PublishedWorkspace>,
        readers_count: usize,
    ) -> (Arc<ThreadBarrier>, Vec<std::thread::JoinHandle<()>>) {
        let capture_barrier = Arc::new(ThreadBarrier::new(readers_count + 1));
        let mut readers = Vec::with_capacity(readers_count);
        for _ in 0..readers_count {
            let state = Arc::clone(state);
            let reader_barrier = Arc::clone(&capture_barrier);
            let expected = Arc::clone(expected);
            readers.push(std::thread::spawn(move || {
                let state = state.blocking_read();
                let (snapshot, failure) = state.snapshot();
                drop(state);
                reader_barrier.wait();
                assert!(failure.is_none());
                assert_workspace_identity(&snapshot, &expected);
            }));
        }
        (capture_barrier, readers)
    }

    fn spawn_blocked_snapshot_readers(
        state: &Arc<RwLock<IndexState>>,
        expected: &Arc<super::PublishedWorkspace>,
        readers_count: usize,
    ) -> (Arc<ThreadBarrier>, Vec<std::thread::JoinHandle<()>>) {
        let ready_barrier = Arc::new(ThreadBarrier::new(readers_count + 1));
        let mut readers = Vec::with_capacity(readers_count);
        for _ in 0..readers_count {
            let state = Arc::clone(state);
            let reader_barrier = Arc::clone(&ready_barrier);
            let expected = Arc::clone(expected);
            readers.push(std::thread::spawn(move || {
                reader_barrier.wait();
                let state = state.blocking_read();
                let (snapshot, failure) = state.snapshot();
                drop(state);
                assert!(failure.is_none());
                assert_workspace_identity(&snapshot, &expected);
            }));
        }
        (ready_barrier, readers)
    }

    fn assert_published_fixture(fixture: &PublicationFixture) {
        let state = fixture.state.blocking_read();
        assert_workspace_identity(&state.current, &fixture.after);
        drop(state);
        let published = fixture
            .validation
            .published
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(Arc::ptr_eq(
            published
                .as_ref()
                .expect("the publication must be installed"),
            &fixture.after
        ));
    }

    #[test]
    fn parallel_reads_span_atomic_publication_without_mixed_identity() -> TestResult {
        const READERS: usize = 8;
        let fixture = publication_fixture()?;
        let (prepublication_captures, prepublication_readers) =
            spawn_snapshot_readers(&fixture.state, &fixture.before, READERS);
        prepublication_captures.wait();
        let publication_locked = Arc::new(ThreadBarrier::new(2));
        let publication_released = Arc::new(ThreadBarrier::new(2));
        let publisher_root = fixture.root().to_path_buf();
        let publisher_state = Arc::clone(&fixture.state);
        let publisher_validation = Arc::clone(&fixture.validation);
        let published_candidate = Arc::clone(&fixture.after);
        let locked = Arc::clone(&publication_locked);
        let released = Arc::clone(&publication_released);
        let publisher = std::thread::spawn(move || {
            publish_rebuild_after(
                &publisher_root,
                &publisher_state,
                &publisher_validation,
                &published_candidate,
                &ChangeSet::Full,
                None,
                || {
                    locked.wait();
                    released.wait();
                },
            )
        });
        publication_locked.wait();

        let (blocked_readers_ready, blocked_readers) =
            spawn_blocked_snapshot_readers(&fixture.state, &fixture.after, READERS);
        blocked_readers_ready.wait();
        let observation_started = Arc::new(ThreadBarrier::new(2));
        let observer_validation = Arc::clone(&fixture.validation);
        let observer_started = Arc::clone(&observation_started);
        let observer = std::thread::spawn(move || {
            observer_started.wait();
            observer_validation.observe_whole_workspace()
        });
        observation_started.wait();
        publication_released.wait();
        assert_eq!(
            publisher.join().expect("publisher thread must not panic"),
            RebuildOutcome::Published
        );
        assert_eq!(observer.join().expect("observer thread must not panic")?, 2);
        for reader in prepublication_readers.into_iter().chain(blocked_readers) {
            reader.join().expect("reader thread must not panic");
        }
        assert_published_fixture(&fixture);
        assert_eq!(fixture.validation.observed_epoch(), 2);
        Ok(())
    }

    /// Longest one step of a test that holds a publication back may take before it fails.
    const HELD_STEP_MAX: Duration = Duration::from_secs(30);

    /// Publishes `candidate` on a thread of its own and answers where its outcome arrives.
    fn publish_beside(
        fixture: &PublicationFixture,
        candidate: &Arc<super::PublishedWorkspace>,
    ) -> std::sync::mpsc::Receiver<RebuildOutcome> {
        let (ended, outcome) = std::sync::mpsc::channel();
        let root = fixture.root().to_path_buf();
        let state = Arc::clone(&fixture.state);
        let validation = Arc::clone(&fixture.validation);
        let candidate = Arc::clone(candidate);
        std::thread::spawn(move || {
            ended.send(super::publish_rebuild(
                &root,
                &state,
                &validation,
                &candidate,
            ))
        });
        outcome
    }

    /// Returns once a writer stands in the queue of the published snapshot: from then on no
    /// other read gets a place.
    fn until_a_writer_waits(state: &RwLock<IndexState>) {
        let started = std::time::Instant::now();
        while state.try_read().is_ok() {
            assert!(started.elapsed() < HELD_STEP_MAX, "no writer ever waited");
            std::thread::yield_now();
        }
    }

    /// A capture must be able to read the selection epoch while a writer holds the lane.
    #[test]
    fn a_capture_leaves_the_worker_free_for_publication() -> TestResult {
        let fixture = publication_fixture()?;
        let lanes = WorkerLanes::isolated(1);
        let validation = Arc::clone(&fixture.validation);
        let _writer = fixture.validation.locked_writer();
        let _pending = fixture.validation.locked_pending();
        let (send, receive) = std::sync::mpsc::channel();
        lanes.read.rayon_pool.spawn(move || {
            let _ = send.send(validation.discovery_epoch());
        });
        assert_eq!(receive.recv_timeout(HELD_STEP_MAX)?, fixture.after.epoch);
        Ok(())
    }

    /// Save at the end of every comparison. The path can already be pending.
    fn save_during_comparison(validation: &IndexValidation) {
        let epoch = validation.observed_epoch();
        assert!(epoch < 16, "publication keeps comparing");
        assert!(validation.publication_lane.try_lock().is_ok());
        assert!(validation.publication_writer.try_lock().is_ok());
        let published = validation.current_publication();
        let root = published
            .as_ref()
            .expect("initial state")
            .reads
            .workspace_index()
            .root();
        fs::write(
            root.join("lib.rs"),
            format!("pub fn saved_{epoch}() {{}}\n"),
        )
        .expect("save");
        drop(published);
        validation
            .observe_paths([ProjectPath::new("lib.rs").expect("path")])
            .expect("observe");
    }

    #[test]
    fn each_comparison_meets_a_save_during_startup() -> TestResult {
        let directory = pinned_workspace()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub fn original() {}\n")?;
        let (context, _invalidations) = initial_preparation_context(root)?;
        let candidate = stable_candidate(root, 0)?;
        let validation = &context.validation;
        validation.install_publication(&context.published.blocking_read().current);
        validation
            .edit_during_comparison
            .set(save_during_comparison)
            .expect("install");
        assert_eq!(
            super::publish_preparation_after(
                root,
                &context.published,
                validation,
                &candidate,
                None
            ),
            RebuildOutcome::Published
        );
        let current = &context.published.blocking_read().current;
        assert!(current.preparation.is_none());
        assert_eq!(validation.observed_epoch(), current.epoch + 1);
        assert_eq!(declarations_named(current, "original")?, 1);
        assert!(
            validation
                .locked_pending()
                .paths
                .contains(&ProjectPath::new("lib.rs")?)
        );
        Ok(())
    }

    #[test]
    fn each_comparison_meets_a_save_after_a_rescan() -> TestResult {
        let fixture = publication_fixture()?;
        let validation = &fixture.validation;
        validation
            .edit_during_comparison
            .set(save_during_comparison)
            .expect("install");
        let request = validation.take_pending();
        assert!(request.work.covers_whole_workspace());
        let path = ProjectPath::new("lib.rs")?;
        // This observation matches the capture. Only the later save is owed.
        let matching = validation.observe_paths([path.clone()])?;
        assert_eq!(
            super::finish_rebuild(
                fixture.root(),
                &fixture.state,
                validation,
                &fixture.after,
                &ChangeSet::Full,
                request.work,
                None,
            ),
            RebuildOutcome::Published
        );
        assert_eq!(fixture.state.blocking_read().current.epoch, matching);
        let next = validation.take_pending();
        assert_eq!(next.epoch, fixture.after.epoch + 2);
        assert!(next.work.names_files_alone());
        assert_eq!(next.work.paths().collect::<Vec<_>>(), vec![&path]);
        Ok(())
    }

    fn can_reuse_watch_entries(current: &PublishedWorkspace) -> TestResult<bool> {
        let rules = &current.configuration;
        let (_, proof) = rift_index::capture_changes_with_languages(
            current.reads.workspace_index().root(),
            current.reads.workspace_limits(),
            &rules.source_visibility(),
            (&rules.text_inclusion(), &rules.language_file_selections()),
            current.reads.workspace_index(),
            &super::LastCapture::default(),
        )?;
        Ok(proof.reuses_unchanged_paths())
    }

    /// Registration delivers the folder after installing its watch. There is no
    /// separate event for a write between the scan and registration.
    #[tokio::test]
    async fn a_folder_report_after_registration_finds_the_edit() -> TestResult {
        for (file, contents, symbol) in [
            ("lib.rs", "pub fn edited() {}", "edited"),
            ("new.rs", "pub fn added() {}", "added"),
            (".gitignore", "other.rs\n", "hidden"),
        ] {
            let directory = pinned_workspace()?;
            let root = directory.path().canonicalize()?;
            let folder = root.join("src");
            let nested = folder.join("sub");
            fs::create_dir_all(&nested)?;
            let created = event_at(EventKind::Create(CreateKind::Folder), &folder);
            fs::write(nested.join("lib.rs"), "pub fn before() {}")?;
            fs::write(nested.join("hidden.rs"), "pub fn hidden() {}")?;
            fs::write(nested.join(".gitignore"), "hidden.rs\n")?;
            rift_index::advance_capture_clock(
                &root,
                &[
                    folder,
                    nested.clone(),
                    nested.join("lib.rs"),
                    nested.join(".gitignore"),
                ],
            );
            let (validation, mut wake) = IndexValidation::new(100);
            let state = installed_state(&root, &validation)?;
            let before = state.read().await.snapshot().0;
            assert_eq!(declarations_named(&before, "before")?, 1);
            assert_eq!(declarations_named(&before, symbol)?, 0);

            fs::write(nested.join(file), contents)?;
            let roots = super::WatchRoots::resolve(&root)?;
            super::report_watch_outcome(&roots, &validation, Ok(created));
            assert!(wake.try_recv().is_ok(), "the folder must cover {file}");
            assert_eq!(
                rebuilt_through(&root, &state, &validation, None).await?,
                RebuildOutcome::Published
            );
            let after = state.read().await.snapshot().0;
            assert_eq!(declarations_named(&after, symbol)?, 1);
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_decomposed_folder_report_checks_the_classified_path() -> TestResult {
        let directory = pinned_workspace()?;
        let root = directory.path().canonicalize()?;
        let folder = root.join("caf\u{e9}");
        fs::create_dir(&folder)?;
        let file = folder.join("lib.rs");
        fs::write(&file, "pub fn before() {}")?;
        rift_index::advance_capture_clock(&root, &[folder, file.clone()]);
        let (validation, _wake) = IndexValidation::new(100);
        let state = installed_state(&root, &validation)?;
        let current = state.read().await.snapshot().0;
        let roots = super::WatchRoots::resolve(&root)?;
        let created = event_at(
            EventKind::Create(CreateKind::Folder),
            &root.join("cafe\u{301}"),
        );
        if can_reuse_watch_entries(&current)? {
            assert_eq!(validation.observe_event(&roots, &created)?, None);
            fs::write(file, "pub fn edited() {}")?;
        }
        assert_eq!(validation.observe_event(&roots, &created)?, Some(1));
        assert!(validation.take_pending().work.covers_whole_workspace());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_late_link_to_a_directory_leaves_the_search_write_alone() -> TestResult {
        let directory = pinned_workspace()?;
        let root = directory.path().canonicalize()?;
        fs::create_dir(root.join("src"))?;
        fs::write(root.join("lib.rs"), "pub fn example() {}")?;
        let link = root.join("src/alias");
        std::os::unix::fs::symlink("..", &link)?;
        rift_index::advance_capture_clock(
            &root,
            &[root.join("src"), link.clone(), root.join("lib.rs")],
        );
        let (validation, _wake) = IndexValidation::new(100);
        let state = installed_state(&root, &validation)?;
        let current = state.read().await.snapshot().0;
        let roots = super::WatchRoots::resolve(&root)?;
        let event = event_at(EventKind::Create(CreateKind::Other), &link).set_info("is: symlink");
        if can_reuse_watch_entries(&current)? {
            assert_eq!(validation.observe_event(&roots, &event)?, None);
            let write = EventKind::Modify(ModifyKind::Metadata(notify::event::MetadataKind::Any));
            assert_eq!(
                validation.observe_event(&roots, &event_at(write, &link))?,
                None
            );
            fs::remove_file(&link)?;
            fs::create_dir(&link)?;
            fs::write(link.join("new.rs"), "pub fn new() {}")?;
        }
        assert_eq!(validation.observe_event(&roots, &event)?, Some(1));
        assert!(validation.take_pending().work.covers_whole_workspace());
        Ok(())
    }

    fn report_checkout_events(roots: &super::WatchRoots, validation: &IndexValidation) -> Duration {
        let root = &roots.canonical;
        let changed = EventKind::Modify(ModifyKind::Data(DataChange::Any));
        let reports = [
            event_at(EventKind::Create(CreateKind::Folder), &root.join("src")),
            event_at(
                EventKind::Create(CreateKind::File),
                &root.join("src/other.rs"),
            ),
            event_at(changed, &root.join("src/other.rs")),
            event_at(changed, &root.join(".gitignore")),
        ];
        let started = std::time::Instant::now();
        for _ in 0..1000 {
            for event in &reports {
                super::report_watch_outcome(roots, validation, Ok(event.clone()));
            }
        }
        started.elapsed()
    }

    /// A late folder creation used to reject every attempt to hand the edit to search.
    #[tokio::test]
    async fn repeated_checkout_events_leave_the_search_write_and_the_edit_free() -> TestResult {
        let directory = pinned_workspace()?;
        let root = directory.path().canonicalize()?;
        fs::create_dir(root.join("src"))?;
        fs::write(root.join("src/other.rs"), "pub fn other() {}")?;
        fs::write(root.join("lib.rs"), "pub fn before() {}")?;
        fs::write(root.join(".gitignore"), "target/\n")?;
        rift_index::advance_capture_clock(
            &root,
            &[
                root.join("src"),
                root.join("src/other.rs"),
                root.join("lib.rs"),
                root.join(".gitignore"),
            ],
        );
        let (validation, mut wake) = IndexValidation::new(100);
        let _stop = validation.cancellation.clone().drop_guard();
        let state = installed_state(&root, &validation)?;
        let current = state.read().await.snapshot().0;
        let roots = super::WatchRoots::resolve(&root)?;
        let folder = EventKind::Create(CreateKind::Folder);
        let created = event_at(folder, &root.join("src"));
        if !can_reuse_watch_entries(&current)? {
            assert_eq!(validation.observe_event(&roots, &created)?, Some(1));
            assert!(validation.take_pending().work.covers_whole_workspace());
            return Ok(());
        }
        let store = StoreDouble::new();
        let lane = LexicalLane::spawn_over(
            Arc::clone(&store),
            super::lexical_double::UNBOUNDED,
            WorkerLanes::isolated(1).collection,
            validation.cancellation.clone(),
            Arc::from(super::lexical_double::PRODUCT_VERSION),
        );
        lane.request(LexicalWrite::Whole, Arc::clone(&current));
        store.calls_within_bound(2).await?;
        let changed = EventKind::Modify(ModifyKind::Data(DataChange::Any));
        let elapsed = report_checkout_events(&roots, &validation);
        let idle_epoch = validation.observed_epoch();
        validation
            .edit_during_comparison
            .set(|v| {
                let current = v.current_publication().expect("publication");
                let root = current.reads.workspace_index().root();
                let roots = super::WatchRoots::resolve(root).expect("roots");
                let event = event_at(EventKind::Create(CreateKind::Folder), &root.join("src"));
                v.observe_event(&roots, &event).expect("late event");
            })
            .expect("install");
        let first = tokio::time::Instant::now();
        fs::write(root.join("lib.rs"), "pub fn edited() {}")?;
        validation.observe_event(&roots, &event_at(changed, &root.join("lib.rs")))?;
        let total = elapsed + report_checkout_events(&roots, &validation);
        eprintln!("8000 watch reports in {total:?}");
        wake.try_recv()?;
        for _ in 0..3 {
            if rebuilt_through(&root, &state, &validation, Some(lane.clone())).await?
                == RebuildOutcome::Published
            {
                break;
            }
        }
        let updated = state.read().await.snapshot().0;
        assert_eq!(declarations_named(&updated, "edited")?, 1);
        assert!(first.elapsed() < Duration::from_secs(1));
        assert_eq!(idle_epoch, 0);
        assert_eq!(updated.epoch, 1);
        assert_eq!(validation.observed_epoch(), 1);
        assert!(wake.try_recv().is_err());
        store.release_one();
        store.release_one();
        let settling = commit_state_within_bound(
            &lane,
            updated.reads.tree_revision(),
            LexicalCommitState::Settled,
        );
        tokio::pin!(settling);
        loop {
            assert_eq!(validation.observe_event(&roots, &created)?, None);
            tokio::select! {
                result = &mut settling => break result?,
                () = tokio::task::yield_now() => {}
            }
        }
        assert_eq!(store.calls().len(), 3);
        assert_eq!(store.dropped_while_held(), 0);

        fs::write(root.join("src/new.rs"), "pub fn new() {}")?;
        assert_eq!(validation.observe_event(&roots, &created)?, Some(2));
        assert!(validation.take_pending().work.covers_whole_workspace());
        Ok(())
    }

    #[test]
    fn classifying_a_watch_path_leaves_the_publication_free() -> TestResult {
        let fixture = publication_fixture()?;
        let validation = &fixture.validation;
        let roots = super::WatchRoots::resolve(fixture.root())?;
        let event = Event::new(EventKind::Any).add_path(fixture.root().join("lib.rs"));
        let observed = validation.observe_classified(&roots, &event, || {
            assert!(validation.publication_writer.try_lock().is_ok());
            assert!(validation.publication_lane.try_lock().is_ok());
            super::watch_event_impact(&roots, validation, &event)
        })?;
        assert_eq!(observed, Some(fixture.after.epoch + 1));
        Ok(())
    }

    #[test]
    fn a_failed_whole_comparison_leaves_its_cause_for_readers() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path().join("tree");
        fs::create_dir(&root)?;
        fs::write(root.join("lib.rs"), "pub fn original() {}")?;
        let candidate = stable_candidate(&root, 0)?;
        let state = RwLock::new(IndexState {
            current: Arc::clone(&candidate),
            failure: None,
        });
        let (validation, _signals) = IndexValidation::new(10);
        let mut pending = validation.locked_pending();
        pending.scope([ProjectPath::new("lib.rs")?], validation.paths_max);
        let epoch = validation.observe_locked(&mut pending, super::WATCH_ROUTE_WHOLE_WORKSPACE)?;
        drop(pending);
        fs::rename(&root, directory.path().join("moved"))?;
        for _ in 0..2 {
            assert_eq!(
                publish_rebuild(&root, &state, &validation, &candidate),
                RebuildOutcome::Superseded
            );
            let (failed, error) = state
                .blocking_read()
                .snapshot()
                .1
                .ok_or("comparison lost its cause")?;
            assert_eq!(failed, epoch);
            assert_eq!(error.slug(), errors::index::workspace_invalid_root::SLUG);
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_last_named_save_gets_its_own_turn() -> TestResult {
        let directory = pinned_workspace()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub fn before() {}")?;
        let (validation, signals) = IndexValidation::new(100);
        let published = Arc::new(RwLock::new(IndexState {
            current: stable_candidate(root, 0)?,
            failure: None,
        }));
        let lanes = WorkerLanes::isolated(1);
        let watcher = unwatched(root, &validation)?;
        validation
            .edit_during_comparison
            .set(|v| {
                if v.observed_epoch() == 1 {
                    v.observe_paths([ProjectPath::new("lib.rs").expect("path")])
                        .expect("last save");
                }
            })
            .expect("install");
        let (send, mut received) = tokio::sync::mpsc::unbounded_channel();
        let supervisor = tokio::spawn(super::run_index_supervisor_with(
            watcher,
            signals,
            cancellation_context(root, &validation, &published, &lanes),
            move |root: &std::path::Path,
                  limits: WorkspaceIndexLimits,
                  request: &RebuildRequest| {
                let _ = send.send(request.epoch);
                build_workspace_candidate(root, limits, request)
            },
        ));
        fs::write(root.join("lib.rs"), "pub fn last() {}")?;
        validation.observe_paths([ProjectPath::new("lib.rs")?])?;
        let current = published_from(&validation, &published, 2).await?;
        validation.cancellation.cancel();
        supervisor.await?;
        assert_eq!(declarations_named(&current, "last")?, 1);
        assert_eq!(received.try_recv(), Ok(1));
        assert_eq!(received.try_recv(), Ok(2));
        assert!(validation.locked_pending().paths.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn returned_work_wakes_the_supervisor_and_repeated_errors_back_off() -> TestResult {
        let directory = pinned_workspace()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub fn before() {}")?;
        let (validation, signals) = IndexValidation::new(100);
        let published = Arc::new(RwLock::new(IndexState {
            current: stable_candidate(root, 0)?,
            failure: None,
        }));
        let watcher = unwatched(root, &validation)?;
        let lanes = WorkerLanes::isolated(1);
        let attempts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = Arc::clone(&attempts);
        let supervisor = tokio::spawn(super::run_index_supervisor_with(
            watcher,
            signals,
            cancellation_context(root, &validation, &published, &lanes),
            move |root: &std::path::Path,
                  limits: WorkspaceIndexLimits,
                  request: &RebuildRequest| {
                let mut times = seen.lock().expect("attempts");
                times.push(std::time::Instant::now());
                match times.len() {
                    1 => Ok(WorkspaceCandidate::Superseded),
                    2..=4 => errors::server::read_unavailable()
                        .operation("temporary failure")
                        .detail("try again")
                        .fail(),
                    _ => build_workspace_candidate(root, limits, request),
                }
            },
        ));
        fs::write(root.join("lib.rs"), "pub fn recovered() {}")?;
        let epoch = validation.observe_paths([ProjectPath::new("lib.rs")?])?;
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            published_from(&validation, &published, epoch),
        )
        .await;
        validation.cancellation.cancel();
        supervisor.await?;
        let recovered = result??;
        assert_eq!(declarations_named(&recovered, "recovered")?, 1);
        let times = attempts.lock().expect("attempts");
        assert_eq!(times.len(), 5);
        assert!(times[3] - times[2] >= super::INDEX_DEBOUNCE * 2);
        assert!(times[4] - times[3] >= super::INDEX_DEBOUNCE * 4);
        Ok(())
    }

    #[test]
    fn lost_events_during_publication_leave_one_scan_owed() -> TestResult {
        let fixture = publication_fixture()?;
        let validation = &fixture.validation;
        drop(validation.take_pending());
        validation
            .edit_during_comparison
            .set(|validation| {
                let current = validation.current_publication().expect("publication");
                let roots = super::WatchRoots::at(current.reads.workspace_index().root());
                let gap = Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan);
                validation.observe_event(&roots, &gap).expect("gap");
            })
            .expect("comparison hook");
        let before = validation.discovery_epoch();
        assert_eq!(
            publish_rebuild(fixture.root(), &fixture.state, validation, &fixture.after),
            RebuildOutcome::Published
        );
        assert_eq!(
            fixture.state.blocking_read().current.epoch,
            fixture.after.epoch
        );
        assert_eq!(validation.discovery_epoch(), before + 2);
        let next = validation.take_pending();
        assert_eq!(next.epoch, fixture.after.epoch);
        assert!(next.work.has_gap());
        assert!(!next.work.covers_whole_workspace());
        let owed = || futures_util::FutureExt::now_or_never(validation.check_requested.notified());
        assert_eq!(owed(), Some(()));
        assert_eq!(owed(), None);
        Ok(())
    }

    #[test]
    fn a_rescan_during_comparison_still_invalidates_the_answer() -> TestResult {
        let fixture = publication_fixture()?;
        let validation = &fixture.validation;
        drop(validation.take_pending());
        validation
            .edit_during_comparison
            .set(|validation| {
                validation.observe_whole_workspace().expect("observe");
            })
            .expect("install");
        assert_eq!(
            publish_rebuild(fixture.root(), &fixture.state, validation, &fixture.after),
            RebuildOutcome::Superseded
        );
        assert!(validation.locked_pending().is_unscoped());
        Ok(())
    }

    #[test]
    fn a_comparison_cannot_answer_an_edit_observed_while_it_runs() -> TestResult {
        let fixture = publication_fixture()?;
        let validation = &fixture.validation;
        drop(validation.take_pending());
        let edited = ProjectPath::new("lib.rs")?;
        let entry = super::enter_publication(validation, &fixture.state, |_, epoch| {
            assert!(validation.publication_lane.try_lock().is_ok());
            validation
                .observe_paths([edited.clone()])
                .expect("observe the edit");
            fs::write(fixture.root().join("lib.rs"), "pub fn changed() {}\n").expect("save");
            assert_eq!(epoch, fixture.after.epoch);
            Ok(Some(Arc::clone(&fixture.after)))
        });
        assert_eq!(
            entry.answer.as_ref().map(|answer| answer.epoch),
            Some(fixture.after.epoch)
        );
        assert_eq!(entry.observed_epoch, fixture.after.epoch + 1);
        assert!(entry.pending.paths.contains(&edited));
        Ok(())
    }

    /// A read that queued for the published snapshot holds its place before it runs again.
    /// Here the runtime's one thread records an observation first, while a rebuild waits for
    /// that place: the observation gets in, the read ends, and the rebuild publishes.
    #[test]
    fn a_publication_that_waits_for_a_read_leaves_the_runtime_free() -> TestResult {
        use std::sync::mpsc;

        let fixture = publication_fixture()?;
        drop(fixture.validation.take_pending());
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?;

        let held = fixture.state.blocking_write();
        let (queued, read_queued) = mpsc::channel();
        let reading = Arc::clone(&fixture.state);
        let read = runtime.spawn(async move {
            let mut read = Box::pin(super::read_published(&reading));
            std::future::poll_fn(|context| {
                assert!(read.as_mut().poll(context).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            queued.send(()).expect("the test waits for the read");
            read.await.current.epoch
        });
        read_queued.recv_timeout(HELD_STEP_MAX)?;

        let (occupied, thread_occupied) = mpsc::channel();
        let (observe, may_observe) = mpsc::channel::<()>();
        let observing = Arc::clone(&fixture.validation);
        let edited = ProjectPath::new("lib.rs")?;
        let observation = runtime.spawn(async move {
            occupied.send(()).expect("the test waits for the thread");
            // Keeps the runtime's one thread, so the read cannot run.
            may_observe
                .recv()
                .expect("the test lets the observation go");
            observing.observe_read_paths([edited])
        });
        thread_occupied.recv_timeout(HELD_STEP_MAX)?;
        drop(held);

        let publication = publish_beside(&fixture, &fixture.after);
        until_a_writer_waits(&fixture.state);
        observe.send(())?;

        let Ok(outcome) = publication.recv_timeout(HELD_STEP_MAX) else {
            // The runtime's thread never comes back, so nothing may wait for it.
            runtime.shutdown_background();
            return Err("the rebuild waits for a read that no thread is left to run".into());
        };
        assert_eq!(outcome, RebuildOutcome::Published);
        assert_eq!(
            runtime.block_on(read)?,
            fixture.before.epoch,
            "the read came before the rebuild"
        );
        let observed = runtime.block_on(observation)??;
        assert_eq!(observed, fixture.after.epoch + 1);
        assert_published_fixture(&fixture);
        Ok(())
    }

    /// An edit observed while a rebuild waits for the published snapshot stays owed after
    /// that rebuild publishes, and a second writer publishes after the first, once.
    #[test]
    fn an_edit_observed_while_a_publication_waits_stays_owed() -> TestResult {
        let fixture = publication_fixture()?;
        drop(fixture.validation.take_pending());
        let reading = fixture.state.blocking_read();
        let first = publish_beside(&fixture, &fixture.after);
        until_a_writer_waits(&fixture.state);

        fs::write(fixture.root().join("lib.rs"), "pub fn later() {}\n")?;
        let (recorded, observation) = std::sync::mpsc::channel();
        let observing = Arc::clone(&fixture.validation);
        let edited = ProjectPath::new("lib.rs")?;
        let path = edited.clone();
        std::thread::spawn(move || recorded.send(observing.observe_paths([path])));
        let observed = observation.recv_timeout(HELD_STEP_MAX)??;
        assert_eq!(observed, fixture.after.epoch + 1);

        let later = stable_candidate(fixture.root(), observed)?;
        let second = publish_beside(&fixture, &later);
        assert_eq!(reading.current.epoch, fixture.before.epoch);
        drop(reading);

        assert_eq!(
            first.recv_timeout(HELD_STEP_MAX)?,
            RebuildOutcome::Published
        );
        assert_eq!(
            fixture.validation.superseded_after(fixture.after.epoch),
            Some(observed),
            "the first publication says that an edit past it is owed"
        );
        assert_eq!(
            second.recv_timeout(HELD_STEP_MAX)?,
            RebuildOutcome::Published
        );
        let pending = fixture.validation.take_pending();
        assert_eq!(pending.epoch, observed);
        assert_eq!(
            pending.work.paths().collect::<Vec<_>>(),
            [&edited],
            "no publication drops the edit"
        );
        let current = Arc::clone(&fixture.state.blocking_read().current);
        assert_workspace_identity(&current, &later);
        Ok(())
    }

    /// An event that arrives while a publication waits is classified after it: here only the
    /// new configuration includes the file the event names.
    #[test]
    fn an_event_is_classified_after_the_publication_that_waits() -> TestResult {
        let fixture = publication_fixture()?;
        let root = fixture.root();
        let ignored = root.join("ignored.rs");
        fs::write(root.join(".gitignore"), "ignored.rs\n")?;
        fs::write(&ignored, "pub fn ignored() {}\n")?;
        fs::write(
            root.join("rift.toml"),
            "[source]\nrespect_gitignore = true\n",
        )?;
        let before = stable_candidate(root, fixture.after.epoch)?;
        fixture.state.blocking_write().current = Arc::clone(&before);
        fixture.validation.install_publication(&before);
        fs::write(
            root.join("rift.toml"),
            "[source]\nrespect_gitignore = false\n",
        )?;
        let after = stable_candidate(root, before.epoch)?;
        drop(fixture.validation.take_pending());

        let reading = fixture.state.blocking_read();
        let publication = publish_beside(&fixture, &after);
        until_a_writer_waits(&fixture.state);
        let (classified, observation) = std::sync::mpsc::channel();
        let roots = super::WatchRoots::resolve(root)?;
        let event =
            Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Any))).add_path(ignored);
        let observing = Arc::clone(&fixture.validation);
        std::thread::spawn(move || classified.send(observing.observe_event(&roots, &event)));
        assert!(
            observation
                .recv_timeout(Duration::from_millis(100))
                .is_err(),
            "the event waits for the publication"
        );
        drop(reading);

        assert_eq!(
            publication.recv_timeout(HELD_STEP_MAX)?,
            RebuildOutcome::Published
        );
        assert_eq!(
            observation.recv_timeout(HELD_STEP_MAX)??,
            Some(after.epoch + 1)
        );
        Ok(())
    }

    /// A publication holding the published snapshot's write lock sits in the table of
    /// operations in flight as a held lock under the operation that publishes, so every
    /// read waiting for that write can be traced to it.
    #[test]
    fn a_held_snapshot_write_is_listed_under_the_operation_that_publishes() -> TestResult {
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let fixture = publication_fixture()?;
        let outcome = rift_tracing::traced!(component = "index", operation = "index.build", {
            publish_rebuild_after(
                fixture.root(),
                &fixture.state,
                &fixture.validation,
                &fixture.after,
                &ChangeSet::Full,
                None,
                || rift_tracing::publish_in_flight("stop"),
            )
        });
        assert_eq!(outcome, RebuildOutcome::Published);
        drop(recorder);

        let records = drain.queued_records();
        let table = records
            .iter()
            .find(|record| record.message() == "operations in flight")
            .ok_or("the hook published the table")?;
        let table: serde_json::Value = serde_json::from_str(table.fields())?;
        let listed: serde_json::Value =
            serde_json::from_str(table["operations"].as_str().ok_or("operations")?)?;
        let held = listed
            .as_array()
            .into_iter()
            .flatten()
            .filter(|entry| entry["kind"] == "held")
            .collect::<Vec<_>>();
        assert_eq!(held.len(), 1, "{table}");
        assert_eq!(
            held[0]["lock.name"],
            super::PUBLISHED_SNAPSHOT_LOCK,
            "{table}"
        );
        assert_eq!(held[0]["parent"], "index.build", "{table}");
        Ok(())
    }

    /// A read of the published snapshot behind a held write records its wait as the
    /// snapshot lock in shared mode, naming the read that waited and the operation that
    /// holds the write, and acquires once that write drops.
    #[tokio::test]
    async fn a_snapshot_read_behind_a_held_write_records_its_wait() -> TestResult {
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let fixture = publication_fixture()?;
        let state = Arc::clone(&fixture.state);
        let write = rift_tracing::traced!(component = "index", operation = "index.build", async {
            rift_tracing::lock(super::PUBLISHED_SNAPSHOT_LOCK)
                .acquire(state.write())
                .await
        })
        .await;
        let reading = Arc::clone(&fixture.state);
        let reader = tokio::spawn(rift_tracing::traced!(
            component = "search",
            operation = "search.request",
            async move { super::read_published(&reading).await.current.epoch }
        ));
        tokio::task::yield_now().await;
        assert!(
            !reader.is_finished(),
            "the held write keeps the read waiting"
        );
        drop(write);
        reader.await?;
        drop(recorder);

        let records = drain.queued_records();
        let waits = records
            .iter()
            .filter(|record| record.message() == "lock.wait")
            .map(|record| serde_json::from_str::<serde_json::Value>(record.fields()))
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(waits.len(), 1, "one wait, one record: {records:?}");
        let wait = &waits[0];
        assert_eq!(wait["lock.name"], super::PUBLISHED_SNAPSHOT_LOCK, "{wait}");
        assert_eq!(wait["lock.mode"], "shared", "{wait}");
        assert_eq!(wait["waiter"], "search.request", "{wait}");
        assert_eq!(wait["holder"], "index.build", "{wait}");
        assert_eq!(wait["outcome"], "acquired", "{wait}");
        Ok(())
    }

    /// An observation records the filesystem epoch it reaches, and a publication the epoch
    /// it installs, so the two read apart while the index is behind the tree.
    #[test]
    fn observation_and_publication_record_their_index_epochs() -> TestResult {
        let recorder = rift_tracing::ScopedRecorder::builder().install()?.0;
        let fixture = publication_fixture()?;
        let epoch = |kind| {
            recorder
                .metrics()
                .find("index.epoch", &[("index.epoch.kind", kind)])
                .map(|series| series.value().clone())
        };
        let observed = fixture.validation.observe_whole_workspace()?;
        assert_eq!(
            epoch("observed"),
            Some(rift_tracing::SeriesValue::Last(f64::from(u32::try_from(
                observed
            )?)))
        );
        assert_eq!(epoch("published"), None, "nothing published since");
        let current = stable_candidate(fixture.root(), observed)?;
        let outcome = publish_rebuild_after(
            fixture.root(),
            &fixture.state,
            &fixture.validation,
            &current,
            &ChangeSet::Full,
            None,
            || {},
        );
        assert_eq!(outcome, RebuildOutcome::Published);
        assert_eq!(
            epoch("published"),
            Some(rift_tracing::SeriesValue::Last(f64::from(u32::try_from(
                observed
            )?)))
        );
        Ok(())
    }

    /// Reads that capture the same tree share one ask, however often the capture that is to
    /// answer them restarts. Another tree, another configuration, a publication and a
    /// recorded failure each end it.
    #[test]
    fn reads_of_one_tree_ask_for_its_rebuild_once() -> TestResult {
        let fixture = publication_fixture()?;
        let validation = &fixture.validation;
        let capture = || -> TestResult<_> {
            let last = rift_index::LastCapture::default();
            let (tree, _) =
                super::capture_prepared_workspace(fixture.root(), &fixture.before, &last, &|| {
                    false
                })?;
            Ok((tree, super::configuration_file_state(fixture.root())))
        };
        let published_epoch = fixture.before.epoch;
        fs::write(fixture.root().join(".gitignore"), "generated.rs\n")?;
        let (tree, configuration) = capture()?;
        assert_eq!(
            validation.asked_by_a_read(published_epoch, &tree, &configuration),
            None
        );
        let asked = validation.ask_for_read(published_epoch, &tree, &configuration, false)?;
        validation.restore_pending(validation.take_pending().work);
        let (again, unchanged) = capture()?;
        assert_eq!(
            validation.asked_by_a_read(published_epoch, &again, &unchanged),
            Some((asked, false)),
            "a restarted rebuild still owes the ask"
        );
        assert_eq!(
            validation.asked_by_a_read(asked, &again, &unchanged),
            None,
            "a publication that covers the ask answers it"
        );

        fs::write(
            fixture.root().join("rift.toml"),
            "[server]\nlimits.cpu = 2\n",
        )?;
        let (moved, other) = capture()?;
        assert_eq!(
            validation.asked_by_a_read(published_epoch, &moved, &other),
            None,
            "another tree or configuration asks for itself"
        );

        assert!(record_rebuild_failure(
            &fixture.state,
            validation,
            validation.observed_epoch(),
            errors::server::read_unavailable()
                .operation("test rebuild")
                .detail("failed")
                .error()
        ));
        assert_eq!(
            validation.asked_by_a_read(published_epoch, &tree, &configuration),
            None,
            "a recorded failure ends the ask"
        );
        Ok(())
    }

    /// While a whole capture that a read asked for runs, no read stops it: one that finds
    /// another tree names what it found, and one whose capture failed asks for nothing. Once
    /// that capture published, the next read asks for the whole workspace again.
    #[test]
    fn reads_of_a_moving_tree_stop_no_whole_capture() -> TestResult {
        let fixture = publication_fixture()?;
        let validation = &fixture.validation;
        let configuration = super::configuration_file_state(fixture.root());
        let capture = |text: &str| -> TestResult<_> {
            fs::write(fixture.root().join("lib.rs"), text)?;
            let last = rift_index::LastCapture::default();
            let (tree, _) =
                super::capture_prepared_workspace(fixture.root(), &fixture.before, &last, &|| {
                    false
                })?;
            Ok(tree)
        };
        let published_epoch = fixture.before.epoch;
        let first = capture("pub fn maple() {}\n")?;
        let asked = validation.ask_for_read(published_epoch, &first, &configuration, false)?;
        let request = validation.take_pending();
        assert_eq!(request.epoch, asked);
        assert!(request.work.covers_whole_workspace());
        let running = super::RunningCapture::new(&request);

        let second = capture("pub fn moved_again() {}\n")?;
        let named = validation.ask_for_read(published_epoch, &second, &configuration, false)?;
        assert!(named > asked, "another tree is owed a later rebuild");
        assert!(validation.locked_pending().names_files_alone());
        validation.ask_after_failed_capture(published_epoch)?;
        assert_eq!(validation.observed_epoch(), named);
        assert!(!running.is_superseded());

        validation.ask_for_read(asked, &first, &configuration, false)?;
        assert!(validation.locked_pending().covers_whole_workspace());
        Ok(())
    }

    #[test]
    fn superseded_state_updates_are_rejected_and_success_clears_failure() -> TestResult {
        let directory = pinned_workspace()?;
        fs::write(directory.path().join("lib.rs"), "pub fn before() {}\n")?;
        let before = stable_candidate(directory.path(), 0)?;
        fs::write(directory.path().join("lib.rs"), "pub fn after() {}\n")?;
        let after = stable_candidate(directory.path(), 1)?;
        let mut state = IndexState {
            current: Arc::clone(&before),
            failure: None,
        };

        assert!(!state.publish(Arc::clone(&after), 2));
        assert_workspace_identity(&state.current, &before);
        assert!(
            !state.record_failure(
                1,
                2,
                errors::server::read_unavailable()
                    .operation("test rebuild")
                    .detail("superseded")
                    .error()
            )
        );
        assert!(state.failure.is_none());
        assert!(
            state.record_failure(
                1,
                1,
                errors::server::read_unavailable()
                    .operation("test rebuild")
                    .detail("failed")
                    .error()
            )
        );
        assert!(state.failure.is_some());
        assert!(state.publish(Arc::clone(&after), 1));
        assert_workspace_identity(&state.current, &after);
        assert!(state.failure.is_none());

        let state = RwLock::new(IndexState {
            current: Arc::clone(&before),
            failure: None,
        });
        let (validation, _invalidations) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        validation.install_publication(&before);
        assert_eq!(validation.observe_whole_workspace()?, 1);
        assert_eq!(validation.observe_whole_workspace()?, 2);
        assert_eq!(
            publish_rebuild(directory.path(), &state, &validation, &after),
            RebuildOutcome::Superseded
        );
        let state_snapshot = state.blocking_read();
        assert_workspace_identity(&state_snapshot.current, &before);
        drop(state_snapshot);
        let published = validation
            .published
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(Arc::ptr_eq(
            published
                .as_ref()
                .expect("the publication must remain installed"),
            &before
        ));
        drop(published);
        assert!(!record_rebuild_failure(
            &state,
            &validation,
            1,
            errors::server::read_unavailable()
                .operation("test rebuild")
                .detail("superseded failure")
                .error()
        ));
        assert!(state.blocking_read().failure.is_none());
        Ok(())
    }

    #[test]
    fn oversized_candidate_acknowledges_its_late_file_event() -> TestResult {
        let directory = tempfile::tempdir()?;
        let path = rift_core::ProjectPath::new("lib.rs")?;
        let absolute = directory.path().join(path.as_str());
        let limits = WorkspaceIndexLimits::new(4, 60, 60, 4)?;
        fs::write(
            directory.path().join("rift.toml"),
            "[providers.syntax]\nmax_file = \"60b\"\n\n[search.text]\nlarge_files = \"skip\"\n",
        )?;
        fs::write(&absolute, "pub fn beacon() {}\n")?;
        let before = candidate_with_limits(directory.path(), 0, limits)?;
        let (validation, _invalidations) = IndexValidation::new(limits.files_max());
        validation.install_publication(&before);
        fs::write(&absolute, "// oversized source\n".repeat(8))?;
        let epoch = validation.observe_paths([path.clone()])?;
        let _work = validation.take_pending();
        let candidate = candidate_with_limits(directory.path(), epoch, limits)?;
        assert!(candidate.reads.file_key(&path).is_none());
        assert!(
            candidate
                .source_policy
                .as_ref()
                .expect("candidate carries accepted source policy")
                .visible_key(&absolute)
                .is_err()
        );
        let state = RwLock::new(IndexState {
            current: before,
            failure: None,
        });
        let late_epoch = validation.observe_paths([path.clone()])?;
        assert_eq!(
            publish_rebuild(directory.path(), &state, &validation, &candidate),
            RebuildOutcome::Published,
            "a late observation of the same oversized file must not reject its captured omission"
        );
        let (published, _) = state.blocking_read().snapshot();
        assert_eq!(published.epoch, late_epoch);
        // A file a bound left out is outside the indexed set while the publication keeps
        // the omission it captured.
        assert_eq!(declarations_named(&published, "beacon")?, 0);
        let retained = published.reads.file_warning(&path);
        assert!(
            retained.is_some_and(|warning| warning.is_left_out_by_bound()
                && warning.path() == &path
                && warning.reason().contains("byte limit of 60")),
            "the late event must retain file identity and byte-limit omission: {retained:?}"
        );

        fs::write(&absolute, "pub fn changed() {}\n")?;
        let changed_epoch = validation.observe_paths([path.clone()])?;
        assert_eq!(
            publish_rebuild(directory.path(), &state, &validation, &published),
            RebuildOutcome::Published,
        );
        assert_eq!(
            state.blocking_read().current.epoch,
            late_epoch,
            "the old omission does not answer the new bounded source"
        );
        assert_eq!(validation.superseded_after(late_epoch), Some(changed_epoch));
        assert_eq!(
            validation.locked_pending().paths().collect::<Vec<_>>(),
            [&path],
            "the bounded source stays owed to the next rebuild"
        );
        fs::remove_file(&absolute)?;
        // A named pipe is no regular file: a failure that is neither a missing file, a
        // directory nor a link, which all hold no file.
        #[cfg(unix)]
        {
            nix::unistd::mkfifo(&absolute, nix::sys::stat::Mode::S_IRUSR)?;
            assert!(
                published
                    .source_policy
                    .as_ref()
                    .expect("publication carries accepted source policy")
                    .visible_key(&absolute)
                    .is_err()
            );
            let failed_epoch = validation.observe_paths([path.clone()])?;
            assert_eq!(
                publish_rebuild(directory.path(), &state, &validation, &published),
                RebuildOutcome::Published,
            );
            assert_eq!(
                state.blocking_read().current.epoch,
                late_epoch,
                "a refused read must not be accepted as the earlier file bound"
            );
            assert_eq!(validation.superseded_after(late_epoch), Some(failed_epoch));
        }
        Ok(())
    }

    #[test]
    fn oversized_observation_requires_the_same_recorded_omission() -> TestResult {
        for original in [
            None,
            Some(b"source\0bytes".as_slice()),
            Some(b"pub fn beacon() {}\n".as_slice()),
        ] {
            let directory = pinned_workspace()?;
            let path = rift_core::ProjectPath::new("lib.rs")?;
            let absolute = directory.path().join(path.as_str());
            if let Some(bytes) = original {
                fs::write(&absolute, bytes)?;
            }
            let limits = WorkspaceIndexLimits::new(4, 60, 60, 4)?;
            let candidate = candidate_with_limits(directory.path(), 0, limits)?;
            let (validation, _invalidations) = IndexValidation::new(limits.files_max());
            validation.install_publication(&candidate);
            let state = RwLock::new(IndexState {
                current: Arc::clone(&candidate),
                failure: None,
            });
            fs::write(&absolute, "// oversized source\n".repeat(8))?;
            let oversized_epoch = validation.observe_paths([path.clone()])?;
            assert_eq!(
                publish_rebuild(directory.path(), &state, &validation, &candidate),
                RebuildOutcome::Published,
            );
            assert_eq!(
                state.blocking_read().current.epoch,
                0,
                "the candidate must carry the same file omission it acknowledges"
            );
            assert_eq!(validation.superseded_after(0), Some(oversized_epoch));
            assert_eq!(
                validation.locked_pending().paths().collect::<Vec<_>>(),
                [&path],
                "the oversized file stays owed to the next rebuild"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn removal_while_the_watcher_waits_ends_only_that_watch() -> TestResult {
        let parent = tempfile::tempdir()?;
        let linked = parent.path().join("agent-a");
        fs::create_dir(&linked)?;
        let (validation, _events) = IndexValidation::new(100);
        let pending = super::PendingWatcher::start(&linked, &validation, super::workspace_watcher);
        fs::remove_dir(&linked)?;
        let running = pending.settle(&WorkerLanes::isolated(1), &validation).await;
        assert!(running.is_none());
        super::accept_rebuild(&validation)?;
        assert!(validation.cancellation.is_cancelled());
        Ok(())
    }

    #[test]
    fn removal_reported_as_a_missing_watch_path_ends_the_watch() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path().join("agent-a");
        fs::create_dir(&root)?;
        let roots = super::WatchRoots::resolve(&root)?;
        let (validation, _events) = IndexValidation::new(100);
        fs::remove_dir(&root)?;
        let error = notify::Error::io_watch(fs::metadata(&root).expect_err("removed root"))
            .add_path(roots.canonical().to_path_buf());
        super::report_watch_outcome(&roots, &validation, Err(error));
        super::accept_rebuild(&validation)?;
        assert!(validation.cancellation.is_cancelled());
        Ok(())
    }

    #[test]
    fn removal_of_a_watched_root_stops_its_own_supervisor() -> TestResult {
        let parent = tempfile::tempdir()?;
        let linked = parent.path().join("agent-a");
        fs::create_dir(&linked)?;
        let roots = super::WatchRoots::resolve(&linked)?;
        let main = super::WatchRoots::resolve(parent.path())?;
        let (linked_watch, _events) = IndexValidation::new(100);
        let (main_watch, _main_events) = IndexValidation::new(100);
        fs::remove_dir(&linked)?;
        let removed = Event::new(EventKind::Remove(RemoveKind::Folder))
            .add_path(roots.canonical().to_path_buf());
        super::report_watch_outcome(&main, &main_watch, Ok(removed.clone()));
        super::report_watch_outcome(&roots, &linked_watch, Ok(removed));
        assert!(linked_watch.cancellation.is_cancelled());
        assert!(!main_watch.cancellation.is_cancelled());
        super::accept_rebuild(&main_watch)?;
        super::accept_rebuild(&linked_watch)?;
        Ok(())
    }

    #[test]
    fn watch_backend_failure_marks_the_watch_unhealthy() {
        let (validation, _receiver) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let root = std::path::Path::new("/rift-workspace");
        super::report_watch_outcome(
            &super::WatchRoots::at(root),
            &validation,
            Err(notify::Error::generic("test backend failure")),
        );
        assert!(validation.watch_failed.load(Ordering::Acquire));
    }

    /// The value the series of `name` under exactly `labels` holds, if any.
    fn series(
        snapshot: &rift_tracing::MetricSnapshot,
        name: &str,
        labels: &[(&str, &str)],
    ) -> Option<rift_tracing::SeriesValue> {
        snapshot
            .find(name, labels)
            .map(|series| series.value().clone())
    }

    /// The fields of every record named `message`.
    fn records_named(
        records: &[rift_tracing::LogRecord],
        message: &str,
    ) -> TestResult<Vec<serde_json::Value>> {
        records
            .iter()
            .filter(|record| record.message() == message)
            .map(|record| Ok(serde_json::from_str(record.fields())?))
            .collect()
    }

    /// The channel holds `INDEX_INVALIDATIONS_MAX` (one) signal: each observation past it
    /// counts under the route it took, and none writes a record.
    #[test]
    fn a_full_invalidation_channel_counts_each_refused_signal_by_its_route() -> TestResult {
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let (validation, mut receiver) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        validation.observe_paths([ProjectPath::new("lib.rs")?])?;
        validation.observe_paths([ProjectPath::new("main.rs")?])?;
        validation.observe_whole_workspace()?;
        validation.observe_watch_failure()?;
        receiver.try_recv()?;
        validation.observe_paths([ProjectPath::new("lib.rs")?])?;
        let snapshot = recorder.metrics();
        drop(recorder);

        let dropped = "index.invalidation.dropped";
        assert_eq!(
            series(&snapshot, dropped, &[("event", "paths")]),
            Some(rift_tracing::SeriesValue::Sum(1.0)),
            "the first signal and the one after the receive were taken: {snapshot:?}"
        );
        assert_eq!(
            series(&snapshot, dropped, &[("event", "whole_workspace")]),
            Some(rift_tracing::SeriesValue::Sum(2.0)),
            "{snapshot:?}"
        );
        let records = drain.queued_records();
        assert!(
            records.is_empty(),
            "a refused signal writes no record: {records:?}"
        );
        Ok(())
    }

    #[test]
    fn each_watch_event_counts_under_its_kind_and_route() -> TestResult {
        let (recorder, _drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let (validation, _receiver) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let root = std::path::Path::new("/rift-workspace");
        let roots = super::WatchRoots::at(root);
        let configuration =
            Event::new(EventKind::Modify(ModifyKind::Any)).add_path(root.join("rift.toml"));
        let access = Event::new(EventKind::Access(notify::event::AccessKind::Any))
            .add_path(root.join("lib.rs"));
        let rescan = Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan);
        for event in [configuration.clone(), configuration, access, rescan] {
            super::report_watch_outcome(&roots, &validation, Ok(event));
        }
        let snapshot = recorder.metrics();
        drop(recorder);

        let expected = [
            ("modify", "paths", 2.0),
            ("access", "none", 1.0),
            ("other", "whole_workspace", 1.0),
        ];
        for (kind, route, count) in expected {
            assert_eq!(
                series(
                    &snapshot,
                    "watch.events",
                    &[("watch.event.kind", kind), ("watch.event.route", route)],
                ),
                Some(rift_tracing::SeriesValue::Sum(count)),
                "{kind} {route}: {snapshot:?}"
            );
        }
        Ok(())
    }

    /// With the supervisor gone every observation fails: each step records its failure
    /// once with its registered identity, and a report records the repeats with a count.
    #[test]
    fn repeated_watch_failures_record_once_and_report_one_count_of_the_repeats() -> TestResult {
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let (validation, receiver) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        drop(receiver);
        let root = std::path::Path::new("/rift-workspace");
        let roots = super::WatchRoots::at(root);
        let event = Event::new(EventKind::Modify(ModifyKind::Any)).add_path(root.join("rift.toml"));
        for _ in 0..3 {
            super::report_watch_outcome(&roots, &validation, Ok(event.clone()));
        }
        for _ in 0..2 {
            let failure = notify::Error::generic("test backend failure");
            super::report_watch_outcome(&roots, &validation, Err(failure));
        }
        let first = drain.queued_records();
        validation.report_watch_failures();
        let reported = drain.queued_records();
        validation.report_watch_failures();
        super::report_watch_outcome(&roots, &validation, Ok(event));
        let again = drain.queued_records();
        drop(recorder);

        let unavailable = errors::server::read_unavailable::SLUG.as_str();
        let observed = records_named(&first, "index watch failed")?;
        assert_eq!(observed.len(), 1, "{observed:?}");
        assert_eq!(observed[0]["error.type"], unavailable);
        assert!(
            observed[0]["error"]
                .as_str()
                .is_some_and(|error| error.contains("index supervisor is not running")),
            "{observed:?}"
        );
        assert!(observed[0].get("count").is_none(), "{observed:?}");
        let backend = records_named(&first, "index watch backend reported failure")?;
        assert_eq!(backend.len(), 1, "{backend:?}");
        assert_eq!(backend[0]["error.type"], unavailable);
        assert!(
            backend[0]["error"]
                .as_str()
                .is_some_and(|error| error.contains("test backend failure")),
            "{backend:?}"
        );

        let observed = records_named(&reported, "index watch failed")?;
        assert_eq!(observed.len(), 1, "{observed:?}");
        assert_eq!(observed[0]["count"], "2");
        let backend = records_named(&reported, "index watch backend reported failure")?;
        assert_eq!(backend.len(), 1, "{backend:?}");
        assert_eq!(backend[0]["count"], "1");

        let observed = records_named(&again, "index watch failed")?;
        assert_eq!(observed.len(), 1, "a report empties the slot: {again:?}");
        assert!(observed[0].get("count").is_none(), "{observed:?}");
        Ok(())
    }

    #[tokio::test]
    async fn each_rebuild_counts_under_its_trigger_and_a_failure_under_its_identity() -> TestResult
    {
        let (recorder, _drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        let (context, _invalidations) = initial_preparation_context(root)?;
        super::prepare_initial_workspace(&context).await?;
        context
            .validation
            .observe_paths([ProjectPath::new("lib.rs")?])?;
        let paths = context.validation.take_pending();
        super::rebuild_workspace(&context, paths, super::workspace_capture()).await?;
        context.validation.observe_whole_workspace()?;
        let whole = context.validation.take_pending();
        super::rebuild_workspace(&context, whole, super::workspace_capture()).await?;
        context.validation.observe_whole_workspace()?;
        let failing = context.validation.take_pending();
        let refuse = |_: &std::path::Path,
                      _: WorkspaceIndexLimits,
                      _: &RebuildRequest|
         -> Result<WorkspaceCandidate, rift_error::RiftError> {
            errors::server::read_unavailable()
                .operation("index capture")
                .detail("the test capture refuses")
                .fail()
        };
        super::rebuild_workspace(&context, failing, refuse)
            .await
            .expect_err("the refusing capture fails the rebuild");
        let snapshot = recorder.metrics();
        drop(recorder);

        let unavailable = errors::server::read_unavailable::SLUG.as_str();
        let expected = [
            ("startup", None),
            ("filesystem", None),
            ("rescan", None),
            ("rescan", Some(unavailable)),
        ];
        for (trigger, error_type) in expected {
            let mut labels = vec![("index.rebuild.trigger", trigger)];
            labels.extend(error_type.map(|error_type| ("error.type", error_type)));
            assert_eq!(
                series(&snapshot, "index.rebuilds", &labels),
                Some(rift_tracing::SeriesValue::Sum(1.0)),
                "{trigger} {error_type:?}: {snapshot:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn watch_event_after_supervisor_loss_marks_the_watch_unhealthy() {
        let (validation, receiver) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        drop(receiver);
        let root = std::path::Path::new("/rift-workspace");
        let event = Event::new(EventKind::Modify(ModifyKind::Any)).add_path(root.join("rift.toml"));
        super::report_watch_outcome(&super::WatchRoots::at(root), &validation, Ok(event));
        assert!(validation.watch_failed.load(Ordering::Acquire));
    }

    /// When a gap names an inclusion rule, comparison alone cannot establish
    /// the selection. The rebuild must check it before publishing.
    fn policy_gap(root: &std::path::Path) -> Event {
        Event::new(EventKind::Other)
            .add_path(root.join(".gitignore"))
            .set_flag(notify::event::Flag::Rescan)
    }

    #[tokio::test]
    async fn a_burst_of_lost_events_shares_one_pending_scan_and_keeps_edits() -> TestResult {
        let directory = pinned_workspace()?;
        let root = directory.path().canonicalize()?;
        let file = root.join("lib.rs");
        fs::write(&file, "pub fn before() {}")?;
        let (validation, mut wake) = IndexValidation::new(100);
        let state = installed_state(&root, &validation)?;
        let roots = super::WatchRoots::resolve(&root)?;
        let gap = policy_gap(&root);
        let named = gap.clone().add_path(root.clone());
        super::report_watch_outcome(&roots, &validation, Ok(gap.clone()));
        wake.try_recv()?;
        for _ in 0..10_000 {
            super::report_watch_outcome(&roots, &validation, Ok(named.clone()));
        }
        assert_eq!(validation.observed_epoch(), 1);
        assert_eq!(validation.discovery_epoch(), 10_001);
        assert!(wake.try_recv().is_err());

        fs::write(&file, "pub fn saved() {}")?;
        let edit = event_at(EventKind::Modify(ModifyKind::Data(DataChange::Any)), &file);
        super::report_watch_outcome(&roots, &validation, Ok(edit));
        wake.try_recv()?;
        fs::write(root.join("missed.rs"), "pub fn missed() {}")?;
        for _ in 0..10_000 {
            super::report_watch_outcome(&roots, &validation, Ok(gap.clone()));
        }
        assert_eq!(validation.observed_epoch(), 2);
        assert_eq!(validation.discovery_epoch(), 20_002);
        assert!(wake.try_recv().is_err());
        {
            let pending = validation.locked_pending();
            assert!(pending.is_unscoped());
            assert!(pending.files.contains(&ProjectPath::new("lib.rs")?));
        }
        assert_eq!(
            rebuilt_through(&root, &state, &validation, None).await?,
            RebuildOutcome::Published
        );
        let updated = state.read().await.snapshot().0;
        assert_eq!(declarations_named(&updated, "saved")?, 1);
        assert_eq!(declarations_named(&updated, "missed")?, 1);
        Ok(())
    }

    #[test]
    fn lost_events_after_a_scan_starts_or_fails_request_another_scan() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let roots = super::WatchRoots::resolve(&root)?;
        let (validation, mut wake) = IndexValidation::new(100);
        let gap = policy_gap(&root);
        let folder = root.join("src");
        fs::create_dir(&folder)?;
        let created = event_at(EventKind::Create(CreateKind::Folder), &folder);
        assert_eq!(validation.observe_event(&roots, &created)?, Some(1));
        assert!(!validation.locked_pending().is_unscoped());
        assert_eq!(validation.observe_event(&roots, &gap)?, Some(2));
        wake.try_recv()?;
        let first = validation.take_pending();
        assert!(first.work.is_unscoped());
        assert_eq!(validation.observe_event(&roots, &gap)?, Some(3));
        validation.restore_pending(first.work);
        assert_eq!(validation.observe_event(&roots, &gap)?, None);
        wake.try_recv()?;
        validation.restore_pending(validation.take_pending().work);
        assert_eq!(validation.observe_event(&roots, &gap)?, Some(4));
        wake.try_recv()?;
        drop(wake);
        assert!(validation.observe_event(&roots, &gap).is_err());
        assert!(validation.watch_failed.load(Ordering::Acquire));
        Ok(())
    }

    #[test]
    fn pathless_rescan_event_schedules_a_whole_workspace_check() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let (validation, _invalidations) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let event = Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan);
        let roots = super::WatchRoots::resolve(&root)?;
        for _ in 0..10_000 {
            assert_eq!(validation.observe_event(&roots, &event)?, None);
        }
        assert_eq!(validation.observed_epoch(), 0);
        assert_eq!(validation.discovery_epoch(), 10_000);
        assert!(!validation.locked_pending().covers_whole_workspace());
        let owed = || futures_util::FutureExt::now_or_never(validation.check_requested.notified());
        assert_eq!(owed(), Some(()));
        assert_eq!(owed(), None);
        Ok(())
    }

    fn pdm_candidate(root: &std::path::Path) -> TestResult<Arc<PublishedWorkspace>> {
        fs::create_dir(root.join("fastapi"))?;
        fs::write(
            root.join("fastapi/__init__.py"),
            "def serve():\n    return 1\n",
        )?;
        fs::write(
            root.join("pyproject.toml"),
            "[build-system]\nrequires=['pdm-backend']\nbuild-backend='pdm.backend'\n",
        )?;
        stable_candidate(root, 0)
    }

    #[test]
    fn captured_build_path_events_cover_empty_directories_and_preserve_directory_modifications()
    -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let current = pdm_candidate(&root)?;
        assert!(
            current
                .reads
                .build_path_requests()
                .iter()
                .any(|path| path.0 == "src")
        );
        let (validation, _invalidations) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        validation.install_publication(&current);
        let roots = super::WatchRoots::resolve(&root)?;
        for kind in [
            EventKind::Create(CreateKind::Folder),
            EventKind::Remove(RemoveKind::Any),
            EventKind::Modify(ModifyKind::Name(notify::event::RenameMode::Any)),
        ] {
            let event = Event::new(kind).add_path(root.join("src"));
            assert_eq!(
                super::watch_event_impact(&roots, &validation, &event),
                super::WatchImpact::WholeWorkspace
            );
        }
        let modified_root = Event::new(EventKind::Modify(ModifyKind::Any)).add_path(root.clone());
        assert_eq!(
            super::watch_event_impact(&roots, &validation, &modified_root),
            super::WatchImpact::None
        );
        let hook =
            Event::new(EventKind::Create(CreateKind::File)).add_path(root.join("pdm_build.py"));
        assert_eq!(
            super::watch_event_impact(&roots, &validation, &hook),
            super::WatchImpact::WholeWorkspace
        );
        fs::create_dir(root.join("src"))?;
        fs::write(root.join("pdm_build.py"), "pass\n")?;
        let refreshed = stable_candidate(&root, 1)?;
        validation.install_publication(&refreshed);
        let directory_change =
            Event::new(EventKind::Modify(ModifyKind::Any)).add_path(root.join("src"));
        assert_eq!(
            super::watch_event_impact(&roots, &validation, &directory_change),
            super::WatchImpact::None
        );
        // The build asks whether the hook is there, not what it holds.
        let hook_change =
            Event::new(EventKind::Modify(ModifyKind::Any)).add_path(root.join("pdm_build.py"));
        assert_eq!(
            super::watch_event_impact(&roots, &validation, &hook_change),
            super::WatchImpact::Paths(vec![rift_core::ProjectPath::new("pdm_build.py")?])
        );
        let renaming = EventKind::Modify(ModifyKind::Name(notify::event::RenameMode::Any));
        let hook_renamed = Event::new(renaming).add_path(root.join("pdm_build.py"));
        assert_eq!(
            super::watch_event_impact(&roots, &validation, &hook_renamed),
            super::WatchImpact::Paths(vec![rift_core::ProjectPath::new("pdm_build.py")?]),
            "a file renamed over the hook leaves a file there"
        );
        fs::remove_file(root.join("pdm_build.py"))?;
        assert_eq!(
            super::watch_event_impact(&roots, &validation, &hook_renamed),
            super::WatchImpact::WholeWorkspace,
            "a hook renamed away is gone"
        );
        Ok(())
    }

    /// A complete batch whose selection moved still proves its build paths before it
    /// publishes behind: an entry that changed kind refuses it.
    #[test]
    fn a_moved_selection_with_a_changed_build_path_publishes_nothing() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let candidate = pdm_candidate(&root)?;
        let (context, _invalidations) = initial_preparation_context(&root)?;
        let before = context.published.blocking_read().current.epoch;
        let publish = || {
            super::publish_preparation(
                &root,
                &context.published,
                &context.validation,
                &candidate,
                None,
                true,
            )
        };
        fs::create_dir(root.join("src"))?;
        assert_eq!(publish(), RebuildOutcome::Superseded);
        assert!(
            context
                .published
                .blocking_read()
                .current
                .preparation
                .is_some(),
            "nothing published"
        );
        assert_eq!(context.validation.observed_epoch(), before);

        fs::remove_dir(root.join("src"))?;
        assert_eq!(publish(), RebuildOutcome::Published);
        let current = Arc::clone(&context.published.blocking_read().current);
        assert_eq!(current.epoch, candidate.epoch);
        assert!(current.preparation.is_none());
        assert_eq!(
            context.validation.superseded_after(current.epoch),
            Some(current.epoch + 1),
            "the moved selection is observed as it publishes"
        );
        assert!(context.validation.locked_pending().covers_whole_workspace());
        Ok(())
    }

    #[test]
    fn configured_record_size_controls_installed_python_owners() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        fs::write(
            root.join("pyproject.toml"),
            "[project]\ndependencies=['PyYAML>=6']\n",
        )?;
        fs::write(
            root.join("app.py"),
            "import yaml\ndef run(): return yaml.safe_load('a')\n",
        )?;
        let dist = root.join(".venv/lib/python3.12/site-packages/pyyaml-6.dist-info");
        fs::create_dir_all(&dist)?;
        let record = dist.join("RECORD");
        let target =
            rift_protocol::identity::SymbolAddress::parse("rift://symbol/python/yaml#safe_load")?;
        for (limit, length, admitted) in [
            ("8mb", 5 << 20, true),
            ("1kb", 1025, false),
            ("1kb", 1024, true),
        ] {
            fs::write(
                root.join("rift.toml"),
                format!("[dependencies.collection]\nrecord_size = '{limit}'\n"),
            )?;
            fs::write(&record, "yaml/__init__.py,,\n")?;
            fs::OpenOptions::new()
                .write(true)
                .open(&record)?
                .set_len(length)?;
            let current = stable_candidate(&root, 0)?;
            assert!(current.configuration.is_accepted());
            assert_eq!(
                current
                    .reads
                    .workspace_index()
                    .external_target_owner(&target)
                    .is_some(),
                admitted,
                "{limit} with {length} bytes"
            );
        }
        Ok(())
    }

    #[test]
    fn excluded_distribution_metadata_is_a_watched_input() -> TestResult {
        check_distribution_watch("")?;
        check_distribution_watch("cafe\u{301}")
    }

    fn check_distribution_watch(folder: &str) -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let project = root.join(folder);
        fs::create_dir_all(&project)?;
        fs::write(
            project.join("pyproject.toml"),
            "[project]\nname='app'\nversion='1'\ndependencies=['PyYAML']\n",
        )?;
        fs::write(project.join("app.py"), "import yaml\n")?;
        let dist = project.join(".venv/lib/python3.12/site-packages/pyyaml-6.dist-info");
        fs::create_dir_all(&dist)?;
        let record = dist.join("RECORD");
        fs::write(&record, "yaml/__init__.py,,\n")?;
        let current = stable_candidate(&root, 0)?;
        let (validation, _events) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        validation.install_publication(&current);
        let roots = super::WatchRoots::resolve(&root)?;
        assert!(super::captured_build_paths_match(
            &root,
            &current.reads,
            &|| false
        )?);
        fs::write(&record, "other.py,,\n")?;
        assert!(!super::captured_build_paths_match(
            &root,
            &current.reads,
            &|| false
        )?);
        assert_eq!(
            super::watch_path_impact(
                &roots,
                &validation,
                EventKind::Modify(ModifyKind::Any),
                &record
            ),
            super::WatchImpact::WholeWorkspace
        );
        Ok(())
    }

    #[test]
    fn captured_build_path_comparison_refuses_kind_changes_without_watcher_events() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let current = pdm_candidate(&root)?;
        assert!(super::captured_build_paths_match(
            &root,
            &current.reads,
            &|| false
        )?);
        fs::create_dir(root.join("src"))?;
        assert!(!super::captured_build_paths_match(
            &root,
            &current.reads,
            &|| false
        )?);
        assert!(matches!(
            super::answered_candidate(
                &root,
                &current,
                &super::PendingWork::default(),
                current.epoch,
                &|| false,
            ),
            super::CandidateAnswer::Rescan
        ));
        let error = super::capture_prepared_workspace(
            &root,
            &current,
            &rift_index::LastCapture::default(),
            &|| false,
        )
        .err()
        .ok_or("changed entry kinds must refuse the old view")?;
        assert_eq!(
            error.slug(),
            rift_error::errors::server::read_unavailable::SLUG
        );
        fs::remove_dir(root.join("src"))?;
        assert!(super::captured_build_paths_match(
            &root,
            &current.reads,
            &|| false
        )?);
        fs::write(root.join("pdm_build.py"), "pass\n")?;
        assert!(!super::captured_build_paths_match(
            &root,
            &current.reads,
            &|| false
        )?);
        let refreshed = stable_candidate(&root, 1)?;
        assert!(super::captured_build_paths_match(
            &root,
            &refreshed.reads,
            &|| false
        )?);
        Ok(())
    }

    #[test]
    fn a_source_event_names_its_own_path_and_a_policy_event_names_the_workspace() -> TestResult {
        let directory = tempfile::tempdir()?;
        let watched_root = directory.path().join(".");
        let event_root = directory.path().canonicalize()?;
        fs::create_dir_all(directory.path().join("src"))?;
        let current = stable_candidate(&watched_root, 0)?;
        let (validation, _invalidations) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        validation.install_publication(&current);
        // The watch is registered under one spelling and the events arrive in another,
        // which is what `WatchRoots` maps between before the floor reads a path.
        let roots = super::WatchRoots::resolve(&watched_root)?;
        let event = |kind, path: &str| Event::new(kind).add_path(event_root.join(path));

        assert_eq!(
            super::watch_event_impact(
                &roots,
                &validation,
                &event(EventKind::Modify(ModifyKind::Any), "src/lib.rs")
            ),
            super::WatchImpact::Paths(vec![rift_core::ProjectPath::new("src/lib.rs")?]),
            "an edited source file names itself, so only it is read again"
        );
        assert_eq!(
            super::watch_event_impact(
                &roots,
                &validation,
                &event(EventKind::Modify(ModifyKind::Any), ".gitignore")
            ),
            super::WatchImpact::WholeWorkspace,
            "a written ignore file decides what the workspace includes"
        );
        assert_eq!(
            super::watch_event_impact(
                &roots,
                &validation,
                &event(EventKind::Modify(ModifyKind::Any), "rift.toml")
            ),
            super::WatchImpact::Paths(vec![
                rift_core::ProjectPath::new("rift.toml").expect("project path"),
            ]),
            "a written configuration file names itself: acceptance compares the tables \
             and decides whether the tree rebuilds at all"
        );
        assert_eq!(
            super::watch_event_impact(
                &roots,
                &validation,
                &event(EventKind::Remove(RemoveKind::Folder), "src")
            ),
            super::WatchImpact::WholeWorkspace,
            "a directory that disappears takes an unknown set of files with it"
        );
        Ok(())
    }

    /// Before the first publication no policy decides what an event path holds, so a file
    /// event names its own path in the spelling the index keys files by, and the startup
    /// candidate's policy decides what it holds. An event that rewrites what the workspace
    /// includes or reshapes the tree asks for the whole workspace, as it does after that
    /// publication.
    #[test]
    fn an_event_before_the_first_publication_names_its_own_path() -> TestResult {
        let directory = tempfile::tempdir()?;
        let watched_root = directory.path().join(".");
        let event_root = directory.path().canonicalize()?;
        fs::create_dir_all(directory.path().join("src/nested"))?;
        let (validation, _invalidations) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let roots = super::WatchRoots::resolve(&watched_root)?;
        let event = |kind, path: &str| Event::new(kind).add_path(event_root.join(path));
        let named = |path: &str| -> TestResult<super::WatchImpact> {
            Ok(super::WatchImpact::Paths(vec![
                rift_core::ProjectPath::new(path)?,
            ]))
        };
        let renamed = EventKind::Modify(ModifyKind::Name(notify::event::RenameMode::Any));
        let expectations: Vec<(EventKind, &str, super::WatchImpact, &str)> = vec![
            (
                EventKind::Modify(ModifyKind::Data(DataChange::Content)),
                "src/lib.rs",
                named("src/lib.rs")?,
                "an edited file names itself",
            ),
            (
                EventKind::Create(CreateKind::File),
                "src/generated/code.rs",
                named("src/generated/code.rs")?,
                "a created file names itself, whatever policy later excludes it",
            ),
            (
                EventKind::Modify(ModifyKind::Any),
                "rift.toml",
                named("rift.toml")?,
                "a written configuration file names itself, and the candidate's acceptance \
                 decides whether the scan answers it",
            ),
            (
                EventKind::Modify(ModifyKind::Any),
                ".gitignore",
                super::WatchImpact::WholeWorkspace,
                "the workspace's ignore file decides what is included",
            ),
            (
                EventKind::Create(CreateKind::Folder),
                "src/fresh",
                super::WatchImpact::WholeWorkspace,
                "a directory that appears brings an unknown set of files with it",
            ),
            (
                renamed,
                "src/nested",
                super::WatchImpact::WholeWorkspace,
                "a directory renamed into place holds files no event named",
            ),
            (
                renamed,
                "src/departed",
                named("src/departed")?,
                "a path renamed away names itself, and the startup candidate decides whether \
                 it held files below it",
            ),
            (
                renamed,
                "src/departed.rs",
                named("src/departed.rs")?,
                "a file renamed away names itself",
            ),
        ];
        for (kind, path, expected, reason) in expectations {
            assert_eq!(
                super::watch_event_impact(&roots, &validation, &event(kind, path)),
                expected,
                "{path}: {reason}"
            );
        }
        Ok(())
    }

    /// A server does not index its own state. The walk's hard floor prunes `.rift` by
    /// name before either lane sees it, so neither the syntax-indexed files nor the
    /// recorded set holds the index and metrics databases, whose bytes move for
    /// as long as SQLite runs.
    #[test]
    fn the_index_holds_no_path_under_the_state_directory() -> TestResult {
        let directory = pinned_workspace()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let state = directory
            .path()
            .join(rift_core::constants::RIFT_STATE_DIRECTORY);
        fs::create_dir_all(&state)?;
        for name in [
            "index",
            "index-shm",
            "index-wal",
            "metrics",
            "metrics-wal",
            "server.json",
        ] {
            fs::write(state.join(name), "state\n")?;
        }

        let candidate = super::build_workspace_candidate(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &super::RebuildRequest::initial(0),
        )?;
        let WorkspaceCandidate::Stable { published, .. } = candidate else {
            return Err("the fixture capture must be stable".into());
        };

        let file_keys = published.reads.workspace_states();
        let held: Vec<&str> = file_keys.iter().map(|(path, _)| path.as_str()).collect();
        assert!(
            held.iter()
                .all(|path| !path.starts_with(rift_core::constants::RIFT_STATE_DIRECTORY)),
            "the recorded set holds no state file: {held:?}"
        );
        assert!(held.contains(&"lib.rs"), "{held:?}");
        Ok(())
    }

    /// A server does not observe its own state either, under any spelling of its root.
    ///
    /// No publication is installed, which is the startup window the initial build runs
    /// in: `source_path_is_relevant` is wide open there, so every path the floor admits
    /// names itself. The floor is the only guard left, and it places the event path
    /// against both spellings before reading it, so the database writes that run for the
    /// life of the server move no filesystem epoch. The last assertion is what makes
    /// dropping an unplaceable path safe: a source write under the symlinked spelling is
    /// still observed, under the path the index keys it by.
    #[test]
    fn a_state_file_event_reaches_no_impact_under_every_root_spelling() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let canonical = directory.path().canonicalize()?;
        let state = canonical
            .join(rift_core::constants::RIFT_STATE_DIRECTORY)
            .join(rift_core::constants::METRICS_DATABASE_FILE_NAME);
        let (validation, _invalidations) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let written = |path: &std::path::Path| {
            Event::new(EventKind::Modify(ModifyKind::Any)).add_path(path.to_path_buf())
        };

        for root in [directory.path().to_path_buf(), directory.path().join(".")] {
            assert_eq!(
                super::watch_event_impact(
                    &super::WatchRoots::resolve(&root)?,
                    &validation,
                    &written(&state)
                ),
                super::WatchImpact::None,
                "a state write is not observed under root spelling {}",
                root.display()
            );
        }

        #[cfg(unix)]
        {
            let elsewhere = tempfile::tempdir()?;
            let linked = elsewhere.path().join("workspace");
            std::os::unix::fs::symlink(directory.path(), &linked)?;
            let roots = super::WatchRoots::resolve(&linked)?;
            let linked_state = linked
                .join(rift_core::constants::RIFT_STATE_DIRECTORY)
                .join(rift_core::constants::INDEX_DATABASE_FILE_NAME);
            assert_eq!(
                super::watch_event_impact(&roots, &validation, &written(&linked_state)),
                super::WatchImpact::None,
                "a state write is not observed through a symlinked root"
            );
            assert_eq!(
                super::watch_event_impact(&roots, &validation, &written(&linked.join("lib.rs"))),
                super::WatchImpact::Paths(vec![rift_core::ProjectPath::new("lib.rs")?]),
                "a source write through a symlinked root is still observed, which is what \
                 makes dropping an unplaceable path safe"
            );
        }
        Ok(())
    }

    #[test]
    fn one_event_carrying_several_paths_names_them_all() -> TestResult {
        let directory = tempfile::tempdir()?;
        let watched_root = directory.path().join(".");
        let event_root = directory.path().canonicalize()?;
        fs::create_dir_all(directory.path().join("src"))?;
        let current = stable_candidate(&watched_root, 0)?;
        let (validation, _invalidations) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        validation.install_publication(&current);
        let renamed = Event::new(EventKind::Modify(ModifyKind::Name(
            notify::event::RenameMode::Both,
        )))
        .add_path(event_root.join("src/before.rs"))
        .add_path(event_root.join("src/after.rs"));

        assert_eq!(
            super::watch_event_impact(
                &super::WatchRoots::resolve(&watched_root)?,
                &validation,
                &renamed
            ),
            super::WatchImpact::Paths(vec![
                rift_core::ProjectPath::new("src/before.rs")?,
                rift_core::ProjectPath::new("src/after.rs")?,
            ]),
            "a rename reports both spellings, and both are read again"
        );
        Ok(())
    }

    /// One publication over `root`, installed as what event classification answers from.
    pub(crate) fn installed_publication(
        root: &std::path::Path,
    ) -> TestResult<(Arc<IndexValidation>, Arc<PublishedWorkspace>)> {
        let current = stable_candidate(root, 0)?;
        let (validation, _invalidations) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        validation.install_publication(&current);
        Ok((validation, current))
    }

    /// One name event on `path` below `root`, as a rename reaches the watcher.
    fn name_event(root: &std::path::Path, path: &str) -> Event {
        Event::new(EventKind::Modify(ModifyKind::Name(
            notify::event::RenameMode::Any,
        )))
        .add_path(root.join(path))
    }

    #[test]
    fn a_name_event_on_an_absent_extensionless_path_names_that_path() -> TestResult {
        let directory = pinned_workspace()?;
        fs::create_dir_all(directory.path().join("src"))?;
        fs::write(directory.path().join("src/lib.rs"), "pub fn beacon() {}\n")?;
        let event_root = directory.path().canonicalize()?;
        let (validation, _current) = installed_publication(directory.path())?;
        let staged = name_event(&event_root, ".tmpk3v9q2");

        assert_eq!(
            super::watch_event_impact(
                &super::WatchRoots::resolve(&event_root)?,
                &validation,
                &staged
            ),
            super::WatchImpact::Paths(vec![rift_core::ProjectPath::new(".tmpk3v9q2")?]),
            "an external write renames an extensionless staged file over its target; the \
             publication holds nothing under that name, so the event names the path alone"
        );
        Ok(())
    }

    #[test]
    fn a_name_event_on_a_directory_the_publication_holds_files_below_asks_for_the_workspace()
    -> TestResult {
        let directory = pinned_workspace()?;
        fs::create_dir_all(directory.path().join("src"))?;
        fs::write(directory.path().join("src/lib.rs"), "pub fn beacon() {}\n")?;
        let event_root = directory.path().canonicalize()?;
        let (validation, _current) = installed_publication(directory.path())?;
        fs::rename(directory.path().join("src"), directory.path().join("attic"))?;
        let renamed_away = name_event(&event_root, "src");

        assert_eq!(
            super::watch_event_impact(
                &super::WatchRoots::resolve(&event_root)?,
                &validation,
                &renamed_away
            ),
            super::WatchImpact::WholeWorkspace,
            "a directory renamed away is gone from the disk, and the publication still \
             holds src/lib.rs below its old spelling"
        );
        Ok(())
    }

    #[test]
    fn a_name_event_on_a_directory_on_disk_asks_for_the_workspace() -> TestResult {
        let directory = pinned_workspace()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let event_root = directory.path().canonicalize()?;
        let (validation, _current) = installed_publication(directory.path())?;
        fs::create_dir_all(directory.path().join("examples"))?;
        let moved_in = name_event(&event_root, "examples");

        assert_eq!(
            super::watch_event_impact(
                &super::WatchRoots::resolve(&event_root)?,
                &validation,
                &moved_in
            ),
            super::WatchImpact::WholeWorkspace,
            "a directory the publication holds nothing under is still one on disk, and \
             what moved in with it is unknown"
        );
        Ok(())
    }

    #[test]
    fn a_name_event_on_an_extensionless_file_the_publication_holds_names_that_path() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("LICENSE"), "beacon\n")?;
        let event_root = directory.path().canonicalize()?;
        let (validation, _current) = installed_publication(directory.path())?;
        let renamed = name_event(&event_root, "LICENSE");

        assert_eq!(
            super::watch_event_impact(
                &super::WatchRoots::resolve(&event_root)?,
                &validation,
                &renamed
            ),
            super::WatchImpact::Paths(vec![rift_core::ProjectPath::new("LICENSE")?]),
            "a file the publication holds is read again by itself, whatever its name"
        );
        Ok(())
    }

    /// One event whose kind does not say what it names, as notify reports every
    /// `FILE_ACTION_ADDED` and `FILE_ACTION_REMOVED` on Windows.
    fn event_at(kind: EventKind, path: &std::path::Path) -> Event {
        Event::new(kind).add_path(path.to_path_buf())
    }

    /// One publication over `root`, installed for `validation`'s event classification, and
    /// the state a rebuild publishes into.
    fn installed_state(
        root: &std::path::Path,
        validation: &IndexValidation,
    ) -> TestResult<Arc<RwLock<IndexState>>> {
        let current = stable_candidate(root, 0)?;
        validation.install_publication(&current);
        Ok(Arc::new(RwLock::new(IndexState {
            current,
            failure: None,
        })))
    }

    #[test]
    fn rebuild_comparisons_share_the_accepted_path_rules() -> TestResult {
        use rift_analysis::PathMatcher;
        let directory = pinned_workspace()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub fn example() {}\n")?;
        fs::write(root.join(".gitignore"), "one.rs\n")?;
        for name in ["a.rs", "b.rs", "c.rs"] {
            fs::write(root.join(name), "pub fn example() {}\n")?;
        }
        let previous = stable_candidate(root, 0)?;
        let mut request = RebuildRequest::initial(1);
        request.previous = Some(Arc::clone(&previous));
        let compare = || {
            super::named_changes(
                root,
                WorkspaceIndexLimits::default(),
                &request,
                &previous.configuration,
                &|| false,
            )
        };
        let built = PathMatcher::builds();
        assert!(compare()?.is_some());
        assert!(compare()?.is_some());
        assert_eq!(PathMatcher::builds(), built);
        fs::write(root.join(".gitignore"), "two.rs\n")?;
        assert!(compare()?.is_some());
        let rebuilt = PathMatcher::builds();
        assert!(rebuilt > built);
        assert!(compare()?.is_some());
        assert_eq!(PathMatcher::builds(), rebuilt);
        Ok(())
    }

    /// Folder names a directory event carries, including a dot and a decomposed accent.
    const FOLDER_SPELLINGS: [&str; 3] = ["pkg", "pkg.v2", "cafe\u{301}"];

    /// A directory moved into the workspace reaches the watcher as one `Create(Any)` on
    /// Windows, with no event for the files it carries. It names a directory on disk, so
    /// the rebuild reads the whole workspace and indexes those files, whatever the folder's
    /// name looks like, and also under a policy whose globs name only the files below it.
    #[tokio::test]
    async fn a_directory_moved_in_as_create_any_is_read_whole() -> TestResult {
        for folder in FOLDER_SPELLINGS {
            moved_in_as_create_any(folder).await?;
        }
        Ok(())
    }

    /// Moves `folder` into the workspace, reports it as `Create(Any)`, and proves the
    /// rebuild indexes the files it carried.
    async fn moved_in_as_create_any(folder: &str) -> TestResult {
        let directory = tempfile::tempdir()?;
        let elsewhere = tempfile::tempdir()?;
        fs::create_dir_all(directory.path().join("src"))?;
        fs::write(directory.path().join("src/lib.rs"), "pub fn beacon() {}\n")?;
        fs::write(
            directory.path().join("rift.toml"),
            "[source]\ninclude = [\"src/**/*.rs\"]\n",
        )?;
        let (validation, _invalidations) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let state = installed_state(directory.path(), &validation)?;
        fs::create_dir_all(elsewhere.path().join(folder))?;
        fs::write(
            elsewhere.path().join(folder).join("mod.rs"),
            "pub fn arrived() {}\n",
        )?;
        let moved_in = directory.path().join("src").join(folder);
        fs::rename(elsewhere.path().join(folder), &moved_in)?;
        let roots = super::WatchRoots::resolve(directory.path())?;
        let event_path = roots.canonical().join("src").join(folder);
        let created = event_at(EventKind::Create(CreateKind::Any), &event_path);
        super::report_watch_outcome(&roots, &validation, Ok(created));

        let whole = validation.locked_pending().covers_whole_workspace();
        assert!(
            whole,
            "{folder}: a directory on disk carries files no event named"
        );
        let outcome = rebuilt_through(directory.path(), &state, &validation, None).await?;
        assert_eq!(outcome, RebuildOutcome::Published, "{folder}");
        let current = Arc::clone(&state.read().await.current);
        assert_eq!(declarations_named(&current, "arrived")?, 1, "{folder}");
        assert_eq!(declarations_named(&current, "beacon")?, 1, "{folder}");
        Ok(())
    }

    /// A directory removed, or moved out, reaches the watcher as one `Remove(Any)` on
    /// Windows when none of its files were reported first. The publication holds files
    /// below that path, whatever its name looks like, so the rebuild reads the whole
    /// workspace and they leave the index.
    #[tokio::test]
    async fn a_directory_removed_as_remove_any_is_read_whole() -> TestResult {
        for folder in FOLDER_SPELLINGS {
            removed_as_remove_any(folder).await?;
        }
        Ok(())
    }

    /// Removes `folder` from the workspace, reports it as `Remove(Any)`, and proves its
    /// files leave the index.
    async fn removed_as_remove_any(folder: &str) -> TestResult {
        let directory = pinned_workspace()?;
        let removed_folder = directory.path().join("src").join(folder);
        fs::create_dir_all(&removed_folder)?;
        fs::write(directory.path().join("src/lib.rs"), "pub fn beacon() {}\n")?;
        fs::write(removed_folder.join("mod.rs"), "pub fn departed() {}\n")?;
        let (validation, _invalidations) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let state = installed_state(directory.path(), &validation)?;
        fs::remove_dir_all(&removed_folder)?;
        let roots = super::WatchRoots::resolve(directory.path())?;
        let event_path = roots.canonical().join("src").join(folder);
        let removed = event_at(EventKind::Remove(RemoveKind::Any), &event_path);
        super::report_watch_outcome(&roots, &validation, Ok(removed));

        let whole = validation.locked_pending().covers_whole_workspace();
        assert!(
            whole,
            "{folder}: the publication holds files below the removed path"
        );
        let outcome = rebuilt_through(directory.path(), &state, &validation, None).await?;
        assert_eq!(outcome, RebuildOutcome::Published, "{folder}");
        let current = Arc::clone(&state.read().await.current);
        assert_eq!(declarations_named(&current, "departed")?, 0, "{folder}");
        assert_eq!(declarations_named(&current, "beacon")?, 1, "{folder}");
        Ok(())
    }

    /// A file created or removed with a kind that does not say it is a file is still one
    /// file: it names no directory on disk and the publication holds nothing below it, so
    /// the event names that path alone, extensionless or not.
    #[test]
    fn a_file_created_or_removed_as_any_names_that_path() -> TestResult {
        let directory = pinned_workspace()?;
        fs::create_dir_all(directory.path().join("src"))?;
        fs::write(directory.path().join("src/lib.rs"), "pub fn beacon() {}\n")?;
        fs::write(directory.path().join("src/gone.rs"), "pub fn gone() {}\n")?;
        fs::write(directory.path().join("LICENSE"), "beacon\n")?;
        let (validation, _current) = installed_publication(directory.path())?;
        fs::write(directory.path().join("NOTICE"), "beacon\n")?;
        fs::remove_file(directory.path().join("src/gone.rs"))?;
        fs::remove_file(directory.path().join("LICENSE"))?;
        let roots = super::WatchRoots::resolve(directory.path())?;
        let created = EventKind::Create(CreateKind::Any);
        let removed = EventKind::Remove(RemoveKind::Any);
        for (kind, path) in [
            (created, "src/lib.rs"),
            (created, "NOTICE"),
            (removed, "src/gone.rs"),
            (removed, "LICENSE"),
        ] {
            let event = event_at(kind, &roots.canonical().join(path));
            assert_eq!(
                super::watch_event_impact(&roots, &validation, &event),
                super::WatchImpact::Paths(vec![rift_core::ProjectPath::new(path)?]),
                "{kind:?} {path} names that file alone"
            );
        }
        Ok(())
    }

    /// The change set one taken observation resolves to against `previous`.
    fn change_set_of(
        root: &std::path::Path,
        validation: &Arc<IndexValidation>,
        previous: &Arc<PublishedWorkspace>,
    ) -> ChangeSet {
        let mut request = validation.take_pending();
        request.previous = Some(Arc::clone(previous));
        request.change_set(root, &ConfigurationState::accept(root))
    }

    /// The paths an incremental change set names, or nothing for a whole one.
    fn changed_paths(change_set: &ChangeSet) -> Option<Vec<String>> {
        match change_set {
            ChangeSet::Full => None,
            ChangeSet::Incremental(changes) => Some(
                changes
                    .iter()
                    .map(|(path, _)| path.as_str().to_owned())
                    .collect(),
            ),
        }
    }

    /// A file replaced by a link, and one below a folder replaced by a link, leave the
    /// publication a rebuild naming them makes, as a whole scan leaves them out. The linked
    /// folder named by itself asks for the whole workspace.
    #[cfg(unix)]
    #[test]
    fn a_rebuild_naming_files_links_replaced_publishes_what_a_whole_scan_does() -> TestResult {
        let directory = pinned_workspace()?;
        let root = directory.path();
        fs::create_dir_all(root.join("nested"))?;
        fs::write(root.join("kept.rs"), "pub fn kept() {}\n")?;
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        fs::write(root.join("nested/held.rs"), "pub fn held() {}\n")?;
        let outside = tempfile::tempdir()?;
        for name in ["lib.rs", "held.rs"] {
            fs::write(outside.path().join(name), "pub fn elsewhere() {}\n")?;
        }
        let (validation, _invalidations) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let state = installed_state(root, &validation)?;
        let previous = Arc::clone(&state.blocking_read().current);
        fs::remove_file(root.join("lib.rs"))?;
        std::os::unix::fs::symlink(outside.path().join("lib.rs"), root.join("lib.rs"))?;
        fs::remove_dir_all(root.join("nested"))?;
        std::os::unix::fs::symlink(outside.path(), root.join("nested"))?;

        validation.observe_paths([ProjectPath::new("nested")?])?;
        let folder = change_set_of(root, &validation, &previous);
        assert_eq!(changed_paths(&folder), None, "{folder:?}");

        validation.observe_paths([
            ProjectPath::new("lib.rs")?,
            ProjectPath::new("nested/held.rs")?,
        ])?;
        let mut request = validation.take_pending();
        request.previous = Some(previous);
        let limits = WorkspaceIndexLimits::default();
        let WorkspaceCandidate::Stable {
            published,
            change_set,
        } = build_workspace_candidate(root, limits, &request)?
        else {
            return Err("fixture configuration must remain stable".into());
        };
        assert_eq!(
            changed_paths(&change_set),
            Some(vec!["lib.rs".to_owned(), "nested/held.rs".to_owned()]),
            "{change_set:?}"
        );
        let cold = stable_candidate(root, request.epoch)?;
        assert_eq!(published_facts(&published)?, published_facts(&cold)?);
        assert_eq!(published.visible_keys, cold.visible_keys);
        assert_eq!(published.visible_refused, cold.visible_refused);
        assert_eq!(declarations_named(&published, "kept")?, 1);
        for gone in ["beacon", "held", "elsewhere"] {
            assert_eq!(declarations_named(&published, gone)?, 0, "{gone}");
        }
        Ok(())
    }

    /// A rename that changes the case of a name alone leaves one file, under its new name,
    /// whether the events name both paths or a whole observation compares the tree. A
    /// filesystem that ignores case still opens the old name.
    #[test]
    fn a_file_renamed_in_case_alone_is_indexed_once() -> TestResult {
        for whole in [false, true] {
            let directory = pinned_workspace()?;
            let root = directory.path();
            fs::create_dir_all(root.join("src"))?;
            for name in ["Parser", "one", "two", "three", "four"] {
                let source = format!("pub fn {}() {{}}\n", name.to_lowercase());
                fs::write(root.join(format!("src/{name}.rs")), source)?;
            }
            let (validation, _invalidations) =
                IndexValidation::new(WorkspaceIndexLimits::default().files_max());
            let state = installed_state(root, &validation)?;
            let previous = Arc::clone(&state.blocking_read().current);
            fs::rename(root.join("src/Parser.rs"), root.join("src/parser.rs"))?;
            if whole {
                validation.observe_whole_workspace()?;
            } else {
                validation.observe_paths([
                    ProjectPath::new("src/Parser.rs")?,
                    ProjectPath::new("src/parser.rs")?,
                ])?;
            }
            let mut request = validation.take_pending();
            request.previous = Some(previous);
            let limits = WorkspaceIndexLimits::default();
            let WorkspaceCandidate::Stable { published, .. } =
                build_workspace_candidate(root, limits, &request)?
            else {
                return Err("fixture configuration must remain stable".into());
            };
            let cold = stable_candidate(root, request.epoch)?;
            assert_eq!(declarations_named(&published, "parser")?, 1, "{whole}");
            assert_eq!(published_facts(&published)?, published_facts(&cold)?);
            assert_eq!(published.visible_keys, cold.visible_keys, "{whole}");
        }
        Ok(())
    }

    /// Windows reports a directory's last-write time moving as `Modify(Any)` on the
    /// directory whenever an entry inside it is added or removed. A directory the
    /// publication holds files below is known one without a disk probe, so that report has
    /// no impact, and the file created in it is the rebuild's one change.
    #[test]
    fn a_directory_modified_beside_a_file_created_in_it_rebuilds_that_file_alone() -> TestResult {
        let directory = pinned_workspace()?;
        fs::create_dir_all(directory.path().join("src"))?;
        fs::write(directory.path().join("src/lib.rs"), "pub fn beacon() {}\n")?;
        let (validation, _invalidations) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let state = installed_state(directory.path(), &validation)?;
        let previous = Arc::clone(&state.blocking_read().current);
        let roots = super::WatchRoots::resolve(directory.path())?;
        let folder_modified = event_at(
            EventKind::Modify(ModifyKind::Any),
            &roots.canonical().join("src"),
        );
        assert_eq!(
            super::watch_event_impact(&roots, &validation, &folder_modified),
            super::WatchImpact::None,
            "a directory's own modify report names nothing to read"
        );

        fs::write(directory.path().join("src/fresh.rs"), "pub fn fresh() {}\n")?;
        let created = event_at(
            EventKind::Create(CreateKind::File),
            &roots.canonical().join("src/fresh.rs"),
        );
        super::report_watch_outcome(&roots, &validation, Ok(created));
        super::report_watch_outcome(&roots, &validation, Ok(folder_modified));
        let change_set = change_set_of(directory.path(), &validation, &previous);
        assert_eq!(
            changed_paths(&change_set),
            Some(vec!["src/fresh.rs".to_owned()]),
            "{change_set:?}"
        );
        Ok(())
    }

    /// A directory the publication holds nothing below reaches the rebuild as a path when
    /// its own modify report arrives, and reading a directory as a file fails. It holds no
    /// file, so it adds nothing to the change set: alone it changes nothing, and beside a
    /// file created in it the change names that file alone. The publication must retain
    /// that decision when it updates the complete visible set (issue #512).
    #[test]
    fn a_directory_modified_with_nothing_indexed_below_adds_nothing_to_the_change_set() -> TestResult
    {
        let directory = pinned_workspace()?;
        fs::create_dir_all(directory.path().join("src"))?;
        fs::write(directory.path().join("src/lib.rs"), "pub fn beacon() {}\n")?;
        fs::create_dir_all(directory.path().join("docs"))?;
        let (validation, _invalidations) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let state = installed_state(directory.path(), &validation)?;
        let previous = Arc::clone(&state.blocking_read().current);
        let roots = super::WatchRoots::resolve(directory.path())?;
        let folder = roots.canonical().join("docs");
        let folder_modified = event_at(EventKind::Modify(ModifyKind::Any), &folder);

        super::report_watch_outcome(&roots, &validation, Ok(folder_modified.clone()));
        let alone = change_set_of(directory.path(), &validation, &previous);
        assert_eq!(changed_paths(&alone), Some(Vec::new()), "{alone:?}");

        fs::write(folder.join("first.rs"), "pub fn first() {}\n")?;
        let created = event_at(
            EventKind::Create(CreateKind::File),
            &folder.join("first.rs"),
        );
        super::report_watch_outcome(&roots, &validation, Ok(created));
        super::report_watch_outcome(&roots, &validation, Ok(folder_modified));
        let mut request = validation.take_pending();
        request.previous = Some(previous);
        let configuration = ConfigurationState::accept(directory.path());
        let beside = request.change_set(directory.path(), &configuration);
        assert_eq!(
            changed_paths(&beside),
            Some(vec!["docs/first.rs".to_owned()]),
            "{beside:?}"
        );
        let limits = WorkspaceIndexLimits::default();
        let WorkspaceCandidate::Stable {
            published,
            change_set,
        } = build_workspace_candidate(directory.path(), limits, &request)?
        else {
            return Err("fixture configuration must remain stable".into());
        };
        assert_eq!(changed_paths(&change_set), changed_paths(&beside));
        let cold = stable_candidate(directory.path(), request.epoch)?;
        assert_eq!(
            published_facts(&published)?,
            published_facts(&cold)?,
            "directory and file observations must publish complete cold facts"
        );
        assert_eq!(published.visible_keys, cold.visible_keys);
        assert_eq!(published.visible_refused, cold.visible_refused);
        let mut published_map = published.workspace_map().clone();
        let cold_map = cold.workspace_map().clone();
        published_map.revision = cold_map.revision.clone();
        assert_eq!(published_map, cold_map);
        assert_eq!(
            published.visible_keys.get(&ProjectPath::new("docs")?),
            None,
            "a directory has no visible file state"
        );
        Ok(())
    }

    /// The fixture sets an explicit 60-byte file bound in addition to the text policy.
    const SKIP_TEXT: &str = "[search.text]\nlarge_files = \"skip\"\n";

    /// The catalog refuses one oversized file and one containing a NUL byte.
    const LEFT_OUT_FILES: [(&str, &[u8]); 2] = [
        (
            "oversized.rs",
            b"// oversized source past the sixty byte bound of this workspace\n",
        ),
        ("binary.rs", b"source\0bytes\n"),
    ];

    /// A publication over a workspace holding `lib.rs` and the left-out file `name`,
    /// under [`SKIP_TEXT`].
    fn left_out_publication(
        root: &std::path::Path,
        name: &str,
        bytes: &[u8],
    ) -> TestResult<Arc<PublishedWorkspace>> {
        fs::write(root.join("rift.toml"), SKIP_TEXT)?;
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        fs::write(root.join(name), bytes)?;
        let previous =
            candidate_with_limits(root, 0, WorkspaceIndexLimits::new(4, 60, 1 << 20, 32)?)?;
        let path = rift_core::ProjectPath::new(name)?;
        assert!(
            previous.reads.file_key(&path).is_none()
                && previous.reads.file_warning(&path).is_some(),
            "{name} is left out with a warning and no file key"
        );
        Ok(previous)
    }

    /// The candidate one rebuild naming `path` builds over `previous`, with its change set.
    fn rebuilt_naming(
        root: &std::path::Path,
        previous: &Arc<PublishedWorkspace>,
        path: &rift_core::ProjectPath,
    ) -> TestResult<(Arc<PublishedWorkspace>, ChangeSet)> {
        let request = RebuildRequest {
            epoch: previous.epoch + 1,
            work: super::PendingWork::naming([path.clone()]),
            previous: Some(Arc::clone(previous)),
            cancellation: CancellationToken::new(),
            observation: None,
        };
        match build_workspace_candidate(root, previous.reads.workspace_limits(), &request)? {
            WorkspaceCandidate::Stable {
                published,
                change_set,
            } => Ok((published, change_set)),
            WorkspaceCandidate::NeedsWhole { .. }
            | WorkspaceCandidate::ConfigurationChanged
            | WorkspaceCandidate::Superseded => {
                Err("fixture configuration must remain stable".into())
            }
        }
    }

    #[test]
    fn visible_keys_track_unclassified_add_change_and_delete() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("rift.toml"), SKIP_TEXT)?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let path = rift_core::ProjectPath::new("opaque.unknown")?;
        let previous = stable_candidate(directory.path(), 0)?;
        assert_eq!(previous.file_record(&path), None);

        let first = b"unclassified one\n";
        fs::write(directory.path().join(path.as_str()), first)?;
        let (added, added_changes) = rebuilt_naming(directory.path(), &previous, &path)?;
        assert!(
            added.file_record(&path).is_some(),
            "publication records the new file"
        );
        assert!(matches!(added_changes, ChangeSet::Incremental(changes) if changes.len() == 1));

        let second = b"unclassified two\n";
        fs::write(directory.path().join(path.as_str()), second)?;
        let (modified, change_set) = rebuilt_naming(directory.path(), &added, &path)?;
        assert!(
            modified.file_record(&path).is_some()
                && modified.file_record(&path) != added.file_record(&path),
            "publication replaces the file's record"
        );
        assert!(matches!(change_set, ChangeSet::Incremental(changes) if changes.len() == 1));

        fs::remove_file(directory.path().join(path.as_str()))?;
        let (removed, change_set) = rebuilt_naming(directory.path(), &modified, &path)?;
        assert_eq!(removed.file_record(&path), None);
        assert!(matches!(change_set, ChangeSet::Incremental(changes) if changes.len() == 1));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn executable_only_observation_advances_workspace_state() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;
        for tracked in [false, true] {
            let directory = tempfile::tempdir()?;
            let root = directory.path();
            let path = ProjectPath::new("lib.rs")?;
            let absolute = root.join(path.as_str());
            let bytes = b"pub fn beacon() {}\n";
            fs::write(&absolute, bytes)?;
            fs::set_permissions(&absolute, fs::Permissions::from_mode(0o644))?;
            if tracked {
                rift_history::fixture::init(root);
                rift_history::fixture::commit_all(root, "track non-executable source");
            }
            let before = stable_candidate(root, 0)?;

            fs::set_permissions(&absolute, fs::Permissions::from_mode(0o755))?;
            let (after, changes) = rebuilt_naming(root, &before, &path)?;
            assert_eq!(changed_paths(&changes), Some(vec!["lib.rs".to_owned()]));
            assert_ne!(before.revision, after.revision);
            assert_ne!(before.reads.file_key(&path), after.reads.file_key(&path));
            let captured = rift_core::FileKey::captured(
                &absolute.canonicalize()?,
                rift_core::FileIdentity::Stat(rift_core::FileStat::of(&fs::metadata(&absolute)?)),
            );
            assert_eq!(after.reads.file_key(&path), Some(&captured));
            for published in [&before, &after] {
                assert_eq!(
                    published
                        .reads
                        .workspace_index()
                        .text_files()
                        .find(|file| file.path() == &path)
                        .map(rift_index::TextSourceFile::content),
                    Some("pub fn beacon() {}\n")
                );
            }
            assert_ne!(
                after.reads.file_state(&path),
                before.reads.file_state(&path),
                "the executable bit moves the file's state key"
            );
        }
        Ok(())
    }

    /// The keys of every visible file `published` holds no index record for, read
    /// fresh from the disk.
    fn unheld_states(
        published: &PublishedWorkspace,
    ) -> TestResult<rift_index::WorkspaceFileKeys<rift_core::FileState>> {
        let policy = published
            .source_policy
            .as_deref()
            .ok_or("complete source policy")?;
        Ok(rift_index::WorkspaceFileKeys::new(
            policy
                .visible_file_states_cancellable(&|| false)?
                .iter()
                .filter(|(path, _)| published.reads.file_state(path).is_none())
                .map(|(path, file_key)| (path.clone(), file_key)),
        ))
    }

    #[test]
    fn complete_visible_catalog_matches_live_capture_for_unindexed_files() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::write(
            root.join("rift.toml"),
            "[languages.rust]\nenabled = false\n\n[search.text]\ninclude = [\"**/*.txt\"]\n",
        )?;
        let entries: [(&str, &[u8]); 4] = [
            ("disabled.rs", b"pub fn disabled() {}\n"),
            ("binary.bin", b"source\0bytes"),
            ("invalid.bin", &[0xff, 0xfe]),
            ("opaque.unknown", b"unclassified bytes"),
        ];
        for (name, bytes) in entries {
            fs::write(root.join(name), bytes)?;
        }
        let mut previous = stable_candidate(root, 0)?;
        assert_eq!(previous.visible_keys.as_ref(), &unheld_states(&previous)?);
        for (name, _) in entries {
            let path = ProjectPath::new(name)?;
            assert_eq!(previous.reads.file_key(&path), None, "{name} is unindexed");
            assert!(previous.visible_keys.get(&path).is_some());
            fs::write(root.join(name), b"changed raw bytes\0")?;
            let (next, _) = rebuilt_naming(root, &previous, &path)?;
            assert_eq!(next.visible_keys.as_ref(), &unheld_states(&next)?);
            assert!(previous.visible_keys.get(&path).is_some());
            previous = next;
        }
        Ok(())
    }

    /// A file that appears after a build read its files is not recorded as one the index
    /// leaves alone, so the observation that names it reads it. One the index does leave
    /// alone, here for the `[search.text]` patterns, is recorded.
    #[test]
    fn a_file_that_appears_after_the_build_is_read_by_the_next_one() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::write(
            root.join("rift.toml"),
            "[search.text]\ninclude = [\"**/*.txt\"]\n",
        )?;
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        let built = stable_candidate(root, 0)?;
        fs::write(root.join("late.rs"), "pub fn late() {}\n")?;
        fs::write(root.join("opaque.unknown"), "unclassified\n")?;
        let late = ProjectPath::new("late.rs")?;
        let opaque = ProjectPath::new("opaque.unknown")?;
        let policy = built.source_policy.as_deref().ok_or("a source policy")?;
        let named = BTreeSet::from([late.clone(), opaque.clone()]);
        for keyed in [
            super::complete_visible_keys(root, &built.reads, policy)?,
            built.update_visible_keys(root, &built.reads, &named)?,
        ] {
            assert!(keyed.file_keys.get(&late).is_none());
            assert!(keyed.file_keys.get(&opaque).is_some());
        }

        // The rebuild that took in another path of the same moment leaves the file to the next.
        let (published, _) = rebuilt_naming(root, &built, &opaque)?;
        let (published, changes) = rebuilt_naming(root, &published, &late)?;
        assert_eq!(changed_paths(&changes), Some(vec!["late.rs".to_owned()]));
        let index = published.reads.workspace_index();
        assert!(!index.symbols("late")?.is_empty());
        Ok(())
    }

    /// A file two language entries match refuses the index while it is there. Once it is gone,
    /// a rebuild that names it beside an edited file takes the edit in.
    #[test]
    fn a_gone_file_two_languages_match_stops_no_rebuild() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::write(
            root.join("rift.toml"),
            "[languages.rust]\ninclude = [\"**/*.rs\", \"**/*.both\"]\n\
             [languages.python]\ninclude = [\"**/*.py\", \"**/clash.*\"]\n",
        )?;
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        let built = stable_candidate(root, 0)?;
        let clash = ProjectPath::new("clash.both")?;
        let policy = built.source_policy.as_deref().ok_or("a source policy")?;
        assert!(
            policy.selects(&clash).is_err(),
            "two entries match the path"
        );
        fs::write(root.join("lib.rs"), "pub fn lantern() {}\n")?;
        let request = RebuildRequest {
            epoch: 1,
            work: super::PendingWork::naming([clash, ProjectPath::new("lib.rs")?]),
            previous: Some(built),
            cancellation: CancellationToken::new(),
            observation: None,
        };
        let WorkspaceCandidate::Stable { published, .. } =
            build_workspace_candidate(root, WorkspaceIndexLimits::default(), &request)?
        else {
            return Err("fixture configuration must remain stable".into());
        };
        let index = published.reads.workspace_index();
        assert!(!index.symbols("lantern")?.is_empty());
        Ok(())
    }

    #[test]
    fn complete_visible_catalog_replaces_visibility_with_configuration() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        fs::write(root.join("notes.txt"), "visible bytes\n")?;
        fs::write(root.join("rift.toml"), "")?;
        let original = stable_candidate(root, 0)?;
        let notes = ProjectPath::new("notes.txt")?;
        assert!(original.file_record(&notes).is_some());

        fs::write(
            root.join("rift.toml"),
            "[source]\nexclude = [\"notes.txt\"]\n",
        )?;
        let excluded = stable_candidate(root, 1)?;
        assert_eq!(excluded.file_record(&notes), None);
        let policy = excluded
            .source_policy
            .as_deref()
            .ok_or("complete source policy")?;
        let unheld = rift_index::WorkspaceFileKeys::new(
            policy
                .visible_file_states_cancellable(&|| false)?
                .iter()
                .filter(|(path, _)| excluded.reads.file_state(path).is_none())
                .map(|(path, file_key)| (path.clone(), file_key)),
        );
        assert_eq!(excluded.visible_keys.as_ref(), &unheld);
        assert!(
            original.file_record(&notes).is_some(),
            "earlier publication retains its catalog"
        );
        Ok(())
    }

    /// A file left out before its bytes were held has no file key, and a deleted path
    /// has none either. The warning the publication records tells them apart, so the
    /// rebuild that observes the deletion removes the path and its warning with it.
    #[test]
    fn a_deleted_left_out_file_leaves_no_warning_behind() -> TestResult {
        for (name, bytes) in LEFT_OUT_FILES {
            let directory = pinned_workspace()?;
            let previous = left_out_publication(directory.path(), name, bytes)?;
            let path = rift_core::ProjectPath::new(name)?;
            fs::remove_file(directory.path().join(name))?;
            let (published, change_set) = rebuilt_naming(directory.path(), &previous, &path)?;

            assert_eq!(
                changed_paths(&change_set),
                Some(vec![name.to_owned()]),
                "{name}: the deletion is a change"
            );
            assert_eq!(
                published.reads.file_warning(&path),
                None,
                "{name}: the deleted file's warning leaves the index"
            );
        }
        Ok(())
    }

    /// A left-out file written again with the same bytes is still on disk and still left
    /// out, so it keeps its warning. Captured file states compare binary files; oversized
    /// files compare their refusal. Neither unchanged file requires an index rebuild.
    #[test]
    fn a_left_out_file_written_with_the_same_bytes_keeps_its_warning() -> TestResult {
        for (name, bytes) in LEFT_OUT_FILES {
            let directory = pinned_workspace()?;
            let previous = left_out_publication(directory.path(), name, bytes)?;
            let path = rift_core::ProjectPath::new(name)?;
            fs::write(directory.path().join(name), bytes)?;
            let (published, change_set) = rebuilt_naming(directory.path(), &previous, &path)?;

            let expected = previous.reads.file_warning(&path).cloned();
            assert_eq!(
                published.reads.file_warning(&path).cloned(),
                expected,
                "{name}: the warning stays"
            );
            // A file past the bound reads as the same warning. A binary file holds no bytes
            // to compare and is keyed by its stat, so its rewrite is read again and
            // publishes the same tree under the same revision.
            if name == "oversized.rs" {
                assert_eq!(changed_paths(&change_set), Some(Vec::new()), "{name}");
                assert!(Arc::ptr_eq(&published.reads, &previous.reads));
            }
            assert_eq!(published.revision, previous.revision, "{name}");
        }
        Ok(())
    }

    /// A path observed before a publication held files below it can name a directory that
    /// has left the disk since. Reading the path finds nothing, so the change set reads the
    /// whole workspace instead of keeping the files the publication holds below it.
    #[test]
    fn a_change_set_naming_a_directory_gone_from_the_disk_reads_whole() -> TestResult {
        let directory = pinned_workspace()?;
        fs::create_dir_all(directory.path().join("pkg"))?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        fs::write(
            directory.path().join("pkg/mod.rs"),
            "pub fn departed() {}\n",
        )?;
        let previous = stable_candidate(directory.path(), 0)?;
        fs::remove_dir_all(directory.path().join("pkg"))?;
        let request = RebuildRequest {
            epoch: 1,
            work: super::PendingWork::naming([rift_core::ProjectPath::new("pkg")?]),
            previous: Some(previous),
            cancellation: CancellationToken::new(),
            observation: None,
        };
        let configuration = ConfigurationState::accept(directory.path());
        assert_eq!(
            request.change_set(directory.path(), &configuration),
            ChangeSet::Full
        );
        Ok(())
    }

    /// A closed folder costs its own files alone, and keeps its warning while it stays
    /// closed. Its files report no event of their own once it opens, so the folder's event
    /// reads them, whether the folder could not be listed or its files could not be read,
    /// and whether the rebuild names the files that moved or reads every file.
    #[cfg(unix)]
    #[test]
    fn a_closed_folder_is_left_out_until_it_opens() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;

        for (mode, others) in [(0o000, 0), (0o000, 8), (0o444, 0), (0o444, 8)] {
            let case = format!("{mode:o} beside {others}");
            let directory = pinned_workspace()?;
            let root = directory.path();
            let folder = root.join("pkg");
            let path = rift_core::ProjectPath::new("pkg")?;
            fs::create_dir_all(&folder)?;
            fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
            fs::write(folder.join("mod.rs"), "pub fn returned() {}\n")?;
            for other in 0..others {
                fs::write(root.join(format!("other{other}.rs")), "pub fn other() {}\n")?;
            }
            fs::set_permissions(&folder, fs::Permissions::from_mode(mode))?;
            let built = (|| -> TestResult<_> {
                let closed = stable_candidate(root, 0)?;
                fs::write(root.join("late.rs"), "pub fn late() {}\n")?;
                let whole = RebuildRequest {
                    previous: Some(Arc::clone(&closed)),
                    ..RebuildRequest::initial(1)
                };
                match build_workspace_candidate(root, WorkspaceIndexLimits::default(), &whole)? {
                    WorkspaceCandidate::Stable { published, .. } => Ok((closed, published)),
                    WorkspaceCandidate::NeedsWhole { .. }
                    | WorkspaceCandidate::ConfigurationChanged
                    | WorkspaceCandidate::Superseded => Err("the fixture stays as it is".into()),
                }
            })();
            fs::set_permissions(&folder, fs::Permissions::from_mode(0o755))?;
            let (closed, edited) = built?;
            for published in [&closed, &edited] {
                assert_eq!(declarations_named(published, "beacon")?, 1, "{case}");
                assert_eq!(declarations_named(published, "returned")?, 0, "{case}");
                assert!(published.reads.denied_at_or_below(&path), "{case}");
            }
            assert_eq!(declarations_named(&edited, "late")?, 1, "{case}");

            let request = RebuildRequest {
                epoch: 2,
                work: super::PendingWork::naming([path.clone()]),
                previous: Some(Arc::clone(&edited)),
                cancellation: CancellationToken::new(),
                observation: None,
            };
            let configuration = ConfigurationState::accept(root);
            assert_eq!(
                request.change_set(root, &configuration),
                ChangeSet::Full,
                "{case}"
            );
            let (open, _) = rebuilt_naming(root, &edited, &path)?;
            assert_eq!(declarations_named(&open, "returned")?, 1, "{case}");
            assert!(!open.reads.denied_at_or_below(&path), "{case}");
        }
        Ok(())
    }

    /// A folder that opens is read at its own event: when the publication still holds another
    /// file of it, and when the policy includes files below it and no file of its name. Named
    /// while it is closed, it moves nothing.
    #[cfg(unix)]
    #[test]
    fn a_folder_that_opens_is_read_at_its_event() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;

        for (source, held) in [("", true), ("include = [\"src/**/*.rs\"]\n", false)] {
            let directory = pinned_workspace()?;
            let configuration = directory.path().join("rift.toml");
            let pinned = fs::read_to_string(&configuration)?;
            fs::write(&configuration, format!("{pinned}{source}"))?;
            let root = directory.path().canonicalize()?;
            let folder = root.join("src/pkg");
            let path = rift_core::ProjectPath::new("src/pkg")?;
            let edited = rift_core::ProjectPath::new("src/pkg/edited.rs")?;
            fs::create_dir_all(&folder)?;
            fs::write(root.join("src/lib.rs"), "pub fn beacon() {}\n")?;
            fs::write(folder.join("edited.rs"), "pub fn edited() {}\n")?;
            fs::write(folder.join("other.rs"), "pub fn other() {}\n")?;
            let (validation, _invalidations) =
                IndexValidation::new(WorkspaceIndexLimits::default().files_max());
            let before = stable_candidate(&root, 0)?;
            fs::set_permissions(&folder, fs::Permissions::from_mode(0o000))?;
            let closed = (|| -> TestResult<_> {
                let closed = if held {
                    rebuilt_naming(&root, &before, &edited)?.0
                } else {
                    stable_candidate(&root, 0)?
                };
                let (_, unmoved) = rebuilt_naming(&root, &closed, &path)?;
                Ok((closed, unmoved))
            })();
            fs::set_permissions(&folder, fs::Permissions::from_mode(0o755))?;
            let (closed, unmoved) = closed?;
            assert_eq!(declarations_named(&closed, "edited")?, 0, "{source}");
            assert_eq!(
                declarations_named(&closed, "other")?,
                usize::from(held),
                "{source}"
            );
            assert!(matches!(unmoved, ChangeSet::Incremental(_)), "{unmoved:?}");

            validation.install_publication(&closed);
            let opened = event_at(
                EventKind::Modify(ModifyKind::Metadata(notify::event::MetadataKind::Any)),
                &folder,
            );
            assert_eq!(
                super::watch_event_impact(
                    &super::WatchRoots::resolve(&root)?,
                    &validation,
                    &opened
                ),
                super::WatchImpact::Paths(vec![path.clone()]),
                "{source}"
            );
            let (open, _) = rebuilt_naming(&root, &closed, &path)?;
            for name in ["beacon", "edited", "other"] {
                assert_eq!(declarations_named(&open, name)?, 1, "{source}: {name}");
            }
            assert!(!open.reads.denied_at_or_below(&path), "{source}");
        }
        Ok(())
    }

    /// An event that names a folder as it closes records the folder as left out.
    #[cfg(unix)]
    #[test]
    fn a_folder_named_as_it_closes_is_left_out_with_a_warning() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = pinned_workspace()?;
        let folder = directory.path().join("pkg");
        let path = rift_core::ProjectPath::new("pkg")?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let previous = stable_candidate(directory.path(), 0)?;
        fs::create_dir_all(&folder)?;
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o000))?;
        let rebuilt = rebuilt_naming(directory.path(), &previous, &path);
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o755))?;
        let (closed, _) = rebuilt?;
        assert_eq!(declarations_named(&closed, "beacon")?, 1);
        assert!(closed.reads.denied_at_or_below(&path));
        Ok(())
    }

    /// One way a source stops being one, and the way back.
    pub(crate) struct ClosedSource {
        pub(crate) case: &'static str,
        pub(crate) close: fn(&std::path::Path) -> std::io::Result<()>,
        pub(crate) open: fn(&std::path::Path) -> std::io::Result<()>,
    }

    impl ClosedSource {
        /// Whether the index leaves out the file at `path` now. A process that needs no
        /// permission, such as one of the root user, reads a file whose mode is closed.
        pub(crate) fn leaves_out(&self, path: &std::path::Path) -> bool {
            let read = fs::read_to_string(path);
            let left_out = read.map_or(true, |text| text.contains('\0'));
            if !left_out {
                eprintln!("skipped: this process reads {}", self.case);
            }
            left_out
        }
    }

    /// The declaration every file of [`closed_sources`] holds while it is a source.
    pub(crate) const LATECOMER: &str = "pub fn latecomer() {}\n";

    /// The ways a source below a folder of its own is left out of the index.
    pub(crate) fn closed_sources() -> Vec<ClosedSource> {
        let contents = [
            ClosedSource {
                case: "a binary file",
                close: |path| fs::write(path, "pub fn latecomer() {}\0"),
                open: |path| fs::write(path, LATECOMER),
            },
            ClosedSource {
                case: "a file that is not UTF-8",
                close: |path| fs::write(path, [0xff, 0xfe]),
                open: |path| fs::write(path, LATECOMER),
            },
        ];
        #[cfg(unix)]
        let modes = {
            use std::os::unix::fs::PermissionsExt as _;

            [
                ClosedSource {
                    case: "an unreadable file",
                    close: |path| fs::set_permissions(path, fs::Permissions::from_mode(0o000)),
                    open: |path| fs::set_permissions(path, fs::Permissions::from_mode(0o644)),
                },
                ClosedSource {
                    case: "a file in a closed folder",
                    close: |path| {
                        let folder = path.parent().expect("the file lies in a folder");
                        fs::set_permissions(folder, fs::Permissions::from_mode(0o000))
                    },
                    open: |path| {
                        let folder = path.parent().expect("the file lies in a folder");
                        fs::set_permissions(folder, fs::Permissions::from_mode(0o755))
                    },
                },
            ]
        };
        #[cfg(not(unix))]
        let modes: [ClosedSource; 0] = [];
        contents.into_iter().chain(modes).collect()
    }

    /// Writes `pkg/late.rs` beside enough files that a comparison of the workspace names the
    /// one that moved, and answers its absolute path.
    pub(crate) fn write_latecomer(root: &std::path::Path) -> std::io::Result<std::path::PathBuf> {
        for name in ["beacon", "birch", "cedar", "maple", "willow"] {
            fs::write(
                root.join(format!("{name}.rs")),
                format!("pub fn {name}() {{}}\n"),
            )?;
        }
        fs::create_dir(root.join("pkg"))?;
        let path = root.join("pkg/late.rs");
        fs::write(&path, LATECOMER)?;
        Ok(path)
    }

    /// Compares the whole workspace with `published` three times, each time with what the
    /// comparison before it left. The first may name files; the others find nothing to do.
    fn compared_until_settled(
        root: &std::path::Path,
        published: &Arc<PublishedWorkspace>,
        case: &str,
    ) -> TestResult<Arc<PublishedWorkspace>> {
        let mut current = Arc::clone(published);
        for round in 0..3 {
            let request = RebuildRequest {
                previous: Some(Arc::clone(&current)),
                ..RebuildRequest::initial(current.epoch + 1)
            };
            let candidate =
                build_workspace_candidate(root, WorkspaceIndexLimits::default(), &request)?;
            let WorkspaceCandidate::Stable {
                published,
                change_set,
            } = candidate
            else {
                return Err(format!("{case}: the fixture stays as it is").into());
            };
            assert!(
                matches!(change_set, ChangeSet::Incremental(_)),
                "{case}, round {round}: {change_set:?}"
            );
            assert!(
                round == 0 || change_set.is_empty(),
                "{case}, round {round}: {change_set:?}"
            );
            current = published;
        }
        Ok(current)
    }

    /// A file turns into a source after the build read it and before the build records its
    /// stat. The publication holds no such file under the stat it has on disk, so its event
    /// moves nothing, and the comparison of the workspace names it.
    #[test]
    fn a_source_that_opens_under_its_build_is_named_by_the_next_comparison() -> TestResult {
        let path = rift_core::ProjectPath::new("pkg/late.rs")?;
        for source in closed_sources() {
            let case = source.case;
            let directory = pinned_workspace()?;
            let root = directory.path().canonicalize()?;
            let file = write_latecomer(&root)?;
            let held = stable_candidate(&root, 0)?;
            let (opened, open) = (file.clone(), source.open);
            rift_index::on_catalog_read(
                &file,
                Box::new(move || open(&opened).expect("the source opens under the read")),
            );
            (source.close)(&file)?;
            if !source.leaves_out(&file) {
                (source.open)(&file)?;
                continue;
            }
            let (behind, _) = rebuilt_naming(&root, &held, &path)?;
            assert_eq!(fs::read_to_string(&file)?, LATECOMER, "{case}");
            assert_eq!(declarations_named(&behind, "latecomer")?, 0, "{case}");
            let (_, event) = rebuilt_naming(&root, &behind, &path)?;
            assert!(event.is_empty(), "{case}: {event:?}");

            let settled = compared_until_settled(&root, &behind, case)?;
            assert_eq!(declarations_named(&settled, "latecomer")?, 1, "{case}");
        }
        Ok(())
    }

    /// The other way round: the build read a source that is none any more as the build ends.
    /// The next comparison leaves it out.
    #[test]
    fn a_source_that_closes_under_its_build_is_left_out_by_the_next_comparison() -> TestResult {
        let path = rift_core::ProjectPath::new("pkg/late.rs")?;
        for source in closed_sources() {
            let case = source.case;
            let directory = pinned_workspace()?;
            let root = directory.path().canonicalize()?;
            let file = write_latecomer(&root)?;
            let held = stable_candidate(&root, 0)?;
            fs::write(&file, format!("{LATECOMER}pub fn follower() {{}}\n"))?;
            let (closed, close) = (file.clone(), source.close);
            rift_index::on_catalog_read(
                &file,
                Box::new(move || close(&closed).expect("the source closes under the read")),
            );
            let built = rebuilt_naming(&root, &held, &path);
            let compared = built.and_then(|(ahead, _)| {
                let settled = source
                    .leaves_out(&file)
                    .then(|| compared_until_settled(&root, &ahead, case))
                    .transpose()?;
                Ok((ahead, settled))
            });
            (source.open)(&file)?;
            let (ahead, settled) = compared?;
            assert_eq!(declarations_named(&ahead, "follower")?, 1, "{case}");
            if let Some(settled) = settled {
                assert_eq!(declarations_named(&settled, "follower")?, 0, "{case}");
                assert_eq!(declarations_named(&settled, "beacon")?, 1, "{case}");
            }
        }
        Ok(())
    }

    /// A file that stays left out is no difference to rebuild for, however often the
    /// workspace is compared.
    #[test]
    fn a_source_that_stays_closed_is_not_named_again() -> TestResult {
        let path = rift_core::ProjectPath::new("pkg/late.rs")?;
        for source in closed_sources() {
            let case = source.case;
            let directory = pinned_workspace()?;
            let root = directory.path().canonicalize()?;
            let file = write_latecomer(&root)?;
            let held = stable_candidate(&root, 0)?;
            (source.close)(&file)?;
            let settled = source
                .leaves_out(&file)
                .then(|| {
                    let (closed, _) = rebuilt_naming(&root, &held, &path)?;
                    compared_until_settled(&root, &closed, case)
                })
                .transpose();
            (source.open)(&file)?;
            if let Some(settled) = settled? {
                assert_eq!(declarations_named(&settled, "latecomer")?, 0, "{case}");
            }
        }
        Ok(())
    }

    #[test]
    fn steady_rewrites_share_the_pending_path_bound() -> TestResult {
        let (validation, _events) = IndexValidation::new(1);
        let observe = |name| {
            let path = ProjectPath::new(name)?;
            validation.observe_named_paths([path.clone()], true, std::iter::once(path))
        };
        observe("a.rs")?;
        let first = validation.take_pending();
        observe("b.rs")?;
        validation.restore_pending(first.work);
        observe("c.rs")?;
        let pending = validation.take_pending();
        assert!(pending.work.covers_whole_workspace());
        assert!(pending.work.rewritten.len() <= 1, "{:?}", pending.work);
        assert!(pending.work.rewritten.is_subset(&pending.work.paths));
        Ok(())
    }

    #[test]
    fn retained_paths_past_the_workspace_file_bound_become_a_whole_rebuild() -> TestResult {
        const PATHS_MAX: usize = 2;
        let (validation, mut invalidations) = IndexValidation::new(PATHS_MAX);
        validation.observe_paths([
            rift_core::ProjectPath::new("a.rs")?,
            rift_core::ProjectPath::new("b.rs")?,
        ])?;
        let held = validation.take_pending();
        assert!(
            !held.work.covers_whole_workspace(),
            "paths within the bound are retained as themselves"
        );
        validation.restore_pending(held.work);
        validation.observe_paths([rift_core::ProjectPath::new("c.rs")?])?;

        let escalated = validation.take_pending();
        assert!(
            escalated.work.covers_whole_workspace(),
            "retaining more paths than the workspace may hold files reads everything instead"
        );
        assert_eq!(invalidations.try_recv(), Ok(()));
        Ok(())
    }

    #[test]
    fn an_attempt_refused_by_a_failed_watch_returns_its_paths_to_the_next_rebuild() -> TestResult {
        let directory = pinned_workspace()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let (validation, _receiver) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let candidate = stable_candidate(directory.path(), 0)?;
        let state = RwLock::new(IndexState {
            current: candidate,
            failure: None,
        });
        validation.observe_paths([rift_core::ProjectPath::new("lib.rs")?])?;
        let request = validation.take_pending();

        // The watch failed, so this attempt captures nothing and owes its paths back.
        validation.observe_paths([rift_core::ProjectPath::new("other.rs")?])?;
        validation.watch_failed.store(true, Ordering::Release);
        let refused = super::capture_rebuild_with(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &state,
            &validation,
            request,
            super::workspace_capture(),
        );
        assert!(refused.is_err(), "a failed watch refuses the rebuild");

        let next = validation.take_pending();
        let paths: Vec<&str> = next
            .work
            .paths()
            .map(rift_core::ProjectPath::as_str)
            .collect();
        assert_eq!(
            paths,
            vec!["lib.rs", "other.rs"],
            "the refused attempt's paths return beside what landed while it ran"
        );
        Ok(())
    }

    /// One span closes for each stage of a one-path rebuild, so the record of a rebuild says
    /// where its time went. A stage that derives facts of files covers the edited one alone.
    /// The semantics stage closes twice: it derives the edited file, then resolves its edges
    /// over the tree.
    #[test]
    fn a_one_path_rebuild_closes_one_span_for_each_stage() -> TestResult {
        let directory = pinned_workspace()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        fs::write(directory.path().join("other.rs"), "pub fn harbor() {}\n")?;
        let (validation, _receiver) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let state = RwLock::new(IndexState {
            current: stable_candidate(directory.path(), 0)?,
            failure: None,
        });
        fs::write(directory.path().join("lib.rs"), "pub fn lantern() {}\n")?;
        validation.observe_paths([rift_core::ProjectPath::new("lib.rs")?])?;
        let request = validation.take_pending();
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let outcome = super::capture_rebuild_with(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &state,
            &validation,
            request,
            super::workspace_capture(),
        )?;
        drop(recorder);
        assert!(matches!(outcome, super::CapturedRebuild::Candidate { .. }));
        let records = drain.queued_records();
        for (stage, field, covered) in [
            ("index.semantics", "files", "1 2"),
            ("documentation.declarations", "files", "1"),
            ("documentation.collect", "sources", "1"),
            ("index.visible_keys", "paths", "1"),
            ("index.lexical_write", "paths", "1"),
        ] {
            let closed = records
                .iter()
                .filter(|record| record.message() == stage)
                .map(|record| serde_json::from_str::<serde_json::Value>(record.fields()))
                .collect::<Result<Vec<_>, _>>()?;
            let closed = closed
                .iter()
                .filter(|fields| fields["span"] == "closed")
                .filter_map(|fields| fields[field].as_str())
                .collect::<Vec<_>>();
            assert_eq!(closed.join(" "), covered, "{stage}");
        }
        // The map builds on its first read, outside the rebuild.
        assert!(
            !records.iter().any(|record| record.message() == "index.map"),
            "a one-path rebuild records no index.map stage"
        );
        Ok(())
    }

    /// What the rebuild of an edited `lib.rs` below `root` owes the lexical index.
    fn write_of_an_edit(root: &std::path::Path) -> TestResult<super::LexicalWrite> {
        let limits = WorkspaceIndexLimits::default();
        let (validation, _receiver) = IndexValidation::new(limits.files_max());
        let state = RwLock::new(IndexState {
            current: stable_candidate(root, 0)?,
            failure: None,
        });
        fs::write(root.join("lib.rs"), "pub fn lantern() {}\n")?;
        validation.observe_paths([rift_core::ProjectPath::new("lib.rs")?])?;
        let request = validation.take_pending();
        let capture = super::workspace_capture();
        let outcome =
            super::capture_rebuild_with(root, limits, &state, &validation, request, capture)?;
        let super::CapturedRebuild::Candidate { write, .. } = outcome else {
            return Err("an edited file publishes a candidate".into());
        };
        Ok(write)
    }

    /// The lane derives the units of a repository generation when it writes them, so a
    /// rebuild derives none before it publishes.
    #[test]
    fn an_edit_in_a_repository_hands_the_lexical_lane_its_paths() -> TestResult {
        let edited = BTreeSet::from([rift_core::ProjectPath::new("lib.rs")?]);
        let sources = [
            ("lib.rs", "pub fn beacon() {}\n"),
            ("other.rs", "pub fn harbor() {}\n"),
        ];

        let repository = pinned_workspace()?;
        rift_history::fixture::init(repository.path());
        for (path, source) in sources {
            fs::write(repository.path().join(path), source)?;
        }
        rift_history::fixture::commit_all(repository.path(), "seed");
        let super::LexicalWrite::Paths(paths) = write_of_an_edit(repository.path())? else {
            return Err("a repository write names its paths alone".into());
        };
        assert_eq!(paths, edited);

        let folder = pinned_workspace()?;
        for (path, source) in sources {
            fs::write(folder.path().join(path), source)?;
        }
        let super::LexicalWrite::Change(change) = write_of_an_edit(folder.path())? else {
            return Err("a write outside a repository carries its units".into());
        };
        assert!(change.replaced().iter().eq(&edited));
        Ok(())
    }

    /// Every write makes searches wait, so a file that never stops changing must not owe
    /// one for each build that leaves it out again.
    #[test]
    fn a_file_left_out_again_owes_the_lexical_lane_no_write() -> TestResult {
        let limits = WorkspaceIndexLimits::default();
        let path = rift_core::ProjectPath::new("lib.rs")?;
        for repository in [true, false] {
            let directory = pinned_workspace()?;
            let root = directory.path();
            fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
            fs::write(root.join("other.rs"), "pub fn harbor() {}\n")?;
            if repository {
                rift_history::fixture::init(root);
                rift_history::fixture::commit_all(root, "seed");
            }
            let (validation, _receiver) = IndexValidation::new(limits.files_max());
            let state = RwLock::new(IndexState {
                current: stable_candidate(root, 0)?,
                failure: None,
            });
            let mut owed = Vec::new();
            for round in 0..3 {
                fs::write(
                    root.join("lib.rs"),
                    format!("pub fn beacon_{round}() {{}}\n"),
                )?;
                validation.observe_named_paths(
                    [path.clone()],
                    true,
                    std::iter::once(path.clone()),
                )?;
                let request = validation.take_pending();
                let capture = super::workspace_capture();
                let outcome = super::capture_rebuild_with(
                    root,
                    limits,
                    &state,
                    &validation,
                    request,
                    capture,
                )?;
                let super::CapturedRebuild::Candidate {
                    published, write, ..
                } = outcome
                else {
                    return Err("a file left out publishes a candidate".into());
                };
                assert!(published.reads.file_warning(&path).is_some());
                owed.push(!write.is_empty());
                state.blocking_write().current = published;
            }
            assert_eq!(owed, [true, false, false], "repository: {repository}");
        }
        Ok(())
    }

    /// Issue #623: an unchanged full observation validates bytes without rebuilding facts.
    #[test]
    fn an_unchanged_whole_observation_shares_complete_published_facts() -> TestResult {
        let directory = pinned_workspace()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        fs::write(
            directory.path().join("opaque.unknown"),
            "unclassified bytes",
        )?;
        let previous = stable_candidate(directory.path(), 0)?;
        let (validation, _receiver) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let state = RwLock::new(IndexState {
            current: Arc::clone(&previous),
            failure: None,
        });
        validation.observe_whole_workspace()?;
        let request = validation.take_pending();
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let outcome = super::capture_rebuild_with(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &state,
            &validation,
            request,
            super::workspace_capture(),
        )?;
        drop(recorder);
        let super::CapturedRebuild::Unchanged { published, .. } = outcome else {
            return Err("an unchanged full capture must retain the publication".into());
        };
        assert!(Arc::ptr_eq(&published.reads, &previous.reads));
        assert_eq!(published.visible_keys, previous.visible_keys);
        assert_eq!(published_facts(&published)?, published_facts(&previous)?);
        let records = drain.queued_records();
        for stage in [
            "index.semantics",
            "documentation.collect",
            "index.lexical_write",
        ] {
            assert!(
                !records.iter().any(|record| record.message() == stage),
                "unchanged full capture must not run {stage}"
            );
        }
        Ok(())
    }

    /// The `[source]` and `[dependencies]` tables move the files whose inclusion they decide,
    /// and every other file keeps its parse. Taking the rule back brings its file back.
    #[test]
    fn an_edited_inclusion_rule_moves_the_files_it_decides_alone() -> TestResult {
        let excluded = "[source]\nexclude = [\"beacon.rs\"]\n";
        let dependencies = "[dependencies]\nresolution = \"static\"\n";
        for (file, before, after, moves) in [
            ("rift.toml", "", excluded, true),
            ("rift.toml", "", dependencies, false),
        ] {
            let directory = tempfile::tempdir()?;
            fs::create_dir(directory.path().join(".git"))?;
            for name in ["beacon", "maple", "cedar", "birch", "alder"] {
                let source = format!("pub fn {name}() {{}}\n");
                fs::write(directory.path().join(format!("{name}.rs")), source)?;
            }
            fs::write(directory.path().join(file), before)?;
            let first = stable_candidate(directory.path(), 0)?;
            let mut previous = Arc::clone(&first);
            for (epoch, (text, held)) in (1..).zip([(after, !moves), (before, true)]) {
                fs::write(directory.path().join(file), text)?;
                let request = RebuildRequest {
                    previous: Some(Arc::clone(&previous)),
                    ..RebuildRequest::initial(epoch)
                };
                let WorkspaceCandidate::Stable {
                    published,
                    change_set,
                } = build_workspace_candidate(
                    directory.path(),
                    WorkspaceIndexLimits::default(),
                    &request,
                )?
                else {
                    return Err("an edited rule must publish".into());
                };
                assert!(
                    matches!(change_set, ChangeSet::Incremental(_)),
                    "{file}: {text}"
                );
                let index = published.reads.workspace_index();
                assert_eq!(!index.symbols("beacon")?.is_empty(), held, "{file}: {text}");
                assert!(index.sources_shared_with(first.reads.workspace_index()) >= 4);
                let policy = published.source_policy.as_deref().ok_or("a policy")?;
                assert_eq!(policy.visible(&directory.path().join("beacon.rs")), held);
                previous = published;
            }
        }
        Ok(())
    }

    /// A path a build manifest names can appear and go while no indexed file moves: an ignored
    /// output, or an empty import root. The whole capture it asks for observes it, and the one
    /// after that finds nothing moved.
    #[test]
    fn a_build_path_that_appears_alone_is_observed_by_the_next_whole_capture() -> TestResult {
        let npm = r#"{"name":"beacon","version":"1.0.0","main":"dist/index.js"}"#;
        let pdm = "[build-system]\nrequires=['pdm-backend']\nbuild-backend='pdm.backend'\n";
        for (manifest, text, source, output) in [
            ("package.json", npm, "index.ts", "dist/index.js"),
            ("pyproject.toml", pdm, "beacon/__init__.py", "src"),
        ] {
            let directory = tempfile::tempdir()?;
            let root = directory.path();
            for folder in [".git", "beacon"] {
                fs::create_dir(root.join(folder))?;
            }
            fs::write(root.join(".gitignore"), "dist/\n")?;
            fs::write(root.join(manifest), text)?;
            fs::write(root.join(source), "\n")?;
            let mut previous = stable_candidate(root, 0)?;
            let entry = rift_protocol::read::ProjectPath(output.to_owned());
            for (epoch, present) in (1..).step_by(2).zip([true, false]) {
                assert_eq!(
                    previous
                        .reads
                        .build_paths()
                        .get(&entry)
                        .map(Option::is_some),
                    Some(!present),
                    "{output}"
                );
                match (output, present) {
                    ("src", true) => fs::create_dir(root.join(output))?,
                    ("src", false) => fs::remove_dir(root.join(output))?,
                    (_, true) => {
                        fs::create_dir(root.join("dist"))?;
                        fs::write(root.join(output), "exports.serve = 1;\n")?;
                    }
                    (_, false) => fs::remove_dir_all(root.join("dist"))?,
                }
                let whole = |previous: &Arc<PublishedWorkspace>, epoch| -> TestResult<_> {
                    let request = RebuildRequest {
                        previous: Some(Arc::clone(previous)),
                        ..RebuildRequest::initial(epoch)
                    };
                    match build_workspace_candidate(
                        root,
                        WorkspaceIndexLimits::default(),
                        &request,
                    )? {
                        WorkspaceCandidate::Stable { published, .. } => Ok(published),
                        WorkspaceCandidate::NeedsWhole { .. }
                        | WorkspaceCandidate::ConfigurationChanged
                        | WorkspaceCandidate::Superseded => {
                            Err(format!("{output}: a whole capture must publish").into())
                        }
                    }
                };
                let published = whole(&previous, epoch)?;
                assert_eq!(
                    published
                        .reads
                        .build_paths()
                        .get(&entry)
                        .map(Option::is_some),
                    Some(present),
                    "{output}"
                );
                let repeated = whole(&published, epoch + 1)?;
                assert!(Arc::ptr_eq(&repeated.reads, &published.reads), "{output}");
                previous = repeated;
            }
        }
        Ok(())
    }

    /// Rules that hide and show no file keep the index as it is: an ignore file with a line for
    /// no file, and a `rift.toml` that leaves itself out. The new rules hold from then on.
    #[test]
    fn a_rule_that_moves_no_file_keeps_the_index() -> TestResult {
        let ignore = ".git/info/exclude";
        let table = "[dependencies]\nresolution = \"static\"\n\
                     [source]\nexclude = [\"rift.toml\", \"later.rs\"]\n";
        for (file, text) in [(ignore, "later.rs\n"), ("rift.toml", table)] {
            let directory = pinned_workspace()?;
            let root = directory.path();
            rift_history::fixture::init(root);
            for name in ["beacon", "maple", "cedar"] {
                let source = format!("pub fn {name}() {{}}\n");
                fs::write(root.join(format!("{name}.rs")), source)?;
            }
            let previous = stable_candidate(root, 0)?;
            let facts = published_facts(&previous)?;
            fs::write(root.join(file), text)?;

            let (validation, _receiver) =
                IndexValidation::new(WorkspaceIndexLimits::default().files_max());
            let state = RwLock::new(IndexState {
                current: Arc::clone(&previous),
                failure: None,
            });
            validation.observe_whole_workspace()?;
            let request = validation.take_pending();
            let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
            let outcome = super::capture_rebuild_with(
                root,
                WorkspaceIndexLimits::default(),
                &state,
                &validation,
                request,
                super::workspace_capture(),
            )?;
            drop(recorder);
            let published = match outcome {
                super::CapturedRebuild::Unchanged { published, .. } if file == ignore => published,
                super::CapturedRebuild::Candidate {
                    published, write, ..
                } if file != ignore => {
                    assert!(write.is_empty(), "{file}: no row is written");
                    published
                }
                _ => return Err(format!("{file}: a rule that moves no file must stand").into()),
            };
            assert!(
                std::ptr::eq(
                    published.reads.workspace_index(),
                    previous.reads.workspace_index()
                ),
                "{file}"
            );
            let records = drain.queued_records();
            for stage in ["index.parse", "index.semantics", "documentation.collect"] {
                assert!(
                    !records.iter().any(|record| record.message() == stage),
                    "{file}: {stage}"
                );
            }
            let published = with_read_context(root, published)?;
            assert_eq!(published_facts(&published)?, facts, "{file}");
            let later = root.join("later.rs");
            for (publication, visible) in [(&previous, true), (&published, false)] {
                let policy = publication.source_policy.as_deref().ok_or("a policy")?;
                assert_eq!(policy.visible(&later), visible, "{file}");
            }
        }
        Ok(())
    }

    /// A `[source]` table that hides most files is a whole capture, and so is one that shows
    /// them again. The files both hold keep their parse, and the `[dependencies]` table that
    /// moved along holds. A `[providers.history]` table waits for the next server start.
    #[test]
    fn a_rule_that_moves_most_files_keeps_the_parse_of_the_others() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let kept = ["beacon", "maple"];
        let moved = ["cedar", "birch", "alder", "hazel", "rowan", "aspen"];
        fs::create_dir(root.join("generated"))?;
        // Newer than every read of them, the kept files are proven by none.
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(3_600);
        for name in kept {
            let path = root.join(format!("{name}.rs"));
            fs::write(&path, format!("pub fn {name}() {{}}\n"))?;
            let file = fs::File::options().write(true).open(&path)?;
            file.set_modified(later)?;
        }
        for name in moved {
            let source = format!("pub fn {name}() {{}}\n");
            fs::write(root.join(format!("generated/{name}.rs")), source)?;
        }
        fs::write(root.join("rift.toml"), "")?;
        let mut previous = stable_candidate(root, 0)?;
        let excluded = "[source]\nexclude = [\"generated/**\"]\n\
                        [dependencies]\nresolution = \"static\"\n\
                        [providers.history]\nenabled = false\n";
        let commits: rift_protocol::read::SearchParams =
            serde_json::from_value(serde_json::json!({"target": "commit", "query": "beacon"}))?;
        let refusal = |published: &PublishedWorkspace| -> TestResult<String> {
            match published.reads.search_commits(&commits) {
                Ok(_) => Err("no history store is attached".into()),
                Err(error) => Ok(error.to_string()),
            }
        };
        let without_store = refusal(&previous)?;
        for (epoch, (text, held)) in (1..).zip([(excluded, false), ("", true)]) {
            fs::write(root.join("rift.toml"), text)?;
            let request = RebuildRequest {
                previous: Some(Arc::clone(&previous)),
                ..RebuildRequest::initial(epoch)
            };
            let WorkspaceCandidate::Stable {
                published,
                change_set,
            } = build_workspace_candidate(root, WorkspaceIndexLimits::default(), &request)?
            else {
                return Err("an edited rule must publish".into());
            };
            assert_eq!(change_set, ChangeSet::Full, "{text}");
            let index = published.reads.workspace_index();
            assert_eq!(
                index.sources_shared_with(previous.reads.workspace_index()),
                kept.len(),
                "{text}"
            );
            for name in kept {
                assert!(!index.symbols(name)?.is_empty(), "{name}: {text}");
            }
            for name in moved {
                assert_eq!(!index.symbols(name)?.is_empty(), held, "{name}: {text}");
            }
            let policy = published.source_policy.as_deref().ok_or("a policy")?;
            assert_eq!(policy.visible(&root.join("generated/cedar.rs")), held);
            assert_eq!(
                published.reads.dependency_configuration(),
                &published.configuration.dependencies_configuration()
            );
            assert_eq!(refusal(&published)?, without_store, "{text}");
            previous = published;
        }
        Ok(())
    }

    /// A file that `[source]` and an ignore file both leave out appears once neither does,
    /// whichever lets go first, with the text it holds by then.
    #[test]
    fn a_file_two_rules_leave_out_appears_once_neither_does() -> TestResult {
        let table = ("rift.toml", "[source]\nexclude = [\"beacon.rs\"]\n");
        let ignore = (".gitignore", "beacon.rs\n");
        for rules in [[table, ignore], [ignore, table]] {
            let directory = tempfile::tempdir()?;
            let root = directory.path();
            fs::create_dir(root.join(".git"))?;
            for name in [
                "beacon", "maple", "cedar", "birch", "alder", "hazel", "rowan",
            ] {
                let source = format!("pub fn {name}() {{}}\n");
                fs::write(root.join(format!("{name}.rs")), source)?;
            }
            for (file, text) in rules {
                fs::write(root.join(file), text)?;
            }
            let first = stable_candidate(root, 0)?;
            assert!(first.reads.workspace_index().symbols("beacon")?.is_empty());
            let mut previous = Arc::clone(&first);
            let texts = ["compass", "lantern"];
            for (epoch, ((file, _), name)) in (1..).zip(rules.into_iter().zip(texts)) {
                fs::write(root.join("beacon.rs"), format!("pub fn {name}() {{}}\n"))?;
                fs::write(root.join(file), "")?;
                let request = RebuildRequest {
                    previous: Some(Arc::clone(&previous)),
                    ..RebuildRequest::initial(epoch)
                };
                let WorkspaceCandidate::Stable {
                    published,
                    change_set,
                } = build_workspace_candidate(root, WorkspaceIndexLimits::default(), &request)?
                else {
                    return Err("a rule taken back must publish".into());
                };
                assert!(
                    matches!(change_set, ChangeSet::Incremental(_)),
                    "{file}: {name}"
                );
                let index = published.reads.workspace_index();
                let held = name == "lantern";
                for symbol in ["beacon", "compass"] {
                    assert!(index.symbols(symbol)?.is_empty(), "{file}: {symbol}");
                }
                assert_eq!(!index.symbols("lantern")?.is_empty(), held, "{file}");
                assert!(index.sources_shared_with(first.reads.workspace_index()) >= 6);
                let policy = published.source_policy.as_deref().ok_or("a policy")?;
                assert_eq!(policy.visible(&root.join("beacon.rs")), held, "{file}");
                previous = published;
            }
        }
        Ok(())
    }

    /// New refused files change the publication even when their bytes cannot be indexed.
    #[test]
    fn a_full_observation_retains_a_new_oversized_file_refusal() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        fs::write(
            directory.path().join("rift.toml"),
            "[providers.syntax]\nmax_file = \"1kb\"\n[search.text]\nlarge_files = \"skip\"\n",
        )?;
        let limits = WorkspaceIndexLimits::new(100, 1024, 1 << 20, 32)?;
        let previous = candidate_with_limits(directory.path(), 0, limits)?;
        fs::write(directory.path().join("large.rs"), vec![b'x'; 2048])?;
        let request = RebuildRequest {
            previous: Some(Arc::clone(&previous)),
            ..RebuildRequest::initial(1)
        };
        let WorkspaceCandidate::Stable { published, .. } =
            build_workspace_candidate(directory.path(), limits, &request)?
        else {
            return Err("a stable full capture must publish its refusal".into());
        };
        assert!(!Arc::ptr_eq(&published.reads, &previous.reads));
        assert!(
            published
                .visible_refused
                .contains_key(&rift_core::ProjectPath::new("large.rs")?)
        );
        let large = rift_core::ProjectPath::new("large.rs")?;
        // The publication keeps the omission a bound made.
        assert!(
            published
                .reads
                .file_warning(&large)
                .is_some_and(rift_index::WorkspaceIndexWarning::is_left_out_by_bound),
            "the new refused file must be retained"
        );
        let repeated = RebuildRequest {
            previous: Some(published),
            ..RebuildRequest::initial(2)
        };
        let WorkspaceCandidate::Stable { published, .. } =
            build_workspace_candidate(directory.path(), limits, &repeated)?
        else {
            return Err("a repeated full capture must retain the refused file".into());
        };
        assert!(!published.visible_refused.is_empty());
        assert!(published.reads.file_warning(&large).is_some());
        fs::remove_file(directory.path().join("large.rs"))?;
        let repaired = RebuildRequest {
            previous: Some(published),
            ..RebuildRequest::initial(3)
        };
        let WorkspaceCandidate::Stable { published, .. } =
            build_workspace_candidate(directory.path(), limits, &repaired)?
        else {
            return Err("removing the refused file must publish the repaired tree".into());
        };
        assert!(published.visible_refused.is_empty());
        assert!(published.reads.file_warning(&large).is_none());
        Ok(())
    }

    #[test]
    fn a_whole_workspace_rebuild_rescans_under_unchanged_index_configuration() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let previous = stable_candidate(directory.path(), 0)?;
        fs::create_dir_all(directory.path().join("fresh"))?;
        fs::write(directory.path().join("fresh/mod.rs"), "pub fn fresh() {}\n")?;
        let limits = WorkspaceIndexLimits::default();
        let rebuild = |epoch: u64| -> TestResult<Arc<PublishedWorkspace>> {
            let request = super::RebuildRequest {
                epoch,
                work: super::PendingWork::whole_workspace(),
                previous: Some(Arc::clone(&previous)),
                cancellation: CancellationToken::new(),
                observation: None,
            };
            match build_workspace_candidate(directory.path(), limits, &request)? {
                WorkspaceCandidate::Stable {
                    published,
                    change_set,
                } => {
                    assert_eq!(
                        change_set,
                        ChangeSet::Full,
                        "a whole observation names no paths"
                    );
                    Ok(published)
                }
                WorkspaceCandidate::NeedsWhole { .. }
                | WorkspaceCandidate::ConfigurationChanged
                | WorkspaceCandidate::Superseded => {
                    Err("fixture configuration must remain stable".into())
                }
            }
        };

        let rescanned = rebuild(1)?;
        let fresh = stable_candidate(directory.path(), 1)?;
        assert_eq!(
            rescanned.reads.workspace_index().held_bytes(),
            fresh.reads.workspace_index().held_bytes(),
            "the rescan answers for the tree a full build answers for"
        );
        assert_ne!(
            rescanned.reads.tree_revision(),
            previous.reads.tree_revision(),
            "a rescan that read a new file moves the revision"
        );
        assert_eq!(declarations_named(&rescanned, "fresh")?, 1);

        fs::write(
            directory.path().join("rift.toml"),
            "[providers.syntax]\nmax_file = \"60b\"\n",
        )?;
        let reconfigured = rebuild(2)?;
        assert_ne!(
            reconfigured.configuration.file_state, previous.configuration.file_state,
            "an index-owned change builds under the new configuration"
        );
        Ok(())
    }

    #[test]
    fn a_change_set_naming_unchanged_bytes_shares_the_previous_read_service() -> TestResult {
        let directory = pinned_workspace()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let previous = stable_candidate(directory.path(), 0)?;
        let request = super::RebuildRequest {
            epoch: 1,
            work: super::PendingWork::naming([rift_core::ProjectPath::new("lib.rs")?]),
            previous: Some(Arc::clone(&previous)),
            cancellation: CancellationToken::new(),
            observation: None,
        };

        let limits = WorkspaceIndexLimits::default();
        let WorkspaceCandidate::Stable {
            published: candidate,
            ..
        } = build_workspace_candidate(directory.path(), limits, &request)?
        else {
            return Err("a stable fixture must build a stable candidate".into());
        };
        assert!(
            Arc::ptr_eq(&previous.reads, &candidate.reads),
            "a path whose bytes did not change leaves the snapshot untouched"
        );
        assert_eq!(
            candidate.epoch, 1,
            "the candidate still answers the observation"
        );
        Ok(())
    }

    #[test]
    fn a_change_set_naming_edited_bytes_replaces_only_that_file() -> TestResult {
        let directory = pinned_workspace()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        fs::write(directory.path().join("other.rs"), "pub fn other() {}\n")?;
        let previous = stable_candidate(directory.path(), 0)?;
        fs::write(directory.path().join("lib.rs"), "pub fn replaced() {}\n")?;
        let request = super::RebuildRequest {
            epoch: 1,
            work: super::PendingWork::naming([rift_core::ProjectPath::new("lib.rs")?]),
            previous: Some(Arc::clone(&previous)),
            cancellation: CancellationToken::new(),
            observation: None,
        };

        let limits = WorkspaceIndexLimits::default();
        let WorkspaceCandidate::Stable {
            published: candidate,
            ..
        } = build_workspace_candidate(directory.path(), limits, &request)?
        else {
            return Err("a stable fixture must build a stable candidate".into());
        };
        assert!(
            !Arc::ptr_eq(&previous.reads, &candidate.reads),
            "an edited file produces a new snapshot"
        );
        assert_ne!(
            previous.reads.tree_revision(),
            candidate.reads.tree_revision(),
            "the replaced file changes the tree revision the answer carries"
        );
        Ok(())
    }

    /// The text of `path` in the index `published` serves, with where it is held in memory.
    fn held_text<'a>(
        published: &'a PublishedWorkspace,
        path: &ProjectPath,
    ) -> Option<(&'a str, *const u8)> {
        let file = published.reads.workspace_index().text_file(path)?;
        Some((file.content(), file.content().as_ptr()))
    }

    /// An edit of `rift.toml` that moves no setting of the index moves the text of that file,
    /// and no other file is read for it. The publication then holds what is on disk, so the
    /// next read asks for no second rebuild. A registered project does the same for its own
    /// `rift.toml`.
    #[test]
    fn an_edited_configuration_moves_its_own_text_alone() -> TestResult {
        let directory = tempfile::tempdir()?;
        let project = directory.path().join("project");
        let registered = directory.path().join("docs");
        for root in [&project, &registered] {
            fs::create_dir(root)?;
            fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
            fs::write(root.join("notes.md"), "A lantern by the harbor.\n")?;
        }
        let projects = "[projects]\ndocs = \"../docs\"\n";
        fs::write(project.join("rift.toml"), projects)?;
        let configuration = ProjectPath::new("rift.toml")?;
        let others = [ProjectPath::new("lib.rs")?, ProjectPath::new("notes.md")?];
        for root in [&project, &registered] {
            let mut previous = stable_candidate(root, 0)?;
            for (step, text, is_accepted) in [
                ("added", Some("[server]\nlimits.cpu = 2\n"), true),
                ("changed", Some("[server]\nlimits.cpu = 16\n"), true),
                (
                    "commented",
                    Some("# harbor\n[server]\nlimits.cpu = 16\n"),
                    true,
                ),
                ("broken", Some("[server\nlimits.cpu = 16\n"), false),
                ("repaired", Some("[server]\nlimits.cpu = 3\n"), true),
                ("removed", None, true),
            ] {
                let case = format!("{}: {step}", root.display());
                let file = root.join(configuration.as_str());
                match text {
                    Some(text) => fs::write(&file, text)?,
                    None => fs::remove_file(&file)?,
                }
                let (published, change_set) = rebuilt_naming(root, &previous, &configuration)?;
                assert_eq!(
                    changed_paths(&change_set),
                    Some(vec!["rift.toml".to_owned()]),
                    "{case}"
                );
                assert_eq!(
                    held_text(&published, &configuration).map(|(held, _)| held),
                    text,
                    "{case}"
                );
                for path in &others {
                    let held = held_text(&published, path);
                    assert!(held.is_some(), "{case}: {path}");
                    assert_eq!(held, held_text(&previous, path), "{case}: {path}");
                }
                assert!(
                    !super::lexical_write(&published, &change_set).is_empty(),
                    "{case}: the search rows of the file are written"
                );
                assert_eq!(published.configuration.is_accepted(), is_accepted, "{case}");
                assert_eq!(
                    super::whole_workspace_standing(
                        root,
                        &published,
                        &published.configuration,
                        WorkspaceIndexLimits::default(),
                        &|| false,
                    )?,
                    super::WholeWorkspaceStanding::Unchanged,
                    "{case}"
                );
                previous = published;
            }
        }
        Ok(())
    }

    /// A `rift.toml` that leaves itself out has no text in the index, so an edit of a setting
    /// the index does not read changes no file, and the published tree is shared whole.
    #[test]
    fn an_edited_configuration_that_leaves_itself_out_shares_the_published_tree() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let path = ProjectPath::new("rift.toml")?;
        let hidden = "[source]\nexclude = [\"rift.toml\"]\n";
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        fs::write(root.join(path.as_str()), hidden)?;
        let mut previous = stable_candidate(root, 0)?;
        for workers in [2, 16] {
            let text = format!("{hidden}[server]\nlimits.cpu = {workers}\n");
            fs::write(root.join(path.as_str()), text)?;
            let (published, change_set) = rebuilt_naming(root, &previous, &path)?;
            assert_eq!(changed_paths(&change_set), Some(Vec::new()), "{workers}");
            assert!(Arc::ptr_eq(&previous.reads, &published.reads), "{workers}");
            assert_eq!(
                published.configuration.file_state,
                super::configuration_file_state(root),
                "{workers}"
            );
            previous = published;
        }
        Ok(())
    }

    /// Files that move together with a setting of `rift.toml`, as in a checkout, are taken in
    /// by the rebuild that takes the setting.
    #[test]
    fn a_setting_that_moves_with_files_leaves_none_of_them_out() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        fs::write(root.join("gone.rs"), "pub fn gone() {}\n")?;
        let previous = stable_candidate(root, 0)?;
        fs::write(root.join("rift.toml"), "[server]\nlimits.cpu = 2\n")?;
        fs::write(root.join("lib.rs"), "pub fn lantern() {}\n")?;
        fs::write(root.join("added.rs"), "pub fn added() {}\n")?;
        fs::remove_file(root.join("gone.rs"))?;
        let paths = ["added.rs", "gone.rs", "lib.rs", "rift.toml"]
            .map(rift_core::ProjectPath::new)
            .into_iter()
            .collect::<Result<Vec<_>, _>>()?;
        let request = RebuildRequest {
            epoch: 1,
            work: super::PendingWork::naming(paths),
            previous: Some(previous),
            cancellation: CancellationToken::new(),
            observation: None,
        };
        let WorkspaceCandidate::Stable {
            published,
            change_set,
        } = build_workspace_candidate(root, WorkspaceIndexLimits::default(), &request)?
        else {
            return Err("a stable configuration change must build a candidate".into());
        };
        assert_eq!(
            changed_paths(&change_set),
            Some(
                ["added.rs", "gone.rs", "lib.rs", "rift.toml"]
                    .map(str::to_owned)
                    .to_vec()
            )
        );
        let index = published.reads.workspace_index();
        for (name, held) in [
            ("added", true),
            ("lantern", true),
            ("beacon", false),
            ("gone", false),
        ] {
            assert_eq!(!index.symbols(name)?.is_empty(), held, "{name}");
        }
        Ok(())
    }

    #[test]
    fn index_configuration_changes_rebuild_the_published_tree() -> TestResult {
        let configurations = [
            "[source]\nexclude = [\"lib.rs\"]\n",
            "[languages.rust]\ninclude = []\n",
            "[search.text]\ninclude = [\"**/*.log\"]\n",
        ];
        for configuration in configurations {
            let directory = tempfile::tempdir()?;
            fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
            fs::write(directory.path().join("notes.log"), "text marker\n")?;
            let previous = stable_candidate(directory.path(), 0)?;
            fs::write(directory.path().join("rift.toml"), configuration)?;
            let request = RebuildRequest {
                epoch: 1,
                work: super::PendingWork::naming([rift_core::ProjectPath::new("rift.toml")?]),
                previous: Some(Arc::clone(&previous)),
                cancellation: CancellationToken::new(),
                observation: None,
            };

            let WorkspaceCandidate::Stable {
                published: candidate,
                change_set,
            } = build_workspace_candidate(
                directory.path(),
                WorkspaceIndexLimits::default(),
                &request,
            )?
            else {
                return Err("a stable configuration change must build a candidate".into());
            };
            assert!(
                matches!(change_set, ChangeSet::Full),
                "index configuration must produce a full change: {configuration}"
            );
            assert!(
                !Arc::ptr_eq(&previous.reads, &candidate.reads),
                "index configuration must replace the published tree: {configuration}"
            );
            assert_ne!(
                previous.reads.tree_revision(),
                candidate.reads.tree_revision(),
                "index configuration must change this fixture's tree revision: {configuration}"
            );
        }
        Ok(())
    }

    #[test]
    fn repository_exclude_changes_invalidate_main_and_linked_workspaces() -> TestResult {
        use rift_history::fixture::{commit_all, git, init};

        let directory = tempfile::tempdir()?;
        let root = directory.path().join("main");
        fs::create_dir(&root)?;
        init(&root);
        fs::write(root.join("lib.rs"), "pub struct Beacon;\n")?;
        commit_all(&root, "fixture source");
        let linked = directory.path().join("linked");
        git(
            &root,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                linked.to_str().ok_or("fixture path must be UTF-8")?,
            ],
        );
        let exclude = root.canonicalize()?.join(".git/info/exclude");
        fs::write(&exclude, "generated.rs\n")?;
        for present in [true, false] {
            if !present {
                fs::remove_file(&exclude)?;
            }
            for workspace in [&root, &linked] {
                let roots = super::WatchRoots::resolve(workspace)?;
                assert_eq!(roots.git_exclude.as_ref(), Some(&exclude));
                let (validation, _receiver) =
                    IndexValidation::new(WorkspaceIndexLimits::default().files_max());
                let kind = if present {
                    EventKind::Modify(ModifyKind::Any)
                } else {
                    EventKind::Create(CreateKind::File)
                };
                super::report_watch_outcome(
                    &roots,
                    &validation,
                    Ok(Event::new(kind).add_path(exclude.clone())),
                );
                assert_eq!(validation.observed_epoch(), 1);
                assert!(validation.take_pending().work.covers_whole_workspace());
                let access = Event::new(EventKind::Access(notify::event::AccessKind::Read))
                    .add_path(exclude.clone());
                super::report_watch_outcome(&roots, &validation, Ok(access));
                assert_eq!(
                    validation.observed_epoch(),
                    1,
                    "reading exclusion rules must not cause another rescan"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn git_control_access_events_do_not_invalidate_the_workspace() {
        use notify::event::{AccessKind, AccessMode};

        // Issue #500: repository reads must not schedule another repository read.
        let root = std::path::PathBuf::from("/rift-workspace");
        for git_directory in [root.join(".git"), std::path::PathBuf::from("/rift-git")] {
            let roots = super::WatchRoots {
                canonical: root.clone(),
                watched: root.clone(),
                git_directory: Some(git_directory.clone()),
                git_common: Some(git_directory.clone()),
                git_exclude: Some(git_directory.join("info/exclude")),
            };
            let (validation, mut receiver) =
                IndexValidation::new(WorkspaceIndexLimits::default().files_max());
            for access in [
                AccessKind::Any,
                AccessKind::Read,
                AccessKind::Open(AccessMode::Any),
                AccessKind::Close(AccessMode::Read),
                AccessKind::Close(AccessMode::Write),
            ] {
                let head =
                    Event::new(EventKind::Access(access)).add_path(git_directory.join("HEAD"));
                let lock = Event::new(EventKind::Access(access))
                    .add_path(git_directory.join("index.lock"));
                super::report_watch_outcome(&roots, &validation, Ok(head));
                super::report_watch_outcome(&roots, &validation, Ok(lock));
            }
            assert_eq!(validation.observed_epoch(), 0);
            assert!(receiver.try_recv().is_err());
            let pending = validation.take_pending().work;
            assert!(!pending.covers_whole_workspace());
            assert_eq!(pending.paths().count(), 0);
        }
    }

    #[test]
    fn git_control_changes_are_noted_and_rescans_request_a_full_check() -> TestResult {
        use notify::event::{AccessKind, AccessMode, DataChange, Flag};

        let root = std::path::PathBuf::from("/rift-workspace");
        for git_directory in [root.join(".git"), std::path::PathBuf::from("/rift-git")] {
            let roots = super::WatchRoots {
                canonical: root.clone(),
                watched: root.clone(),
                git_directory: Some(git_directory.clone()),
                git_common: Some(git_directory.clone()),
                git_exclude: Some(git_directory.join("info/exclude")),
            };
            let (validation, mut receiver) =
                IndexValidation::new(WorkspaceIndexLimits::default().files_max());
            let head_write = Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Any)))
                .add_path(git_directory.join("HEAD"));
            let lock_create = Event::new(EventKind::Create(CreateKind::File))
                .add_path(git_directory.join("index.lock"));
            let lock_remove = Event::new(EventKind::Remove(RemoveKind::File))
                .add_path(git_directory.join("index.lock"));
            let rescan = Event::new(EventKind::Access(AccessKind::Open(AccessMode::Any)))
                .add_path(git_directory.join("HEAD"))
                .set_flag(Flag::Rescan);
            let named = ProjectPath::new("lib.rs")?;
            let epoch = validation.observe_paths([named.clone()])?;
            assert!(receiver.try_recv().is_ok());
            for event in [head_write, lock_create, lock_remove] {
                super::report_watch_outcome(&roots, &validation, Ok(event));
                assert_eq!(validation.observed_epoch(), epoch);
                assert!(receiver.try_recv().is_ok(), "the supervisor is woken");
            }
            let pending = validation.take_pending().work;
            assert!(!pending.covers_whole_workspace());
            assert_eq!(pending.paths().collect::<Vec<_>>(), [&named]);

            super::report_watch_outcome(&roots, &validation, Ok(rescan));
            assert_eq!(validation.observed_epoch(), epoch);
            assert!(
                futures_util::FutureExt::now_or_never(validation.check_requested.notified())
                    .is_some()
            );
        }
        Ok(())
    }

    #[test]
    fn access_events_never_reach_inclusion() {
        use notify::event::AccessKind;
        let (validation, _receiver) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let root = std::path::Path::new("/rift-workspace");
        let path = root.join("lib.rs");
        let event = Event::new(EventKind::Access(AccessKind::Any)).add_path(path.clone());
        assert_eq!(
            super::watch_event_impact(&super::WatchRoots::at(root), &validation, &event),
            super::WatchImpact::None,
            "an access event never reaches the inclusion predicate"
        );
        assert_eq!(
            super::watch_path_impact(
                &super::WatchRoots::at(root),
                &validation,
                EventKind::Access(AccessKind::Any),
                &path
            ),
            super::WatchImpact::None
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_configuration_differs_from_an_absent_one() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;
        let directory = tempfile::tempdir()?;
        let missing = super::configuration_file_state(directory.path());
        let path = directory.path().join("rift.toml");
        fs::write(&path, "[providers.history]\nenabled = true\n")?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000))?;
        let opened = rift_server::open_configuration_file(&path);
        let file_state = super::configuration_file_state(directory.path());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        assert_eq!(missing, ConfigurationFileState::Missing);
        match opened {
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                assert_eq!(file_state, ConfigurationFileState::Unreadable);
            }
            // A privileged account can read mode 000. Also exercise the
            // refusal with a path that no account can open as a file.
            Ok(_) => {
                assert!(matches!(
                    file_state,
                    ConfigurationFileState::Captured { .. }
                ));
                fs::remove_file(&path)?;
                fs::create_dir(&path)?;
                assert_eq!(
                    super::configuration_file_state(directory.path()),
                    ConfigurationFileState::Unreadable
                );
            }
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_directory_cannot_supply_default_settings() -> TestResult {
        let directory = tempfile::tempdir()?;
        let missing = super::configuration_file_state(directory.path());
        fs::create_dir(directory.path().join("rift.toml"))?;
        assert_ne!(super::configuration_file_state(directory.path()), missing);
        assert!(
            super::ConfigurationState::accept(directory.path())
                .accepted
                .is_err()
        );
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_aborts_a_supervisor_that_misses_its_deadline() -> TestResult {
        let (validation, _receiver) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let stuck = tokio::spawn(std::future::pending::<()>());
        *validation.task.lock().await = Some(stuck);
        let supervisor = super::IndexSupervisor {
            validation: Arc::clone(&validation),
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let error = supervisor
            .shutdown(deadline)
            .await
            .expect_err("a stuck supervisor must miss the shutdown deadline");
        assert_eq!(error.slug(), errors::server::read_unavailable::SLUG);
        assert_eq!(
            error.mcp().wire_error(wire::ErrorPhase::Read).code,
            wire::ErrorCode::TemporarilyUnavailable
        );
        supervisor
            .shutdown(tokio::time::Instant::now() + Duration::from_secs(30))
            .await
            .map_err(|error| format!("second shutdown must be idempotent: {error:?}"))?;
        Ok(())
    }

    /// Issue #741: an abort cannot make running synchronous work yield.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_does_not_wait_for_aborted_work_past_its_deadline() -> TestResult {
        const WAIT_MAX: Duration = Duration::from_secs(3);
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let (validation, _receiver) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let (started, waiting) = tokio::sync::oneshot::channel();
        let (release, held) = std::sync::mpsc::sync_channel(1);
        let (ended, finished) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let _ = started.send(());
            held.recv_timeout(WAIT_MAX * 3)
                .expect("the test releases the running work");
            let _ = ended.send(());
        });
        *validation.task.lock().await = Some(task);
        let supervisor = super::IndexSupervisor {
            validation: Arc::clone(&validation),
        };
        tokio::time::timeout(WAIT_MAX, waiting).await??;

        let deadline = tokio::time::Instant::now();
        let shutdown = crate::http::stop_stage(
            "index supervisor shutdown",
            deadline,
            supervisor.joined_by(deadline),
        );
        let stopped = tokio::time::timeout(WAIT_MAX, shutdown).await;
        release.send(())?;
        tokio::time::timeout(WAIT_MAX, finished).await??;
        let outcome = stopped.map_err(|_| "shutdown waited for aborted running work")??;
        assert_eq!(outcome, super::SupervisorJoin::Aborted);
        assert!(validation.cancellation.is_cancelled());
        assert!(validation.task.lock().await.is_none());
        let ended = drain
            .queued_records()
            .into_iter()
            .find(|record| record.message() == "stop stage ended")
            .ok_or("the supervisor stop stage must record its completion")?;
        let fields: serde_json::Value = serde_json::from_str(ended.fields())?;
        assert_eq!(fields["stage"], "index supervisor shutdown");
        assert_eq!(fields["outcome"], "timeout");
        Ok(())
    }

    #[test]
    fn a_rebuild_whose_epoch_already_moved_still_captures() -> TestResult {
        let directory = pinned_workspace()?;
        fs::write(directory.path().join("lib.rs"), "pub fn before() {}\n")?;
        let (validation, _receiver) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let candidate = stable_candidate(directory.path(), 0)?;
        let state = RwLock::new(IndexState {
            current: candidate,
            failure: None,
        });
        fs::write(directory.path().join("lib.rs"), "pub fn first() {}\n")?;
        let epoch = validation.observe_paths([rift_core::ProjectPath::new("lib.rs")?])?;
        let request = validation.take_pending();
        validation.observe_paths([rift_core::ProjectPath::new("other.rs")?])?;
        let outcome = super::capture_rebuild_with(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &state,
            &validation,
            request,
            super::workspace_capture(),
        )?;
        let super::CapturedRebuild::Candidate { published, .. } = outcome else {
            return Err("a rebuild behind the observation still captures".into());
        };
        assert_eq!(
            published.epoch, epoch,
            "the candidate answers its own epoch"
        );
        assert_eq!(declarations_named(&published, "first")?, 1);
        Ok(())
    }

    #[test]
    fn rebuild_is_superseded_when_configuration_moves_during_capture() -> TestResult {
        let directory = pinned_workspace()?;
        fs::write(directory.path().join("lib.rs"), "pub fn before() {}\n")?;
        let (validation, _receiver) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let candidate = stable_candidate(directory.path(), 0)?;
        let state = RwLock::new(IndexState {
            current: candidate,
            failure: None,
        });
        let outcome = super::capture_rebuild_with(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &state,
            &validation,
            RebuildRequest::initial(0),
            |_, _, _| Ok(WorkspaceCandidate::ConfigurationChanged),
        )?;
        assert!(matches!(outcome, super::CapturedRebuild::Superseded));
        assert!(
            validation.superseded_after(0).is_none(),
            "configuration movement cannot let reads answer stale"
        );
        assert_eq!(
            validation.observed_epoch(),
            1,
            "a moved configuration must trigger another observation"
        );
        Ok(())
    }

    /// A publication of `lib.rs`, one observed rewrite of it, and the request that
    /// rewrite's rebuild runs from, resolved against the publication.
    type RunningCaptureFixture = (
        tempfile::TempDir,
        Arc<IndexValidation>,
        RebuildRequest,
        tokio::sync::mpsc::Receiver<()>,
    );

    fn running_capture_fixture() -> TestResult<RunningCaptureFixture> {
        let directory = pinned_workspace()?;
        fs::write(directory.path().join("lib.rs"), "pub fn before() {}\n")?;
        let (validation, invalidations) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let previous = stable_candidate(directory.path(), 0)?;
        fs::write(directory.path().join("lib.rs"), "pub fn first() {}\n")?;
        validation.observe_paths([rift_core::ProjectPath::new("lib.rs")?])?;
        let mut request = validation.take_pending();
        request.previous = Some(previous);
        let configuration = ConfigurationState::accept(directory.path());
        let change_set = request.change_set(directory.path(), &configuration);
        assert!(matches!(change_set, ChangeSet::Incremental(_)));
        Ok((directory, validation, request, invalidations))
    }

    /// The recorded churn sequence: the path a capture already read is written again, and
    /// another file appears. Both go into the following rebuild.
    #[test]
    fn a_running_capture_runs_on_when_a_later_observation_names_paths() -> TestResult {
        let (directory, validation, request, _invalidations) = running_capture_fixture()?;
        let root = directory.path();
        let running = super::RunningCapture::new(&request);
        assert!(!running.is_superseded(), "nothing was observed since");

        fs::write(root.join("lib.rs"), "pub fn second() {}\n")?;
        validation.observe_paths([rift_core::ProjectPath::new("lib.rs")?])?;
        assert!(
            !running.is_superseded(),
            "bytes the capture did not read wait for the next rebuild"
        );
        fs::write(root.join("other.rs"), "pub fn other() {}\n")?;
        validation.observe_paths([rift_core::ProjectPath::new("other.rs")?])?;
        assert!(
            !running.is_superseded(),
            "a file the publication does not hold waits for the next rebuild"
        );
        Ok(())
    }

    #[test]
    fn a_pathless_observation_supersedes_every_running_capture() -> TestResult {
        let (_directory, validation, request, _invalidations) = running_capture_fixture()?;
        let running = super::RunningCapture::new(&request);

        validation.observe_whole_workspace()?;
        assert!(running.is_superseded());
        assert!(running.is_superseded(), "a superseded capture stays so");

        let unobserved = RebuildRequest::initial(request.epoch);
        assert!(
            !super::RunningCapture::new(&unobserved).is_superseded(),
            "a request that names no validation is never superseded while it runs"
        );
        Ok(())
    }

    /// One published `lib.rs`, one observed rewrite of it, and the state a capture of
    /// that rewrite publishes into.
    type ObservedRewrite = (
        tempfile::TempDir,
        Arc<IndexValidation>,
        RwLock<IndexState>,
        u64,
        tokio::sync::mpsc::Receiver<()>,
    );

    fn observed_rewrite() -> TestResult<ObservedRewrite> {
        let directory = pinned_workspace()?;
        fs::write(directory.path().join("lib.rs"), "pub fn before() {}\n")?;
        let (validation, invalidations) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let state = RwLock::new(IndexState {
            current: stable_candidate(directory.path(), 0)?,
            failure: None,
        });
        fs::write(directory.path().join("lib.rs"), "pub fn first() {}\n")?;
        let epoch = validation.observe_paths([rift_core::ProjectPath::new("lib.rs")?])?;
        Ok((directory, validation, state, epoch, invalidations))
    }

    #[test]
    fn a_capture_keeps_its_candidate_when_a_later_observation_names_other_bytes() -> TestResult {
        let (directory, validation, state, _epoch, _invalidations) = observed_rewrite()?;
        let request = validation.take_pending();
        let observing = Arc::clone(&validation);
        let outcome = super::capture_rebuild_with(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &state,
            &validation,
            request,
            move |root, limits, request| {
                fs::write(root.join("other.rs"), "pub fn other() {}\n")
                    .expect("the later source must land");
                observing.observe_paths([
                    rift_core::ProjectPath::new("other.rs").expect("fixture path is valid")
                ])?;
                build_workspace_candidate(root, limits, request)
            },
        )?;
        let super::CapturedRebuild::Candidate { published, .. } = outcome else {
            return Err("the capture runs to its end and builds its candidate".into());
        };
        assert_eq!(declarations_named(&published, "first")?, 1);
        assert!(
            validation.superseded_after(0).is_none(),
            "a capture that ran to its end is not superseded"
        );
        let next = validation.take_pending();
        let paths: Vec<&str> = next
            .work
            .paths()
            .map(rift_core::ProjectPath::as_str)
            .collect();
        assert_eq!(
            paths,
            vec!["other.rs"],
            "what landed while the capture ran is the next rebuild's work"
        );
        Ok(())
    }

    #[test]
    fn a_whole_scan_stops_once_a_later_observation_asks_for_the_whole_workspace() -> TestResult {
        let (directory, validation, state, _epoch, _invalidations) = observed_rewrite()?;
        let epoch = validation.observe_whole_workspace()?;
        let request = validation.take_pending();
        let observing = Arc::clone(&validation);
        let outcome = super::capture_rebuild_with(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &state,
            &validation,
            request,
            move |root, limits, request| {
                observing.observe_whole_workspace()?;
                let candidate = build_workspace_candidate(root, limits, request)?;
                assert!(matches!(candidate, WorkspaceCandidate::Superseded));
                Ok(candidate)
            },
        )?;
        assert!(matches!(outcome, super::CapturedRebuild::Superseded));
        assert_eq!(validation.superseded_after(0), Some(epoch));
        assert!(
            validation.locked_pending().covers_whole_workspace(),
            "the stopped scan leaves the whole workspace owed"
        );
        Ok(())
    }

    /// A read's own request and a watcher's late report both observe bytes the running
    /// capture already read. That capture runs to its end and its candidate publishes
    /// under the later epoch.
    #[tokio::test]
    async fn a_capture_holding_the_observed_bytes_still_publishes() -> TestResult {
        let (directory, validation, state, _epoch, _invalidations) = observed_rewrite()?;
        let published = Arc::new(state);
        let lanes = WorkerLanes::isolated(1);
        let context = cancellation_context(directory.path(), &validation, &published, &lanes);
        let request = validation.take_pending();
        let observing = Arc::clone(&validation);
        let later = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let reported = Arc::clone(&later);
        let capture = move |root: &std::path::Path,
                            limits: WorkspaceIndexLimits,
                            request: &RebuildRequest| {
            let path = rift_core::ProjectPath::new("lib.rs").expect("fixture path is valid");
            reported.store(observing.observe_paths([path])?, Ordering::SeqCst);
            build_workspace_candidate(root, limits, request)
        };
        let outcome = super::rebuild_workspace(&context, request, capture).await?;
        assert_eq!(outcome, RebuildOutcome::Published);
        let (current, failure) = published.read().await.snapshot();
        assert!(failure.is_none());
        assert_eq!(
            current.epoch,
            later.load(Ordering::SeqCst),
            "the candidate answers the later observation as its twin"
        );
        assert_eq!(declarations_named(&current, "first")?, 1);
        assert!(validation.superseded_after(0).is_none());
        Ok(())
    }

    /// Issue #475: a late named rescan already represented by a complete candidate is acknowledged.
    #[tokio::test]
    async fn late_ignore_and_directory_events_already_captured_do_not_supersede() -> TestResult {
        for scope in [".gitignore", "fresh"] {
            let (directory, validation, state, _epoch, _invalidations) = observed_rewrite()?;
            let root = directory.path();
            fs::create_dir(root.join("fresh"))?;
            fs::write(root.join("fresh/lib.rs"), "pub fn fresh() {}\n")?;
            fs::write(root.join(".gitignore"), "*.tmp\n")?;
            validation.observe_whole_workspace()?;
            let request = validation.take_pending();
            let state = Arc::new(state);
            let lanes = WorkerLanes::isolated(1);
            let context = cancellation_context(root, &validation, &state, &lanes);
            let observing = Arc::clone(&validation);
            let capture = move |root: &std::path::Path, limits, request: &RebuildRequest| {
                let candidate = build_workspace_candidate(root, limits, request)?;
                let event =
                    Event::new(EventKind::Create(CreateKind::Any)).add_path(root.join(scope));
                observing.observe_event(&super::WatchRoots::at(root), &event)?;
                Ok(candidate)
            };
            let outcome = super::rebuild_workspace(&context, request, capture).await?;
            assert_eq!(
                outcome,
                RebuildOutcome::Published,
                "already captured event {scope}"
            );
            assert!(validation.superseded_after(0).is_none());
            let (published, failure) = state.read().await.snapshot();
            assert!(failure.is_none());
            assert_eq!(published.epoch, validation.observed_epoch());
            assert_eq!(declarations_named(&published, "fresh")?, 1);
        }
        Ok(())
    }

    #[tokio::test]
    async fn lost_events_after_each_file_read_let_every_capture_publish() -> TestResult {
        let directory = pinned_workspace()?;
        let root = directory.path().canonicalize()?;
        let file = root.join("lib.rs");
        fs::write(&file, "pub fn before() {}")?;
        let (validation, mut wake) = IndexValidation::new(100);
        let state = installed_state(&root, &validation)?;
        let lanes = WorkerLanes::isolated(1);
        let context = cancellation_context(&root, &validation, &state, &lanes);
        let gap = policy_gap(&root);
        let roots = super::WatchRoots::resolve(&root)?;
        fs::write(&file, "pub fn first() {}")?;
        validation.observe_event(&roots, &gap)?;
        for (now, later) in [
            ("first", "second"),
            ("second", "third"),
            ("third", "fourth"),
        ] {
            wake.try_recv()?;
            let request = validation.take_pending();
            let epoch = request.epoch;
            assert!(request.work.is_unscoped());
            let watching = Arc::clone(&validation);
            let report = gap.clone();
            let watched = roots.clone();
            rift_index::on_catalog_read(
                &file,
                Box::new(move || {
                    assert_eq!(
                        watching
                            .observe_event(&watched, &report)
                            .expect("gap during read"),
                        Some(epoch + 1)
                    );
                }),
            );
            let observing = Arc::clone(&validation);
            let capture = move |root: &std::path::Path, limits, request: &RebuildRequest| {
                let candidate = build_workspace_candidate(root, limits, request)?;
                if matches!(candidate, WorkspaceCandidate::Stable { .. }) {
                    assert_eq!(
                        observing.observed_epoch(),
                        epoch + 1,
                        "gap after the file read"
                    );
                    fs::write(root.join("lib.rs"), format!("pub fn {later}() {{}}"))
                        .expect("later save");
                    let report = policy_gap(root);
                    assert_eq!(
                        observing.observe_event(&super::WatchRoots::at(root), &report)?,
                        None
                    );
                }
                Ok(candidate)
            };
            assert_eq!(
                super::rebuild_workspace(&context, request, capture).await?,
                RebuildOutcome::Published
            );
            let current = state.read().await.snapshot().0;
            assert_eq!(current.epoch, epoch);
            assert_eq!(declarations_named(&current, now)?, 1);
            assert_eq!(declarations_named(&current, later)?, 0);
            assert_eq!(validation.superseded_after(epoch), Some(epoch + 1));
        }
        wake.try_recv()?;
        let last = validation.take_pending();
        assert!(last.work.is_unscoped());
        assert_eq!(
            super::rebuild_workspace(&context, last, build_workspace_candidate).await?,
            RebuildOutcome::Published
        );
        let current = state.read().await.snapshot().0;
        assert_eq!(current.epoch, validation.observed_epoch());
        assert_eq!(declarations_named(&current, "fourth")?, 1);
        assert!(wake.try_recv().is_err());
        Ok(())
    }

    #[test]
    fn lost_events_do_not_accept_changed_inclusion_rules() -> TestResult {
        let directory = pinned_workspace()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub fn first() {}")?;
        let (validation, _wake) = IndexValidation::new(100);
        let state = installed_state(root, &validation)?;
        let candidate = stable_candidate(root, validation.observe_whole_workspace()?)?;
        drop(validation.take_pending());
        fs::write(root.join(".gitignore"), "lib.rs\n")?;
        let gap = Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan);
        validation.observe_event(&super::WatchRoots::at(root), &gap)?;
        assert_eq!(
            publish_rebuild(root, &state, &validation, &candidate),
            RebuildOutcome::Superseded
        );
        assert_eq!(state.blocking_read().current.epoch, 0);
        Ok(())
    }

    /// Issue #1689: a directory event raised by a temp-file-and-rename save lands after a
    /// complete capture. The candidate publishes under its own epoch, marked behind, and
    /// the whole-workspace observation stays pending for the pass that catches up.
    #[tokio::test]
    async fn a_directory_event_after_a_complete_capture_publishes_it_behind() -> TestResult {
        let (directory, validation, state, _epoch, _invalidations) = observed_rewrite()?;
        let root = directory.path();
        validation.observe_whole_workspace()?;
        let request = validation.take_pending();
        let captured_epoch = validation.observed_epoch();
        let state = Arc::new(state);
        let lanes = WorkerLanes::isolated(1);
        let context = cancellation_context(root, &validation, &state, &lanes);
        let observing = Arc::clone(&validation);
        let capture = move |root: &std::path::Path, limits, request: &RebuildRequest| {
            let candidate = build_workspace_candidate(root, limits, request)?;
            fs::create_dir(root.join("fresh")).expect("the new directory must land");
            fs::write(root.join("fresh/.lib.rs.tmp"), "pub fn fresh() {}\n")
                .expect("the temporary file must land");
            fs::rename(root.join("fresh/.lib.rs.tmp"), root.join("fresh/lib.rs"))
                .expect("the rename must land");
            let event =
                Event::new(EventKind::Create(CreateKind::Folder)).add_path(root.join("fresh"));
            observing.observe_event(&super::WatchRoots::at(root), &event)?;
            Ok(candidate)
        };

        let outcome = super::rebuild_workspace(&context, request, capture).await?;

        assert_eq!(outcome, RebuildOutcome::Published);
        let observed_epoch = validation.observed_epoch();
        assert!(observed_epoch > captured_epoch, "the event was observed");
        let (behind, failure) = state.read().await.snapshot();
        assert!(failure.is_none());
        assert_eq!(
            behind.epoch, captured_epoch,
            "the capture keeps its own epoch"
        );
        assert_eq!(declarations_named(&behind, "fresh")?, 0);
        assert_eq!(
            validation.superseded_after(behind.epoch),
            Some(observed_epoch),
            "the publication is marked behind"
        );
        let request = validation.take_pending();
        assert!(
            request.work.covers_whole_workspace(),
            "the next pass reads the whole workspace"
        );

        let outcome =
            super::rebuild_workspace(&context, request, build_workspace_candidate).await?;

        assert_eq!(outcome, RebuildOutcome::Published);
        let (caught_up, failure) = state.read().await.snapshot();
        assert!(failure.is_none());
        assert_eq!(caught_up.epoch, observed_epoch);
        assert_eq!(declarations_named(&caught_up, "fresh")?, 1);
        Ok(())
    }

    /// Issue #1689: an ignore file whose bytes changed after a complete capture changes
    /// the rules the capture selected under, so the candidate is refused.
    #[tokio::test]
    async fn changed_ignore_rules_after_a_complete_capture_refuse_it() -> TestResult {
        let (directory, validation, state, _epoch, _invalidations) = observed_rewrite()?;
        let root = directory.path();
        validation.observe_whole_workspace()?;
        let request = validation.take_pending();
        let state = Arc::new(state);
        let before = state.read().await.snapshot().0.epoch;
        let lanes = WorkerLanes::isolated(1);
        let context = cancellation_context(root, &validation, &state, &lanes);
        let observing = Arc::clone(&validation);
        let capture = move |root: &std::path::Path, limits, request: &RebuildRequest| {
            let candidate = build_workspace_candidate(root, limits, request)?;
            fs::write(root.join(".gitignore"), "lib.rs\n").expect("the ignore file must land");
            let event =
                Event::new(EventKind::Create(CreateKind::Any)).add_path(root.join(".gitignore"));
            observing.observe_event(&super::WatchRoots::at(root), &event)?;
            Ok(candidate)
        };

        let outcome = super::rebuild_workspace(&context, request, capture).await?;

        assert_eq!(outcome, RebuildOutcome::Superseded);
        assert_eq!(state.read().await.snapshot().0.epoch, before);
        assert!(validation.take_pending().work.covers_whole_workspace());
        Ok(())
    }

    /// Issue #1689: a new directory that brings its own ignore file changes the rules the
    /// capture selected under, so the directory event refuses the candidate.
    #[tokio::test]
    async fn a_new_directory_with_ignore_rules_after_a_complete_capture_refuses_it() -> TestResult {
        let (directory, validation, state, _epoch, _invalidations) = observed_rewrite()?;
        let root = directory.path();
        validation.observe_whole_workspace()?;
        let request = validation.take_pending();
        let state = Arc::new(state);
        let before = state.read().await.snapshot().0.epoch;
        let lanes = WorkerLanes::isolated(1);
        let context = cancellation_context(root, &validation, &state, &lanes);
        let observing = Arc::clone(&validation);
        let capture = move |root: &std::path::Path, limits, request: &RebuildRequest| {
            let candidate = build_workspace_candidate(root, limits, request)?;
            fs::create_dir(root.join("fresh")).expect("the new directory must land");
            fs::write(root.join("fresh/.gitignore"), "*.rs\n").expect("the ignore file must land");
            fs::write(root.join("fresh/lib.rs"), "pub fn fresh() {}\n")
                .expect("the ignored source must land");
            let event =
                Event::new(EventKind::Create(CreateKind::Folder)).add_path(root.join("fresh"));
            observing.observe_event(&super::WatchRoots::at(root), &event)?;
            Ok(candidate)
        };

        let outcome = super::rebuild_workspace(&context, request, capture).await?;

        assert_eq!(outcome, RebuildOutcome::Superseded);
        assert_eq!(state.read().await.snapshot().0.epoch, before);
        assert!(validation.take_pending().work.covers_whole_workspace());
        Ok(())
    }

    /// Waits for the first publication at or past `epoch`.
    async fn published_from(
        validation: &IndexValidation,
        published: &RwLock<IndexState>,
        epoch: u64,
    ) -> TestResult<Arc<PublishedWorkspace>> {
        tokio::time::timeout(LANE_WAIT_MAX, async {
            loop {
                let changed = validation.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                let current = published.read().await.snapshot().0;
                if current.epoch >= epoch {
                    return current;
                }
                changed.await;
            }
        })
        .await
        .map_err(|_| {
            format!("no publication reached epoch {epoch} while files kept changing").into()
        })
    }

    /// Files keep changing: every capture meets a later observation of a file the
    /// publication does not hold. The capture that started still publishes what it read,
    /// under its own epoch, and the later file reaches the following publication.
    // A Rayon capture runs outside Tokio. A paused clock can jump to the
    // deadline while the first capture is still running.
    #[tokio::test]
    async fn supervisor_publishes_each_capture_while_files_keep_changing() -> TestResult {
        let directory = pinned_workspace()?;
        fs::write(directory.path().join("lib.rs"), "pub fn before() {}\n")?;
        let (validation, invalidations) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let published = Arc::new(RwLock::new(IndexState {
            current: stable_candidate(directory.path(), 0)?,
            failure: None,
        }));
        let watcher = unwatched(directory.path(), &validation)?;
        let lanes = WorkerLanes::isolated(1);
        let observing = Arc::clone(&validation);
        let captures = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&captures);
        // No capture ever runs undisturbed: each one meets another new file.
        let capture = move |root: &std::path::Path,
                            limits: WorkspaceIndexLimits,
                            request: &RebuildRequest| {
            let round = counted.fetch_add(1, Ordering::SeqCst);
            let name = format!("other{round}.rs");
            fs::write(root.join(&name), format!("pub fn other{round}() {{}}\n"))
                .expect("the later source must land");
            let path = rift_core::ProjectPath::new(&name).expect("fixture path is valid");
            observing.observe_paths([path])?;
            build_workspace_candidate(root, limits, request)
        };
        let supervisor = tokio::spawn(super::run_index_supervisor_with(
            watcher,
            invalidations,
            cancellation_context(directory.path(), &validation, &published, &lanes),
            capture,
        ));
        fs::write(directory.path().join("lib.rs"), "pub fn first() {}\n")?;
        let epoch = validation.observe_paths([rift_core::ProjectPath::new("lib.rs")?])?;
        let first = published_from(&validation, &published, epoch).await?;
        let second = published_from(&validation, &published, epoch + 1).await?;
        validation.cancellation.cancel();
        supervisor.await?;

        assert_eq!(
            first.epoch, epoch,
            "the first capture publishes its own epoch"
        );
        assert_eq!(declarations_named(&first, "first")?, 1);
        assert_eq!(declarations_named(&first, "other0")?, 0);
        assert_eq!(
            second.epoch,
            epoch + 1,
            "the next capture folds in one change"
        );
        assert_eq!(declarations_named(&second, "first")?, 1);
        assert_eq!(declarations_named(&second, "other0")?, 1);
        assert_eq!(declarations_named(&second, "other1")?, 0);
        Ok(())
    }

    /// A selected file is rewritten under the batch's capture read. The batch still
    /// publishes what it prepared under its own epoch, behind the observation of that
    /// file, and the supervisor's next rebuild folds in what the file holds.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_file_rewritten_throughout_preparation_leaves_the_batch_published() -> TestResult {
        let directory = pinned_workspace()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub struct Beacon;\n")?;
        fs::write(root.join("moving.rs"), "pub fn moving() {}\n")?;
        let (context, invalidations) = initial_preparation_context(root)?;
        let validation = Arc::clone(&context.validation);
        let state = Arc::clone(&context.published);
        let initial = super::discover_initial_workspace(&context)
            .await?
            .ok_or("initial discovery was cancelled")?;
        let epoch = validation.observed_epoch();
        let moving = root.join("moving.rs");
        let rewrites = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let rewritten = Arc::clone(&rewrites);
        // The startup read is rewritten under too, so the capture meets a moved stat and
        // reads the file; the second rewrite lands under that capture read.
        let first = moving.clone();
        rift_index::on_catalog_read(
            &moving,
            Box::new(move || {
                fs::write(&first, "pub fn moved() {}\npub fn again() {}\n")
                    .expect("the rewrite under the startup read must land");
            }),
        );
        let second = moving.clone();
        rift_index::on_capture_read(
            &moving,
            Box::new(move || {
                fs::write(&second, "pub fn settled() {}\n")
                    .expect("the rewrite under the capture read must land");
                rewritten.fetch_add(1, Ordering::SeqCst);
            }),
        );
        let batch = complete_initial_batch(&context, initial);
        let cancellation = validation.cancellation.clone();
        let prepared = tokio::task::spawn_blocking(move || {
            let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
                .capture("warn")
                .install()
                .expect("warning recorder");
            let result = super::prepare_initial_batch(&cancellation, batch);
            let mut warnings = vec![rift_protocol::read::ReadWarning::SourceChanging {
                unit: rift_protocol::identity::SourceAddress::parse(
                    "rift://source?namespace=local&path=moving.rs",
                )
                .expect("source"),
                detail: "moving.rs kept changing. Add it to `source.exclude`.".to_owned(),
            }];
            for _ in 0..2 {
                crate::output::record_warnings(&mut warnings);
                assert_eq!(warnings.len(), 1);
            }
            let records = drain.queued_records();
            let omissions = records
                .iter()
                .filter(|record| {
                    record.fields().contains("moving.rs")
                        && record.fields().contains("source.exclude")
                })
                .collect::<Vec<_>>();
            assert_eq!(omissions.len(), 1);
            assert_eq!(omissions[0].operation(), "index.build");
            result
        })
        .await?;
        let outcome = prepared?.0;
        assert_eq!(
            rewrites.load(Ordering::SeqCst),
            1,
            "the capture read the file"
        );
        assert_eq!(outcome, RebuildOutcome::Published);
        let current = Arc::clone(&state.read().await.current);
        assert_eq!(current.epoch, epoch, "the batch publishes its own epoch");
        assert!(validation.observed_epoch() > epoch, "the file is observed");
        assert_eq!(
            validation.superseded_after(current.epoch),
            Some(validation.observed_epoch()),
            "the publication is marked behind"
        );
        assert!(current.preparation.is_none(), "the batch is complete");
        assert_eq!(declarations_named(&current, "Beacon")?, 1);
        let path = rift_core::ProjectPath::new("moving.rs")?;
        let warning = current.reads.file_warning(&path).ok_or("moving source")?;
        assert!(warning.reason().contains("source.exclude"));
        assert_eq!(declarations_named(&current, "moving")?, 0);

        validation.observe_paths([path])?;
        let cold = published_facts(stable_candidate(root, 0)?.as_ref())?;
        let watcher = super::unwatched(root, &validation)?;
        let supervisor = tokio::spawn(super::run_index_supervisor(watcher, invalidations, context));
        let published = publication_matching(&state, &validation, &cold.held_bytes).await;
        validation.cancellation.cancel();
        tokio::time::timeout(Duration::from_secs(5), supervisor).await??;
        assert_eq!(published_facts(published?.as_ref())?, cold);
        Ok(())
    }

    // A Rayon capture runs outside Tokio. A paused clock can jump to the
    // deadline while the first capture is still running.
    #[tokio::test]
    async fn supervisor_records_a_superseded_rebuild_with_both_epochs() -> TestResult {
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let directory = pinned_workspace()?;
        fs::write(directory.path().join("lib.rs"), "pub fn before() {}\n")?;
        let (validation, invalidations) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let published = Arc::new(RwLock::new(IndexState {
            current: stable_candidate(directory.path(), 0)?,
            failure: None,
        }));
        let watcher = unwatched(directory.path(), &validation)?;
        let lanes = WorkerLanes::isolated(1);
        let observing = Arc::clone(&validation);
        let captures = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&captures);
        // The first capture meets a later observation that names no path, the one kind
        // that stops a running capture; every later capture runs undisturbed.
        let capture = move |root: &std::path::Path,
                            limits: WorkspaceIndexLimits,
                            request: &RebuildRequest| {
            if counted.fetch_add(1, Ordering::SeqCst) == 0 {
                fs::write(root.join("other.rs"), "pub fn other() {}\n")
                    .expect("the later source must land");
                observing.observe_whole_workspace()?;
            }
            build_workspace_candidate(root, limits, request)
        };
        let supervisor = tokio::spawn(super::run_index_supervisor_with(
            watcher,
            invalidations,
            cancellation_context(directory.path(), &validation, &published, &lanes),
            capture,
        ));
        fs::write(directory.path().join("lib.rs"), "pub fn first() {}\n")?;
        let epoch = validation.observe_paths([rift_core::ProjectPath::new("lib.rs")?])?;
        let current = tokio::time::timeout(LANE_WAIT_MAX, async {
            loop {
                let changed = validation.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                let current = published.read().await.snapshot().0;
                if current.epoch > epoch {
                    return current;
                }
                changed.await;
            }
        })
        .await
        .map_err(|_| "the rebuild after the superseded one must publish")?;
        validation.cancellation.cancel();
        supervisor.await?;

        assert_eq!(current.epoch, epoch + 1);
        assert_eq!(declarations_named(&current, "first")?, 1);
        assert_eq!(declarations_named(&current, "other")?, 1);
        assert_eq!(captures.load(Ordering::SeqCst), 2);
        let records = drain.queued_records();
        let superseded: Vec<_> = records
            .iter()
            .filter(|record| record.message() == "index rebuild superseded")
            .collect();
        assert_eq!(
            superseded.len(),
            1,
            "one record for the one superseded rebuild"
        );
        assert_eq!(superseded[0].component(), "index");
        assert_eq!(superseded[0].operation(), "index.build");
        let fields: serde_json::Value = serde_json::from_str(superseded[0].fields())?;
        assert_eq!(fields["epoch"], epoch.to_string());
        assert_eq!(fields["observed_epoch"], (epoch + 1).to_string());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn supervisor_marks_the_watch_unhealthy_when_blocking_work_is_gone() -> TestResult {
        let directory = pinned_workspace()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let (validation, invalidations) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let current = stable_candidate(directory.path(), 0)?;
        let published = Arc::new(RwLock::new(IndexState {
            current,
            failure: None,
        }));
        let watcher = unwatched(directory.path(), &validation)?;
        let lanes = crate::blocking::WorkerLanes::isolated(1);
        lanes.collection.operations.close();
        let supervisor = tokio::spawn(super::run_index_supervisor(
            watcher,
            invalidations,
            super::IndexSupervisorContext {
                context_reader: super::workspace_context_reader(),
                peers: None,
                root: directory.path().to_path_buf(),
                limits: WorkspaceIndexLimits::default(),
                published: Arc::clone(&published),

                validation: Arc::clone(&validation),
                lanes,
                population: None,
                lexical: None,
            },
        ));
        let notified = validation.changed.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        validation
            .observe_whole_workspace()
            .map_err(|error| format!("observation must land: {error:?}"))?;
        notified.as_mut().await;
        assert!(
            validation.watch_failed.load(Ordering::Acquire),
            "a supervisor that cannot run collection work must mark the watch unhealthy"
        );
        validation.cancellation.cancel();
        supervisor.await?;
        Ok(())
    }

    /// A held watcher release cannot hold the supervisor's async task.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn watch_release_does_not_block_the_supervisor() -> TestResult {
        const WAIT_MAX: Duration = Duration::from_secs(3);
        struct HeldWatcher {
            started: Option<tokio::sync::oneshot::Sender<()>>,
            release: std::sync::mpsc::Receiver<()>,
            ended: Option<tokio::sync::oneshot::Sender<()>>,
        }
        impl Drop for HeldWatcher {
            fn drop(&mut self) {
                let _ = self.started.take().expect("one watcher release").send(());
                self.release
                    .recv_timeout(WAIT_MAX * 3)
                    .expect("the test releases the watcher");
                let _ = self.ended.take().expect("one watcher completion").send(());
            }
        }
        let (validation, _invalidations) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let (started, waiting) = tokio::sync::oneshot::channel();
        let (release, held) = std::sync::mpsc::sync_channel(1);
        let (ended, finished) = tokio::sync::oneshot::channel();
        let watcher = HeldWatcher {
            started: Some(started),
            release: held,
            ended: Some(ended),
        };
        let watch = super::WatchRunning::new(watcher, &validation);
        let mut task = tokio::spawn(async move { drop(watch) });
        tokio::time::timeout(WAIT_MAX, waiting).await??;
        let stopped = tokio::time::timeout(WAIT_MAX, &mut task).await;
        release.send(())?;
        tokio::time::timeout(WAIT_MAX, finished).await??;
        if stopped.is_err() {
            tokio::time::timeout(WAIT_MAX, task).await??;
        }
        stopped.map_err(|_| "the supervisor waited for the watcher release")??;
        Ok(())
    }

    /// Waits until the native watcher told `validation` of a change past `epoch`, and answers
    /// the new epoch. Every try writes `path` again.
    async fn native_change(
        validation: &IndexValidation,
        path: &std::path::Path,
        epoch: u64,
    ) -> TestResult<u64> {
        // Thirty seconds: the system can start a watch late while it is busy.
        const TRIES_MAX: usize = 600;
        for number in 0..TRIES_MAX {
            fs::write(path, format!("pub fn change_{epoch}_{number}() {{}}\n"))?;
            wait_for_lane_poll().await;
            let observed = validation.observed_epoch.load(Ordering::Acquire);
            if observed > epoch {
                return Ok(observed);
            }
        }
        Err("the native watcher told of no change".into())
    }

    /// A stopped workspace takes no event of its watcher, which still runs while the system
    /// holds its release. A workspace opened on the same folder meanwhile gets every change
    /// from its own watcher.
    #[tokio::test]
    async fn a_watcher_that_waits_for_its_release_tells_only_the_new_workspace() -> TestResult {
        let directory = pinned_workspace()?;
        let file = directory.path().join("lib.rs");
        fs::write(&file, "pub fn beacon() {}\n")?;
        let files_max = WorkspaceIndexLimits::default().files_max();
        let (stopped, _stopped_invalidations) = IndexValidation::new(files_max);
        let watcher = super::workspace_watcher(directory.path(), &stopped)?;
        native_change(&stopped, &file, 0).await?;

        let held = super::release_hold::hold();
        stopped.cancellation.cancel();
        super::WatchRunning::new(watcher, &stopped).shutdown();
        assert!(
            super::release_hold::unreleased() >= 2,
            "the watcher waits behind the held release"
        );
        let last = stopped.observed_epoch.load(Ordering::Acquire);

        let (opened, _opened_invalidations) = IndexValidation::new(files_max);
        let _watcher = super::workspace_watcher(directory.path(), &opened)?;
        let first = native_change(&opened, &file, 0).await?;
        // The second change comes after the old watcher had its turn on the first.
        native_change(&opened, &file, first).await?;
        assert_eq!(
            stopped.observed_epoch.load(Ordering::Acquire),
            last,
            "the stopped workspace takes no event"
        );
        drop(held);
        Ok(())
    }

    /// A supervisor records its end before the end of its watch.
    #[tokio::test(start_paused = true)]
    async fn a_supervisor_that_ends_records_that_its_watch_stopped() -> TestResult {
        let directory = pinned_workspace()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let (validation, invalidations) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let current = stable_candidate(directory.path(), 0)?;
        let published = Arc::new(RwLock::new(IndexState {
            current,
            failure: None,
        }));
        let watcher = unwatched(directory.path(), &validation)?;
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let supervisor = tokio::spawn(super::run_index_supervisor(
            watcher,
            invalidations,
            super::IndexSupervisorContext {
                context_reader: super::workspace_context_reader(),
                peers: None,
                root: directory.path().to_path_buf(),
                limits: WorkspaceIndexLimits::default(),
                published,
                validation: Arc::clone(&validation),
                lanes: crate::blocking::WorkerLanes::isolated(1),
                population: None,
                lexical: None,
            },
        ));
        validation.cancellation.cancel();
        supervisor.await?;
        drop(recorder);

        let records = drain.queued_records();
        let position = |message: &str| {
            records
                .iter()
                .position(|record| record.message() == message)
                .ok_or(format!("a record says {message}: {records:?}"))
        };
        let supervisor_stopped = position(
            "the index supervisor stopped; no further snapshot publishes in this process",
        )?;
        let watch_stopped = position("index watch stopped")?;
        assert!(supervisor_stopped < watch_stopped, "{records:?}");
        let stopped = &records[watch_stopped];
        assert_eq!(stopped.level(), "info");
        assert_eq!(stopped.component(), "index");
        assert_eq!(stopped.operation(), "index.supervisor");
        Ok(())
    }

    #[test]
    fn rebuild_acceptance_fails_after_watcher_failure() {
        let (validation, receiver) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        drop(receiver);
        let _ = validation.observe_watch_failure();
        let error = super::accept_rebuild(&validation)
            .expect_err("a failed watcher must refuse rebuild acceptance");
        assert_eq!(error.slug(), errors::server::read_unavailable::SLUG);
        assert_eq!(
            error.mcp().wire_error(wire::ErrorPhase::Read).code,
            wire::ErrorCode::TemporarilyUnavailable
        );
    }

    #[tokio::test(start_paused = true)]
    async fn supervisor_records_rebuild_failure_and_notifies_waiters() -> TestResult {
        let (_recorder, _drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let directory = pinned_workspace()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let (validation, invalidations) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let current = stable_candidate(directory.path(), 0)?;
        let published = Arc::new(RwLock::new(IndexState {
            current,
            failure: None,
        }));
        let watcher = unwatched(directory.path(), &validation)?;
        let supervisor = tokio::spawn(super::run_index_supervisor(
            watcher,
            invalidations,
            super::IndexSupervisorContext {
                context_reader: super::workspace_context_reader(),
                peers: None,
                root: directory.path().join("vanished"),
                limits: WorkspaceIndexLimits::default(),
                published: Arc::clone(&published),

                validation: Arc::clone(&validation),
                lanes: crate::blocking::WorkerLanes::isolated(2),
                population: None,
                lexical: None,
            },
        ));
        let notified = validation.changed.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let epoch = validation
            .observe_whole_workspace()
            .map_err(|error| format!("observation must land: {error:?}"))?;
        notified.as_mut().await;
        let state = published.read().await;
        let (_, failure) = state.snapshot();
        drop(state);
        let (failed_epoch, error) = failure.ok_or("rebuild failure must be recorded")?;
        assert_eq!(failed_epoch, epoch);
        // A vanished root refuses at canonical-root resolution.
        assert_eq!(error.slug(), errors::index::workspace_invalid_root::SLUG);
        assert_eq!(
            error.mcp().wire_error(wire::ErrorPhase::Read).code,
            wire::ErrorCode::ConfigurationInvalid
        );
        validation.cancellation.cancel();
        supervisor.await?;
        Ok(())
    }

    /// How many declarations named `name` one snapshot answers.
    fn declarations_named(published: &PublishedWorkspace, name: &str) -> TestResult<usize> {
        let index = published.reads.workspace_index();
        Ok(index.symbols(name)?.len())
    }

    /// The startup record names the installed epoch after every selected file is prepared.
    #[test]
    fn startup_publication_is_recorded_once_after_complete_preparation() -> TestResult {
        let directory = pinned_workspace()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        let (context, _invalidations) = initial_preparation_context(root)?;
        let partial = Arc::clone(&context.published.blocking_read().current);
        let complete = stable_candidate(root, 0)?;
        // At info: the snapshot's uncontended write hold closes at debug on every publish.
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("info")
            .install()?;
        let publish = |candidate| {
            super::publish_preparation_after(
                root,
                &context.published,
                &context.validation,
                candidate,
                None,
            )
        };

        assert_eq!(publish(&partial), RebuildOutcome::Published);
        assert!(drain.queued_records().is_empty());
        let epoch = context
            .validation
            .observe_paths([rift_core::ProjectPath::new("lib.rs")?])?;
        assert_eq!(publish(&complete), RebuildOutcome::Published);
        let records = drain.queued_records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].component(), "index");
        assert_eq!(records[0].operation(), "index.publish");
        assert_eq!(records[0].message(), "index snapshot published");
        let fields: serde_json::Value = serde_json::from_str(records[0].fields())?;
        assert_eq!(fields["trigger"], "startup");
        assert_eq!(fields["epoch"], epoch.to_string());
        let published = context.published.blocking_read();
        assert!(published.current.preparation.is_none());
        assert_eq!(published.current.epoch, epoch);
        drop(published);
        assert_eq!(publish(&complete), RebuildOutcome::Superseded);
        assert!(drain.queued_records().is_empty());
        Ok(())
    }

    /// A preparation batch short of the whole index, superseded by whole-workspace work,
    /// publishes nothing and records `index preparation superseded` once, naming the
    /// epochs and the `rescan` trigger the supervisor's next rebuild runs under.
    #[test]
    fn superseded_preparation_emits_no_startup_publication() -> TestResult {
        let directory = pinned_workspace()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        let (context, _invalidations) = initial_preparation_context(root)?;
        let partial = Arc::clone(&context.published.blocking_read().current);
        assert!(
            partial.preparation.is_some(),
            "the batch is short of the whole index"
        );
        let observed_epoch = context.validation.observe_whole_workspace()?;
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("info")
            .install()?;

        assert_eq!(
            super::publish_preparation_after(
                root,
                &context.published,
                &context.validation,
                &partial,
                None,
            ),
            RebuildOutcome::Superseded
        );
        assert!(
            context
                .published
                .blocking_read()
                .current
                .preparation
                .is_some()
        );
        let records = drain.queued_records();
        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(records[0].level(), "info");
        assert_eq!(records[0].component(), "index");
        assert_eq!(records[0].operation(), "index.build");
        assert_eq!(records[0].message(), "index preparation superseded");
        let fields: serde_json::Value = serde_json::from_str(records[0].fields())?;
        assert_eq!(fields["epoch"], partial.epoch.to_string(), "{fields}");
        assert_eq!(
            fields["observed_epoch"],
            observed_epoch.to_string(),
            "{fields}"
        );
        assert_eq!(fields["trigger"], "rescan", "{fields}");
        Ok(())
    }

    /// The complete preparation batch publishes behind whole-workspace work: the index it
    /// prepared is the one the whole capture then shares, and the publication answers no
    /// observation, so the capture is still owed.
    #[test]
    fn complete_preparation_publishes_behind_whole_workspace_work() -> TestResult {
        let directory = pinned_workspace()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        let (context, _invalidations) = initial_preparation_context(root)?;
        let complete = stable_candidate(root, 0)?;
        let observed_epoch = context.validation.observe_whole_workspace()?;

        assert_eq!(
            super::publish_preparation_after(
                root,
                &context.published,
                &context.validation,
                &complete,
                None,
            ),
            RebuildOutcome::Published
        );
        assert!(Arc::ptr_eq(
            &context.published.blocking_read().current,
            &complete
        ));
        assert!(
            context.validation.locked_pending().is_unscoped(),
            "the whole capture is still owed"
        );
        assert!(
            context.validation.observed_epoch() > observed_epoch.max(complete.epoch),
            "no read meets the publication as the current tree"
        );
        Ok(())
    }

    #[tokio::test]
    async fn preparation_worker_records_only_successful_startup_publication() -> TestResult {
        for (missing, cancelled) in [(false, false), (true, false), (false, true)] {
            let directory = pinned_workspace()?;
            let root = directory.path();
            fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
            let (context, _invalidations) = initial_preparation_context(root)?;
            let initial = super::discover_initial_workspace(&context)
                .await?
                .ok_or("initial discovery was cancelled")?;
            if missing {
                fs::remove_file(root.join("lib.rs"))?;
            }
            let cancellation = context.validation.cancellation.clone();
            if cancelled {
                cancellation.cancel();
            }
            let batch = complete_initial_batch(&context, initial);
            // The blocking thread does not inherit this thread's default subscriber:
            // the closure installs its own recorder and hands its drain back.
            let (outcome, mut drain) = tokio::task::spawn_blocking(move || {
                let (recorder, drain) = rift_tracing::ScopedRecorder::builder().install()?;
                let outcome = super::prepare_initial_batch(&cancellation, batch);
                drop(recorder);
                Ok::<_, rift_tracing::LogFilterError>((outcome, drain))
            })
            .await??;
            let publications = drain
                .queued_records()
                .into_iter()
                .filter(|record| record.operation() == "index.publish")
                .collect::<Vec<_>>();
            if missing || cancelled {
                assert!(outcome.is_err());
                assert!(context.published.read().await.current.preparation.is_some());
                assert!(publications.is_empty());
            } else {
                assert_eq!(outcome?.0, RebuildOutcome::Published);
                assert!(context.published.read().await.current.preparation.is_none());
                assert_eq!(publications.len(), 1);
                let fields: serde_json::Value = serde_json::from_str(publications[0].fields())?;
                assert_eq!(fields["trigger"], "startup");
            }
        }
        Ok(())
    }

    /// Native events delivered after the empty startup publication and before the complete
    /// batch publishes, in the order the macOS stream delivered them. The capture boundary's
    /// `.rift` writes stay below the hard floor: the epoch holds and the preparation
    /// publishes the tree. A `Create(Folder)` for `src` also permits publication when
    /// the complete batch already captured that directory. Publication facts must equal
    /// an independent cold build without discarding the captured batch.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn directory_events_during_preparation_publish_only_the_captured_tree() -> TestResult {
        for directory_event in [false, true] {
            let directory = pinned_workspace()?;
            let root = directory.path();
            fs::create_dir(root.join("src"))?;
            fs::write(root.join("src/lib.rs"), "pub struct Beacon;\n")?;
            fs::write(root.join("README.md"), "See [Beacon](src/lib.rs#Beacon).\n")?;
            let (context, invalidations) = initial_preparation_context(root)?;
            let validation = Arc::clone(&context.validation);
            let state = Arc::clone(&context.published);
            let roots = super::WatchRoots::resolve(root)?;
            let initial = super::discover_initial_workspace(&context)
                .await?
                .ok_or("initial discovery was cancelled")?;

            let state_directory = roots.canonical().join(".rift");
            let boundary = state_directory.join(".tmpEa4R8n");
            for event in [
                Event::new(EventKind::Create(CreateKind::Folder)).add_path(state_directory),
                Event::new(EventKind::Create(CreateKind::File)).add_path(boundary.clone()),
                Event::new(EventKind::Remove(RemoveKind::File)).add_path(boundary),
            ] {
                super::report_watch_outcome(&roots, &validation, Ok(event));
            }
            assert_eq!(
                validation.observed_epoch(),
                0,
                "`.rift` events move no epoch"
            );
            let batch = complete_initial_batch(&context, initial);
            if directory_event {
                let event = Event::new(EventKind::Create(CreateKind::Folder))
                    .add_path(roots.canonical().join("src"));
                super::report_watch_outcome(&roots, &validation, Ok(event));
                assert_eq!(validation.observed_epoch(), 1);
            }

            let cold = published_facts(stable_candidate(root, 0)?.as_ref())?;
            let cancellation = validation.cancellation.clone();
            // The blocking thread does not inherit this thread's default subscriber:
            // the closure installs its own recorder and hands its drain back.
            let (outcome, mut drain) = tokio::task::spawn_blocking(move || {
                let (recorder, drain) = rift_tracing::ScopedRecorder::builder()
                    .capture("rift_mcp=info")
                    .install()?;
                let outcome = super::prepare_initial_batch(&cancellation, batch);
                drop(recorder);
                Ok::<_, rift_tracing::LogFilterError>((outcome, drain))
            })
            .await??;
            let records = drain
                .queued_records()
                .into_iter()
                .filter(|record| matches!(record.operation(), "index.build" | "index.publish"))
                .map(|record| record.message().to_owned())
                .collect::<Vec<_>>();
            assert_eq!(outcome?.0, RebuildOutcome::Published);
            assert_eq!(records, ["index snapshot published"]);

            let watcher = super::unwatched(root, &validation)?;
            let supervisor =
                tokio::spawn(super::run_index_supervisor(watcher, invalidations, context));
            let published = publication_matching(&state, &validation, &cold.held_bytes).await;
            validation.cancellation.cancel();
            tokio::time::timeout(Duration::from_secs(5), supervisor).await??;
            let published = published?;
            assert!(published.preparation.is_none());
            assert_eq!(published.epoch, u64::from(directory_event));
            assert_eq!(
                published_facts(&published)?,
                cold,
                "startup publication facts must equal an independent cold build"
            );
        }
        Ok(())
    }

    /// A source added after discovery leaves the complete batch published behind: under
    /// its own epoch, without the new file, with the stale signal raised. The next pass
    /// publishes the new file.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_source_added_after_discovery_publishes_behind_and_the_next_pass_adds_it()
    -> TestResult {
        let directory = pinned_workspace()?;
        let root = directory.path();
        fs::create_dir(root.join("src"))?;
        fs::write(root.join("src/lib.rs"), "pub struct Beacon;\n")?;
        let (context, invalidations) = initial_preparation_context(root)?;
        let validation = Arc::clone(&context.validation);
        let state = Arc::clone(&context.published);
        let roots = super::WatchRoots::resolve(root)?;
        let initial = super::discover_initial_workspace(&context)
            .await?
            .ok_or("initial discovery was cancelled")?;
        fs::write(root.join("src/new.rs"), "pub struct Arrived;\n")?;
        super::report_watch_outcome(
            &roots,
            &validation,
            Ok(Event::new(EventKind::Create(CreateKind::Folder))
                .add_path(roots.canonical().join("src"))),
        );
        let cold = published_facts(stable_candidate(root, 0)?.as_ref())?;
        let epoch = validation.observed_epoch();
        let batch = complete_initial_batch(&context, initial);
        let cancellation = validation.cancellation.clone();
        let outcome =
            tokio::task::spawn_blocking(move || super::prepare_initial_batch(&cancellation, batch))
                .await??
                .0;
        assert_eq!(outcome, RebuildOutcome::Published);
        let behind = Arc::clone(&state.read().await.current);
        assert_eq!(behind.epoch, epoch, "the batch publishes its own epoch");
        assert!(behind.preparation.is_none(), "the batch is complete");
        assert_eq!(declarations_named(&behind, "Beacon")?, 1);
        assert_eq!(declarations_named(&behind, "Arrived")?, 0);
        assert_eq!(
            validation.superseded_after(epoch),
            Some(epoch + 1),
            "the publication is marked behind the moved selection"
        );
        assert!(validation.locked_pending().covers_whole_workspace());
        let watcher = super::unwatched(root, &validation)?;
        let supervisor = tokio::spawn(super::run_index_supervisor(watcher, invalidations, context));
        let published = publication_matching(&state, &validation, &cold.held_bytes).await;
        validation.cancellation.cancel();
        tokio::time::timeout(Duration::from_secs(5), supervisor).await??;
        assert_eq!(published_facts(published?.as_ref())?, cold);
        Ok(())
    }

    /// A file appears after discovery and no observation reports it yet. The complete
    /// batch still publishes what it selected under its own epoch, asks for the whole
    /// workspace, and raises the stale signal.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_selection_that_moved_unobserved_leaves_the_complete_batch_published() -> TestResult {
        let directory = pinned_workspace()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub struct Beacon;\n")?;
        let (context, _invalidations) = initial_preparation_context(root)?;
        let validation = Arc::clone(&context.validation);
        let state = Arc::clone(&context.published);
        let initial = super::discover_initial_workspace(&context)
            .await?
            .ok_or("initial discovery was cancelled")?;
        let epoch = validation.observed_epoch();
        fs::write(root.join("new.rs"), "pub struct Arrived;\n")?;
        let batch = complete_initial_batch(&context, initial);
        let cancellation = validation.cancellation.clone();
        let outcome =
            tokio::task::spawn_blocking(move || super::prepare_initial_batch(&cancellation, batch))
                .await??
                .0;
        assert_eq!(outcome, RebuildOutcome::Published);
        let current = Arc::clone(&state.read().await.current);
        assert_eq!(current.epoch, epoch, "the batch publishes its own epoch");
        assert!(current.preparation.is_none(), "the batch is complete");
        assert_eq!(declarations_named(&current, "Beacon")?, 1);
        assert_eq!(declarations_named(&current, "Arrived")?, 0);
        assert_eq!(validation.observed_epoch(), epoch + 1);
        assert_eq!(validation.superseded_after(epoch), Some(epoch + 1));
        assert!(
            validation.locked_pending().covers_whole_workspace(),
            "the moved selection is owed a whole capture"
        );
        Ok(())
    }

    /// Ignore rules that move during the first build refuse its index. No event names them,
    /// because the watcher starts after the build, so the build itself leaves the whole
    /// workspace owed and the supervisor publishes the index under the new rules.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_first_build_its_rules_outran_leaves_the_whole_workspace_owed() -> TestResult {
        let directory = pinned_workspace()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub struct Beacon;\n")?;
        fs::write(root.join(".gitignore"), "old.tmp\n")?;
        let (context, invalidations) = initial_preparation_context(root)?;
        let validation = Arc::clone(&context.validation);
        let state = Arc::clone(&context.published);
        let initial = super::discover_initial_workspace(&context)
            .await?
            .ok_or("initial discovery was cancelled")?;
        fs::write(root.join(".gitignore"), "future.rs\n")?;
        super::prepare_initial_workspace_from(&context, initial).await?;
        assert!(
            state.read().await.current.preparation.is_some(),
            "an index of the old rules is not published"
        );
        assert!(validation.locked_pending().is_unscoped());

        let cold = published_facts(stable_candidate(root, 0)?.as_ref())?;
        let watcher = super::unwatched(root, &validation)?;
        let supervisor = tokio::spawn(super::run_index_supervisor(watcher, invalidations, context));
        let published = publication_matching(&state, &validation, &cold.held_bytes).await;
        validation.cancellation.cancel();
        tokio::time::timeout(Duration::from_secs(30), supervisor).await??;
        assert_eq!(published_facts(published?.as_ref())?, cold);
        Ok(())
    }

    /// Changed rules must replace the retained policy even when selected paths stay equal.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn startup_preparation_rejects_changed_inclusion_rules() -> TestResult {
        let directory = pinned_workspace()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub struct Beacon;\n")?;
        fs::write(root.join(".gitignore"), "old.tmp\n")?;
        let (context, invalidations) = initial_preparation_context(root)?;
        let validation = Arc::clone(&context.validation);
        let state = Arc::clone(&context.published);
        let roots = super::WatchRoots::resolve(root)?;
        let initial = super::discover_initial_workspace(&context)
            .await?
            .ok_or("initial discovery was cancelled")?;
        fs::write(root.join(".gitignore"), "future.rs\n")?;
        super::report_watch_outcome(
            &roots,
            &validation,
            Ok(Event::new(EventKind::Modify(ModifyKind::Any))
                .add_path(roots.canonical().join(".gitignore"))),
        );
        let cold = published_facts(stable_candidate(root, 0)?.as_ref())?;
        let batch = complete_initial_batch(&context, initial);
        let cancellation = validation.cancellation.clone();
        let outcome =
            tokio::task::spawn_blocking(move || super::prepare_initial_batch(&cancellation, batch))
                .await??
                .0;
        assert_eq!(outcome, RebuildOutcome::Superseded);
        let watcher = super::unwatched(root, &validation)?;
        let supervisor = tokio::spawn(super::run_index_supervisor(watcher, invalidations, context));
        let published = publication_matching(&state, &validation, &cold.held_bytes).await;
        validation.cancellation.cancel();
        tokio::time::timeout(Duration::from_secs(5), supervisor).await??;
        let published = published?;
        assert_eq!(published_facts(&published)?, cold);
        fs::write(root.join("future.rs"), "pub struct Hidden;\n")?;
        assert!(
            !published
                .source_policy
                .as_ref()
                .ok_or("a filesystem publication must retain its source policy")?
                .visible(&roots.canonical().join("future.rs")),
            "the replacement policy must exclude future files under its current rules"
        );
        Ok(())
    }

    /// The complete batch's publication reads its cancellation at two points: before it
    /// starts and before the visible file states. It reads no dependency context, so the two
    /// checks that guarded that read are gone with it; the read that follows the
    /// publication observes its own cancellation. A cancellation seen at either check
    /// answers `rift.server.read_cancelled` and builds no publication.
    #[tokio::test]
    async fn complete_publication_answers_cancelled_at_each_of_its_checks() -> TestResult {
        use std::sync::atomic::AtomicUsize;

        /// The checks one uncancelled build reads.
        const CHECKS: usize = 2;
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        fs::write(
            root.join("rift.toml"),
            "[dependencies]\nresolution = \"static\"\n",
        )?;
        for cancelled_from in 0..=CHECKS {
            let (context, _invalidations) = initial_preparation_context(root)?;
            let initial = super::discover_initial_workspace(&context)
                .await?
                .ok_or("initial discovery was cancelled")?;
            let index = initial.preparation.empty_snapshot()?;
            let reads = AtomicUsize::new(0);
            let cancelled = || reads.fetch_add(1, Ordering::Relaxed) >= cancelled_from;
            let built = super::preparation_publication(
                root,
                index,
                Arc::clone(&initial.source_policy),
                &initial.configuration,
                None,
                0,
                &cancelled,
            );
            if cancelled_from < CHECKS {
                let error = built.err().ok_or("a cancelled build publishes nothing")?;
                assert_eq!(
                    error.slug(),
                    errors::server::read_cancelled::SLUG,
                    "cancelled from check {cancelled_from}"
                );
            } else {
                assert!(built.is_ok(), "an uncancelled build completes");
                assert_eq!(reads.load(Ordering::Relaxed), CHECKS);
            }
            assert!(
                context.published.read().await.current.preparation.is_some(),
                "the build itself publishes nothing"
            );
        }
        Ok(())
    }

    /// A dependency context read that does not return keeps no prepared file from being
    /// served: the complete publication stands with a pending context, and the context
    /// arrives as a second publication over the same index.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn prepared_files_publish_before_the_dependency_context_is_read() -> TestResult {
        use rift_server::DependencyContextState;

        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        let (mut context, _invalidations) = initial_preparation_context(root)?;
        let (release, held) = std::sync::mpsc::channel::<()>();
        let held = std::sync::Mutex::new(held);
        let reader = super::workspace_context_reader();
        context.context_reader = Arc::new(move |root, policy, dependencies, cancelled| {
            // Returns when the test releases it or drops the sender.
            let _released = held
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .recv();
            reader(root, policy, dependencies, cancelled)
        });
        let initial = super::discover_initial_workspace(&context)
            .await?
            .ok_or("initial discovery was cancelled")?;
        let prepared = tokio::time::timeout(
            Duration::from_secs(20),
            super::prepare_initial_workspace_from(&context, initial),
        )
        .await;
        let complete = Arc::clone(&context.published.read().await.current);
        let searchable = declarations_named(&complete, "beacon");
        let state = complete.reads.dependency_context_state();
        drop(release);
        prepared.map_err(|_| "preparation waited for the dependency context read")??;
        assert!(complete.preparation.is_none());
        assert_eq!(searchable?, 1, "the files are served during the read");
        assert_eq!(state, DependencyContextState::Pending);

        let known = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let current = Arc::clone(&context.published.read().await.current);
                if current.reads.dependency_context_state() != DependencyContextState::Pending {
                    return current;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        assert!(
            std::ptr::eq(
                known.reads.workspace_index(),
                complete.reads.workspace_index()
            ),
            "the second publication shares the index, no row is built again"
        );
        assert_eq!(known.epoch, complete.epoch);
        assert_eq!(declarations_named(&known, "beacon")?, 1);
        Ok(())
    }

    /// A context reader the test holds: each read counts itself, then waits until the test
    /// releases the reader or the read's own cancellation check answers, and records which.
    struct HeldContextReader {
        released: Arc<std::sync::atomic::AtomicBool>,
        reads: Arc<std::sync::atomic::AtomicUsize>,
        cancelled_reads: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl HeldContextReader {
        fn install(context: &mut super::IndexSupervisorContext) -> Self {
            let held = Self {
                released: Arc::default(),
                reads: Arc::default(),
                cancelled_reads: Arc::default(),
            };
            let (released, reads, cancelled_reads) = (
                Arc::clone(&held.released),
                Arc::clone(&held.reads),
                Arc::clone(&held.cancelled_reads),
            );
            let reader = super::workspace_context_reader();
            context.context_reader = Arc::new(move |root, policy, dependencies, cancelled| {
                reads.fetch_add(1, Ordering::AcqRel);
                while !released.load(Ordering::Acquire) {
                    if cancelled() {
                        cancelled_reads.fetch_add(1, Ordering::AcqRel);
                        return rift_error::errors::server::read_cancelled().fail();
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                reader(root, policy, dependencies, cancelled)
            });
            held
        }

        fn release(&self) {
            self.released.store(true, Ordering::Release);
        }

        /// Holds every read that starts from now on.
        fn hold(&self) {
            self.released.store(false, Ordering::Release);
        }
    }

    impl Drop for HeldContextReader {
        fn drop(&mut self) {
            self.release();
        }
    }

    /// Prepares `root` to its complete publication, which awaits the held context read.
    async fn pending_complete_publication(
        context: &super::IndexSupervisorContext,
    ) -> TestResult<Arc<PublishedWorkspace>> {
        let initial = super::discover_initial_workspace(context)
            .await?
            .ok_or("initial discovery was cancelled")?;
        tokio::time::timeout(
            Duration::from_secs(20),
            super::prepare_initial_workspace_from(context, initial),
        )
        .await
        .map_err(|_| "preparation waited for the dependency context read")??;
        let complete = Arc::clone(&context.published.read().await.current);
        assert!(complete.preparation.is_none());
        assert_eq!(
            complete.reads.dependency_context_state(),
            rift_server::DependencyContextState::Pending
        );
        Ok(complete)
    }

    /// Waits for a current publication whose dependency context is known, on the
    /// notification each publication sends.
    pub(super) async fn known_context_publication(
        context: &super::IndexSupervisorContext,
    ) -> Arc<PublishedWorkspace> {
        loop {
            let changed = context.validation.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let current = Arc::clone(&context.published.read().await.current);
            if current.reads.dependency_context_state()
                != rift_server::DependencyContextState::Pending
            {
                return current;
            }
            changed.await;
        }
    }

    /// Both workers have started a file. Queue a save on the served checkout,
    /// then let just one worker go. It must take the save before another file.
    #[tokio::test]
    async fn a_save_in_another_worktree_runs_between_source_files() -> TestResult {
        use futures_util::FutureExt as _;
        use std::sync::atomic::AtomicUsize;

        let directory = pinned_workspace()?;
        let root = fs::canonicalize(directory.path())?;
        rift_history::fixture::init(&root);
        let path = root.join("lib.rs");
        fs::write(&path, "pub fn before() {}\n")?;
        rift_history::fixture::commit_all(&root, "first");
        let parent = tempfile::tempdir()?;
        let linked = parent.path().join("linked");
        rift_history::fixture::git(
            &root,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                linked.to_str().ok_or("linked path")?,
            ],
        );
        let linked = fs::canonicalize(linked)?;
        let (served, _live) = initial_preparation_context(&root)?;
        super::prepare_initial_workspace(&served).await?;
        let (mut cold, _starting) = initial_preparation_context(&linked)?;
        cold.lanes = served.lanes.clone();

        let started = Arc::new(AtomicUsize::new(0));
        let (entered, mut arrivals) = tokio::sync::mpsc::unbounded_channel();
        for n in 0..32 {
            let file = linked.join(format!("file{n}.rs"));
            fs::write(&file, "fn read() {}\n")?;
            let count = Arc::clone(&started);
            let entered = entered.clone();
            rift_index::on_catalog_read(
                &file,
                Box::new(move || {
                    if count.fetch_add(1, Ordering::SeqCst) < 2 {
                        let (release, paused) = std::sync::mpsc::channel::<()>();
                        if entered.send(release).is_ok() {
                            let _ = paused.recv();
                        }
                    }
                }),
            );
        }
        let preparing = tokio::spawn(async move { super::prepare_initial_workspace(&cold).await });
        let first = tokio::time::timeout(LANE_WAIT_MAX, arrivals.recv())
            .await?
            .ok_or("first read")?;
        let second = tokio::time::timeout(LANE_WAIT_MAX, arrivals.recv())
            .await?
            .ok_or("second read")?;
        fs::write(&path, "pub fn after_save() {}\n")?;
        let at_save = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&at_save);
        rift_index::on_catalog_read(
            &path,
            Box::new(move || observed.store(started.load(Ordering::SeqCst), Ordering::SeqCst)),
        );
        served
            .validation
            .observe_paths([rift_core::ProjectPath::new("lib.rs")?])?;
        let mut save = std::pin::pin!(super::rebuild_workspace(
            &served,
            served.validation.take_pending(),
            super::workspace_capture(),
        ));
        assert!(save.as_mut().now_or_never().is_none());
        drop(second);
        let outcome = tokio::time::timeout(LANE_WAIT_MAX, save).await??;
        assert_eq!(outcome, RebuildOutcome::Published);
        let published = Arc::clone(&served.published.read().await.current);
        assert_eq!(declarations_named(&published, "after_save")?, 1);
        assert_eq!(declarations_named(&published, "before")?, 0);
        drop(first);
        preparing.await??;
        assert_eq!(at_save.load(Ordering::SeqCst), 2);
        Ok(())
    }

    /// The build of a checkout whose pages are read ahead of its sources still owns the
    /// selection it prepared: the complete publication owes no whole capture, and the
    /// whole-workspace check that follows finds the tree unchanged, so it shares the
    /// publication and reads the dependency context no second time.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_whole_workspace_check_after_the_initial_build_reports_the_publication_unchanged()
    -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        fs::write(root.join("other.rs"), "pub fn lantern() {}\n")?;
        // A page that sorts after the sources moves ahead of them when pages are read first.
        fs::write(root.join("z.md"), "# Guide\n")?;
        let (mut context, _invalidations) = initial_preparation_context(root)?;
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let reader = super::workspace_context_reader();
        let counted = Arc::clone(&reads);
        context.context_reader = Arc::new(move |root, policy, dependencies, cancelled| {
            counted.fetch_add(1, Ordering::AcqRel);
            reader(root, policy, dependencies, cancelled)
        });
        let epoch = context.validation.observed_epoch();
        let initial = super::discover_initial_workspace(&context)
            .await?
            .ok_or("initial discovery was cancelled")?;
        super::prepare_initial_workspace_from(&context, initial).await?;
        assert_eq!(
            context.validation.observed_epoch(),
            epoch,
            "the batch owes no whole capture: it still owns the selection it prepared"
        );
        let built = known_context_publication(&context).await;
        assert_eq!(reads.load(Ordering::Acquire), 1);

        context.validation.observe_whole_workspace()?;
        let request = context.validation.take_pending();
        assert_eq!(
            super::rebuild_workspace(&context, request, super::workspace_capture()).await?,
            RebuildOutcome::Unchanged
        );
        let checked = known_context_publication(&context).await;
        assert!(
            std::ptr::eq(
                checked.reads.workspace_index(),
                built.reads.workspace_index()
            ),
            "the check shares the index of the build"
        );
        assert_eq!(
            reads.load(Ordering::Acquire),
            1,
            "the unchanged tree runs no probe again"
        );
        Ok(())
    }

    /// A rebuild that started from the pending publication and publishes after the known
    /// context arrived keeps that context: it changed no input of it, so the workspace
    /// does not fall back to pending, and no second read runs.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rebuild_from_the_pending_publication_keeps_the_context_published_meanwhile()
    -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        let (mut context, _invalidations) = initial_preparation_context(root)?;
        context
            .validation
            .check_context_locks
            .set(|validation| {
                assert!(validation.publication_writer.try_lock().is_ok());
                assert!(validation.publication_lane.try_lock().is_ok());
            })
            .expect("install");
        let reader = HeldContextReader::install(&mut context);
        let pending = pending_complete_publication(&context).await?;

        // A modified file is no input of the context, so the rebuild keeps what it holds.
        fs::write(
            root.join("lib.rs"),
            "pub fn beacon() {}\npub fn extra() {}\n",
        )?;
        context
            .validation
            .observe_paths([ProjectPath::new("lib.rs")?])?;
        let request = context.validation.take_pending();
        let (capture, mut started, release) = held_capture();
        let rebuild = super::rebuild_workspace(&context, request, capture);
        let publish_between = async {
            // The capture holds the pending publication as its base from here on.
            started.recv().await;
            reader.release();
            let known = known_context_publication(&context).await;
            assert_eq!(known.epoch, pending.epoch);
            tokio::task::spawn_blocking(move || release.send(())).await??;
            TestResult::Ok(())
        };
        let (outcome, between) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(20), rebuild),
            publish_between
        );
        between?;
        assert_eq!(outcome??, RebuildOutcome::Published);

        let current = known_context_publication(&context).await;
        assert_eq!(declarations_named(&current, "extra")?, 1);
        assert_eq!(
            reader.reads.load(Ordering::Acquire),
            1,
            "the rebuild carries the known context forward, no second read"
        );
        Ok(())
    }

    /// A context that arrives while a rebuild under another `[dependencies]` table is captured
    /// was read under the table before it, so that rebuild is given a read of its own.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_moved_dependencies_table_takes_no_context_read_under_the_old_one() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        for name in ["beacon", "maple", "cedar", "birch"] {
            let source = format!("pub fn {name}() {{}}\n");
            fs::write(root.join(format!("{name}.rs")), source)?;
        }
        fs::write(root.join("rift.toml"), "")?;
        let (mut context, _invalidations) = initial_preparation_context(root)?;
        let reader = HeldContextReader::install(&mut context);
        pending_complete_publication(&context).await?;

        fs::write(
            root.join("rift.toml"),
            "[dependencies]\nresolution = \"static\"\n",
        )?;
        context
            .validation
            .observe_paths([ProjectPath::new("rift.toml")?])?;
        let request = context.validation.take_pending();
        let (capture, mut started, release) = held_capture();
        let rebuild = super::rebuild_workspace(&context, request, capture);
        let publish_between = async {
            // The capture holds the pending publication as its base from here on.
            started.recv().await;
            reader.release();
            known_context_publication(&context).await;
            tokio::task::spawn_blocking(move || release.send(())).await??;
            TestResult::Ok(())
        };
        let (outcome, between) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(20), rebuild),
            publish_between
        );
        between?;
        assert_eq!(outcome??, RebuildOutcome::Published);

        known_context_publication(&context).await;
        assert_eq!(
            reader.reads.load(Ordering::Acquire),
            2,
            "the context is read again under the table that moved"
        );
        Ok(())
    }

    /// Old ignore rules can fail a dependency read while a capture under the new rules
    /// is under way. The new publication needs its own context.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_moved_ignore_file_takes_no_context_failure_from_the_old_rules() -> TestResult {
        use rift_server::DependencyContextState;

        let directory = pinned_workspace()?;
        let root = fs::canonicalize(directory.path())?;
        for name in ["first", "second", "third", "fourth", "generated"] {
            fs::write(
                root.join(format!("{name}.rs")),
                format!("pub fn {name}() {{}}\n"),
            )?;
        }
        let ignore = root.join(".gitignore");
        fs::write(&ignore, "unrelated.tmp\n")?;
        let (mut context, _invalidations) = initial_preparation_context(&root)?;
        let reader = HeldContextReader::install(&mut context);
        pending_complete_publication(&context).await?;

        fs::write(&ignore, "generated.rs\n")?;
        context.validation.observe_whole_workspace()?;
        let request = context.validation.take_pending();
        let (capture, mut started, release) = held_capture();
        let rebuild = super::rebuild_workspace(&context, request, capture);
        let publish_between = async {
            started.recv().await.ok_or("the capture must start")?;
            reader.release();
            let old = known_context_publication(&context).await;
            tokio::task::spawn_blocking(move || release.send(())).await??;
            assert!(matches!(
                old.reads.dependency_context_state(),
                DependencyContextState::Failed(_)
            ));
            TestResult::Ok(())
        };
        let settled = tokio::time::timeout(Duration::from_secs(20), async {
            let (outcome, between) = tokio::join!(rebuild, publish_between);
            between?;
            assert_eq!(outcome?, RebuildOutcome::Published);
            TestResult::Ok(known_context_publication(&context).await)
        })
        .await??;
        assert_eq!(
            settled.reads.dependency_context_state(),
            DependencyContextState::Known
        );
        assert_eq!(
            settled.reads.workspace_map().packages,
            stable_candidate(&root, 0)?.reads.workspace_map().packages
        );
        Ok(())
    }

    /// While the context read does not return, a full rescan that meets an added source
    /// file and a manifest edit publishes without a read of its own and stays pending.
    /// A rescan awaits a read of its own, so the held read is dropped and the context is
    /// read again for the rescanned publication.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rebuild_publishes_while_the_dependency_context_read_is_held() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        let (mut context, _invalidations) = initial_preparation_context(root)?;
        let reader = HeldContextReader::install(&mut context);
        let pending = pending_complete_publication(&context).await?;

        fs::write(root.join("added.rs"), "pub fn added() {}\n")?;
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"beacon\"\nversion = \"0.1.0\"\n[lib]\npath = \"lib.rs\"\n",
        )?;
        context.validation.observe_whole_workspace()?;
        let request = context.validation.take_pending();
        let outcome = tokio::time::timeout(
            Duration::from_secs(20),
            super::rebuild_workspace(&context, request, super::workspace_capture()),
        )
        .await
        .map_err(|_| "the rebuild waited for the held dependency context read")??;
        assert_eq!(outcome, RebuildOutcome::Published);
        let rebuilt = Arc::clone(&context.published.read().await.current);
        assert_eq!(declarations_named(&rebuilt, "added")?, 1);
        assert_eq!(
            rebuilt.reads.dependency_context_state(),
            rift_server::DependencyContextState::Pending,
            "the rebuild reads no context while one is awaited"
        );

        tokio::time::timeout(Duration::from_secs(20), async {
            while reader.reads.load(Ordering::Acquire) < 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| "no context read started for the rebuilt publication")?;
        assert_eq!(
            reader.cancelled_reads.load(Ordering::Acquire),
            1,
            "the read made for the replaced publication is dropped"
        );
        reader.release();
        let known = known_context_publication(&context).await;
        assert!(
            std::ptr::eq(
                known.reads.workspace_index(),
                rebuilt.reads.workspace_index()
            ),
            "the context is published onto the publication it was read for"
        );
        assert!(known.epoch > pending.epoch);
        assert_eq!(reader.reads.load(Ordering::Acquire), 2);
        Ok(())
    }

    /// While the context read does not return, a source edit rebuilds and publishes, and
    /// the read under way goes on: the edit is no input of the context and adds no
    /// language, so the read answers for the rebuilt publication too. One read runs in
    /// all, and its context is published onto the rebuilt publication.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_source_edit_keeps_the_dependency_context_read_under_way() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        let (mut context, _invalidations) = initial_preparation_context(root)?;
        let reader = HeldContextReader::install(&mut context);
        pending_complete_publication(&context).await?;

        fs::write(
            root.join("lib.rs"),
            "pub fn beacon() {}\npub fn extra() {}\n",
        )?;
        context
            .validation
            .observe_paths([ProjectPath::new("lib.rs")?])?;
        let request = context.validation.take_pending();
        let outcome = tokio::time::timeout(
            Duration::from_secs(20),
            super::rebuild_workspace(&context, request, super::workspace_capture()),
        )
        .await
        .map_err(|_| "the rebuild waited for the held dependency context read")??;
        assert_eq!(outcome, RebuildOutcome::Published);
        let rebuilt = Arc::clone(&context.published.read().await.current);
        assert_eq!(
            rebuilt.reads.dependency_context_state(),
            rift_server::DependencyContextState::Pending
        );
        // The read keeps polling its cancellation check while held.
        tokio::time::sleep(Duration::from_millis(50)).await;

        reader.release();
        let known = known_context_publication(&context).await;
        assert!(
            std::ptr::eq(
                known.reads.workspace_index(),
                rebuilt.reads.workspace_index()
            ),
            "the context is published onto the rebuilt publication"
        );
        assert_eq!(declarations_named(&known, "extra")?, 1);
        assert_eq!(reader.cancelled_reads.load(Ordering::Acquire), 0);
        assert_eq!(reader.reads.load(Ordering::Acquire), 1, "one read in all");
        Ok(())
    }

    /// While the context read does not return, an edit to a project registry setting
    /// rebuilds and publishes, and the held read is dropped: the setting is an input of
    /// the context, so the context is read again for the rebuilt publication.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_registry_setting_edit_starts_a_new_dependency_context_read() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        fs::write(
            root.join(".npmrc"),
            "registry=https://registry.npmjs.org/\n",
        )?;
        let (mut context, _invalidations) = initial_preparation_context(root)?;
        let reader = HeldContextReader::install(&mut context);
        pending_complete_publication(&context).await?;

        fs::write(
            root.join(".npmrc"),
            "registry=https://registry.example/releases/\n",
        )?;
        context
            .validation
            .observe_paths([ProjectPath::new(".npmrc")?])?;
        let request = context.validation.take_pending();
        let outcome = tokio::time::timeout(
            Duration::from_secs(20),
            super::rebuild_workspace(&context, request, super::workspace_capture()),
        )
        .await
        .map_err(|_| "the rebuild waited for the held dependency context read")??;
        assert_eq!(outcome, RebuildOutcome::Published);
        let rebuilt = Arc::clone(&context.published.read().await.current);

        tokio::time::timeout(Duration::from_secs(20), async {
            while reader.reads.load(Ordering::Acquire) < 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| "no context read started for the rebuilt publication")?;
        assert_eq!(
            reader.cancelled_reads.load(Ordering::Acquire),
            1,
            "the read made before the edit is dropped"
        );
        reader.release();
        let known = known_context_publication(&context).await;
        assert!(std::ptr::eq(
            known.reads.workspace_index(),
            rebuilt.reads.workspace_index()
        ));
        assert_eq!(reader.reads.load(Ordering::Acquire), 2);
        Ok(())
    }

    /// Brings `root` to a known dependency context, holds every later context read,
    /// applies `change`, and rebuilds. The rebuild publishes `declared` without waiting
    /// for package facts. The released reader publishes the context on the rebuilt index.
    async fn a_change_after_the_known_context_publishes_under_a_held_read(
        root: &std::path::Path,
        declared: &str,
        change: impl FnOnce(&IndexValidation) -> TestResult,
    ) -> TestResult {
        let (mut context, _invalidations) = initial_preparation_context(root)?;
        let reader = HeldContextReader::install(&mut context);
        pending_complete_publication(&context).await?;
        reader.release();
        known_context_publication(&context).await;
        assert_eq!(reader.reads.load(Ordering::Acquire), 1);
        reader.hold();

        change(&context.validation)?;
        let request = context.validation.take_pending();
        let outcome = tokio::time::timeout(
            Duration::from_secs(20),
            super::rebuild_workspace(&context, request, super::workspace_capture()),
        )
        .await
        .map_err(|_| "the rebuild waited for the held dependency context read")??;
        assert_eq!(outcome, RebuildOutcome::Published);
        let rebuilt = Arc::clone(&context.published.read().await.current);
        assert_eq!(declarations_named(&rebuilt, declared)?, 1);
        assert_eq!(
            rebuilt.reads.dependency_context_state(),
            rift_server::DependencyContextState::Pending,
            "the rebuild reads no context"
        );
        tokio::time::timeout(Duration::from_secs(20), async {
            while reader.reads.load(Ordering::Acquire) < 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| "no context read started for the rebuilt publication")?;
        reader.release();
        let known = known_context_publication(&context).await;
        assert!(
            std::ptr::eq(
                known.reads.workspace_index(),
                rebuilt.reads.workspace_index()
            ),
            "the context is published onto the rebuilt publication"
        );
        assert_eq!(reader.reads.load(Ordering::Acquire), 2);
        assert_eq!(reader.cancelled_reads.load(Ordering::Acquire), 0);
        Ok(())
    }

    /// After the context is known, a lockfile edit beside a source edit publishes the
    /// source change while the new context read is held.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lockfile_edit_after_the_known_context_publishes_under_a_held_read() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"beacon\"\nversion = \"0.1.0\"\n[lib]\npath = \"lib.rs\"\n",
        )?;
        fs::write(root.join("Cargo.lock"), "version = 4\n")?;
        a_change_after_the_known_context_publishes_under_a_held_read(root, "extra", |validation| {
            fs::write(
                root.join("lib.rs"),
                "pub fn beacon() {}\npub fn extra() {}\n",
            )?;
            fs::write(
                root.join("Cargo.lock"),
                "version = 4\n\n[[package]]\nname = \"beacon\"\nversion = \"0.1.0\"\n",
            )?;
            validation
                .observe_paths([ProjectPath::new("Cargo.lock")?, ProjectPath::new("lib.rs")?])?;
            Ok(())
        })
        .await
    }

    /// After the context is known, the first file of a language publishes while the
    /// context read that names its standard library is held.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_first_file_of_a_language_after_the_known_context_publishes_under_a_held_read()
    -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        a_change_after_the_known_context_publishes_under_a_held_read(root, "tool", |validation| {
            fs::write(root.join("tool.py"), "def tool():\n    return 1\n")?;
            validation.observe_paths([ProjectPath::new("tool.py")?])?;
            Ok(())
        })
        .await
    }

    /// After the context is known, a rescan publishes while the context read it awaits
    /// is held.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rescan_after_the_known_context_publishes_under_a_held_read() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        a_change_after_the_known_context_publishes_under_a_held_read(root, "added", |validation| {
            fs::write(root.join("added.rs"), "pub fn added() {}\n")?;
            validation.observe_whole_workspace()?;
            Ok(())
        })
        .await
    }

    /// After the context is known, an edit to an index-owned `rift.toml` table leaves the
    /// rebuild nothing to share: the whole build publishes while the context read it
    /// awaits is held.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_build_with_nothing_to_share_after_the_known_context_publishes_under_a_held_read()
    -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        a_change_after_the_known_context_publishes_under_a_held_read(root, "beacon", |validation| {
            fs::write(
                root.join("rift.toml"),
                "[dependencies]\nresolution = \"static\"\n",
            )?;
            validation.observe_whole_workspace()?;
            Ok(())
        })
        .await
    }

    /// A supervisor that stops ends the context read through the read's own cancellation
    /// check, and nothing is published after the stop.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stopped_supervisor_cancels_the_dependency_context_read() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        let (mut context, _invalidations) = initial_preparation_context(root)?;
        let reader = HeldContextReader::install(&mut context);
        let pending = pending_complete_publication(&context).await?;

        context.validation.cancellation.cancel();
        tokio::time::timeout(Duration::from_secs(20), async {
            while context
                .validation
                .dependency_context_read
                .load(Ordering::Acquire)
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| "the context read outlived the supervisor's cancellation")?;
        assert_eq!(reader.reads.load(Ordering::Acquire), 1);
        assert_eq!(reader.cancelled_reads.load(Ordering::Acquire), 1);
        let current = Arc::clone(&context.published.read().await.current);
        assert!(
            Arc::ptr_eq(&current, &pending),
            "nothing is published after the stop"
        );
        Ok(())
    }

    /// A supervisor shutdown joins the context read it started: the read observes the
    /// cancellation and has ended when the shutdown returns, so a probe it waits on is
    /// gone before the server stops.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_supervisor_shutdown_joins_the_dependency_context_read() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        let (mut context, _invalidations) = initial_preparation_context(root)?;
        let reader = HeldContextReader::install(&mut context);
        pending_complete_publication(&context).await?;
        assert!(
            context
                .validation
                .dependency_context_read
                .load(Ordering::Acquire)
        );

        let supervisor = super::IndexSupervisor {
            validation: Arc::clone(&context.validation),
        };
        supervisor
            .shutdown(tokio::time::Instant::now() + Duration::from_secs(20))
            .await?;
        assert!(
            !context
                .validation
                .dependency_context_read
                .load(Ordering::Acquire),
            "the read ended before the shutdown returned"
        );
        assert_eq!(reader.cancelled_reads.load(Ordering::Acquire), 1);
        Ok(())
    }

    /// A server dropped without a stop drops its validation while the context read is
    /// held: the drop cancels the read, which ends and publishes nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dropped_validation_ends_the_dependency_context_read() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        let (mut context, _invalidations) = initial_preparation_context(root)?;
        let reader = HeldContextReader::install(&mut context);
        let pending = pending_complete_publication(&context).await?;
        let published = Arc::clone(&context.published);
        let reading = Arc::clone(&context.validation.dependency_context_read);

        drop(context);
        tokio::time::timeout(Duration::from_secs(20), async {
            while reading.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| "the context read outlived its dropped validation")?;
        assert_eq!(reader.cancelled_reads.load(Ordering::Acquire), 1);
        let current = Arc::clone(&published.read().await.current);
        assert!(
            Arc::ptr_eq(&current, &pending),
            "nothing is published after the drop"
        );
        Ok(())
    }

    /// A one-shot sync serves no reads, so its complete publication starts no context
    /// read: a reader that does not return holds nothing, and the preparation returns.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_one_shot_preparation_starts_no_dependency_context_read() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        let (mut context, _invalidations) =
            preparation_context(root, IndexValidation::new_for_sync)?;
        let reader = HeldContextReader::install(&mut context);
        let complete = pending_complete_publication(&context).await?;
        assert_eq!(declarations_named(&complete, "beacon")?, 1);
        assert!(
            !context
                .validation
                .dependency_context_read
                .load(Ordering::Acquire)
        );
        assert_eq!(reader.reads.load(Ordering::Acquire), 0, "no read starts");
        Ok(())
    }

    /// A dependency context read that fails does not leave the workspace pending: the
    /// same index is published with an empty context that names the failed read, so reads
    /// stop waiting and report the cause.
    #[tokio::test]
    async fn a_failed_dependency_context_read_publishes_the_context_as_unavailable() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        let (mut context, _invalidations) = initial_preparation_context(root)?;
        let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let gate = Arc::clone(&released);
        context.context_reader = Arc::new(move |_, _, _, _| {
            while !gate.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(5));
            }
            rift_error::errors::server::read_unavailable()
                .operation("dependency context")
                .detail("the fixture reader fails")
                .fail()
        });
        let pending = pending_complete_publication(&context).await?;

        released.store(true, Ordering::Release);
        let known = known_context_publication(&context).await;
        assert!(std::ptr::eq(
            known.reads.workspace_index(),
            pending.reads.workspace_index()
        ));
        assert!(matches!(known.reads.dependency_context_state(),
            rift_server::DependencyContextState::Failed(reason) if reason.contains("the fixture reader fails")));
        let dependency_context = known.reads.dependency_context();
        assert!(dependency_context.entries().is_empty());
        let degraded: Vec<_> = dependency_context
            .degradations()
            .iter()
            .map(|degradation| degradation.resolver.as_str())
            .collect();
        assert_eq!(degraded, ["context"]);
        assert!(
            !context
                .validation
                .dependency_context_read
                .load(Ordering::Acquire),
            "the failed read is over"
        );
        Ok(())
    }

    /// The twin that publishes the known context takes the complete startup capture the
    /// pending publication still offered, so the first request after the context reuses
    /// it; the pending publication offers it no more.
    #[tokio::test]
    async fn the_context_twin_carries_the_prepared_read_capture() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        let (mut context, _invalidations) = initial_preparation_context(root)?;
        let (release, held) = std::sync::mpsc::channel::<()>();
        let held = std::sync::Mutex::new(held);
        context.context_reader = Arc::new(move |_, _, _, _| {
            let _released = held
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .recv();
            Ok(rift_dependency::DependencyContext::default())
        });
        let pending = pending_complete_publication(&context).await?;
        let capture = Arc::new(rift_index::LastCapture::default());
        *pending
            .prepared_read_capture
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((pending.epoch, Arc::clone(&capture)));

        let twin = pending
            .with_dependency_context(Arc::new(rift_dependency::DependencyContext::default()));
        drop(release);
        let (epoch, carried) = twin
            .take_prepared_read_capture()
            .ok_or("the twin offers the prepared capture")?;
        assert_eq!(epoch, pending.epoch);
        assert!(Arc::ptr_eq(&carried, &capture));
        assert!(pending.take_prepared_read_capture().is_none());
        Ok(())
    }

    /// A context read again under unchanged resolver input identities keeps the engine
    /// answers; a lockfile an earlier lookup found absent drops them.
    #[tokio::test]
    async fn the_context_twin_keeps_engine_answers_until_a_resolver_input_changes() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"beacon\"\nversion = \"1.0.0\"\n\n[dependencies]\nserde = \"1\"\n",
        )?;
        fs::create_dir(root.join("src"))?;
        fs::write(root.join("src/lib.rs"), "pub fn beacon() {}\n")?;
        let (context, _invalidations) = initial_preparation_context(root)?;
        pending_complete_publication(&context).await?;
        let known = known_context_publication(&context).await;
        let read = || -> TestResult<Arc<rift_dependency::DependencyContext>> {
            let policy = known.source_policy.as_deref().ok_or("a source policy")?;
            Ok(Arc::new((context.context_reader)(
                &context.root,
                policy,
                &known.reads,
                &|| false,
            )?))
        };
        let unchanged = read()?;
        assert!(unchanged.resolver_inputs().is_some());
        let twin = known.with_dependency_context(unchanged);
        assert!(Arc::ptr_eq(&twin.engine_inventory, &known.engine_inventory));

        fs::write(
            root.join("Cargo.lock"),
            "version = 4\n\n[[package]]\nname = \"beacon\"\nversion = \"1.0.0\"\n",
        )?;
        let twin = known.with_dependency_context(read()?);
        assert!(!Arc::ptr_eq(
            &twin.engine_inventory,
            &known.engine_inventory
        ));
        // Occurrence reads capture the new resolver observations, so a publication accepted
        // under the previous context no longer matches.
        let before = known.reads.local_context()?;
        let after = twin.reads.local_context()?;
        assert!(before.inputs().inputs().next().is_some());
        assert_ne!(before.inputs(), after.inputs());
        Ok(())
    }

    fn complete_initial_batch(
        context: &super::IndexSupervisorContext,
        initial: super::InitialWorkspacePreparation,
    ) -> super::InitialWorkspaceBatch {
        super::InitialWorkspaceBatch {
            initial,
            root: context.root.clone(),
            state: Arc::clone(&context.published),
            validation: Arc::clone(&context.validation),
            lexical: None,
        }
    }

    #[test]
    fn a_queued_watcher_leaves_the_collection_permit_for_an_edit() -> TestResult {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()?;
        let (release, held) = std::sync::mpsc::channel::<()>();
        let (started, waiting) = tokio::sync::oneshot::channel();
        let occupied = runtime.spawn_blocking(move || {
            let _ = started.send(());
            let _ = held.recv();
        });
        runtime.block_on(async move {
            waiting.await?;
            let directory = tempfile::tempdir()?;
            let (validation, _events) = IndexValidation::new(100);
            let lanes = WorkerLanes::isolated(1);
            let watch =
                super::PendingWatcher::start(directory.path(), &validation, super::unwatched);
            let mut setup = std::pin::pin!(watch.settle(&lanes, &validation));
            assert!(futures_util::FutureExt::now_or_never(setup.as_mut()).is_none());
            let available = lanes.collection.operations.available_permits();
            let edit = futures_util::FutureExt::now_or_never(
                lanes.memory.admit(lanes.memory.limit(), true),
            );
            let admitted = matches!(edit, Some(Ok(_)));
            drop(edit);
            drop(release);
            occupied.await?;
            assert_eq!(available, 1);
            assert!(admitted, "a queued watcher kept the edit's memory");
            setup.await.ok_or("watch setup")?.shutdown();
            Ok(())
        })
    }

    #[tokio::test]
    async fn the_first_search_write_precedes_background_head_but_not_a_comparison() -> TestResult {
        for requested in [false, true] {
            let directory = pinned_workspace()?;
            let root = fs::canonicalize(directory.path())?;
            rift_history::fixture::init(&root);
            fs::write(root.join("lib.rs"), "pub fn before() {}\n")?;
            rift_history::fixture::commit_all(&root, "add a function");
            fs::write(root.join("lib.rs"), "pub fn after() {}\n")?;
            let (mut context, _invalidations) = initial_preparation_context(&root)?;
            let _cancel = context.validation.cancellation.clone().drop_guard();
            let store = StoreDouble::new();
            context.lexical = Some(LexicalLane::spawn_over(
                Arc::clone(&store),
                super::lexical_double::UNBOUNDED,
                context.lanes.collection.clone(),
                context.validation.cancellation.clone(),
                Arc::from(super::lexical_double::PRODUCT_VERSION),
            ));
            super::prepare_initial_workspace(&context).await?;
            store.calls_within_bound(1).await?;
            let commit = context
                .validation
                .compared_commit()
                .ok_or("compared commit")?;
            let reads = Arc::clone(&context.published.read().await.current.reads);
            assert!(!reads.holds_commit(&commit));
            let deferred = super::prepare_commit_behind(&context)
                .await
                .ok_or("background preparation")?;
            assert!(super::prepare_commit_behind(&context).await.is_none());
            if requested {
                let _waiting = reads.await_commit();
                let preparer = super::CommitPreparer {
                    root: &root,
                    published: &context.published,
                    validation: &context.validation,
                    lanes: &context.lanes,
                    peers: None,
                };
                preparer
                    .begin(&commit)
                    .await
                    .ok_or("the request can start")?
                    .await?;
                assert!(reads.holds_commit(&commit));
                compare_with_head(&root, &reads)?;
            }
            store.release_one();
            deferred.await?;
            assert!(reads.holds_commit(&commit));
            compare_with_head(&root, &reads)?;
        }
        Ok(())
    }

    /// Startup preparation records its start with the selected file count, and its one
    /// publication with the files it holds.
    #[tokio::test]
    async fn initial_preparation_records_its_start_and_its_publication() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        fs::write(root.join("other.rs"), "pub fn lantern() {}\n")?;
        let (context, _invalidations) = initial_preparation_context(root)?;
        let initial = super::discover_initial_workspace(&context)
            .await?
            .ok_or("initial discovery was cancelled")?;
        let total = initial.total;
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("rift_mcp=info")
            .install()?;
        super::prepare_initial_workspace_from(&context, initial).await?;

        let records: Vec<_> = drain
            .queued_records()
            .into_iter()
            .filter(|record| record.operation() == "index.build")
            .collect();
        let started = records.first().ok_or("the preparation start is recorded")?;
        assert_eq!(started.message(), "index preparation started");
        let fields: serde_json::Value = serde_json::from_str(started.fields())?;
        assert_eq!(fields["total"], total.to_string(), "{fields}");
        assert_eq!(fields["phase"], "start", "{fields}");
        let last = records.last().ok_or("the publication is recorded")?;
        assert_eq!(last.message(), "index preparation progressed");
        let fields: serde_json::Value = serde_json::from_str(last.fields())?;
        assert_eq!(fields["prepared"], total.to_string(), "{fields}");
        assert_eq!(fields["total"], total.to_string(), "{fields}");
        Ok(())
    }

    /// A folder that holds documentation pages alone prepares to its complete index: every
    /// one of its files is read ahead of the build.
    #[tokio::test]
    async fn a_folder_of_pages_alone_publishes_its_complete_index() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::write(root.join("guide.md"), "# Beacon guide\n")?;
        let (context, _invalidations) = initial_preparation_context(root)?;
        let initial = super::discover_initial_workspace(&context)
            .await?
            .ok_or("initial discovery was cancelled")?;
        assert_eq!(initial.total, 1);
        assert_eq!(initial.preparation.prepared(), 1, "the page is read ahead");
        let discovered = Arc::clone(&context.published.read().await.current);
        assert_eq!(
            discovered.reads.workspace_index().text_file_count(),
            0,
            "nothing is published before the complete index"
        );
        super::prepare_initial_workspace_from(&context, initial).await?;
        let complete = Arc::clone(&context.published.read().await.current);
        assert!(complete.preparation.is_none());
        assert_eq!(complete.reads.workspace_index().text_file_count(), 1);
        Ok(())
    }

    /// The complete publication holds what its first read builds; the builds run during
    /// preparation, before the publication.
    #[tokio::test]
    async fn the_complete_publication_holds_what_its_first_read_builds() -> TestResult {
        let directory = pinned_workspace()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "/// Beacon.\npub fn beacon() {}\n")?;
        fs::write(root.join("other.rs"), "pub fn lantern() {}\n")?;
        let (context, _invalidations) = initial_preparation_context(root)?;
        let empty = Arc::clone(&context.published.read().await.current);
        assert!(
            !empty.reads.reads_prepared(),
            "a publication before the complete one builds on its first read, as before"
        );
        let initial = super::discover_initial_workspace(&context)
            .await?
            .ok_or("initial discovery was cancelled")?;
        super::prepare_initial_workspace_from(&context, initial).await?;
        let complete = Arc::clone(&context.published.read().await.current);
        assert!(complete.preparation.is_none());
        assert!(complete.reads.reads_prepared());
        assert_eq!(declarations_named(&complete, "beacon")?, 1);
        Ok(())
    }

    /// A file edited after discovery is captured before its first prepared publication.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_file_edited_after_discovery_is_in_the_first_prepared_publication() -> TestResult {
        let directory = pinned_workspace()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        let lib = rift_core::ProjectPath::new("lib.rs")?;
        let (context, _invalidations) = initial_preparation_context(root)?;
        let initial = super::discover_initial_workspace(&context)
            .await?
            .ok_or("initial discovery was cancelled")?;
        fs::write(root.join("lib.rs"), "pub fn edited() {}\n")?;
        let epoch = context.validation.observe_paths([lib.clone()])?;
        super::prepare_initial_workspace_from(&context, initial).await?;
        let startup = Arc::clone(&context.published.read().await.current);

        assert_eq!(
            startup.epoch, epoch,
            "preparation captures path event before publishing the file"
        );
        assert_eq!(
            declarations_named(&startup, "edited")?,
            1,
            "prepared reads use the current file bytes"
        );
        assert_eq!(declarations_named(&startup, "beacon")?, 0);
        assert!(startup.preparation.is_none());
        Ok(())
    }

    /// A configuration change after discovery makes the prepared snapshot wait for a full
    /// rebuild under the accepted policy.
    #[tokio::test]
    async fn a_configuration_written_after_discovery_rebuilds_the_prepared_workspace() -> TestResult
    {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        fs::write(root.join("other.rs"), "pub fn lantern() {}\n")?;
        let lib = rift_core::ProjectPath::new("lib.rs")?;
        let other = rift_core::ProjectPath::new("other.rs")?;
        let (context, _invalidations) = initial_preparation_context(root)?;
        let initial = super::discover_initial_workspace(&context)
            .await?
            .ok_or("initial discovery was cancelled")?;
        let excluding = "[source]\nexclude = [\"other.rs\"]\n";
        fs::write(root.join("rift.toml"), excluding)?;
        context.validation.observe_whole_workspace()?;
        super::prepare_initial_workspace_from(&context, initial).await?;
        let request = context.validation.take_pending();
        assert!(request.work.covers_whole_workspace());
        assert_eq!(
            super::rebuild_workspace(&context, request, super::workspace_capture()).await?,
            RebuildOutcome::Published
        );
        let published = Arc::clone(&context.published.read().await.current);
        assert_eq!(
            published.configuration.file_state,
            super::configuration_file_state(root)
        );
        assert!(published.reads.file_key(&lib).is_some());
        assert!(
            published.reads.file_key(&other).is_none(),
            "the written policy excludes other.rs"
        );
        Ok(())
    }

    /// A directory removed after discovery refuses its selected batch, then full rebuild
    /// publishes the remaining workspace.
    #[tokio::test]
    async fn a_directory_renamed_away_after_discovery_rebuilds_the_workspace() -> TestResult {
        for folder in FOLDER_SPELLINGS {
            renamed_away_after_discovery(folder).await?;
        }
        Ok(())
    }

    /// Renames `folder` out after discovery, then proves the full rebuild drops its files.
    async fn renamed_away_after_discovery(folder: &str) -> TestResult {
        let directory = pinned_workspace()?;
        let elsewhere = pinned_workspace()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        fs::create_dir_all(root.join(folder))?;
        fs::write(root.join(folder).join("mod.rs"), "pub fn departed() {}\n")?;
        let (context, _invalidations) = initial_preparation_context(root)?;
        let initial = super::discover_initial_workspace(&context)
            .await?
            .ok_or("initial discovery was cancelled")?;
        let destination = elsewhere.path().join(folder);
        fs::rename(root.join(folder), destination)?;
        context.validation.observe_whole_workspace()?;
        let error = super::prepare_initial_workspace_from(&context, initial)
            .await
            .expect_err("a renamed discovered directory must refuse its selected paths");
        assert_eq!(
            error.slug(),
            errors::index::workspace_changed_during_capture::SLUG
        );
        let wire_error = error.mcp().wire_error(wire::ErrorPhase::Read);
        assert_eq!(wire_error.code, wire::ErrorCode::TemporarilyUnavailable);
        assert_eq!(wire_error.retry, wire::RetryDirective::SameRequest);
        let request = context.validation.take_pending();
        assert!(request.work.covers_whole_workspace());
        assert_eq!(
            super::rebuild_workspace(&context, request, super::workspace_capture()).await?,
            RebuildOutcome::Published
        );
        let published = Arc::clone(&context.published.read().await.current);
        assert_eq!(declarations_named(&published, "departed")?, 0, "{folder}");
        assert_eq!(declarations_named(&published, "beacon")?, 1, "{folder}");
        Ok(())
    }

    #[tokio::test]
    async fn a_commit_persists_every_chunk_of_an_oversized_text_file() -> TestResult {
        let (_recorder, _drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        // The enforced minimum `max_chunk` against a several-kilobyte guide forces the file
        // into more than one lexical chunk.
        let rift_toml = directory.path().join("rift.toml");
        fs::write(rift_toml, "[search.text]\nmax_chunk = \"1kb\"\n")?;
        fs::write(directory.path().join("guide.txt"), "word ".repeat(1000))?;
        let published = stable_candidate(directory.path(), 0)?;

        let chunked = published.reads.chunked_text_files();
        let chunk_count = chunked
            .iter()
            .find(|(path, _)| path.as_str() == "guide.txt")
            .map(|(_, count)| *count)
            .ok_or("guide.txt must be reported as chunked before the commit runs")?;
        assert!(
            chunk_count > 1,
            "the oversized guide must split into more than one chunk: {chunk_count}"
        );

        let units = published.reads.index_documents();
        let guide_units = units.iter().filter(|unit| names_guide(unit)).count();
        assert!(
            guide_units > 1,
            "the oversized file must contribute more than one lexical unit: {guide_units}"
        );

        let index = Arc::new(search_index(&directory.path().join("search.db")).await?);
        let cancellation = CancellationToken::new();
        let lane = LexicalLane::spawn(
            Arc::clone(&index),
            WorkerLanes::isolated(2).collection,
            cancellation.clone(),
            Arc::from(super::lexical_double::PRODUCT_VERSION),
        );
        committed_through(
            &lane,
            &index,
            super::lexical_write(&published, &ChangeSet::Full),
            &published,
        )
        .await?;

        assert_eq!(
            index.tree_revision().await?.as_deref(),
            Some(published.reads.tree_revision()),
            "the commit must succeed and stamp the published tree revision, not merely warn"
        );
        let ranked = ranked_at(&index, published.reads.tree_revision(), "word").await?;
        for unit in units.iter().filter(|unit| names_guide(unit)) {
            assert!(
                ranked.iter().any(|one| one == unit.identity()),
                "every chunk unit must have been persisted: identity={} ranked={ranked:#?}",
                unit.identity()
            );
        }
        cancellation.cancel();
        Ok(())
    }

    /// One rebuild driven the way the supervisor drives it, over its own worker lanes.
    async fn rebuilt_through(
        root: &std::path::Path,
        state: &Arc<RwLock<IndexState>>,
        validation: &Arc<IndexValidation>,
        lexical: Option<LexicalLane>,
    ) -> Result<RebuildOutcome, rift_server::RiftError> {
        let request = validation.take_pending();
        let context = super::IndexSupervisorContext {
            context_reader: super::workspace_context_reader(),
            peers: None,
            root: root.to_path_buf(),
            limits: WorkspaceIndexLimits::default(),
            published: Arc::clone(state),

            validation: Arc::clone(validation),
            lanes: WorkerLanes::for_configuration(&ServerConfiguration::default(), None)
                .expect("the default server configuration builds a worker pool"),
            population: None,
            lexical,
        };
        let capture = super::workspace_capture();
        super::rebuild_workspace(&context, request, capture).await
    }

    #[tokio::test]
    async fn a_whole_commit_stamps_the_published_revision_and_leaves_units_searchable() -> TestResult
    {
        let directory = pinned_workspace()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let published = stable_candidate(directory.path(), 0)?;
        let index = Arc::new(search_index(&directory.path().join("search.db")).await?);
        let cancellation = CancellationToken::new();
        let lane = LexicalLane::spawn(
            Arc::clone(&index),
            WorkerLanes::isolated(2).collection,
            cancellation.clone(),
            Arc::from(super::lexical_double::PRODUCT_VERSION),
        );

        let write = super::lexical_write(&published, &ChangeSet::Full);
        committed_through(&lane, &index, write, &published).await?;

        assert_eq!(
            index.tree_revision().await?.as_deref(),
            Some(published.reads.tree_revision()),
            "the commit stamps the tree revision the candidate answers under"
        );
        assert!(
            !ranked_at(&index, published.reads.tree_revision(), "beacon")
                .await?
                .is_empty(),
            "the commit leaves the published unit set searchable"
        );
        cancellation.cancel();
        Ok(())
    }

    /// A write the lane takes is recorded handed, then committing, then settled, each
    /// naming the tree revision it answers for.
    #[tokio::test]
    async fn a_handed_write_is_recorded_handed_committing_and_settled() -> TestResult {
        let directory = pinned_workspace()?;
        let published = candidate_declaring(directory.path(), 0, "beacon")?;
        let revision = published.reads.tree_revision().to_owned();
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("rift_mcp=info")
            .install()?;
        let double = StoreDouble::new();
        let cancellation = CancellationToken::new();
        let _cancel = cancellation.clone().drop_guard();
        let lane = LexicalLane::spawn_over(
            Arc::clone(&double),
            super::lexical_double::UNBOUNDED,
            WorkerLanes::isolated(2).collection,
            cancellation.clone(),
            Arc::from(super::lexical_double::PRODUCT_VERSION),
        );
        double.release_one();
        lane.request(
            super::lexical_write(&published, &ChangeSet::Full),
            Arc::clone(&published),
        );
        commit_state_within_bound(&lane, &revision, LexicalCommitState::Settled).await?;

        let records: Vec<_> = drain
            .queued_records()
            .into_iter()
            .filter(|record| record.operation() == "search.commit")
            .collect();
        let messages: Vec<_> = records
            .iter()
            .map(rift_tracing::LogRecord::message)
            .collect();
        assert_eq!(
            messages,
            [
                "lexical commit handed",
                "lexical commit committing",
                "lexical commit settled"
            ]
        );
        for record in &records {
            let fields: serde_json::Value = serde_json::from_str(record.fields())?;
            assert_eq!(fields["tree_revision"], revision.as_str(), "{fields}");
        }
        cancellation.cancel();
        ended_within_bound(&lane).await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_commit_releases_its_publication_while_the_store_holds_the_write() -> TestResult {
        for (whole_owed, change) in [(false, false), (false, true), (true, true)] {
            let directory = pinned_workspace()?;
            let published = candidate_declaring(directory.path(), 0, "beacon")?;
            let revision = published.reads.tree_revision().to_owned();
            let retired = Arc::downgrade(&published);
            let write = if change {
                change_naming_lib()?
            } else {
                super::lexical_write(&published, &ChangeSet::Full)
            };
            let double = StoreDouble::new();
            let cancellation = CancellationToken::new();
            let _cancel = cancellation.clone().drop_guard();
            let lane = LexicalLane::spawn_over(
                Arc::clone(&double),
                super::lexical_double::UNBOUNDED,
                WorkerLanes::isolated(2).collection,
                cancellation.clone(),
                Arc::from(super::lexical_double::PRODUCT_VERSION),
            );
            if whole_owed {
                lane.queue
                    .locked()
                    .owe_whole("the previous transaction failed".to_owned());
            }
            lane.request(write, published);
            // A store holding nothing it can keep is cleared before a whole write lands.
            let expected = if change && !whole_owed {
                vec![("apply", revision.clone())]
            } else {
                vec![("clear", String::new()), ("apply", revision.clone())]
            };
            assert_eq!(double.calls_within_bound(expected.len()).await?, expected);
            tokio::time::timeout(Duration::from_secs(3), async {
                while retired.upgrade().is_some() {
                    tokio::task::yield_now().await;
                }
            })
            .await?;
            assert_eq!(lane.commit_state(&revision), LexicalCommitState::Committing);
            assert_eq!(double.dropped_while_held(), 0);
            double.release_one();
            commit_state_within_bound(&lane, &revision, LexicalCommitState::Settled).await?;
            cancellation.cancel();
            ended_within_bound(&lane).await?;
        }
        Ok(())
    }

    /// Resume the counts writer after Git has emptied a pre-existing .rift
    /// directory. A live election still permits the write at that point.
    #[tokio::test]
    async fn removal_with_git_unlinked_keeps_a_late_publication_outside_the_checkout() -> TestResult
    {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        rift_history::fixture::init(root);
        fs::write(root.join("lib.rs"), "pub fn beacon() {}")?;
        rift_history::fixture::commit_all(root, "add source");
        let parent = tempfile::tempdir()?;
        let linked = parent.path().join("agent-a");
        rift_history::fixture::git(
            root,
            &[
                "worktree",
                "add",
                "--detach",
                linked.to_str().ok_or("worktree path")?,
                "HEAD",
            ],
        );
        let local = linked.join(".rift");
        fs::create_dir(&local)?;
        let election = Arc::new(crate::claim(&linked)?);
        let target = super::IndexCountsTarget {
            directory: crate::workspace_state_directory(
                &linked,
                &rift_protocol::identity::SymbolNamespace::Local,
            )?,
            election: Some(Arc::downgrade(&election)),
            held: None,
        };
        let file = target.directory.join("index-counts.json");
        let counts = crate::index_management::IndexCounts {
            revision: "fixture".into(),
            symbols: 1,
            edges: 0,
        };
        let counted = tokio::spawn(async move { (target, counts) });
        fs::remove_file(linked.join(".git"))?;
        for entry in fs::read_dir(&local)? {
            fs::remove_file(entry?.path())?;
        }
        super::write_published_counts(counted).await;
        fs::remove_dir(&local)
            .expect("Git must be able to remove the listed state folder after publication");
        let written: crate::index_management::IndexCounts =
            serde_json::from_slice(&fs::read(file)?)?;
        assert_eq!(written.symbols, 1);
        Ok(())
    }

    /// The store takes the write while the counting still runs, and the commit settles only
    /// behind the counts file.
    #[tokio::test]
    async fn a_commit_counts_beside_its_write_and_settles_behind_the_counts_file() -> TestResult {
        let directory = pinned_workspace()?;
        let state = tempfile::tempdir()?;
        let published = candidate_declaring(directory.path(), 0, "beacon")?;
        let revision = published.reads.tree_revision().to_owned();
        let expected = crate::index_management::IndexCounts::capture(&published.reads);
        let double = StoreDouble::new();
        let cancellation = CancellationToken::new();
        let _cancel = cancellation.clone().drop_guard();
        let lane = LexicalLane::spawn_over(
            Arc::clone(&double),
            super::lexical_double::UNBOUNDED,
            WorkerLanes::isolated(2).collection,
            cancellation.clone(),
            Arc::from(super::lexical_double::PRODUCT_VERSION),
        );
        let (counting, held) = std::sync::mpsc::channel();
        lane.queue
            .counts_target
            .set(super::IndexCountsTarget {
                directory: state.path().to_owned(),
                election: None,
                held: Some(Arc::new(std::sync::Mutex::new(held))),
            })
            .map_err(|_| "the lane has a counts target")?;
        lane.request(change_naming_lib()?, published);
        assert_eq!(
            double.calls_within_bound(1).await?,
            [("apply", revision.clone())]
        );
        double.release_one();
        let file = state.path().join("index-counts.json");
        assert!(!file.exists());
        assert_eq!(lane.commit_state(&revision), LexicalCommitState::Committing);
        counting.send(())?;
        commit_state_within_bound(&lane, &revision, LexicalCommitState::Settled).await?;
        let counts: crate::index_management::IndexCounts =
            serde_json::from_slice(&fs::read(file)?)?;
        assert_eq!(counts, expected);
        cancellation.cancel();
        ended_within_bound(&lane).await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_prepared_change_owes_a_commit_when_worker_admission_is_closed() -> TestResult {
        let directory = pinned_workspace()?;
        let published = candidate_declaring(directory.path(), 0, "beacon")?;
        let revision = published.reads.tree_revision().to_owned();
        let double = StoreDouble::new();
        let lanes = WorkerLanes::isolated(1);
        lanes.collection.operations.close();
        let cancellation = CancellationToken::new();
        let _cancel = cancellation.clone().drop_guard();
        let lane = LexicalLane::spawn_over(
            Arc::clone(&double),
            super::lexical_double::UNBOUNDED,
            lanes.collection,
            cancellation.clone(),
            Arc::from(super::lexical_double::PRODUCT_VERSION),
        );
        lane.request(change_naming_lib()?, published);
        let cause = owed_within_bound(&lane, &revision).await?;
        assert!(cause.contains("lexical unit derivation"), "{cause}");
        assert!(
            double.calls().is_empty(),
            "admission refusal writes no rows"
        );
        cancellation.cancel();
        ended_within_bound(&lane).await?;
        Ok(())
    }

    /// The file rows the trigram index lacks for `tree_revision`, as a `beacon` pattern read
    /// of `index` counts them; zero once the index holds every row.
    async fn rows_lacking_trigrams(index: &SearchIndex, tree_revision: &str) -> TestResult<u64> {
        let pattern = Pattern::parse("beacon", 1 << 20)?;
        let prefilter = pattern
            .prefilter()
            .ok_or("`beacon` requires its trigrams")?;
        let read = index
            .pattern_candidates(tree_revision, prefilter, true)
            .await?;
        let RevisionScoped::Matched(candidates) = read else {
            return Err(format!("the store holds {tree_revision}: {read:?}").into());
        };
        Ok(candidates
            .unindexed()
            .map_or(0, |unindexed| unindexed.total() - unindexed.prepared()))
    }

    /// Polls `index` until its trigram index holds every row of `tree_revision`.
    async fn trigrams_caught_up_within_bound(
        index: &SearchIndex,
        tree_revision: &str,
    ) -> TestResult {
        for _attempt in 0..LANE_ATTEMPTS_MAX {
            if rows_lacking_trigrams(index, tree_revision).await? == 0 {
                return Ok(());
            }
            wait_for_lane_poll().await;
        }
        Err("the lane never caught the trigram index up".into())
    }

    /// A write lands while the trigram batch after it is held, so no commit waits for the
    /// trigram index, and the held batch then indexes every row the write stored. A lane
    /// started over rows an earlier lane stored and never indexed indexes them with no
    /// write handed to it.
    #[tokio::test]
    async fn a_write_lands_while_its_trigram_batch_is_held_and_a_new_lane_resumes_it() -> TestResult
    {
        let directory = pinned_workspace()?;
        let published = candidate_declaring(directory.path(), 0, "beacon")?;
        let revision = published.reads.tree_revision().to_owned();
        let index = Arc::new(search_index(&directory.path().join("search.db")).await?);
        let double = StoreDouble::new();
        double.attach(Arc::clone(&index));
        double.hold_trigrams_after_writes(1);
        let cancellation = CancellationToken::new();
        let lane = LexicalLane::spawn_over(
            Arc::clone(&double),
            super::lexical_double::UNBOUNDED,
            WorkerLanes::isolated(2).collection,
            cancellation.clone(),
            Arc::from(super::lexical_double::PRODUCT_VERSION),
        );
        double.release_one();
        lane.request(
            super::lexical_write(&published, &ChangeSet::Full),
            Arc::clone(&published),
        );
        commit_state_within_bound(&lane, &revision, LexicalCommitState::Settled).await?;
        assert!(
            rows_lacking_trigrams(&index, &revision).await? > 0,
            "the write stored rows the held batch has not indexed"
        );
        cancellation.cancel();
        ended_within_bound(&lane).await?;

        double.release_trigrams();
        let passed = double.trigram_batches();
        let resumed = CancellationToken::new();
        let _cancel = resumed.clone().drop_guard();
        let lane = LexicalLane::spawn_over(
            Arc::clone(&double),
            super::lexical_double::UNBOUNDED,
            WorkerLanes::isolated(2).collection,
            resumed.clone(),
            Arc::from(super::lexical_double::PRODUCT_VERSION),
        );
        trigrams_caught_up_within_bound(&index, &revision).await?;
        assert_eq!(double.applied().len(), 1, "no second write was handed");
        assert!(
            double.trigram_batches() > passed,
            "the new lane ran a batch"
        );
        resumed.cancel();
        ended_within_bound(&lane).await?;
        Ok(())
    }

    /// A write handed while a trigram batch is running runs before the next batch: with
    /// every batch after the running one held, the write still lands, and the rows it
    /// stored wait for the next batch.
    #[tokio::test]
    async fn a_held_write_runs_before_the_next_trigram_batch() -> TestResult {
        let directory = pinned_workspace()?;
        let first = candidate_declaring(directory.path(), 0, "firstbeta")?;
        let first_revision = first.reads.tree_revision().to_owned();
        let index = Arc::new(search_index(&directory.path().join("search.db")).await?);
        let double = StoreDouble::new();
        double.attach(Arc::clone(&index));
        let cancellation = CancellationToken::new();
        let _cancel = cancellation.clone().drop_guard();
        let lane = LexicalLane::spawn_over(
            Arc::clone(&double),
            super::lexical_double::UNBOUNDED,
            WorkerLanes::isolated(2).collection,
            cancellation.clone(),
            Arc::from(super::lexical_double::PRODUCT_VERSION),
        );
        double.release_one();
        lane.request(
            super::lexical_write(&first, &ChangeSet::Full),
            Arc::clone(&first),
        );
        commit_state_within_bound(&lane, &first_revision, LexicalCommitState::Settled).await?;
        trigrams_caught_up_within_bound(&index, &first_revision).await?;

        double.hold_trigrams();
        let arrived = double.trigram_arrivals();
        let second = candidate_declaring(directory.path(), 1, "beacon")?;
        let second_revision = second.reads.tree_revision().to_owned();
        double.release_one();
        lane.request(super::lexical_write(&second, &ChangeSet::Full), second);
        commit_state_within_bound(&lane, &second_revision, LexicalCommitState::Settled).await?;
        tokio::time::timeout(LANE_WAIT_MAX, double.trigram_arrivals_reach(arrived + 1)).await??;
        assert_eq!(
            double.trigram_arrivals(),
            arrived + 1,
            "the batch after the second write waits at the gate"
        );

        let third = candidate_declaring(directory.path(), 2, "gamma")?;
        let third_revision = third.reads.tree_revision().to_owned();
        double.release_one();
        lane.request(super::lexical_write(&third, &ChangeSet::Full), third);
        double.release_trigram_batch();
        commit_state_within_bound(&lane, &third_revision, LexicalCommitState::Settled).await?;
        assert!(
            rows_lacking_trigrams(&index, &third_revision).await? > 0,
            "the rows the third write stored wait for a batch still held"
        );
        double.release_trigrams();
        trigrams_caught_up_within_bound(&index, &third_revision).await?;
        cancellation.cancel();
        ended_within_bound(&lane).await?;
        Ok(())
    }

    /// The log is carried over once the trigram batch after a write ended and no other write
    /// is held: not before the first write answers, and not between two writes.
    #[tokio::test]
    async fn the_log_is_carried_over_once_no_write_is_held() -> TestResult {
        let directory = pinned_workspace()?;
        let first = candidate_declaring(directory.path(), 0, "firstbeta")?;
        let first_revision = first.reads.tree_revision().to_owned();
        let second = candidate_declaring(directory.path(), 1, "beacon")?;
        let second_revision = second.reads.tree_revision().to_owned();
        let double = StoreDouble::new();
        let cancellation = CancellationToken::new();
        let _cancel = cancellation.clone().drop_guard();
        let lane = LexicalLane::spawn_over(
            Arc::clone(&double),
            super::lexical_double::UNBOUNDED,
            WorkerLanes::isolated(2).collection,
            cancellation.clone(),
            Arc::from(super::lexical_double::PRODUCT_VERSION),
        );
        // The batch a new lane owes ends before the first write is handed.
        tokio::time::timeout(LANE_WAIT_MAX, double.log_carries_reach(1)).await??;

        double.hold_trigrams_after_writes(1);
        double.release_one();
        lane.request(super::lexical_write(&first, &ChangeSet::Full), first);
        commit_state_within_bound(&lane, &first_revision, LexicalCommitState::Settled).await?;
        tokio::time::timeout(LANE_WAIT_MAX, double.trigram_arrivals_reach(2)).await??;
        assert_eq!(double.log_carries(), 1, "the first write answered");

        lane.request(super::lexical_write(&second, &ChangeSet::Full), second);
        double.release_trigram_batch();
        double.release_one();
        commit_state_within_bound(&lane, &second_revision, LexicalCommitState::Settled).await?;
        tokio::time::timeout(LANE_WAIT_MAX, double.trigram_arrivals_reach(3)).await??;
        assert_eq!(double.log_carries(), 1, "the second write was held");

        double.release_trigrams();
        tokio::time::timeout(LANE_WAIT_MAX, double.log_carries_reach(2)).await??;
        cancellation.cancel();
        ended_within_bound(&lane).await?;
        Ok(())
    }

    /// A trigram batch the store refuses is recorded as a warning and owes nothing more:
    /// the lane waits for the next write, which owes a batch again.
    #[tokio::test]
    async fn a_refused_trigram_batch_is_recorded_and_the_next_write_owes_another() -> TestResult {
        let directory = pinned_workspace()?;
        let published = candidate_declaring(directory.path(), 0, "beacon")?;
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let double = StoreDouble::new();
        double.refuse_trigrams();
        let cancellation = CancellationToken::new();
        let _cancel = cancellation.clone().drop_guard();
        let lane = LexicalLane::spawn_over(
            Arc::clone(&double),
            super::lexical_double::UNBOUNDED,
            WorkerLanes::isolated(2).collection,
            cancellation.clone(),
            Arc::from(super::lexical_double::PRODUCT_VERSION),
        );
        tokio::time::timeout(LANE_WAIT_MAX, double.trigram_arrivals_reach(1)).await??;
        double.release_one();
        lane.request(
            super::lexical_write(&published, &ChangeSet::Full),
            Arc::clone(&published),
        );
        tokio::time::timeout(LANE_WAIT_MAX, double.trigram_arrivals_reach(2)).await??;

        assert_eq!(
            double.applied().len(),
            1,
            "the write ran between the batches"
        );
        assert_eq!(double.trigram_batches(), 0, "the store took no batch");
        let refused = drain
            .queued_records()
            .into_iter()
            .find(|record| {
                record
                    .message()
                    .contains("could not take a batch of file rows")
            })
            .ok_or("the refused batch is recorded")?;
        assert_eq!(refused.level(), "warn");
        assert_eq!(refused.component(), "search");
        Ok(())
    }

    #[tokio::test]
    async fn a_whole_write_compares_the_recorded_file_keys_and_writes_only_what_moved() -> TestResult
    {
        let directory = pinned_workspace()?;
        fs::write(directory.path().join("kept.rs"), "pub fn keptalpha() {}\n")?;
        let first = candidate_declaring(directory.path(), 0, "firstbeta")?;
        // The store lives outside the captured tree, as `.rift/index` does: the second capture
        // runs after the open, and a file the open writes beside the database would join
        // the tree as a moved file.
        let state = pinned_workspace()?;
        let index = Arc::new(search_index(&state.path().join("search.db")).await?);
        let double = StoreDouble::new();
        double.attach(Arc::clone(&index));
        let cancellation = CancellationToken::new();
        let _cancel = cancellation.clone().drop_guard();
        let lane = LexicalLane::spawn_over(
            Arc::clone(&double),
            super::lexical_double::UNBOUNDED,
            WorkerLanes::isolated(2).collection,
            cancellation.clone(),
            Arc::from(super::lexical_double::PRODUCT_VERSION),
        );
        double.release_one();
        lane.request(
            super::lexical_write(&first, &ChangeSet::Full),
            Arc::clone(&first),
        );
        commit_state_within_bound(
            &lane,
            first.reads.tree_revision(),
            LexicalCommitState::Settled,
        )
        .await?;
        let every = double
            .applied()
            .pop()
            .ok_or("the first whole write reached the store")?;
        assert!(
            every.len() >= 2,
            "a store holding nothing takes every file: {every:?}"
        );

        let second = candidate_declaring(directory.path(), 1, "secondgamma")?;
        let revision = second.reads.tree_revision().to_owned();
        double.release_one();
        lane.request(super::lexical_write(&second, &ChangeSet::Full), second);
        commit_state_within_bound(&lane, &revision, LexicalCommitState::Settled).await?;

        assert_eq!(
            double.applied().pop(),
            Some(vec![rift_core::ProjectPath::new("lib.rs")?]),
            "the comparison writes the one file whose bytes moved"
        );
        assert_eq!(
            double
                .calls()
                .iter()
                .filter(|(form, _)| *form == "clear")
                .count(),
            1,
            "rows the same derivation stamped are kept, never cleared"
        );
        assert_eq!(
            index.tree_revision().await?.as_deref(),
            Some(revision.as_str())
        );
        assert!(
            !ranked_at(&index, &revision, "secondgamma")
                .await?
                .is_empty()
        );
        assert!(ranked_at(&index, &revision, "firstbeta").await?.is_empty());
        assert!(!ranked_at(&index, &revision, "keptalpha").await?.is_empty());
        cancellation.cancel();
        ended_within_bound(&lane).await?;
        Ok(())
    }

    /// A search index whose lexical tier accepts at most `unit_bytes_max` content bytes
    /// per unit, for the left-out cases.
    async fn search_index_bounded(
        database: &std::path::Path,
        unit_bytes_max: u32,
    ) -> TestResult<SearchIndex> {
        let defaults = LexicalIndexLimits::default();
        let lexical = LexicalIndexLimits::new(
            unit_bytes_max,
            defaults.pool_slots(),
            defaults.busy_timeout_ms(),
        );
        std::fs::create_dir_all(database)?;
        Ok(SearchIndex::open(database, lexical).await?)
    }

    /// One file document whose text is `bytes` long, for the bound cases: the content
    /// bound applies to file text, the one content a document stores.
    fn unit_of(path: &str, identity: &str, bytes: usize) -> TestResult<IndexDocument> {
        let fields = DocumentFields::empty()
            .with(SearchableField::Name, identity)
            .with(SearchableField::FileContent, "x".repeat(bytes));
        let document = IndexDocument::new(
            DocumentIdentity::new(identity)?,
            DocumentLocation::Project(rift_core::ProjectPath::new(path)?),
            DocumentKind::TextFile,
            fields,
        );
        Ok(document.at_byte_offset(0))
    }

    /// Whether `document` addresses the chunked guide the text-file cases write.
    fn names_guide(document: &IndexDocument) -> bool {
        document
            .project_path()
            .is_some_and(|path| path.as_str() == "guide.txt")
    }

    #[test]
    fn a_change_leaves_out_every_unit_over_the_bound() -> TestResult {
        let paths = ["a.rs", "b.rs", "c.rs"]
            .into_iter()
            .map(rift_core::ProjectPath::new)
            .collect::<Result<Vec<_>, _>>()?;
        let change = LexicalChange::new(
            paths,
            vec![
                unit_of("a.rs", "small", 8)?,
                unit_of("b.rs", "large", 9)?,
                unit_of("c.rs", "exact", 8)?,
            ],
        );

        let (kept, left_out) = super::within_unit_bound(change, 8);

        assert_eq!(
            kept.inserted()
                .iter()
                .map(|unit| unit.identity().as_str())
                .collect::<Vec<_>>(),
            ["small", "exact"]
        );
        assert_eq!(left_out.len(), 1);
        assert_eq!(
            left_out[0]
                .project_path()
                .map(rift_core::ProjectPath::as_str),
            Some("b.rs")
        );
        Ok(())
    }

    #[test]
    fn a_change_keeps_its_replaced_paths_and_file_keys_while_leaving_out_the_unit() -> TestResult {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::a_change_keeps_its_replaced_paths_and_file_keys_while_leaving_out_the_unit"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let path = rift_core::ProjectPath::new("grown.rs")?;
        let source = LexicalSource::new(fixture_file_key_1, "");
        let change = LexicalChange::new(vec![path.clone()], vec![unit_of("grown.rs", "grown", 9)?])
            .with_recorded(vec![(path.clone(), source.clone())]);

        let (change, left_out) = super::within_unit_bound(change, 8);

        assert_eq!(change.replaced(), std::slice::from_ref(&path));
        assert!(
            change.inserted().is_empty(),
            "the grown unit is left out: {:?}",
            change.inserted()
        );
        assert_eq!(
            change.recorded(),
            [(path, source)],
            "the file is not derived again until its bytes change"
        );
        assert_eq!(left_out.len(), 1);
        Ok(())
    }

    /// The lane commits the rest of the set when one file row exceeds the store's unit
    /// bound, stamps the revision, and records the unit it left out. The declaration
    /// inside that file keeps its own row, which holds no source. The store's own refusal
    /// is what this replaces: `lexical.rs` still refuses such a unit handed to it directly.
    #[tokio::test]
    async fn a_commit_leaves_out_an_oversized_unit_records_it_and_publishes_the_rest() -> TestResult
    {
        let directory = pinned_workspace()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let blob = format!("pub const BLOB: &str = \"{}\";\n", "b".repeat(96));
        fs::write(directory.path().join("blob.rs"), blob)?;
        let published = stable_candidate(directory.path(), 0)?;
        let index = Arc::new(search_index_bounded(&directory.path().join("search.db"), 64).await?);
        let cancellation = CancellationToken::new();
        let lane = LexicalLane::spawn(
            Arc::clone(&index),
            WorkerLanes::isolated(2).collection,
            cancellation.clone(),
            Arc::from(super::lexical_double::PRODUCT_VERSION),
        );
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;

        committed_through(
            &lane,
            &index,
            super::lexical_write(&published, &ChangeSet::Full),
            &published,
        )
        .await?;

        assert_eq!(
            index.tree_revision().await?.as_deref(),
            Some(published.reads.tree_revision()),
            "the commit publishes the rest of the set under the tree revision"
        );
        let ranked = ranked_at(&index, published.reads.tree_revision(), "beacon").await?;
        assert!(
            !ranked.is_empty(),
            "the sibling declaration stays searchable"
        );
        let blob = ranked_at(&index, published.reads.tree_revision(), "BLOB").await?;
        assert_eq!(
            blob.iter()
                .map(DocumentIdentity::as_str)
                .collect::<Vec<_>>(),
            ["rift://declaration/rust/blob.rs/BLOB"],
            "the oversized file row is absent and its declaration's row stays"
        );
        let recorded = drain.queued_records();
        let left_out = recorded
            .iter()
            .find(|record| record.message().contains("lexical unit left out"))
            .ok_or("the left-out unit is recorded")?;
        assert_eq!(left_out.level(), "warn");
        assert_eq!(left_out.component(), "index");
        assert!(
            left_out.fields().contains("blob.rs")
                && left_out.fields().contains("\"maximum\":\"64\""),
            "the record names the path and the bound: {}",
            left_out.fields()
        );
        cancellation.cancel();
        Ok(())
    }

    #[tokio::test]
    async fn a_change_commit_replaces_one_path_and_keeps_every_other_unit() -> TestResult {
        let directory = pinned_workspace()?;
        fs::write(directory.path().join("kept.rs"), "pub fn keptalpha() {}\n")?;
        fs::write(directory.path().join("moved.rs"), "pub fn firstbeta() {}\n")?;
        let first = stable_candidate(directory.path(), 0)?;
        let index = Arc::new(search_index(&directory.path().join("search.db")).await?);
        let cancellation = CancellationToken::new();
        let lane = LexicalLane::spawn(
            Arc::clone(&index),
            WorkerLanes::isolated(2).collection,
            cancellation.clone(),
            Arc::from(super::lexical_double::PRODUCT_VERSION),
        );
        committed_through(
            &lane,
            &index,
            super::lexical_write(&first, &ChangeSet::Full),
            &first,
        )
        .await?;

        fs::write(
            directory.path().join("moved.rs"),
            "pub fn secondgamma() {}\n",
        )?;
        let request = super::RebuildRequest {
            epoch: 1,
            work: super::PendingWork::naming([rift_core::ProjectPath::new("moved.rs")?]),
            previous: Some(Arc::clone(&first)),
            cancellation: CancellationToken::new(),
            observation: None,
        };
        let limits = WorkspaceIndexLimits::default();
        let WorkspaceCandidate::Stable {
            published: second,
            change_set,
        } = build_workspace_candidate(directory.path(), limits, &request)?
        else {
            return Err("a stable fixture must build a stable candidate".into());
        };
        committed_through(
            &lane,
            &index,
            super::lexical_write(&second, &change_set),
            &second,
        )
        .await?;

        assert_eq!(
            index.tree_revision().await?.as_deref(),
            Some(second.reads.tree_revision()),
            "the change commit stamps the revision its candidate answers under"
        );
        assert!(
            !ranked_at(&index, second.reads.tree_revision(), "secondgamma")
                .await?
                .is_empty(),
            "the changed path's new units are searchable"
        );
        assert!(
            ranked_at(&index, second.reads.tree_revision(), "firstbeta")
                .await?
                .is_empty(),
            "the changed path's previous units are gone"
        );
        assert!(
            !ranked_at(&index, second.reads.tree_revision(), "keptalpha")
                .await?
                .is_empty(),
            "a path the change set never named keeps its units"
        );
        cancellation.cancel();
        Ok(())
    }

    #[tokio::test]
    async fn a_repository_edit_lands_after_another_writer_releases_the_lock() -> TestResult {
        let directory = pinned_workspace()?;
        let root = directory.path();
        rift_history::fixture::init(root);
        let first = candidate_declaring(root, 0, "before")?;
        let index = Arc::new(search_index(&root.join(".git/search")).await?);
        let cancellation = CancellationToken::new();
        let _stop = cancellation.clone().drop_guard();
        let product = super::lexical_double::PRODUCT_VERSION;
        let collection = WorkerLanes::isolated(1).collection;
        let lane = LexicalLane::spawn(index, collection.clone(), cancellation, Arc::from(product));
        lane.request(LexicalWrite::Whole, Arc::clone(&first));
        tokio::time::timeout(
            LANE_WAIT_MAX,
            lane.write_finished(first.reads.tree_revision(), "search"),
        )
        .await??;

        let edited = candidate_declaring(root, 1, "edited")?;
        let policy = super::derivation_revision(product, &edited.configuration);
        assert!(first.reads.repository_generation(&policy)?.is_some());
        let database = rift_index::WorkspaceContentCache::repository_database_path(root)?
            .ok_or("repository database")?;
        let locker = rusqlite::Connection::open(database)?;
        locker.execute_batch("BEGIN IMMEDIATE")?;

        let revision = edited.reads.tree_revision();
        lane.request(
            LexicalWrite::Paths([ProjectPath::new("lib.rs")?].into_iter().collect()),
            Arc::clone(&edited),
        );
        tokio::time::timeout(LANE_WAIT_MAX, async {
            loop {
                let report = lane.commit_report(revision);
                if report.write == Some("running")
                    || matches!(report.state, LexicalCommitState::Owed { .. })
                {
                    break;
                }
                wait_for_lane_poll().await;
            }
        })
        .await?;
        let ordered = lane.write_finished(revision, "search");
        tokio::pin!(ordered);
        let early = tokio::time::timeout(Duration::from_millis(250), ordered.as_mut()).await;
        let while_locked = lane.commit_state(revision);
        let missing_while_locked = edited.reads.repository_generation(&policy)?.is_none();
        let worker = tokio::time::timeout(LANE_WAIT_MAX, collection.operations.acquire()).await??;
        let memory_symbols = edited.reads.workspace_index().symbols("edited")?;
        drop(worker);
        locker.execute_batch("COMMIT")?;

        let reader = match early {
            Ok(answer) => answer,
            Err(_elapsed) => tokio::time::timeout(LANE_WAIT_MAX, ordered).await?,
        };
        if let Err(error) = reader {
            // Give the idle lane a turn after unlock, with no second write handed to it.
            wait_for_lane_poll().await;
            let after_unlock = lane.commit_state(revision);
            let missing = edited.reads.repository_generation(&policy)?.is_none();
            panic!(
                "ordered reader got {error}; locked state {while_locked:?}; after unlock {after_unlock:?}, edited generation missing: {missing}"
            );
        }
        assert_eq!(while_locked, LexicalCommitState::Committing);
        assert!(missing_while_locked);
        assert_eq!(memory_symbols.len(), 1);
        assert_eq!(lane.commit_state(revision), LexicalCommitState::Settled);
        let generation = edited
            .reads
            .repository_generation(&policy)?
            .ok_or("edited generation")?;
        let hits = generation.search_lexical(
            &rift_ranking::ParsedQuery::parse("edited")?,
            rift_ranking::QueryPhase::Precise,
            None,
        )?;
        assert!(!hits.matches().is_empty());
        Ok(())
    }

    /// Hands `write` to `lane` for `published`, and waits under a bound until the store
    /// is stamped with that publication's tree revision.
    async fn committed_through(
        lane: &LexicalLane,
        index: &SearchIndex,
        write: LexicalWrite,
        published: &Arc<PublishedWorkspace>,
    ) -> TestResult {
        lane.request(write, Arc::clone(published));
        stamped_within_bound(index, published.reads.tree_revision()).await
    }

    /// Waits under a bound until `index` is stamped with `tree_revision`.
    async fn stamped_within_bound(index: &SearchIndex, tree_revision: &str) -> TestResult {
        for _attempt in 0..LANE_ATTEMPTS_MAX {
            if index.tree_revision().await?.as_deref() == Some(tree_revision) {
                return Ok(());
            }
            wait_for_lane_poll().await;
        }
        Err(format!("the lane never stamped {tree_revision}").into())
    }

    /// Waits under a bound until `lane` reports `tree_revision` as `state`.
    pub(crate) async fn commit_state_within_bound(
        lane: &LexicalLane,
        tree_revision: &str,
        state: LexicalCommitState,
    ) -> TestResult {
        for _attempt in 0..LANE_ATTEMPTS_MAX {
            if lane.commit_state(tree_revision) == state {
                return Ok(());
            }
            wait_for_lane_poll().await;
        }
        Err(format!(
            "the lane never reported {tree_revision} as {state:?}: {:?}",
            lane.commit_state(tree_revision)
        )
        .into())
    }

    /// Waits under a bound until `lane` runs the write for `tree_revision`: every write handed
    /// from then on waits behind it.
    pub(crate) async fn running_within_bound(
        lane: &LexicalLane,
        tree_revision: &str,
    ) -> TestResult {
        for _attempt in 0..LANE_ATTEMPTS_MAX {
            if lane.commit_report(tree_revision).write == Some("running") {
                return Ok(());
            }
            wait_for_lane_poll().await;
        }
        Err(format!(
            "the lane never ran the write for {tree_revision}: {:?}",
            lane.commit_report(tree_revision)
        )
        .into())
    }

    /// Waits under a bound until `lane` reports `tree_revision` as owed, and answers the
    /// cause it is owed for.
    pub(crate) async fn owed_within_bound(
        lane: &LexicalLane,
        tree_revision: &str,
    ) -> TestResult<String> {
        for _attempt in 0..LANE_ATTEMPTS_MAX {
            if let LexicalCommitState::Owed { cause } = lane.commit_state(tree_revision) {
                return Ok(cause);
            }
            wait_for_lane_poll().await;
        }
        Err(format!(
            "the lane never reported {tree_revision} as owed: {:?}",
            lane.commit_state(tree_revision)
        )
        .into())
    }

    /// Waits under a bound until `lane`'s task has ended.
    async fn ended_within_bound(lane: &LexicalLane) -> TestResult {
        for _attempt in 0..LANE_ATTEMPTS_MAX {
            if lane.has_ended() {
                return Ok(());
            }
            wait_for_lane_poll().await;
        }
        Err("the lane never ended".into())
    }

    /// The candidate `lib.rs` builds to at `epoch` once it declares `declaration`.
    fn candidate_declaring(
        root: &std::path::Path,
        epoch: u64,
        declaration: &str,
    ) -> TestResult<Arc<PublishedWorkspace>> {
        fs::write(
            root.join("lib.rs"),
            format!("pub fn {declaration}() {{}}\n"),
        )?;
        stable_candidate(root, epoch)
    }

    /// One change write naming `lib.rs`, for a lane that never reads the store's rows.
    fn change_naming_lib() -> TestResult<LexicalWrite> {
        Ok(LexicalWrite::Change(LexicalChange::new(
            vec![rift_core::ProjectPath::new("lib.rs")?],
            vec![unit_of(
                "lib.rs",
                "rift://declaration/rust/lib.rs/beacon",
                8,
            )?],
        )))
    }

    #[test]
    fn commit_deadline_is_floored_derived_and_capped() {
        assert_eq!(commit_deadline(0), LEXICAL_COMMIT_TIMEOUT);
        assert_eq!(commit_deadline(30_000), LEXICAL_COMMIT_TIMEOUT);
        assert_eq!(
            commit_deadline(30_001),
            LEXICAL_COMMIT_TIMEOUT + LEXICAL_UNIT_COMMIT_BUDGET
        );
        assert_eq!(commit_deadline(400_000), Duration::from_secs(400));
        assert_eq!(commit_deadline(600_000), LEXICAL_COMMIT_TIMEOUT_MAX);
        assert_eq!(commit_deadline(600_001), LEXICAL_COMMIT_TIMEOUT_MAX);
        assert_eq!(commit_deadline(usize::MAX), LEXICAL_COMMIT_TIMEOUT_MAX);
    }

    /// Publications of one tree whose `lib.rs` declares a different name each time.
    fn declaring_publications(
        root: &std::path::Path,
        count: u64,
    ) -> TestResult<Vec<Arc<PublishedWorkspace>>> {
        (0..count)
            .map(|epoch| candidate_declaring(root, epoch, &format!("declared{epoch}")))
            .collect()
    }

    #[test]
    fn a_backlog_merges_every_write_handed_while_one_waits_and_answers_for_each() -> TestResult {
        let directory = pinned_workspace()?;
        let publications = declaring_publications(directory.path(), 4)?;
        let revision = |epoch: usize| publications[epoch].reads.tree_revision().to_owned();
        let commit = |epoch: usize| -> TestResult<super::LexicalCommit> {
            Ok(super::LexicalCommit::new(
                change_naming_lib()?,
                Arc::clone(&publications[epoch]),
            ))
        };
        let mut backlog = super::LexicalBacklog::default();
        assert!(
            backlog.hand(commit(0)?).is_none(),
            "an empty lane holds the write as it is"
        );
        let released = backlog.hand(commit(1)?).ok_or("a second write merges")?;
        assert!(
            Arc::ptr_eq(&released, &publications[0]),
            "the merge releases the older publication"
        );
        assert!(backlog.hand(commit(2)?).is_some());
        let held = backlog.held.as_ref().ok_or("one write is held")?;
        assert!(
            Arc::ptr_eq(&held.published, &publications[2]),
            "the merged write derives from the newest publication"
        );
        assert!(matches!(held.write, super::LexicalWrite::Paths(_)));
        for epoch in 0..3 {
            assert_eq!(
                backlog.state_of(&revision(epoch)),
                LexicalCommitState::Committing,
                "every merged revision is committing"
            );
        }

        let (_taken, whole_owed) = backlog.take_next().ok_or("the merged write is held")?;
        assert!(!whole_owed);
        assert_eq!(
            backlog.state_of(&revision(0)),
            LexicalCommitState::Committing,
            "a running write answers for every revision merged into it"
        );
        backlog.owe_whole("the store refused".to_owned());
        backlog.running.clear();
        assert_eq!(
            backlog.state_of(&revision(2)),
            LexicalCommitState::Owed {
                cause: "the store refused".to_owned()
            }
        );
        assert!(backlog.hand(commit(3)?).is_none());
        let (_taken, whole_owed) = backlog.take_next().ok_or("the next write is held")?;
        assert!(whole_owed, "the owed comparison becomes the next write's");
        backlog.running.clear();
        assert_eq!(
            backlog.state_of(&revision(3)),
            LexicalCommitState::Settled,
            "nothing held, nothing running, nothing owed"
        );
        Ok(())
    }

    /// The whole tree counts as unwritten from the hand of its write until that write landed,
    /// and again while the store is owed one. A write of named paths never counts.
    #[test]
    fn a_backlog_counts_the_whole_tree_as_unwritten_until_its_write_landed() -> TestResult {
        let directory = pinned_workspace()?;
        let publications = declaring_publications(directory.path(), 2)?;
        let whole = super::LexicalCommit::new(LexicalWrite::Whole, Arc::clone(&publications[0]));
        let edit = || -> TestResult<super::LexicalCommit> {
            Ok(super::LexicalCommit::new(
                change_naming_lib()?,
                Arc::clone(&publications[1]),
            ))
        };
        let mut backlog = super::LexicalBacklog::default();
        assert!(!backlog.whole_unwritten(), "nothing was handed");
        backlog.hand(whole);
        assert!(backlog.whole_unwritten(), "the write is held");
        backlog.take_next().ok_or("the whole write is held")?;
        backlog.hand(edit()?);
        assert!(backlog.whole_unwritten(), "it runs, with an edit behind it");
        backlog.end_running();
        assert!(!backlog.whole_unwritten(), "only the edit is left");

        backlog.take_next().ok_or("the edit is held")?;
        assert!(!backlog.whole_unwritten(), "the edit runs");
        backlog.end_running();
        backlog.owe_whole("the store refused".to_owned());
        assert!(backlog.whole_unwritten(), "the store is owed a whole write");
        backlog.hand(edit()?);
        backlog.take_next().ok_or("the next edit is held")?;
        assert!(backlog.whole_unwritten(), "the edit runs as a whole write");
        backlog.end_running();
        assert!(!backlog.whole_unwritten());
        Ok(())
    }

    #[test]
    fn a_merged_write_stays_whole_once_either_side_is_whole_or_its_paths_pass_the_bound()
    -> TestResult {
        let path = |name: &str| rift_core::ProjectPath::new(name);
        let named = |names: &[&str]| -> TestResult<LexicalWrite> {
            Ok(LexicalWrite::Paths(
                names
                    .iter()
                    .map(|name| path(name))
                    .collect::<Result<_, _>>()?,
            ))
        };
        let merged = named(&["a.rs"])?.merged_with(named(&["b.rs", "a.rs"])?);
        let LexicalWrite::Paths(paths) = merged else {
            return Err("two named writes merge into their union".into());
        };
        assert_eq!(paths.len(), 2);
        assert!(matches!(
            LexicalWrite::Whole.merged_with(named(&["a.rs"])?),
            LexicalWrite::Whole
        ));
        assert!(matches!(
            named(&["a.rs"])?.merged_with(LexicalWrite::Whole),
            LexicalWrite::Whole
        ));
        let many = (0..=LEXICAL_HELD_PATHS_MAX)
            .map(|index| path(&format!("f{index}.rs")))
            .collect::<Result<_, _>>()?;
        assert!(
            matches!(
                LexicalWrite::Paths(many).merged_with(named(&["a.rs"])?),
                LexicalWrite::Whole
            ),
            "a union past the bound compares the whole publication instead"
        );
        assert!(
            named(&[])?.is_empty(),
            "a write naming no path owes the store nothing"
        );
        assert!(!named(&["a.rs"])?.is_empty());
        assert!(!LexicalWrite::Whole.is_empty());
        Ok(())
    }

    #[test]
    fn a_merged_write_answers_for_the_newest_revisions_within_the_bound() -> TestResult {
        let directory = pinned_workspace()?;
        let publications = declaring_publications(directory.path(), 2)?;
        let mut held =
            super::LexicalCommit::new(change_naming_lib()?, Arc::clone(&publications[0]));
        held.answers = (0..LEXICAL_HELD_REVISIONS_MAX)
            .map(|index| format!("revision{index}"))
            .collect();
        let newer = super::LexicalCommit::new(change_naming_lib()?, Arc::clone(&publications[1]));
        let (merged, _released) = held.merged_with(newer);
        assert_eq!(merged.answers.len(), LEXICAL_HELD_REVISIONS_MAX);
        assert!(
            !merged.answers_for("revision0"),
            "the oldest revision falls out first"
        );
        assert!(merged.answers_for(publications[1].reads.tree_revision()));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_rebuild_publishes_while_the_lane_still_holds_its_transaction() -> TestResult {
        let directory = pinned_workspace()?;
        let (validation, _receiver) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let first = candidate_declaring(directory.path(), 0, "firstbeta")?;
        let state = Arc::new(RwLock::new(IndexState {
            current: Arc::clone(&first),
            failure: None,
        }));
        let index = Arc::new(search_index(&directory.path().join("search.db")).await?);
        let double = StoreDouble::new();
        double.attach(Arc::clone(&index));
        let cancellation = CancellationToken::new();
        let lane = LexicalLane::spawn_over(
            Arc::clone(&double),
            super::lexical_double::UNBOUNDED,
            WorkerLanes::isolated(2).collection,
            cancellation.clone(),
            Arc::from(super::lexical_double::PRODUCT_VERSION),
        );
        double.release_one();
        committed_through(
            &lane,
            &index,
            super::lexical_write(&first, &ChangeSet::Full),
            &first,
        )
        .await?;

        fs::write(directory.path().join("lib.rs"), "pub fn secondgamma() {}\n")?;
        validation.observe_paths([rift_core::ProjectPath::new("lib.rs")?])?;
        let outcome =
            rebuilt_through(directory.path(), &state, &validation, Some(lane.clone())).await?;

        assert_eq!(
            outcome,
            RebuildOutcome::Published,
            "the rebuild publishes without waiting for the transaction"
        );
        let current = Arc::clone(&state.read().await.current);
        assert_eq!(
            index.tree_revision().await?.as_deref(),
            Some(first.reads.tree_revision()),
            "the store still holds the previous tree while the transaction is held"
        );
        commit_state_within_bound(
            &lane,
            current.reads.tree_revision(),
            LexicalCommitState::Committing,
        )
        .await?;

        double.release_one();
        stamped_within_bound(&index, current.reads.tree_revision()).await?;
        assert!(
            !ranked_at(&index, current.reads.tree_revision(), "secondgamma")
                .await?
                .is_empty(),
            "the published tree's units are searchable once the transaction lands"
        );
        commit_state_within_bound(
            &lane,
            current.reads.tree_revision(),
            LexicalCommitState::Settled,
        )
        .await?;
        cancellation.cancel();
        Ok(())
    }

    /// A whole write reads the file keys the store recorded before it opens a transaction, so a
    /// store that refuses the read leaves the comparison owed with the store's own cause,
    /// and the next publication compares again once the store answers.
    #[tokio::test]
    async fn a_refused_recorded_file_key_read_leaves_the_whole_comparison_owed() -> TestResult {
        let directory = pinned_workspace()?;
        let first = candidate_declaring(directory.path(), 0, "firstbeta")?;
        let second = candidate_declaring(directory.path(), 1, "secondgamma")?;
        let double = StoreDouble::new();
        let cancellation = CancellationToken::new();
        let lane = LexicalLane::spawn_over(
            Arc::clone(&double),
            super::lexical_double::UNBOUNDED,
            WorkerLanes::isolated(2).collection,
            cancellation.clone(),
            Arc::from(super::lexical_double::PRODUCT_VERSION),
        );

        double.refuse_reads();
        lane.request(
            super::lexical_write(&first, &ChangeSet::Full),
            Arc::clone(&first),
        );
        let cause = owed_within_bound(&lane, first.reads.tree_revision()).await?;
        assert!(
            cause.contains("the double refuses reads"),
            "the owed cause is the store's own: {cause}"
        );
        assert!(
            lane.owes_whole(),
            "a refused read leaves the comparison owed"
        );
        assert!(
            double.calls().is_empty(),
            "no transaction opens without the recorded file keys"
        );

        double.accept_reads();
        double.release_one();
        lane.request(change_naming_lib()?, Arc::clone(&second));
        let calls = double.calls_within_bound(2).await?;
        assert_eq!(
            calls,
            vec![
                ("clear", String::new()),
                ("apply", second.reads.tree_revision().to_owned()),
            ],
            "the next publication compares its whole tree with the store"
        );
        commit_state_within_bound(
            &lane,
            second.reads.tree_revision(),
            LexicalCommitState::Settled,
        )
        .await?;
        cancellation.cancel();
        Ok(())
    }

    #[tokio::test]
    async fn a_failing_commit_leads_to_a_whole_comparison_on_the_next_publication() -> TestResult {
        let directory = pinned_workspace()?;
        let first = candidate_declaring(directory.path(), 0, "firstbeta")?;
        let second = candidate_declaring(directory.path(), 1, "secondgamma")?;
        let third = candidate_declaring(directory.path(), 2, "thirddelta")?;
        let double = StoreDouble::new();
        let cancellation = CancellationToken::new();
        let lane = LexicalLane::spawn_over(
            Arc::clone(&double),
            super::lexical_double::UNBOUNDED,
            WorkerLanes::isolated(2).collection,
            cancellation.clone(),
            Arc::from(super::lexical_double::PRODUCT_VERSION),
        );
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;

        double.release_one();
        lane.request(
            super::lexical_write(&first, &ChangeSet::Full),
            Arc::clone(&first),
        );
        double.calls_within_bound(2).await?;
        commit_state_within_bound(
            &lane,
            first.reads.tree_revision(),
            LexicalCommitState::Settled,
        )
        .await?;

        double.refuse_changes();
        double.release_one();
        lane.request(change_naming_lib()?, Arc::clone(&second));
        let cause = owed_within_bound(&lane, second.reads.tree_revision()).await?;
        assert!(
            cause.contains("the double refuses changes"),
            "the owed cause is the store's own: {cause}"
        );
        assert!(
            lane.owes_whole(),
            "a failed change leaves a whole comparison owed"
        );
        let recorded = drain.queued_records();
        let failure = recorded
            .iter()
            .find(|record| record.message().contains("the lexical commit failed"))
            .ok_or("the failed commit must be recorded")?;
        assert_eq!(failure.level(), "error");
        assert!(
            failure.fields().contains("the double refuses changes"),
            "the record carries the store's own cause: {}",
            failure.fields()
        );

        double.accept_changes();
        double.release_one();
        lane.request(change_naming_lib()?, Arc::clone(&third));
        let calls = double.calls_within_bound(5).await?;
        assert_eq!(
            calls,
            vec![
                ("clear", String::new()),
                ("apply", first.reads.tree_revision().to_owned()),
                ("apply", second.reads.tree_revision().to_owned()),
                ("clear", String::new()),
                ("apply", third.reads.tree_revision().to_owned()),
            ],
            "the publication after a failed change compares its whole tree with the store"
        );
        commit_state_within_bound(
            &lane,
            third.reads.tree_revision(),
            LexicalCommitState::Settled,
        )
        .await?;
        assert!(
            !lane.owes_whole(),
            "a landed whole comparison pays what was owed"
        );
        cancellation.cancel();
        Ok(())
    }

    #[tokio::test]
    async fn a_transaction_past_its_deadline_is_recorded_and_the_lane_keeps_waiting() -> TestResult
    {
        let directory = pinned_workspace()?;
        let published = candidate_declaring(directory.path(), 0, "beacon")?;
        let double = StoreDouble::new();
        let cancellation = CancellationToken::new();
        let lane = LexicalLane::spawn_over(
            Arc::clone(&double),
            super::lexical_double::UNBOUNDED,
            WorkerLanes::isolated(2).collection,
            cancellation.clone(),
            Arc::from(super::lexical_double::PRODUCT_VERSION),
        );
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;

        let write = change_naming_lib()?;
        let deadline = commit_deadline(1);
        assert_eq!(
            deadline, LEXICAL_COMMIT_TIMEOUT,
            "a small set gets the floor"
        );
        lane.request(write, Arc::clone(&published));
        double.calls_within_bound(1).await?;

        // Rayon runs on wall time. Advance the clock only after the store
        // has received the transaction whose deadline we are exercising.
        tokio::time::pause();
        tokio::time::sleep(deadline + Duration::from_millis(1)).await;
        let recorded = drain.queued_records();
        let delay = recorded
            .iter()
            .find(|record| record.message().contains("ran past its deadline"))
            .ok_or("the delay must be recorded once the deadline passes")?;
        assert_eq!(delay.level(), "error");
        assert_eq!(
            lane.commit_state(published.reads.tree_revision()),
            LexicalCommitState::Committing,
            "the lane keeps waiting for the transaction past its deadline"
        );
        assert!(
            !lane.owes_whole(),
            "a delayed transaction is not yet a missed one"
        );

        double.release_one();
        commit_state_within_bound(
            &lane,
            published.reads.tree_revision(),
            LexicalCommitState::Settled,
        )
        .await?;
        assert!(
            !lane.owes_whole(),
            "a transaction that ended well after its deadline owes nothing"
        );
        cancellation.cancel();
        Ok(())
    }

    /// A lane cancelled while its transaction waits at the store's gate aborts that
    /// transaction: the store sees the write's future dropped, and the lane ends within a
    /// bound far under `LEXICAL_COMMIT_TIMEOUT` instead of after the transaction.
    #[tokio::test]
    async fn a_cancelled_lane_aborts_the_transaction_it_was_running() -> TestResult {
        let directory = pinned_workspace()?;
        let published = candidate_declaring(directory.path(), 0, "beacon")?;
        let double = StoreDouble::new();
        let cancellation = CancellationToken::new();
        let lane = LexicalLane::spawn_over(
            Arc::clone(&double),
            super::lexical_double::UNBOUNDED,
            WorkerLanes::isolated(2).collection,
            cancellation.clone(),
            Arc::from(super::lexical_double::PRODUCT_VERSION),
        );
        lane.request(
            super::lexical_write(&published, &ChangeSet::Full),
            Arc::clone(&published),
        );
        // A store holding nothing it can keep is cleared before a whole write lands, so the
        // transaction waits at the gate once the apply follows the clear.
        assert_eq!(
            double.calls_within_bound(2).await?,
            vec![
                ("clear", String::new()),
                ("apply", published.reads.tree_revision().to_owned()),
            ]
        );
        assert_eq!(
            double.dropped_while_held(),
            0,
            "the held write's future lives while the lane runs"
        );

        cancellation.cancel();
        tokio::time::timeout(LEXICAL_COMMIT_TIMEOUT / 10, ended_within_bound(&lane))
            .await
            .map_err(|_| "the lane must end far under the commit timeout")??;
        assert_eq!(
            double.dropped_while_held(),
            1,
            "the abort dropped the transaction the store still held"
        );
        let LexicalCommitState::Owed { cause } = lane.commit_state(published.reads.tree_revision())
        else {
            return Err("an aborted transaction leaves a whole comparison owed".into());
        };
        assert!(
            cause.contains("the lexical lane ended while the transaction ran"),
            "the owed cause names the cancellation: {cause}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_cancelled_lane_aborts_a_transaction_past_its_deadline() -> TestResult {
        let directory = pinned_workspace()?;
        let published = candidate_declaring(directory.path(), 0, "beacon")?;
        let double = StoreDouble::new();
        let cancellation = CancellationToken::new();
        let lane = LexicalLane::spawn_over(
            Arc::clone(&double),
            super::lexical_double::UNBOUNDED,
            WorkerLanes::isolated(2).collection,
            cancellation.clone(),
            Arc::from(super::lexical_double::PRODUCT_VERSION),
        );
        lane.request(
            super::lexical_write(&published, &ChangeSet::Full),
            Arc::clone(&published),
        );
        // A store holding nothing it can keep is cleared before a whole write lands, so the
        // transaction waits at the gate once the apply follows the clear.
        assert_eq!(
            double.calls_within_bound(2).await?,
            vec![
                ("clear", String::new()),
                ("apply", published.reads.tree_revision().to_owned()),
            ]
        );
        assert_eq!(
            double.dropped_while_held(),
            0,
            "the held write's future lives while the lane runs"
        );

        // Rayon runs on wall time. Advance the clock only after the store
        // has received the transaction whose deadline we are exercising.
        tokio::time::pause();
        tokio::time::sleep(LEXICAL_COMMIT_TIMEOUT + Duration::from_millis(1)).await;
        cancellation.cancel();
        tokio::time::timeout(LEXICAL_COMMIT_TIMEOUT / 10, ended_within_bound(&lane))
            .await
            .map_err(|_| "the lane must end far under the commit timeout")??;
        assert_eq!(
            double.dropped_while_held(),
            1,
            "the abort dropped the transaction the store still held"
        );
        let LexicalCommitState::Owed { cause } = lane.commit_state(published.reads.tree_revision())
        else {
            return Err("an aborted transaction leaves a whole comparison owed".into());
        };
        assert!(
            cause.contains("the lexical lane ended while the transaction ran"),
            "the owed cause names the cancellation: {cause}"
        );
        Ok(())
    }

    /// Bounds that write every file in a transaction of its own.
    const ONE_FILE_PER_PART: super::LexicalLaneBounds = super::LexicalLaneBounds {
        unit_bytes_max: usize::MAX,
        transaction_units_max: 1,
        transaction_bytes_max: usize::MAX,
    };

    fn write_three_files(root: &std::path::Path) -> TestResult {
        for (file, declaration) in [
            ("a.rs", "alphaone"),
            ("b.rs", "betatwo"),
            ("c.rs", "gammathree"),
        ] {
            fs::write(root.join(file), format!("pub fn {declaration}() {{}}\n"))?;
        }
        Ok(())
    }

    /// A tree of three declaring files and the publication of it.
    fn three_file_publication(root: &std::path::Path) -> TestResult<Arc<PublishedWorkspace>> {
        write_three_files(root)?;
        stable_candidate(root, 0)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_queued_edit_writes_between_the_first_publications_transactions() -> TestResult {
        check_queued_edit(None).await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_save_before_the_first_import_precedes_it() -> TestResult {
        check_queued_edit(Some(0)).await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_save_after_the_first_import_precedes_the_second() -> TestResult {
        check_queued_edit(Some(1)).await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_save_is_searchable_between_files_of_the_first_commit() -> TestResult {
        // Queue the edit after a batch of the first commit. A writer that
        // yields only between commits has already stored that entire commit.
        tokio::time::timeout(Duration::from_secs(120), queued_edit(Some(0), 64)).await?
    }

    fn hold_one_batch(
        lane: &LexicalLane,
        turn: usize,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (arrived, waiting) = tokio::sync::oneshot::channel();
        let (release, held) = tokio::sync::oneshot::channel();
        lane.queue
            .pauses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_back((turn, arrived, held));
        (waiting, release)
    }

    async fn check_queued_edit(commits: Option<usize>) -> TestResult {
        tokio::time::timeout(Duration::from_secs(120), queued_edit(commits, 0)).await?
    }

    async fn queued_edit(commits: Option<usize>, historical_files: usize) -> TestResult {
        let import = commits.is_some();
        let directory = pinned_workspace()?;
        let root = directory.path();
        rift_history::fixture::init(root);
        fs::write(root.join("d.rs"), "pub fn later() {}\n")?;
        if import {
            let path = |number| root.join(format!("old{number}.rs"));
            for number in 0..historical_files {
                fs::write(path(number), "pub fn previous() {}")?;
            }
            rift_history::fixture::commit_all(root, "first");
            for number in 0..historical_files {
                fs::remove_file(path(number))?;
            }
        }
        write_three_files(root)?;
        if import {
            rift_history::fixture::commit_all(root, "second");
        }
        let (server, mut context, _invalidations) =
            crate::server::RiftMcp::with_test_writer(root, ONE_FILE_PER_PART).await?;
        let lane = context.lexical.clone().ok_or("missing writer")?;
        // Pause outside the worker, just before the save poll, then again
        // before any further import or search batch can run.
        let turn = 1 + commits.unwrap_or_default() + usize::from(historical_files > 0);
        let (started, resume) = hold_one_batch(&lane, turn);
        let (waiting, release) = hold_one_batch(&lane, turn + 1);
        let reader = HeldContextReader::install(&mut context);
        pending_complete_publication(&context).await?;
        started.await?;
        check_turns(root, commits, 0)?;
        fs::write(root.join("c.rs"), "pub fn edited() {}\n")?;
        context
            .validation
            .observe_paths([ProjectPath::new("c.rs")?])?;
        let request = context.validation.take_pending();
        assert_eq!(
            super::rebuild_workspace(&context, request, super::workspace_capture()).await?,
            RebuildOutcome::Published
        );
        let edited = Arc::clone(&context.published.read().await.current);
        assert_eq!(
            edited.reads.dependency_context_state(),
            rift_server::DependencyContextState::Pending
        );
        let revision = edited.reads.tree_revision().to_owned();
        let policy = super::derivation_revision(
            &rift_analysis::analyzer_revision().0,
            &edited.configuration,
        );
        let reads = Arc::clone(&edited.reads);
        resume.send(()).map_err(|()| "writer stopped before save")?;
        waiting.await?;
        check_turns(root, commits, 1)?;
        if import {
            compare_with_head(root, &reads)?;
        }
        let source = reads
            .workspace_index()
            .file(&ProjectPath::new("c.rs")?)
            .ok_or("source")?;
        assert_eq!(source.source(), "pub fn edited() {}\n");
        assert_eq!(lane.commit_state(&revision), LexicalCommitState::Committing);
        {
            assert!(reads.repository_generation(&policy)?.is_none());
            let (generation, partial) = reads
                .workspace_index()
                .repository_search(&policy)?
                .ok_or("edit must be searchable while the later cold batch is held")?;
            assert!(partial);
            let hits = generation.search_lexical(
                &rift_ranking::ParsedQuery::parse("edited")?,
                rift_ranking::QueryPhase::Precise,
                None,
            )?;
            assert!(!hits.matches().is_empty());
            assert_eq!(reads.workspace_index().symbols("edited")?.len(), 1);
        }
        let outcome = server.check_partial_search(&edited).await;
        release.send(()).map_err(|()| "writer stopped after save")?;
        outcome?;
        lane.write_finished(&revision, "saved edit").await?;
        server.check_completed_search(|| reader.release()).await?;
        assert_eq!(
            lane.queue.first_base.get(),
            Some(edited.reads.workspace_revision()),
            "the next write must start from the revision published by the stage"
        );
        let complete = reads
            .repository_generation(&policy)?
            .ok_or("published edit")?;
        for (word, expected) in [("edited", true), ("gammathree", false)] {
            let hits = complete.search_lexical(
                &rift_ranking::ParsedQuery::parse(word)?,
                rift_ranking::QueryPhase::Precise,
                None,
            )?;
            assert_eq!(!hits.matches().is_empty(), expected, "{word}");
        }
        check_edited_row_order(root, &revision, import)
    }

    fn check_turns(root: &std::path::Path, expected: Option<usize>, edits: usize) -> TestResult {
        let path = rift_index::WorkspaceContentCache::repository_database_path(root)?
            .ok_or("repository")?;
        let db = rusqlite::Connection::open(path)?;
        // A commit has its Git id as its revision. Its files are durable
        // between turns, but the retained set changes only after both commits.
        let (published, commits, staged): (i64, i64, i64) = db.query_row(
            "SELECT (SELECT count(*) FROM repo_commits),
                    (SELECT count(*) FROM repo_generations WHERE revision=git_commit), count(*)
             FROM repo_paths p JOIN repo_stages s USING(generation)
             JOIN repo_generations g ON g.id=p.generation WHERE g.revision IS NOT g.git_commit",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!(published, 0);
        assert_eq!(commits, i64::try_from(expected.unwrap_or_default())?);
        assert_eq!(
            staged,
            i64::from(expected.is_none()) + i64::try_from(edits)?
        );
        Ok(())
    }

    fn check_edited_row_order(root: &std::path::Path, revision: &str, import: bool) -> TestResult {
        let path = rift_index::WorkspaceContentCache::repository_database_path(root)?
            .ok_or("repository")?;
        let db = rusqlite::Connection::open(path)?;
        let commits: i64 =
            db.query_row("SELECT count(*) FROM repo_commits", [], |row| row.get(0))?;
        assert_eq!(commits, if import { 2 } else { 0 });
        let mut query = db.prepare(
            "SELECT l.path, CAST(b.bytes AS TEXT) FROM repo_views v
             JOIN repo_live l ON l.view=v.id
             JOIN repo_generations g ON g.id=v.generation
             JOIN repo_paths p ON p.lexical=l.lexical JOIN repo_payloads b ON b.source_key=p.source
             WHERE g.revision=?1 ORDER BY l.lexical",
        )?;
        let rows = query
            .query_map([revision], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[usize::from(import)].0, "a.rs");
        assert_eq!(
            rows[usize::from(!import)],
            ("c.rs".to_owned(), "pub fn edited() {}\n".to_owned())
        );
        assert_eq!(rows[2].0, "b.rs");
        assert_eq!(rows[3].0, "d.rs");
        Ok(())
    }

    #[tokio::test]
    async fn a_public_seed_can_be_awaited_on_the_runtime_thread() -> TestResult {
        let directory = pinned_workspace()?;
        let root = directory.path();
        rift_history::fixture::init(root);
        write_three_files(root)?;
        rift_history::fixture::commit_all(root, "first");
        let published = stable_candidate(root, 0)?;
        let cache = rift_index::WorkspaceContentCache::default().for_workspace(root)?;
        let visibility = published.configuration.source_visibility();
        published
            .reads
            .seed_repository_generations(
                &visibility,
                1,
                "public",
                &cache,
                (&Arc::default(), || false),
            )
            .await?;
        let view = cache
            .repository_view(published.reads.workspace_index().namespace(), "public")?
            .ok_or("repository")?
            .selecting(&visibility);
        let head = crate::peers::main_head(root).ok_or("commit")?;
        assert!(view.commit(&head)?.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn a_sync_waits_only_for_the_writes_already_queued() -> TestResult {
        use futures_util::FutureExt as _;
        let directory = pinned_workspace()?;
        let published = three_file_publication(directory.path())?;
        let lane = LexicalLane {
            queue: Arc::default(),
        };
        let queue = || {
            let commit = super::LexicalCommit::new(LexicalWrite::Hold, Arc::clone(&published));
            drop(lane.queue.locked().hand(commit));
        };
        queue();
        drop(lane.queue.locked().take_next());
        queue();
        let mut wait = std::pin::pin!(lane.edits_first());
        for turn in 0..2 {
            assert!(wait.as_mut().now_or_never().is_none(), "turn {turn}");
            lane.queue.locked().end_running();
            drop(lane.queue.locked().take_next());
            queue();
            lane.queue.landed.notify_waiters();
        }
        assert!(
            wait.as_mut().now_or_never().is_some(),
            "later saves must wait"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_first_commit_during_capture_requires_a_new_snapshot() -> TestResult {
        let directory = pinned_workspace()?;
        let root = directory.path();
        rift_history::fixture::init(root);
        write_three_files(root)?;
        let (mut context, _invalidations) = initial_preparation_context(root)?;
        let _reader = HeldContextReader::install(&mut context);
        pending_complete_publication(&context).await?;
        fs::write(root.join("c.rs"), "pub fn edited() {}")?;
        context
            .validation
            .observe_paths([ProjectPath::new("c.rs")?])?;
        let request = context.validation.take_pending();
        let capture = super::workspace_capture();
        let changed = std::sync::atomic::AtomicBool::new(false);
        let outcome = super::rebuild_workspace(
            &context,
            request,
            move |root: &std::path::Path, limits, request: &RebuildRequest| {
                let result = capture(root, limits, request)?;
                if matches!(result, WorkspaceCandidate::Stable { .. })
                    && !changed.swap(true, Ordering::SeqCst)
                {
                    fs::write(root.join("a.rs"), "pub fn committed() {}")
                        .expect("write at checkout");
                    rift_history::fixture::commit_all(root, "first");
                }
                Ok(result)
            },
        )
        .await?;
        assert_eq!(outcome, RebuildOutcome::Published);
        let reads = Arc::clone(&context.published.read().await.current.reads);
        assert_eq!(reads.workspace_index().symbols("committed")?.len(), 1);
        Ok(())
    }

    #[test]
    fn a_save_keeps_its_head_and_only_new_paths_replace_earlier_rows() -> TestResult {
        use rift_index::repository_generation::PublicationEdits as _;
        let directory = pinned_workspace()?;
        let root = directory.path();
        let first = three_file_publication(root)?;
        let queue = super::LexicalQueue::default();
        let edits = super::QueuedEdits {
            queue: &queue,
            configuration: &first.configuration,
        };
        let mut revision = first.revision;
        for (path, head) in [("a.rs", None), ("b.rs", Some("new"))] {
            fs::write(root.join(path), "pub fn updated() {}")?;
            let next = stable_candidate(root, 1)?;
            let paths = [ProjectPath::new(path)?]
                .into_iter()
                .collect::<BTreeSet<_>>();
            let newest = next.revision;
            let mut save = super::LexicalCommit::new(LexicalWrite::Paths(paths.clone()), next);
            save.head = super::CheckoutHead::Captured(head.map(str::to_owned));
            drop(queue.locked().hand(save));
            assert!(edits.pending(&revision, Some("old")).is_none());
            let (index, written) = edits.pending(&revision, head).ok_or("missing save")?;
            assert_eq!(written, paths);
            assert_eq!(index.tree_revision(), newest.to_string());
            revision = newest;
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_write_past_the_transaction_bound_commits_in_parts_and_stamps_the_last() -> TestResult
    {
        let directory = pinned_workspace()?;
        let published = three_file_publication(directory.path())?;
        let revision = published.reads.tree_revision().to_owned();
        let index = Arc::new(search_index(&directory.path().join("search.db")).await?);
        let double = StoreDouble::new();
        double.attach(Arc::clone(&index));
        let cancellation = CancellationToken::new();
        let _cancel = cancellation.clone().drop_guard();
        let lane = LexicalLane::spawn_over(
            Arc::clone(&double),
            ONE_FILE_PER_PART,
            WorkerLanes::isolated(2).collection,
            cancellation.clone(),
            Arc::from(super::lexical_double::PRODUCT_VERSION),
        );
        lane.request(
            super::lexical_write(&published, &ChangeSet::Full),
            published,
        );

        double.release_one();
        double.calls_within_bound(3).await?;
        assert_eq!(
            index.tree_revision().await?,
            None,
            "a part before the last stamps no publication"
        );
        assert_eq!(lane.commit_state(&revision), LexicalCommitState::Committing);

        for _part in 0..16 {
            double.release_one();
        }
        commit_state_within_bound(&lane, &revision, LexicalCommitState::Settled).await?;
        let calls = double.calls();
        let applies: Vec<&String> = calls
            .iter()
            .filter(|(form, _)| *form == "apply")
            .map(|(_, stamped)| stamped)
            .collect();
        assert!(applies.len() >= 3, "every file commits alone: {calls:?}");
        let (last, earlier) = applies.split_last().ok_or("the write reached the store")?;
        assert!(
            earlier.iter().all(|stamped| stamped.is_empty()),
            "{calls:?}"
        );
        assert_eq!(**last, revision, "the last part stamps the publication");
        for declaration in ["alphaone", "betatwo", "gammathree"] {
            assert!(!ranked_at(&index, &revision, declaration).await?.is_empty());
        }
        cancellation.cancel();
        ended_within_bound(&lane).await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_stop_between_parts_keeps_whole_files_and_the_next_start_writes_the_rest()
    -> TestResult {
        let directory = pinned_workspace()?;
        let published = three_file_publication(directory.path())?;
        let revision = published.reads.tree_revision().to_owned();
        let derivation = super::derivation_revision(
            super::lexical_double::PRODUCT_VERSION,
            &published.configuration,
        );
        let index = Arc::new(search_index(&directory.path().join("search.db")).await?);
        let stopped = StoreDouble::new();
        stopped.attach(Arc::clone(&index));
        let cancellation = CancellationToken::new();
        let lane = LexicalLane::spawn_over(
            Arc::clone(&stopped),
            ONE_FILE_PER_PART,
            WorkerLanes::isolated(2).collection,
            cancellation.clone(),
            Arc::from(super::lexical_double::PRODUCT_VERSION),
        );
        lane.request(
            super::lexical_write(&published, &ChangeSet::Full),
            Arc::clone(&published),
        );
        stopped.release_one();
        stopped.calls_within_bound(3).await?;
        cancellation.cancel();
        ended_within_bound(&lane).await?;
        assert_eq!(
            stopped.dropped_while_held(),
            1,
            "the stop aborts the held part"
        );
        assert_eq!(index.tree_revision().await?, None);
        let kept = index
            .recorded_lexical_files(&derivation)
            .await?
            .ok_or("the committed part recorded its file")?;
        assert_eq!(kept.len(), 1, "one part landed before the stop");

        let restarted = StoreDouble::new();
        restarted.attach(Arc::clone(&index));
        let cancellation = CancellationToken::new();
        let _cancel = cancellation.clone().drop_guard();
        let lane = LexicalLane::spawn_over(
            Arc::clone(&restarted),
            super::lexical_double::UNBOUNDED,
            WorkerLanes::isolated(2).collection,
            cancellation.clone(),
            Arc::from(super::lexical_double::PRODUCT_VERSION),
        );
        restarted.release_one();
        lane.request(
            super::lexical_write(&published, &ChangeSet::Full),
            published,
        );
        commit_state_within_bound(&lane, &revision, LexicalCommitState::Settled).await?;
        let written = restarted.applied().pop().ok_or("the restart wrote once")?;
        for (path, _file_key) in kept.iter() {
            assert!(
                !written.contains(path),
                "{path} was already written: {written:?}"
            );
        }
        assert!(
            restarted.calls().iter().all(|(form, _)| *form != "clear"),
            "the restart keeps the rows the stopped write left"
        );
        assert_eq!(
            index.tree_revision().await?.as_deref(),
            Some(revision.as_str())
        );
        for declaration in ["alphaone", "betatwo", "gammathree"] {
            assert!(!ranked_at(&index, &revision, declaration).await?.is_empty());
        }
        cancellation.cancel();
        Ok(())
    }

    /// Distinct analyzer build revisions used to prove persisted derivation changes.
    pub(crate) const ANALYZER_A: &str =
        "006b8433ba06679f06a3c7f0743d65634d32c340000000000000000000000000000";
    pub(crate) const ANALYZER_B: &str =
        "006b8433ba06679f06a3c7f0743d65634d32c340000000000000000000000000001";

    /// Spawns a lane over `index` deriving under `analyzer_revision`, hands it one
    /// whole write of `published`, and returns the store double once the write settled.
    async fn whole_write_under(
        index: &Arc<SearchIndex>,
        published: &Arc<PublishedWorkspace>,
        analyzer_revision: &str,
    ) -> TestResult<Arc<StoreDouble>> {
        let revision = published.reads.tree_revision().to_owned();
        let store = StoreDouble::new();
        store.attach(Arc::clone(index));
        let cancellation = CancellationToken::new();
        let _cancel = cancellation.clone().drop_guard();
        let lane = LexicalLane::spawn_over(
            Arc::clone(&store),
            super::lexical_double::UNBOUNDED,
            WorkerLanes::isolated(2).collection,
            cancellation.clone(),
            Arc::from(analyzer_revision),
        );
        store.release_one();
        lane.request(
            super::lexical_write(published, &ChangeSet::Full),
            Arc::clone(published),
        );
        commit_state_within_bound(&lane, &revision, LexicalCommitState::Settled).await?;
        Ok(store)
    }

    /// A restart preserves stored rows while their analyzer and configuration agree.
    #[tokio::test]
    async fn a_restart_keeps_rows_under_one_analyzer_and_rederives_under_another() -> TestResult {
        let directory = pinned_workspace()?;
        let published = three_file_publication(directory.path())?;
        let index = Arc::new(search_index(&directory.path().join("search.db")).await?);

        let first = whole_write_under(&index, &published, ANALYZER_A).await?;
        let first_written = first.applied().concat();
        assert_eq!(first_written.len(), 3, "the first start derives every file");

        let restarted = whole_write_under(&index, &published, ANALYZER_A).await?;
        assert!(
            restarted.calls().iter().all(|(form, _)| *form != "clear"),
            "the same analyzer keeps the store: {:?}",
            restarted.calls()
        );
        assert!(
            restarted.applied().concat().is_empty(),
            "no stored row is derived again: {:?}",
            restarted.applied()
        );

        let changed = whole_write_under(&index, &published, ANALYZER_B).await?;
        assert!(
            changed.calls().iter().any(|(form, _)| *form == "clear"),
            "another analyzer clears the store: {:?}",
            changed.calls()
        );
        let mut rederived = changed.applied().concat();
        rederived.sort();
        let mut expected = first_written;
        expected.sort();
        assert_eq!(
            rederived, expected,
            "another analyzer derives every file again"
        );
        Ok(())
    }

    /// A component that came, moved or went while no server ran decides how the unchanged page
    /// it names is read. The next start writes that page again, writes nothing else beside the
    /// component, and answers like a store written from the same files alone.
    #[tokio::test]
    async fn a_start_writes_the_page_whose_component_came_moved_or_went() -> TestResult {
        const COMPONENT: &str = "import {Component} from '@angular/core'; \
                                 @Component({templateUrl:'./view.html'}) export class View {}\n";
        let directory = pinned_workspace()?;
        let root = directory.path();
        let stores = tempfile::tempdir()?;
        fs::create_dir(root.join("other"))?;
        fs::write(root.join("package.json"), "{\"name\":\"fixture\"}\n")?;
        fs::write(
            root.join("view.html"),
            "<p>{{ title }}</p><script>function beaconpanel() { return 1; }</script>\n",
        )?;
        let index = Arc::new(search_index(&stores.path().join("kept")).await?);
        let mut plain = Vec::new();
        for (step, (from, to, template, written)) in [
            (None, None, false, vec!["package.json", "view.html"]),
            (
                None,
                Some("component.ts"),
                true,
                vec!["component.ts", "view.html"],
            ),
            // The page stays a template of its component under another name.
            (
                Some("component.ts"),
                Some("panel.ts"),
                true,
                vec!["component.ts", "panel.ts"],
            ),
            // From there the component names a page that does not exist.
            (
                Some("panel.ts"),
                Some("other/panel.ts"),
                false,
                vec!["other/panel.ts", "panel.ts", "view.html"],
            ),
            (
                Some("other/panel.ts"),
                Some("panel.ts"),
                true,
                vec!["other/panel.ts", "panel.ts", "view.html"],
            ),
            (Some("panel.ts"), None, false, vec!["panel.ts", "view.html"]),
        ]
        .into_iter()
        .enumerate()
        {
            match (from, to) {
                (Some(from), Some(to)) => fs::rename(root.join(from), root.join(to))?,
                (Some(from), None) => fs::remove_file(root.join(from))?,
                (None, Some(to)) => fs::write(root.join(to), COMPONENT)?,
                (None, None) => {}
            }
            let published = stable_candidate(root, 0)?;
            let revision = published.reads.tree_revision().to_owned();
            let started = whole_write_under(&index, &published, ANALYZER_A).await?;
            let written = written
                .into_iter()
                .map(rift_core::ProjectPath::new)
                .collect::<Result<Vec<_>, _>>()?;
            assert_eq!(started.applied().concat(), written, "step {step}");

            let alone = Arc::new(search_index(&stores.path().join(format!("alone-{step}"))).await?);
            whole_write_under(&alone, &published, ANALYZER_A).await?;
            let answer = ranked_at(&index, &revision, "beaconpanel").await?;
            assert_eq!(
                answer,
                ranked_at(&alone, &revision, "beaconpanel").await?,
                "step {step}"
            );
            if step == 0 {
                assert!(!answer.is_empty(), "the page declares the function");
                plain.clone_from(&answer);
            }
            assert_eq!(answer != plain, template, "step {step}: {answer:?}");

            let restarted = stable_candidate(root, 0)?;
            let again = whole_write_under(&index, &restarted, ANALYZER_A).await?;
            assert!(
                again.applied().concat().is_empty(),
                "step {step}: a start without a change writes no row: {:?}",
                again.applied()
            );
        }
        Ok(())
    }

    /// A `[source]` edit writes the rows of the files it moves alone, in both directions, and
    /// the store then ranks what one written from the same files alone ranks.
    #[test]
    fn a_source_edit_writes_the_moved_files_and_ranks_like_a_new_store() -> TestResult {
        let directory = pinned_workspace()?;
        let root = directory.path();
        let stores = tempfile::tempdir()?;
        let everything = fs::read_to_string(root.join("rift.toml"))?;
        let narrowed = everything.replace("\"rift.toml\"", "\"rift.toml\", \"c.rs\"");
        assert_ne!(everything, narrowed);
        let first = three_file_publication(root)?;
        let (validation, _receiver) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let mut current = Arc::clone(&first);
        let mut writes = vec![(super::lexical_write(&first, &ChangeSet::Full), first)];
        for (epoch, text) in (1..).zip([&narrowed, &everything]) {
            fs::write(root.join("rift.toml"), text)?;
            let state = RwLock::new(IndexState {
                current: Arc::clone(&current),
                failure: None,
            });
            let outcome = super::capture_rebuild_with(
                root,
                WorkspaceIndexLimits::default(),
                &state,
                &validation,
                RebuildRequest::initial(epoch),
                super::workspace_capture(),
            )?;
            let super::CapturedRebuild::Candidate {
                published, write, ..
            } = outcome
            else {
                return Err("an edited rule must publish".into());
            };
            current = Arc::clone(&published);
            writes.push((write, published));
        }

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(async {
            let index = Arc::new(search_index(&stores.path().join("edited")).await?);
            let store = StoreDouble::new();
            store.attach(Arc::clone(&index));
            let cancellation = CancellationToken::new();
            let _cancel = cancellation.clone().drop_guard();
            let lane = LexicalLane::spawn_over(
                Arc::clone(&store),
                super::lexical_double::UNBOUNDED,
                WorkerLanes::isolated(2).collection,
                cancellation.clone(),
                Arc::from(ANALYZER_A),
            );
            for (step, (write, published)) in writes.into_iter().enumerate() {
                let revision = published.reads.tree_revision().to_owned();
                store.release_one();
                lane.request(write, Arc::clone(&published));
                commit_state_within_bound(&lane, &revision, LexicalCommitState::Settled).await?;
                let database = stores.path().join(format!("alone-{step}"));
                let alone = Arc::new(search_index(&database).await?);
                whole_write_under(&alone, &published, ANALYZER_A).await?;
                for declaration in ["alphaone", "betatwo", "gammathree"] {
                    let answer = ranked_at(&index, &revision, declaration).await?;
                    assert_eq!(
                        answer,
                        ranked_at(&alone, &revision, declaration).await?,
                        "step {step}: {declaration}"
                    );
                    let hidden = step == 1 && declaration == "gammathree";
                    assert_eq!(answer.is_empty(), hidden, "step {step}: {declaration}");
                }
            }
            let applied = store.applied();
            let moved = vec![rift_core::ProjectPath::new("c.rs")?];
            assert_eq!(applied.len(), 3, "{applied:?}");
            assert_eq!(applied[0].len(), 3, "the first write holds every file");
            assert_eq!(applied[1..], [moved.clone(), moved]);
            Ok(())
        })
    }

    /// A `[source]` edit that moves no file writes no row, so the publication answers for the
    /// revision the store holds, also when it lies over an earlier index.
    #[test]
    fn a_source_edit_that_moves_no_file_keeps_the_stored_revision() -> TestResult {
        let directory = pinned_workspace()?;
        let root = directory.path();
        let everything = fs::read_to_string(root.join("rift.toml"))?;
        let mut current = three_file_publication(root)?;
        let (validation, _receiver) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        for (epoch, (hidden, moves)) in (1..).zip([("c.rs", true), ("c.rs\", \"absent.rs", false)])
        {
            let text = everything.replace("\"rift.toml\"", &format!("\"rift.toml\", \"{hidden}\""));
            fs::write(root.join("rift.toml"), text)?;
            let state = RwLock::new(IndexState {
                current: Arc::clone(&current),
                failure: None,
            });
            let outcome = super::capture_rebuild_with(
                root,
                WorkspaceIndexLimits::default(),
                &state,
                &validation,
                RebuildRequest::initial(epoch),
                super::workspace_capture(),
            )?;
            let super::CapturedRebuild::Candidate {
                published, write, ..
            } = outcome
            else {
                return Err("an edited rule must publish".into());
            };
            let index = published.reads.workspace_index();
            assert!(index.takes_from_base(&rift_core::ProjectPath::new("a.rs")?));
            assert_eq!(!write.is_empty(), moves, "{hidden}");
            let kept = published.reads.tree_revision() == current.reads.tree_revision();
            assert_eq!(kept, !moves, "{hidden}");
            let policy = published.source_policy.as_deref().ok_or("a policy")?;
            assert_eq!(policy.visible(&root.join("absent.rs")), moves, "{hidden}");
            current = published;
        }
        Ok(())
    }

    /// Two declarations in one committed file. Use a small budget in memory
    /// so the same comparison can be tested on both sides of the limit.
    pub(crate) fn declaration_workspace() -> TestResult<tempfile::TempDir> {
        use rift_history::fixture::{commit_all, init};

        let directory = tempfile::tempdir()?;
        let root = directory.path();
        init(root);
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname='app'\nversion='1.0.0'\n",
        )?;
        commit_all(root, "initial");
        fs::create_dir(root.join("src"))?;
        fs::write(
            root.join("src/lib.rs"),
            "pub fn first() {}\npub fn second() {}\n",
        )?;
        commit_all(root, "add two functions");
        Ok(directory)
    }

    pub(crate) fn declaration_configuration(
        root: &std::path::Path,
        count: u64,
    ) -> ConfigurationState {
        let mut state = ConfigurationState::accept(root);
        let config = state.accepted.as_mut().expect("settings");
        config.server.limits.memory =
            rift_protocol::configuration::ByteSize::from_bytes(8 * 3072 * count);
        state
    }

    #[test]
    fn checkout_and_saved_revision_share_the_declaration_limit() -> TestResult {
        let directory = declaration_workspace()?;
        let root = directory.path();
        let repository = rift_history::Repository::open(root)?;
        let revision = repository.resolve("HEAD")?;
        let path = ProjectPath::new("src/lib.rs")?;
        let source = fs::read_to_string(root.join(path.as_str()))?;
        for count in [1, 2] {
            let state = declaration_configuration(root, count);
            let limits = state.index_limits(WorkspaceIndexLimits::default())?;
            fs::write(root.join(path.as_str()), &source)?;
            let checkout = rift_index::WorkspaceIndex::build(
                root,
                limits,
                &state.source_visibility(),
                &state.text_inclusion(),
            )?;
            fs::write(root.join(path.as_str()), "pub fn later() {}\n")?;
            let saved = rift_index::WorkspaceIndex::at_revision(
                &repository,
                &revision,
                limits,
                &state.source_visibility(),
            )?;
            for index in [&checkout, &saved] {
                assert_eq!(
                    index.text_file(&path).expect("committed file").content(),
                    source
                );
                assert_eq!(
                    index.file(&path).map(|file| file.syntax().symbols().len()),
                    (count == 2).then_some(2)
                );
                assert_eq!(
                    index
                        .warnings()
                        .iter()
                        .any(|warning| warning.path() == &path
                            && warning.reason().contains("server.limits.memory")),
                    count == 1
                );
            }
        }
        Ok(())
    }

    #[test]
    fn the_derivation_revision_moves_with_the_full_analyzer_and_each_index_owned_table()
    -> TestResult {
        let directory = tempfile::tempdir()?;
        let accepted = |text: Option<&str>| -> TestResult<super::ConfigurationState> {
            let path = directory.path().join("rift.toml");
            match text {
                Some(text) => fs::write(&path, text)?,
                None => {
                    let _ = fs::remove_file(&path);
                }
            }
            Ok(super::ConfigurationState::accept(directory.path()))
        };
        let base = accepted(None)?;
        let revision = super::derivation_revision(ANALYZER_A, &base);
        assert_eq!(revision, super::derivation_revision(ANALYZER_A, &base));
        assert_ne!(revision, super::derivation_revision(ANALYZER_B, &base));
        for table in [
            "[search.text]\nmax_chunk = \"2kb\"\n",
            "[search.lexical]\ntransaction_units = 200\n",
            "[providers.syntax]\nmax_file = \"60b\"\n",
            "[languages.rust]\nenabled = false\n",
        ] {
            let state = accepted(Some(table))?;
            assert!(state.accepted.is_ok(), "{table} must be accepted");
            assert_ne!(
                super::derivation_revision(ANALYZER_A, &state),
                revision,
                "{table} decides the rows"
            );
        }
        for table in [
            "[server]\nlimits.cpu = 2\n",
            "[dependencies]\nresolution = \"static\"\n",
            "[source]\nfiles = 1000\n",
            "[source]\nexclude = [\"generated/**\"]\n",
        ] {
            let state = accepted(Some(table))?;
            assert!(state.accepted.is_ok(), "{table} must be accepted");
            assert_eq!(
                super::derivation_revision(ANALYZER_A, &state),
                revision,
                "{table} derives no row and keeps the stored ones"
            );
        }
        Ok(())
    }

    #[test]
    fn a_syntax_bound_change_is_an_index_configuration_change() -> TestResult {
        let directory = tempfile::tempdir()?;
        let before = super::ConfigurationState::accept(directory.path());
        fs::write(
            directory.path().join("rift.toml"),
            "[providers.syntax]\nmax_file = \"60b\"\n",
        )?;
        let after = super::ConfigurationState::accept(directory.path());
        assert!(after.accepted.is_ok());
        assert!(before.index_configuration_differs(&after));
        Ok(())
    }

    #[tokio::test]
    async fn writes_handed_while_one_runs_merge_into_one_write_answering_for_each() -> TestResult {
        let directory = pinned_workspace()?;
        let publications = declaring_publications(directory.path(), 4)?;
        let double = StoreDouble::new();
        let cancellation = CancellationToken::new();
        let lane = LexicalLane::spawn_over(
            Arc::clone(&double),
            super::lexical_double::UNBOUNDED,
            WorkerLanes::isolated(2).collection,
            cancellation.clone(),
            Arc::from(super::lexical_double::PRODUCT_VERSION),
        );
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;

        // The first write runs and holds the lane at the store's gate.
        lane.request(change_naming_lib()?, Arc::clone(&publications[0]));
        double.calls_within_bound(1).await?;
        for publication in &publications[1..] {
            lane.request(change_naming_lib()?, Arc::clone(publication));
        }
        assert!(!lane.owes_whole(), "merging held writes owes nothing");
        for publication in &publications {
            assert_eq!(
                lane.commit_state(publication.reads.tree_revision()),
                LexicalCommitState::Committing
            );
        }
        let recorded = drain.queued_records();
        assert!(
            recorded
                .iter()
                .any(|record| record.message().contains("merged this write")),
            "the merge is recorded"
        );

        double.release_one();
        double.release_one();
        let newest = &publications[3];
        let calls = double.calls_within_bound(2).await?;
        assert_eq!(
            calls,
            vec![
                ("apply", publications[0].reads.tree_revision().to_owned()),
                ("apply", newest.reads.tree_revision().to_owned()),
            ],
            "the held writes land as one, stamped with the newest revision"
        );
        for publication in &publications[1..] {
            commit_state_within_bound(
                &lane,
                publication.reads.tree_revision(),
                LexicalCommitState::Settled,
            )
            .await?;
        }
        cancellation.cancel();
        Ok(())
    }

    /// A waiter subscribed before a transaction fails is woken by its end, and reads the
    /// revision as owed.
    #[tokio::test]
    async fn a_failed_transaction_wakes_the_waiters_on_the_landing() -> TestResult {
        let directory = pinned_workspace()?;
        let published = candidate_declaring(directory.path(), 0, "beacon")?;
        let double = StoreDouble::new();
        double.refuse_changes();
        let cancellation = CancellationToken::new();
        let lane = LexicalLane::spawn_over(
            Arc::clone(&double),
            super::lexical_double::UNBOUNDED,
            WorkerLanes::isolated(2).collection,
            cancellation.clone(),
            Arc::from(super::lexical_double::PRODUCT_VERSION),
        );
        lane.request(change_naming_lib()?, Arc::clone(&published));
        double.calls_within_bound(1).await?;
        let landed = lane.landed();
        assert_eq!(
            lane.commit_state(published.reads.tree_revision()),
            LexicalCommitState::Committing,
            "the transaction is held at the store's gate"
        );

        double.release_one();
        tokio::time::timeout(LEXICAL_COMMIT_TIMEOUT / 10, landed)
            .await
            .map_err(|_| "a failed transaction's end wakes the waiters")?;
        assert!(
            matches!(
                lane.commit_state(published.reads.tree_revision()),
                LexicalCommitState::Owed { .. }
            ),
            "the woken waiter reads the refused transaction as owed"
        );
        cancellation.cancel();
        Ok(())
    }

    /// A write merged into the held one wakes the waiters, which read every merged revision
    /// as still committing rather than settled.
    #[tokio::test]
    async fn a_merging_write_wakes_the_waiters_on_the_landing() -> TestResult {
        let directory = pinned_workspace()?;
        let publications = declaring_publications(directory.path(), 3)?;
        let double = StoreDouble::new();
        let cancellation = CancellationToken::new();
        let lane = LexicalLane::spawn_over(
            Arc::clone(&double),
            super::lexical_double::UNBOUNDED,
            WorkerLanes::isolated(2).collection,
            cancellation.clone(),
            Arc::from(super::lexical_double::PRODUCT_VERSION),
        );
        lane.request(change_naming_lib()?, Arc::clone(&publications[0]));
        double.calls_within_bound(1).await?;
        lane.request(change_naming_lib()?, Arc::clone(&publications[1]));
        let held = publications[1].reads.tree_revision();
        let landed = lane.landed();

        lane.request(change_naming_lib()?, Arc::clone(&publications[2]));
        tokio::time::timeout(LEXICAL_COMMIT_TIMEOUT / 10, landed)
            .await
            .map_err(|_| "a merging hand-off wakes the waiters")?;
        assert_eq!(
            lane.commit_state(held),
            LexicalCommitState::Committing,
            "the woken waiter reads the merged revision as still committing"
        );
        cancellation.cancel();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_published_rebuild_hands_its_write_to_the_lane() -> TestResult {
        let directory = pinned_workspace()?;
        fs::write(directory.path().join("lib.rs"), "pub fn firstbeta() {}\n")?;
        let (validation, _receiver) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let first = stable_candidate(directory.path(), 0)?;
        let state = Arc::new(RwLock::new(IndexState {
            current: Arc::clone(&first),
            failure: None,
        }));
        let index = Arc::new(search_index(&directory.path().join("search.db")).await?);
        let cancellation = CancellationToken::new();
        let lane = LexicalLane::spawn(
            Arc::clone(&index),
            WorkerLanes::isolated(2).collection,
            cancellation.clone(),
            Arc::from(super::lexical_double::PRODUCT_VERSION),
        );
        committed_through(
            &lane,
            &index,
            super::lexical_write(&first, &ChangeSet::Full),
            &first,
        )
        .await?;

        fs::write(directory.path().join("lib.rs"), "pub fn secondgamma() {}\n")?;
        validation.observe_paths([rift_core::ProjectPath::new("lib.rs")?])?;
        let outcome =
            rebuilt_through(directory.path(), &state, &validation, Some(lane.clone())).await?;

        assert_eq!(outcome, RebuildOutcome::Published);
        let current = Arc::clone(&state.read().await.current);
        stamped_within_bound(&index, current.reads.tree_revision()).await?;
        assert!(
            !ranked_at(&index, current.reads.tree_revision(), "secondgamma")
                .await?
                .is_empty(),
            "the published tree's units are searchable once the lane's transaction lands"
        );
        cancellation.cancel();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_rebuild_publishes_when_the_lexical_lane_has_ended() -> TestResult {
        let directory = pinned_workspace()?;
        fs::write(directory.path().join("lib.rs"), "pub fn firstbeta() {}\n")?;
        let (validation, _receiver) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let first = stable_candidate(directory.path(), 0)?;
        let state = Arc::new(RwLock::new(IndexState {
            current: Arc::clone(&first),
            failure: None,
        }));
        let index = Arc::new(search_index(&directory.path().join("search.db")).await?);
        let cancellation = CancellationToken::new();
        let lane = LexicalLane::spawn(
            Arc::clone(&index),
            WorkerLanes::isolated(2).collection,
            cancellation.clone(),
            Arc::from(super::lexical_double::PRODUCT_VERSION),
        );
        committed_through(
            &lane,
            &index,
            super::lexical_write(&first, &ChangeSet::Full),
            &first,
        )
        .await?;

        // The lane ends, so the next write has no one to run it.
        cancellation.cancel();
        ended_within_bound(&lane).await?;

        fs::write(directory.path().join("lib.rs"), "pub fn secondgamma() {}\n")?;
        validation.observe_paths([rift_core::ProjectPath::new("lib.rs")?])?;
        let outcome = rebuilt_through(directory.path(), &state, &validation, Some(lane)).await?;
        assert_eq!(
            outcome,
            RebuildOutcome::Published,
            "the publication never waits on the lane"
        );
        assert!(
            !Arc::ptr_eq(&state.read().await.current, &first),
            "the new publication is current"
        );
        assert_eq!(
            index.tree_revision().await?.as_deref(),
            Some(first.reads.tree_revision()),
            "the previously stamped revision stays intact: the write was dropped"
        );
        Ok(())
    }

    #[tokio::test]
    async fn an_empty_change_write_is_not_held() -> TestResult {
        let directory = pinned_workspace()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let published = stable_candidate(directory.path(), 0)?;
        let index = Arc::new(search_index(&directory.path().join("search.db")).await?);
        let cancellation = CancellationToken::new();
        let lane = LexicalLane::spawn(
            Arc::clone(&index),
            WorkerLanes::isolated(2).collection,
            cancellation.clone(),
            Arc::from(super::lexical_double::PRODUCT_VERSION),
        );

        let empty =
            super::lexical_write(&published, &ChangeSet::Incremental(PathChanges::default()));
        assert!(
            empty.is_empty(),
            "a change set naming nothing writes nothing"
        );
        lane.request(empty, Arc::clone(&published));
        assert_eq!(
            lane.commit_state(published.reads.tree_revision()),
            LexicalCommitState::Settled,
            "a write that changes nothing is not held"
        );
        assert_eq!(
            index.tree_revision().await?,
            None,
            "a write that changes nothing opens no transaction"
        );
        cancellation.cancel();
        Ok(())
    }

    #[tokio::test]
    async fn a_write_handed_after_the_lane_ended_is_dropped() -> TestResult {
        let directory = pinned_workspace()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let published = stable_candidate(directory.path(), 0)?;
        let index = Arc::new(search_index(&directory.path().join("search.db")).await?);
        let cancellation = CancellationToken::new();
        let lane = LexicalLane::spawn(
            Arc::clone(&index),
            WorkerLanes::isolated(2).collection,
            cancellation.clone(),
            Arc::from(super::lexical_double::PRODUCT_VERSION),
        );
        cancellation.cancel();
        ended_within_bound(&lane).await?;

        lane.request(
            super::lexical_write(&published, &ChangeSet::Full),
            Arc::clone(&published),
        );
        assert_eq!(
            lane.commit_state(published.reads.tree_revision()),
            LexicalCommitState::Settled,
            "an ended lane holds nothing"
        );
        assert_eq!(
            index.tree_revision().await?,
            None,
            "a dropped write leaves the store as it was"
        );
        Ok(())
    }

    /// Waits until the supervisor takes pending work for its next rebuild.
    async fn pending_work_taken_within_bound(validation: &IndexValidation) -> bool {
        for _attempt in 0..LANE_ATTEMPTS_MAX {
            let taken = {
                let pending = validation.locked_pending();
                !pending.covers_whole_workspace() && pending.paths().next().is_none()
            };
            if taken {
                return true;
            }
            wait_for_lane_poll().await;
        }
        false
    }

    /// Settles an empty observation before a test holds the supervisor's worker pool.
    /// The published epoch proves startup work has finished and the event loop is serving.
    async fn supervisor_started_within_bound(
        validation: &IndexValidation,
        published: &RwLock<IndexState>,
    ) -> TestResult<u64> {
        let epoch = validation.observe_paths([])?;
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let changed = validation.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if published.read().await.snapshot().0.epoch >= epoch {
                    return;
                }
                changed.await;
            }
        })
        .await
        .map_err(|_| "the supervisor must settle its startup observation within three seconds")?;
        Ok(epoch)
    }

    /// Polls `index` until it carries `revision`, which the lane's pass stamps.
    ///
    /// # Errors
    ///
    /// Returns the stamp the store still carried once the bound runs out.
    /// The identities one revision-qualified store answer placed in its precise phase,
    /// refusing an answer the store could not place under `tree_revision`.
    async fn ranked_at(
        index: &SearchIndex,
        tree_revision: &str,
        query: &str,
    ) -> TestResult<Vec<DocumentIdentity>> {
        let parsed = ParsedQuery::parse(query)?;
        let ranking = index
            .rank(tree_revision, &parsed, QueryPhase::Precise)
            .await?;
        match ranking {
            RevisionScoped::Matched(ranking) => Ok(ranking
                .inputs()
                .iter()
                .flat_map(RankingInput::order)
                .map(|ranked| ranked.identity().clone())
                .collect()),
            other => Err(format!("the store must hold {tree_revision}: {other:?}").into()),
        }
    }

    #[tokio::test]
    async fn population_keeps_lexical_ranking_and_reports_chunked_files() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        fs::write(directory.path().join("guide.txt"), "word ".repeat(1000))?;
        fs::write(
            directory.path().join("rift.toml"),
            "[search.text]\nmax_chunk = \"1kb\"\n",
        )?;
        let published = stable_candidate(directory.path(), 0)?;
        let index = Arc::new(search_index(&directory.path().join("search.db")).await?);
        let cancellation = CancellationToken::new();
        let lane = LexicalLane::spawn(
            Arc::clone(&index),
            WorkerLanes::isolated(2).collection,
            cancellation.clone(),
            Arc::from(super::lexical_double::PRODUCT_VERSION),
        );
        committed_through(
            &lane,
            &index,
            super::lexical_write(&published, &ChangeSet::Full),
            &published,
        )
        .await?;
        let revision = published.reads.tree_revision();
        let before = ranked_at(&index, revision, "beacon").await?;
        assert!(
            !before.is_empty(),
            "the lexical lane must publish the declaration"
        );
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        super::populate_search(&published, false);
        assert_eq!(index.tree_revision().await?.as_deref(), Some(revision));
        assert_eq!(ranked_at(&index, revision, "beacon").await?, before);
        let records = drain.queued_records();
        let warning = records
            .iter()
            .find(|record| {
                record.message().contains("was indexed in chunks")
                    && record.fields().contains("guide.txt")
            })
            .ok_or("population must report the chunked guide")?;
        assert_eq!(warning.level(), "info");
        assert_eq!(warning.component(), "search");
        cancellation.cancel();
        Ok(())
    }

    #[tokio::test]
    async fn generated_declarations_span_parts_without_a_warning() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        fs::write(
            directory.path().join("generated.rs"),
            "pub fn wide() {}\n".repeat(100),
        )?;
        fs::write(
            directory.path().join("rift.toml"),
            "[providers.syntax]\nmax_syntax_elements = 100\n",
        )?;
        let published = stable_candidate(directory.path(), 0)?;
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        super::populate_search(&published, true);
        let records = drain.queued_records();
        let warnings = records
            .iter()
            .filter(|record| record.level() == "warn" && record.component() == "index")
            .collect::<Vec<_>>();
        assert!(warnings.is_empty(), "{records:?}");
        assert_eq!(declarations_named(&published, "wide")?, 100);
        assert!(published.reads.workspace_index().warnings().is_empty());
        Ok(())
    }

    /// The lane keeps no publication after its pass: the index a checkout gave up for a new
    /// base is freed without another edit.
    #[tokio::test]
    async fn the_population_lane_lets_go_of_a_publication_after_its_pass() -> TestResult {
        let directory = pinned_workspace()?;
        let cancellation = CancellationToken::new();
        let lane = super::PopulationLane::spawn(cancellation.clone(), None);
        for epoch in 0..2 {
            let published = candidate_declaring(directory.path(), epoch, "beacon")?;
            let held = Arc::downgrade(&published);
            lane.request(published);
            let mut attempts = 0..LANE_ATTEMPTS_MAX;
            while held.upgrade().is_some() {
                attempts
                    .next()
                    .ok_or_else(|| format!("the lane still holds publication {epoch}"))?;
                wait_for_lane_poll().await;
            }
        }
        cancellation.cancel();
        Ok(())
    }

    /// A serving process builds the tables of the first edit behind the publication, before
    /// any edit asks for them.
    #[tokio::test]
    async fn the_population_lane_prepares_the_first_edit_over_a_publication() -> TestResult {
        let directory = pinned_workspace()?;
        let cancellation = CancellationToken::new();
        let _cancel = cancellation.clone().drop_guard();
        let lane = super::PopulationLane::spawn(cancellation, Some(Arc::default()));
        let published = candidate_declaring(directory.path(), 0, "beacon")?;
        let index = published.reads.workspace_index_handle();
        assert!(
            !index.edits_prepared(),
            "the publication waits for no table"
        );
        lane.request(published);
        let mut attempts = 0..LANE_ATTEMPTS_MAX;
        while !index.edits_prepared() {
            attempts
                .next()
                .ok_or("the lane prepares no edit over the publication")?;
            wait_for_lane_poll().await;
        }
        // The lane was the last to hold the publication, so no query can ask for its view.
        assert!(!index.view_prepared());
        Ok(())
    }

    /// A serving process builds the use directory behind the publication, before any question
    /// about a symbol asks for it.
    #[tokio::test]
    async fn the_population_lane_prepares_the_first_edges_of_a_whole_index() -> TestResult {
        let directory = pinned_workspace()?;
        let cancellation = CancellationToken::new();
        let _cancel = cancellation.clone().drop_guard();
        let lane = super::PopulationLane::spawn(cancellation, Some(Arc::default()));
        let first = candidate_declaring(directory.path(), 0, "beacon")?;
        let whole = first.reads.workspace_index_handle();
        assert!(!whole.uses_prepared(), "the publication waits for no table");
        lane.request(first);
        let mut attempts = 0..LANE_ATTEMPTS_MAX;
        while !whole.uses_prepared() {
            attempts
                .next()
                .ok_or("the lane prepares no edges over the publication")?;
            wait_for_lane_poll().await;
        }
        Ok(())
    }

    /// The tables of a whole index take long after a first build. The view of an edit that is
    /// published meanwhile does not wait for them.
    #[tokio::test]
    async fn a_view_is_built_while_the_tables_of_the_whole_index_are_made() -> TestResult {
        let directory = pinned_workspace()?;
        let published = candidate_declaring(directory.path(), 0, "beacon")?;
        let index = published.reads.workspace_index_handle();
        let (started, making) = tokio::sync::oneshot::channel();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let (ended, end) = tokio::sync::oneshot::channel();
        let tables = move |whole: &rift_index::WorkspaceIndex| {
            let _ = started.send(());
            let _ = held.recv();
            super::prepare_tables(whole);
            let _ = ended.send(());
        };
        let pass = super::prepare_behind(Arc::clone(&published), Arc::default(), tables);
        tokio::time::timeout(Duration::from_secs(10), pass).await?;
        tokio::time::timeout(Duration::from_secs(10), making).await??;
        assert!(index.view_prepared());
        assert!(!index.edits_prepared(), "the tables are still made");

        release.send(())?;
        tokio::time::timeout(Duration::from_secs(10), end).await??;
        assert!(index.edits_prepared() && index.uses_prepared() && index.counts_prepared());
        Ok(())
    }

    /// The view of the current state is built behind its publication. An edit observed before
    /// the build takes its place, until the observation turns out to change nothing.
    #[tokio::test]
    async fn the_population_lane_builds_the_view_of_the_current_state_only() -> TestResult {
        let directory = pinned_workspace()?;
        let cancellation = CancellationToken::new();
        let _cancel = cancellation.clone().drop_guard();
        let observed = Arc::new(std::sync::atomic::AtomicU64::new(1));
        let lane = super::PopulationLane::spawn(cancellation, Some(Arc::clone(&observed)));
        let published = candidate_declaring(directory.path(), 0, "beacon")?;
        let index = published.reads.workspace_index_handle();
        lane.request(Arc::clone(&published));
        // The pass prepares the next edit too, and decides on the view.
        let mut attempts = 0..LANE_ATTEMPTS_MAX;
        while !index.edits_prepared() {
            attempts.next().ok_or("the lane runs no pass")?;
            wait_for_lane_poll().await;
        }
        assert!(!index.view_prepared(), "an edit is already observed");

        let unchanged = Arc::new(published.under(published.configuration.clone(), 1));
        lane.request_unchanged(Arc::clone(&unchanged));
        let mut attempts = 0..LANE_ATTEMPTS_MAX;
        while !index.view_prepared() {
            attempts
                .next()
                .ok_or("the lane builds no view of the current state")?;
            wait_for_lane_poll().await;
        }
        Ok(())
    }

    /// One search index over `database`.
    async fn search_index(database: &std::path::Path) -> TestResult<SearchIndex> {
        std::fs::create_dir_all(database)?;
        Ok(SearchIndex::open(database, LexicalIndexLimits::default()).await?)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn supervisor_publishes_a_rebuild_whose_epoch_moved_before_its_capture() -> TestResult {
        let directory = pinned_workspace()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let (validation, invalidations) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let current = stable_candidate(directory.path(), 0)?;
        let published = Arc::new(RwLock::new(IndexState {
            current,
            failure: None,
        }));
        let watcher = unwatched(directory.path(), &validation)?;

        let lanes = crate::blocking::WorkerLanes::isolated(1);
        let supervisor = tokio::spawn(super::run_index_supervisor(
            watcher,
            invalidations,
            cancellation_context(directory.path(), &validation, &published, &lanes),
        ));
        let startup_epoch = supervisor_started_within_bound(&validation, &published).await?;

        // One blocking slot, held by a placeholder so the supervisor's own rebuild for
        // the next epoch is forced to queue behind it - a deterministic gate between the
        // supervisor capturing that epoch and its capture starting, exactly where a
        // second observation used to refuse the rebuild.
        let (started_sender, started_receiver) = tokio::sync::oneshot::channel();
        let (release_sender, release_receiver) = std::sync::mpsc::sync_channel::<()>(0);
        let held_blocking = lanes.collection.clone();
        let held = tokio::spawn(async move {
            held_blocking
                .run("held placeholder", move || {
                    let _ = started_sender.send(());
                    release_receiver
                        .recv()
                        .expect("test must release the held placeholder");
                    Ok::<(), rift_server::RiftError>(())
                })
                .await
        });
        started_receiver
            .await
            .expect("held placeholder must occupy the one collection slot");

        let first_epoch = validation
            .observe_whole_workspace()
            .map_err(|error| format!("first observation must land: {error:?}"))?;
        assert_eq!(first_epoch, startup_epoch + 1);
        assert!(
            pending_work_taken_within_bound(&validation).await,
            "the supervisor must take the rebuild epoch before the test moves it"
        );

        // Moves the epoch again with no invalidation signal, so no second rebuild cycle is
        // ever triggered - only the already-queued rebuild observes this move.
        let moved = validation.observed_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        assert_eq!(moved, first_epoch + 1);

        release_sender
            .send(())
            .expect("held placeholder must accept release");
        held.await??;

        // The queued rebuild still captures. Nothing named moved since, so its candidate
        // answers the later epoch as well and publishes under it.
        let current = published_from(&validation, &published, first_epoch).await?;
        assert_eq!(
            current.epoch, moved,
            "the rebuild publishes under the moved epoch"
        );
        assert!(
            published.read().await.snapshot().1.is_none(),
            "a rebuild behind the observation records no failure"
        );

        validation.cancellation.cancel();
        supervisor.await?;
        Ok(())
    }

    /// The supervisor context the cancellation tests drive, over `blocking` sized to one
    /// slot so a sentinel run through it proves the held capture's thread has ended.
    fn cancellation_context(
        root: &std::path::Path,
        validation: &Arc<IndexValidation>,
        published: &Arc<RwLock<IndexState>>,
        lanes: &WorkerLanes,
    ) -> super::IndexSupervisorContext {
        super::IndexSupervisorContext {
            context_reader: super::workspace_context_reader(),
            peers: None,
            root: root.to_path_buf(),
            limits: WorkspaceIndexLimits::default(),
            published: Arc::clone(published),

            validation: Arc::clone(validation),
            lanes: lanes.clone(),
            population: None,
            lexical: None,
        }
    }

    /// A capture that reports it started, blocks until the test releases it, and then
    /// scans the workspace as production would.
    ///
    /// The release is a rendezvous: it succeeds only while the capture still waits in
    /// it, so a successful release proves the capture was blocking at that moment.
    pub(crate) fn held_capture() -> (
        impl super::CaptureWorkspace + Clone + Send + 'static,
        tokio::sync::mpsc::UnboundedReceiver<()>,
        std::sync::mpsc::SyncSender<()>,
    ) {
        let (started, started_receiver) = tokio::sync::mpsc::unbounded_channel();
        let (release, release_receiver) = std::sync::mpsc::sync_channel::<()>(0);
        let release_receiver = Arc::new(std::sync::Mutex::new(release_receiver));
        let scan = super::workspace_capture();
        let capture = move |root: &std::path::Path,
                            limits: WorkspaceIndexLimits,
                            request: &RebuildRequest| {
            let _ = started.send(());
            release_receiver
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .recv_timeout(std::time::Duration::from_secs(120))
                .expect("the test releases the held capture");
            scan(root, limits, request)
        };
        (capture, started_receiver, release)
    }

    #[tokio::test]
    async fn a_saved_edit_finishes_its_capture_before_a_queued_read() -> TestResult {
        use std::sync::atomic::AtomicBool;
        use tokio::time::timeout;

        const WATCHDOG: Duration = Duration::from_secs(60);
        let directory = pinned_workspace()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub fn first() {}")?;
        let (validation, _events) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let published = Arc::new(RwLock::new(IndexState {
            current: stable_candidate(root, 0)?,
            failure: None,
        }));
        let lanes = WorkerLanes::isolated(1);
        let context = cancellation_context(root, &validation, &published, &lanes);
        fs::write(root.join("lib.rs"), "pub fn edited() {}")?;
        validation.observe_paths([rift_core::ProjectPath::new("lib.rs")?])?;
        let finished = Arc::new(AtomicBool::new(false));
        let ended = Arc::clone(&finished);
        let (scan, mut started, release) = held_capture();
        let capture = move |root: &std::path::Path, limits, request: &RebuildRequest| {
            let result = scan(root, limits, request)?;
            rift_index::read_turn();
            let _ = rayon::yield_now();
            ended.store(true, Ordering::Release);
            Ok(result)
        };
        let mut edit = Box::pin(super::rebuild_workspace(
            &context,
            validation.take_pending(),
            capture,
        ));
        tokio::select! {
            result = &mut edit => return Err(format!("edit ended before capture: {result:?}").into()),
            signal = timeout(WATCHDOG, started.recv()) => signal?.ok_or("capture closed")?,
        }
        let mut read = Box::pin(
            lanes
                .read
                .run("queued read", move || Ok(finished.load(Ordering::Acquire))),
        );
        tokio::select! {
            biased;
            result = &mut read => return Err(format!("edit holds the only worker: {result:?}").into()),
            () = std::future::ready(()) => {}
        }
        assert_eq!(lanes.read.operations.available_permits(), 0);
        release.send(())?;
        assert!(timeout(WATCHDOG, read).await??, "read interrupted the save");
        assert_eq!(timeout(WATCHDOG, edit).await??, RebuildOutcome::Published);
        Ok(())
    }

    #[tokio::test]
    async fn rebuild_answers_cancelled_while_its_capture_still_blocks() -> TestResult {
        let directory = pinned_workspace()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let (validation, _invalidations) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let published = Arc::new(RwLock::new(IndexState {
            current: stable_candidate(directory.path(), 0)?,
            failure: None,
        }));
        let lanes = WorkerLanes::isolated(1);
        let context = cancellation_context(directory.path(), &validation, &published, &lanes);
        let (capture, mut started, release) = held_capture();
        validation.observe_whole_workspace()?;
        let request = validation.take_pending();

        let cancel_once_started = async {
            started.recv().await;
            validation.cancellation.cancel();
        };
        let rebuild = tokio::time::timeout(
            Duration::from_secs(1),
            super::rebuild_workspace(&context, request, capture),
        );
        let (outcome, ()) = tokio::join!(rebuild, cancel_once_started);
        let outcome = outcome.map_err(
            |_| "a cancelled rebuild must answer within a second while its capture blocks",
        )??;
        assert_eq!(outcome, RebuildOutcome::Cancelled);
        release
            .send(())
            .map_err(|_| "the capture must still block when the rebuild answers")?;

        // The one slot is free again only once the detached capture thread has ended.
        lanes
            .collection
            .run("sentinel", || Ok::<(), rift_server::RiftError>(()))
            .await?;
        let state = published.read().await;
        let (snapshot, failure) = state.snapshot();
        assert_eq!(snapshot.epoch, 0, "a cancelled rebuild publishes nothing");
        assert!(failure.is_none(), "a cancelled rebuild records no failure");
        assert!(
            validation.superseded_after(snapshot.epoch).is_none(),
            "cancellation cannot let reads answer stale"
        );
        drop(state);
        assert!(
            validation.locked_pending().covers_whole_workspace(),
            "the cancelled capture returns its work"
        );
        Ok(())
    }

    /// A cancelled rebuild answers at once, yet its capture keeps the collection turn
    /// until it ends: with a free collection permit a second build still waits. No request
    /// waits on that build, so it does not run beside the turn.
    #[tokio::test]
    async fn a_cancelled_rebuild_keeps_its_turn_until_its_capture_ends() -> TestResult {
        let directory = pinned_workspace()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let (validation, _invalidations) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let published = Arc::new(RwLock::new(IndexState {
            current: stable_candidate(directory.path(), 0)?,
            failure: None,
        }));
        let lanes = WorkerLanes::isolated(2);
        let context = cancellation_context(directory.path(), &validation, &published, &lanes);
        let (capture, mut started, release) = held_capture();
        validation.observe_whole_workspace()?;
        let request = validation.take_pending();

        let cancel_once_started = async {
            started.recv().await;
            validation.cancellation.cancel();
        };
        let rebuild = tokio::time::timeout(
            Duration::from_secs(10),
            super::rebuild_workspace(&context, request, capture),
        );
        let (outcome, ()) = tokio::join!(rebuild, cancel_once_started);
        assert_eq!(outcome??, RebuildOutcome::Cancelled);

        let other = CancellationToken::new();
        let waiting = lanes.gate.turn(
            std::path::Path::new("/work/agent-a"),
            crate::collection_gate::CollectionPriority::Main,
            &other,
        );
        tokio::pin!(waiting);
        let still_waiting = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(std::future::Future::poll(waiting.as_mut(), cx).is_pending())
        })
        .await;
        assert!(still_waiting, "the running capture keeps the turn");
        release
            .send(())
            .map_err(|_| "the capture must still block when the rebuild answers")?;
        let _turn = tokio::time::timeout(Duration::from_secs(10), waiting)
            .await?
            .ok_or("the turn passes on once the capture ends")?;
        Ok(())
    }

    /// Takes both read permits of `lanes` and queues one read behind them. Answers once it
    /// waits.
    async fn queued_read(
        lanes: &WorkerLanes,
    ) -> TestResult<(
        tokio::sync::OwnedSemaphorePermit,
        tokio::task::JoinHandle<Result<(), rift_server::RiftError>>,
    )> {
        let held = Arc::clone(&lanes.read.operations)
            .acquire_many_owned(2)
            .await?;
        let read = tokio::spawn({
            let read = lanes.read.clone();
            async move { read.run("current workspace read", || Ok(())).await }
        });
        tokio::time::timeout(Duration::from_secs(10), async {
            while lanes.gate.read_waits() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        Ok((held, read))
    }

    /// While a read waits for a permit, the rebuild of an edit publishes. A rebuild of a named
    /// file that needs a whole index gives its turn back, waits for the read, and publishes
    /// then.
    #[tokio::test]
    async fn a_waiting_read_withholds_an_edit_only_when_it_needs_a_whole_index() -> TestResult {
        const STEP_MAX: Duration = Duration::from_secs(10);
        let directory = pinned_workspace()?;
        let source = directory.path().join("lib.rs");
        fs::write(&source, "pub fn beacon() {}\n")?;
        let (validation, _invalidations) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let published = Arc::new(RwLock::new(IndexState {
            current: stable_candidate(directory.path(), 0)?,
            failure: None,
        }));
        let lanes = WorkerLanes::isolated(2);
        let context = cancellation_context(directory.path(), &validation, &published, &lanes);
        let (held, read) = queued_read(&lanes).await?;

        fs::write(&source, "pub fn maple() {}\n")?;
        validation.observe_paths([ProjectPath::new("lib.rs")?])?;
        let edit = validation.take_pending();
        let outcome = tokio::time::timeout(
            STEP_MAX,
            super::rebuild_workspace(&context, edit, super::workspace_capture()),
        )
        .await??;
        assert_eq!(outcome, RebuildOutcome::Published);
        let edited = published.read().await.snapshot().0;
        assert_eq!(declarations_named(&edited, "maple")?, 1);

        let configuration = directory.path().join("rift.toml");
        let pinned = fs::read_to_string(&configuration)?;
        fs::write(
            &configuration,
            format!("{pinned}[providers.syntax]\nmax_file = \"60b\"\n"),
        )?;
        validation.observe_paths([ProjectPath::new("rift.toml")?])?;
        let whole = validation.take_pending();
        let (gave_back, mut given_back) = tokio::sync::mpsc::unbounded_channel();
        let rebuild = tokio::spawn(async move {
            let capture = move |root: &std::path::Path,
                                limits: WorkspaceIndexLimits,
                                request: &RebuildRequest| {
                let candidate = build_workspace_candidate(root, limits, request)?;
                let _ = gave_back.send(matches!(candidate, WorkspaceCandidate::NeedsWhole { .. }));
                Ok(candidate)
            };
            super::rebuild_workspace(&context, whole, capture).await
        });
        let first = tokio::time::timeout(STEP_MAX, given_back.recv()).await?;
        assert_eq!(first, Some(true), "the edit's turn builds no whole index");
        let other = CancellationToken::new();
        let next = lanes.gate.edit_turn(
            std::path::Path::new("/work/agent-a"),
            crate::collection_gate::CollectionPriority::Main,
            &other,
        );
        drop(
            tokio::time::timeout(STEP_MAX, next)
                .await?
                .ok_or("the turn given back goes to the next edit")?,
        );
        assert_eq!(lanes.gate.read_waits(), 1, "the read still waits");
        assert!(given_back.try_recv().is_err(), "the whole rebuild waits");
        let current = published.read().await.snapshot().0;
        assert_eq!(
            current.configuration.file_state,
            edited.configuration.file_state
        );

        drop(held);
        tokio::time::timeout(STEP_MAX, read).await???;
        let outcome = tokio::time::timeout(STEP_MAX, rebuild).await???;
        assert_eq!(outcome, RebuildOutcome::Published);
        assert_eq!(given_back.recv().await, Some(false));
        Ok(())
    }

    /// While the reads of another worktree wait for a permit, a due check of the workspace runs
    /// and the supervisor publishes what it found. An edit after it publishes as well.
    #[tokio::test]
    async fn a_due_check_keeps_no_edit_waiting_while_a_read_waits() -> TestResult {
        let directory = pinned_workspace()?;
        let root = directory.path();
        let configuration = root.join("rift.toml");
        let pinned = fs::read_to_string(&configuration)?;
        fs::write(
            &configuration,
            format!("{pinned}[server]\nvalidation_interval = \"1s\"\n"),
        )?;
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        let (validation, invalidations) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let published = Arc::new(RwLock::new(IndexState {
            current: stable_candidate(root, 0)?,
            failure: None,
        }));
        let lanes = WorkerLanes::isolated(2);
        let (held, read) = queued_read(&lanes).await?;
        let supervisor = tokio::spawn(super::run_index_supervisor_with(
            unwatched(root, &validation)?,
            invalidations,
            cancellation_context(root, &validation, &published, &lanes),
            super::workspace_capture(),
        ));

        // No event names this file, so only the check finds it.
        fs::write(root.join("missed.rs"), "pub fn maple() {}\n")?;
        let checked = published_from(&validation, &published, 1).await?;
        assert_eq!(declarations_named(&checked, "maple")?, 1);

        fs::write(root.join("lib.rs"), "pub fn cedar() {}\n")?;
        let epoch = validation.observe_paths([ProjectPath::new("lib.rs")?])?;
        let edited = published_from(&validation, &published, epoch).await?;
        assert_eq!(declarations_named(&edited, "cedar")?, 1);
        assert_eq!(lanes.gate.read_waits(), 1, "the read still waits");

        validation.cancellation.cancel();
        supervisor.await?;
        drop(held);
        read.await??;
        Ok(())
    }

    /// Work that asks for the whole workspace, as a `git add` does, publishes the one file that
    /// moved while a read waits. When most files moved it compares them once, gives its turn
    /// back, and builds the whole index after the read without comparing them again.
    #[tokio::test]
    async fn a_waiting_read_withholds_no_comparison_that_finds_few_files() -> TestResult {
        const STEP_MAX: Duration = Duration::from_secs(10);
        let names = ["beacon", "birch", "cedar", "maple", "willow"];
        let directory = pinned_workspace()?;
        let write = |name: &str, suffix: &str| {
            let source = format!("pub fn {name}{suffix}() {{}}\n");
            fs::write(directory.path().join(format!("{name}.rs")), source)
        };
        for name in names {
            write(name, "")?;
        }
        let (validation, _invalidations) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let published = Arc::new(RwLock::new(IndexState {
            current: stable_candidate(directory.path(), 0)?,
            failure: None,
        }));
        let lanes = WorkerLanes::isolated(2);
        let context = cancellation_context(directory.path(), &validation, &published, &lanes);
        let (captured, mut turns) = tokio::sync::mpsc::unbounded_channel();
        let capture = move |root: &std::path::Path,
                            limits: WorkspaceIndexLimits,
                            request: &RebuildRequest| {
            let candidate = build_workspace_candidate(root, limits, request)?;
            let _ = captured.send(request.work.turn);
            Ok(candidate)
        };
        let (held, read) = queued_read(&lanes).await?;

        write("maple", "_edited")?;
        validation.observe_whole_workspace()?;
        let few = super::rebuild_workspace(&context, validation.take_pending(), capture.clone());
        let outcome = tokio::time::timeout(STEP_MAX, few).await??;
        assert_eq!(outcome, RebuildOutcome::Published);
        assert_eq!(turns.recv().await, Some(super::RebuildTurn::Edit));
        let edited = published.read().await.snapshot().0;
        assert_eq!(declarations_named(&edited, "maple_edited")?, 1);

        for name in names.iter().take(4) {
            write(name, "_moved")?;
        }
        validation.observe_whole_workspace()?;
        let most = validation.take_pending();
        let rebuild =
            tokio::spawn(async move { super::rebuild_workspace(&context, most, capture).await });
        let first = tokio::time::timeout(STEP_MAX, turns.recv()).await?;
        assert_eq!(first, Some(super::RebuildTurn::Edit));
        assert_eq!(lanes.gate.read_waits(), 1, "the read still waits");
        let current = published.read().await.snapshot().0;
        assert_eq!(declarations_named(&current, "cedar_moved")?, 0);

        drop(held);
        tokio::time::timeout(STEP_MAX, read).await???;
        let outcome = tokio::time::timeout(STEP_MAX, rebuild).await???;
        assert_eq!(outcome, RebuildOutcome::Published);
        assert_eq!(turns.recv().await, Some(super::RebuildTurn::Compared));
        assert!(turns.recv().await.is_none(), "the turn is given back once");
        let current = published.read().await.snapshot().0;
        assert_eq!(declarations_named(&current, "cedar_moved")?, 1);
        assert_eq!(
            published_facts(with_read_context(directory.path(), current)?.as_ref())?,
            published_facts(stable_candidate(directory.path(), 0)?.as_ref())?
        );
        Ok(())
    }

    #[tokio::test]
    async fn supervisor_ends_when_cancelled_while_its_capture_still_blocks() -> TestResult {
        let directory = pinned_workspace()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let (validation, invalidations) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let published = Arc::new(RwLock::new(IndexState {
            current: stable_candidate(directory.path(), 0)?,
            failure: None,
        }));
        let watcher = unwatched(directory.path(), &validation)?;
        let lanes = WorkerLanes::isolated(1);
        let context = cancellation_context(directory.path(), &validation, &published, &lanes);
        let (capture, mut started, release) = held_capture();
        let supervisor = tokio::spawn(super::run_index_supervisor_with(
            watcher,
            invalidations,
            context,
            capture,
        ));
        validation.observe_whole_workspace()?;
        started
            .recv()
            .await
            .ok_or("the supervisor must start the capture")?;
        assert!(lanes.gate.is_urgent(), "the running rebuild is counted");
        validation.cancellation.cancel();
        tokio::time::timeout(Duration::from_secs(1), supervisor)
            .await
            .map_err(|_| "the supervisor must end within a second while its capture blocks")??;
        assert!(
            !lanes.gate.is_urgent(),
            "a supervisor that ended counts none"
        );
        release
            .send(())
            .map_err(|_| "the capture must still block when the supervisor ends")?;

        lanes
            .collection
            .run("sentinel", || Ok::<(), rift_server::RiftError>(()))
            .await?;
        let state = published.read().await;
        let (snapshot, failure) = state.snapshot();
        assert_eq!(snapshot.epoch, 0, "a cancelled rebuild publishes nothing");
        assert!(failure.is_none(), "a cancelled rebuild records no failure");
        Ok(())
    }

    /// A panic on the supervisor's task keeps its payload for the refusal and still ends
    /// the task as a panic.
    #[tokio::test]
    async fn a_supervisor_panic_keeps_its_payload() -> TestResult {
        /// Panics when the supervisor clones the capture that holds it.
        struct PanicsOnClone;

        impl Clone for PanicsOnClone {
            fn clone(&self) -> Self {
                panic!("the capture refused to clone")
            }
        }

        const WAIT_MAX: Duration = Duration::from_secs(3);
        let directory = pinned_workspace()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let (validation, invalidations) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let _cancel = validation.cancellation.clone().drop_guard();
        let published = Arc::new(RwLock::new(IndexState {
            current: stable_candidate(directory.path(), 0)?,
            failure: None,
        }));
        let watcher = unwatched(directory.path(), &validation)?;
        let lanes = WorkerLanes::isolated(1);
        let context = cancellation_context(directory.path(), &validation, &published, &lanes);
        let marker = PanicsOnClone;
        let capture = move |_: &std::path::Path, _: WorkspaceIndexLimits, _: &RebuildRequest| {
            // The closure holds the marker, so cloning the closure clones it.
            let PanicsOnClone = &marker;
            errors::index::workspace_cancelled().fail()
        };
        let task = tokio::spawn(super::run_index_supervisor_with(
            watcher,
            invalidations,
            context,
            capture,
        ));
        validation.observe_whole_workspace()?;

        let ended = tokio::time::timeout(WAIT_MAX, task).await?;
        assert!(
            ended.as_ref().is_err_and(tokio::task::JoinError::is_panic),
            "{ended:?}"
        );
        assert_eq!(
            validation.supervisor_panic.get().map(String::as_str),
            Some("the capture refused to clone")
        );
        assert!(!validation.supervisor_running.load(Ordering::Acquire));
        Ok(())
    }

    /// Shutdown cancellation reaches the capture already running on the worker pool.
    #[tokio::test]
    async fn shutdown_cancels_the_running_capture() -> TestResult {
        const WAIT_MAX: Duration = Duration::from_secs(3);
        let directory = pinned_workspace()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let (validation, invalidations) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let _cancel = validation.cancellation.clone().drop_guard();
        let published = Arc::new(RwLock::new(IndexState {
            current: stable_candidate(directory.path(), 0)?,
            failure: None,
        }));
        let watcher = unwatched(directory.path(), &validation)?;
        let lanes = WorkerLanes::isolated(1);
        let context = cancellation_context(directory.path(), &validation, &published, &lanes);
        let runtime = tokio::runtime::Handle::current();
        let (started, mut waiting) = tokio::sync::mpsc::channel(1);
        let (ended, mut finished) = tokio::sync::mpsc::channel(1);
        let capture =
            move |_: &std::path::Path, _: WorkspaceIndexLimits, request: &RebuildRequest| {
                let _ = started.blocking_send(());
                runtime.block_on(request.cancellation.cancelled());
                let _ = ended.blocking_send(());
                errors::index::workspace_cancelled().fail()
            };
        let task = tokio::spawn(super::run_index_supervisor_with(
            watcher,
            invalidations,
            context,
            capture,
        ));
        *validation.task.lock().await = Some(task);
        validation.observe_whole_workspace()?;
        assert_eq!(
            tokio::time::timeout(WAIT_MAX, waiting.recv()).await?,
            Some(())
        );
        let supervisor = super::IndexSupervisor {
            validation: Arc::clone(&validation),
        };
        let deadline = tokio::time::Instant::now() + WAIT_MAX;
        tokio::time::timeout(WAIT_MAX, supervisor.shutdown(deadline)).await??;
        assert_eq!(
            tokio::time::timeout(WAIT_MAX, finished.recv()).await?,
            Some(())
        );
        lanes
            .collection
            .run("sentinel", || Ok::<(), rift_server::RiftError>(()))
            .await?;
        assert!(!validation.supervisor_running.load(Ordering::Acquire));
        Ok(())
    }

    #[test]
    fn capture_is_cancelled_before_it_runs_once_the_token_is_cancelled() -> TestResult {
        let directory = pinned_workspace()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let (validation, _receiver) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let state = RwLock::new(IndexState {
            current: stable_candidate(directory.path(), 0)?,
            failure: None,
        });
        validation.observe_whole_workspace()?;
        let request = validation.take_pending();
        validation.cancellation.cancel();
        let mut ran = false;
        let outcome = super::capture_rebuild_with(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &state,
            &validation,
            request,
            |_, _, _| {
                ran = true;
                Ok(WorkspaceCandidate::ConfigurationChanged)
            },
        )?;
        assert!(matches!(outcome, super::CapturedRebuild::Cancelled));
        assert!(!ran, "a cancelled attempt never runs its capture");
        assert!(
            validation.locked_pending().covers_whole_workspace(),
            "the cancelled attempt returns its work"
        );
        Ok(())
    }

    #[test]
    fn capture_is_cancelled_before_its_candidate_is_handed_on() -> TestResult {
        let directory = pinned_workspace()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let (validation, _receiver) =
            IndexValidation::new(WorkspaceIndexLimits::default().files_max());
        let state = RwLock::new(IndexState {
            current: stable_candidate(directory.path(), 0)?,
            failure: None,
        });
        validation.observe_whole_workspace()?;
        let request = validation.take_pending();
        let cancelling = Arc::clone(&validation);
        let outcome = super::capture_rebuild_with(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &state,
            &validation,
            request,
            move |root, limits, request| {
                cancelling.cancellation.cancel();
                build_workspace_candidate(root, limits, request)
            },
        )?;
        assert!(matches!(outcome, super::CapturedRebuild::Cancelled));
        assert!(
            validation.locked_pending().covers_whole_workspace(),
            "a candidate captured under cancellation returns its work"
        );
        Ok(())
    }

    #[test]
    fn publication_is_refused_once_the_token_is_cancelled() -> TestResult {
        let fixture = publication_fixture()?;
        fixture.validation.cancellation.cancel();
        assert_eq!(
            publish_rebuild(
                fixture.root(),
                &fixture.state,
                &fixture.validation,
                &fixture.after
            ),
            RebuildOutcome::Cancelled
        );
        let work = fixture.validation.take_pending().work;
        assert_eq!(
            super::finish_rebuild(
                fixture.root(),
                &fixture.state,
                &fixture.validation,
                &fixture.after,
                &ChangeSet::Full,
                work,
                None,
            ),
            RebuildOutcome::Cancelled
        );
        assert!(
            fixture
                .validation
                .superseded_after(fixture.before.epoch)
                .is_none(),
            "cancelled publication cannot let reads answer stale"
        );
        let state = fixture.state.blocking_read();
        assert_workspace_identity(&state.current, &fixture.before);
        Ok(())
    }

    type EdgeRow = (String, String, String, String, u64, u64);

    /// Complete indexed facts exposed by one immutable read publication.
    #[derive(Debug, PartialEq)]
    pub(crate) struct PublishedFacts {
        held_bytes: BTreeMap<ProjectPath, (String, bool)>,
        map: WorkspaceMap,
        documents: Vec<IndexDocument>,
        documentation: serde_json::Value,
        symbols: BTreeSet<String>,
        names: BTreeSet<String>,
        symbol_reads: BTreeMap<String, Vec<serde_json::Value>>,
        edges: BTreeSet<EdgeRow>,
    }

    pub(crate) fn published_facts(published: &PublishedWorkspace) -> TestResult<PublishedFacts> {
        let reads = &published.reads;
        let documents = reads.index_documents();
        let mut ids = BTreeSet::new();
        let mut names = BTreeSet::new();
        for document in documents
            .iter()
            .filter(|document| document.kind() == DocumentKind::Symbol)
        {
            if let Some(name) = document.fields().get(SearchableField::Name) {
                names.insert(name.to_owned());
            }
        }

        let index = reads.workspace_index();
        let context = reads.local_context()?;
        // Cargo can establish a root module after the syntax documents
        // were created. Read its candidates as well as the parsed names.
        let mut modules = BTreeMap::<String, BTreeSet<_>>::new();
        for id in index.symbol_view()?.established_identities() {
            let path = id.path();
            if path.declarations().is_empty()
                && let Some(name) = path.module().last()
            {
                names.insert(name.clone());
                modules.entry(name.clone()).or_default().insert(id.clone());
            }
        }
        let mut symbol_reads = BTreeMap::new();
        for name in &names {
            let mut declared = modules.remove(name).unwrap_or_default();
            for matched in index.symbols(name)? {
                if let Some(id) = index.assembled_symbol(matched)?.identity() {
                    declared.insert(id.clone());
                }
            }
            let mut pages = Vec::new();
            for id in declared {
                let address =
                    match rift_protocol::identity::SymbolAddress::new(&id.language(), &id.path()) {
                        Ok(address) => address,
                        Err(error) => {
                            pages.push(serde_json::json!(error.slug().to_string()));
                            ids.insert(id);
                            continue;
                        }
                    };
                let request = serde_json::from_value(serde_json::json!({
                    "fqdn": address,
                    "include": ["documentation"],
                }))?;
                let mut read = match reads.symbol_candidates(&request, &context) {
                    Ok(read) => serde_json::to_value(read)?,
                    Err(error) => serde_json::json!(error.slug().to_string()),
                };
                if let Some(object) = read.as_object_mut() {
                    object.remove("revision");
                }
                pages.push(read);
                ids.insert(id);
            }
            symbol_reads.insert(name.clone(), pages);
        }

        let store = reads.edges()?;
        let mut edges = BTreeSet::new();
        for edge in store.edges() {
            if !ids.contains(edge.from()) || !ids.contains(edge.to()) {
                return Err("edge names a symbol absent from the declaration reads".into());
            }
            let occurrence = edge.occurrence();
            let range = occurrence.range();
            edges.insert((
                edge.from().as_str().to_owned(),
                edge.to().as_str().to_owned(),
                serde_json::to_string(&edge.kind())?,
                occurrence.unit().to_string(),
                range.start(),
                range.end(),
            ));
        }

        let mut map = reads.workspace_map();
        map.revision = rift_protocol::read::TreeRevision(String::new());
        Ok(PublishedFacts {
            held_bytes: reads.workspace_index().held_bytes(),
            map,
            documents,
            documentation: serde_json::to_value(reads.documentation_snapshot().index())?,
            symbols: ids.iter().map(ToString::to_string).collect(),
            names,
            symbol_reads,
            edges,
        })
    }

    async fn publication_matching(
        published: &RwLock<IndexState>,
        validation: &IndexValidation,
        expected: &BTreeMap<ProjectPath, (String, bool)>,
    ) -> TestResult<Arc<PublishedWorkspace>> {
        publication_matching_from(published, validation, expected, 0).await
    }

    async fn publication_matching_from(
        published: &RwLock<IndexState>,
        validation: &IndexValidation,
        expected: &BTreeMap<ProjectPath, (String, bool)>,
        epoch: u64,
    ) -> TestResult<Arc<PublishedWorkspace>> {
        for _attempt in 0..LANE_ATTEMPTS_MAX {
            let current = Arc::clone(&published.read().await.current);
            // A publication that still awaits its dependency context is not the settled
            // one: the same files publish once more with the context.
            if current.epoch >= epoch
                && current.reads.workspace_index().held_bytes() == *expected
                && current.reads.dependency_context_state()
                    != rift_server::DependencyContextState::Pending
            {
                return Ok(current);
            }
            wait_for_lane_poll().await;
        }
        let state = published.read().await;
        let observed = state.current.reads.workspace_index().held_bytes();
        let published_epoch = state.current.epoch;
        let failure = state
            .failure
            .as_ref()
            .map(|(epoch, error)| (*epoch, error.to_string()));
        drop(state);
        let pending = validation
            .publication_lane
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Err(format!(
            "the native watcher did not publish the complete changed tree: \
             expected={expected:?}, observed={observed:?}, \
             published_epoch={published_epoch}, observed_epoch={}, \
             watch_failed={}, supervisor_running={}, failure={failure:?}, pending={pending:?}",
            validation.observed_epoch(),
            validation.watch_failed.load(Ordering::Acquire),
            validation.supervisor_running.load(Ordering::Acquire),
        )
        .into())
    }

    /// A failed observation reports the publication, pending work, and recorded failure.
    #[tokio::test(start_paused = true)]
    async fn native_publication_timeout_reports_observed_state() -> TestResult {
        let directory = pinned_workspace()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub fn old() {}\n")?;
        let before = stable_candidate(root, 0)?;
        fs::write(root.join("lib.rs"), "pub fn new() {}\n")?;
        let expected = stable_candidate(root, 1)?
            .reads
            .workspace_index()
            .held_bytes();
        let (validation, _invalidations) = IndexValidation::new(4);
        let epoch = validation.observe_paths([rift_core::ProjectPath::new("lib.rs")?])?;
        let state = RwLock::new(IndexState {
            current: before,
            failure: Some((
                epoch,
                Arc::new(
                    errors::server::read_unavailable()
                        .operation("test rebuild")
                        .detail("held failure")
                        .error(),
                ),
            )),
        });
        let error = publication_matching(&state, &validation, &expected)
            .await
            .expect_err("a changed tree must not match the old publication");
        let message = error.to_string();
        for field in [
            "expected={",
            "observed={",
            "published_epoch=0",
            "observed_epoch=1",
            "watch_failed=false",
            "supervisor_running=",
            "held failure",
            "pending=PendingWork",
            "lib.rs",
        ] {
            assert!(
                message.contains(field),
                "missing diagnostic {field}: {message}"
            );
        }
        Ok(())
    }

    /// A second native watcher on `root` that records what the platform delivers while
    /// startup runs. Its stream is separate from the one `workspace_watcher` holds, so it
    /// names the events this platform reported, not proof that the validation saw the
    /// same ones.
    fn native_event_recorder(
        root: &std::path::Path,
    ) -> TestResult<(
        notify::RecommendedWatcher,
        Arc<std::sync::Mutex<Vec<String>>>,
    )> {
        use notify::Watcher as _;
        let delivered = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink = Arc::clone(&delivered);
        let mut recorder =
            notify::recommended_watcher(move |outcome: notify::Result<notify::Event>| {
                let line = match outcome {
                    Ok(event) => format!(
                        "{:?} need_rescan={} {:?}",
                        event.kind,
                        event.need_rescan(),
                        event.paths
                    ),
                    Err(error) => format!("watch error: {error}"),
                };
                sink.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(line);
            })?;
        recorder.watch(root, notify::RecursiveMode::Recursive)?;
        Ok((recorder, delivered))
    }

    /// Only the edit can name the new file. A rebuild for a startup event
    /// can already hold the edited bytes under the startup epoch.
    fn edit_watched_tree(
        root: &std::path::Path,
        validation: &IndexValidation,
    ) -> TestResult<tokio::sync::mpsc::Receiver<u64>> {
        let (sender, added) = tokio::sync::mpsc::channel(1);
        validation
            .watched_path
            .set((ProjectPath::new("src/added.rs")?, sender))
            .expect("one watched path");
        fs::write(
            root.join("src/lib.rs"),
            "pub struct Beacon;\npub fn new() {}\n",
        )?;
        fs::remove_file(root.join("src/removed.rs"))?;
        fs::write(root.join("src/added.rs"), "pub struct Added;\n")?;
        fs::write(root.join("README.md"), "See [new](src/lib.rs#new).\n")?;
        Ok(added)
    }

    fn assert_crate_members(facts: &PublishedFacts, function: &str) {
        let root = "rift://symbol/rust/beacon";
        let members = facts
            .edges
            .iter()
            .map(|(from, to, kind, ..)| {
                assert_eq!(from, root);
                assert_eq!(kind, r#""contains""#);
                to.as_str()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            members,
            [format!("{root}#Beacon"), format!("{root}#{function}")]
        );
    }

    /// A native workspace watcher publishes complete facts equal to a cold build.
    ///
    /// The startup publication is the first whose held bytes equal a cold build's, read once
    /// the supervisor runs. `FSEvents` can deliver the fixture's own writes, made before the
    /// watcher started, while the preparation runs: a `src` directory event asks for the
    /// whole workspace, the preparation's publication is superseded, and the supervisor's
    /// rescan publishes the tree.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn native_watcher_publication_matches_cold_indexed_facts() -> TestResult {
        let directory = pinned_workspace()?;
        let root = directory.path();
        fs::create_dir(root.join("src"))?;
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname='beacon'\nversion='1.0.0'\n",
        )?;
        fs::write(
            root.join("src/lib.rs"),
            "pub struct Beacon;\npub fn old() {}\n",
        )?;
        fs::write(root.join("src/removed.rs"), "pub struct Removed;\n")?;
        fs::write(root.join("README.md"), "See [Beacon](src/lib.rs#Beacon).\n")?;
        let cold_a = stable_candidate(root, 0)?;
        assert!(
            !cold_a
                .reads
                .documentation_snapshot()
                .index()
                .references
                .is_empty(),
            "fixture must carry documentation references"
        );
        let cold_a_facts = published_facts(&cold_a)?;
        assert_crate_members(&cold_a_facts, "old");

        let (context, invalidations) = initial_preparation_context(root)?;
        let validation = Arc::clone(&context.validation);
        let state = Arc::clone(&context.published);
        let watcher = super::workspace_watcher(root, &validation)?;
        let (_recorder, delivered) = native_event_recorder(root)?;
        let initial = super::discover_initial_workspace(&context)
            .await?
            .ok_or("initial discovery was cancelled")?;
        super::prepare_initial_workspace_from(&context, initial).await?;
        let supervisor = tokio::spawn(super::run_index_supervisor(watcher, invalidations, context));

        let observed = async {
            let startup = publication_matching(&state, &validation, &cold_a_facts.held_bytes)
                .await
                .map_err(|error| {
                    format!(
                        "startup publication: {error}, delivered={:?}",
                        delivered
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                    )
                })?;
            assert_eq!(
                published_facts(&startup)?,
                cold_a_facts,
                "startup publication facts must equal an independent cold build"
            );
            let mut added = edit_watched_tree(root, &validation)?;
            let cold_b = stable_candidate(root, 0)?;
            assert!(
                !cold_b
                    .reads
                    .documentation_snapshot()
                    .index()
                    .references
                    .is_empty(),
                "changed fixture must retain documentation references"
            );
            let expected_facts = published_facts(&cold_b)?;
            assert_crate_members(&expected_facts, "new");
            let expected = &expected_facts.held_bytes;
            // Start the publication bound when the server observes the native event.
            let epoch = tokio::time::timeout(LANE_WAIT_MAX, added.recv())
                .await
                .map_err(|_| "the native watcher did not observe src/added.rs")?
                .ok_or("the native watcher stopped")?;
            let publication =
                publication_matching_from(&state, &validation, expected, epoch).await?;
            let watched_facts = published_facts(&publication)?;

            assert!(
                publication.epoch > startup.epoch,
                "native watcher must advance publication"
            );
            assert_eq!(
                watched_facts, expected_facts,
                "watched publication facts must equal an independent cold build"
            );
            assert!(
                watched_facts.names.contains("new") && watched_facts.names.contains("Added"),
                "new declarations must be present in the watched publication"
            );
            assert!(
                !watched_facts.names.contains("old") && !watched_facts.names.contains("Removed"),
                "removed declarations must be absent from the watched publication"
            );
            Ok::<(), Box<dyn Error>>(())
        }
        .await;
        validation.cancellation.cancel();
        tokio::time::timeout(Duration::from_secs(5), supervisor).await??;
        observed
    }

    /// A search that ranks nothing while a write for its tree is held, running, or owed
    /// logs one record per answer naming the revision, the commit state, which write
    /// answers for it, how long that write has waited or run, and the part it commits.
    /// A settled revision logs nothing.
    #[test]
    fn an_unranked_search_records_the_commit_it_waits_on() -> TestResult {
        let directory = pinned_workspace()?;
        let publications = declaring_publications(directory.path(), 2)?;
        let first = publications[0].reads.tree_revision().to_owned();
        let commit = |epoch: usize| -> TestResult<super::LexicalCommit> {
            Ok(super::LexicalCommit::new(
                change_naming_lib()?,
                Arc::clone(&publications[epoch]),
            ))
        };
        let mut backlog = super::LexicalBacklog::default();
        assert!(backlog.hand(commit(0)?).is_none());
        let held = backlog.report_of(&first);
        assert_eq!(held.state, LexicalCommitState::Committing);
        backlog.take_next().ok_or("the write is held")?;
        backlog.running_part = Some((2, 3));
        assert!(backlog.hand(commit(1)?).is_none());
        let running = backlog.report_of(&first);
        backlog.owe_whole("the store refused".to_owned());
        backlog.end_running();
        let owed = backlog.report_of(&first);
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        for report in [
            &held,
            &running,
            &owed,
            &super::LexicalCommitReport::settled(),
        ] {
            report.record_unranked(&first);
        }
        drop(recorder);
        let records = drain.queued_records();
        assert_eq!(
            records.len(),
            3,
            "one record per unranked answer, none when settled"
        );
        let fields = records
            .iter()
            .map(|record| {
                assert_eq!(record.level(), "info");
                assert_eq!(record.component(), "search");
                assert_eq!(record.operation(), "search.commit");
                serde_json::from_str::<serde_json::Value>(record.fields())
            })
            .collect::<Result<Vec<_>, _>>()?;
        for field in &fields {
            assert_eq!(field["tree_revision"], first.as_str());
        }
        assert_eq!(fields[0]["commit_state"], "committing");
        assert_eq!(fields[0]["write"], "held");
        assert!(fields[0]["held_ms"].is_string(), "{}", fields[0]);
        assert!(fields[0].get("running_ms").is_none(), "{}", fields[0]);
        assert_eq!(fields[1]["commit_state"], "committing");
        assert_eq!(fields[1]["write"], "running");
        assert!(fields[1]["running_ms"].is_string(), "{}", fields[1]);
        assert!(
            fields[1]["held_ms"].is_string(),
            "the write held behind it: {}",
            fields[1]
        );
        assert_eq!(fields[1]["part"], "2");
        assert_eq!(fields[1]["parts"], "3");
        assert_eq!(fields[2]["commit_state"], "owed");
        assert_eq!(fields[2]["cause"], "the store refused");
        assert!(fields[2].get("running_ms").is_none(), "{}", fields[2]);
        Ok(())
    }

    /// A named directory event never answers for bytes changed after the candidate was
    /// captured: the candidate publishes under its own epoch, marked behind, and the next
    /// whole capture holds the bytes.
    #[tokio::test]
    async fn late_directory_events_leave_changed_captured_bytes_behind() -> TestResult {
        let (directory, validation, state, _epoch, _invalidations) = observed_rewrite()?;
        let root = directory.path();
        fs::create_dir(root.join("fresh"))?;
        fs::write(root.join("fresh/lib.rs"), "pub fn before() {}\n")?;
        validation.observe_whole_workspace()?;
        let request = validation.take_pending();
        let captured_epoch = validation.observed_epoch();
        let state = Arc::new(state);
        let lanes = WorkerLanes::isolated(1);
        let context = cancellation_context(root, &validation, &state, &lanes);
        let observing = Arc::clone(&validation);
        let capture = move |root: &std::path::Path, limits, request: &RebuildRequest| {
            let candidate = build_workspace_candidate(root, limits, request)?;
            fs::write(root.join("fresh/lib.rs"), "pub fn latest() {}\n")
                .expect("the fixture source must change after capture");
            let event =
                Event::new(EventKind::Create(CreateKind::Folder)).add_path(root.join("fresh"));
            observing.observe_event(&super::WatchRoots::at(root), &event)?;
            Ok(candidate)
        };
        assert_eq!(
            super::rebuild_workspace(&context, request, capture).await?,
            RebuildOutcome::Published
        );
        let (behind, _) = state.read().await.snapshot();
        assert_eq!(behind.epoch, captured_epoch, "not the observed epoch");
        assert_eq!(declarations_named(&behind, "latest")?, 0);
        assert_eq!(
            validation.superseded_after(behind.epoch),
            Some(validation.observed_epoch())
        );
        let request = validation.take_pending();
        assert_eq!(
            super::rebuild_workspace(&context, request, build_workspace_candidate).await?,
            RebuildOutcome::Published
        );
        let (published, failure) = state.read().await.snapshot();
        assert!(failure.is_none());
        assert_eq!(published.epoch, validation.observed_epoch());
        assert_eq!(declarations_named(&published, "latest")?, 1);
        assert_eq!(
            published_facts(&published)?,
            published_facts(stable_candidate(root, 0)?.as_ref())?
        );
        Ok(())
    }
}
