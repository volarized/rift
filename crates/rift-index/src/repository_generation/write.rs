use std::collections::{BTreeMap, BTreeSet};

use rift_core::FileDigest;
use rift_error::RiftError;
use rusqlite::{Connection, OptionalExtension as _, Transaction, TransactionBehavior, params};

use super::{
    GenerationChange, GenerationFile, GenerationHead, HistoryGap, PublishResult, RepositoryView,
    UnfilledVersion,
};
use crate::repository_content::{open_connection, storage_error, write_error};

struct File<'a> {
    source: Option<FileDigest>,
    payload: Option<GenerationFile<'a>>,
}

struct Delta<'a> {
    paths: BTreeMap<&'a str, File<'a>>,
    /// Paths that carry a file, so the write writes rows for them.
    payloads: usize,
    files: Option<(&'a crate::FileProgress, crate::WriteStep)>,
}

impl<'a> Delta<'a> {
    fn new(view: &'a RepositoryView, changes: &[GenerationChange<'a>]) -> Result<Self, RiftError> {
        let mut paths = BTreeMap::new();
        let mut payloads = 0;
        for change in changes {
            payloads += usize::from(change.file.is_some());
            let file = File {
                source: change.file.map(|file| file.source_digest),
                payload: change.file,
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

    /// Writes this delta's rows and answers the change in lexical units it makes against
    /// `base`.
    fn write(
        &self,
        tx: &Transaction<'_>,
        generation: i64,
        base: Option<i64>,
        scope: &[u8],
    ) -> rusqlite::Result<i64> {
        // The step covers these paths once the transaction writes them, so a publication
        // that returns early covers none.
        if let Some((files, step)) = self.files {
            files.grow(step, self.payloads);
        }
        rift_tracing::traced!(
            component = "index",
            operation = "index.repository_payload_write",
            { self.write_sources(tx) }
        )?;
        let mut change = tx.prepare_cached("INSERT INTO repo_paths(generation,path,source,executable,lexical,semantic) VALUES(?1,?2,?3,?4,?5,?6)")?;
        let mut lexical_context = tx.prepare_cached(
            "INSERT INTO repo_lexical_contexts(generation,path,context) VALUES(?1,?2,?3)",
        )?;
        let mut semantic =
            tx.prepare_cached("INSERT INTO repo_semantic(bytes,context) VALUES(?1,?2)")?;
        let mut contexts = BTreeMap::new();
        let mut put_context = tx.prepare_cached("INSERT INTO repo_semantic_contexts(scope,language,bytes) VALUES(?1,?2,?3) ON CONFLICT DO NOTHING")?;
        let mut context_id = tx.prepare_cached(
            "SELECT id FROM repo_semantic_contexts WHERE scope=?1 AND language=?2 AND bytes=?3",
        )?;
        let mut replaced = tx.prepare_cached(&format!(
            "{} SELECT coalesce(v.documents,0) FROM ancestors a
             JOIN repo_paths p ON p.generation=a.id AND p.path=?2
             LEFT JOIN repo_lexical_projections v ON v.id=p.lexical ORDER BY a.depth LIMIT 1",
            super::read::ANCESTORS
        ))?;
        let mut projections = None;
        let mut documents = 0i64;
        for (path, file) in &self.paths {
            if let Some(base) = base {
                documents -= replaced
                    .query_row(params![base, path], |row| row.get::<_, i64>(0))
                    .optional()?
                    .unwrap_or(0);
            }
            let lexical = match file.payload.and_then(|value| value.lexical) {
                Some(bytes) => {
                    let writer = match &mut projections {
                        Some(writer) => writer,
                        None => projections
                            .insert(crate::repository_lexical::ProjectionWriter::new(tx)?),
                    };
                    let (projection, count) = writer.stage(path, bytes)?;
                    documents += count;
                    Some(projection)
                }
                None => None,
            };
            let semantic = match file.payload.and_then(|value| value.semantic) {
                Some((context, bytes)) => {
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
            change.execute(params![
                generation,
                path,
                file.source.as_ref().map(FileDigest::as_bytes),
                file.payload.is_some_and(|file| file.executable),
                lexical,
                semantic
            ])?;
            if let Some(context) = file.payload.and_then(|value| value.lexical_context) {
                lexical_context.execute(params![generation, path, context.as_bytes()])?;
            }
            // The whole generation commits as one transaction, so a path counts once its
            // rows are written into it: counting at the commit would move once per sync.
            if let Some((files, step)) = self.files
                && file.payload.is_some()
            {
                files.advance(step, 1);
            }
        }
        Ok(documents)
    }

    // Source bytes are keyed by the content digest the capture already holds, so worktrees
    // that hold the same file share one copy.
    fn write_sources(&self, tx: &Transaction<'_>) -> rusqlite::Result<()> {
        const LARGE_PAYLOAD_BYTES: usize = 64 * 1024;
        let mut present = tx.prepare_cached("SELECT 1 FROM repo_payloads WHERE digest=?1")?;
        let mut put = tx.prepare_cached(
            "INSERT INTO repo_payloads(digest,bytes) VALUES(?1,?2) ON CONFLICT(digest) DO NOTHING",
        )?;
        let mut sources = BTreeMap::new();
        for file in self.paths.values() {
            if let Some((digest, value)) = file.source.zip(file.payload) {
                sources.entry(digest).or_insert(value.source.as_bytes());
            }
        }
        // Digest order follows the primary key, keeping nearby writes on the same pages.
        for (digest, bytes) in sources {
            if bytes.len() < LARGE_PAYLOAD_BYTES || !present.exists([digest.as_bytes()])? {
                put.execute(params![digest.as_bytes(), bytes])?;
            }
        }
        Ok(())
    }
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
        let delta = Delta::new(self, changes)?;
        let published = self.transaction("publish checkout generation", |tx| {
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
            tx.execute(
                "INSERT INTO repo_views(scope,registration,generation) VALUES(?1,?2,?3)
                ON CONFLICT(scope,registration) DO UPDATE SET generation=excluded.generation",
                params![self.scope.as_ref(), self.registration, generation.id],
            )?;
            Ok(PublishResult::Published(generation))
        });
        delta.settled();
        published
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
        let published = self.transaction("publish commit generation", |tx| {
            if let Some(head) = self.committed(tx, oid)? {
                return Ok(head);
            }
            if let Some(parent) = parent {
                self.require_scope(tx, parent)?;
            }
            let new = self.add(tx, parent, oid, Some(oid), &delta)?;
            tx.execute(
                "INSERT INTO repo_commits(scope,oid,generation,position) VALUES(?1,?2,?3,?4)",
                params![self.scope.as_ref(), oid, new.id, position],
            )?;
            Ok(new)
        });
        delta.settled();
        published
    }

    /// The path and source key of every version `served` serves.
    ///
    /// # Errors
    /// Returns a database error if the generation cannot be read.
    pub fn served_keys(
        &self,
        served: i64,
    ) -> Result<std::collections::HashSet<(String, FileDigest)>, RiftError> {
        self.read("read served source keys", |db| {
            let mut query = db.prepare(
                "WITH RECURSIVE ancestors(id,depth) AS (
                    VALUES(?1,0) UNION ALL SELECT g.parent,a.depth+1 FROM ancestors a
                    JOIN repo_generations g ON g.id=a.id WHERE g.parent IS NOT NULL
                ), ranked AS (
                    SELECT p.path,p.source,
                        row_number() OVER (PARTITION BY p.path ORDER BY a.depth) AS ordinal
                    FROM ancestors a JOIN repo_paths p ON p.generation=a.id
                )
                SELECT path,source FROM ranked WHERE ordinal=1 AND source IS NOT NULL",
            )?;
            query
                .query_map([served], |row| {
                    Ok((row.get(0)?, FileDigest::from_bytes(row.get(1)?)))
                })?
                .collect()
        })
    }

    /// Versions the retained commits of this scope publish with no history rows, oldest
    /// commit first: generation, path, source key and byte length, with no source read.
    /// A pass reads them all again, so a version that leaves the served tree after an
    /// earlier pass skipped it is found by the next one.
    ///
    /// # Errors
    /// Returns a database error if the commits cannot be read.
    pub fn unfilled_versions(&self) -> Result<Vec<UnfilledVersion>, RiftError> {
        self.read("read unfilled versions", |db| {
            let mut query = db.prepare(
                "SELECT c.generation,p.path,p.source,length(s.bytes) FROM repo_commits c
                 JOIN repo_paths p ON p.generation=c.generation
                 JOIN repo_payloads s ON s.digest=p.source
                 WHERE c.scope=?1 AND NOT EXISTS(SELECT 1 FROM repo_history_versions v
                     WHERE v.generation=p.generation AND v.path=p.path)
                 ORDER BY c.position,p.path",
            )?;
            query
                .query_map([self.scope.as_ref()], |row| {
                    Ok(UnfilledVersion {
                        generation: row.get(0)?,
                        path: row.get(1)?,
                        source: FileDigest::from_bytes(row.get(2)?),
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
            let mut query = db.prepare_cached(
                "SELECT CAST(s.bytes AS TEXT),p.source,p.executable FROM repo_paths p
                 JOIN repo_payloads s ON s.digest=p.source WHERE p.generation=?1 AND p.path=?2",
            )?;
            let mut gaps = Vec::with_capacity(paths.len());
            for path in paths {
                let Some((source, digest, executable)) = query
                    .query_row(params![generation, path], |row| {
                        Ok((row.get(0)?, row.get::<_, [u8; 32]>(1)?, row.get(2)?))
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
                    source_digest: FileDigest::from_bytes(digest),
                    executable,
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
        self.transaction("fill history rows", |tx| {
            self.require_scope(tx, generation)?;
            let mut writer = crate::repository_lexical::HistoryWriter::new(tx)?;
            let mut held = tx.prepare_cached(
                "SELECT 1 FROM repo_paths
                 WHERE generation=?1 AND path=?2 AND source IS NOT NULL",
            )?;
            let mut filled = 0;
            for (path, payload) in rows {
                if held.exists(params![generation, path.as_str()])?
                    && writer.stage(generation, path.as_str(), payload)?
                {
                    filled += 1;
                }
            }
            Ok(filled)
        })
    }

    /// Releases commits outside the retained set for this project and policy. Checkouts
    /// can continue to inherit their rows, including after compaction.
    ///
    /// # Errors
    /// Returns a database error if retention cannot be updated atomically.
    pub fn retain_commits(&self, keep: &BTreeSet<String>) -> Result<usize, RiftError> {
        self.transaction("retain commit generations", |tx| {
            let removed = {
                let mut stmt = tx.prepare("SELECT oid FROM repo_commits WHERE scope=?1")?;
                let mut removed = Vec::new();
                for oid in stmt.query_map([self.scope.as_ref()], |r| r.get::<_, String>(0))? {
                    let oid = oid?;
                    if !keep.contains(&oid) {
                        removed.push(oid);
                    }
                }
                removed
            };
            let mut delete = tx.prepare("DELETE FROM repo_commits WHERE scope=?1 AND oid=?2")?;
            for oid in &removed {
                delete.execute(params![self.scope.as_ref(), oid])?;
            }
            Ok(removed.len())
        })
    }

    fn transaction<T>(
        &self,
        operation: &'static str,
        write: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<T>,
    ) -> Result<T, RiftError> {
        let _turn = rift_tracing::traced!(
            component = "index",
            operation = "index.repository_writer_wait",
            { self.store.writer.blocking_lock() }
        );
        let result = || {
            const WRITE_CACHE_KIB: i64 = 24 * 1024;
            let mut db = open_connection(&self.store.path, false)?;
            db.pragma_update(None, "cache_size", -WRITE_CACHE_KIB)?;
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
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
        };
        result().map_err(|error: rusqlite::Error| match error {
            rusqlite::Error::ToSqlConversionFailure(cause) => match cause.downcast::<RiftError>() {
                Ok(refusal) => *refusal,
                Err(cause) => storage_error(&self.store.path, operation, cause),
            },
            error => write_error(&self.store.path, operation, error),
        })
    }

    fn add(
        &self,
        tx: &Transaction<'_>,
        base: Option<i64>,
        revision: &str,
        commit: Option<&str>,
        delta: &Delta<'_>,
    ) -> rusqlite::Result<GenerationHead> {
        tx.prepare_cached("INSERT OR IGNORE INTO repo_scopes(scope,analyzer) VALUES(?1,?2)")?
            .execute(params![self.scope.as_ref(), self.store.analyzer.as_str()])?;
        tx.execute(
            "INSERT INTO repo_generations(scope,parent,revision,git_commit) VALUES(?1,?2,?3,?4)",
            params![self.scope.as_ref(), base, revision, commit],
        )?;
        let id = tx.last_insert_rowid();
        let change = rift_tracing::traced!(
            component = "index",
            operation = "index.repository_delta_write",
            paths = delta.paths.len(),
            { delta.write(tx, id, base, &self.scope) }
        )?;
        let documents: i64 = tx.query_row(
            "UPDATE repo_generations SET documents=max(0,
                coalesce((SELECT documents FROM repo_generations WHERE id=?2),0)+?3)
             WHERE id=?1 RETURNING documents",
            params![id, base, change],
            |row| row.get(0),
        )?;
        if let Some(maximum) = self.units_max
            && documents > i64::from(maximum)
        {
            return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(
                rift_error::errors::index::lexical_unit_limit()
                    .field("units_max")
                    .observed(u64::try_from(documents).unwrap_or(u64::MAX))
                    .maximum(u64::from(maximum))
                    .error(),
            )));
        }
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
                "SELECT scope=?1 FROM repo_generations WHERE id=?2",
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
