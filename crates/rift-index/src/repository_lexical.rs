//! Path-specific lexical projections, keyed by row id within the repository index.

mod pattern;
mod search;

use crate::lexical::LexicalDocumentRecord;
use rusqlite::{CachedStatement, Connection, Transaction, params};

pub(crate) fn initialize(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS repo_lexical_ready(
            generation INTEGER PRIMARY KEY REFERENCES repo_generations ON DELETE CASCADE
        );
        CREATE TABLE IF NOT EXISTS repo_lexical_projections(
            id INTEGER PRIMARY KEY, path TEXT NOT NULL, documents INTEGER NOT NULL,
            tokens INTEGER NOT NULL, file_rows INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS repo_lexical_documents(
            id INTEGER PRIMARY KEY, projection INTEGER NOT NULL, identity TEXT NOT NULL,
            kind TEXT NOT NULL, byte_offset INTEGER, byte_length INTEGER NOT NULL,
            tokens INTEGER NOT NULL, UNIQUE(projection,identity)
        );
        CREATE VIRTUAL TABLE IF NOT EXISTS repo_lexical_fts USING fts5(
            name,qualified_name,identifier_terms,signature,documentation,file_content,
            content='', contentless_delete=1, tokenize='{}'
        );
        CREATE VIRTUAL TABLE IF NOT EXISTS repo_lexical_trigram USING fts5(
            file_content,content='',contentless_delete=1,detail=none,tokenize='{}'
        );
        CREATE VIRTUAL TABLE IF NOT EXISTS repo_lexical_words
            USING fts5vocab(repo_lexical_fts,'instance');",
        rift_ranking::CORPUS_TOKENIZER,
        rift_ranking::TRIGRAM_TOKENIZER
    ))
}

/// Marks a generation's projections ready once its publication transaction staged them.
pub(crate) fn mark_ready(tx: &Transaction<'_>, generation: i64) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT INTO repo_lexical_ready(generation) VALUES(?1)",
        [generation],
    )?;
    Ok(())
}

fn invalid_path() -> rusqlite::Error {
    rusqlite::Error::InvalidParameterName("lexical projection path".into())
}

fn invalid_payload(error: serde_json::Error) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Blob, Box::new(error))
}

/// Writes one changed path's lexical projection within a publication transaction.
/// A projection belongs to the path that published it; later generations inherit its row id.
pub(crate) struct ProjectionWriter<'db> {
    db: &'db Connection,
    projection: CachedStatement<'db>,
    totals: CachedStatement<'db>,
    document: CachedStatement<'db>,
    words: CachedStatement<'db>,
    trigrams: CachedStatement<'db>,
    size: CachedStatement<'db>,
    tokens: CachedStatement<'db>,
}

impl<'db> ProjectionWriter<'db> {
    pub(crate) fn new(db: &'db Connection) -> rusqlite::Result<Self> {
        Ok(Self {
            db,
            projection: db.prepare_cached(
                "INSERT INTO repo_lexical_projections(path,documents,tokens,file_rows)
                 VALUES(?1,0,0,0)",
            )?,
            totals: db.prepare_cached(
                "UPDATE repo_lexical_projections SET documents=?2,tokens=?3,file_rows=?4
                 WHERE id=?1",
            )?,
            document: db.prepare_cached(
                "INSERT INTO repo_lexical_documents(projection,identity,kind,byte_offset,byte_length,tokens)
                 VALUES(?1,?2,?3,?4,?5,0)",
            )?,
            words: db.prepare_cached(
                "INSERT INTO repo_lexical_fts(rowid,name,qualified_name,identifier_terms,signature,documentation,file_content)
                 VALUES(?1,?2,?3,?4,?5,?6,?7)",
            )?,
            trigrams: db.prepare_cached(
                "INSERT INTO repo_lexical_trigram(rowid,file_content) VALUES(?1,?2)",
            )?,
            size: db.prepare_cached("SELECT sz FROM repo_lexical_fts_docsize WHERE id=?1")?,
            tokens: db.prepare_cached("UPDATE repo_lexical_documents SET tokens=?1 WHERE id=?2")?,
        })
    }

    /// Stages the encoded lexical records of `path` and answers the projection's row id and
    /// its document count.
    pub(crate) fn stage(&mut self, path: &str, payload: &[u8]) -> rusqlite::Result<(i64, i64)> {
        let records: Vec<LexicalDocumentRecord> =
            serde_json::from_slice(payload).map_err(invalid_payload)?;
        self.projection.execute([path])?;
        let projection = self.db.last_insert_rowid();
        let mut total = 0i64;
        let mut files = 0i64;
        for rec in &records {
            if rec.path != path {
                return Err(invalid_path());
            }
            self.document.execute(params![
                projection,
                rec.identity,
                rec.kind,
                rec.byte_offset,
                rec.byte_length
            ])?;
            let id = self.db.last_insert_rowid();
            self.words.execute(params![
                id,
                rec.name,
                rec.qualified_name,
                rec.identifier_terms,
                rec.signature,
                rec.documentation,
                rec.file_content
            ])?;
            if let Some(content) = &rec.file_content {
                self.trigrams.execute(params![id, content])?;
            }
            let tokens = self
                .size
                .query_row([id], |r| column_tokens(r.get_ref(0)?.as_blob()?))?;
            self.tokens.execute(params![tokens, id])?;
            total += tokens;
            files += i64::from(rec.file_content.is_some());
        }
        let documents = i64::try_from(records.len()).map_err(|_| rusqlite::Error::InvalidQuery)?;
        self.totals
            .execute(params![projection, documents, total, files])?;
        Ok((projection, documents))
    }
}

// FTS5's documented %_docsize record contains one SQLite varint per indexed column.
// Column token counts fit an unsigned 32-bit integer under SQLite's text length limit.
fn column_tokens(bytes: &[u8]) -> rusqlite::Result<i64> {
    let mut input = bytes.iter();
    let mut total = 0;
    for _ in rift_ranking::SearchableField::ALL {
        let mut count = 0u32;
        loop {
            let byte = *input.next().ok_or(rusqlite::Error::InvalidQuery)?;
            count = count
                .checked_mul(128)
                .and_then(|v| v.checked_add(u32::from(byte & 0x7f)))
                .ok_or(rusqlite::Error::InvalidQuery)?;
            if byte & 0x80 == 0 {
                break;
            }
        }
        total += i64::from(count);
    }
    if input.next().is_some() {
        return Err(rusqlite::Error::InvalidQuery);
    }
    Ok(total)
}

/// Deletes projections no generation path references, with their documents and postings.
pub(crate) fn release_unreferenced(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(
        "DELETE FROM repo_lexical_projections WHERE id NOT IN
            (SELECT lexical FROM repo_paths WHERE lexical IS NOT NULL);
        DELETE FROM repo_lexical_trigram WHERE rowid IN (
            SELECT id FROM repo_lexical_documents d WHERE NOT EXISTS
                (SELECT 1 FROM repo_lexical_projections p WHERE p.id=d.projection));
        DELETE FROM repo_lexical_fts WHERE rowid IN (
            SELECT id FROM repo_lexical_documents d WHERE NOT EXISTS
                (SELECT 1 FROM repo_lexical_projections p WHERE p.id=d.projection));
        DELETE FROM repo_lexical_documents WHERE NOT EXISTS
            (SELECT 1 FROM repo_lexical_projections p
             WHERE p.id=repo_lexical_documents.projection);",
    )
}

/// Merges the segments of both full-text indexes.
pub(crate) fn optimize(
    tx: &Transaction<'_>,
    progress: &dyn Fn(rift_protocol::lock::IndexCompactStep),
) -> rusqlite::Result<()> {
    use rift_protocol::lock::IndexCompactStep;
    let tables = ["repo_lexical_fts", "repo_lexical_trigram"];
    progress(IndexCompactStep::Tables {
        done: 0,
        total: tables.len(),
    });
    for (done, table) in tables.into_iter().enumerate() {
        tx.execute_batch(&format!("INSERT INTO {table}({table}) VALUES('optimize');"))?;
        progress(IndexCompactStep::Tables {
            done: done + 1,
            total: tables.len(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests;
