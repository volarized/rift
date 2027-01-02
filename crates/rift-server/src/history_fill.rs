//! Commit selection and shared contribution comparisons for the history store.
//!
//! A plan selects the commits still owed by the configured history strategy.
//! Each analysis resolves its two committed states and writes the comparison
//! consumed by local change reads, including captured owners and bindings.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rift_core::{LanguageFileSelections, SourceVisibility, TextFileInclusion};
use rift_error::errors;
use rift_history::{Repository, ResolvedRevision};
use rift_history_store::{AnalysisFailure, CommitRecord, HeldCommit, UnanalyzedCommit};
use rift_index::WorkspaceIndexLimits;
use rift_protocol::configuration::{HistoryConfiguration, HistoryStrategy};
use rift_protocol::read::CommitAuthor;

use crate::read::RiftError;

/// The characters that open a wildcard in a tag pattern: the literal text a
/// release selection strips ends before the first of them.
const WILDCARD_OPENERS: [char; 4] = ['*', '?', '[', '{'];

/// Every project and profile in this process shares one commit analysis.
static ANALYSIS_TURN: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

/// Exclusive access to the process's commit analyzer. Wait for this before
/// scheduling a pool job so a second worktree never blocks a worker needed by
/// the first one's parallel comparison.
pub struct AnalysisTurn {
    _permit: tokio::sync::SemaphorePermit<'static>,
}

impl AnalysisTurn {
    /// Waits without occupying a worker. Returns no turn if the queue closes.
    pub async fn acquire() -> Option<Self> {
        ANALYSIS_TURN
            .acquire()
            .await
            .ok()
            .map(|permit| Self { _permit: permit })
    }
}

/// One commit a fill still owes the store: the commit, the commit it is
/// compared with, whether history past it is out of the store's reach, and why its last
/// analysis failed, when a fill tries it again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingCommit {
    revision: ResolvedRevision,
    base: Option<ResolvedRevision>,
    boundary: bool,
    failure: Option<AnalysisFailure>,
}

impl PendingCommit {
    /// The commit to analyze.
    #[must_use]
    pub const fn revision(&self) -> &ResolvedRevision {
        &self.revision
    }

    /// Why the last analysis of the commit failed, as the store holds it.
    #[must_use]
    pub const fn failure(&self) -> Option<&AnalysisFailure> {
        self.failure.as_ref()
    }

    /// What the store holds for this commit once it is analyzed.
    fn held(&self) -> HeldCommit {
        HeldCommit {
            base: self.base.as_ref().map(ResolvedRevision::commit_id),
            boundary: self.boundary,
            failure: None,
        }
    }

    /// Whether `held` settles this commit: analyzed against the same base, or failed for a
    /// reason that lasts. A failure that can pass keeps the commit pending, and its reason
    /// with it.
    fn settled_by(&mut self, held: Option<&HeldCommit>) -> bool {
        let expected = self.held();
        let Some(held) =
            held.filter(|held| (&held.base, held.boundary) == (&expected.base, expected.boundary))
        else {
            return false;
        };
        self.failure.clone_from(&held.failure);
        held.failure.as_ref().is_none_or(|failure| failure.lasting)
    }
}

/// A tag a release selection matched and left out: its name holds no
/// version once the pattern's literal text is stripped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnversionedTag {
    /// The tag's short name.
    pub name: String,
    /// The rest of the name the version parse refused.
    pub remainder: String,
}

/// What one fill owes the store.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FillPlan {
    keep: BTreeSet<String>,
    pending: Vec<PendingCommit>,
    left_failed: usize,
    needs_trim: bool,
    unversioned: Vec<UnversionedTag>,
    releases_past_bound: usize,
    release_targets: Option<Vec<rift_history::TagTarget>>,
}

impl FillPlan {
    pub(crate) fn release_targets(&self) -> Option<&[rift_history::TagTarget]> {
        self.release_targets.as_deref()
    }

    /// Every commit the strategy selects: the store keeps these and deletes
    /// the rest.
    #[must_use]
    pub const fn keep(&self) -> &BTreeSet<String> {
        &self.keep
    }

    /// The selected commits the store lacks, or holds compared with another
    /// commit, newest first. The commits whose last analysis failed for a reason that can
    /// pass follow them, newest first too: trying one again holds up no other commit.
    #[must_use]
    pub fn pending(&self) -> &[PendingCommit] {
        &self.pending
    }

    /// The pending commits no fill has tried yet, which the first ones are. A read waits for
    /// these alone.
    #[must_use]
    pub fn owed(&self) -> usize {
        self.pending
            .iter()
            .filter(|pending| pending.failure.is_none())
            .count()
    }

    /// Leaves failed commits for a later round unless their retry was interrupted.
    pub fn retain_retries(&mut self, retry: impl Fn(&PendingCommit) -> bool) {
        let before = self.pending.len();
        self.pending
            .retain(|pending| pending.failure.is_none() || retry(pending));
        self.left_failed += before - self.pending.len();
    }

    /// How many failed commits [`Self::retain_retries`] left for later.
    #[must_use]
    pub const fn left_failed(&self) -> usize {
        self.left_failed
    }

    /// Whether the store holds a commit outside the selected window.
    #[must_use]
    pub const fn needs_trim(&self) -> bool {
        self.needs_trim
    }

    /// The tags a release pattern matched whose names hold no version.
    #[must_use]
    pub fn unversioned(&self) -> &[UnversionedTag] {
        &self.unversioned
    }

    /// Releases the patterns selected past `max_revisions`, which the store
    /// does not hold.
    #[must_use]
    pub const fn releases_past_bound(&self) -> usize {
        self.releases_past_bound
    }

    /// Selects each commit of `window` the plan does not hold yet.
    fn include(&mut self, window: Vec<rift_history::WindowCommit>) {
        for commit in window {
            if self.keep.insert(commit.revision().commit_id()) {
                self.pending.push(PendingCommit {
                    revision: commit.revision().clone(),
                    base: commit.parent().cloned(),
                    boundary: commit.is_boundary(),
                    failure: None,
                });
            }
        }
    }
}

/// One analyzed commit: the rows it writes, and the bytes its analysis
/// parsed, which bound the batch it joins.
#[derive(Clone, Debug, PartialEq)]
pub struct AnalyzedCommit {
    record: CommitRecord,
    parsed_bytes: u64,
}

impl AnalyzedCommit {
    /// The rows the commit writes.
    #[must_use]
    pub const fn record(&self) -> &CommitRecord {
        &self.record
    }

    /// Consumes the analysis into the rows it writes.
    #[must_use]
    pub fn into_record(self) -> CommitRecord {
        self.record
    }

    /// The bytes both sides of the commit's changed paths parsed.
    #[must_use]
    pub const fn parsed_bytes(&self) -> u64 {
        self.parsed_bytes
    }
}

/// The tag patterns a `selective` strategy names, compiled once.
#[derive(Debug)]
pub(crate) struct ReleasePatterns {
    patterns: Vec<(String, globset::GlobMatcher)>,
}

impl ReleasePatterns {
    pub(crate) fn matches(&self, tag: &str) -> bool {
        self.patterns
            .iter()
            .any(|(_, matcher)| matcher.is_match(tag))
    }

    /// Compiles each pattern.
    fn compile(patterns: &[String]) -> Result<Self, RiftError> {
        let compiled = patterns
            .iter()
            .map(|pattern| {
                release_matcher(pattern)
                    .map(|matcher| (pattern.clone(), matcher))
                    .map_err(|error| {
                        errors::server::read_invalid()
                            .field("providers.history.releases")
                            .violation(format!("{pattern} is no tag pattern: {error}"))
                            .error()
                    })
            })
            .collect::<Result<_, _>>()?;
        Ok(Self { patterns: compiled })
    }

    /// The version `tag` spells under the first pattern it matches; `None`
    /// when it matches none. A matched tag whose remainder holds no version
    /// answers the remainder the parse refused.
    fn version(&self, tag: &str) -> Option<Result<semver::Version, String>> {
        let (pattern, _) = self
            .patterns
            .iter()
            .find(|(_, matcher)| matcher.is_match(tag))?;
        Some(release_version(tag, pattern))
    }
}

/// Compiles one release pattern into the matcher a `selective` fill tests tag
/// names against. Acceptance of `rift.toml` compiles every pattern through it
/// too, so a fill never meets a pattern it cannot compile.
///
/// # Errors
///
/// Returns globset's refusal when `pattern` is no glob, such as the unclosed
/// class `v[1`.
pub(crate) fn release_matcher(pattern: &str) -> Result<globset::GlobMatcher, globset::Error> {
    globset::Glob::new(pattern).map(|glob| glob.compile_matcher())
}

/// The version one tag name spells under the pattern that matched it: the
/// pattern's literal text up to its first digit or wildcard is stripped from
/// the name, and the rest parses as a semantic version. `1.*` leaves
/// `1.80.0` whole, `v0.0.*` strips `v`, and `tokio-*-alpha*` strips
/// `tokio-`.
///
/// # Errors
///
/// Returns the remainder when it is no semantic version, such as the
/// two-part `0.10`.
pub fn release_version(tag: &str, pattern: &str) -> Result<semver::Version, String> {
    let literal_end = pattern.find(WILDCARD_OPENERS).unwrap_or(pattern.len());
    let literal = &pattern[..literal_end];
    let prefix_end = literal
        .find(|character: char| character.is_ascii_digit())
        .unwrap_or(literal.len());
    let prefix = &literal[..prefix_end];
    let remainder = tag.strip_prefix(prefix).unwrap_or(tag);
    semver::Version::parse(remainder).map_err(|_| remainder.to_owned())
}

/// The workspace policy one fill analyzes commits under, with the
/// repository it reads them from.
///
/// A repository handle is not `Send`, so each plan and each analysis opens
/// the repository again - about a millisecond beside the parses one commit
/// runs - and the analysis itself moves between the blocking threads a fill
/// runs on.
#[derive(Debug)]
pub struct HistoryAnalysis {
    root: PathBuf,
    common_directory: PathBuf,
    visibility: SourceVisibility,
    inclusion: TextFileInclusion,
    languages: LanguageFileSelections,
    limits: WorkspaceIndexLimits,
    cache: rift_index::WorkspaceContentCache,
    visible: rift_index::RevisionPaths,
    language: rift_index::WorkspaceLanguagePolicy,
    strategy: HistoryStrategy,
    revisions_max: usize,
    /// Commits one plan selects in total, across the default branch and every live
    /// worktree; unbounded unless [`Self::with_selection_bound`] sets it.
    selected_max: usize,
    releases: Option<Arc<ReleasePatterns>>,
}

impl HistoryAnalysis {
    pub(crate) fn release_patterns(&self) -> Option<Arc<ReleasePatterns>> {
        self.releases.clone()
    }

    /// Releases the Git object bytes kept between commit comparisons.
    pub fn clear_objects(&self) {
        self.cache.clear_objects();
    }

    /// Opens the repository that versions `root` and compiles the policy one
    /// fill analyzes under: the `[source]` visibility, the language entries,
    /// the syntax bounds, and the `[providers.history]` strategy.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when no repository versions `root`, a
    /// `[source]` or language pattern does not compile, or a release
    /// pattern is no tag pattern.
    pub fn open(
        root: &Path,
        history: &HistoryConfiguration,
        (visibility, text_inclusion, languages): (
            &SourceVisibility,
            &TextFileInclusion,
            &LanguageFileSelections,
        ),
        limits: WorkspaceIndexLimits,
    ) -> Result<Self, RiftError> {
        let repository = Repository::open(root)?;
        repository.require_history()?;

        let releases = match history.strategy {
            HistoryStrategy::Everything => None,
            HistoryStrategy::Selective => {
                Some(Arc::new(ReleasePatterns::compile(&history.releases)?))
            }
        };
        Ok(Self {
            root: repository.root().to_path_buf(),
            common_directory: repository.common_directory().to_path_buf(),
            visibility: visibility.clone(),
            inclusion: text_inclusion.clone(),
            languages: languages.clone(),
            limits,
            cache: rift_index::WorkspaceContentCache::for_history(limits),
            visible: rift_index::RevisionPaths::build(repository.root(), visibility)?,
            language: rift_index::WorkspaceLanguagePolicy::build(
                repository.root(),
                languages,
                text_inclusion,
            )?,
            strategy: history.strategy,
            revisions_max: usize::try_from(history.max_revisions).unwrap_or(usize::MAX),
            selected_max: usize::MAX,
            releases,
        })
    }

    /// The same analysis whose plan selects at most `revisions` commits in total, in place
    /// of the configured `max_revisions`: the first ones in selection order, the default
    /// branch's newest first, then each live worktree's changes. The store keeps only those.
    #[must_use]
    pub fn with_selection_bound(mut self, revisions: u64) -> Self {
        let revisions = usize::try_from(revisions).unwrap_or(usize::MAX);
        self.revisions_max = revisions;
        self.selected_max = revisions;
        self
    }

    /// The common git directory the history store of this repository lives
    /// in.
    #[must_use]
    pub fn common_directory(&self) -> PathBuf {
        self.common_directory.clone()
    }

    /// The repository, opened for one plan or one analysis.
    fn repository(&self) -> Result<Repository, RiftError> {
        Repository::open(&self.root)
    }

    /// What the store owes the strategy, given what it `held`.
    ///
    /// Under `everything` the store keeps the default branch's newest `max_revisions`
    /// first-parent commits, each live worktree's newest commits outside the default branch
    /// up to the same bound, and each live worktree's checked-out commit. Under `selective`
    /// it keeps the newest `max_revisions` releases in version order.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the repository cannot be read.
    pub fn plan(&self, held: &HashMap<String, HeldCommit>) -> Result<FillPlan, RiftError> {
        let selected = match (&self.strategy, &self.releases) {
            (HistoryStrategy::Selective, Some(releases)) => self.selected_releases(releases)?,
            _ => self.default_branch_window()?,
        };
        let mut plan = selected;
        if plan.pending.len() > self.selected_max {
            plan.pending.truncate(self.selected_max);
            plan.keep = plan
                .pending
                .iter()
                .map(|pending| pending.revision.commit_id())
                .collect();
        }
        plan.needs_trim = held.keys().any(|id| !plan.keep.contains(id));
        plan.pending
            .retain_mut(|pending| !pending.settled_by(held.get(&pending.revision.commit_id())));
        plan.pending
            .sort_by_key(|pending| pending.failure.is_some());
        Ok(plan)
    }

    /// The default branch window first, followed by each live worktree's changes.
    ///
    /// A history read waits until the store holds its checkout's `HEAD`, so a live worktree's
    /// checked-out commit stays selected when the default branch reaches it past the window.
    fn default_branch_window(&self) -> Result<FillPlan, RiftError> {
        let repository = self.repository()?;
        let default = repository.default_branch_head()?;
        let mut plan = FillPlan::default();
        if let Some(default) = &default {
            plan.include(repository.first_parent_window(default, self.revisions_max)?);
        }
        for head in repository.live_heads()? {
            plan.include(match &default {
                Some(default) => repository.worktree_changes(&head, default, self.revisions_max)?,
                None => repository.first_parent_window(&head, self.revisions_max)?,
            });
            if !plan.keep.contains(&head.commit_id()) {
                plan.include(repository.first_parent_window(&head, 1)?);
            }
        }
        Ok(plan)
    }

    /// The newest `max_revisions` releases `releases` selects, each compared
    /// with the one before it in version order, the oldest with nothing.
    fn selected_releases(&self, releases: &ReleasePatterns) -> Result<FillPlan, RiftError> {
        let (tagged, targets) = self
            .repository()?
            .tagged_commits_and_targets(|tag| releases.matches(tag))?;
        let mut plan = FillPlan {
            release_targets: Some(targets),
            ..FillPlan::default()
        };
        let mut versioned: Vec<(semver::Version, String, ResolvedRevision)> = Vec::new();
        for tag in tagged {
            match releases.version(tag.name()) {
                None => {}
                Some(Ok(version)) => {
                    versioned.push((version, tag.name().to_owned(), tag.revision().clone()));
                }
                Some(Err(remainder)) => plan.unversioned.push(UnversionedTag {
                    name: tag.name().to_owned(),
                    remainder,
                }),
            }
        }
        versioned.sort_by(|left, right| (&left.0, &left.1).cmp(&(&right.0, &right.1)));
        let mut seen: HashSet<String> = HashSet::new();
        versioned.retain(|(_, _, revision)| seen.insert(revision.commit_id()));
        plan.releases_past_bound = versioned.len().saturating_sub(self.revisions_max);
        let kept = &versioned[plan.releases_past_bound..];
        let mut base: Option<&ResolvedRevision> = None;
        for (_, _, revision) in kept {
            plan.keep.insert(revision.commit_id());
            plan.pending.push(PendingCommit {
                revision: revision.clone(),
                base: base.cloned(),
                boundary: base.is_none(),
                failure: None,
            });
            base = Some(revision);
        }
        plan.pending.reverse();
        Ok(plan)
    }

    /// Analyzes one pending commit into the rows it writes. `cancelled` is
    /// asked before and after the comparison and by the workers reading, parsing
    /// and indexing each side. Cancellation publishes no record.
    ///
    /// A history boundary records its commit facts without inventing prior evidence.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the repository cannot be read.
    pub fn analyze(
        &self,
        pending: &PendingCommit,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Option<AnalyzedCommit>, RiftError> {
        self.analyze_after_wait(pending, cancelled, || {})
    }

    /// Analyzes one commit, calling `started` once the process can start its analysis.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the repository cannot be read.
    pub fn analyze_after_wait(
        &self,
        pending: &PendingCommit,
        cancelled: &(dyn Fn() -> bool + Sync),
        started: impl FnOnce(),
    ) -> Result<Option<AnalyzedCommit>, RiftError> {
        let permit = loop {
            if let Ok(turn) = ANALYSIS_TURN.try_acquire() {
                break turn;
            }
            if cancelled() {
                return Ok(None);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        started();
        self.analyze_on_turn(
            &mut AnalysisTurn { _permit: permit },
            pending,
            &|_, _| Ok(()),
            cancelled,
        )
    }

    /// Analyzes one commit after the caller has reserved the analyzer.
    ///
    /// # Errors
    ///
    /// Returns a storage error when the repository cannot be read.
    pub fn analyze_on_turn(
        &self,
        _turn: &mut AnalysisTurn,
        pending: &PendingCommit,
        charge: &(dyn Fn(usize, usize) -> Result<(), RiftError> + Sync),
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Option<AnalyzedCommit>, RiftError> {
        if cancelled() {
            return Ok(None);
        }
        let repository = self.repository()?;
        let mut record = commit_record(&repository, pending)?;
        let compared_with_nothing = pending.base.is_none() && pending.boundary;
        if compared_with_nothing {
            return Ok(Some(AnalyzedCommit {
                record,
                parsed_bytes: 0,
            }));
        }
        if cancelled() {
            return Ok(None);
        }
        let Some(changed) = repository.changed_blobs_until(
            pending.base.as_ref(),
            &pending.revision,
            &|path| self.includes(path),
            cancelled,
        )?
        else {
            return Ok(None);
        };
        let compared = crate::change::committed_changes(
            &self.root,
            (pending.base.as_ref(), &pending.revision, changed.blobs()),
            self.limits,
            (&self.visibility, &self.inclusion, &self.languages),
            &self.cache,
            charge,
            cancelled,
        );
        let (contributions, complete, parsed_bytes) = match compared {
            Ok(compared) => compared,
            Err(error)
                if error.slug() == errors::index::workspace_cancelled::SLUG
                    || error.slug() == errors::server::read_cancelled::SLUG =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        if cancelled() {
            return Ok(None);
        }
        record.paths = changed_paths(&changed);
        record.complete = complete;
        record.contributions = contributions;
        Ok(Some(AnalyzedCommit {
            record,
            parsed_bytes,
        }))
    }

    /// What the store records for `pending`, whose analysis ended with `error`, or with a
    /// panic when that is absent. The commit's facts and changed paths come with it where
    /// Git still answers both, so a commit search finds the commit.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the repository cannot be opened: then the failure says
    /// nothing about this commit.
    pub fn unanalyzed(
        &self,
        pending: &PendingCommit,
        error: Option<&RiftError>,
    ) -> Result<UnanalyzedCommit, RiftError> {
        let repository = self.repository()?;
        let facts = commit_record(&repository, pending).and_then(|record| {
            let paths = changed_paths(&self.changed_blobs(&repository, pending)?);
            Ok(CommitRecord {
                paths,
                complete: false,
                ..record
            })
        });
        let HeldCommit { base, boundary, .. } = pending.held();
        Ok(UnanalyzedCommit {
            id: pending.revision.commit_id(),
            base,
            boundary,
            failure: AnalysisFailure {
                reason: error.map_or_else(|| "the analysis panicked".to_owned(), RiftError::detail),
                lasting: error.is_some_and(refuses_the_files),
            },
            facts: facts.ok(),
        })
    }

    /// The visible files `pending` changes against its base.
    fn changed_blobs(
        &self,
        repository: &Repository,
        pending: &PendingCommit,
    ) -> Result<rift_history::ChangedBlobs, RiftError> {
        repository.changed_blobs(pending.base.as_ref(), &pending.revision, &|path| {
            self.includes(path)
        })
    }

    fn includes(&self, path: &str) -> bool {
        self.visible.includes(path) && !self.language.excludes_lockfile(Path::new(path))
    }
}

/// The rows of `pending` before its comparison: the facts the commit itself names.
fn commit_record(
    repository: &Repository,
    pending: &PendingCommit,
) -> Result<CommitRecord, RiftError> {
    let facts = repository.commit_facts(&pending.revision)?;
    Ok(CommitRecord {
        id: pending.revision.commit_id(),
        base: pending.base.as_ref().map(ResolvedRevision::commit_id),
        boundary: pending.boundary,
        complete: true,
        author: CommitAuthor {
            name: facts.author_name().to_owned(),
            email: facts.author_email().to_owned(),
        },
        committed_at: facts.committed_at().to_owned(),
        time: facts.committed_seconds(),
        message: facts.message().to_owned(),
        paths: Vec::new(),
        contributions: Vec::new(),
    })
}

/// The path of each file `changed` names, in its order.
fn changed_paths(changed: &rift_history::ChangedBlobs) -> Vec<String> {
    changed
        .blobs()
        .iter()
        .map(|file| file.path().to_owned())
        .collect()
}

/// Whether `error`, or an error it wraps, refuses the files of a commit themselves: too
/// many, too large together, nested too deep, or named by an invalid path. Neither the
/// commit nor the limits one store is filled under change, so the refusal lasts. Every
/// other error can pass.
fn refuses_the_files(error: &RiftError) -> bool {
    use errors::index::{
        workspace_invalid_path, workspace_too_deep, workspace_too_many_files,
        workspace_workspace_too_large,
    };
    std::iter::successors(Some(error as &(dyn std::error::Error + 'static)), |error| {
        error.source()
    })
    .filter_map(|error| error.downcast_ref::<RiftError>())
    .any(|error| {
        matches!(
            error.slug(),
            workspace_invalid_path::SLUG
                | workspace_too_deep::SLUG
                | workspace_too_many_files::SLUG
                | workspace_workspace_too_large::SLUG
        )
    })
}

#[cfg(test)]
mod tests;
