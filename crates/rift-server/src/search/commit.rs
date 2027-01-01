//! `search` over commit messages: `target: "commit"` matches `query` against the messages
//! of the commits the history store holds, and answers each matched commit with its
//! message, author, time, and the paths it changed.

use std::collections::HashSet;

use rift_error::errors;
use rift_history_store::{StoreReads, StoreSnapshots};
use rift_protocol::read::{
    CommitHit, ProjectPath, RevisionId, SearchHit, SearchHitTarget, SearchParams,
    SearchParamsTarget, SearchResult, SearchScope,
};
use rift_ranking::{ParsedQuery, QueryPhase};

use super::{SearchRows, parsed_query, required_query};
use crate::history::StoredHistory;
use crate::read::{ReadService, RiftError, page};

/// The capability a commit search names when no history store answers it.
const COMMIT_SEARCH_CAPABILITY: &str = "commit search";

/// Why a commit search cannot take a field the request also names: each selects
/// declarations, file text, or another tree, and the global index holds no project
/// history. `None` for a request whose target is not `commit`, or one naming none of them.
pub(super) fn commit_conflict(params: &SearchParams) -> Option<RiftError> {
    if params.target != SearchParamsTarget::Commit {
        return None;
    }
    let conflicts = [
        (
            "pattern",
            params.pattern.is_some(),
            "a commit search matches messages by `query`, and `pattern` matches file text",
        ),
        (
            "traversal",
            params.traversal.is_some(),
            "a walk answers declarations, and a commit search answers commits",
        ),
        (
            "change",
            params.change.is_some(),
            "a comparison answers declarations, and a commit search answers commits",
        ),
        (
            "revision",
            crate::read::is_git_revision(params.revision.as_ref()),
            "a commit search reads the history store, which holds every analyzed revision",
        ),
        (
            "packages",
            !params.packages.is_empty(),
            "the global index holds no project history",
        ),
        (
            "paths",
            params.paths.is_some(),
            "a commit search matches commit messages alone",
        ),
        (
            "scope",
            params.scope != SearchScope::Local,
            "the global index holds no project history",
        ),
    ];
    conflicts.into_iter().find_map(|(field, present, reason)| {
        present.then(|| {
            errors::server::read_invalid()
                .field(field)
                .violation(reason)
                .error()
        })
    })
}

impl ReadService {
    /// Rejects incompatible selectors before waiting for the history store.
    ///
    /// # Errors
    /// Returns the same field refusal as [`Self::search_commits`].
    pub fn check_commit_selectors(params: &SearchParams) -> Result<(), RiftError> {
        if let Some(conflict) = commit_conflict(params) {
            return conflict.fail();
        }
        Ok(())
    }

    /// Answers one commit search from the attached history store: the commits whose
    /// message carries every term of `query`, then the ones carrying some, each group
    /// newest first. The caller waits for the history fill before reading; a store that
    /// still owes selected commits refuses.
    ///
    /// # Errors
    ///
    /// Returns `invalid_request` naming the field for a commit search beside `pattern`,
    /// `traversal`, `change`, `rev`, `packages`, or `paths`, or with a `scope` past
    /// `local`, and naming `query` when it is missing, empty, or refused by the bounded
    /// parser; `unsupported` when `[providers.history]` is disabled or no history store is
    /// attached; and the store fault when the store cannot be read.
    pub fn search_commits(&self, params: &SearchParams) -> Result<SearchResult, RiftError> {
        self.search_commit_rows(params, SearchRows::Page)
    }

    /// Searches as [`Self::search_commits`] does, and answers with the hits `rows` selects.
    ///
    /// # Errors
    ///
    /// Returns the refusals of [`Self::search_commits`].
    pub fn search_commit_rows(
        &self,
        params: &SearchParams,
        rows: SearchRows,
    ) -> Result<SearchResult, RiftError> {
        self.search_commit_snapshot(params, rows, &StoreSnapshots::default(), &|| Ok(()))
    }

    /// Searches commits within the snapshots shared by one answer.
    ///
    /// # Errors
    ///
    /// Returns the refusals of [`Self::search_commits`] or a failure from `check`.
    pub fn search_commit_snapshot(
        &self,
        params: &SearchParams,
        rows: SearchRows,
        snapshots: &StoreSnapshots,
        check: &impl Fn() -> Result<(), RiftError>,
    ) -> Result<SearchResult, RiftError> {
        check()?;
        Self::check_commit_selectors(params)?;
        self.accept_revision(params.revision.as_ref())?;
        let query = required_query(params)?;
        let limit = rows.limit(params)?;
        let parsed = parsed_query(query)?;
        let stored = self.commit_store()?;
        stored.read_snapshot(snapshots, |reads, first_read| {
            if first_read {
                stored.require_ready(reads, self.index().root())?;
            }
            let matched =
                rift_tracing::traced!(component = "search", operation = "search.commits", {
                    matched_commits(reads, &parsed, check)
                })?;
            let (ids, pagination) = page(matched, params.page, limit);
            let mut results = Vec::with_capacity(ids.len());
            for id in &ids {
                check()?;
                results.extend(commit_hit(reads, id)?);
            }
            check()?;
            Ok(SearchResult {
                text_revisions: Vec::new(),
                view: None,
                revision: Some(self.served_revision()?),
                results,
                pagination,
                warnings: Vec::new(),
            })
        })
    }

    /// The attached history store a commit search reads.
    fn commit_store(&self) -> Result<&StoredHistory, RiftError> {
        if !self.history_configuration().enabled {
            return errors::server::read_unsupported()
                .capability("commit search (providers.history disabled)")
                .fail();
        }
        self.stored_history().ok_or_else(|| {
            errors::server::read_unsupported()
                .capability(COMMIT_SEARCH_CAPABILITY)
                .error()
        })
    }
}

/// Every matching commit, precise matches first and then broad matches, each once.
fn matched_commits(
    reads: &StoreReads,
    query: &ParsedQuery,
    check: &impl Fn() -> Result<(), RiftError>,
) -> Result<Vec<String>, RiftError> {
    let precise = query.render(QueryPhase::Precise);
    let broad = query
        .has_broad_phase()
        .then(|| query.render(QueryPhase::Broad))
        .flatten();
    let mut ids = Vec::new();
    let mut seen = HashSet::new();
    for expression in [precise, broad].into_iter().flatten() {
        for id in reads.search_messages(&expression)? {
            if seen.insert(id.clone()) {
                ids.push(id);
            }
        }
        check()?;
    }
    Ok(ids)
}

/// One held commit as a hit, with its paths from the same snapshot.
fn commit_hit(reads: &StoreReads, id: &str) -> Result<Option<SearchHit>, RiftError> {
    let Some(commit) = reads.commit(id)? else {
        return Ok(None);
    };
    let paths = reads.changed_paths(&commit)?;
    let hit = CommitHit {
        revision: RevisionId(commit.id.clone()),
        message: commit.message.clone(),
        author: commit.author.clone(),
        timestamp: commit.committed_at.clone(),
        paths: paths.into_iter().map(ProjectPath).collect(),
    };
    Ok(Some(SearchHit {
        hit: SearchHitTarget::Commit {
            commit: Box::new(hit),
        },
        score: None,
        matched_by: Vec::new(),
        source: None,
        range: None,
        line: None,
        path: None,
        unit: None,
        traversal_path: None,
        distance: None,
        change: None,
        last_revision: None,
    }))
}
