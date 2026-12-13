//! Commit selection and shared contribution comparisons for the history store.
//!
//! A plan selects the commits still owed by the configured history strategy.
//! Each analysis resolves its two committed states and writes the comparison
//! consumed by local change reads, including captured owners and bindings.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use rift_core::{LanguageFileSelections, SourceVisibility, TextFileInclusion};
use rift_error::errors;
use rift_history::{Repository, ResolvedRevision};
use rift_history_store::{CommitRecord, HeldCommit};
use rift_index::WorkspaceIndexLimits;
use rift_protocol::configuration::{
    ConfigurationViolation, HISTORY_RELEASE_TAGS_DEFAULT, HISTORY_RELEASE_TAGS_MAX,
    HISTORY_REVISIONS_MAX, HISTORY_TREE_ENTRIES_DEFAULT, HISTORY_TREE_ENTRIES_MAX,
    HistoryConfiguration, HistoryStrategy,
};
use rift_protocol::read::CommitAuthor;

use crate::read::RiftError;

/// Default bound for tags one release selection reads.
pub const RELEASE_TAGS_MAX: usize = 65_536;
const _: () = assert!(RELEASE_TAGS_MAX as u64 == HISTORY_RELEASE_TAGS_DEFAULT);

/// The characters that open a wildcard in a tag pattern: the literal text a
/// release selection strips ends before the first of them.
const WILDCARD_OPENERS: [char; 4] = ['*', '?', '[', '{'];

/// One commit a fill still owes the store: the commit, the commit it is
/// compared with, and whether history past it is out of the store's reach.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingCommit {
    revision: ResolvedRevision,
    base: Option<ResolvedRevision>,
    boundary: bool,
}

impl PendingCommit {
    /// The commit to analyze.
    #[must_use]
    pub const fn revision(&self) -> &ResolvedRevision {
        &self.revision
    }

    /// What the store holds for this commit once it is analyzed.
    fn held(&self) -> HeldCommit {
        HeldCommit {
            base: self.base.as_ref().map(ResolvedRevision::commit_id),
            boundary: self.boundary,
        }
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
    needs_trim: bool,
    unversioned: Vec<UnversionedTag>,
    releases_past_bound: usize,
}

impl FillPlan {
    /// Every commit the strategy selects: the store keeps these and deletes
    /// the rest.
    #[must_use]
    pub const fn keep(&self) -> &BTreeSet<String> {
        &self.keep
    }

    /// The selected commits the store lacks, or holds compared with another
    /// commit, newest first.
    #[must_use]
    pub fn pending(&self) -> &[PendingCommit] {
        &self.pending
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
struct ReleasePatterns {
    patterns: Vec<(String, globset::GlobMatcher)>,
}

impl ReleasePatterns {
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
    releases: Option<ReleasePatterns>,
    tree_entries_max: usize,
    release_tags_max: usize,
}

impl HistoryAnalysis {
    /// Opens the repository that versions `root` and compiles the policy one
    /// fill analyzes under: the `[source]` visibility, the language entries,
    /// the syntax bounds, and the `[providers.history]` strategy.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when no repository versions `root`, a
    /// `[source]` or language pattern does not compile, or a release
    /// pattern is no tag pattern, or a collection bound is outside its accepted range.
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

        let releases = match history.strategy {
            HistoryStrategy::Everything => None,
            HistoryStrategy::Selective => Some(ReleasePatterns::compile(&history.releases)?),
        };
        let revisions_max =
            usize::try_from(history.max_revisions.min(HISTORY_REVISIONS_MAX)).unwrap_or(usize::MAX);
        Self {
            root: repository.root().to_path_buf(),
            common_directory: repository.common_directory().to_path_buf(),
            visibility: visibility.clone(),
            inclusion: text_inclusion.clone(),
            languages: languages.clone(),
            limits,
            cache: rift_index::WorkspaceContentCache::default(),
            visible: rift_index::RevisionPaths::build(repository.root(), visibility)?,
            language: rift_index::WorkspaceLanguagePolicy::build(
                repository.root(),
                languages,
                text_inclusion,
            )?,
            strategy: history.strategy,
            revisions_max,
            selected_max: usize::MAX,
            releases,
            tree_entries_max: usize::try_from(HISTORY_TREE_ENTRIES_DEFAULT).unwrap_or(usize::MAX),
            release_tags_max: RELEASE_TAGS_MAX,
        }
        .with_collection_bounds(
            usize::try_from(history.tree_entries).unwrap_or(usize::MAX),
            usize::try_from(history.release_tags).unwrap_or(usize::MAX),
        )
    }

    /// Replaces the entry and tag bounds one history collection runs under.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when a bound is outside the accepted history range.
    pub fn with_collection_bounds(
        mut self,
        tree_entries_max: usize,
        release_tags_max: usize,
    ) -> Result<Self, RiftError> {
        for (field, value, maximum) in [
            (
                "providers.history.tree_entries",
                tree_entries_max,
                HISTORY_TREE_ENTRIES_MAX,
            ),
            (
                "providers.history.release_tags",
                release_tags_max,
                HISTORY_RELEASE_TAGS_MAX,
            ),
        ] {
            let value = u64::try_from(value).unwrap_or(u64::MAX);
            if !(1..=maximum).contains(&value) {
                return Err(rift_core::configuration_violation_error(
                    &ConfigurationViolation::LimitOutOfRange {
                        field,
                        value,
                        min: 1,
                        max: maximum,
                    },
                ));
            }
        }
        self.tree_entries_max = tree_entries_max;
        self.release_tags_max = release_tags_max;
        Ok(self)
    }

    /// The same analysis whose plan selects at most `selected_max` commits in total: the
    /// first ones in selection order, the default branch's newest first, then each live
    /// worktree's changes. The store keeps only those.
    #[must_use]
    pub const fn with_selection_bound(mut self, selected_max: usize) -> Self {
        self.selected_max = selected_max;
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
    /// first-parent commits and each live worktree's newest commits outside the default
    /// branch, up to the same bound. Under `selective` it keeps the newest `max_revisions` releases
    /// in version order, each compared with the release before it.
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
            .retain(|pending| held.get(&pending.revision.commit_id()) != Some(&pending.held()));
        Ok(plan)
    }

    /// The default branch window first, followed by each live worktree's changes.
    fn default_branch_window(&self) -> Result<FillPlan, RiftError> {
        let repository = self.repository()?;
        let default = repository.default_branch_head()?;
        let mut plan = FillPlan::default();
        let mut include = |window: Vec<rift_history::WindowCommit>| {
            for commit in window {
                if plan.keep.insert(commit.revision().commit_id()) {
                    plan.pending.push(PendingCommit {
                        revision: commit.revision().clone(),
                        base: commit.parent().cloned(),
                        boundary: commit.is_boundary(),
                    });
                }
            }
        };
        if let Some(default) = &default {
            include(repository.first_parent_window(default, self.revisions_max)?);
        }
        for head in repository.live_heads()? {
            let window = match &default {
                Some(default) => repository.worktree_changes(&head, default, self.revisions_max)?,
                None => repository.first_parent_window(&head, self.revisions_max)?,
            };
            include(window);
        }
        Ok(plan)
    }

    /// The newest `max_revisions` releases `releases` selects, each compared
    /// with the one before it in version order, the oldest with nothing.
    fn selected_releases(&self, releases: &ReleasePatterns) -> Result<FillPlan, RiftError> {
        let tagged = self.repository()?.tagged_commits(self.release_tags_max)?;
        let mut plan = FillPlan::default();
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
            });
            base = Some(revision);
        }
        plan.pending.reverse();
        Ok(plan)
    }

    /// Analyzes one pending commit into the rows it writes. `cancelled` is
    /// asked before and after the bounded comparison; cancellation publishes no record.
    ///
    /// A commit compared with nothing writes its facts and no path. A commit
    /// whose changed paths pass `providers.history.tree_entries` writes none of
    /// them and retains missing-evidence state internally; a timeline through it
    /// logs that the commit's contribution changes could not be established.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the repository cannot be read.
    pub fn analyze(
        &self,
        pending: &PendingCommit,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<AnalyzedCommit>, RiftError> {
        let repository = self.repository()?;
        let facts = repository.commit_facts(&pending.revision)?;
        let mut record = CommitRecord {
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
        };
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
        let changed = repository.changed_blobs(
            pending.base.as_ref(),
            &pending.revision,
            &|path| {
                self.visible.includes(path) && !self.language.excludes_lockfile(Path::new(path))
            },
            self.tree_entries_max,
        )?;
        let limits = self
            .limits
            .with_revision_tree_entries(self.tree_entries_max)?;
        let (contributions, complete, parsed_bytes) = crate::change::committed_changes(
            &self.root,
            (pending.base.as_ref(), &pending.revision, changed.blobs()),
            limits,
            (&self.visibility, &self.inclusion, &self.languages),
            &self.cache,
        )
        .or_else(|error| {
            if error.slug() == errors::history::tree_too_large::SLUG {
                Ok((Vec::new(), false, 0))
            } else {
                Err(error)
            }
        })?;
        if cancelled() {
            return Ok(None);
        }
        record.paths = changed
            .blobs()
            .iter()
            .map(|file| file.path().to_owned())
            .collect();
        record.complete = complete && !changed.is_truncated();
        record.contributions = contributions;
        Ok(Some(AnalyzedCommit {
            record,
            parsed_bytes,
        }))
    }
}

#[cfg(test)]
mod tests;
