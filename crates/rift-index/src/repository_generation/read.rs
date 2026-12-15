use std::collections::BTreeMap;
use std::sync::Arc;

use rift_core::{FileDigest, ProjectPath};
use rift_error::RiftError;
use rusqlite::{OptionalExtension as _, Row, params};

use super::{ContextRow, GenerationEntry, RepositoryView, StoredFile};

pub(super) const ANCESTORS: &str = "WITH RECURSIVE ancestors(id,depth) AS (
    VALUES(?1,0) UNION ALL SELECT g.parent, a.depth+1 FROM ancestors a
    JOIN repo_generations g ON g.id=a.id WHERE g.parent IS NOT NULL)";

impl RepositoryView {
    /// Loads the newest semantic artifact for this path and exact source in this project
    /// and policy across all its worktrees. The resolver validates the artifact's
    /// dependency witnesses against the current workspace before reusing any result.
    ///
    /// # Errors
    /// Returns a storage error when the index or payload cannot be read.
    pub fn semantic_candidate(
        &self,
        path: &ProjectPath,
        source: FileDigest,
        context: &Arc<rift_analysis::StaticReplayContext>,
    ) -> Result<Option<Arc<[u8]>>, RiftError> {
        self.read("read semantic candidate", |db| {
            let Some(context) = self.context_row(db, context)? else { return Ok(None); };
            let mut lookup = db.prepare_cached(
                "SELECT b.bytes FROM repo_paths p
                 JOIN repo_generations g ON g.id=p.generation
                 JOIN repo_semantic b ON b.id=p.semantic
                 WHERE p.path=?1 AND p.source=?2 AND p.semantic IS NOT NULL AND g.scope=?3 AND b.context=?4
                 ORDER BY p.generation DESC LIMIT 1",
            )?;
            lookup
                .query_row(
                    params![path.as_str(), source.as_bytes(), self.scope, context],
                    |row| Ok(Arc::from(row.get_ref(0)?.as_blob()?)),
                )
                .optional()
        })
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
        self.read("read generation file", |db| {
            let tx = db.transaction()?;
            self.require_scope(&tx, generation)?;
            let value = stored_file(&tx, generation, path)?;
            tx.commit()?;
            Ok(value)
        })
    }

    /// Returns live path digests without loading any source or projection payload.
    ///
    /// # Errors
    /// Returns a database error for an unknown generation, invalid path or exceeded file count.
    pub fn inventory(
        &self,
        generation: i64,
        files_max: usize,
    ) -> Result<BTreeMap<ProjectPath, GenerationEntry>, RiftError> {
        self.read("read generation inventory",|db|{
            let tx=db.transaction()?;
            self.require_scope(&tx,generation)?;
            let sql=format!("{ANCESTORS}, ranked AS (
                SELECT p.*,row_number() OVER (PARTITION BY path ORDER BY depth) AS rank FROM ancestors a
                JOIN repo_paths p ON p.generation=a.id)
                SELECT ranked.path,source,executable,lexical IS NOT NULL,semantic IS NOT NULL,length(b.bytes),lex.context
                FROM ranked JOIN repo_payloads b ON b.digest=source
                LEFT JOIN repo_lexical_contexts lex ON lex.generation=ranked.generation AND lex.path=ranked.path
                WHERE rank=1 LIMIT ?2");
            let mut inventory=BTreeMap::new();
            {
                let mut stmt=tx.prepare(&sql)?;
                let limit=i64::try_from(files_max.saturating_add(1)).unwrap_or(i64::MAX);
                let mut rows=stmt.query(params![generation,limit])?;
                while let Some(row)=rows.next()? {
                    if inventory.len()>=files_max {return Err(rusqlite::Error::InvalidParameterName("generation inventory exceeds the file bound".to_owned()));}
                    let path=ProjectPath::new(row.get::<_,String>(0)?).map_err(|_|rusqlite::Error::InvalidQuery)?;
                    inventory.insert(path,entry(row)?);
                }
            }
            tx.commit()?;
            Ok(inventory)
        })
    }
}

/// The nearest file at `path` among `generation` and its ancestors.
fn stored_file(
    db: &rusqlite::Connection,
    generation: i64,
    path: &ProjectPath,
) -> rusqlite::Result<Option<StoredFile>> {
    let sql = format!(
        "{ANCESTORS}, picked AS (
        SELECT p.* FROM ancestors a JOIN repo_paths p ON p.generation=a.id
        WHERE p.path=?2 ORDER BY depth LIMIT 1)
        SELECT CAST(s.bytes AS TEXT),p.executable,p.lexical IS NOT NULL,m.bytes FROM picked p
        JOIN repo_payloads s ON s.digest=p.source LEFT JOIN repo_semantic m ON m.id=p.semantic"
    );
    db.query_row(&sql, params![generation, path.as_str()], |row| {
        Ok(StoredFile {
            source: row.get(0)?,
            executable: row.get(1)?,
            lexical: row.get(2)?,
            semantic: row.get(3)?,
        })
    })
    .optional()
}

fn entry(row: &Row<'_>) -> rusqlite::Result<GenerationEntry> {
    Ok(GenerationEntry {
        digest: FileDigest::from_bytes(row.get(1)?),
        executable: row.get(2)?,
        bytes: usize::try_from(row.get::<_, i64>(5)?).map_err(|_| rusqlite::Error::InvalidQuery)?,
        lexical: row.get(3)?,
        lexical_context: row
            .get::<_, Option<[u8; 32]>>(6)?
            .map(FileDigest::from_bytes),
        semantic: row.get(4)?,
    })
}
