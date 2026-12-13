//! Symbol timelines and co-change edges from captured contribution comparisons.
//!
//! Reads follow the store's selected commit chain, carrying each contribution's
//! established owner and source path backwards through paired changes. Co-change
//! counts the owners captured at the commits, independently of the served tree.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, Mutex};

use rift_error::errors;
use rift_history::{Repository, ResolvedRevision};
use rift_history_store::edges::{CoChangeTally, edge_commit};
use rift_history_store::{StoreReader, StoreReads, StoredCommit};
use rift_index::SymbolMatch;
use rift_protocol::change::ChangeKind;
use rift_protocol::configuration::{HISTORY_REVISIONS_MAX, HistoryConfiguration, HistoryStrategy};
use rift_protocol::read::{
    CO_CHANGE_COMMIT_DECLARATIONS_MAX, HistoryCommit, HistoryEdge, ProjectPath as WireProjectPath,
    ReadWarning, RevisionId, SymbolFqdn, SymbolHistory,
};
use rift_protocol::revision::Revision;

use crate::read::RiftError;

/// The history store a symbol-history read answers from, the signal that
/// asks the history task to fill when the store lags a read, and how far the
/// task's latest fill has got.
#[derive(Clone)]
pub struct StoredHistory {
    reader: StoreReader,
    strategy: HistoryStrategy,
    lagging: Arc<dyn Fn() + Send + Sync>,
    progress: Arc<FillProgress>,
}

impl StoredHistory {
    /// The store `reader` opens, filled under `strategy`. A read that meets
    /// a served revision the store does not hold yet calls `lagging` once
    /// and answers from what the store holds.
    #[must_use]
    pub fn new(
        reader: StoreReader,
        strategy: HistoryStrategy,
        lagging: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            reader,
            strategy,
            lagging,
            progress: Arc::default(),
        }
    }

    /// Opens one read connection to the store.
    pub(crate) fn connect(&self) -> Result<StoreReads, RiftError> {
        self.reader.connect()
    }

    /// How far the history task's latest fill has got, which the task records
    /// and a commit search reports.
    #[must_use]
    pub fn progress(&self) -> Arc<FillProgress> {
        Arc::clone(&self.progress)
    }

    /// The `history_store_filling` warning a commit search over `reads`
    /// carries, or `None` when the store holds every commit the latest fill
    /// selects and, under `everything`, the commit `HEAD` names in the
    /// workspace at `root`.
    ///
    /// A store missing `HEAD`'s commit was planned against an older head, so
    /// the read asks the history task to fill, as a lagging timeline does.
    /// Before the task's first plan lands there is nothing to compare with,
    /// and no warning.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when `HEAD` does not resolve or the store cannot
    /// be read.
    pub(crate) fn filling(
        &self,
        reads: &StoreReads,
        root: &Path,
    ) -> Result<Option<ReadWarning>, RiftError> {
        let Some(counts) = self.progress.counts() else {
            return Ok(None);
        };
        let head_missing = match self.strategy {
            HistoryStrategy::Everything => {
                let head =
                    Repository::open(root).and_then(|repository| repository.resolve("HEAD"))?;
                reads.commit(&head.commit_id())?.is_none()
            }
            HistoryStrategy::Selective => false,
        };
        if head_missing {
            (self.lagging)();
        }
        Ok(counts.filling_warning(head_missing))
    }
}

/// How far the history task's latest fill has got: the commits its plan
/// selects and how many of them the store still lacks. The task records each
/// plan and each written batch; readers take a consistent copy.
#[derive(Debug, Default)]
pub struct FillProgress {
    latest: Mutex<Option<FillCounts>>,
}

impl FillProgress {
    /// Records one plan: it selects `selected` commits and the store lacks
    /// `owed` of them.
    pub fn record_plan(&self, selected: usize, owed: usize) {
        let counts = FillCounts {
            total: u64::try_from(selected).unwrap_or(u64::MAX),
            owed: u64::try_from(owed.min(selected)).unwrap_or(u64::MAX),
        };
        *self.lock() = Some(counts);
    }

    /// Records one written batch of `commits` commits the latest plan owed.
    pub fn record_written(&self, commits: usize) {
        if let Some(counts) = self.lock().as_mut() {
            counts.owed = counts
                .owed
                .saturating_sub(u64::try_from(commits).unwrap_or(u64::MAX));
        }
    }

    /// The latest plan's counts, or `None` before the first plan lands.
    #[must_use]
    pub fn counts(&self) -> Option<FillCounts> {
        *self.lock()
    }

    /// The counts, whatever a panicking holder left: each write replaces or
    /// decrements whole values, so no holder can leave them half-written.
    fn lock(&self) -> std::sync::MutexGuard<'_, Option<FillCounts>> {
        self.latest
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// One plan's counts: the commits it selects and how many the store lacks.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FillCounts {
    total: u64,
    owed: u64,
}

impl FillCounts {
    /// Commits the store holds of the ones the fill plan selects.
    #[must_use]
    pub const fn analyzed(self) -> u64 {
        self.total.saturating_sub(self.owed)
    }

    /// Commits the fill plan selects.
    #[must_use]
    pub const fn total(self) -> u64 {
        self.total
    }

    /// The warning these counts call for: one while the store lacks a
    /// selected commit, or the served `HEAD` commit when `head_missing`.
    fn filling_warning(self, head_missing: bool) -> Option<ReadWarning> {
        let analyzed = self.analyzed();
        let detail = match (head_missing, self.owed) {
            (true, _) => format!(
                "the history store has not analyzed the commit HEAD names yet, and holds \
                 {analyzed} of the {} commits its latest fill selects, so a commit it has \
                 not reached answers nothing; the fill runs in the background, and a later \
                 search answers the rest",
                self.total
            ),
            (false, 0) => return None,
            (false, _) => format!(
                "the history store holds {analyzed} of the {} commits its latest fill \
                 selects, so a commit it has not reached answers nothing; the fill runs in \
                 the background, and a later search answers the rest",
                self.total
            ),
        };
        Some(ReadWarning::HistoryStoreFilling {
            analyzed,
            total: self.total,
            detail,
        })
    }
}

impl std::fmt::Debug for StoredHistory {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StoredHistory")
            .field("reader", &self.reader)
            .field("strategy", &self.strategy)
            .finish_non_exhaustive()
    }
}

/// Per-request timeline composition over one served revision.
#[derive(Debug)]
pub(crate) struct SymbolTimelines {
    _span: rift_tracing::Span,
    source: StoredTimelines,
}

impl SymbolTimelines {
    /// Opens the workspace repository and resolves where timelines start:
    /// the served commit for a revision read, `HEAD` for a current-tree
    /// read. The walk budget is the configured history depth under the
    /// protocol's hard bound. An attached contribution store supplies every comparison.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`]: `unsupported` when `[providers.history]` is
    /// disabled, the version-control fault when the workspace has no
    /// repository or its head does not resolve, and the store fault when the
    /// attached store cannot be read.
    pub(crate) fn open(
        root: &Path,
        revision: Option<&RevisionId>,
        history: &HistoryConfiguration,
        store: Option<&StoredHistory>,
    ) -> Result<Self, RiftError> {
        if !history.enabled {
            return errors::server::read_unsupported()
                .capability("symbol history (providers.history disabled)")
                .fail();
        }
        let repository = Repository::open(root)?;
        let start = match revision {
            Some(revision) => repository.resolve(&revision.0),
            None => repository.resolve("HEAD"),
        }?;
        let revisions_max =
            usize::try_from(history.max_revisions.min(HISTORY_REVISIONS_MAX)).unwrap_or(usize::MAX);
        let span = rift_tracing::debug_span!(
            "symbols",
            component = "index",
            operation = "symbols",
            phase = "history"
        );
        rift_tracing::debug!(
            component = "index",
            operation = "symbols",
            phase = "start",
            "symbol history started"
        );
        let stored = store.ok_or_else(|| {
            errors::server::read_unsupported()
                .capability("symbol history requires an attached contribution store")
                .error()
        })?;
        let source = StoredTimelines::open(stored, &start, revision.is_some(), revisions_max)?;
        Ok(Self {
            _span: span,
            source,
        })
    }

    /// Composes one symbol's history over every file its declarations live in: one
    /// timeline per distinct path and qualified name among `bindings`, its commit edges
    /// merged newest first, edges of one time keeping their binding order, then the
    /// symbol's `co_changes` edges over every commit those timelines list. The history is
    /// complete when every merged timeline is.
    ///
    /// Work is one timeline per distinct path, each under the `max_revisions` bound;
    /// `bindings` is the index's bounded page of the symbol's declarations. Co-change
    /// reads at most [`CO_CHANGE_COMMIT_DECLARATIONS_MAX`] declarations past one per
    /// listed commit, using the owners captured by that comparison.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the repository, the store, or the index cannot be read.
    pub(crate) fn symbol_timeline(
        &mut self,
        bindings: &[SymbolMatch<'_>],
        identity: SymbolFqdn,
    ) -> Result<SymbolHistory, RiftError> {
        let mut composed = BTreeSet::new();
        let mut merged = PathTimeline::complete();
        for matched in bindings {
            let key = (
                matched.file.path().as_str(),
                matched.symbol.qualified_name.as_str(),
            );
            if !composed.insert(key) {
                continue;
            }
            merged.absorb(self.source.timeline(*matched, &identity)?);
        }
        self.answer(identity, merged)
    }

    /// Composes one hit's history, newest first, with its `co_changes` edges.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the repository, the store, or the index cannot be
    /// read. A blob the tier cannot analyze contributes no edge instead of failing.
    pub(crate) fn timeline(
        &mut self,
        matched: SymbolMatch<'_>,
        identity: SymbolFqdn,
    ) -> Result<SymbolHistory, RiftError> {
        let timeline = self.source.timeline(matched, &identity)?;
        self.answer(identity, timeline)
    }

    /// The wire history of `identity` from its composed timeline: commit edges newest
    /// first, then the `co_changes` edges the store's listed commits answer.
    fn answer(
        &self,
        identity: SymbolFqdn,
        timeline: PathTimeline,
    ) -> Result<SymbolHistory, RiftError> {
        let PathTimeline {
            mut edges,
            touched,
            complete,
        } = timeline;
        edges.sort_by_cached_key(|edge| {
            std::cmp::Reverse(
                edge_commit(edge)
                    .and_then(|commit| chrono::DateTime::parse_from_rfc3339(&commit.timestamp).ok())
                    .map(|time| time.timestamp()),
            )
        });
        let mut tally = CoChangeTally::new(identity.clone());
        self.source.count_co_changes(&touched, &mut tally)?;
        let (co_changes, co_changes_truncated) = tally.into_edges();
        edges.extend(co_changes);
        if !complete || co_changes_truncated.is_some() {
            rift_tracing::warn!(
                component = "history",
                operation = "history.read",
                commits_past_bound = co_changes_truncated.map_or(0, |cut| cut.commits_past_bound),
                symbols_past_bound = co_changes_truncated.map_or(0, |cut| cut.symbols_past_bound),
                "selected history evidence or a history bound ended the timeline"
            );
        }
        Ok(SymbolHistory {
            symbol: identity,
            edges,
        })
    }
}

/// One composed timeline: its commit edges, the held commits that changed the
/// declaration, and whether it reached the repository's first commit.
#[derive(Debug)]
struct PathTimeline {
    edges: Vec<HistoryEdge>,
    touched: Vec<StoredCommit>,
    complete: bool,
}

impl PathTimeline {
    /// The empty timeline a merge starts from: complete until a merged one is not.
    const fn complete() -> Self {
        Self {
            edges: Vec::new(),
            touched: Vec::new(),
            complete: true,
        }
    }

    /// Merges `other` into this timeline, each touched commit once.
    fn absorb(&mut self, other: Self) {
        self.complete &= other.complete;
        self.edges.extend(other.edges);
        for commit in other.touched {
            if !self.touched.iter().any(|held| held.id == commit.id) {
                self.touched.push(commit);
            }
        }
    }
}

/// Timelines read from the history store: one read connection, and the
/// held commit they start at.
#[derive(Debug)]
struct StoredTimelines {
    reads: StoreReads,
    first_parent: bool,
    start: Option<String>,
    revisions_max: usize,
}

impl StoredTimelines {
    /// Opens one read connection and settles where the timelines start.
    ///
    /// Under `everything` they start at the served commit. Under `selective`
    /// a current-tree read starts at the newest release the store holds and
    /// a revision read at the served commit when it is a held release. A
    /// start the store does not hold answers no edge, and a current-tree
    /// read that meets one asks the history task to fill.
    fn open(
        stored: &StoredHistory,
        served: &ResolvedRevision,
        revision_read: bool,
        revisions_max: usize,
    ) -> Result<Self, RiftError> {
        let reads = stored.connect()?;
        let start = match (stored.strategy, revision_read) {
            (HistoryStrategy::Selective, false) => reads.chain_head()?,
            _ => Some(served.commit_id()),
        };
        let held = match &start {
            Some(start) => reads.commit(start)?.is_some(),
            None => false,
        };
        if !held && !revision_read {
            (stored.lagging)();
        }
        Ok(Self {
            reads,
            first_parent: stored.strategy == HistoryStrategy::Everything,
            start,
            revisions_max,
        })
    }

    /// Follows captured contribution owners and paths through the selected commit chain.
    /// Missing commits, incomplete comparisons and examination bounds stop coverage.
    fn timeline(
        &self,
        matched: SymbolMatch<'_>,
        identity: &SymbolFqdn,
    ) -> Result<PathTimeline, RiftError> {
        let mut timeline = PathTimeline {
            edges: Vec::new(),
            touched: Vec::new(),
            complete: false,
        };
        let Some(start) = self.start.clone() else {
            return Ok(timeline);
        };
        let mut identity = identity.clone();
        let mut path = matched.file.path().as_str().to_owned();
        let mut next = Some(start);
        let mut incomplete = false;
        for _ in 0..self.revisions_max {
            let Some(id) = next else {
                timeline.complete = !incomplete;
                break;
            };
            let Some(commit) = self.reads.commit(&id)? else {
                break;
            };
            incomplete |= !commit.complete;
            for record in self
                .reads
                .contribution_changes_for(&commit, &identity, &path)?
            {
                let selected = record
                    .change
                    .after
                    .as_ref()
                    .or(record.change.before.as_ref());
                let Some(selected) = selected else { continue };
                let rift_protocol::identity::SourceTarget::Path(selected_path) =
                    selected.source.target()
                else {
                    continue;
                };
                if selected_path != &path {
                    continue;
                }
                let owner = record.after.as_ref().or(record.before.as_ref());
                if owner != Some(&identity) {
                    continue;
                }
                if let Some(previous) = record.before {
                    identity = previous;
                }
                let from = record.change.before.as_ref().and_then(|identity| {
                    match identity.source.target() {
                        rift_protocol::identity::SourceTarget::Path(previous)
                            if previous != &path =>
                        {
                            Some(previous.clone())
                        }
                        _ => None,
                    }
                });
                let commit_edge = match record.change.kind {
                    ChangeKind::Added => HistoryEdge::IntroducedIn {
                        commit: stored_commit(&commit, &path)?,
                    },
                    ChangeKind::Removed => HistoryEdge::RemovedIn {
                        commit: stored_commit(&commit, &path)?,
                    },
                    ChangeKind::Modified => match from.as_ref() {
                        Some(previous) => HistoryEdge::RenamedFrom {
                            commit: stored_commit(&commit, &path)?,
                            from: WireProjectPath(previous.clone()),
                        },
                        None => HistoryEdge::ChangedIn {
                            commit: stored_commit(&commit, &path)?,
                        },
                    },
                };
                if !timeline.edges.contains(&commit_edge) {
                    timeline.edges.push(commit_edge);
                }
                if !timeline.touched.iter().any(|held| held.id == commit.id) {
                    timeline.touched.push(commit.clone());
                }
                if let Some(previous) = from {
                    path = previous;
                }
            }
            if commit.boundary {
                break;
            }
            next = commit.base;
        }
        Ok(timeline)
    }

    /// Counts partners from captured owners, without resolving against the served tree.
    fn count_co_changes(
        &self,
        touched: &[StoredCommit],
        tally: &mut CoChangeTally,
    ) -> Result<(), RiftError> {
        if !self.first_parent {
            return Ok(());
        }
        for commit in touched {
            let owners = self
                .reads
                .changed_owners(commit, CO_CHANGE_COMMIT_DECLARATIONS_MAX + 1)?;
            tally.count_commit(&owners);
        }
        Ok(())
    }
}

/// The commit one held commit names, at the path the declaration lived at in it.
fn stored_commit(commit: &StoredCommit, path: &str) -> Result<HistoryCommit, RiftError> {
    Ok(HistoryCommit {
        revision: Revision::commit(&commit.id)?,
        path: WireProjectPath(path.to_owned()),
        timestamp: commit.committed_at.clone(),
        summary: commit.summary().map(str::to_owned),
        author: commit.author.clone(),
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use std::error::Error;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use rift_core::SourceVisibility;
    use rift_index::WorkspaceIndexLimits;

    use super::*;
    use crate::read::ReadService;

    fn assert_operator_warning(drain: &mut rift_tracing::LogDrain, operation: &str) {
        let records = drain.queued_records();
        assert!(
            records
                .iter()
                .any(|record| record.operation() == operation && record.level() == "warn"),
            "{records:?}"
        );
    }
    type TestResult<T = ()> = Result<T, Box<dyn Error>>;

    /// A current-tree snapshot of `root` under the default bounds and history table.
    fn current(root: &Path) -> TestResult<ReadService> {
        let limits = WorkspaceIndexLimits::default();
        let visibility = SourceVisibility::default();
        let inclusion = rift_core::TextFileInclusion::default();
        let history = HistoryConfiguration::default();
        let service = ReadService::build(root, limits, &visibility, &inclusion, history)?;
        Ok(service)
    }

    /// Two declarations sharing one file across two commits, served through
    /// a current-tree read whose files match the second commit.
    fn shared_path_fixture() -> TestResult<(tempfile::TempDir, ReadService)> {
        let directory = tempfile::tempdir()?;
        rift_history::fixture::init(directory.path());
        fs::write(
            directory.path().join("Cargo.toml"),
            "[package]\nname = \"beacon\"\nversion = \"1.0.0\"\n[lib]\npath = \"lib.rs\"\n",
        )?;
        fs::write(
            directory.path().join("lib.rs"),
            "pub fn beacon_one() {}\npub fn beacon_two() {}\n",
        )?;
        rift_history::fixture::commit_all(directory.path(), "introduce both");
        fs::write(
            directory.path().join("lib.rs"),
            "pub fn beacon_one() { let _grown = 1; }\npub fn beacon_two() { let _grown = 2; }\n",
        )?;
        rift_history::fixture::commit_all(directory.path(), "grow both");
        let service = ReadService::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;
        Ok((directory, service))
    }

    fn timeline_identity(
        service: &ReadService,
        matched: rift_index::SymbolMatch<'_>,
    ) -> TestResult<rift_protocol::read::SymbolFqdn> {
        let assembled = service.index().assembled_symbol(matched)?;
        let identity = assembled.identity().ok_or("fixture identity absent")?;
        Ok(SymbolFqdn::parse(identity.as_str()).expect("canonical symbol FQDN"))
    }

    /// Each edge as one line: its wire tag and the path its commit names, or
    /// the other symbol and the shared commit count of a `co_changes` edge.
    fn edge_rows(history: &SymbolHistory) -> Vec<String> {
        history
            .edges
            .iter()
            .map(|edge| match edge {
                HistoryEdge::IntroducedIn { commit } => format!("introduced_in {}", commit.path.0),
                HistoryEdge::RemovedIn { commit } => format!("removed_in {}", commit.path.0),
                HistoryEdge::ChangedIn { commit } => format!("changed_in {}", commit.path.0),
                HistoryEdge::RenamedFrom { commit, from } => {
                    format!("renamed_from {} from {}", commit.path.0, from.0)
                }
                HistoryEdge::CoChanges { symbol, commits } => {
                    format!("co_changes {} {commits}", symbol.as_str())
                }
                HistoryEdge::IntroducedInRelease { revision }
                | HistoryEdge::ChangedInRelease { revision, .. }
                | HistoryEdge::RemovedInRelease { revision } => format!("release {revision}"),
            })
            .collect()
    }

    #[test]
    fn open_refuses_a_disabled_history_provider() {
        let directory = tempfile::tempdir().expect("temp dir");
        let disabled = HistoryConfiguration {
            enabled: false,
            ..HistoryConfiguration::default()
        };
        let error = SymbolTimelines::open(directory.path(), None, &disabled, None)
            .expect_err("a disabled provider must refuse before any repository access");
        assert_eq!(
            error.slug(),
            rift_error::errors::server::read_unsupported::SLUG
        );
    }

    #[test]
    fn open_classifies_an_unborn_head_as_an_unknown_revision() {
        let directory = tempfile::tempdir().expect("temp dir");
        rift_history::fixture::init(directory.path());
        let error = SymbolTimelines::open(
            directory.path(),
            None,
            &HistoryConfiguration::default(),
            None,
        )
        .expect_err("a repository without commits resolves no HEAD");
        assert_eq!(
            error.slug(),
            rift_error::errors::history::revision_unknown::SLUG
        );
        assert!(
            error
                .context()
                .any(|(key, value)| key == "rev" && value == "HEAD")
        );
    }

    /// One `beacon_one` timeline over the shared-path fixture, composed
    /// under `history`.
    fn beacon_timeline(
        root: &Path,
        service: &ReadService,
        history: &HistoryConfiguration,
    ) -> TestResult<SymbolHistory> {
        let folder = tempfile::tempdir()?;
        let store = filled_store(root, folder.path(), history)?;
        let (stored, _) = stored(&store, history.strategy);
        let mut timelines = SymbolTimelines::open(root, None, history, Some(&stored))?;
        let matches = service
            .index()
            .symbols("beacon_one", 5)
            .map_err(|error| error.to_string())?;
        let timeline = timelines
            .timeline(matches[0], timeline_identity(service, matches[0])?)
            .map_err(|error| error.to_string())?;
        Ok(timeline)
    }

    #[test]
    fn timeline_over_a_whole_history_is_complete() -> TestResult {
        let (directory, service) = shared_path_fixture()?;
        let timeline =
            beacon_timeline(directory.path(), &service, &HistoryConfiguration::default())?;
        assert_eq!(
            timeline
                .edges
                .iter()
                .filter(|edge| edge_commit(edge).is_some())
                .count(),
            2
        );
        Ok(())
    }

    #[test]
    fn timeline_cut_by_the_revision_bound_is_incomplete() -> TestResult {
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let (directory, service) = shared_path_fixture()?;
        let bounded = HistoryConfiguration {
            max_revisions: 1,
            ..HistoryConfiguration::default()
        };
        let timeline = beacon_timeline(directory.path(), &service, &bounded)?;
        assert_eq!(
            timeline
                .edges
                .iter()
                .filter(|edge| edge_commit(edge).is_some())
                .count(),
            1
        );
        assert_operator_warning(&mut drain, "history.read");
        Ok(())
    }

    #[test]
    fn timeline_at_a_shallow_boundary_is_incomplete() -> TestResult {
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let (directory, service) = shared_path_fixture()?;
        let head = Repository::open(directory.path())
            .map_err(|error| error.to_string())?
            .resolve("HEAD")
            .map_err(|error| error.to_string())?;
        fs::write(
            directory.path().join(".git/shallow"),
            format!("{}\n", head.commit_id()),
        )?;
        let timeline =
            beacon_timeline(directory.path(), &service, &HistoryConfiguration::default())?;
        assert_operator_warning(&mut drain, "history.read");
        assert!(
            timeline.edges.is_empty(),
            "nothing older than the boundary is provable, so no edge is classified"
        );
        Ok(())
    }

    /// A history store at `store_folder`, filled with every commit `history`
    /// selects in the workspace at `root`.
    fn filled_store(
        root: &Path,
        store_folder: &Path,
        history: &HistoryConfiguration,
    ) -> TestResult<rift_history_store::HistoryStore> {
        let location = rift_history_store::StoreLocation::new(store_folder, "aa");
        let store = rift_history_store::HistoryStore::open(&location)?;
        let mut filler = store.filler()?.ok_or("no other filler runs")?;
        let analysis = crate::HistoryAnalysis::open(
            root,
            history,
            (
                &SourceVisibility::default(),
                &rift_core::TextFileInclusion::default(),
                &rift_core::LanguageFileSelections::default(),
            ),
            WorkspaceIndexLimits::default(),
        )
        .map_err(|error| error.to_string())?;
        let held = filler.held()?;
        let plan = analysis.plan(&held).map_err(|error| error.to_string())?;
        let mut records = Vec::new();
        for pending in plan.pending() {
            let analyzed = analysis
                .analyze(pending, &|| false)
                .map_err(|error| error.to_string())?
                .ok_or("nothing cancels the analysis")?;
            records.push(analyzed.into_record());
        }
        filler.write_batch(&records)?;
        filler.trim(plan.keep())?;
        Ok(store)
    }

    pub(crate) fn attach_store(service: &ReadService) -> TestResult<tempfile::TempDir> {
        let folder = tempfile::tempdir()?;
        let history = HistoryConfiguration::default();
        let store = filled_store(service.index().root(), folder.path(), &history)?;
        let (stored, _) = stored(&store, HistoryStrategy::Everything);
        service.attach_history_store(&stored);
        Ok(folder)
    }

    /// The store handle a read attaches, counting how often a read found the
    /// store lagging.
    fn stored(
        store: &rift_history_store::HistoryStore,
        strategy: HistoryStrategy,
    ) -> (StoredHistory, Arc<AtomicUsize>) {
        let lagged = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&lagged);
        let stored = StoredHistory::new(
            store.reader(),
            strategy,
            Arc::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            }),
        );
        (stored, lagged)
    }

    /// One timeline of `name` from `service`'s index, composed from `stored`.
    fn stored_timeline(
        root: &Path,
        service: &ReadService,
        history: &HistoryConfiguration,
        stored: &StoredHistory,
        name: &str,
    ) -> TestResult<SymbolHistory> {
        let mut timelines = SymbolTimelines::open(root, None, history, Some(stored))
            .map_err(|error| error.to_string())?;
        let matches = service
            .index()
            .symbols(name, 5)
            .map_err(|error| error.to_string())?;
        let timeline = timelines
            .timeline(matches[0], timeline_identity(service, matches[0])?)
            .map_err(|error| error.to_string())?;
        Ok(timeline)
    }

    #[test]
    fn a_stored_timeline_answers_what_a_walk_answers() -> TestResult {
        let (directory, service) = shared_path_fixture()?;
        let folder = tempfile::tempdir()?;
        let history = HistoryConfiguration::default();
        let store = filled_store(directory.path(), folder.path(), &history)?;
        let (stored, lagged) = stored(&store, HistoryStrategy::Everything);

        let from_store =
            stored_timeline(directory.path(), &service, &history, &stored, "beacon_one")?;
        let walked = beacon_timeline(directory.path(), &service, &history)?;

        let beacon_two = timeline_identity(&service, service.index().symbols("beacon_two", 1)?[0])?;
        let commit_edges = |history: &SymbolHistory| {
            history
                .edges
                .iter()
                .filter(|edge| edge_commit(edge).is_some())
                .cloned()
                .collect::<Vec<_>>()
        };
        assert_eq!(commit_edges(&from_store), commit_edges(&walked));
        assert!(from_store.is_valid_for(&from_store.symbol));
        assert!(walked.is_valid_for(&walked.symbol));
        assert_eq!(
            edge_rows(&from_store),
            [
                "changed_in lib.rs".to_owned(),
                "introduced_in lib.rs".to_owned(),
                format!("co_changes {} 2", beacon_two.as_str()),
                "co_changes rift://symbol/local/~/toml/@file/Cargo.toml#lib 1".to_owned(),
                "co_changes rift://symbol/local/~/toml/@file/Cargo.toml#lib%20%3E%20path 1"
                    .to_owned(),
                "co_changes rift://symbol/local/~/toml/@file/Cargo.toml#package 1".to_owned(),
                "co_changes rift://symbol/local/~/toml/@file/Cargo.toml#package%20%3E%20name 1"
                    .to_owned(),
                "co_changes rift://symbol/local/~/toml/@file/Cargo.toml#package%20%3E%20version 1"
                    .to_owned(),
            ],
            "both commits changed both declarations, and a walk holds no store"
        );
        assert_eq!(commit_edges(&walked).len(), 2);
        let author = edge_commit(&from_store.edges[0]).map(|commit| commit.author.name.as_str());
        assert_eq!(author, Some("Rift Fixture"));

        assert_eq!(lagged.load(Ordering::SeqCst), 0);
        Ok(())
    }

    /// A commit changing more declarations than the co-change bound ties the symbol to none
    /// of them and is counted, while a narrow commit still ties the two it changed.
    #[test]
    fn a_sweeping_commit_counts_toward_no_co_change_and_is_counted() -> TestResult {
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        rift_history::fixture::init(root);
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"beacon\"\nversion = \"1.0.0\"\n[lib]\npath = \"lib.rs\"\n",
        )?;
        let fillers = (0..CO_CHANGE_COMMIT_DECLARATIONS_MAX)
            .map(|index| format!("pub fn filler_{index}() {{}}\n"))
            .collect::<Vec<_>>()
            .concat();
        let source = |grown: &str| {
            format!("pub fn beacon() {{ {grown} }}\npub fn partner() {{ {grown} }}\n{fillers}")
        };
        fs::write(root.join("lib.rs"), source(""))?;
        rift_history::fixture::commit_all(root, "introduce everything");
        fs::write(root.join("lib.rs"), source("let _grown = 1;"))?;
        rift_history::fixture::commit_all(root, "grow beacon and partner");
        let service = current(root)?;
        let folder = tempfile::tempdir()?;
        let history = HistoryConfiguration::default();
        let store = filled_store(root, folder.path(), &history)?;
        let (stored, _) = stored(&store, HistoryStrategy::Everything);

        let timeline = stored_timeline(root, &service, &history, &stored, "beacon")?;

        let partner = timeline_identity(&service, service.index().symbols("partner", 1)?[0])?;
        assert_eq!(
            edge_rows(&timeline),
            [
                "changed_in lib.rs".to_owned(),
                "introduced_in lib.rs".to_owned(),
                format!("co_changes {} 1", partner.as_str()),
            ]
        );
        let records = drain.queued_records();
        let fields = records
            .iter()
            .find(|record| record.operation() == "history.read" && record.level() == "warn")
            .ok_or("history warning")?
            .fields();
        let fields: serde_json::Value = serde_json::from_str(fields)?;
        let commits_past_bound: u64 = fields
            .get("commits_past_bound")
            .and_then(serde_json::Value::as_str)
            .ok_or("commits past bound")?
            .parse()?;
        let symbols_past_bound: u64 = fields
            .get("symbols_past_bound")
            .and_then(serde_json::Value::as_str)
            .ok_or("symbols past bound")?
            .parse()?;
        assert_eq!(commits_past_bound, 1);
        assert_eq!(symbols_past_bound, 0);
        Ok(())
    }

    /// A symbol declared twice in one file answers one timeline over both declarations:
    /// the edit to the second declaration is a version, and the shared path is walked once.
    #[test]
    fn a_symbol_timeline_covers_every_declaration_of_the_symbol() -> TestResult {
        use rift_protocol::symbol_read::{ExactSymbolParams, ExactSymbolResult};

        let directory = tempfile::tempdir()?;
        let root = directory.path();
        rift_history::fixture::init(root);
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"beacon\"\nversion = \"1.0.0\"\n[lib]\npath = \"lib.rs\"\n",
        )?;
        let declarations = |second: &str| {
            format!(
                "#[cfg(unix)]\npub fn tick() {{}}\n#[cfg(windows)]\npub fn tick() {{ {second} }}\n"
            )
        };
        fs::write(root.join("lib.rs"), declarations(""))?;
        rift_history::fixture::commit_all(root, "introduce tick twice");
        fs::write(root.join("lib.rs"), declarations("let _grown = 1;"))?;
        rift_history::fixture::commit_all(root, "grow the second tick");
        let service = ReadService::build(
            root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;
        let _store = attach_store(&service)?;
        let matched = service.index().symbols("tick", 1)?[0];
        let mut request = ExactSymbolParams {
            fqdn: timeline_identity(&service, matched)?,
            registry: None,
            include: rift_protocol::read::SymbolInclude {
                history: true,
                ..rift_protocol::read::SymbolInclude::default()
            },
            revision: None,
            max_results: 2,
            page: 1,
        };
        let ExactSymbolResult::Found {
            history: Some(history),
            ..
        } = service.exact_symbol(&request, true)?
        else {
            return Err("the read carries the symbol's history".into());
        };
        assert_eq!(
            edge_rows(&history),
            [
                "changed_in lib.rs",
                "introduced_in lib.rs",
                "co_changes rift://symbol/local/~/toml/@file/Cargo.toml#lib 1",
                "co_changes rift://symbol/local/~/toml/@file/Cargo.toml#lib%20%3E%20path 1",
                "co_changes rift://symbol/local/~/toml/@file/Cargo.toml#package 1",
                "co_changes rift://symbol/local/~/toml/@file/Cargo.toml#package%20%3E%20name 1",
                "co_changes rift://symbol/local/~/toml/@file/Cargo.toml#package%20%3E%20version 1",
            ]
        );
        assert!(history.is_valid_for(&history.symbol));
        request.fqdn =
            rift_protocol::read::SymbolFqdn::parse("rift://symbol/local/~/rust/beacon#absent")
                .expect("canonical symbol FQDN");
        assert!(
            matches!(
                service.exact_symbol(&request, true)?,
                ExactSymbolResult::Missing { .. }
            ),
            "a symbol no declaration binds reads no timeline"
        );
        Ok(())
    }

    #[test]
    fn a_stored_history_answers_commit_and_co_change_edges() -> TestResult {
        use rift_protocol::symbol_read::{ExactSymbolParams, ExactSymbolResult};

        let (directory, service) = shared_path_fixture()?;
        let folder = tempfile::tempdir()?;
        let history = HistoryConfiguration::default();
        let store = filled_store(directory.path(), folder.path(), &history)?;
        let (stored, _) = stored(&store, HistoryStrategy::Everything);
        service.attach_history_store(&stored);
        let matched = service.index().symbols("beacon_one", 1)?[0];
        let request = ExactSymbolParams {
            fqdn: timeline_identity(&service, matched)?,
            registry: None,
            include: rift_protocol::read::SymbolInclude {
                history: true,
                ..rift_protocol::read::SymbolInclude::default()
            },
            revision: None,
            max_results: 1,
            page: 1,
        };
        let ExactSymbolResult::Found {
            history: Some(history),
            ..
        } = service.exact_symbol(&request, true)?
        else {
            return Err("the read carries the stored history".into());
        };
        assert_eq!(
            history.edges.len(),
            8,
            "two commit edges and six co-changes"
        );
        assert!(history.is_valid_for(&history.symbol));
        Ok(())
    }

    #[test]
    fn a_stored_timeline_lags_until_the_store_holds_the_served_commit() -> TestResult {
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let (directory, service) = shared_path_fixture()?;
        let folder = tempfile::tempdir()?;
        let history = HistoryConfiguration::default();
        let location = rift_history_store::StoreLocation::new(folder.path(), "aa");
        let empty = rift_history_store::HistoryStore::open(&location)?;
        let (stored_empty, lagged) = stored(&empty, HistoryStrategy::Everything);
        let root = directory.path();

        let lagging = stored_timeline(root, &service, &history, &stored_empty, "beacon_one")?;

        assert_operator_warning(&mut drain, "history.read");
        assert!(lagging.edges.is_empty());
        assert_eq!(lagged.load(Ordering::SeqCst), 1, "the read asks for a fill");
        drop(stored_empty);
        drop(empty);

        let store = filled_store(directory.path(), folder.path(), &history)?;
        let (stored_filled, lagged) = stored(&store, HistoryStrategy::Everything);
        let caught_up = stored_timeline(root, &service, &history, &stored_filled, "beacon_one")?;
        assert!(caught_up.is_valid_for(&caught_up.symbol));
        assert_eq!(lagged.load(Ordering::SeqCst), 0);
        Ok(())
    }

    #[test]
    fn a_stored_timeline_past_the_window_is_incomplete() -> TestResult {
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let (directory, service) = shared_path_fixture()?;
        let folder = tempfile::tempdir()?;
        let history = HistoryConfiguration {
            max_revisions: 1,
            ..HistoryConfiguration::default()
        };
        let store = filled_store(directory.path(), folder.path(), &history)?;
        let (stored, _) = stored(&store, HistoryStrategy::Everything);

        let timeline =
            stored_timeline(directory.path(), &service, &history, &stored, "beacon_one")?;

        assert_operator_warning(&mut drain, "history.read");
        assert_eq!(edge_rows(&timeline)[0], "changed_in lib.rs");
        assert_eq!(
            timeline
                .edges
                .iter()
                .filter(|edge| edge_commit(edge).is_some())
                .count(),
            1
        );
        Ok(())
    }

    #[test]
    fn a_stored_timeline_follows_a_file_moved_without_a_byte_changed() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        rift_history::fixture::init(root);
        fs::write(root.join("before.rs"), "pub fn travelled() {}\n")?;
        crate::read::tests::captured_rust_library(root, "before.rs")?;
        rift_history::fixture::commit_all(root, "introduce travelled");
        let grown = "pub fn travelled() { let _grown = 1; }\n";
        fs::write(root.join("before.rs"), grown)?;
        rift_history::fixture::commit_all(root, "grow travelled");
        rift_history::fixture::git(root, &["mv", "before.rs", "after.rs"]);
        crate::read::tests::captured_rust_library(root, "after.rs")?;
        rift_history::fixture::commit_all(root, "move travelled");
        let service = current(root)?;
        let folder = tempfile::tempdir()?;
        let history = HistoryConfiguration::default();
        let store = filled_store(root, folder.path(), &history)?;
        let (stored, _) = stored(&store, HistoryStrategy::Everything);

        let timeline = stored_timeline(root, &service, &history, &stored, "travelled")?;

        assert_eq!(
            edge_rows(&timeline),
            [
                "renamed_from after.rs from before.rs",
                "changed_in before.rs",
                "introduced_in before.rs",
                "co_changes rift://symbol/local/~/toml/@file/Cargo.toml#lib 2",
                "co_changes rift://symbol/local/~/toml/@file/Cargo.toml#lib%20%3E%20path 2",
                "co_changes rift://symbol/local/~/toml/@file/Cargo.toml#package 1",
                "co_changes rift://symbol/local/~/toml/@file/Cargo.toml#package%20%3E%20name 1",
                "co_changes rift://symbol/local/~/toml/@file/Cargo.toml#package%20%3E%20version 1",
            ]
        );
        assert!(timeline.is_valid_for(&timeline.symbol));
        Ok(())
    }

    #[test]
    fn a_selective_timeline_lists_the_releases_that_changed_the_declaration() -> TestResult {
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let (directory, service) = shared_path_fixture()?;
        let root = directory.path();
        rift_history::fixture::git(root, &["tag", "v1.0.0", "HEAD~1"]);
        rift_history::fixture::git(root, &["tag", "v2.0.0", "HEAD"]);
        let folder = tempfile::tempdir()?;
        let history = HistoryConfiguration {
            strategy: HistoryStrategy::Selective,
            releases: vec!["v*".to_owned()],
            ..HistoryConfiguration::default()
        };
        let store = filled_store(root, folder.path(), &history)?;
        let (stored, lagged) = stored(&store, HistoryStrategy::Selective);

        let timeline = stored_timeline(root, &service, &history, &stored, "beacon_one")?;

        assert_eq!(edge_rows(&timeline)[0], "changed_in lib.rs");
        assert_eq!(
            timeline
                .edges
                .iter()
                .filter(|edge| edge_commit(edge).is_some())
                .count(),
            1
        );
        assert_operator_warning(&mut drain, "history.read");
        assert_eq!(lagged.load(Ordering::SeqCst), 0);
        Ok(())
    }

    #[test]
    fn a_stored_timeline_follows_a_declaration_moved_into_another_file() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        rift_history::fixture::init(root);
        let introduced = "pub fn travelled() {\n    let x = 1;\n}\npub fn stays() {}\n";
        fs::write(root.join("from.rs"), introduced)?;
        crate::read::tests::captured_rust_library(root, "from.rs")?;
        rift_history::fixture::commit_all(root, "introduce travelled");
        fs::remove_file(root.join("from.rs"))?;
        let moved = "pub fn travelled() {\n    let x = 1;\n}\npub fn arrived() {}\n";
        fs::write(root.join("to.rs"), moved)?;
        crate::read::tests::captured_rust_library(root, "to.rs")?;
        rift_history::fixture::commit_all(root, "move travelled");
        let service = current(root)?;
        let folder = tempfile::tempdir()?;
        let history = HistoryConfiguration::default();
        let store = filled_store(root, folder.path(), &history)?;
        let (stored, _) = stored(&store, HistoryStrategy::Everything);

        let timeline = stored_timeline(root, &service, &history, &stored, "travelled")?;

        assert_eq!(
            edge_rows(&timeline),
            [
                "renamed_from to.rs from from.rs",
                "introduced_in from.rs",
                "co_changes rift://symbol/local/~/rust/beacon#stays 2",
                "co_changes rift://symbol/local/~/toml/@file/Cargo.toml#lib 2",
                "co_changes rift://symbol/local/~/toml/@file/Cargo.toml#lib%20%3E%20path 2",
                "co_changes rift://symbol/local/~/rust/beacon#arrived 1",
                "co_changes rift://symbol/local/~/toml/@file/Cargo.toml#package 1",
                "co_changes rift://symbol/local/~/toml/@file/Cargo.toml#package%20%3E%20name 1",
                "co_changes rift://symbol/local/~/toml/@file/Cargo.toml#package%20%3E%20version 1",
            ],
            "the move introduced `arrived` beside it; the removed `stays` binds no served symbol"
        );
        assert!(timeline.is_valid_for(&timeline.symbol));
        Ok(())
    }

    #[test]
    fn a_moved_head_owes_only_its_new_commits_and_a_rewrite_trims_the_orphans() -> TestResult {
        let (directory, _service) = shared_path_fixture()?;
        let root = directory.path();
        let folder = tempfile::tempdir()?;
        let history = HistoryConfiguration::default();
        let store = filled_store(root, folder.path(), &history)?;
        let analysis = crate::HistoryAnalysis::open(
            root,
            &history,
            (
                &SourceVisibility::default(),
                &rift_core::TextFileInclusion::default(),
                &rift_core::LanguageFileSelections::default(),
            ),
            WorkspaceIndexLimits::default(),
        )
        .map_err(|error| error.to_string())?;
        let mut filler = store.filler()?.ok_or("no other filler runs")?;
        let orphan = Repository::open(root)
            .map_err(|error| error.to_string())?
            .resolve("HEAD")
            .map_err(|error| error.to_string())?
            .commit_id();

        fs::write(root.join("lib.rs"), "pub fn beacon_one() {}\n")?;
        rift_history::fixture::commit_all(root, "shrink beacon_one");
        let moved = analysis
            .plan(&filler.held()?)
            .map_err(|error| error.to_string())?;
        assert_eq!(moved.pending().len(), 1, "only the new commit is owed");

        rift_history::fixture::git(root, &["reset", "-q", "--hard", "HEAD~2"]);
        let rewritten_source = "pub fn beacon_one() { let _rewritten = 1; }\n";
        fs::write(root.join("lib.rs"), rewritten_source)?;
        rift_history::fixture::commit_all(root, "rewrite");
        let rewritten = analysis
            .plan(&filler.held()?)
            .map_err(|error| error.to_string())?;
        assert_eq!(
            filler.trim(rewritten.keep())?,
            1,
            "the rewritten-away commit leaves"
        );
        let held = filler.held()?;
        assert!(!held.contains_key(&orphan));
        assert_eq!(
            held.len(),
            1,
            "the root commit every window still reaches stays"
        );
        Ok(())
    }

    #[test]
    fn a_selective_timeline_over_a_store_holding_no_release_is_incomplete() -> TestResult {
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let (directory, service) = shared_path_fixture()?;
        let folder = tempfile::tempdir()?;
        let history = HistoryConfiguration {
            strategy: HistoryStrategy::Selective,
            releases: vec!["v*".to_owned()],
            ..HistoryConfiguration::default()
        };
        let location = rift_history_store::StoreLocation::new(folder.path(), "aa");
        let empty = rift_history_store::HistoryStore::open(&location)?;
        let (stored, lagged) = stored(&empty, HistoryStrategy::Selective);
        let root = directory.path();

        let timeline = stored_timeline(root, &service, &history, &stored, "beacon_one")?;

        assert!(timeline.edges.is_empty());
        assert_operator_warning(&mut drain, "history.read");
        assert_eq!(lagged.load(Ordering::SeqCst), 1, "the read asks for a fill");
        Ok(())
    }

    #[test]
    fn a_selective_store_reports_its_fill_without_reading_head() -> TestResult {
        let unversioned = tempfile::tempdir()?;
        let folder = tempfile::tempdir()?;
        let location = rift_history_store::StoreLocation::new(folder.path(), "aa");
        let store = rift_history_store::HistoryStore::open(&location)?;
        let (selective, lagged) = stored(&store, HistoryStrategy::Selective);
        let (everything, _) = stored(&store, HistoryStrategy::Everything);
        selective.progress().record_plan(2, 1);
        everything.progress().record_plan(2, 1);
        let counts = selective.progress().counts().ok_or("a plan landed")?;

        let warning = selective.filling(&selective.connect()?, unversioned.path())?;
        let refused = everything.filling(&everything.connect()?, unversioned.path());

        assert!(warning.is_some());
        assert_eq!(warning, counts.filling_warning(false));
        assert_eq!(lagged.load(Ordering::SeqCst), 0);
        assert!(refused.is_err(), "`everything` reads the commit HEAD names");
        let rendered = format!("{selective:?}");
        assert!(rendered.starts_with("StoredHistory"), "{rendered}");
        assert!(rendered.contains("Selective"), "{rendered}");
        Ok(())
    }

    #[test]
    fn a_timeline_over_a_store_that_cannot_be_read_refuses_as_a_storage_failure() -> TestResult {
        let (directory, _service) = shared_path_fixture()?;
        let folder = tempfile::tempdir()?;
        let common = folder.path().join("common");
        let location = rift_history_store::StoreLocation::new(&common, "aa");
        let store = rift_history_store::HistoryStore::open(&location)?;
        let (stored, _) = stored(&store, HistoryStrategy::Everything);
        drop(store);
        fs::remove_dir_all(&common)?;
        let history = HistoryConfiguration::default();
        let opened = SymbolTimelines::open(directory.path(), None, &history, Some(&stored));

        let refused = opened.expect_err("no folder holds the store's file any more");
        assert_eq!(refused.slug(), errors::history_store::database::SLUG);
        let rendered = refused.to_string();
        assert!(rendered.contains("open store"), "{rendered}");
        assert!(
            std::error::Error::source(&refused).is_some(),
            "the driver's report rides the cause chain"
        );
        Ok(())
    }
    #[test]
    fn merge_co_change_counts_shared_contributions_on_first_parent_commits() -> TestResult {
        use rift_history::fixture::{commit_all, git, init};
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        init(root);
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname='app'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
        )?;
        fs::write(
            root.join("lib.rs"),
            "pub fn beacon_one() {}\npub fn beacon_two() {}\n",
        )?;
        commit_all(root, "introduce both contributions");
        git(root, &["checkout", "-b", "side"]);
        fs::write(
            root.join("lib.rs"),
            "pub fn beacon_one() { let x = 1; }\npub fn beacon_two() { let y = 2; }\n",
        )?;
        commit_all(root, "edit both on side branch");
        git(root, &["checkout", "main"]);
        fs::write(root.join("README.md"), "main branch\n")?;
        commit_all(root, "advance first parent");
        git(
            root,
            &[
                "merge",
                "--no-ff",
                "side",
                "-m",
                "merge contribution changes",
            ],
        );
        let service = current(root)?;
        let folder = tempfile::tempdir()?;
        let history = HistoryConfiguration::default();
        let store = filled_store(root, folder.path(), &history)?;
        let (stored, _) = stored(&store, HistoryStrategy::Everything);
        let timeline = stored_timeline(root, &service, &history, &stored, "beacon_one")?;
        let partner = timeline_identity(&service, service.index().symbols("beacon_two", 1)?[0])?;
        assert!(
            timeline.edges.iter().any(|edge| matches!(edge,
            HistoryEdge::CoChanges { symbol, commits: 2 } if symbol == &partner)),
            "{timeline:?}"
        );
        assert!(timeline.is_valid_for(&timeline.symbol));
        Ok(())
    }
}
