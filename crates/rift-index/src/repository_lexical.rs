//! Shared word postings for immutable, path-specific lexical projections.

mod pattern;
mod search;

use crate::lexical::LexicalDocumentRecord;
use rusqlite::{CachedStatement, Connection, OptionalExtension as _, Transaction, params};
use sha2::{Digest as _, Sha256};

pub(crate) fn initialize(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS repo_lexical_ready(
            generation INTEGER PRIMARY KEY REFERENCES repo_generations ON DELETE CASCADE
        );
        CREATE TABLE IF NOT EXISTS repo_lexical_projections(
            digest BLOB PRIMARY KEY, path TEXT, documents INTEGER NOT NULL,
            tokens INTEGER NOT NULL, file_rows INTEGER NOT NULL
        ) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS repo_lexical_postings(
            id INTEGER PRIMARY KEY, digest BLOB NOT NULL UNIQUE, tokens INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS repo_lexical_documents(
            id INTEGER NOT NULL REFERENCES repo_lexical_postings,
            projection BLOB NOT NULL, identity TEXT NOT NULL,
            kind TEXT NOT NULL, byte_offset INTEGER, byte_length INTEGER NOT NULL,
            tokens INTEGER NOT NULL, PRIMARY KEY(projection,identity)
        ) WITHOUT ROWID;
        CREATE INDEX IF NOT EXISTS repo_lexical_documents_posting ON repo_lexical_documents(id);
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

/// Stages the projections newly named by this generation within its publication transaction.
pub(crate) fn stage(tx: &Transaction<'_>, generation: i64) -> rusqlite::Result<()> {
    let mut changed = tx.prepare(
        "SELECT lexical,min(path),max(path) FROM repo_paths
        WHERE generation=?1 AND lexical IS NOT NULL GROUP BY lexical",
    )?;
    let mut existing =
        tx.prepare_cached("SELECT path FROM repo_lexical_projections WHERE digest=?1")?;
    let mut payload = tx.prepare_cached("SELECT bytes FROM repo_payloads WHERE digest=?1")?;
    let mut writer = ProjectionWriter::new(tx)?;
    let mut rows = changed.query([generation])?;
    while let Some(row) = rows.next()? {
        let digest: [u8; 32] = row.get(0)?;
        let first: String = row.get(1)?;
        let last: String = row.get(2)?;
        if let Some(path) = existing
            .query_row([&digest], |r| r.get::<_, Option<String>>(0))
            .optional()?
        {
            if path.is_some_and(|path| path != first || first != last) {
                return Err(invalid_path());
            }
            continue;
        }
        let records: Vec<LexicalDocumentRecord> = payload.query_row([&digest], |row| {
            serde_json::from_slice(row.get_ref(0)?.as_blob()?).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Blob,
                    Box::new(e),
                )
            })
        })?;
        if !records.is_empty() && first != last {
            return Err(invalid_path());
        }
        writer.stage(&digest, &first, &records)?;
    }
    tx.execute(
        "INSERT INTO repo_lexical_ready(generation) VALUES(?1)",
        [generation],
    )?;
    rift_tracing::info!(
        component = "index",
        operation = "index.repository_postings",
        generation,
        reused = writer.reused,
        created = writer.created,
        "Staged lexical postings for the repository generation"
    );
    Ok(())
}

fn invalid_path() -> rusqlite::Error {
    rusqlite::Error::InvalidParameterName("lexical projection path".into())
}

struct ProjectionWriter<'db> {
    db: &'db Connection,
    documents: CachedStatement<'db>,
    find_posting: CachedStatement<'db>,
    new_posting: CachedStatement<'db>,
    words: CachedStatement<'db>,
    trigrams: CachedStatement<'db>,
    size: CachedStatement<'db>,
    tokens: CachedStatement<'db>,
    projections: CachedStatement<'db>,
    reused: usize,
    created: usize,
}

impl<'db> ProjectionWriter<'db> {
    fn new(db: &'db Connection) -> rusqlite::Result<Self> {
        Ok(Self {
            db,
            documents: db.prepare_cached(
                "INSERT INTO repo_lexical_documents(id,projection,identity,kind,byte_offset,byte_length,tokens)
                 VALUES(?1,?2,?3,?4,?5,?6,?7)",
            )?,
            find_posting: db.prepare_cached("SELECT id,tokens FROM repo_lexical_postings WHERE digest=?1")?,
            new_posting: db.prepare_cached("INSERT INTO repo_lexical_postings(digest,tokens) VALUES(?1,0)")?,
            words: db.prepare_cached(
                "INSERT INTO repo_lexical_fts(rowid,name,qualified_name,identifier_terms,signature,documentation,file_content)
                 VALUES(?1,?2,?3,?4,?5,?6,?7)",
            )?,
            trigrams: db.prepare_cached(
                "INSERT INTO repo_lexical_trigram(rowid,file_content) VALUES(?1,?2)",
            )?,
            size: db.prepare_cached("SELECT sz FROM repo_lexical_fts_docsize WHERE id=?1")?,
            tokens: db.prepare_cached("UPDATE repo_lexical_postings SET tokens=?1 WHERE id=?2")?,
            projections: db.prepare_cached("INSERT INTO repo_lexical_projections VALUES(?1,?2,?3,?4,?5)")?,
            reused: 0,
            created: 0,
        })
    }

    fn posting(&mut self, rec: &LexicalDocumentRecord) -> rusqlite::Result<(i64, i64)> {
        let digest = posting_digest(rec);
        if let Some(posting) = self
            .find_posting
            .query_row([&digest], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?
        {
            self.reused += 1;
            return Ok(posting);
        }
        self.new_posting.execute([&digest])?;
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
        self.created += 1;
        Ok((id, tokens))
    }

    fn stage(
        &mut self,
        digest: &[u8; 32],
        path: &str,
        records: &[LexicalDocumentRecord],
    ) -> rusqlite::Result<()> {
        let mut total = 0i64;
        let mut files = 0i64;
        for rec in records {
            if rec.path != path {
                return Err(invalid_path());
            }
            let (id, tokens) = self.posting(rec)?;
            self.documents.execute(params![
                id,
                digest,
                rec.identity,
                rec.kind,
                rec.byte_offset,
                rec.byte_length,
                tokens
            ])?;
            total += tokens;
            files += i64::from(rec.file_content.is_some());
        }
        self.projections.execute(params![
            digest,
            (!records.is_empty()).then_some(path),
            i64::try_from(records.len()).map_err(|_| rusqlite::Error::InvalidQuery)?,
            total,
            files
        ])?;
        Ok(())
    }
}

/// In a generation a path has one projection, and a projection has one row per
/// identity. Including both keys means at most one visible document uses a posting.
/// Its range and other result metadata can vary between those projections.
fn posting_digest(rec: &LexicalDocumentRecord) -> [u8; 32] {
    let mut digest = Sha256::new();
    for field in [
        Some(rec.path.as_str()),
        Some(rec.identity.as_str()),
        rec.name.as_deref(),
        rec.qualified_name.as_deref(),
        rec.identifier_terms.as_deref(),
        rec.signature.as_deref(),
        rec.documentation.as_deref(),
        rec.file_content.as_deref(),
    ] {
        match field {
            Some(value) => {
                digest.update([1]);
                digest.update((value.len() as u64).to_le_bytes());
                digest.update(value.as_bytes());
            }
            None => digest.update([0]),
        }
    }
    digest.finalize().into()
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

pub(crate) fn compact(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(
        "DELETE FROM repo_lexical_projections WHERE digest NOT IN
        (SELECT lexical FROM repo_paths WHERE lexical IS NOT NULL);
        DELETE FROM repo_lexical_documents WHERE projection NOT IN
            (SELECT digest FROM repo_lexical_projections);
        DELETE FROM repo_lexical_trigram WHERE rowid IN (
            SELECT id FROM repo_lexical_postings p WHERE NOT EXISTS
                (SELECT 1 FROM repo_lexical_documents d WHERE d.id=p.id));
        DELETE FROM repo_lexical_fts WHERE rowid IN (
            SELECT id FROM repo_lexical_postings p WHERE NOT EXISTS
                (SELECT 1 FROM repo_lexical_documents d WHERE d.id=p.id));
        DELETE FROM repo_lexical_postings WHERE NOT EXISTS
            (SELECT 1 FROM repo_lexical_documents d WHERE d.id=repo_lexical_postings.id);
        INSERT INTO repo_lexical_fts(repo_lexical_fts) VALUES('optimize');
        INSERT INTO repo_lexical_trigram(repo_lexical_trigram) VALUES('optimize');",
    )
}

#[cfg(test)]
mod tests;
