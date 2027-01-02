//! Symbol timelines and co-change edges from captured contribution comparisons.
//!
//! Reads follow the store's selected commit chain, carrying each contribution's
//! established owner and source path backwards through paired changes. Co-change
//! counts the owners captured at the commits, independently of the served tree.

use std::borrow::Borrow;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, Mutex};

use rift_error::errors;
use rift_history::{Repository, ResolvedRevision};
use rift_history_store::edges::{CoChangeTally, edge_commit};
use rift_history_store::{StoreReader, StoreReads, StoreSnapshots, StoredCommit};
use rift_index::SymbolMatch;
use rift_protocol::change::ChangeKind;
use rift_protocol::configuration::{HistoryConfiguration, HistoryStrategy};
use rift_protocol::read::{
    HistoryCommit, HistoryEdge, ProjectPath as WireProjectPath, RevisionId, SymbolAddress,
    SymbolHistory,
};
use rift_protocol::revision::Revision;

use crate::history_fill::{FillPlan, HistoryAnalysis, ReleasePatterns};
use crate::read::RiftError;

/// The history store a symbol-history read answers from, the signal that
/// asks the history task to fill when the store lags a read, and how far the
/// task's latest fill has got.
#[derive(Clone)]
pub struct StoredHistory {
    reader: StoreReader,
    strategy: HistoryStrategy,
    releases: Option<Arc<ReleasePatterns>>,
    lagging: Arc<dyn Fn() + Send + Sync>,
    progress: Arc<FillProgress>,
}

impl StoredHistory {
    /// The store `reader` opens, filled under `strategy`. A read that meets
    /// a served revision the store does not hold yet calls `lagging` to request a fill.
    #[must_use]
    pub fn new(
        reader: StoreReader,
        strategy: HistoryStrategy,
        lagging: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            reader,
            strategy,
            releases: None,
            lagging,
            progress: Arc::default(),
        }
    }

    /// Uses the same release patterns as the fill that publishes this store's plans.
    #[must_use]
    pub fn with_release_selection(mut self, analysis: &HistoryAnalysis) -> Self {
        self.releases = analysis.release_patterns();
        self
    }

    /// Opens one read connection to the store.
    pub(crate) fn connect(&self) -> Result<StoreReads, RiftError> {
        self.reader.connect()
    }

    /// Opens the history snapshot for one answer.
    pub(crate) fn read_snapshot<T>(
        &self,
        snapshots: &StoreSnapshots,
        answer: impl FnOnce(&mut StoreReads, bool) -> Result<T, RiftError>,
    ) -> Result<T, RiftError> {
        snapshots.read(&self.reader, answer)
    }

    /// Whether this answer already read the store after its readiness check.
    #[must_use]
    pub fn has_snapshot(&self, snapshots: &StoreSnapshots) -> bool {
        snapshots.contains(&self.reader)
    }

    /// How far the history task's latest fill has got, which the task records
    /// and a commit search reports.
    #[must_use]
    pub fn progress(&self) -> Arc<FillProgress> {
        Arc::clone(&self.progress)
    }

    /// Whether the latest fill plan and its selected revisions can answer a read.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the store or the checked-out revision cannot be read.
    pub fn ready(&self, root: &Path) -> Result<bool, RiftError> {
        self.ready_with(&self.connect()?, root)
    }

    fn ready_with(&self, reads: &StoreReads, root: &Path) -> Result<bool, RiftError> {
        let Some(plan) = self.progress.lock().clone() else {
            return Ok(false);
        };
        let selection_changed = match (&self.strategy, &self.releases) {
            (HistoryStrategy::Everything, _) => {
                let head = Repository::open(root)?.resolve("HEAD")?.commit_id();
                !holds(reads, &head)?
            }
            (HistoryStrategy::Selective, Some(releases)) => {
                let targets = Repository::open(root)?.tag_targets(|tag| releases.matches(tag))?;
                plan.release_targets.as_deref() != Some(targets.as_slice())
            }
            (HistoryStrategy::Selective, None) => false,
        };
        if selection_changed || plan.trimming {
            (self.lagging)();
        }
        Ok(!selection_changed && !plan.trimming && plan.counts.owed == 0)
    }

    /// Refuses a synchronous read whose caller has not established history readiness.
    pub(crate) fn require_ready(&self, reads: &StoreReads, root: &Path) -> Result<(), RiftError> {
        if self.ready_with(reads, root)? {
            return Ok(());
        }
        let status = rift_protocol::lock::ServerIndexStatus {
            indexing: true,
            phase: Some(rift_protocol::lock::IndexPhase::Publishing),
            ..Default::default()
        };
        let progress = status.progress_text(|count| count.to_string());
        let detail = self.progress.counts().map_or_else(
            || format!("{progress}; waiting for the history fill plan"),
            |counts| {
                format!(
                    "{progress}; history {}/{} commits analyzed; waiting for selected revisions",
                    counts.analyzed(),
                    counts.total()
                )
            },
        );
        Err(
            rift_protocol::symbol_read::SymbolUnavailableReason::ReadFailed.read_error(
                "history read",
                &rift_protocol::symbol_read::SymbolReadErrorContext::new(&detail),
            ),
        )
    }
}

/// Whether the store holds what an analysis of the commit `id` answered: its comparison, or
/// why that failed.
fn holds(reads: &StoreReads, id: &str) -> Result<bool, RiftError> {
    Ok(reads.commit(id)?.is_some() || reads.unanalyzed(id)?.is_some())
}

/// How far the history task's latest fill has got: the commits its plan
/// selects and how many of them no fill has tried yet. The task records each
/// plan and each written batch; readers take a consistent copy.
#[derive(Debug, Default)]
pub struct FillProgress {
    latest: Mutex<Option<FillState>>,
    changed: tokio::sync::Notify,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct FillState {
    counts: FillCounts,
    release_targets: Option<Arc<[rift_history::TagTarget]>>,
    trimming: bool,
}

impl FillProgress {
    /// Records counts for a store populated independently of the history fill.
    pub fn record_plan(&self, selected: usize, owed: usize) {
        self.record(selected, owed, None, false);
    }

    /// Records one fill plan and the release refs from which it was built.
    pub fn record_fill_plan(&self, plan: &FillPlan, owed: usize) {
        let targets = plan.release_targets();
        self.record(
            plan.keep().len(),
            owed,
            targets.map(Arc::from),
            targets.is_some() && plan.needs_trim(),
        );
    }

    fn record(
        &self,
        selected: usize,
        owed: usize,
        release_targets: Option<Arc<[rift_history::TagTarget]>>,
        trimming: bool,
    ) {
        let counts = FillCounts {
            total: u64::try_from(selected).unwrap_or(u64::MAX),
            owed: u64::try_from(owed.min(selected)).unwrap_or(u64::MAX),
        };
        let state = FillState {
            counts,
            release_targets,
            trimming,
        };
        // Each wake takes a read reservation. Repeating a pending plan after
        // yielding to that reservation would wake the same read again. Once
        // settled, always wake it to check whether its HEAD has arrived.
        let mut plan = self.lock();
        let repeated = counts.owed != 0 && plan.as_ref() == Some(&state);
        *plan = Some(state);
        drop(plan);
        if !repeated {
            self.changed.notify_waiters();
        }
    }

    /// Records one written batch of analyzed or failed commits.
    pub fn record_written(&self, commits: usize) {
        if let Some(plan) = self.lock().as_mut() {
            plan.counts.owed = plan
                .counts
                .owed
                .saturating_sub(u64::try_from(commits).unwrap_or(u64::MAX));
        }
        self.changed.notify_waiters();
    }

    /// Records the removal of rows outside the selected releases.
    pub fn record_trimmed(&self) {
        if let Some(plan) = self.lock().as_mut() {
            plan.trimming = false;
        }
        self.changed.notify_waiters();
    }

    /// A notification created before checking counts observes progress or a settled plan.
    pub fn changed(&self) -> tokio::sync::futures::Notified<'_> {
        self.changed.notified()
    }

    /// The latest plan's counts, or `None` before the first plan lands.
    #[must_use]
    pub fn counts(&self) -> Option<FillCounts> {
        self.lock().as_ref().map(|plan| plan.counts)
    }

    /// The counts, whatever a panicking holder left: each write replaces or
    /// decrements whole values, so no holder can leave them half-written.
    fn lock(&self) -> std::sync::MutexGuard<'_, Option<FillState>> {
        self.latest
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// One plan's counts: the commits it selects and how many no fill has tried yet.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FillCounts {
    total: u64,
    owed: u64,
}

impl FillCounts {
    /// Commits of the ones the fill plan selects whose analysis has ended.
    #[must_use]
    pub const fn analyzed(self) -> u64 {
        self.total.saturating_sub(self.owed)
    }

    /// Commits the fill plan selects.
    #[must_use]
    pub const fn total(self) -> u64 {
        self.total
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
pub(crate) struct SymbolTimelines<R> {
    _span: rift_tracing::Span,
    source: StoredTimelines<R>,
}

/// The repository and history selection that start the timelines of a graph.
pub(crate) struct TimelineStart<'a> {
    root: &'a Path,
    history: &'a HistoryConfiguration,
    stored: &'a StoredHistory,
    start: ResolvedRevision,
    revision_read: bool,
    span: rift_tracing::Span,
}

impl<'a> TimelineStart<'a> {
    pub(crate) fn resolve(
        root: &'a Path,
        revision: Option<&RevisionId>,
        history: &'a HistoryConfiguration,
        store: Option<&'a StoredHistory>,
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
        Ok(Self {
            root,
            history,
            stored,
            start,
            revision_read: revision.is_some(),
            span,
        })
    }

    pub(crate) fn read<T>(
        self,
        snapshots: &StoreSnapshots,
        project: impl FnOnce(SymbolTimelines<&StoreReads>) -> Result<T, RiftError>,
    ) -> Result<T, RiftError> {
        self.stored.read_snapshot(snapshots, |reads, first_read| {
            if first_read && !self.revision_read {
                self.stored.require_ready(reads, self.root)?;
            }
            let start = self.select_start(reads, first_read)?;
            project(self.timelines(&*reads, start))
        })
    }

    /// Picks the chain head for current selective history, or the served commit.
    /// An excluded revision is refused after the fill settles. A revision read
    /// also refuses a commit whose analysis failed, with its stored reason.
    fn select_start(
        &self,
        reads: &mut StoreReads,
        first_read: bool,
    ) -> Result<Option<String>, RiftError> {
        let start = match (self.stored.strategy, self.revision_read) {
            (HistoryStrategy::Selective, false) => reads.chain_head()?,
            _ => Some(self.start.commit_id()),
        };
        let Some(id) = &start else {
            (self.stored.lagging)();
            return Ok(None);
        };
        if self.revision_read {
            if !holds(reads, id)? {
                if first_read {
                    // The fill may have completed since the first read. Restart before
                    // accepting any rows into the answer.
                    *reads = self.stored.reader.snapshot()?;
                    self.stored.require_ready(reads, self.root)?;
                }
                refuse_unkept(reads, id, self.history)?;
            }
            refuse_unanalyzed(reads, id)?;
        } else if !holds(reads, id)? {
            (self.stored.lagging)();
        }
        Ok(start)
    }

    fn timelines<R: Borrow<StoreReads>>(
        self,
        reads: R,
        start: Option<String>,
    ) -> SymbolTimelines<R> {
        SymbolTimelines {
            _span: self.span,
            source: StoredTimelines {
                reads,
                first_parent: self.stored.strategy == HistoryStrategy::Everything,
                start,
            },
        }
    }
}

#[cfg(test)]
impl SymbolTimelines<StoreReads> {
    /// Opens the workspace repository and resolves where timelines start:
    /// the served commit for a revision read, `HEAD` for a current-tree
    /// read. An attached contribution store supplies every comparison.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`]: `unsupported` when `[providers.history]` is
    /// disabled, the version-control fault when the workspace has no
    /// repository or its head does not resolve, the store fault when the
    /// attached store cannot be read, and the refusal of a revision whose
    /// history the store does not hold.
    pub(crate) fn open(
        root: &Path,
        revision: Option<&RevisionId>,
        history: &HistoryConfiguration,
        store: Option<&StoredHistory>,
    ) -> Result<Self, RiftError> {
        let timeline = TimelineStart::resolve(root, revision, history, store)?;
        let mut reads = timeline.stored.reader.snapshot()?;
        let start = timeline.select_start(&mut reads, true)?;
        Ok(timeline.timelines(reads, start))
    }
}

impl<R: Borrow<StoreReads>> SymbolTimelines<R> {
    /// Composes one symbol's history over every file its declarations live in: one
    /// timeline per distinct path and qualified name among `bindings`, its commit edges
    /// merged newest first, edges of one time keeping their binding order, then the
    /// symbol's `co_changes` edges over every commit those timelines list, using the
    /// owners captured by each comparison.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the repository, the store, or the index cannot be read.
    pub(crate) fn symbol_timeline(
        &mut self,
        bindings: &[SymbolMatch<'_>],
        identity: SymbolAddress,
        check: &impl Fn() -> Result<(), RiftError>,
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
            merged.absorb(self.source.timeline(*matched, &identity, check)?);
        }
        self.answer(identity, merged, check)
    }

    /// The wire history of `identity` from its composed timeline: commit edges newest
    /// first, then the `co_changes` edges the store's listed commits answer.
    fn answer(
        &self,
        identity: SymbolAddress,
        timeline: PathTimeline,
        check: &impl Fn() -> Result<(), RiftError>,
    ) -> Result<SymbolHistory, RiftError> {
        let PathTimeline {
            mut edges,
            touched,
            complete,
        } = timeline;
        if !complete {
            rift_tracing::warn!(
                component = "history",
                operation = "history.timeline",
                "history store has not reached the start of the selected history"
            );
        }
        edges.sort_by_cached_key(|edge| {
            std::cmp::Reverse(
                edge_commit(edge)
                    .and_then(|commit| chrono::DateTime::parse_from_rfc3339(&commit.timestamp).ok())
                    .map(|time| time.timestamp()),
            )
        });
        let mut tally = CoChangeTally::new(identity.clone());
        self.source.count_co_changes(&touched, &mut tally, check)?;
        let co_changes = tally.into_edges();
        edges.extend(co_changes);
        if !complete {
            rift_tracing::warn!(
                component = "history",
                operation = "history.read",
                "selected history evidence ended the timeline"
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
struct StoredTimelines<R> {
    reads: R,
    first_parent: bool,
    start: Option<String>,
}

impl<R: Borrow<StoreReads>> StoredTimelines<R> {
    /// The commit before the unanalyzed commit `id`, where the store reaches past it.
    fn base_of_unanalyzed(&self, id: &str) -> Result<Option<String>, RiftError> {
        let failed = self.reads.borrow().unanalyzed(id)?;
        Ok(failed
            .filter(|failed| !failed.boundary)
            .and_then(|failed| failed.base))
    }

    /// Follows captured contribution owners and paths through the selected commit chain.
    /// A missing commit ends the timeline. One whose analysis failed adds no edge, and the
    /// timeline goes on at the commit before it.
    fn timeline(
        &self,
        matched: SymbolMatch<'_>,
        identity: &SymbolAddress,
        check: &impl Fn() -> Result<(), RiftError>,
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
        let reads = self.reads.borrow();
        loop {
            let Some(id) = next else {
                timeline.complete = !incomplete;
                break;
            };
            check()?;
            let Some(commit) = reads.commit(&id)? else {
                next = self.base_of_unanalyzed(&id)?;
                if next.is_none() {
                    break;
                }
                incomplete = true;
                continue;
            };
            incomplete |= !commit.complete;
            for record in reads.contribution_changes_for(&commit, &identity, &path)? {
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
                if record.change.kind == ChangeKind::Added
                    && !self.introduces(&commit, (&identity, path.as_str()), &mut incomplete)?
                {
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
                    // Only a live file has this kind, and a commit holds none.
                    ChangeKind::Unreadable => continue,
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

    /// Whether the parts `commit` added to `identity` at `path` introduce the symbol. Parts
    /// added beside an older one that changed or moved in the same commit do not. Parts added
    /// while another file lost some can come from there: whether they do is unknown, so the
    /// timeline is `incomplete` and the log says why.
    fn introduces(
        &self,
        commit: &StoredCommit,
        (identity, path): (&SymbolAddress, &str),
        incomplete: &mut bool,
    ) -> Result<bool, RiftError> {
        let reads = self.reads.borrow();
        let here = reads.contribution_changes_for(commit, identity, path)?;
        if here.iter().any(|record| record.change.before.is_some()) {
            return Ok(false);
        }
        let everywhere = reads.contribution_changes_of(commit, identity)?;
        let unknown = everywhere
            .iter()
            .any(|record| record.change.kind == ChangeKind::Removed);
        if unknown {
            *incomplete = true;
            rift_tracing::warn!(
                component = "history",
                operation = "history.timeline",
                commit = commit.id.as_str(),
                path,
                symbol = %identity,
                "a commit moved a symbol between several files, so its origin is unknown"
            );
        }
        Ok(!unknown)
    }

    /// Counts partners from captured owners, without resolving against the served tree.
    fn count_co_changes(
        &self,
        touched: &[StoredCommit],
        tally: &mut CoChangeTally,
        check: &impl Fn() -> Result<(), RiftError>,
    ) -> Result<(), RiftError> {
        if !self.first_parent {
            return Ok(());
        }
        for commit in touched {
            check()?;
            let owners = self.reads.borrow().changed_owners(commit)?;
            tally.count_commit(&owners);
        }
        Ok(())
    }
}

/// Refuses a read at a commit the ready store does not hold, naming the selection
/// that leaves it out.
fn refuse_unkept(
    reads: &StoreReads,
    id: &str,
    history: &HistoryConfiguration,
) -> Result<(), RiftError> {
    if holds(reads, id)? {
        return Ok(());
    }
    errors::server::read_history_outside_selection()
        .revision(id)
        .kept(kept_history(history))
        .fail()
}

/// What the store keeps under `history`, naming the setting that bounds it.
fn kept_history(history: &HistoryConfiguration) -> String {
    let selected = match history.strategy {
        HistoryStrategy::Everything => "commits of the default branch and of each worktree",
        HistoryStrategy::Selective => "releases that `providers.history.releases` selects",
    };
    format!(
        "`providers.history.max_revisions` = {} keeps that many of the newest {selected}",
        history.max_revisions
    )
}

/// Refuses a read at the commit `id` when its analysis failed, naming the reason.
fn refuse_unanalyzed(reads: &StoreReads, id: &str) -> Result<(), RiftError> {
    let Some(failure) = reads.unanalyzed(id)?.and_then(|held| held.failure) else {
        return Ok(());
    };
    let reason = if failure.lasting {
        failure.reason
    } else {
        format!("{}; the server tries this commit again", failure.reason)
    };
    errors::server::read_history_unanalyzed()
        .revision(id)
        .reason(reason)
        .fail()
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
    ) -> TestResult<rift_protocol::read::SymbolAddress> {
        let assembled = service.index().assembled_symbol(matched)?;
        let identity = assembled.identity().ok_or("fixture identity absent")?;
        Ok(SymbolAddress::parse(identity.as_str()).expect("canonical symbol FQDN"))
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
            .symbols("beacon_one")
            .map_err(|error| error.to_string())?;
        let timeline = timelines
            .symbol_timeline(
                &matches[..1],
                timeline_identity(service, matches[0])?,
                &|| Ok(()),
            )
            .map_err(|error| error.to_string())?;
        Ok(timeline)
    }

    #[test]
    fn timeline_over_a_whole_history_classifies_each_change() -> TestResult {
        let (directory, service) = shared_path_fixture()?;
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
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
        let records = drain.queued_records();
        assert!(
            !records
                .iter()
                .any(|record| record.operation() == "history.read"
                    && record.message() == "selected history evidence ended the timeline"),
            "{records:?}"
        );
        Ok(())
    }

    #[test]
    fn timeline_keeps_every_commit() -> TestResult {
        let (directory, service) = shared_path_fixture()?;
        let bounded = HistoryConfiguration {
            ..HistoryConfiguration::default()
        };
        let timeline = beacon_timeline(directory.path(), &service, &bounded)?;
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
            .symbols(name)
            .map_err(|error| error.to_string())?;
        let timeline = timelines
            .symbol_timeline(
                &matches[..1],
                timeline_identity(service, matches[0])?,
                &|| Ok(()),
            )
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

        let beacon_two = timeline_identity(&service, service.index().symbols("beacon_two")?[0])?;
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
                "co_changes rift://symbol/toml/Cargo.toml#lib 1".to_owned(),
                "co_changes rift://symbol/toml/Cargo.toml#lib%20%3E%20path 1".to_owned(),
                "co_changes rift://symbol/toml/Cargo.toml#package 1".to_owned(),
                "co_changes rift://symbol/toml/Cargo.toml#package%20%3E%20name 1".to_owned(),
                "co_changes rift://symbol/toml/Cargo.toml#package%20%3E%20version 1".to_owned(),
            ],
            "both commits changed both declarations, and a walk holds no store"
        );
        assert_eq!(commit_edges(&walked).len(), 2);
        let author = edge_commit(&from_store.edges[0]).map(|commit| commit.author.name.as_str());
        assert_eq!(author, Some("Rift Fixture"));

        assert_eq!(lagged.load(Ordering::SeqCst), 0);
        Ok(())
    }

    #[test]
    fn a_history_timeline_keeps_its_commits_and_co_changes_during_a_trim() -> TestResult {
        let (directory, service) = shared_path_fixture()?;
        let root = directory.path();
        let folder = tempfile::tempdir()?;
        let history = HistoryConfiguration::default();
        let store = filled_store(root, folder.path(), &history)?;
        let (stored, _) = stored(&store, HistoryStrategy::Everything);
        stored.progress().record_plan(2, 0);
        service.attach_history_store(&stored);
        let expected = stored_timeline(root, &service, &history, &stored, "beacon_one")?;
        assert!(
            expected
                .edges
                .iter()
                .any(|edge| edge_commit(edge).is_some())
        );
        assert!(
            expected
                .edges
                .iter()
                .any(|edge| edge_commit(edge).is_none())
        );
        let snapshots = StoreSnapshots::default();
        let params =
            serde_json::from_value(serde_json::json!({"target": "commit", "query": "grow"}))?;
        assert!(
            !service
                .search_commit_snapshot(&params, crate::SearchRows::Every, &snapshots, &|| Ok(()))?
                .results
                .is_empty()
        );

        stored.progress().record(2, 0, None, true);
        assert!(!stored.ready(root)?);
        let mut filler = store.filler()?.ok_or("missing filler")?;
        assert!(filler.trim(&BTreeSet::new())? > 0);

        let matches = service.index().symbols("beacon_one")?;
        let identity = timeline_identity(&service, matches[0])?;
        let answer = TimelineStart::resolve(root, None, &history, Some(&stored))?
            .read(&snapshots, |mut timelines| {
                timelines.symbol_timeline(&matches[..1], identity, &|| Ok(()))
            })?;
        assert_eq!(answer, expected);
        drop(snapshots);
        stored.progress().record_trimmed();
        let fresh = stored_timeline(root, &service, &history, &stored, "beacon_one")?;
        assert!(fresh.edges.is_empty());
        Ok(())
    }

    /// A sweeping introduction retains every contribution partner beside a later edit.
    #[test]
    fn a_sweeping_commit_keeps_every_co_change_partner() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        rift_history::fixture::init(root);
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"beacon\"\nversion = \"1.0.0\"\n[lib]\npath = \"lib.rs\"\n",
        )?;
        let fillers = (0..256)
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

        let partner = timeline_identity(&service, service.index().symbols("partner")?[0])?;
        let rows = edge_rows(&timeline);
        assert_eq!(rows.len(), 264);
        for number in 0..256 {
            let name = format!("filler_{number}");
            let symbol = timeline_identity(&service, service.index().symbols(&name)?[0])?;
            assert!(rows.contains(&format!("co_changes {symbol} 1")));
        }
        assert!(rows.contains(&format!("co_changes {} 2", partner.as_str())));
        Ok(())
    }

    /// The timeline of the symbol `id` binds, absent when no declaration binds it.
    fn read_timeline(
        service: &ReadService,
        id: rift_protocol::read::SymbolAddress,
    ) -> TestResult<Option<rift_protocol::read::SymbolHistory>> {
        let index = service.index();
        let (bindings, _) = index.symbols_by_identity_page(&id, 0, usize::MAX)?;
        if bindings.is_empty() {
            return Ok(None);
        }
        let mut timelines = SymbolTimelines::open(
            service.index().root(),
            service.revision(),
            service.history_configuration(),
            service.stored_history(),
        )?;
        Ok(Some(timelines.symbol_timeline(
            &bindings,
            id,
            &|| Ok(()),
        )?))
    }

    /// A symbol declared twice in one file answers one timeline over both declarations:
    /// the edit to the second declaration is a version, and the shared path is walked once.
    #[test]
    fn a_symbol_timeline_covers_every_declaration_of_the_symbol() -> TestResult {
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
        let matched = service.index().symbols("tick")?[0];
        let Some(history) = read_timeline(&service, timeline_identity(&service, matched)?)? else {
            return Err("the read carries the symbol's history".into());
        };
        assert_eq!(
            edge_rows(&history),
            [
                "changed_in lib.rs",
                "introduced_in lib.rs",
                "co_changes rift://symbol/toml/Cargo.toml#lib 1",
                "co_changes rift://symbol/toml/Cargo.toml#lib%20%3E%20path 1",
                "co_changes rift://symbol/toml/Cargo.toml#package 1",
                "co_changes rift://symbol/toml/Cargo.toml#package%20%3E%20name 1",
                "co_changes rift://symbol/toml/Cargo.toml#package%20%3E%20version 1",
            ]
        );
        assert!(history.is_valid_for(&history.symbol));
        let absent = rift_protocol::read::SymbolAddress::parse("rift://symbol/rust/beacon#absent")
            .expect("canonical symbol FQDN");
        assert!(
            read_timeline(&service, absent)?.is_none(),
            "a symbol no declaration binds reads no timeline"
        );
        Ok(())
    }

    #[test]
    fn a_stored_history_answers_commit_and_co_change_edges() -> TestResult {
        let (directory, service) = shared_path_fixture()?;
        let folder = tempfile::tempdir()?;
        let history = HistoryConfiguration::default();
        let store = filled_store(directory.path(), folder.path(), &history)?;
        let (stored, _) = stored(&store, HistoryStrategy::Everything);
        service.attach_history_store(&stored);
        let matched = service.index().symbols("beacon_one")?[0];
        let Some(history) = read_timeline(&service, timeline_identity(&service, matched)?)? else {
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

    /// The store of [`shared_path_fixture`] whose newest commit could not be analyzed, with
    /// that commit's id.
    fn store_with_an_unanalyzed_head(
        root: &Path,
        folder: &Path,
        lasting: bool,
    ) -> TestResult<(rift_history_store::HistoryStore, String)> {
        let store = filled_store(root, folder, &HistoryConfiguration::default())?;
        let repository = Repository::open(root)?;
        let head = repository.resolve("HEAD")?.commit_id();
        let parent = repository.resolve("HEAD~1")?.commit_id();
        let mut filler = store.filler()?.ok_or("no other filler runs")?;
        filler.trim(&std::iter::once(parent.clone()).collect())?;
        filler.write_unanalyzed(&[rift_history_store::UnanalyzedCommit {
            id: head.clone(),
            base: Some(parent),
            boundary: false,
            failure: rift_history_store::AnalysisFailure {
                reason: "an object is missing".to_owned(),
                lasting,
            },
            facts: None,
        }])?;
        drop(filler);
        Ok((store, head))
    }

    /// A read of the current tree goes on past a commit that could not be analyzed, and asks
    /// for no fill: the store has tried the commit.
    #[test]
    fn a_timeline_goes_on_past_an_unanalyzed_commit() -> TestResult {
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let (directory, service) = shared_path_fixture()?;
        let root = directory.path();
        let folder = tempfile::tempdir()?;
        let (store, _head) = store_with_an_unanalyzed_head(root, folder.path(), false)?;
        let (stored, lagged) = stored(&store, HistoryStrategy::Everything);
        stored.progress().record_plan(2, 0);

        assert!(stored.ready(root)?, "every selected commit was tried");
        let history = HistoryConfiguration::default();
        let timeline = stored_timeline(root, &service, &history, &stored, "beacon_one")?;

        let commits: Vec<_> = edge_rows(&timeline)
            .into_iter()
            .filter(|row| !row.starts_with("co_changes"))
            .collect();
        assert_eq!(commits, ["introduced_in lib.rs"]);
        assert_eq!(lagged.load(Ordering::SeqCst), 0);
        assert_operator_warning(&mut drain, "history.read");
        Ok(())
    }

    #[test]
    fn a_history_read_at_an_unanalyzed_commit_names_the_reason() -> TestResult {
        let (directory, _service) = shared_path_fixture()?;
        let root = directory.path();
        for (lasting, tried_again) in [(true, false), (false, true)] {
            let folder = tempfile::tempdir()?;
            let (store, head) = store_with_an_unanalyzed_head(root, folder.path(), lasting)?;
            let (stored, _) = stored(&store, HistoryStrategy::Everything);

            let refused = SymbolTimelines::open(
                root,
                Some(&RevisionId(head.clone())),
                &HistoryConfiguration::default(),
                Some(&stored),
            )
            .err()
            .ok_or("the commit has no comparison")?;

            assert_eq!(
                refused.slug(),
                errors::server::read_history_unanalyzed::SLUG
            );
            let detail = refused.detail();
            assert!(detail.contains(&head), "{detail}");
            assert!(detail.contains("an object is missing"), "{detail}");
            assert_eq!(detail.contains("tries this commit again"), tried_again);
        }
        Ok(())
    }

    /// A history read at a commit outside the kept ones is refused with the setting that
    /// leaves it out; at the kept commit it answers, and while the fill runs it names that.
    #[test]
    fn a_history_read_at_a_commit_outside_the_kept_history_names_the_setting() -> TestResult {
        let (directory, _service) = shared_path_fixture()?;
        let root = directory.path();
        let folder = tempfile::tempdir()?;
        let history = HistoryConfiguration {
            max_revisions: 1,
            ..HistoryConfiguration::default()
        };
        let store = filled_store(root, folder.path(), &history)?;
        let (stored, _) = stored(&store, HistoryStrategy::Everything);
        let open = |revision: &str| {
            let revision = RevisionId(revision.to_owned());
            SymbolTimelines::open(root, Some(&revision), &history, Some(&stored))
                .map(|_| ())
                .map_err(|error| (error.slug(), error.detail()))
        };

        stored.progress().record_plan(1, 1);
        let filling = open("HEAD~1").expect_err("the fill has not ended");
        assert_eq!(
            filling.0,
            errors::server::read_unavailable::SLUG,
            "{filling:?}"
        );

        stored.progress().record_plan(1, 0);
        assert_eq!(open("HEAD"), Ok(()));
        let refused = open("HEAD~1").expect_err("one commit is kept");
        assert_eq!(
            refused.0,
            errors::server::read_history_outside_selection::SLUG
        );
        let older = Repository::open(root)?.resolve("HEAD~1")?.commit_id();
        assert!(refused.1.contains(&older), "{refused:?}");
        assert!(
            refused.1.contains("`providers.history.max_revisions` = 1"),
            "{refused:?}"
        );
        Ok(())
    }

    /// A commit written after the read first looked for it, by the fill that then ended, is
    /// not refused as one the store does not keep.
    #[test]
    fn a_commit_written_while_a_read_looks_for_it_is_not_refused() -> TestResult {
        let (directory, _service) = shared_path_fixture()?;
        let root = directory.path();
        let folder = tempfile::tempdir()?;
        let history = HistoryConfiguration::default();
        let head = Repository::open(root)?.resolve("HEAD")?.commit_id();
        let location = rift_history_store::StoreLocation::new(folder.path(), "aa");
        let store = rift_history_store::HistoryStore::open(&location)?;
        let reads = store.reader().connect()?;
        let refused = refuse_unkept(&reads, &head, &history).expect_err("nothing is written");
        assert_eq!(
            refused.slug(),
            errors::server::read_history_outside_selection::SLUG
        );

        let _filled = filled_store(root, folder.path(), &history)?;

        refuse_unkept(&reads, &head, &history)?;
        Ok(())
    }

    #[test]
    fn a_graph_history_refuses_while_the_store_lacks_the_served_commit() -> TestResult {
        use rift_search::sparql::{GraphDataset, GraphLimits, QueryCancellation, SymbolSelection};

        let (directory, service) = shared_path_fixture()?;
        let folder = tempfile::tempdir()?;
        let store = filled_store(
            directory.path(),
            folder.path(),
            &HistoryConfiguration::default(),
        )?;
        let (stored, _) = stored(&store, HistoryStrategy::Everything);
        stored.progress().record_plan(2, 0);
        service.attach_history_store(&stored);
        let id = timeline_identity(&service, service.index().symbols("beacon_one")?[0])?;
        let input = service.local_search_view_input()?;
        let project = || {
            input.project_history(
                &service,
                SymbolSelection::Identified(id.as_str()),
                &mut GraphDataset::builder(GraphLimits::default()),
                &QueryCancellation::new(),
                std::time::Instant::now() + std::time::Duration::from_secs(60),
            )
        };
        project()?;

        fs::write(
            directory.path().join("lib.rs"),
            "pub fn beacon_one() { let _grown = 3; }\npub fn beacon_two() {}\n",
        )?;
        rift_history::fixture::commit_all(directory.path(), "grow one again");
        let refused = project().expect_err("the store does not hold the new commit");
        assert_eq!(refused.slug(), errors::server::read_unavailable::SLUG);
        Ok(())
    }

    /// Beside a file that failed analysis, an address without a declaration has an empty
    /// history, and a declared symbol keeps its own.
    #[test]
    fn a_graph_history_beside_a_broken_file_answers_a_missing_symbol_with_no_rows() -> TestResult {
        use rift_search::sparql::{GraphDataset, GraphLimits, QueryCancellation, SymbolSelection};

        let (directory, _service) = shared_path_fixture()?;
        let root = directory.path();
        fs::create_dir(root.join("stray"))?;
        fs::write(root.join("stray/broken.rs"), "pub fn broken( {}\n")?;
        fs::write(
            root.join("broken.ts"),
            "export const Broken = { value: (globalThis as any)?.value ?? }\n",
        )?;
        let service = current(root)?;
        let folder = tempfile::tempdir()?;
        let store = filled_store(root, folder.path(), &HistoryConfiguration::default())?;
        let (stored, _) = stored(&store, HistoryStrategy::Everything);
        stored.progress().record_plan(2, 0);
        service.attach_history_store(&stored);
        let id = timeline_identity(&service, service.index().symbols("beacon_one")?[0])?;
        let absent = id.as_str().replace("beacon_one", "beacon_none");
        let input = service.local_search_view_input()?;
        let triples = |address: &str| -> TestResult<usize> {
            let mut dataset = GraphDataset::builder(GraphLimits::default());
            input.project_history(
                &service,
                SymbolSelection::Identified(address),
                &mut dataset,
                &QueryCancellation::new(),
                std::time::Instant::now() + std::time::Duration::from_secs(60),
            )?;
            Ok(dataset.build().triple_count())
        };

        let names =
            std::collections::BTreeSet::from(["beacon_one".to_owned(), "Broken".to_owned()]);
        for selection in [
            SymbolSelection::All,
            SymbolSelection::Named("beacon_one"),
            SymbolSelection::Named("Broken"),
            SymbolSelection::AnyNamed(&names),
        ] {
            let mut dataset = GraphDataset::builder(GraphLimits::default());
            input.project_history(
                &service,
                selection,
                &mut dataset,
                &QueryCancellation::new(),
                std::time::Instant::now() + std::time::Duration::from_secs(60),
            )?;
            assert!(dataset.build().triple_count() > 0);
        }

        assert!(triples(id.as_str())? > 0);
        assert_eq!(triples(&absent)?, 0);
        Ok(())
    }

    #[test]
    fn a_stored_timeline_reaches_the_first_commit() -> TestResult {
        let (directory, service) = shared_path_fixture()?;
        let folder = tempfile::tempdir()?;
        let history = HistoryConfiguration {
            ..HistoryConfiguration::default()
        };
        let store = filled_store(directory.path(), folder.path(), &history)?;
        let (stored, _) = stored(&store, HistoryStrategy::Everything);

        let timeline =
            stored_timeline(directory.path(), &service, &history, &stored, "beacon_one")?;

        assert_eq!(edge_rows(&timeline)[0], "changed_in lib.rs");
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
                "co_changes rift://symbol/toml/Cargo.toml#lib 2",
                "co_changes rift://symbol/toml/Cargo.toml#lib%20%3E%20path 2",
                "co_changes rift://symbol/toml/Cargo.toml#package 1",
                "co_changes rift://symbol/toml/Cargo.toml#package%20%3E%20name 1",
                "co_changes rift://symbol/toml/Cargo.toml#package%20%3E%20version 1",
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

    const TASK: &str =
        "pub struct Task {\n    pub id: u8,\n}\n\nimpl Task {\n    pub fn run(&self) {}\n}\n";
    const CHANGED_TASK: &str = "pub struct Task {\n    pub id: u16,\n}\n\nimpl Task {\n    pub fn run(&self) {\n        let _grown = 1;\n    }\n}\n";

    const TASK_ADDRESS: &str = "rift://symbol/rust/beacon/board#Task";

    /// The symbols the log names for a commit that leaves their origin unknown.
    fn unknown_origins(drain: &mut rift_tracing::LogDrain) -> TestResult<BTreeSet<String>> {
        let mut symbols = BTreeSet::new();
        for record in drain.queued_records() {
            if record.message().contains("its origin is unknown") {
                let fields: serde_json::Value = serde_json::from_str(record.fields())?;
                assert!(fields["commit"].is_string(), "{fields}");
                symbols.insert(fields["symbol"].as_str().unwrap_or_default().to_owned());
            }
        }
        Ok(symbols)
    }

    /// The commit edges of the type `Task` once one commit wrote the files `before` and the
    /// next one replaced them by the files `after`, beside the crate root `library`.
    fn moved_task(
        library: &str,
        before: &[(&str, &str)],
        after: &[(&str, &str)],
    ) -> TestResult<Vec<String>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let write = |files: &[(&str, &str)]| -> TestResult {
            for (path, text) in files {
                let path = root.join(path);
                fs::create_dir_all(path.parent().unwrap_or(root))?;
                fs::write(path, text)?;
            }
            Ok(())
        };
        rift_history::fixture::init(root);
        write(&[
            (
                "Cargo.toml",
                "[package]\nname = \"beacon\"\nversion = \"1.0.0\"\nedition = \"2021\"\n\
                 [lib]\npath = \"lib.rs\"\n",
            ),
            ("lib.rs", library),
        ])?;
        write(before)?;
        rift_history::fixture::commit_all(root, "introduce");
        for (path, _) in before {
            fs::remove_file(root.join(path))?;
        }
        write(after)?;
        rift_history::fixture::commit_all(root, "move");
        let service = current(root)?;
        let folder = tempfile::tempdir()?;
        let history = HistoryConfiguration::default();
        let store = filled_store(root, folder.path(), &history)?;
        let (stored, _) = stored(&store, HistoryStrategy::Everything);
        let timeline = stored_timeline(root, &service, &history, &stored, "Task")?;
        Ok(edge_rows(&timeline)
            .into_iter()
            .filter(|row| !row.starts_with("co_changes"))
            .collect())
    }

    /// A type stays the same type when its file moves and several of its parts change in the
    /// same commit, also when the commit adds a part or takes one away, or adds one in front of
    /// parts it leaves as they are.
    #[test]
    fn a_stored_timeline_follows_a_type_whose_parts_change_as_its_file_moves() -> TestResult {
        let second = "\nimpl Clone for Task {\n    fn clone(&self) -> Self {\n        Task { id: self.id }\n    }\n}\n";
        let changed_second = second.replace("Task { id: self.id }", "Self { id: self.id }");
        let two = format!("{TASK}{second}");
        let changed_two = format!("{CHANGED_TASK}{changed_second}");
        let first_new = format!("{second}\n{TASK}");
        for (case, before, after) in [
            ("one implementation", TASK, CHANGED_TASK),
            ("two implementations", two.as_str(), changed_two.as_str()),
            ("a second one is new", TASK, changed_two.as_str()),
            ("the second one is gone", two.as_str(), CHANGED_TASK),
            ("a new one stands first", TASK, first_new.as_str()),
        ] {
            let edges = moved_task(
                "pub mod board;\n",
                &[("board.rs", before)],
                &[("board/mod.rs", after)],
            )?;
            assert_eq!(
                edges,
                [
                    "renamed_from board/mod.rs from board.rs",
                    "introduced_in board.rs"
                ],
                "{case}"
            );
        }
        Ok(())
    }

    /// A type that moves to another module has another address there. The part that moved as it
    /// was names the origin of the type, though the part in front of it changed.
    #[test]
    fn a_stored_timeline_follows_a_type_into_another_module_by_its_unchanged_part() -> TestResult {
        let edges = moved_task(
            "pub mod board;\n",
            &[("board.rs", "pub struct Task;\n\nimpl Task {}\n")],
            &[
                ("lib.rs", "pub mod desk;\n"),
                ("desk.rs", "pub struct Task {}\n\nimpl Task {}\n"),
            ],
        )?;
        assert_eq!(
            edges,
            [
                "renamed_from desk.rs from board.rs",
                "introduced_in board.rs"
            ]
        );
        Ok(())
    }

    /// A type first written in the commit that moves another file is introduced there.
    #[test]
    fn a_stored_timeline_introduces_a_new_type_beside_a_moved_file() -> TestResult {
        const OTHER: &str = "pub struct Other {\n    pub id: u8,\n}\n\nimpl Other {}\n";
        let changed = format!("{}\n{TASK}", OTHER.replace("u8", "u16"));
        let edges = moved_task(
            "pub mod board;\n",
            &[("board.rs", OTHER)],
            &[("board/mod.rs", changed.as_str())],
        )?;
        assert_eq!(edges, ["introduced_in board/mod.rs"]);
        Ok(())
    }

    /// Two files move that both hold a part of one type, and both parts change: nothing tells
    /// which part went where, so the log names the commit and the timeline states no origin.
    #[test]
    fn a_stored_timeline_states_no_origin_for_parts_moved_between_several_files() -> TestResult {
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let edges = moved_task(
            "pub mod board;\npub mod jobs;\n",
            &[
                ("board.rs", "pub struct Task;\n"),
                ("jobs.rs", "impl crate::board::Task {}\n"),
            ],
            &[
                ("board/mod.rs", "pub struct Task {}\n"),
                ("jobs/mod.rs", "impl crate::board::Task { }\n"),
            ],
        )?;
        assert!(edges.is_empty(), "{edges:?}");
        assert_eq!(
            unknown_origins(&mut drain)?,
            BTreeSet::from([TASK_ADDRESS.to_owned()])
        );
        Ok(())
    }

    /// The parts of a type that move into a file which held it already leave its history there:
    /// the type was introduced in that file, not in the one the parts came from.
    #[test]
    fn a_stored_timeline_stays_in_the_file_that_parts_of_its_type_join() -> TestResult {
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let edges = moved_task(
            "pub mod board;\npub mod jobs;\n",
            &[
                ("board.rs", "pub struct Task;\n"),
                ("jobs.rs", "impl crate::board::Task {}\n"),
            ],
            &[
                (
                    "board.rs",
                    "pub struct Task;\n\nimpl Task {}\n\nimpl Clone for Task {}\n",
                ),
                ("jobs.rs", "pub fn other() {}\n"),
            ],
        )?;
        assert_eq!(edges, ["introduced_in board.rs"]);
        assert_eq!(
            unknown_origins(&mut drain)?,
            BTreeSet::from([TASK_ADDRESS.to_owned()])
        );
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
                "co_changes rift://symbol/rust/beacon#stays 2",
                "co_changes rift://symbol/toml/Cargo.toml#lib 2",
                "co_changes rift://symbol/toml/Cargo.toml#lib%20%3E%20path 2",
                "co_changes rift://symbol/rust/beacon#arrived 1",
                "co_changes rift://symbol/toml/Cargo.toml#package 1",
                "co_changes rift://symbol/toml/Cargo.toml#package%20%3E%20name 1",
                "co_changes rift://symbol/toml/Cargo.toml#package%20%3E%20version 1",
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
        let pending = selective
            .require_ready(&selective.connect()?, unversioned.path())
            .expect_err("one selected commit is pending");
        assert_eq!(pending.slug(), errors::server::read_unavailable::SLUG);
        let refused = everything.ready(unversioned.path());
        selective.progress().record_written(1);
        assert!(selective.ready(unversioned.path())?);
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
        let partner = timeline_identity(&service, service.index().symbols("beacon_two")?[0])?;
        assert!(
            timeline.edges.iter().any(|edge| matches!(edge,
            HistoryEdge::CoChanges { symbol, commits: 2 } if symbol == &partner)),
            "{timeline:?}"
        );
        assert!(timeline.is_valid_for(&timeline.symbol));
        Ok(())
    }
}
