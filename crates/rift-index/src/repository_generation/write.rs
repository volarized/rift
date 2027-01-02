use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use rift_core::FileKey;
use rift_error::RiftError;
use rusqlite::{Connection, OptionalExtension as _, Transaction, TransactionBehavior, params};

use super::stage::BusyWait;
use super::{
    GenerationChange, GenerationFile, GenerationHead, HistoryGap, PublishResult, RepositoryView,
    UnfilledVersion,
};
use crate::repository_content::{open_connection_with_wait, storage_error};
use crate::repository_lexical::{FormerProjection, KEPT_SOURCE_BYTES_MIN, LargeFile};

const INSERT_COMMIT: &str = "INSERT INTO repo_commits(scope,selection,oid,generation,position)
    VALUES(?1,?2,?3,?4,?5)";

// An inherited version belongs to the first retained commit for the caller,
// but its projection stays on the original write as the window advances.
const ORIGIN: &str = "coalesce((SELECT b.generation FROM repo_roots r
    JOIN repo_root_files b ON b.root=r.id WHERE r.generation=?1 AND b.path=?2),?1)";

/// Whether another connection held the lock `error` names.
fn busy(error: &rusqlite::Error) -> bool {
    matches!(
        error.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
    )
}

struct File<'a> {
    source: Option<FileKey>,
    payload: Option<GenerationFile<'a>>,
    replay: Option<(&'a rift_analysis::StaticReplayContext, Box<[u8]>)>,
}

pub(super) struct Delta<'a> {
    paths: BTreeMap<&'a str, File<'a>>,
    /// Paths that carry a file, so the write writes rows for them.
    payloads: usize,
    files: Option<(&'a crate::FileProgress, crate::WriteStep)>,
}

impl<'a> Delta<'a> {
    pub(super) fn new(
        view: &'a RepositoryView,
        changes: &[GenerationChange<'a>],
    ) -> Result<Self, RiftError> {
        let mut paths = BTreeMap::new();
        let mut payloads = 0;
        for change in changes {
            payloads += usize::from(change.file.is_some());
            let replay = change
                .file
                .as_ref()
                .and_then(|file| file.semantic)
                .filter(|(_, bytes)| bytes.len() <= rift_analysis::StaticReplayArtifact::BYTES_MAX)
                .map(|(context, bytes)| {
                    crate::repository_content::compress(bytes).map(|frame| (context, frame))
                })
                .transpose()
                .map_err(|error| {
                    storage_error(&view.store.path, "compress semantic facts", error)
                })?;
            let file = File {
                replay,
                source: change.file.as_ref().map(|file| file.source_key.clone()),
                payload: change.file.clone(),
            };
            if paths.insert(change.path.as_str(), file).is_some() {
                return Err(storage_error(
                    &view.store.path,
                    "publish generation",
                    "repeated changed path",
                ));
            }
        }
        Ok(Self {
            paths,
            payloads,
            files: view.files(),
        })
    }

    /// Starts this delta's step once its transaction ended. A transaction that wrote the
    /// delta already counted its paths; one that found the publication current wrote none,
    /// so the step holds no file to write.
    fn settled(&self) {
        if let Some((files, step)) = self.files {
            files.grow(step, 0);
        }
    }

    /// Adds this delta's paths to its step. The step covers them once the transaction
    /// writes them, so a publication that returns early covers none.
    fn cover(&self) {
        if let Some((files, step)) = self.files {
            files.grow(step, self.payloads);
        }
    }

    /// Writes this delta's rows and answers the change in lexical units it makes against
    /// `base`.
    pub(super) fn write(
        &self,
        tx: &Transaction<'_>,
        generation: i64,
        base: Option<i64>,
        scope: &[u8],
        wait: Option<&BusyWait<'_>>,
    ) -> rusqlite::Result<i64> {
        rift_tracing::traced!(
            component = "index",
            operation = "index.repository_payload_write",
            { self.write_sources(tx, wait) }
        )?;
        self.write_paths(tx, generation, base, scope, wait)
    }

    fn write_paths(
        &self,
        tx: &Transaction<'_>,
        generation: i64,
        base: Option<i64>,
        scope: &[u8],
        wait: Option<&BusyWait<'_>>,
    ) -> rusqlite::Result<i64> {
        let mut change = tx.prepare_cached("INSERT INTO repo_paths(generation,path,source,executable,lexical,semantic,angular) VALUES(?1,?2,?3,?4,?5,?6,?7)")?;
        let mut lexical_context = tx.prepare_cached(
            "INSERT INTO repo_lexical_contexts(generation,path,context) VALUES(?1,?2,?3)",
        )?;
        let mut semantic =
            tx.prepare_cached("INSERT INTO repo_semantic(replay_zstd,context) VALUES(?1,?2)")?;
        let mut contexts = BTreeMap::new();
        let mut put_context = tx.prepare_cached("INSERT INTO repo_semantic_contexts(scope,language,bytes) VALUES(?1,?2,?3) ON CONFLICT DO NOTHING")?;
        let mut context_id = tx.prepare_cached(
            "SELECT id FROM repo_semantic_contexts WHERE scope=?1 AND language=?2 AND bytes=?3",
        )?;
        // Count replacements from the immutable paths, independently of
        // repo_live. Comparing the totals then detects a missing checkout row.
        let mut replaced = tx.prepare_cached(&format!(
            "{} SELECT coalesce(v.documents,0),v.id,p.source FROM picked p
             LEFT JOIN repo_lexical_projections v ON v.id=p.lexical",
            super::read::picked(None)
        ))?;
        let mut projections = None;
        let mut removed = Vec::new();
        let mut documents = 0i64;
        for (path, file) in &self.paths {
            if let Some(wait) = wait {
                wait.check()?;
            }
            let mut former = None;
            if let Some(base) = base
                && let Some((count, held)) = replaced
                    .query_row(params![base, path], |row| {
                        let held = row.get::<_, Option<i64>>(1)?.zip(row.get(2)?);
                        Ok((row.get::<_, i64>(0)?, held))
                    })
                    .optional()?
            {
                documents -= count;
                former = held;
            }
            let lexical = match file.payload.as_ref().and_then(|value| value.lexical) {
                Some(rows) => {
                    let writer = match &mut projections {
                        Some(writer) => writer,
                        None => projections
                            .insert(crate::repository_lexical::ProjectionWriter::new(tx)?),
                    };
                    let large = large_file(tx, file, former)?;
                    let (projection, count) = writer.stage(path, rows, large.as_ref())?;
                    documents += count;
                    Some(projection)
                }
                None => None,
            };
            let semantic = match &file.replay {
                Some((context, bytes)) => {
                    let context = *context;
                    let key = std::ptr::from_ref(context).addr();
                    let context = match contexts.entry(key) {
                        std::collections::btree_map::Entry::Occupied(entry) => *entry.get(),
                        std::collections::btree_map::Entry::Vacant(entry) => {
                            let fields = params![
                                scope,
                                context.language.spelling().0,
                                context.bytes.as_ref()
                            ];
                            put_context.execute(fields)?;
                            *entry.insert(context_id.query_row(fields, |row| row.get::<_, i64>(0))?)
                        }
                    };
                    semantic.execute(params![bytes, context])?;
                    Some(tx.last_insert_rowid())
                }
                None => None,
            };
            if base == Some(generation)
                && let Some(file) = super::schema::RemovedFile::take(tx, generation, path)?
            {
                removed.push(file);
            }
            change.execute(params![
                generation,
                path,
                file.source.as_ref().map(super::stored_key).transpose()?,
                file.payload.as_ref().is_some_and(|file| file.executable),
                lexical,
                semantic,
                file.payload.as_ref().is_some_and(|file| file.angular)
            ])?;
            if let Some(context) = file
                .payload
                .as_ref()
                .and_then(|value| value.lexical_context.as_ref())
            {
                lexical_context.execute(params![generation, path, context])?;
            }
            // One transaction holds thousands of paths, so a path counts once its rows are
            // written into it: counting at the commit would move in large jumps.
            if let Some((files, step)) = self.files
                && file.payload.is_some()
            {
                files.advance(step, 1);
            }
        }
        super::schema::release_files(tx, removed)?;
        Ok(documents)
    }

    // Source bytes are keyed by the file identity the capture already holds, so worktrees
    // that hold the same file share one copy.
    fn write_sources(
        &self,
        tx: &Transaction<'_>,
        wait: Option<&BusyWait<'_>>,
    ) -> rusqlite::Result<()> {
        const LARGE_PAYLOAD_BYTES: usize = 64 * 1024;
        let mut present = tx.prepare_cached("SELECT 1 FROM repo_payloads WHERE source_key=?1")?;
        let mut put = tx.prepare_cached(
            "INSERT INTO repo_payloads(source_key,bytes) VALUES(?1,?2) ON CONFLICT(source_key) DO NOTHING",
        )?;
        let mut sources = BTreeMap::new();
        for file in self.paths.values() {
            if let Some((file_key, value)) = file.source.as_ref().zip(file.payload.as_ref()) {
                sources.entry(file_key).or_insert(value.source.as_bytes());
            }
        }
        // File identity order follows the primary key, keeping nearby writes on the same pages.
        for (file_key, bytes) in sources {
            if let Some(wait) = wait {
                wait.check()?;
            }
            if bytes.len() < LARGE_PAYLOAD_BYTES
                || !present.exists([super::stored_key(file_key)?])?
            {
                put.execute(params![super::stored_key(file_key)?, bytes])?;
            }
        }
        Ok(())
    }
}

/// The text of `file` when its rows are compared with those of `former`, the projection and
/// the source its path held before.
fn large_file<'a>(
    tx: &Transaction<'_>,
    file: &File<'a>,
    former: Option<(i64, String)>,
) -> rusqlite::Result<Option<LargeFile<'a>>> {
    let Some(source) = file
        .payload
        .as_ref()
        .map(|payload| payload.source)
        .filter(|source| source.len() >= KEPT_SOURCE_BYTES_MIN)
    else {
        return Ok(None);
    };
    let former = match former {
        Some((id, key)) => tx
            .prepare_cached("SELECT bytes FROM repo_payloads WHERE source_key=?1")?
            .query_row([key], |row| row.get(0))
            .optional()?
            .map(|source| FormerProjection { id, source }),
        None => None,
    };
    Ok(Some(LargeFile { source, former }))
}

impl RepositoryView {
    /// Atomically publishes file replacements relative to `base` if `expected` is current.
    ///
    /// # Errors
    /// Returns a database error for invalid ancestry, repeated paths or a failed transaction.
    pub fn publish(
        &self,
        expected: Option<i64>,
        base: Option<i64>,
        revision: &str,
        commit: Option<&str>,
        changes: &[GenerationChange<'_>],
    ) -> Result<PublishResult, RiftError> {
        self.publish_with(expected, base, revision, commit, changes, |_, _| Ok(()))
    }

    /// Writes derived rows through `apply` in the transaction that advances this checkout.
    /// A stale publication or retry of the current publication does not invoke `apply`.
    /// A base removed by concurrent compaction returns [`PublishResult::Conflict`].
    ///
    /// # Errors
    /// Any database or callback error rolls back the entire publication.
    pub fn publish_with(
        &self,
        expected: Option<i64>,
        base: Option<i64>,
        revision: &str,
        commit: Option<&str>,
        changes: &[GenerationChange<'_>],
        apply: impl FnOnce(&Transaction<'_>, i64) -> rusqlite::Result<()>,
    ) -> Result<PublishResult, RiftError> {
        self.publish_with_wait(
            (expected, base),
            revision,
            commit,
            changes,
            &BusyWait::new(&|| false),
            apply,
        )
    }

    pub(crate) fn publish_with_wait(
        &self,
        (expected, base): (Option<i64>, Option<i64>),
        revision: &str,
        commit: Option<&str>,
        changes: &[GenerationChange<'_>],
        wait: &BusyWait<'_>,
        apply: impl FnOnce(&Transaction<'_>, i64) -> rusqlite::Result<()>,
    ) -> Result<PublishResult, RiftError> {
        let delta = Delta::new(self, changes)?;
        let mut due = false;
        let published = self.transaction("publish checkout generation", wait, |tx| {
            let current = self.current(tx)?;
            if let Some(head) = &current {
                // A revision names one publication, so a head with the same revision, parent
                // and commit already holds this one.
                let parent: Option<i64> = tx.query_row(
                    "SELECT parent FROM repo_generations WHERE id=?1",
                    [head.id],
                    |row| row.get(0),
                )?;
                if head.revision == revision && head.commit.as_deref() == commit && parent == base {
                    return Ok(PublishResult::Published(head.clone()));
                }
            }
            if current.as_ref().map(|head| head.id) != expected {
                return Ok(PublishResult::Conflict);
            }
            if let Some(base) = base
                && !self.base_exists(tx, base)?
            {
                // A former checkout head may have been folded since the caller selected it.
                return Ok(PublishResult::Conflict);
            }
            if let Some(head) = self.renamed_head(tx, current.as_ref(), base, commit, changes)? {
                tx.execute(
                    "UPDATE repo_generations SET revision=?1 WHERE id=?2",
                    params![revision, head.id],
                )?;
                return Ok(PublishResult::Published(GenerationHead {
                    revision: revision.to_owned(),
                    ..head
                }));
            }
            let generation = self.add(tx, base, revision, commit, &delta)?;
            apply(tx, generation.id)?;
            due = self.select_generation(tx, generation.id)?;
            Ok(PublishResult::Published(generation))
        });
        delta.settled();
        if due && published.is_ok() {
            crate::compaction::Folds::schedule(&self.store);
        }
        published
    }

    /// Makes `generation` the head of this checkout, and moves the projections stored as
    /// served by it.
    pub(super) fn select_generation(
        &self,
        tx: &Transaction<'_>,
        generation: i64,
    ) -> rusqlite::Result<bool> {
        let former = self.current(tx)?.map(|head| head.id);
        let view = tx.query_row(
            "INSERT INTO repo_views(scope,registration,generation) VALUES(?1,?2,?3)
            ON CONFLICT(scope,registration) DO UPDATE SET generation=excluded.generation
            RETURNING id",
            params![self.scope.as_ref(), self.registration, generation],
            |row| row.get(0),
        )?;
        crate::repository_lexical::follow(tx, view, former, generation)?;
        super::schema::due(tx, view)
    }

    /// The head a publication with no change over it renames instead of adding a row:
    /// this checkout's own head at the same commit, which no other checkout and no
    /// retained commit names. The first publication after a start is that publication
    /// whenever the tree did not move, so a restart adds no generation.
    fn renamed_head(
        &self,
        tx: &Transaction<'_>,
        head: Option<&GenerationHead>,
        base: Option<i64>,
        commit: Option<&str>,
        changes: &[GenerationChange<'_>],
    ) -> rusqlite::Result<Option<GenerationHead>> {
        let Some(head) = head else {
            return Ok(None);
        };
        if !changes.is_empty() || base != Some(head.id) || head.commit.as_deref() != commit {
            return Ok(None);
        }
        let shared: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM repo_views WHERE generation=?1 AND registration!=?2)
                 OR EXISTS(SELECT 1 FROM repo_commits WHERE generation=?1)",
            params![head.id, self.registration],
            |row| row.get(0),
        )?;
        Ok((!shared).then(|| head.clone()))
    }

    /// Retains the immutable file inventory of one Git commit for this project and policy.
    /// Repeated imports of the same commit return its existing generation.
    ///
    /// # Errors
    /// Returns a database error if a parent belongs to another policy or the write fails.
    pub fn publish_commit(
        &self,
        oid: &str,
        parent: Option<i64>,
        changes: &[GenerationChange<'_>],
    ) -> Result<GenerationHead, RiftError> {
        let position = match parent {
            Some(parent) => self.read("read parent commit position", |db| {
                db.query_row(
                    "SELECT position+1 FROM repo_commits WHERE scope=?1 AND generation=?2",
                    params![self.scope.as_ref(), parent],
                    |row| row.get(0),
                )
                .optional()
            })?,
            None => None,
        };
        self.publish_commit_at(oid, parent, position.unwrap_or(0), changes)
    }

    /// Retains one Git commit at `position` on the default branch's first-parent chain:
    /// a newer commit holds a larger position.
    ///
    /// # Errors
    /// Returns a database error if a parent belongs to another policy or the write fails.
    pub fn publish_commit_at(
        &self,
        oid: &str,
        parent: Option<i64>,
        position: i64,
        changes: &[GenerationChange<'_>],
    ) -> Result<GenerationHead, RiftError> {
        if let Some(head) = self.commit(oid)? {
            return Ok(head);
        }
        let delta = Delta::new(self, changes)?;
        let wait = BusyWait::new(&|| false);
        let published = self.transaction("publish commit generation", &wait, |tx| {
            if let Some((head, _)) = self.committed(tx, oid)? {
                return Ok(head);
            }
            if let Some(parent) = parent {
                self.require_scope(tx, parent)?;
            }
            let new = self.add(tx, parent, oid, Some(oid), &delta)?;
            tx.execute(
                INSERT_COMMIT,
                params![self.scope.as_ref(), self.selection, oid, new.id, position],
            )?;
            self.advance_baseline(tx)?;
            Ok(new)
        });
        delta.settled();
        published
    }

    /// The path, source key and template interpretation of every version `served` serves.
    ///
    /// # Errors
    /// Returns a database error if the generation cannot be read.
    pub fn served_keys(
        &self,
        served: i64,
    ) -> Result<std::collections::HashSet<(String, FileKey, bool)>, RiftError> {
        self.read("read served source keys", |db| {
            let tx = db.transaction()?;
            self.require_scope(&tx, served)?;
            let mut query = tx.prepare(
                "WITH RECURSIVE ancestors(id,depth) AS (
                    VALUES(?1,0) UNION ALL SELECT g.parent,a.depth+1 FROM ancestors a
                    JOIN repo_generations g ON g.id=a.id WHERE g.parent IS NOT NULL
                ), ranked AS (
                    SELECT p.path,p.source,p.angular,
                        row_number() OVER (PARTITION BY p.path ORDER BY a.depth) AS ordinal
                    FROM ancestors a JOIN repo_paths p ON p.generation=a.id
                )
                SELECT path,source,angular FROM ranked WHERE ordinal=1 AND source IS NOT NULL",
            )?;
            query
                .query_map([served], |row| {
                    Ok((row.get(0)?, super::read_key(row, 1)?, row.get(2)?))
                })?
                .collect()
        })
    }

    /// Versions the retained commits of this scope and source selection publish with no
    /// history rows, oldest commit first: generation, path, source key and byte length,
    /// with no source read.
    /// A pass reads them all again, so a version that leaves the served tree after an
    /// earlier pass skipped it is found by the next one.
    ///
    /// # Errors
    /// Returns a database error if the commits cannot be read.
    pub fn unfilled_versions(&self) -> Result<Vec<UnfilledVersion>, RiftError> {
        self.read("read unfilled versions", |db| {
            let mut query = db.prepare(
                "WITH versions(generation,path,position,origin,source,angular) AS (
                     SELECT c.generation,p.path,c.position,c.generation,p.source,p.angular FROM repo_commits c
                     JOIN repo_paths p ON p.generation=c.generation
                     WHERE c.scope=?1 AND c.selection=?2
                     AND NOT EXISTS(SELECT 1 FROM repo_roots WHERE generation=c.generation)
                     UNION ALL
                     SELECT c.generation,b.path,c.position,b.generation,p.source,p.angular FROM repo_roots r
                     JOIN repo_commits c ON c.generation=r.generation
                     JOIN repo_root_files b ON b.root=r.id
                     JOIN repo_paths p ON p.generation=b.generation AND p.path=b.path
                     WHERE r.scope=?1 AND r.selection=?2
                 )
                 SELECT c.generation,c.path,c.source,length(s.bytes),c.angular FROM versions c
                 JOIN repo_payloads s ON s.source_key=c.source
                 WHERE NOT EXISTS(SELECT 1 FROM repo_history_versions v
                     WHERE v.generation=c.origin AND v.path=c.path)
                 ORDER BY c.position,c.path",
            )?;
            query
                .query_map(params![self.scope, self.selection], |row| {
                    Ok(UnfilledVersion {
                        generation: row.get(0)?,
                        path: row.get(1)?,
                        source: super::read_key(row, 2)?,
                        angular: row.get(4)?,
                        bytes: usize::try_from(row.get::<_, i64>(3)?).unwrap_or(usize::MAX),
                    })
                })?
                .collect()
        })
    }

    /// Reads the committed text of the named versions of `generation`.
    ///
    /// # Errors
    /// Returns a database error or an invalid path error.
    pub fn history_gaps(
        &self,
        generation: i64,
        paths: &[String],
    ) -> Result<Vec<HistoryGap>, RiftError> {
        self.read("read history gaps", |db| {
            let tx = db.transaction()?;
            self.require_scope(&tx, generation)?;
            let mut query = tx.prepare_cached(&format!(
                "SELECT CAST(s.bytes AS TEXT),p.source,p.executable,p.angular FROM repo_paths p
                 JOIN repo_payloads s ON s.source_key=p.source WHERE p.generation={ORIGIN} AND p.path=?2",
            ))?;
            let mut gaps = Vec::with_capacity(paths.len());
            for path in paths {
                let Some((source, file_key, executable, angular)) = query
                    .query_row(params![generation, path], |row| {
                        Ok((
                            row.get(0)?,
                            super::read_key(row, 1)?,
                            row.get(2)?,
                            row.get(3)?,
                        ))
                    })
                    .optional()?
                else {
                    continue;
                };
                gaps.push(HistoryGap {
                    path: rift_core::ProjectPath::new(path.clone()).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            0,
                            rusqlite::types::Type::Text,
                            Box::new(error),
                        )
                    })?,
                    source,
                    source_key: file_key,
                    executable,
                    angular,
                });
            }
            Ok(gaps)
        })
    }

    /// Writes one batch of history rows for versions of a retained commit. Answers the
    /// paths that took rows. A path another pass filled first keeps its rows, and this
    /// batch stages nothing for it.
    ///
    /// # Errors
    /// Returns a database error or an invalid payload error.
    pub fn fill_history(
        &self,
        generation: i64,
        rows: &BTreeMap<rift_core::ProjectPath, Vec<u8>>,
    ) -> Result<usize, RiftError> {
        self.fill_history_with_wait(generation, rows, &BusyWait::new(&|| false))
    }

    pub(crate) fn fill_history_with_wait(
        &self,
        generation: i64,
        rows: &BTreeMap<rift_core::ProjectPath, Vec<u8>>,
        wait: &BusyWait<'_>,
    ) -> Result<usize, RiftError> {
        let result = self.transaction("fill history rows", wait, |tx| {
            self.require_scope(tx, generation)?;
            let mut writer = crate::repository_lexical::HistoryWriter::new(tx)?;
            let mut held = tx.prepare_cached(&format!(
                "SELECT generation FROM repo_paths
                 WHERE generation={ORIGIN} AND path=?2 AND source IS NOT NULL",
            ))?;
            let mut filled = 0;
            for (path, payload) in rows {
                if let Some(origin) = held
                    .query_row(params![generation, path.as_str()], |row| row.get(0))
                    .optional()?
                    && writer.stage(origin, path.as_str(), payload)?
                {
                    filled += 1;
                }
            }
            Ok(filled)
        });
        // A refusal or cancellation can also end a wait without taking the lock.
        wait.report_wait(false);
        result
    }

    /// Releases commits outside the retained set for this project, policy and source
    /// selection. Checkouts can continue to inherit their rows, including after compaction.
    ///
    /// # Errors
    /// Returns a database error if retention cannot be updated atomically.
    pub fn retain_commits(&self, keep: &BTreeSet<String>) -> Result<usize, RiftError> {
        let mut between = || Ok(false);
        let _seed = super::complete(self.claim_seed(|| false, &mut between))?;
        let tip = self.read("read retained tip", |db| {
            let mut retained = db.prepare(
                "SELECT oid,generation FROM repo_commits WHERE scope=?1 AND selection=?2
                 ORDER BY position DESC",
            )?;
            let mut rows = retained.query(params![self.scope, self.selection])?;
            while let Some(row) = rows.next()? {
                if keep.contains(&row.get::<_, String>(0)?) {
                    return row.get(1).map(Some);
                }
            }
            Ok(None)
        })?;
        if let Some(tip) = tip {
            super::complete(CommitWindow::new(self).position_links(tip, &|| false, &mut between))?;
        }
        self.transaction(
            "retain commit generations",
            &BusyWait::new(&|| false),
            |tx| {
                self.accept_links(tx)?;
                let count = self.remove_commits(tx, |oid, _, _| keep.contains(oid))?;
                self.advance_baseline(tx)?;
                Ok(count)
            },
        )
    }

    fn remove_commits(
        &self,
        tx: &Transaction<'_>,
        mut keep: impl FnMut(&str, i64, i64) -> bool,
    ) -> rusqlite::Result<usize> {
        let mut query = tx.prepare(
            "SELECT oid,generation,position FROM repo_commits WHERE scope=?1 AND selection=?2",
        )?;
        let mut rows = query.query(params![self.scope, self.selection])?;
        let mut removed = Vec::new();
        while let Some(row) = rows.next()? {
            let oid = row.get::<_, String>(0)?;
            if !keep(&oid, row.get(1)?, row.get(2)?) {
                removed.push(oid);
            }
        }
        let mut delete =
            tx.prepare("DELETE FROM repo_commits WHERE scope=?1 AND selection=?2 AND oid=?3")?;
        for oid in &removed {
            delete.execute(params![self.scope, self.selection, oid])?;
        }
        Ok(removed.len())
    }

    /// Retries a busy transaction start after giving back the write turn.
    pub(super) fn transaction<T>(
        &self,
        operation: &'static str,
        wait: &BusyWait<'_>,
        write: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<T>,
    ) -> Result<T, RiftError> {
        // An uncontended writer never calls `pause`. Check after taking the
        // write turn and again just before commit makes the result visible.
        let mut write = Some(|tx: &Transaction<'_>| {
            wait.check()?;
            let result = write(tx)?;
            wait.check()?;
            Ok(result)
        });
        loop {
            // No busy timeout: it would pass inside the write turn, where the other
            // writers of this process wait behind it.
            let result = {
                let _turn = rift_tracing::traced!(
                    component = "index",
                    operation = "index.repository_writer_wait",
                    { self.write_turn() }
                );
                wait.check_cancelled()?;
                self.attempt(&mut write, wait)
            };
            match result {
                Err(error) if write.is_some() && busy(&error) => {
                    if !wait.pause()? {
                        return Err(self.refusal(operation, error));
                    }
                }
                result => {
                    wait.passed();
                    return result.map_err(|error| self.refusal(operation, error));
                }
            }
        }
    }

    /// Runs `write` as one transaction inside the write turn. `write` is left in place when
    /// the transaction did not begin.
    fn attempt<T, Write>(
        &self,
        write: &mut Option<Write>,
        wait: &BusyWait<'_>,
    ) -> rusqlite::Result<T>
    where
        Write: FnOnce(&Transaction<'_>) -> rusqlite::Result<T>,
    {
        const WRITE_CACHE_KIB: i64 = 24 * 1024;
        let mut db = open_connection_with_wait(&self.store.path, false, Duration::ZERO)?;
        db.pragma_update(None, "cache_size", -WRITE_CACHE_KIB)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        wait.report_wait(false);
        // The transaction holds the database's write lock from here on.
        let write = write.take().expect("a transaction begins once");
        rift_tracing::traced!(
            component = "index",
            operation = "index.repository_analyzer_retire",
            { self.store.retire_other_analyzers(&tx) }
        )?;
        let result = write(&tx)?;
        rift_tracing::traced!(
            component = "index",
            operation = "index.repository_wal_commit",
            { tx.commit() }
        )?;
        self.store.committed();
        self.contexts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        Ok(result)
    }

    /// The error `operation` answers for a failed transaction: the refusal its callback
    /// carried, or the database's own.
    fn refusal(&self, operation: &'static str, error: rusqlite::Error) -> RiftError {
        match error {
            rusqlite::Error::ToSqlConversionFailure(cause) => match cause.downcast::<RiftError>() {
                Ok(refusal) => *refusal,
                Err(cause) => storage_error(&self.store.path, operation, cause),
            },
            error => storage_error(&self.store.path, operation, error),
        }
    }

    /// Adds a generation over `base` that holds no path yet.
    pub(super) fn insert_generation(
        &self,
        tx: &Transaction<'_>,
        base: Option<i64>,
        revision: &str,
        commit: Option<&str>,
    ) -> rusqlite::Result<i64> {
        tx.execute("INSERT INTO repo_scopes(scope,analyzer) VALUES(?1,?2) ON CONFLICT(scope) DO UPDATE SET analyzer=excluded.analyzer", params![self.scope, self.store.analyzer.as_str()])?;
        tx.execute(
            "INSERT INTO repo_generations(scope,parent,revision,git_commit) VALUES(?1,?2,?3,?4)",
            params![self.scope.as_ref(), base, revision, commit],
        )?;
        Ok(tx.last_insert_rowid())
    }

    fn add(
        &self,
        tx: &Transaction<'_>,
        base: Option<i64>,
        revision: &str,
        commit: Option<&str>,
        delta: &Delta<'_>,
    ) -> rusqlite::Result<GenerationHead> {
        let id = self.insert_generation(tx, base, revision, commit)?;
        delta.cover();
        let change = rift_tracing::traced!(
            component = "index",
            operation = "index.repository_delta_write",
            paths = delta.paths.len(),
            { delta.write(tx, id, base, &self.scope, None) }
        )?;
        tx.query_row::<i64, _, _>(
            "UPDATE repo_generations SET documents=max(0,
                coalesce((SELECT documents FROM repo_generations WHERE id=?2),0)+?3)
             WHERE id=?1 RETURNING documents",
            params![id, base, change],
            |row| row.get(0),
        )?;
        Ok(GenerationHead {
            id,
            revision: revision.to_owned(),
            commit: commit.map(str::to_owned),
        })
    }

    pub(super) fn base_exists(&self, db: &Connection, id: i64) -> rusqlite::Result<bool> {
        use rusqlite::OptionalExtension as _;
        let in_scope = db
            .query_row(
                "SELECT scope=?1 FROM repo_generations WHERE id=?2
                 AND NOT EXISTS(SELECT 1 FROM repo_stages WHERE generation=?2)",
                params![self.scope.as_ref(), id],
                |row| row.get::<_, bool>(0),
            )
            .optional()?;
        match in_scope {
            Some(false) => Err(rusqlite::Error::InvalidParameterName(
                "generation belongs to another scope".into(),
            )),
            Some(true) => Ok(true),
            None => Ok(false),
        }
    }

    pub(crate) fn require_scope(&self, db: &Connection, id: i64) -> rusqlite::Result<()> {
        if self.base_exists(db, id)? {
            Ok(())
        } else {
            Err(rusqlite::Error::QueryReturnedNoRows)
        }
    }
}

/// Keep each complete commit private until one transaction can replace the
/// retained window. Only this writer can use one of its unpublished parents.
pub(crate) struct CommitWindow<'a> {
    pub(super) view: &'a RepositoryView,
    pending: BTreeMap<i64, Option<super::stage::StageClaim>>,
    // The preceding commit's id in the published window, even if we rebuilt it.
    previous: Option<i64>,
    relink: Vec<(i64, i64)>,
    pub(super) links_at: Option<i64>,
}

impl<'a> CommitWindow<'a> {
    pub(crate) fn new(view: &'a RepositoryView) -> Self {
        Self {
            view,
            pending: BTreeMap::new(),
            previous: None,
            relink: Vec::new(),
            links_at: None,
        }
    }

    /// Visit each commit oldest first. A former root has no rows for
    /// deletions, so it needs a fresh delta when its parent joins the window.
    pub(crate) fn reuse(
        &mut self,
        oid: &str,
        parent: Option<i64>,
    ) -> Result<Option<GenerationHead>, RiftError> {
        let stored = self
            .view
            .read("read commit generation", |db| self.view.committed(db, oid))?;
        let previous = self.previous;
        self.previous = stored.as_ref().map(|(head, _)| head.id);
        let Some((head, base)) = stored else {
            return Ok(None);
        };
        if let Some(parent) = parent {
            if base.is_none() || base != previous {
                return Ok(None);
            }
            // The child's delta still applies to the rebuilt parent's tree.
            // Keep the link so compaction cannot fold the old root into it.
            if base != Some(parent) {
                self.relink.push((head.id, parent));
            }
        }
        Ok(Some(head))
    }

    pub(crate) fn file(
        &self,
        parent: i64,
        path: &rift_core::ProjectPath,
    ) -> Result<Option<super::StoredFile>, RiftError> {
        if self.pending.contains_key(&parent) {
            self.view.read("read pending commit file", |db| {
                super::read::stored_file(db, parent, path)
            })
        } else {
            self.view.file(parent, path)
        }
    }

    pub(crate) fn prepare(
        &mut self,
        oid: &str,
        parent: Option<i64>,
        changes: &[GenerationChange<'_>],
        templates: &super::CommitTemplates,
        size: (usize, usize),
        wait: &BusyWait<'_>,
    ) -> Result<GenerationHead, RiftError> {
        let view = self.view;
        let delta = Delta::new(view, changes)?;
        let result = view.transaction("prepare commit generation", wait, |tx| {
            let inherited = parent.is_some_and(|id| self.pending.contains_key(&id));
            if let Some(id) = parent
                && !inherited
            {
                view.require_scope(tx, id)?;
            }
            let head = view.add(tx, parent, oid, Some(oid), &delta)?;
            templates.write(view, tx, head.id, parent, wait)?;
            tx.execute(
                "UPDATE repo_generations SET commit_files=?2,commit_bytes=?3 WHERE id=?1",
                params![
                    head.id,
                    i64::try_from(size.0).map_err(|_| rusqlite::Error::InvalidQuery)?,
                    i64::try_from(size.1).map_err(|_| rusqlite::Error::InvalidQuery)?,
                ],
            )?;
            view.mark_stage(tx, head.id)?;
            let claim = (!inherited)
                .then(|| view.claim_stage(head.id))
                .transpose()?;
            Ok((head, claim))
        });
        delta.settled();
        let (head, claim) = result?;
        self.pending.insert(head.id, claim);
        self.links_at = Some(head.id);
        Ok(head)
    }

    /// The first transaction already claimed this generation. The stage
    /// protects all later batches from readers and compaction until publish.
    pub(crate) fn append(
        &self,
        id: i64,
        parent: Option<i64>,
        changes: &[GenerationChange<'_>],
        templates: &super::CommitTemplates,
        wait: &BusyWait<'_>,
    ) -> Result<(), RiftError> {
        let view = self.view;
        let delta = Delta::new(view, changes)?;
        let result = view.transaction("extend private commit generation", wait, |tx| {
            if !tx
                .prepare_cached("SELECT 1 FROM repo_stages WHERE generation=?1")?
                .exists([id])?
            {
                return Err(rusqlite::Error::QueryReturnedNoRows);
            }
            if !changes.is_empty() {
                delta.cover();
                let change = rift_tracing::traced!(
                    component = "index",
                    operation = "index.repository_delta_write",
                    paths = changes.len(),
                    { delta.write(tx, id, parent, &view.scope, Some(wait)) }
                )?;
                if change != 0 {
                    tx.execute(
                        "UPDATE repo_generations SET documents=max(0,documents+?2) WHERE id=?1",
                        params![id, change],
                    )?;
                }
            }
            templates.write(view, tx, id, parent, wait)
        });
        delta.settled();
        result
    }

    pub(crate) fn publish(
        self,
        mut wanted: BTreeMap<String, (i64, i64)>,
        wait: &BusyWait<'_>,
    ) -> Result<(), RiftError> {
        let view = self.view;
        view.transaction("publish retained commits", wait, |tx| {
            view.accept_links(tx)?;
            // Leave unchanged entries in place. A moved commit takes its new
            // position in the same transaction that removes its old one.
            view.remove_commits(tx, |oid, id, position| {
                if wanted.get(oid) == Some(&(id, position)) {
                    wanted.remove(oid);
                    true
                } else {
                    false
                }
            })?;
            let mut insert = tx.prepare(INSERT_COMMIT)?;
            let mut release = tx.prepare("DELETE FROM repo_stages WHERE generation=?1")?;
            for (oid, (id, position)) in wanted {
                if self.pending.contains_key(&id) {
                    if release.execute([id])? != 1 {
                        return Err(rusqlite::Error::QueryReturnedNoRows);
                    }
                } else {
                    view.require_scope(tx, id)?;
                }
                insert.execute(params![view.scope, view.selection, oid, id, position])?;
            }
            for (child, parent) in self.relink {
                tx.execute(
                    "UPDATE repo_generations SET parent=?1 WHERE id=?2",
                    [parent, child],
                )?;
            }
            view.advance_baseline(tx)
        })
    }
}
