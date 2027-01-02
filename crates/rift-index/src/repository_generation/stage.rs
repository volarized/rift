//! Generations written in several transactions before the one that publishes them.
//!
//! A first index and a full sync write every file of a tree. Written in one transaction,
//! they keep the database's write turn for as long as that takes, and every other worktree
//! waits. A staged generation takes the turn once per batch. No checkout names it until its
//! last transaction, so no read sees it, and `repo_stages` names it until then, so
//! compaction keeps its rows.

use std::cell::Cell;
use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rift_error::RiftError;
use rusqlite::{Connection, OptionalExtension as _, Transaction, params};

use super::write::Delta;
use super::{GenerationChange, GenerationHead, LOCK_WAIT_MAX, POLL, PublishResult, RepositoryView};

enum WaitScope<'a> {
    Transaction,
    History(&'a dyn Fn(bool)),
}

/// The time a writer may spend waiting for another process to release the write lock.
/// A pause holds neither the write turn nor any worker capacity lent to the view.
pub(crate) struct BusyWait<'a> {
    cancelled: &'a dyn Fn() -> bool,
    #[cfg(test)]
    pub(super) on_pause: Option<&'a dyn Fn()>,
    budget: Duration,
    scope: WaitScope<'a>,
    pub(super) left: Cell<Duration>,
    exhausted: Cell<bool>,
    waiting: Cell<bool>,
}

impl<'a> BusyWait<'a> {
    pub(crate) const fn new(cancelled: &'a dyn Fn() -> bool) -> Self {
        Self {
            cancelled,
            #[cfg(test)]
            on_pause: None,
            budget: LOCK_WAIT_MAX,
            scope: WaitScope::Transaction,
            left: Cell::new(LOCK_WAIT_MAX),
            waiting: Cell::new(false),
            exhausted: Cell::new(false),
        }
    }

    /// Abort the transaction with the same error as a cancelled wait.
    /// The view recovers this error after the transaction rolls back.
    pub(super) fn check(&self) -> rusqlite::Result<()> {
        self.check_cancelled()
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
    }

    /// Shares the pause budget across a history fill and reports when each wait starts and ends.
    pub(crate) const fn for_history(
        budget: Duration,
        cancelled: &'a dyn Fn() -> bool,
        waiting: &'a dyn Fn(bool),
    ) -> Self {
        Self {
            cancelled,
            #[cfg(test)]
            on_pause: None,
            budget,
            scope: WaitScope::History(waiting),
            left: Cell::new(budget),
            waiting: Cell::new(false),
            exhausted: Cell::new(false),
        }
    }

    /// Gives the next transaction the whole time again when it has its own budget.
    pub(super) fn passed(&self) {
        if matches!(self.scope, WaitScope::Transaction) {
            self.left.set(self.budget);
        }
    }

    pub(crate) fn check_cancelled(&self) -> Result<(), RiftError> {
        if (self.cancelled)() {
            return rift_error::errors::index::workspace_cancelled().fail();
        }
        Ok(())
    }

    pub(super) fn report_wait(&self, waiting: bool) {
        if let WaitScope::History(report) = self.scope
            && self.waiting.replace(waiting) != waiting
        {
            report(waiting);
        }
    }

    pub(crate) fn remaining(&self) -> Option<Duration> {
        (!self.exhausted.get()).then(|| self.left.get())
    }

    /// Pauses before the next attempt. Answers `false` once the time is used up.
    pub(super) fn pause(&self) -> Result<bool, RiftError> {
        #[cfg(test)]
        if let Some(on_pause) = self.on_pause {
            on_pause();
        }
        self.check_cancelled()?;
        let left = self.left.get();
        if left.is_zero() {
            self.exhausted.set(true);
            return Ok(false);
        }
        let started = Instant::now();
        self.report_wait(true);
        if left == self.budget {
            rift_tracing::debug!(
                component = "index",
                operation = "index.repository_commit",
                "a write waits for another process that writes the repository index"
            );
        }
        let delay = left.saturating_sub(started.elapsed()).min(POLL);
        std::thread::sleep(delay);
        self.left.set(left.saturating_sub(started.elapsed()));
        self.check_cancelled()?;
        Ok(true)
    }
}

/// The lock file its writer holds while generation `id` of `database` is staged.
fn claim_path(database: &Path, id: i64) -> PathBuf {
    database.with_file_name(format!("stage-{id}.lock"))
}

fn conversion(error: std::io::Error) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(Box::new(error))
}

/// The file lock that marks a staged generation as still being written. The operating
/// system releases it with the process, so a stopped writer leaves no claim behind.
#[derive(Debug)]
pub(super) struct StageClaim {
    path: PathBuf,
    file: Option<File>,
}

impl StageClaim {
    fn take(database: &Path, id: i64) -> std::io::Result<Self> {
        let path = claim_path(database, id);
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        file.try_lock()?;
        Ok(Self {
            path,
            file: Some(file),
        })
    }

    /// Whether the writer of generation `id` still runs.
    fn held(database: &Path, id: i64) -> std::io::Result<bool> {
        let file = match File::open(claim_path(database, id)) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        match file.try_lock() {
            Ok(()) => Ok(false),
            Err(TryLockError::WouldBlock) => Ok(true),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }
}

impl Drop for StageClaim {
    fn drop(&mut self) {
        // Windows removes a file only once it is closed. A file left behind holds no lock
        // and reads as abandoned.
        drop(self.file.take());
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Stages whose writer stopped, oldest first.
pub(super) fn abandoned(db: &Connection, database: &Path) -> rusqlite::Result<Vec<i64>> {
    // One claim protects a run of new commits. The seed writes parents first
    // and no other writer can choose a staged parent. Remove children first.
    let mut active = std::collections::HashMap::new();
    let mut abandoned = Vec::new();
    let mut query = db.prepare(
        "SELECT s.generation,g.parent FROM repo_stages s
         CROSS JOIN repo_generations g ON g.id=s.generation ORDER BY s.generation",
    )?;
    let mut staged = query.query([])?;
    while let Some(row) = staged.next()? {
        let id = row.get::<_, i64>(0)?;
        let parent = row.get::<_, Option<i64>>(1)?;
        let held = if let Some(&held) = parent.and_then(|id| active.get(&id)) {
            held
        } else {
            let held = StageClaim::held(database, id).map_err(conversion)?;
            if !held {
                let _ = std::fs::remove_file(claim_path(database, id));
            }
            held
        };
        active.insert(id, held);
        if !held {
            abandoned.push(id);
        }
    }
    Ok(abandoned)
}

/// Count paths as well as generations. A single root may hold a whole tree.
fn release_batch(tx: &Transaction<'_>, pending: &mut Vec<i64>) -> rusqlite::Result<()> {
    let mut left = 256_i64;
    let mut removed = Vec::new();
    let mut hide = tx.prepare("UPDATE repo_stages SET edited=NULL WHERE generation=?1")?;
    let mut paths = tx.prepare(
        "DELETE FROM repo_paths WHERE generation=?1 AND path IN (
            SELECT path FROM repo_paths WHERE generation=?1 LIMIT ?2
         ) RETURNING source,lexical,semantic",
    )?;
    let mut delete = tx.prepare("DELETE FROM repo_generations WHERE id=?1")?;
    while left > 0
        && let Some(&id) = pending.last()
    {
        // A writer may have published after the read snapshot but before
        // we checked its lock. Only a stage still present can be removed.
        if hide.execute([id])? != 0 {
            for file in paths.query_map(params![id, left], super::schema::RemovedFile::read)? {
                removed.push(file?);
                left -= 1;
            }
            if left == 0 {
                break;
            }
            delete.execute([id])?;
        }
        pending.pop();
        left -= 1;
    }
    super::schema::release_files(tx, removed)
}

/// One checkout generation being written. Dropped before [`Self::publish`], it stays
/// unpublished, and the next staged generation or compaction deletes it.
#[derive(Debug)]
pub(crate) struct StagedGeneration {
    view: RepositoryView,
    id: i64,
    expected: Option<i64>,
    base: Option<i64>,
    revision: String,
    commit: Option<String>,
    _claim: StageClaim,
}

impl RepositoryView {
    pub(super) fn mark_stage(&self, tx: &Transaction<'_>, id: i64) -> rusqlite::Result<()> {
        tx.execute(
            "INSERT INTO repo_stages(generation,registration) VALUES(?1,?2)",
            params![id, self.registration],
        )?;
        Ok(())
    }

    /// Take the lock before the row commits, so no other process meets it unclaimed.
    pub(super) fn claim_stage(&self, id: i64) -> rusqlite::Result<StageClaim> {
        StageClaim::take(&self.store.path, id).map_err(conversion)
    }

    /// Discover abandoned writers outside the write turn. Release children
    /// before parents and give a queued save a turn between transactions.
    pub(crate) async fn reap_abandoned(
        &self,
        cancelled: impl Fn() -> bool,
        between: &mut impl super::PendingSave,
    ) -> Result<(), RiftError> {
        let mut pending = self.read("find abandoned stages", |db| {
            abandoned(db, &self.store.path)
        })?;
        while !pending.is_empty() {
            self.transaction(
                "release abandoned stages",
                &BusyWait::new(&cancelled),
                |tx| release_batch(tx, &mut pending),
            )?;
            super::next_turn(between).await?;
        }
        Ok(())
    }

    /// Starts a generation over `base` that later transactions fill, `files` files in all,
    /// if `expected` is current. `None` when another publication advanced this checkout or
    /// compaction removed the base.
    pub(crate) fn stage(
        &self,
        (expected, base): (Option<i64>, Option<i64>),
        (revision, commit): (&str, Option<&str>),
        files: usize,
        wait: &BusyWait<'_>,
    ) -> Result<Option<StagedGeneration>, RiftError> {
        let started = self.transaction("stage checkout generation", wait, |tx| {
            if self.current(tx)?.map(|head| head.id) != expected {
                return Ok(None);
            }
            if let Some(base) = base
                && !self.base_exists(tx, base)?
            {
                return Ok(None);
            }
            let id = self.insert_generation(tx, base, revision, commit)?;
            self.mark_stage(tx, id)?;
            let claim = self.claim_stage(id)?;
            Ok(Some((id, claim)))
        })?;
        let Some((id, claim)) = started else {
            return Ok(None);
        };
        let stage = StagedGeneration {
            view: self.clone(),
            id,
            expected,
            base,
            revision: revision.to_owned(),
            commit: commit.map(str::to_owned),
            _claim: claim,
        };
        if let Some((counted, step)) = self.files() {
            counted.grow(step, files);
        }
        Ok(Some(stage))
    }

    /// Deletes the lexical rows no generation path references, in bounded transactions. A
    /// stopped or refused staged write leaves up to a whole index of them, and nothing but
    /// a compaction somebody asks for would delete them otherwise.
    fn release_projections(&self, wait: &BusyWait<'_>) -> Result<(), RiftError> {
        const PROJECTIONS_PER_TRANSACTION: usize = 512;
        loop {
            wait.check_cancelled()?;
            let released = self.transaction("release staged lexical rows", wait, |tx| {
                crate::repository_lexical::release_projections(tx, PROJECTIONS_PER_TRANSACTION)
            })?;
            if released < PROJECTIONS_PER_TRANSACTION {
                return Ok(());
            }
        }
    }
}

impl StagedGeneration {
    /// Writes the rows of `changes` in one transaction, each path once per generation.
    /// Answers `false` when the generation is gone: a server of another analyzer revision
    /// retired its scope.
    pub(crate) fn write(
        &self,
        changes: &[GenerationChange<'_>],
        wait: &BusyWait<'_>,
    ) -> Result<bool, RiftError> {
        self.write_over(changes, self.base, wait)
    }

    /// The edit may name paths already written as well as paths yet to come.
    /// Count documents against the staged rows first, then its parent.
    pub(crate) fn replace(
        &mut self,
        changes: &[GenerationChange<'_>],
        revision: &crate::WorkspaceRevision,
        wait: &BusyWait<'_>,
    ) -> Result<bool, RiftError> {
        self.revision = revision.to_string();
        self.write_over(changes, Some(self.id), wait)
    }

    /// Only after every part of an edit has committed can a search use it.
    pub(crate) fn expose_edit(&self, wait: &BusyWait<'_>) -> Result<bool, RiftError> {
        self.view
            .transaction("publish edited search rows", wait, |tx| {
                Ok(tx.execute(
                    "UPDATE repo_stages SET edited=?2 WHERE generation=?1",
                    params![self.id, self.revision],
                )? == 1)
            })
    }

    fn write_over(
        &self,
        changes: &[GenerationChange<'_>],
        base: Option<i64>,
        wait: &BusyWait<'_>,
    ) -> Result<bool, RiftError> {
        let delta = Delta::new(&self.view, changes)?;
        let write = |tx: &Transaction<'_>| -> rusqlite::Result<bool> {
            if self.documents(tx)?.is_none() {
                return Ok(false);
            }
            if base == Some(self.id) {
                // A reader of the previous revision must pin its snapshot
                // before any row of the next edit replaces it.
                tx.execute(
                    "UPDATE repo_stages SET edited=NULL WHERE generation=?1",
                    [self.id],
                )?;
            }
            let change = rift_tracing::traced!(
                component = "index",
                operation = "index.repository_delta_write",
                paths = changes.len(),
                { delta.write(tx, self.id, base, &self.view.scope, Some(wait)) }
            )?;
            tx.execute(
                "UPDATE repo_stages SET documents=documents+?2 WHERE generation=?1",
                params![self.id, change],
            )?;
            Ok(true)
        };
        self.view.transaction("stage generation rows", wait, write)
    }

    /// Makes the staged generation this checkout's head, with `apply` in the same
    /// transaction. When a later publication moved the head meanwhile, a full rewrite of
    /// the same tree goes over that publication and leaves its paths out; any other
    /// generation is deleted and answers [`PublishResult::Conflict`].
    pub(crate) fn publish(
        self,
        wait: &BusyWait<'_>,
        apply: impl FnOnce(&Transaction<'_>, i64) -> rusqlite::Result<()>,
    ) -> Result<PublishResult, RiftError> {
        let mut due = false;
        let publish = |tx: &Transaction<'_>| -> rusqlite::Result<PublishResult> {
            if self.documents(tx)?.is_none() {
                return Ok(PublishResult::Conflict);
            }
            let current = self.view.current(tx)?;
            let published = if current.as_ref().map(|head| head.id) == self.expected {
                GenerationHead {
                    id: self.id,
                    revision: self.revision.clone(),
                    commit: self.commit.clone(),
                }
            } else if let Some(later) = current
                && self.move_over(tx, later.id)?
            {
                // The rewrite changed no content, so the result is the later tree.
                GenerationHead {
                    id: self.id,
                    ..later
                }
            } else {
                tx.execute("DELETE FROM repo_generations WHERE id=?1", [self.id])?;
                return Ok(PublishResult::Conflict);
            };
            tx.execute(
                "UPDATE repo_generations SET revision=?2,git_commit=?3,documents=max(0,
                    coalesce((SELECT p.documents FROM repo_generations p
                        WHERE p.id=repo_generations.parent),0)
                    +(SELECT s.documents FROM repo_stages s WHERE s.generation=?1))
                 WHERE id=?1",
                params![published.id, published.revision, published.commit],
            )?;
            apply(tx, self.id)?;
            tx.execute("DELETE FROM repo_stages WHERE generation=?1", [self.id])?;
            due = self.view.select_generation(tx, self.id)?;
            Ok(PublishResult::Published(published))
        };
        let result = self
            .view
            .transaction("publish staged generation", wait, publish)?;
        if due {
            crate::compaction::Folds::schedule(&self.view.store);
        }
        if result == PublishResult::Conflict {
            self.view.release_projections(wait)?;
        }
        Ok(result)
    }

    /// The change in lexical documents staged so far; `None` when the generation is gone.
    fn documents(&self, tx: &Transaction<'_>) -> rusqlite::Result<Option<i64>> {
        tx.query_row(
            "SELECT documents FROM repo_stages WHERE generation=?1",
            [self.id],
            |row| row.get(0),
        )
        .optional()
    }

    /// Moves this rewrite of the expected head's own tree over `later`, a generation that
    /// descends from it, without the paths the generations between them wrote. Answers
    /// `false` and moves nothing for any other pair: two trees mixed by path would match
    /// no revision.
    fn move_over(&self, tx: &Transaction<'_>, later: i64) -> rusqlite::Result<bool> {
        let Some(expected) = self.expected.filter(|id| self.base == Some(*id)) else {
            return Ok(false);
        };
        let rewrite: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM repo_generations WHERE id=?1 AND revision=?2)",
            params![expected, self.revision],
            |row| row.get(0),
        )?;
        if !rewrite {
            return Ok(false);
        }
        let mut between = Vec::new();
        let mut parent = Some(later);
        while let Some(id) = parent.filter(|id| *id != expected) {
            between.push(id);
            parent = tx
                .prepare_cached("SELECT parent FROM repo_generations WHERE id=?1")?
                .query_row([id], |row| row.get(0))?;
        }
        if parent.is_none() {
            return Ok(false);
        }
        // The documents a left-out path was counted with, over those the base holds for it.
        let mut counted = tx.prepare(&format!(
            "{} SELECT coalesce((SELECT v.documents FROM repo_paths p
                    JOIN repo_lexical_projections v ON v.id=p.lexical
                    WHERE p.generation=?2 AND p.path=?3),0)
                -coalesce((SELECT coalesce(v.documents,0) FROM ancestors a
                    JOIN repo_paths p ON p.generation=a.id AND p.path=?3
                    LEFT JOIN repo_lexical_projections v ON v.id=p.lexical
                    ORDER BY a.depth LIMIT 1),0)",
            super::read::ANCESTORS
        ))?;
        let mut remove = tx.prepare("DELETE FROM repo_paths WHERE generation=?1 AND path=?2")?;
        let mut written = tx.prepare(
            "SELECT p.path FROM repo_paths p WHERE p.generation=?1 AND EXISTS(
                SELECT 1 FROM repo_paths s WHERE s.generation=?2 AND s.path=p.path)",
        )?;
        let mut left_out = 0i64;
        for id in between {
            let paths = written
                .query_map([id, self.id], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for path in paths {
                left_out += counted
                    .query_row(params![expected, self.id, path], |row| row.get::<_, i64>(0))?;
                remove.execute(params![self.id, path])?;
            }
        }
        tx.execute(
            "UPDATE repo_stages SET documents=documents-?2 WHERE generation=?1",
            params![self.id, left_out],
        )?;
        tx.execute(
            "UPDATE repo_generations SET parent=?2 WHERE id=?1",
            [self.id, later],
        )?;
        Ok(true)
    }
}
