use std::collections::BTreeMap;
use std::sync::Arc;

use rift_core::{FileKey, ProjectPath};
use rift_error::RiftError;
use rusqlite::{OptionalExtension as _, Row, params};

use super::{ContextRow, GenerationEntry, RepositoryView, StoredFile};

pub(super) const ANCESTORS: &str = "WITH RECURSIVE ancestors(id,depth) AS (
    VALUES(?1,0) UNION ALL SELECT g.parent, a.depth+1 FROM ancestors a
    JOIN repo_generations g ON g.id=a.id WHERE g.parent IS NOT NULL)";

/// A checkout already knows which generation supplies each live file. A
/// retained commit or older snapshot has to select the nearest path instead.
pub(super) fn checkout(
    db: &rusqlite::Connection,
    generation: i64,
) -> rusqlite::Result<Option<i64>> {
    db.prepare_cached("SELECT id FROM repo_views WHERE generation=?1 LIMIT 1")?
        .query_row([generation], |row| row.get(0))
        .optional()
}

pub(super) fn picked(view: Option<i64>) -> String {
    if view.is_some() {
        "WITH picked AS (SELECT p.* FROM repo_live l JOIN repo_paths p
         ON p.generation=l.generation AND p.path=l.path WHERE l.view=?1 AND l.path=?2)"
            .to_owned()
    } else {
        // A checkpoint already knows the nearest version of every path,
        // including a negative answer. Never follow its expired parents.
        "WITH RECURSIVE chain(id,depth) AS (
            VALUES(?1,0) UNION ALL SELECT g.parent,a.depth+1 FROM chain a
            JOIN repo_generations g ON g.id=a.id WHERE g.parent IS NOT NULL
            AND NOT EXISTS(SELECT 1 FROM repo_roots WHERE generation=a.id)
        ), picked AS (
            SELECT p.* FROM chain a LEFT JOIN repo_roots r ON r.generation=a.id
            LEFT JOIN repo_root_files b ON b.root=r.id AND b.path=?2
            CROSS JOIN repo_paths p WHERE p.generation=coalesce(b.generation,a.id) AND p.path=?2
            ORDER BY a.depth LIMIT 1)"
            .to_owned()
    }
}

fn ranked(view: Option<i64>) -> String {
    if view.is_some() {
        "WITH ranked AS (SELECT p.*,1 AS rank FROM repo_live l JOIN repo_paths p
         ON p.generation=l.generation AND p.path=l.path WHERE l.view=?1)"
            .to_owned()
    } else {
        format!(
            "{ANCESTORS}, ranked AS (
            SELECT p.*,row_number() OVER (PARTITION BY path ORDER BY depth) AS rank
            FROM ancestors a JOIN repo_paths p ON p.generation=a.id)"
        )
    }
}

impl RepositoryView {
    /// Loads the newest semantic artifact for this path and exact source in this project
    /// and policy across all its worktrees, under the selected resolver context.
    /// The resolver validates the artifact's
    /// dependency witnesses against the current workspace before reusing any result.
    ///
    /// # Errors
    /// Returns a storage error when the index or payload cannot be read.
    pub fn semantic_candidate(
        &self,
        path: &ProjectPath,
        source: &FileKey,
        context: &Arc<rift_analysis::StaticReplayContext>,
    ) -> Result<Option<Arc<[u8]>>, RiftError> {
        let frame: Option<Vec<u8>> = self.read("read semantic candidate", |db| {
            let Some(context) = self.context_row(db, context)? else { return Ok(None); };
            let mut lookup = db.prepare_cached(
                "SELECT b.replay_zstd FROM repo_paths p
                 JOIN repo_generations g ON g.id=p.generation
                 JOIN repo_semantic b ON b.id=p.semantic
                 WHERE p.path=?1 AND p.source=?2 AND p.semantic IS NOT NULL AND g.scope=?3 AND b.context=?4 AND length(b.replay_zstd)<=?5
                 AND NOT EXISTS(SELECT 1 FROM repo_stages WHERE generation=p.generation)
                 ORDER BY p.generation DESC LIMIT 1",
            )?;
            lookup
                .query_row(
                    params![path.as_str(), super::stored_key(source)?, self.scope, context, replay_bound()?],
                    |row| row.get(0),
                )
                .optional()
        })?;
        Ok(frame.as_deref().and_then(replay).map(Arc::from))
    }

    fn context_row(
        &self,
        db: &rusqlite::Connection,
        context: &Arc<rift_analysis::StaticReplayContext>,
    ) -> rusqlite::Result<Option<i64>> {
        let mut contexts = self
            .contexts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = Arc::as_ptr(context).addr();
        if let Some(row) = contexts.get(&key) {
            return Ok(row.id);
        }
        contexts.retain(|_, row| row.context.strong_count() != 0);
        let id = db
            .query_row(
                "SELECT id FROM repo_semantic_contexts WHERE scope=?1 AND language=?2 AND bytes=?3",
                params![
                    self.scope.as_ref(),
                    context.language.spelling().0,
                    context.bytes.as_ref()
                ],
                |row| row.get(0),
            )
            .optional()?;
        contexts.insert(
            key,
            ContextRow {
                context: Arc::downgrade(context),
                id,
            },
        );
        Ok(id)
    }

    /// Reads the nearest surviving file at `path` in this project and policy.
    ///
    /// # Errors
    /// Returns a database error for an unknown generation or unreadable file.
    pub fn file(
        &self,
        generation: i64,
        path: &ProjectPath,
    ) -> Result<Option<StoredFile>, RiftError> {
        let mut stored = self.read("read generation file", |db| {
            let tx = db.transaction()?;
            self.require_scope(&tx, generation)?;
            let value = stored_file(&tx, generation, path)?;
            tx.commit()?;
            Ok(value)
        })?;
        // Release the reader before decoding this file's optional replay.
        if let Some(file) = &mut stored {
            file.semantic = file.semantic.as_deref().and_then(replay);
        }
        Ok(stored)
    }

    /// Returns the file key of each live path without loading any source or projection payload.
    ///
    /// # Errors
    /// Returns a database error for an unknown generation, invalid path or exceeded file count.
    pub fn inventory(
        &self,
        generation: i64,
        files_max: usize,
    ) -> Result<BTreeMap<ProjectPath, GenerationEntry>, RiftError> {
        // A linked checkout can scan the entire parent while a save needs
        // the cached reader to check one file identity.
        self.pin_generation(generation)?.read("read generation inventory",|db|{
            let view=checkout(db,generation)?;
            let ranked = ranked(view);
            let sql=format!("{ranked}
                SELECT ranked.path,source,executable,lexical IS NOT NULL,semantic IS NOT NULL,length(b.bytes),lex.context
                FROM ranked JOIN repo_payloads b ON b.source_key=source
                LEFT JOIN repo_lexical_contexts lex ON lex.generation=ranked.generation AND lex.path=ranked.path
                WHERE rank=1 LIMIT ?2");
            let mut inventory=BTreeMap::new();
            {
                let mut stmt=db.prepare(&sql)?;
                let limit=i64::try_from(files_max.saturating_add(1)).unwrap_or(i64::MAX);
                let mut rows=stmt.query(params![view.unwrap_or(generation),limit])?;
                while let Some(row)=rows.next()? {
                    if inventory.len()>=files_max {return Err(rusqlite::Error::InvalidParameterName("generation inventory exceeds the file bound".to_owned()));}
                    let path=ProjectPath::new(row.get::<_,String>(0)?).map_err(|_|rusqlite::Error::InvalidQuery)?;
                    inventory.insert(path,entry(row)?);
                }
            }
            Ok(inventory)
        })
    }
}

impl RepositoryView {
    /// Every file `generation` serves, however many: it may have been written under a
    /// source policy that admits more files than the reader's own.
    ///
    /// # Errors
    /// Returns a database error for an unknown generation or an invalid path.
    pub(crate) fn whole_inventory(
        &self,
        generation: i64,
    ) -> Result<BTreeMap<ProjectPath, GenerationEntry>, RiftError> {
        self.inventory(generation, usize::MAX)
    }

    /// The totals the seed already counted, so resuming at a retained parent
    /// does not walk its entire inventory for the first new commit.
    pub(crate) fn generation_size(&self, generation: i64) -> Result<(usize, usize), RiftError> {
        self.read("read commit size", |db| {
            let count = |row: &Row<'_>, column: usize| {
                usize::try_from(row.get::<_, i64>(column)?)
                    .map_err(|_| rusqlite::Error::InvalidQuery)
            };
            db.query_row(
                "SELECT commit_files,commit_bytes FROM repo_generations WHERE id=?1 AND scope=?2
                 AND NOT EXISTS(SELECT 1 FROM repo_stages WHERE generation=?1)",
                params![generation, self.scope.as_ref()],
                |row| Ok((count(row, 0)?, count(row, 1)?)),
            )
        })
    }
}

fn replay_bound() -> rusqlite::Result<i64> {
    i64::try_from(zstd::compress_bound(
        rift_analysis::StaticReplayArtifact::BYTES_MAX,
    ))
    .map_err(|_| rusqlite::Error::InvalidQuery)
}

fn replay(frame: &[u8]) -> Option<Vec<u8>> {
    zstd::bulk::decompress(frame, rift_analysis::StaticReplayArtifact::BYTES_MAX).ok()
}

/// The nearest file at `path` among `generation` and its ancestors.
pub(super) fn stored_file(
    db: &rusqlite::Connection,
    generation: i64,
    path: &ProjectPath,
) -> rusqlite::Result<Option<StoredFile>> {
    let view = checkout(db, generation)?;
    let picked = picked(view);
    let sql = format!(
        "{picked}
        SELECT CAST(s.bytes AS TEXT),p.executable,p.lexical IS NOT NULL,m.replay_zstd FROM picked p
        JOIN repo_payloads s ON s.source_key=p.source LEFT JOIN repo_semantic m ON m.id=p.semantic AND typeof(m.replay_zstd)='blob' AND length(m.replay_zstd)<=?3"
    );
    db.query_row(
        &sql,
        params![view.unwrap_or(generation), path.as_str(), replay_bound()?],
        |row| {
            Ok(StoredFile {
                source: row.get(0)?,
                executable: row.get(1)?,
                lexical: row.get(2)?,
                semantic: row.get(3)?,
            })
        },
    )
    .optional()
}

fn entry(row: &Row<'_>) -> rusqlite::Result<GenerationEntry> {
    Ok(GenerationEntry {
        file_key: super::read_key(row, 1)?,
        executable: row.get(2)?,
        bytes: usize::try_from(row.get::<_, i64>(5)?).map_err(|_| rusqlite::Error::InvalidQuery)?,
        lexical: row.get(3)?,
        lexical_context: row.get(6)?,
        semantic: row.get(4)?,
    })
}
